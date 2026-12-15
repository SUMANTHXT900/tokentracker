//! tokentracker Tauri 2 backend.
//!
//! Thin command layer over [`adapter`] (tokscale parsing) and [`trips`]
//! (trip windows). `tokscale_core` is used here for the shared pricing
//! service and its on-disk cache paths; parsing stays in `adapter.rs`.
//!
//! Performance architecture:
//! - Pricing is local-first: `ensure_pricing` only loads the on-disk catalog
//!   cache (never the network). A background helper process refreshes the
//!   catalog at startup when stale/missing and every 3 hours, swapping it only
//!   when the semantic catalog actually changed.
//! - One in-memory corpus cache holds the full unfiltered all-client rows as
//!   `Arc<Vec<UnifiedRowDTO>>`, tagged with data + pricing generations. Scans
//!   are single-flight (one scan per stale revision) and run off the async
//!   runtime via `spawn_blocking`.
//! - A small snapshot memo and trip-detail memo keyed by generations make
//!   repeated requests (watcher invalidation, filters, 15s polls) fast.

pub mod adapter;
pub mod trip_worker;
pub mod trips;
pub mod watcher;
pub mod window_state;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State};
use tokscale_core::pricing::PricingService;

use adapter::{UsageSnapshotDTO, aggregate_rows_filtered, parse_to_snapshot_async};
use trips::{
    TripConfig, capture_baseline, trip_started_now_with_mode, trip_stop_now,
};

/// Full unfiltered all-client rows plus the generations they were scanned
/// under. Cached in `AppState::corpus`.
pub struct CorpusSnapshot {
    pub rows: Arc<Vec<adapter::UnifiedRowDTO>>,
    pub data_generation: u64,
    pub pricing_generation: u64,
    pub scanned_at: std::time::Instant,
}

/// Normalized filter key for the IPC snapshot memo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFilterKey {
    pub clients: Option<Vec<String>>,
    pub since: Option<String>,
    pub until: Option<String>,
}

impl SnapshotFilterKey {
    fn normalized(
        clients: Option<Vec<String>>,
        since: Option<String>,
        until: Option<String>,
    ) -> Self {
        let clients = sanitize_clients(clients);
        let date = |value: Option<String>| -> Option<String> {
            value
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        Self {
            clients,
            since: date(since),
            until: date(until),
        }
    }
}

const MEMO_CAP: usize = 8;

/// Small generation-tagged snapshot memo. Entries from other generations are
/// ignored/cleared; stale in-flight results can never overwrite newer ones.
#[derive(Default)]
pub struct SnapshotMemo {
    data_generation: u64,
    pricing_generation: u64,
    entries: Vec<(SnapshotFilterKey, UsageSnapshotDTO)>,
}

impl SnapshotMemo {
    fn get(
        &self,
        key: &SnapshotFilterKey,
        data_generation: u64,
        pricing_generation: u64,
    ) -> Option<UsageSnapshotDTO> {
        if self.data_generation != data_generation
            || self.pricing_generation != pricing_generation
        {
            return None;
        }
        self.entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, snapshot)| snapshot.clone())
    }

    fn put(
        &mut self,
        key: SnapshotFilterKey,
        data_generation: u64,
        pricing_generation: u64,
        value: UsageSnapshotDTO,
    ) {
        if data_generation < self.data_generation || pricing_generation < self.pricing_generation {
            // A stale aggregation finished after a newer generation; ignore it.
            return;
        }
        if data_generation != self.data_generation
            || pricing_generation != self.pricing_generation
        {
            self.entries.clear();
            self.data_generation = data_generation;
            self.pricing_generation = pricing_generation;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries.remove(pos);
        }
        self.entries.push((key, value));
        if self.entries.len() > MEMO_CAP {
            let overflow = self.entries.len() - MEMO_CAP;
            self.entries.drain(0..overflow);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TripDetailKey {
    trip_id: String,
    started_at_ms: i64,
    ended_at_ms: Option<i64>,
    clients: Option<Vec<String>>,
    is_active: bool,
}

#[derive(Default)]
struct TripDetailMemo {
    data_generation: u64,
    pricing_generation: u64,
    entries: Vec<(TripDetailKey, TripDetailDTO)>,
}

impl TripDetailMemo {
    fn get(
        &self,
        key: &TripDetailKey,
        data_generation: u64,
        pricing_generation: u64,
    ) -> Option<TripDetailDTO> {
        if self.data_generation != data_generation
            || self.pricing_generation != pricing_generation
        {
            return None;
        }
        self.entries
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .map(|(_, detail)| detail.clone())
    }

    fn put(
        &mut self,
        key: TripDetailKey,
        data_generation: u64,
        pricing_generation: u64,
        value: TripDetailDTO,
    ) {
        if data_generation < self.data_generation || pricing_generation < self.pricing_generation {
            return;
        }
        if data_generation != self.data_generation
            || pricing_generation != self.pricing_generation
        {
            self.entries.clear();
            self.data_generation = data_generation;
            self.pricing_generation = pricing_generation;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries.remove(pos);
        }
        self.entries.push((key, value));
        if self.entries.len() > MEMO_CAP {
            let overflow = self.entries.len() - MEMO_CAP;
            self.entries.drain(0..overflow);
        }
    }
}

pub struct AppState {
    pub active_trip: Mutex<Option<TripConfig>>,
    pub trips: Mutex<Vec<TripConfig>>,
    pub last_scan_at: Mutex<Option<String>>,
    /// Debounce `rescan_now`: rejects concurrent manual scans within 5s.
    pub last_rescan: Mutex<Option<std::time::Instant>>,
    /// Resolved in `setup()`; None in unit-test contexts without an app dir.
    pub trips_file: Mutex<Option<PathBuf>>,
    /// Current pricing catalog. The 3-hour refresh swaps this for a catalog
    /// rebuilt from the freshly refreshed disk cache.
    pub pricing: Mutex<Option<Arc<PricingService>>>,
    /// Bumped whenever the pricing catalog is installed/swapped. Corpus rows
    /// and memo entries are tagged with this generation.
    pub pricing_generation: AtomicU64,
    /// Serializes local pricing init so concurrent first snapshots cannot
    /// clobber a concurrent refresh swap.
    pub pricing_init: tokio::sync::Mutex<()>,
    /// Bumped by watcher invalidation / forced rescans. The corpus cache is
    /// valid only when both data and pricing generations match.
    pub data_generation: AtomicU64,
    /// Serializes corpus scans (single-flight): waiters reuse the fresh result.
    pub corpus_scan: tokio::sync::Mutex<()>,
    pub corpus: Mutex<Option<Arc<CorpusSnapshot>>>,
    pub snapshot_memo: Mutex<SnapshotMemo>,
    trip_detail_memo: Mutex<TripDetailMemo>,
    /// Serializes trip mutations + persistence (start/stop/delete/worker).
    pub trip_ops: Mutex<()>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            active_trip: Mutex::new(None),
            trips: Mutex::new(Vec::new()),
            last_scan_at: Mutex::new(None),
            last_rescan: Mutex::new(None),
            trips_file: Mutex::new(None),
            pricing: Mutex::new(None),
            pricing_generation: AtomicU64::new(0),
            pricing_init: tokio::sync::Mutex::new(()),
            data_generation: AtomicU64::new(0),
            corpus_scan: tokio::sync::Mutex::new(()),
            corpus: Mutex::new(None),
            snapshot_memo: Mutex::new(SnapshotMemo::default()),
            trip_detail_memo: Mutex::new(TripDetailMemo::default()),
            trip_ops: Mutex::new(()),
        }
    }

    pub fn pricing(&self) -> Option<Arc<PricingService>> {
        self.pricing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn pricing_generation(&self) -> u64 {
        self.pricing_generation.load(Ordering::SeqCst)
    }

    /// Coherent pricing snapshot: service and generation are read under the
    /// same lock `set_pricing` updates, so a scan can never tag old pricing
    /// with a newer generation.
    pub fn pricing_and_generation(&self) -> (Option<Arc<PricingService>>, u64) {
        let slot = self.pricing.lock().unwrap_or_else(|e| e.into_inner());
        (
            slot.clone(),
            self.pricing_generation.load(Ordering::SeqCst),
        )
    }

    pub fn set_pricing(&self, service: Arc<PricingService>) {
        let mut slot = self.pricing.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(service);
        self.pricing_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Install the initial on-disk catalog if no refresh swap won the race.
    /// Returns whichever service is now active.
    fn install_pricing_if_none(&self, service: Arc<PricingService>) -> Arc<PricingService> {
        let mut slot = self.pricing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slot.as_ref() {
            return existing.clone();
        }
        *slot = Some(service.clone());
        self.pricing_generation.fetch_add(1, Ordering::SeqCst);
        service
    }

    /// Local-first pricing: never blocks on the network. Loads the on-disk
    /// pricing cache (if present) and returns immediately; if there is no
    /// cache yet, returns None so the first snapshot proceeds with unpriced
    /// rows while the background startup refresh fetches the catalog.
    pub async fn ensure_pricing(&self) -> Option<Arc<PricingService>> {
        if let Some(service) = self.pricing() {
            return Some(service);
        }
        let _init_guard = self.pricing_init.lock().await;
        if let Some(service) = self.pricing() {
            return Some(service);
        }
        let loaded = tokio::task::spawn_blocking(PricingService::load_cached_any_age)
            .await
            .ok()
            .flatten();
        match loaded {
            Some(service) => Some(self.install_pricing_if_none(Arc::new(service))),
            None => None,
        }
    }

    /// Signal that underlying usage data changed (watcher event, forced
    /// rescan). Bumps the data generation; next corpus access rescans once.
    pub fn invalidate_corpus(&self) {
        self.data_generation.fetch_add(1, Ordering::SeqCst);
    }

    fn fresh_corpus(&self) -> Option<Arc<CorpusSnapshot>> {
        let data_generation = self.data_generation.load(Ordering::SeqCst);
        let pricing_generation = self.pricing_generation.load(Ordering::SeqCst);
        let slot = self.corpus.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(snapshot)
                if snapshot.data_generation == data_generation
                    && snapshot.pricing_generation == pricing_generation =>
            {
                Some(snapshot.clone())
            }
            _ => None,
        }
    }

    /// Return the current corpus, scanning once off the async runtime if the
    /// cached revision is missing/stale. Single-flight: concurrent callers for
    /// the same stale revision wait on `corpus_scan` and reuse the fresh
    /// result. Failures are not cached.
    pub async fn ensure_corpus(&self) -> Result<Arc<CorpusSnapshot>, String> {
        self.ensure_corpus_with(|pricing| async move {
            tokio::task::spawn_blocking(move || adapter::scan_corpus_rows_blocking(pricing))
                .await
                .map_err(|e| format!("corpus scan task: {e}"))?
        })
        .await
    }

    async fn ensure_corpus_with<F, Fut>(&self, scan: F) -> Result<Arc<CorpusSnapshot>, String>
    where
        F: FnOnce(Option<Arc<PricingService>>) -> Fut,
        Fut: Future<Output = Result<Vec<adapter::UnifiedRowDTO>, String>>,
    {
        if let Some(snapshot) = self.fresh_corpus() {
            return Ok(snapshot);
        }
        let _scan_guard = self.corpus_scan.lock().await;
        if let Some(snapshot) = self.fresh_corpus() {
            return Ok(snapshot);
        }
        // Tag the corpus with the generations observed at scan start. If the
        // data or pricing changes while the scan runs, the snapshot is stored
        // with its old tag and naturally misses freshness on the next call.
        let data_generation = self.data_generation.load(Ordering::SeqCst);
        let (pricing, pricing_generation) = self.pricing_and_generation();
        let rows = scan(pricing).await?;
        let snapshot = Arc::new(CorpusSnapshot {
            rows: Arc::new(rows),
            data_generation,
            pricing_generation,
            scanned_at: std::time::Instant::now(),
        });
        {
            let mut slot = self.corpus.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(snapshot.clone());
        }
        if let Ok(mut last) = self.last_scan_at.lock() {
            *last = Some(chrono::Utc::now().to_rfc3339());
        }
        Ok(snapshot)
    }

    /// Force a fresh scan by bumping the data generation first, then sharing
    /// the regular single-flight path. Other callers arriving after the bump
    /// reuse this scan instead of triggering a second full scan.
    pub async fn rescan_corpus(&self) -> Result<Arc<CorpusSnapshot>, String> {
        self.invalidate_corpus();
        self.ensure_corpus().await
    }

    /// Return the corpus, forcing a fresh scan when the cached revision is
    /// older than `max_age`. Used by the idle-trip worker as a fallback for
    /// client roots the filesystem watcher doesn't cover, so auto-stop can
    /// never act on arbitrarily stale activity data.
    pub async fn ensure_corpus_recent(
        &self,
        max_age: std::time::Duration,
    ) -> Result<Arc<CorpusSnapshot>, String> {
        if let Some(snapshot) = self.fresh_corpus() {
            if snapshot.scanned_at.elapsed() <= max_age {
                return Ok(snapshot);
            }
        }
        self.rescan_corpus().await
    }

    fn snapshot_memo_get(
        &self,
        key: &SnapshotFilterKey,
        data_generation: u64,
        pricing_generation: u64,
    ) -> Option<UsageSnapshotDTO> {
        let memo = self.snapshot_memo.lock().unwrap_or_else(|e| e.into_inner());
        memo.get(key, data_generation, pricing_generation)
    }

    fn snapshot_memo_put(
        &self,
        key: SnapshotFilterKey,
        data_generation: u64,
        pricing_generation: u64,
        value: UsageSnapshotDTO,
    ) {
        let mut memo = self.snapshot_memo.lock().unwrap_or_else(|e| e.into_inner());
        memo.put(key, data_generation, pricing_generation, value);
    }

    fn trip_detail_memo_get(
        &self,
        key: &TripDetailKey,
        data_generation: u64,
        pricing_generation: u64,
    ) -> Option<TripDetailDTO> {
        let memo = self
            .trip_detail_memo
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        memo.get(key, data_generation, pricing_generation)
    }

    fn trip_detail_memo_put(
        &self,
        key: TripDetailKey,
        data_generation: u64,
        pricing_generation: u64,
        value: TripDetailDTO,
    ) {
        let mut memo = self
            .trip_detail_memo
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        memo.put(key, data_generation, pricing_generation, value);
    }

    /// Serialize trip mutations + persistence. Lock order is always
    /// `trip_ops` → (`trips_file` / `trips` / `active_trip`, one at a time).
    pub fn lock_trip_ops(&self) -> std::sync::MutexGuard<'_, ()> {
        self.trip_ops.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Snapshot the in-memory trip state to disk (best-effort; logs on failure,
/// never fails the calling command). Active trips are healed into the list
/// so the legacy `cmd_trip_start` path (active-only) survives restarts too.
///
/// Locking: callers hold `AppState::trip_ops` for the whole mutation +
/// persist sequence so concurrent mutations cannot interleave and write an
/// older snapshot over a newer trip state. Inside this function, `trips_file`,
/// `trips`, and `active_trip` are locked in SEPARATE scopes (never nested) in
/// the order trips_file → trips → active. Poisoned mutexes are recovered via
/// `into_inner` instead of skipping the persist.
pub fn persist_trips(state: &State<'_, AppState>) {
    let path = match state
        .trips_file
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        Some(p) => p,
        None => return,
    };
    // Snapshot without nesting: each lock is released before the next.
    let trips_snapshot = state
        .trips
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let active_snapshot = state
        .active_trip
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // Heal a legacy active-only trip into the in-memory list (re-check under
    // the lock: two concurrent persists must not push duplicates).
    if let Some(ref a) = active_snapshot {
        if !trips_snapshot.iter().any(|t| t.id == a.id) {
            let mut trips = state
                .trips
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !trips.iter().any(|t| t.id == a.id) {
                trips.push(a.clone());
            }
        }
    }
    // Re-read the (possibly healed) list for the store so disk and memory agree.
    let trips_for_store = state
        .trips
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let store = trips::TripStoreFile {
        trips: trips_for_store,
        active_trip_id: active_snapshot.map(|a| a.id),
    };
    if let Err(e) = trips::save_trips_file(&path, &store) {
        eprintln!("tokentracker: persist trips failed: {e}");
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RescanResultDTO {
    pub scanned_files: i32,
    pub new_records: i32,
    pub took_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveStatusDTO {
    pub watching: bool,
    pub last_scan_at: Option<String>,
    pub pending_files: i32,
    pub errors: Vec<String>,
}

// Frontend trip shapes (src/lib/tauri.ts). Backend stores TripConfig.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TripScopeDTO {
    All,
    Clients { clients: Vec<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StopModeDTO {
    Manual,
    After { hours: f64 },
    Idle { minutes: f64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripDTO {
    pub trip_id: String,
    pub name: String,
    pub scope: TripScopeDTO,
    pub stop: StopModeDTO,
    pub started_at: String,
    pub stopped_at: Option<String>,
    pub stop_reason: Option<String>,
    pub resumed: bool,
    /// True only for the one trip currently held in `active_trip`.
    pub active: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TripDeltaDTO {
    pub tokens: i64,
    pub cost: f64,
    pub messages: i32,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TripClientDTO {
    pub client: String,
    pub tokens: i64,
    pub cost: f64,
    pub messages: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TripTotalsDTO {
    pub tokens: i64,
    pub cost: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TripBaselineDTO {
    pub totals: TripTotalsDTO,
    pub by_model: Vec<adapter::ModelRowDTO>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeletedTripDTO {
    pub trip_id: String,
    pub was_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TripDetailDTO {
    pub trip: TripDTO,
    pub baseline: TripBaselineDTO,
    pub deltas: TripDeltaDTO,
    pub models: Vec<adapter::ModelRowDTO>,
    pub clients: Vec<TripClientDTO>,
    pub sessions: i32,
    pub duration_ms: i64,
    pub top_model: Option<String>,
    pub peak_day: Option<adapter::DailyDTO>,
    pub daily: Vec<adapter::DailyDTO>,
}

fn ms_to_rfc3339(ms: i64) -> String {
    use chrono::{DateTime, Utc};
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339())
        .unwrap_or_default()
}

fn config_to_dto(t: &TripConfig, active: bool) -> TripDTO {
    let scope = match &t.clients {
        None => TripScopeDTO::All,
        Some(c) if c.is_empty() => TripScopeDTO::All,
        Some(c) => TripScopeDTO::Clients {
            clients: c.clone(),
        },
    };
    let stop_mode: StopModeDTO = match t.stop_mode.as_str() {
        "after" => StopModeDTO::After {
            hours: t.stop_after_ms.unwrap_or(0) as f64 / 3_600_000.0,
        },
        "idle" => StopModeDTO::Idle {
            minutes: t.idle_after_ms.unwrap_or(0) as f64 / 60_000.0,
        },
        _ => StopModeDTO::Manual,
    };
    TripDTO {
        trip_id: t.id.clone(),
        name: t.name.clone(),
        scope,
        stop: stop_mode,
        started_at: ms_to_rfc3339(t.started_at_ms),
        stopped_at: t.ended_at_ms.map(ms_to_rfc3339),
        stop_reason: t.stop_reason.clone(),
        resumed: t.resumed,
        active,
    }
}

/// Validate YYYY-MM-DD, return normalized or Err. None passes through.
fn validate_date_arg(v: Option<String>, name: &str) -> Result<Option<String>, String> {
    match v {
        None => Ok(None),
        Some(s) => {
            let t = s.trim().to_string();
            if t.is_empty() {
                return Ok(None);
            }
            if chrono::NaiveDate::parse_from_str(&t, "%Y-%m-%d").is_err() {
                return Err(format!("invalid {name}: expected YYYY-MM-DD"));
            }
            Ok(Some(t))
        }
    }
}

/// Sanitize `clients`: trim, drop empties, dedupe/sort, cap length.
fn sanitize_clients(v: Option<Vec<String>>) -> Option<Vec<String>> {
    match v {
        None => None,
        Some(list) => {
            let mut set = std::collections::BTreeSet::new();
            for c in list {
                let t = c.trim().to_ascii_lowercase();
                if t.is_empty() || t.len() > 32 {
                    continue;
                }
                if t.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
                {
                    set.insert(t);
                }
            }
            let out: Vec<String> = set.into_iter().take(16).collect();
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
    }
}

/// `home` override is legacy/dev-only. Only allow paths inside the real home
/// dir; reject `..`, absolute escapes, and symlinks outside the allowlist.
/// `None` (default scan) is always allowed.
fn sanitize_home(home: Option<String>) -> Result<Option<String>, String> {
    let Some(h) = home else { return Ok(None) };
    let t = h.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let requested = PathBuf::from(t);
    // Reject `..` components outright (no canonicalization games).
    if requested
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("invalid home: parent-dir escapes are not allowed".to_string());
    }
    let base = dirs::home_dir().ok_or_else(|| "home dir unavailable".to_string())?;
    let canon_base = base.canonicalize().unwrap_or(base.clone());
    // Only absolute paths inside home, or bare relative subpaths of home.
    let candidate = if requested.is_absolute() {
        requested
    } else {
        base.join(requested)
    };
    let canon_candidate = candidate.canonicalize().unwrap_or(candidate);
    if !canon_candidate.starts_with(&canon_base) {
        return Err("invalid home: must be inside the user home directory".to_string());
    }
    Ok(Some(canon_candidate.to_string_lossy().to_string()))
}

fn validate_trip_name(name: &str) -> Result<String, String> {
    let t = name.trim();
    if t.is_empty() {
        return Err("trip name is required".to_string());
    }
    // Count Unicode scalar values, not UTF-8 bytes.
    if t.chars().count() > 80 {
        return Err("trip name must be ≤80 chars".to_string());
    }
    Ok(t.to_string())
}

/// Error returned whenever a second focus session is attempted.
const ACTIVE_TRIP_ERR: &str = "A focus session is already running. Stop it first.";

/// Monotonic suffix, so two starts in the same millisecond never collide.
static TRIP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Unique `trip-<millis>-<seq>` id, checked against existing ids (a restart can
/// reset the process-local sequence, so a disk id could theoretically match).
fn generate_trip_id(trips: &[TripConfig], now_ms: i64) -> String {
    loop {
        let seq = TRIP_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("trip-{now_ms}-{seq}");
        if !trips.iter().any(|t| t.id == id) {
            return id;
        }
    }
}

/// Validate + append a new running trip. Rejects when any trip is already
/// running (`active` or an orphan in the list), enforcing one session at a time.
/// The caller owns the trips lock, so the list check and push are atomic.
fn begin_trip(
    trips: &mut Vec<TripConfig>,
    active: &Option<TripConfig>,
    name: String,
    scope: TripScopeDTO,
    stop: StopModeDTO,
) -> Result<TripConfig, String> {
    if active.is_some() || trips.iter().any(|t| t.ended_at_ms.is_none()) {
        return Err(ACTIVE_TRIP_ERR.to_string());
    }
    let clients = match scope {
        TripScopeDTO::All => None,
        TripScopeDTO::Clients { clients } => Some(clients),
    };
    let (stop_mode, stop_after_ms, idle_after_ms) = match stop {
        StopModeDTO::Manual => ("manual".to_string(), None, None),
        StopModeDTO::After { hours } => (
            "after".to_string(),
            Some((hours * 3_600_000.0) as i64),
            None,
        ),
        StopModeDTO::Idle { minutes } => (
            "idle".to_string(),
            None,
            Some((minutes * 60_000.0) as i64),
        ),
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let id = generate_trip_id(trips, now_ms);
    let trip =
        trip_started_now_with_mode(id, name, clients, stop_mode, stop_after_ms, idle_after_ms);
    trips.push(trip.clone());
    Ok(trip)
}

/// Mark `trip_id` stopped in the list. Returns the DTO (always `active: false`)
/// and whether the trip actually transitioned from running to stopped.
/// Re-stopping an already-closed trip is a no-op: the original end time and
/// reason are preserved and no duplicate event should be emitted.
fn stop_trip_in_list(
    trips: &mut [TripConfig],
    trip_id: &str,
    reason: Option<String>,
) -> Result<(TripDTO, bool), String> {
    let trip = trips
        .iter_mut()
        .find(|t| t.id == trip_id)
        .ok_or_else(|| format!("trip not found: {trip_id}"))?;
    let was_running = trip.ended_at_ms.is_none();
    if was_running {
        *trip = trip_stop_now(trip.clone(), reason);
    }
    Ok((config_to_dto(trip, false), was_running))
}

/// Remove `trip_id` from the list. Returns the removed trip.
/// Missing ids error with the user-facing "Focus session not found." message.
fn delete_trip_in_list(trips: &mut Vec<TripConfig>, trip_id: &str) -> Result<TripConfig, String> {
    let pos = trips
        .iter()
        .position(|t| t.id == trip_id)
        .ok_or_else(|| "Focus session not found.".to_string())?;
    Ok(trips.remove(pos))
}

/// Clear `active` when it holds `trip_id`. Returns whether it was active.
fn clear_active_if_matches(active: &mut Option<TripConfig>, trip_id: &str) -> bool {
    if active.as_ref().map(|a| a.id.as_str()) == Some(trip_id) {
        *active = None;
        true
    } else {
        false
    }
}

/// Build the full detail payload from already-parsed rows. Pure apart from
/// `now_ms`, so stats aggregation is unit-testable without a Tauri app.
fn build_trip_detail(
    trip: &TripConfig,
    active: bool,
    rows: &[adapter::UnifiedRowDTO],
    now_ms: i64,
) -> TripDetailDTO {
    // Session-scoped rollups over rows matching the trip (client scope +
    // effective timestamp window). No row cloning: rows come from the shared
    // corpus cache and are already model-normalized.
    let session_snapshot = adapter::aggregate_rows_where(
        rows,
        |r| trips::row_matches_trip(r, trip),
        false,
    );

    // Baseline: everything for the same client scope strictly before the trip
    // start (effective timestamp <= started_at_ms - 1).
    let baseline_end = trip.started_at_ms.saturating_sub(1);
    let baseline_snapshot = adapter::aggregate_rows_where(
        rows,
        |r| {
            trips::client_in_trip_scope(&r.client, trip.clients.as_deref())
                && trips::row_in_trip_window(r, i64::MIN, Some(baseline_end))
        },
        false,
    );
    let baseline = TripBaselineDTO {
        totals: TripTotalsDTO {
            tokens: baseline_snapshot.total_tokens,
            cost: baseline_snapshot.total_cost,
        },
        by_model: baseline_snapshot.models,
    };

    // Per-stream sums over the trip window. Saturating adds keep corrupt rows
    // from wrapping; non-finite/negative costs contribute zero.
    let mut deltas = TripDeltaDTO::default();
    let mut client_map: BTreeMap<String, TripClientDTO> = BTreeMap::new();
    let mut session_keys: HashSet<(String, String)> = HashSet::new();
    for r in rows {
        if !trips::row_matches_trip(r, trip) {
            continue;
        }
        let row_tokens = r
            .input
            .saturating_add(r.output)
            .saturating_add(r.cache_read)
            .saturating_add(r.cache_write)
            .saturating_add(r.reasoning);
        let row_cost = if r.cost.is_finite() && r.cost >= 0.0 {
            r.cost
        } else {
            0.0
        };
        let row_messages = r.message_count.max(0);

        deltas.tokens = deltas.tokens.saturating_add(row_tokens);
        deltas.cost += row_cost;
        deltas.messages = deltas.messages.saturating_add(row_messages);
        deltas.input = deltas.input.saturating_add(r.input);
        deltas.output = deltas.output.saturating_add(r.output);
        deltas.cache_read = deltas.cache_read.saturating_add(r.cache_read);
        deltas.cache_write = deltas.cache_write.saturating_add(r.cache_write);
        deltas.reasoning = deltas.reasoning.saturating_add(r.reasoning);

        let entry = client_map
            .entry(r.client.clone())
            .or_insert_with(|| TripClientDTO {
                client: r.client.clone(),
                tokens: 0,
                cost: 0.0,
                messages: 0,
            });
        entry.tokens = entry.tokens.saturating_add(row_tokens);
        entry.cost += row_cost;
        entry.messages = entry.messages.saturating_add(row_messages);

        if !r.session_id.is_empty() {
            session_keys.insert((r.client.clone(), r.session_id.clone()));
        }
    }
    let mut clients: Vec<TripClientDTO> = client_map.into_values().collect();
    clients.sort_by(|a, b| {
        b.tokens
            .cmp(&a.tokens)
            .then_with(|| b.cost.total_cmp(&a.cost))
            .then_with(|| a.client.cmp(&b.client))
    });

    // `aggregate_rows_where` sorts models by cost desc (ties by model/provider),
    // so the first row is the dominant model. Keep the daily rollup from the
    // same aggregation so daily/peak agree with models.
    let models = session_snapshot.models;
    let top_model = models.first().map(|m| m.model.clone());
    let daily = session_snapshot.daily;
    // Max tokens, earliest date wins ties (daily is BTreeMap-ordered by date).
    let peak_day = daily
        .iter()
        .max_by(|a, b| a.tokens.cmp(&b.tokens).then_with(|| b.date.cmp(&a.date)))
        .cloned();

    let end_ms = trip.ended_at_ms.unwrap_or(now_ms);
    let duration_ms = end_ms.saturating_sub(trip.started_at_ms).max(0);

    TripDetailDTO {
        trip: config_to_dto(trip, active),
        baseline,
        deltas,
        models,
        clients,
        sessions: session_keys.len() as i32,
        duration_ms,
        top_model,
        peak_day,
        daily,
    }
}

// ---------------------------------------------------------------------------
// Commands (names must match src/lib/tauri.ts)
// ---------------------------------------------------------------------------

/// Scan local clients and return a usage snapshot.
#[tauri::command]
async fn cmd_scan(
    state: State<'_, AppState>,
    home: Option<String>,
    clients: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
) -> Result<UsageSnapshotDTO, String> {
    let home = sanitize_home(home)?;
    let since = validate_date_arg(since, "since")?;
    let until = validate_date_arg(until, "until")?;
    if let (Some(s), Some(u)) = (since.as_deref(), until.as_deref()) {
        if s > u {
            return Err("since must be <= until".to_string());
        }
    }
    let clients = sanitize_clients(clients);
    state.ensure_pricing().await;

    // Legacy/dev `home` override bypasses the default-home corpus cache.
    if home.is_some() {
        let pricing = state.pricing();
        return parse_to_snapshot_async(home, clients, since, until, pricing).await;
    }

    let corpus = state.ensure_corpus().await?;
    let filter = SnapshotFilterKey::normalized(clients, since, until);
    let rows = corpus.rows.clone();
    tokio::task::spawn_blocking(move || {
        aggregate_rows_filtered(
            &rows,
            filter.clients.as_deref(),
            filter.since.as_deref(),
            filter.until.as_deref(),
            true,
        )
    })
    .await
    .map_err(|e| format!("snapshot aggregation failed: {e}"))
}

/// Frontend alias: get_usage_snapshot
#[tauri::command]
async fn get_usage_snapshot(
    state: State<'_, AppState>,
    clients: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
) -> Result<UsageSnapshotDTO, String> {
    let since = validate_date_arg(since, "since")?;
    let until = validate_date_arg(until, "until")?;
    if let (Some(s), Some(u)) = (since.as_deref(), until.as_deref()) {
        if s > u {
            return Err("since must be <= until".to_string());
        }
    }
    let clients = sanitize_clients(clients);
    state.ensure_pricing().await;
    let corpus = state.ensure_corpus().await?;
    let filter_key = SnapshotFilterKey::normalized(clients, since, until);
    let data_generation = corpus.data_generation;
    let pricing_generation = corpus.pricing_generation;

    if let Some(snapshot) =
        state.snapshot_memo_get(&filter_key, data_generation, pricing_generation)
    {
        return Ok(snapshot);
    }

    let rows = corpus.rows.clone();
    let filter = filter_key.clone();
    let mut snapshot = tokio::task::spawn_blocking(move || {
        aggregate_rows_filtered(
            &rows,
            filter.clients.as_deref(),
            filter.since.as_deref(),
            filter.until.as_deref(),
            false,
        )
    })
    .await
    .map_err(|e| format!("snapshot aggregation failed: {e}"))?;

    // Cap IPC payload: sessions/projects unbounded blow up the webview.
    // Keep top 500 sessions + all projects (projects are small); rows cleared.
    if snapshot.sessions.len() > 500 {
        snapshot.sessions.truncate(500);
    }
    if snapshot.projects.len() > 500 {
        snapshot.projects.truncate(500);
    }
    // Frontend uses daily/models/sessions/projects rollups; omit the 30k+ raw rows over IPC.
    snapshot.rows.clear();
    state.snapshot_memo_put(
        filter_key,
        data_generation,
        pricing_generation,
        snapshot.clone(),
    );
    Ok(snapshot)
}

#[tauri::command]
async fn rescan_now(state: State<'_, AppState>) -> Result<RescanResultDTO, String> {
    // Server-side 5s debounce: reject concurrent manual scans while reserving
    // the slot up front. Restore the previous stamp on failure so a failed
    // scan never blocks immediate retries.
    let previous_stamp = {
        let mut slot = state
            .last_rescan
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        let now = std::time::Instant::now();
        if let Some(prev) = *slot {
            if now.duration_since(prev).as_secs() < 5 {
                return Err("rescan debounced: try again in a few seconds".to_string());
            }
        }
        let previous = *slot;
        *slot = Some(now);
        previous
    };
    let t0 = std::time::Instant::now();
    state.ensure_pricing().await;
    // Force a fresh scan (bumps data generation); the result stays cached so
    // the frontend's follow-up get_usage_snapshot does not scan a second time.
    let corpus = match state.rescan_corpus().await {
        Ok(corpus) => corpus,
        Err(err) => {
            if let Ok(mut slot) = state.last_rescan.lock() {
                *slot = previous_stamp;
            }
            return Err(err);
        }
    };
    if let Ok(mut slot) = state.last_rescan.lock() {
        *slot = Some(std::time::Instant::now());
    }
    Ok(RescanResultDTO {
        scanned_files: corpus.rows.len() as i32,
        // Incremental delta tracking is not implemented; report rows scanned
        // via `scanned_files` and keep `new_records` honest (unknown = 0).
        new_records: 0,
        took_ms: t0.elapsed().as_millis() as i64,
    })
}

#[tauri::command]
async fn get_live_status(
    state: State<'_, AppState>,
    watcher: State<'_, watcher::WatcherState>,
) -> Result<LiveStatusDTO, String> {
    let last = state
        .last_scan_at
        .lock()
        .map(|g| g.clone())
        .unwrap_or(None);
    Ok(LiveStatusDTO {
        watching: watcher.running.load(Ordering::SeqCst),
        last_scan_at: last,
        pending_files: watcher.pending.lock().map(|p| *p).unwrap_or(0),
        errors: watcher.errors.lock().map(|e| e.clone()).unwrap_or_default(),
    })
}

/// Start a trip (bounded observation window). Stores it as the active trip.
/// Rejects when another trip is already running.
#[tauri::command]
fn cmd_trip_start(
    state: State<'_, AppState>,
    id: String,
    name: String,
    clients: Option<Vec<String>>,
    stop_mode: Option<String>,
    stop_after_ms: Option<i64>,
    idle_after_ms: Option<i64>,
) -> Result<TripConfig, String> {
    let op = state.lock_trip_ops();
    {
        let active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        if active.is_some() {
            return Err(ACTIVE_TRIP_ERR.to_string());
        }
    }
    {
        let trips = state
            .trips
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        if trips.iter().any(|t| t.ended_at_ms.is_none()) {
            return Err(ACTIVE_TRIP_ERR.to_string());
        }
        if trips.iter().any(|t| t.id == id) {
            return Err(format!("trip id already exists: {id}"));
        }
    }
    let trip = trip_started_now_with_mode(
        id,
        name,
        clients,
        stop_mode.unwrap_or_else(|| "manual".to_string()),
        stop_after_ms,
        idle_after_ms,
    );
    let _baseline = capture_baseline(&trip);
    *state
        .active_trip
        .lock()
        .map_err(|e| format!("trip state poisoned: {e}"))? = Some(trip.clone());
    persist_trips(&state);
    drop(op);
    Ok(trip)
}

/// Stop the active trip, if any. Also closes the matching `trips` entry so a
/// restart can't resurrect it, persists, and emits `trip://stopped`.
#[tauri::command]
fn cmd_trip_stop(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    reason: Option<String>,
) -> Result<Option<TripConfig>, String> {
    let op = state.lock_trip_ops();
    let stopped = {
        let mut active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        active.take().map(|t| trip_stop_now(t, reason))
    };
    let stopped = match stopped {
        Some(t) => t,
        None => return Ok(None),
    };
    // Mirror the final state into the trip list (separate lock scope: never
    // nested with `active_trip`). Legacy active-only entries are pushed so the
    // stopped trip is persisted instead of disappearing.
    {
        let mut trips = state
            .trips
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        match trips.iter_mut().find(|t| t.id == stopped.id) {
            Some(t) => {
                // Preserve an end time that won a race (e.g. worker/manual).
                if t.ended_at_ms.is_none() {
                    *t = stopped.clone();
                }
            }
            None => trips.push(stopped.clone()),
        }
    }
    persist_trips(&state);
    drop(op);
    let event_reason = stopped
        .stop_reason
        .clone()
        .unwrap_or_else(|| "manual".to_string());
    let _ = app.emit(
        "trip://stopped",
        serde_json::json!({ "trip_id": stopped.id, "reason": event_reason }),
    );
    Ok(Some(stopped))
}

// --- Frontend trip API (src/lib/tauri.ts) ---

#[tauri::command]
fn list_trips(state: State<'_, AppState>) -> Result<Vec<TripDTO>, String> {
    // Hold the trip op lock so the active flag snapshot is consistent with
    // in-flight start/stop/delete mutations (locks are never nested).
    let _op = state.lock_trip_ops();
    let active_id = {
        let active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        active.as_ref().map(|t| t.id.clone())
    };
    let trips = state
        .trips
        .lock()
        .map_err(|e| format!("trip state poisoned: {e}"))?;
    Ok(trips
        .iter()
        .map(|t| config_to_dto(t, active_id.as_deref() == Some(t.id.as_str())))
        .collect())
}

#[tauri::command]
fn start_trip(
    state: State<'_, AppState>,
    name: String,
    scope: TripScopeDTO,
    stop: StopModeDTO,
) -> Result<TripDTO, String> {
    let name = validate_trip_name(&name)?;
    // Sanitize scope clients + clamp stop durations.
    let scope = match scope {
        TripScopeDTO::All => TripScopeDTO::All,
        TripScopeDTO::Clients { clients } => {
            let clean = sanitize_clients(Some(clients)).unwrap_or_default();
            if clean.is_empty() {
                return Err("at least one valid client is required".to_string());
            }
            TripScopeDTO::Clients { clients: clean }
        }
    };
    let stop = match stop {
        StopModeDTO::After { hours } if !(0.5..=168.0).contains(&hours) => {
            return Err("after hours must be 0.5–168".to_string());
        }
        StopModeDTO::Idle { minutes } if !(5.0..=480.0).contains(&minutes) => {
            return Err("idle minutes must be 5–480".to_string());
        }
        s => s,
    };
    let op = state.lock_trip_ops();
    let active_snapshot = {
        let active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        active.clone()
    };
    let trip = {
        let mut trips = state
            .trips
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        begin_trip(&mut trips, &active_snapshot, name, scope, stop)?
    };
    {
        let mut active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        *active = Some(trip.clone());
    }
    persist_trips(&state);
    drop(op);
    Ok(config_to_dto(&trip, true))
}

#[tauri::command]
fn stop_trip(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    trip_id: String,
) -> Result<TripDTO, String> {
    let op = state.lock_trip_ops();
    let (dto, newly_stopped) = {
        let mut trips = state
            .trips
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        stop_trip_in_list(&mut trips, &trip_id, Some("manual".to_string()))?
    };
    {
        let mut active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        clear_active_if_matches(&mut active, &trip_id);
    }
    persist_trips(&state);
    drop(op);
    // Only emit on a running → stopped transition so a repeated stop is
    // idempotent and does not duplicate toasts/refetches.
    if newly_stopped {
        let _ = app.emit(
            "trip://stopped",
            serde_json::json!({ "trip_id": trip_id, "reason": "manual" }),
        );
    }
    Ok(dto)
}

#[tauri::command]
fn delete_trip(state: State<'_, AppState>, trip_id: String) -> Result<DeletedTripDTO, String> {
    let op = state.lock_trip_ops();
    {
        let mut trips = state
            .trips
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        delete_trip_in_list(&mut trips, &trip_id)?;
    }
    let was_active = {
        let mut active = state
            .active_trip
            .lock()
            .map_err(|e| format!("trip state poisoned: {e}"))?;
        clear_active_if_matches(&mut active, &trip_id)
    };
    persist_trips(&state);
    drop(op);
    Ok(DeletedTripDTO {
        trip_id,
        was_active,
    })
}

#[tauri::command]
async fn get_trip(state: State<'_, AppState>, trip_id: String) -> Result<TripDetailDTO, String> {
    let tid = trip_id.trim().to_string();
    if tid.is_empty() || tid.len() > 64 {
        return Err("invalid trip_id".to_string());
    }
    let (trip, is_active) = {
        let _op = state.lock_trip_ops();
        let trip = {
            let trips = state
                .trips
                .lock()
                .map_err(|e| format!("trip state poisoned: {e}"))?;
            trips
                .iter()
                .find(|t| t.id == tid)
                .cloned()
                .ok_or_else(|| format!("trip not found: {tid}"))?
        };
        let is_active = {
            let active = state
                .active_trip
                .lock()
                .map_err(|e| format!("trip state poisoned: {e}"))?;
            active.as_ref().map(|a| a.id.as_str()) == Some(tid.as_str())
        };
        (trip, is_active)
    };

    // Use the shared corpus cache instead of rescanning all history.
    state.ensure_pricing().await;
    let corpus = state.ensure_corpus().await?;
    let data_generation = corpus.data_generation;
    let pricing_generation = corpus.pricing_generation;
    let cache_key = TripDetailKey {
        trip_id: trip.id.clone(),
        started_at_ms: trip.started_at_ms,
        ended_at_ms: trip.ended_at_ms,
        clients: trip.clients.clone(),
        is_active,
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Some(mut detail) =
        state.trip_detail_memo_get(&cache_key, data_generation, pricing_generation)
    {
        // Active trips keep ticking: update only the elapsed duration and DTO
        // without re-aggregating history.
        detail.trip = config_to_dto(&trip, is_active);
        detail.duration_ms = trip
            .ended_at_ms
            .unwrap_or(now_ms)
            .saturating_sub(trip.started_at_ms)
            .max(0);
        return Ok(detail);
    }

    let rows = corpus.rows.clone();
    let trip_for_scan = trip.clone();
    let detail = tokio::task::spawn_blocking(move || {
        build_trip_detail(&trip_for_scan, is_active, &rows, now_ms)
    })
    .await
    .map_err(|e| format!("trip detail task: {e}"))?;
    state.trip_detail_memo_put(
        cache_key,
        data_generation,
        pricing_generation,
        detail.clone(),
    );
    Ok(detail)
}

// ---------------------------------------------------------------------------
// App entry
// ---------------------------------------------------------------------------

const PRICING_REFRESH_SECS: u64 = 3 * 60 * 60;

fn pricing_refresh_interval() -> std::time::Duration {
    // Test hook: a short interval lets the integration test exercise the swap
    // without waiting three hours.
    std::env::var("TOKENTRACKER_PRICING_REFRESH_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(PRICING_REFRESH_SECS))
}

const PRICING_CACHE_FILENAMES: [&str; 3] = [
    "pricing-litellm.json",
    "pricing-openrouter.json",
    "pricing-models-dev.json",
];
const PRICING_CACHE_TTL_SECS: u64 = 3600;

/// True when any of the three on-disk pricing cache files is missing, empty,
/// or older than tokscale-core's 1-hour TTL. Also verifies each file still
/// parses and is within tokscale-core's own freshness check (`load_cached`), so
/// a corrupt/future-stamped file with a fresh mtime still triggers a refresh.
fn pricing_cache_is_stale() -> bool {
    let now = std::time::SystemTime::now();
    let metadata_stale = PRICING_CACHE_FILENAMES.iter().any(|filename| {
        let path = tokscale_core::pricing::cache::get_cache_path(filename);
        match std::fs::metadata(&path) {
            Ok(meta) => {
                if meta.len() == 0 {
                    return true;
                }
                match meta.modified() {
                    Ok(modified) => match now.duration_since(modified) {
                        Ok(age) => age.as_secs() > PRICING_CACHE_TTL_SECS,
                        Err(_) => true,
                    },
                    Err(_) => true,
                }
            }
            Err(_) => true,
        }
    });
    if metadata_stale {
        return true;
    }
    tokscale_core::pricing::litellm::load_cached().is_none()
        || tokscale_core::pricing::openrouter::load_cached().is_none()
        || tokscale_core::pricing::models_dev::load_cached().is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PricingFingerprint(u64);

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= byte as u64;
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn hash_u64(hash: &mut u64, value: u64) {
    hash_bytes(hash, &value.to_le_bytes());
}

fn hash_rate(hash: &mut u64, rate: Option<f64>) {
    match rate {
        Some(value) => {
            hash_u64(hash, 1);
            hash_u64(hash, value.to_bits());
        }
        None => hash_u64(hash, 0),
    }
}

fn hash_model_pricing(hash: &mut u64, pricing: &tokscale_core::pricing::ModelPricing) {
    for rate in [
        pricing.input_cost_per_token,
        pricing.input_cost_per_token_above_100k_tokens,
        pricing.input_cost_per_token_above_128k_tokens,
        pricing.input_cost_per_token_above_200k_tokens,
        pricing.input_cost_per_token_above_256k_tokens,
        pricing.input_cost_per_token_above_272k_tokens,
        pricing.output_cost_per_token,
        pricing.output_cost_per_token_above_100k_tokens,
        pricing.output_cost_per_token_above_128k_tokens,
        pricing.output_cost_per_token_above_200k_tokens,
        pricing.output_cost_per_token_above_256k_tokens,
        pricing.output_cost_per_token_above_272k_tokens,
        pricing.cache_creation_input_token_cost,
        pricing.cache_creation_input_token_cost_above_100k_tokens,
        pricing.cache_creation_input_token_cost_above_200k_tokens,
        pricing.cache_creation_input_token_cost_above_1hr,
        pricing.cache_creation_input_token_cost_above_1hr_above_100k_tokens,
        pricing.cache_creation_input_token_cost_above_1hr_above_200k_tokens,
        pricing.cache_read_input_token_cost,
        pricing.cache_read_input_token_cost_above_100k_tokens,
        pricing.cache_read_input_token_cost_above_200k_tokens,
        pricing.cache_read_input_token_cost_above_272k_tokens,
    ] {
        hash_rate(hash, rate);
    }
}

fn hash_pricing_map(
    hash: &mut u64,
    map: Option<&HashMap<String, tokscale_core::pricing::ModelPricing>>,
) {
    match map {
        None => hash_u64(hash, 0),
        Some(entries) => {
            hash_u64(hash, 1);
            hash_u64(hash, entries.len() as u64);
            let mut keys: Vec<&String> = entries.keys().collect();
            keys.sort();
            for key in keys {
                hash_bytes(hash, key.as_bytes());
                hash_bytes(hash, &[0xff]);
                if let Some(pricing) = entries.get(key) {
                    hash_model_pricing(hash, pricing);
                }
            }
        }
    }
}

/// Semantic fingerprint of the on-disk pricing catalog (sorted keys + rates).
/// Excludes the cache file's embedded write timestamp so a successful refetch
/// of identical data compares equal and does not trigger a rescan.
fn pricing_cache_fingerprint() -> Option<PricingFingerprint> {
    let litellm_data = tokscale_core::pricing::litellm::load_cached_any_age();
    let openrouter_data = tokscale_core::pricing::openrouter::load_cached_any_age();
    let models_dev_data = tokscale_core::pricing::models_dev::load_cached_any_age();
    if litellm_data.is_none() && openrouter_data.is_none() && models_dev_data.is_none() {
        return None;
    }
    let mut hash = 0xcbf29ce484222325u64;
    hash_pricing_map(&mut hash, litellm_data.as_ref());
    hash_bytes(&mut hash, b"|openrouter|");
    hash_pricing_map(&mut hash, openrouter_data.as_ref());
    hash_bytes(&mut hash, b"|models-dev|");
    hash_pricing_map(&mut hash, models_dev_data.as_ref());
    Some(PricingFingerprint(hash))
}

/// Refresh pricing while the app stays open. The helper is a fresh process, so
/// `tokscale-core` re-checks its 1-hour on-disk TTL instead of the in-process
/// `OnceCell` pinning the startup catalog forever.
fn start_pricing_refresh(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut first = true;
        loop {
            if first {
                first = false;
                // Startup: if the on-disk catalog is stale/missing, refresh in
                // the background right away. First snapshots never wait on it.
                let stale = tokio::task::spawn_blocking(pricing_cache_is_stale)
                    .await
                    .unwrap_or(true);
                if stale {
                    if let Err(err) = refresh_pricing(&app).await {
                        eprintln!("tokentracker: initial pricing refresh failed: {err}");
                    }
                    continue;
                }
            }
            tokio::time::sleep(pricing_refresh_interval()).await;
            // Jitter ±5min to avoid thundering when many clients restart together.
            let jitter = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() % 600)
                .unwrap_or(0) as i64
                - 300)
            .max(0) as u64;
            tokio::time::sleep(std::time::Duration::from_secs(jitter)).await;
            if let Err(err) = refresh_pricing(&app).await {
                eprintln!("tokentracker: pricing refresh failed: {err}");
                tokio::time::sleep(std::time::Duration::from_secs(30 * 60)).await;
            }
        }
    });
}

async fn refresh_pricing(app: &tauri::AppHandle) -> Result<(), String> {
    let before = tokio::task::spawn_blocking(pricing_cache_fingerprint)
        .await
        .map_err(|e| format!("pricing fingerprint task: {e}"))?;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let status = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .arg("--refresh-pricing")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    })
    .await
    .map_err(|e| format!("refresh task: {e}"))?
    .map_err(|e| format!("refresh helper: {e}"))?;

    if !status.success() {
        return Err(format!("refresh helper exited with {status}"));
    }

    let after = tokio::task::spawn_blocking(pricing_cache_fingerprint)
        .await
        .map_err(|e| format!("pricing fingerprint task: {e}"))?;
    if after.is_none() {
        return Err("refresh produced no cached pricing".to_string());
    }
    if after == before {
        // No-op refresh: catalog unchanged, so do not swap pricing, bump the
        // pricing generation, or emit usage://updated (would force a rescan).
        eprintln!("tokentracker: pricing catalog unchanged; skipping swap");
        return Ok(());
    }

    let service = tokio::task::spawn_blocking(PricingService::load_cached_any_age)
        .await
        .map_err(|e| format!("pricing cache load task: {e}"))?
        .ok_or_else(|| "refresh produced no cached pricing".to_string())?;
    let has_data = service.has_pricing_data();
    app.state::<AppState>().set_pricing(Arc::new(service));
    // Reuse the watcher channel: the dashboard refetches and recomputes costs
    // with the new catalog.
    let _ = app.emit("usage://updated", ());
    eprintln!("tokentracker: pricing catalog refreshed (has_data={has_data})");
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_process::init())
        .manage(window_state::WindowSession::default())
        .manage(AppState::new())
        .manage(watcher::WatcherState::default())
        .setup(|app| {
            // Restore geometry while the window is still hidden (`visible:
            // false` in tauri.conf.json) WITHOUT showing it; the frontend
            // shows after first paint. A ~2s fallback guarantees the app can
            // never remain invisible if the frontend fails.
            if let Err(err) = window_state::init(app.handle()) {
                eprintln!("tokentracker: window state init failed: {err}");
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                }
            }
            let fallback_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                window_state::fallback_show(&fallback_app);
            });

            // Resolve + seed persisted trips BEFORE the worker starts, so a
            // trip left running across a restart resumes with its full window
            // (rows live in agent logs on disk; deltas recompute over them).
            // Idle trips reconcile via the worker's first scan (~60s).
            // `reconcile_on_startup` heals stale active ids (clears dangling
            // ids, promotes the newest survivor) and retroactively closes
            // `after` trips at their deadline, so the in-memory seed below
            // never resurrects a trip that already expired while closed.
            if let Ok(dir) = app.path().app_data_dir() {
                let path = dir.join("trips.json");
                // Recover (don't skip) on poisoned mutex: skipping would boot
                // with empty trips while valid data sits on disk.
                // NOTE: `app.state()` returns a temporary guard, so bind it
                // first — locking through the temporary directly drops it
                // while the `MutexGuard` still borrows from it (E0716).
                let app_state = app.state::<AppState>();
                {
                    let mut slot = app_state
                        .trips_file
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *slot = Some(path.clone());
                }
                let op = app_state.lock_trip_ops();
                let mut store = trips::load_trips_file(&path);
                if trips::reconcile_on_startup(&mut store, chrono::Utc::now().timestamp_millis()) {
                    let _ = trips::save_trips_file(&path, &store);
                }
                // `reconcile` guarantees `active_trip_id` (when Some) points
                // at a still-running trip, so this lookup can't resurrect a
                // closed/stale id.
                let active = store
                    .active_trip_id
                    .as_ref()
                    .and_then(|id| store.trips.iter().find(|t| t.id == *id).cloned());
                {
                    let mut trips = app_state
                        .trips
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *trips = store.trips;
                }
                {
                    let mut slot = app_state
                        .active_trip
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *slot = active;
                }
                drop(op);
            }
            watcher::start_watcher(app.handle().clone());
            trip_worker::start_trip_worker(app.handle().clone());
            start_pricing_refresh(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            cmd_scan,
            get_usage_snapshot,
            rescan_now,
            get_live_status,
            cmd_trip_start,
            cmd_trip_stop,
            list_trips,
            start_trip,
            stop_trip,
            delete_trip,
            get_trip,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tokentracker")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
                if let Some(window) = app.get_webview_window("main") {
                    window_state::save_window_state(app, &window);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use adapter::UnifiedRowDTO;

    fn trip(started: i64, ended: Option<i64>) -> TripConfig {
        TripConfig {
            id: "t".into(),
            name: "Test".into(),
            clients: None,
            started_at_ms: started,
            ended_at_ms: ended,
            stop_mode: "manual".into(),
            stop_after_ms: None,
            idle_after_ms: None,
            stop_reason: None,
            resumed: false,
        }
    }

    fn row(ts: i64) -> UnifiedRowDTO {
        UnifiedRowDTO {
            client: "claude".into(),
            model: "opus".into(),
            provider: "anthropic".into(),
            session_id: "s".into(),
            workspace_key: None,
            workspace_label: None,
            session_title: None,
            agent: None,
            timestamp: ts,
            date: "2026-01-02".into(),
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
            cost: 0.0,
            message_count: 0,
            is_recovery_floor: false,
            is_undated_balance: false,
        }
    }

    #[test]
    fn second_start_errors_while_one_is_running() {
        let mut trips = Vec::new();
        let active: Option<TripConfig> = None;
        let first = begin_trip(
            &mut trips,
            &active,
            "first".into(),
            TripScopeDTO::All,
            StopModeDTO::Manual,
        )
        .expect("first start succeeds");
        assert!(first.ended_at_ms.is_none());
        assert_eq!(trips.len(), 1);

        let err = begin_trip(
            &mut trips,
            &active,
            "second".into(),
            TripScopeDTO::All,
            StopModeDTO::Manual,
        )
        .unwrap_err();
        assert_eq!(err, "A focus session is already running. Stop it first.");
        assert_eq!(trips.len(), 1, "rejected start must not append");

        // An active slot alone (e.g. a legacy active-only trip) also rejects.
        let active_some = Some(first.clone());
        let mut empty = Vec::new();
        let err = begin_trip(
            &mut empty,
            &active_some,
            "third".into(),
            TripScopeDTO::All,
            StopModeDTO::Manual,
        )
        .unwrap_err();
        assert_eq!(err, "A focus session is already running. Stop it first.");
        assert!(empty.is_empty());

        // Ids are unique even within the same millisecond.
        let a = generate_trip_id(&[], 42);
        let b = generate_trip_id(&[], 42);
        assert_ne!(a, b);
    }

    #[test]
    fn dto_reports_active_and_stop_reason() {
        let running = trip(1_000, None);
        assert!(config_to_dto(&running, true).active);
        assert!(!config_to_dto(&running, false).active);

        let closed = trip_stop_now(trip(1_000, None), Some("superseded".into()));
        let dto = config_to_dto(&closed, false);
        assert!(!dto.active);
        assert_eq!(dto.stop_reason.as_deref(), Some("superseded"));
        assert!(dto.stopped_at.is_some());
    }

    #[test]
    fn stopping_a_closed_trip_is_idempotent() {
        let mut trips = vec![trip(1_000, Some(1_234))];
        trips[0].stop_reason = Some("original".into());
        let (dto, changed) =
            stop_trip_in_list(&mut trips, "t", Some("manual".into())).expect("found");
        assert!(!changed, "already-closed trip must not transition");
        assert!(!dto.active);
        assert_eq!(trips[0].ended_at_ms, Some(1_234));
        assert_eq!(trips[0].stop_reason.as_deref(), Some("original"));
        assert_eq!(dto.stop_reason.as_deref(), Some("original"));

        let (dto2, changed2) =
            stop_trip_in_list(&mut trips, "t", Some("manual".into())).expect("found");
        assert!(!changed2);
        assert_eq!(dto2.stopped_at, dto.stopped_at);
        assert_eq!(trips[0].ended_at_ms, Some(1_234));

        assert!(stop_trip_in_list(&mut trips, "missing", None).is_err());
    }

    fn trip_with_id(id: &str, ended: Option<i64>) -> TripConfig {
        TripConfig {
            id: id.into(),
            ..trip(1_000, ended)
        }
    }

    #[test]
    fn delete_existing_removes_and_is_gone() {
        let mut trips = vec![
            trip_with_id("a", Some(2_000)),
            trip_with_id("b", None),
        ];
        let removed = delete_trip_in_list(&mut trips, "a").expect("found");
        assert_eq!(removed.id, "a");
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].id, "b");
        assert!(!trips.iter().any(|t| t.id == "a"));

        // Second delete of the same id errors like a missing id.
        let err = delete_trip_in_list(&mut trips, "a").unwrap_err();
        assert_eq!(err, "Focus session not found.");
    }

    #[test]
    fn delete_missing_id_errors() {
        let mut trips = vec![trip_with_id("a", Some(2_000))];
        let err = delete_trip_in_list(&mut trips, "nope").unwrap_err();
        assert_eq!(err, "Focus session not found.");
        assert_eq!(trips.len(), 1, "failed delete must not mutate");
    }

    #[test]
    fn deleting_active_session_clears_active() {
        let mut trips = vec![trip_with_id("a", None)];
        let mut active: Option<TripConfig> = Some(trip_with_id("a", None));

        delete_trip_in_list(&mut trips, "a").expect("found");
        assert!(trips.is_empty());
        assert!(clear_active_if_matches(&mut active, "a"));
        assert!(active.is_none());

        // Deleting a non-active id leaves the active slot untouched.
        let mut trips = vec![trip_with_id("b", Some(2_000))];
        let mut active: Option<TripConfig> = Some(trip_with_id("a", None));
        delete_trip_in_list(&mut trips, "b").expect("found");
        assert!(!clear_active_if_matches(&mut active, "b"));
        assert_eq!(active.as_ref().map(|t| t.id.as_str()), Some("a"));
    }

    #[test]
    fn detail_aggregates_scoped_stats() {
        let trip = trip(1_000, Some(10_000));
        let mut rows = Vec::new();

        // Baseline row before the window.
        let mut r = row(500);
        r.model = "m-base".into();
        r.session_id = "pre".into();
        r.date = "2026-01-01".into();
        r.input = 100;
        r.cost = 1.0;
        r.message_count = 2;
        rows.push(r);

        // 21 tokens, claude.
        let mut r = row(2_000);
        r.input = 10;
        r.output = 5;
        r.cache_read = 3;
        r.cache_write = 2;
        r.reasoning = 1;
        r.cost = 0.5;
        r.message_count = 2;
        r.session_id = "s1".into();
        rows.push(r);
        // 2 tokens, same client/model/session/date.
        let mut r = row(3_000);
        r.input = 1;
        r.output = 1;
        r.cost = 0.25;
        r.message_count = 1;
        r.session_id = "s1".into();
        rows.push(r);
        // 100 tokens, codex.
        let mut r = row(4_000);
        r.client = "codex".into();
        r.model = "gpt".into();
        r.input = 100;
        r.cost = 2.0;
        r.message_count = 3;
        r.session_id = "s2".into();
        r.date = "2026-01-03".into();
        rows.push(r);
        // 50 tokens, empty session id must not count as a session.
        let mut r = row(5_000);
        r.input = 50;
        r.cost = 1.0;
        r.message_count = 1;
        r.session_id = String::new();
        r.date = "2026-01-04".into();
        rows.push(r);
        // 7 tokens, NaN cost contributes zero.
        let mut r = row(6_000);
        r.client = "codex".into();
        r.model = "gpt".into();
        r.input = 7;
        r.cost = f64::NAN;
        r.message_count = 1;
        r.session_id = "s2".into();
        r.date = "2026-01-03".into();
        rows.push(r);
        // 100 tokens, extra session.
        let mut r = row(7_000);
        r.input = 100;
        r.session_id = "s3".into();
        r.date = "2026-01-05".into();
        rows.push(r);
        // Outside the window: must be ignored everywhere below.
        let mut r = row(20_000);
        r.input = 999;
        r.cost = 9.0;
        r.session_id = "late".into();
        rows.push(r);

        let detail = build_trip_detail(&trip, true, &rows, 50_000);
        assert!(detail.trip.active);
        assert_eq!(detail.duration_ms, 9_000);
        assert_eq!(detail.deltas.tokens, 280);
        assert_eq!(detail.deltas.input, 268);
        assert_eq!(detail.deltas.output, 6);
        assert_eq!(detail.deltas.cache_read, 3);
        assert_eq!(detail.deltas.cache_write, 2);
        assert_eq!(detail.deltas.reasoning, 1);
        assert_eq!(detail.deltas.messages, 8);
        assert!(
            (detail.deltas.cost - 3.75).abs() < 1e-9,
            "cost {}",
            detail.deltas.cost
        );
        assert_eq!(detail.sessions, 3, "claude:s1, codex:s2, claude:s3");
        assert_eq!(detail.models.len(), 2);
        assert_eq!(
            detail.models.iter().map(|m| m.tokens).sum::<i64>(),
            280,
            "models are session-scoped"
        );
        // aggregate sorts by cost: codex (2.0) before claude (1.75).
        assert_eq!(detail.models[0].tokens, 107);
        assert_eq!(detail.models[1].tokens, 173);
        assert_eq!(
            detail.top_model.as_deref(),
            Some(detail.models[0].model.as_str())
        );

        assert_eq!(detail.clients.len(), 2);
        assert_eq!(detail.clients[0].client, "claude");
        assert_eq!(detail.clients[0].tokens, 173);
        assert_eq!(detail.clients[0].messages, 4);
        assert!((detail.clients[0].cost - 1.75).abs() < 1e-9);
        assert_eq!(detail.clients[1].client, "codex");
        assert_eq!(detail.clients[1].tokens, 107);
        assert_eq!(detail.clients[1].messages, 4);
        assert!((detail.clients[1].cost - 2.0).abs() < 1e-9);

        assert_eq!(detail.baseline.totals.tokens, 100);
        assert!((detail.baseline.totals.cost - 1.0).abs() < 1e-9);
        assert_eq!(detail.baseline.by_model.len(), 1);
        assert_eq!(
            detail
                .baseline
                .by_model
                .iter()
                .map(|m| m.tokens)
                .sum::<i64>(),
            100
        );

        assert_eq!(detail.daily.len(), 4);
        assert_eq!(detail.daily[0].date, "2026-01-02");
        let peak = detail.peak_day.as_ref().expect("peak day");
        assert_eq!(peak.date, "2026-01-03");
        assert_eq!(peak.tokens, 107);
    }

    #[test]
    fn peak_day_prefers_earliest_on_tie() {
        let trip = trip(1_000, Some(5_000));
        let mut a = row(2_000);
        a.date = "2026-01-02".into();
        a.input = 10;
        let mut b = row(3_000);
        b.date = "2026-01-03".into();
        b.input = 10;
        let detail = build_trip_detail(&trip, false, &[a, b], 9_000);
        assert_eq!(detail.peak_day.expect("peak").date, "2026-01-02");
    }

    #[test]
    fn trip_detail_uses_effective_timestamp_fallback() {
        let mut zero = row(0);
        zero.date = "2026-01-02".into();
        zero.input = 10;
        let eff = adapter::effective_timestamp_ms(&zero);
        assert!(eff > 0);
        let t = trip(eff - 1_000, Some(eff + 1_000));
        let detail = build_trip_detail(&t, false, &[zero], eff + 5_000);
        assert_eq!(detail.deltas.tokens, 10);
    }

    #[test]
    fn validate_trip_name_counts_unicode_chars_not_bytes() {
        let ok = "é".repeat(80);
        assert_eq!(ok.len(), 160);
        assert!(validate_trip_name(&ok).is_ok());
        assert!(validate_trip_name(&"é".repeat(81)).is_err());
        assert!(validate_trip_name("   ").is_err());
        assert_eq!(validate_trip_name("  focus  ").unwrap(), "focus");
    }

    #[test]
    fn pricing_fingerprint_hash_is_order_independent_and_detects_rate_changes() {
        let mut a = HashMap::new();
        a.insert(
            "model-b".to_string(),
            tokscale_core::pricing::ModelPricing {
                input_cost_per_token: Some(1.0),
                ..Default::default()
            },
        );
        a.insert(
            "model-a".to_string(),
            tokscale_core::pricing::ModelPricing {
                output_cost_per_token: Some(2.0),
                ..Default::default()
            },
        );
        let mut b = HashMap::new();
        b.insert(
            "model-a".to_string(),
            tokscale_core::pricing::ModelPricing {
                output_cost_per_token: Some(2.0),
                ..Default::default()
            },
        );
        b.insert(
            "model-b".to_string(),
            tokscale_core::pricing::ModelPricing {
                input_cost_per_token: Some(1.0),
                ..Default::default()
            },
        );
        let hash_of = |map: &HashMap<String, tokscale_core::pricing::ModelPricing>| {
            let mut h = 0xcbf29ce484222325u64;
            hash_pricing_map(&mut h, Some(map));
            h
        };
        let h1 = hash_of(&a);
        assert_eq!(h1, hash_of(&b), "map insertion order must not matter");
        b.get_mut("model-a").unwrap().output_cost_per_token = Some(3.0);
        assert_ne!(h1, hash_of(&b), "changed rate must change fingerprint");
        assert!(hash_of(&HashMap::new()) != h1);
    }

    #[test]
    fn snapshot_filter_key_normalizes_clients_and_dates() {
        let a = SnapshotFilterKey::normalized(
            Some(vec![" Codex ".into(), "claude".into(), "claude".into()]),
            Some(" 2026-01-01 ".into()),
            Some("".into()),
        );
        let b = SnapshotFilterKey::normalized(
            Some(vec!["claude".into(), "codex".into()]),
            Some("2026-01-01".into()),
            None,
        );
        assert_eq!(a, b);
        assert_eq!(a.clients, Some(vec!["claude".to_string(), "codex".to_string()]));
        assert_eq!(
            SnapshotFilterKey::normalized(Some(vec![]), None, None),
            SnapshotFilterKey::normalized(None, None, None)
        );
    }

    #[test]
    fn snapshot_memo_ignores_old_generations_and_stale_puts() {
        let mut memo = SnapshotMemo::default();
        let key = SnapshotFilterKey {
            clients: None,
            since: None,
            until: None,
        };
        let mut snap = UsageSnapshotDTO::default();
        snap.total_tokens = 7;
        memo.put(key.clone(), 1, 1, snap);
        assert_eq!(memo.get(&key, 1, 1).unwrap().total_tokens, 7);
        assert!(memo.get(&key, 2, 1).is_none());
        assert!(memo.get(&key, 1, 2).is_none());

        // A stale in-flight result must not overwrite newer generations.
        let mut stale = UsageSnapshotDTO::default();
        stale.total_tokens = 99;
        memo.put(key.clone(), 0, 0, stale);
        assert_eq!(memo.get(&key, 1, 1).unwrap().total_tokens, 7);

        // A newer generation clears old entries.
        let mut newer = UsageSnapshotDTO::default();
        newer.total_tokens = 11;
        memo.put(key.clone(), 2, 1, newer);
        assert!(memo.get(&key, 1, 1).is_none());
        assert_eq!(memo.get(&key, 2, 1).unwrap().total_tokens, 11);
    }

    #[tokio::test]
    async fn corpus_cache_single_flight_generations_and_failures() {
        let state = AppState::new();
        let scan_count = Arc::new(AtomicU64::new(0));
        let make_scan = |counter: Arc<AtomicU64>| {
            move |_pricing: Option<Arc<PricingService>>| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    Ok::<Vec<UnifiedRowDTO>, String>(vec![row(1_000)])
                }
            }
        };

        let (a, b) = tokio::join!(
            state.ensure_corpus_with(make_scan(scan_count.clone())),
            state.ensure_corpus_with(make_scan(scan_count.clone())),
        );
        let a = a.expect("first scan");
        let b = b.expect("second caller");
        assert_eq!(
            scan_count.load(Ordering::SeqCst),
            1,
            "concurrent callers for the same stale revision share one scan"
        );
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.rows.len(), 1);

        // Cached revision is reused without scanning.
        let c = state
            .ensure_corpus_with(make_scan(scan_count.clone()))
            .await
            .expect("cached");
        assert_eq!(scan_count.load(Ordering::SeqCst), 1);
        assert_eq!(c.rows.len(), 1);

        // Data invalidation triggers exactly one new scan.
        state.invalidate_corpus();
        let d = state
            .ensure_corpus_with(make_scan(scan_count.clone()))
            .await
            .expect("after invalidate");
        assert_eq!(scan_count.load(Ordering::SeqCst), 2);
        assert_eq!(d.data_generation, a.data_generation + 1);

        // Pricing swap bumps pricing generation and invalidates the corpus.
        state.set_pricing(Arc::new(PricingService::new(
            HashMap::new(),
            HashMap::new(),
        )));
        let e = state
            .ensure_corpus_with(make_scan(scan_count.clone()))
            .await
            .expect("after pricing swap");
        assert_eq!(scan_count.load(Ordering::SeqCst), 3);
        assert_eq!(e.pricing_generation, 1);

        // Failures are not cached; the next caller retries.
        state.invalidate_corpus();
        let failed = state
            .ensure_corpus_with(|_pricing| async {
                Err::<Vec<UnifiedRowDTO>, String>("scan failed".to_string())
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(scan_count.load(Ordering::SeqCst), 3);
        let retry = state
            .ensure_corpus_with(make_scan(scan_count.clone()))
            .await
            .expect("retry after failure");
        assert_eq!(scan_count.load(Ordering::SeqCst), 4);
        assert_eq!(retry.rows.len(), 1);
    }
}
