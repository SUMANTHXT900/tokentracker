//! Adapter isolating all `tokscale-core` usage.
//!
//! Mirrors `tokscale` TUI's `DataLoader::aggregate_messages` (`crates/tokscale-cli/src/tui/data/mod.rs`)
//! 1-for-1 so that models, daily totals, sessions, and projects match the
//! `tokscale` TUI exactly without modifying `tokscale`'s data semantics.

use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokscale_core::pricing::PricingService;

// ---------------------------------------------------------------------------
// DTOs (serialized to the frontend)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TokenBreakdownDTO {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cache_write_1h: i64,
    pub reasoning: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UnifiedRowDTO {
    pub client: String,
    pub model: String,
    pub provider: String,
    pub session_id: String,
    pub workspace_key: Option<String>,
    pub workspace_label: Option<String>,
    pub session_title: Option<String>,
    pub agent: Option<String>,
    pub timestamp: i64,
    pub date: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    pub cost: f64,
    pub message_count: i32,
    /// True for recovery daily-floor aggregates (not real sessions). Kept on
    /// the row so filtering a cached corpus cannot shift the flag onto a
    /// different message.
    #[serde(default, skip_serializing)]
    pub is_recovery_floor: bool,
    /// True for Claude Desktop undated balance rows. Kept on the row for the
    /// same reason: the flag must travel with its message, not its index.
    #[serde(default, skip_serializing)]
    pub is_undated_balance: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DailyDTO {
    pub date: String,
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
pub struct ModelRowDTO {
    pub model: String,
    pub provider: String,
    pub client: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    pub tokens: i64,
    pub cost: f64,
    pub messages: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionRowDTO {
    pub session_id: String,
    pub client: String,
    pub model: String,
    pub models: Vec<String>,
    pub session_title: Option<String>,
    pub workspace_key: Option<String>,
    pub workspace_label: Option<String>,
    pub agent: Option<String>,
    pub tokens: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    pub cost: f64,
    pub messages: i32,
    pub first_seen: i64,
    pub last_seen: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectRowDTO {
    pub workspace_key: String,
    pub workspace_label: String,
    pub tokens: i64,
    pub cost: f64,
    pub messages: i32,
    pub sessions: i32,
    pub last_seen: i64,
    pub clients: Vec<String>,
    pub top_model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageSnapshotDTO {
    pub rows: Vec<UnifiedRowDTO>,
    pub daily: Vec<DailyDTO>,
    pub models: Vec<ModelRowDTO>,
    pub sessions: Vec<SessionRowDTO>,
    pub projects: Vec<ProjectRowDTO>,
    pub total_tokens: i64,
    pub total_cost: f64,
    pub total_messages: i32,
    pub clients: Vec<String>,
}

// ---------------------------------------------------------------------------
// Tokscale settings.json loader (matches crates/tokscale-cli/src/tui/settings.rs)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartialTokscaleSettings {
    #[serde(default)]
    scanner: tokscale_core::scanner::ScannerSettings,
    #[serde(default)]
    model_aliases: tokscale_core::ModelAliasMap,
}

fn load_user_tokscale_settings() -> (
    tokscale_core::scanner::ScannerSettings,
    tokscale_core::ModelAliasMap,
) {
    let config_path = tokscale_core::paths::get_config_dir().join("settings.json");
    if let Ok(raw) = std::fs::read_to_string(&config_path) {
        if let Ok(parsed) = serde_json::from_str::<PartialTokscaleSettings>(&raw) {
            return (parsed.scanner, parsed.model_aliases);
        }
    }
    (
        tokscale_core::scanner::ScannerSettings::default(),
        tokscale_core::ModelAliasMap::default(),
    )
}

fn all_client_ids() -> Vec<String> {
    tokscale_core::ClientId::iter()
        .map(|client| client.as_str().to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Parsing entry points
// ---------------------------------------------------------------------------

/// Run `tokscale-core`'s synchronous parse work inside a blocking-friendly
/// helper. The public parse future has no awaits, so a tiny current-thread
/// runtime is enough to drive it on a `spawn_blocking` thread.
fn parse_local_unified_blocking(
    options: tokscale_core::LocalParseOptions,
    pricing: Option<Arc<PricingService>>,
) -> Result<Vec<tokscale_core::UnifiedMessage>, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    runtime.block_on(tokscale_core::parse_local_unified_messages_with_pricing(
        options,
        pricing.as_deref(),
    ))
}

/// Scan every local client with no client/date filters and convert the parsed
/// messages into cached corpus rows. Blocking; callers run this via
/// `spawn_blocking`.
pub fn scan_corpus_rows_blocking(
    pricing: Option<Arc<PricingService>>,
) -> Result<Vec<UnifiedRowDTO>, String> {
    let (scanner_settings, model_aliases) = load_user_tokscale_settings();
    tokscale_core::model_alias::set_global(&model_aliases);

    // Match the default client set used by `parse_to_snapshot_async` when no
    // explicit client filter is supplied.
    let options = tokscale_core::LocalParseOptions {
        home_dir: None,
        use_env_roots: true,
        clients: Some(all_client_ids()),
        since: None,
        until: None,
        year: None,
        scanner_settings,
    };
    let unified = parse_local_unified_blocking(options, pricing)?;
    Ok(rows_from_unified(&unified))
}

/// Scan local agent clients via `tokscale-core` and aggregate using `tokscale`
/// TUI's exact rules (`GroupBy::Model`, `model_name_for_grouping`,
/// `workspace_bucket` with `WorktreeRollup::MergeIntoRepo`).
///
/// Pricing note: cost estimation is delegated to `tokscale-core`, which loads
/// public pricing catalogs (LiteLLM, OpenRouter, models.dev) and caches them on
/// disk for 1 hour (`pricing::cache::CACHE_TTL_SECS = 3600`), falling back to
/// the stale cache offline. While the app stays open, `lib.rs` refreshes the
/// catalog every 3 hours in a short-lived helper process and swaps the rebuilt
/// service in here. Those are catalog-only requests: no rows, token counts,
/// costs, model usage, session titles, workspace names, or paths from this scan
/// are included.
pub async fn parse_to_snapshot_async(
    home: Option<String>,
    clients: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
    pricing: Option<Arc<PricingService>>,
) -> Result<UsageSnapshotDTO, String> {
    let (scanner_settings, model_aliases) = if home.is_none() {
        load_user_tokscale_settings()
    } else {
        (
            tokscale_core::scanner::ScannerSettings::default(),
            tokscale_core::ModelAliasMap::default(),
        )
    };
    tokscale_core::model_alias::set_global(&model_aliases);

    // Match tokscale TUI's default client set (`ClientFilter::default_set()`):
    // every real ClientId, excluding "synthetic" unless explicitly requested.
    let effective_clients = match clients {
        Some(ref c) if !c.is_empty() => Some(c.clone()),
        _ => Some(all_client_ids()),
    };

    let options = tokscale_core::LocalParseOptions {
        home_dir: home,
        use_env_roots: true,
        clients: effective_clients,
        since: since.clone(),
        until: until.clone(),
        year: None,
        scanner_settings,
    };

    // Never reach for the network from a snapshot path: callers pass the
    // in-session pricing service, and a missing service falls back to the
    // on-disk cache (unpriced rows if there is none yet).
    let pricing = match pricing {
        Some(service) => Some(service),
        None => tokio::task::spawn_blocking(PricingService::load_cached_any_age)
            .await
            .map_err(|e| format!("pricing cache load: {e}"))?
            .map(Arc::new),
    };

    let unified = tokio::task::spawn_blocking(move || {
        parse_local_unified_blocking(options, pricing)
    })
    .await
    .map_err(|e| format!("scan task: {e}"))??;
    let rows = rows_from_unified(&unified);
    Ok(aggregate_rows_filtered(
        &rows,
        None,
        since.as_deref(),
        until.as_deref(),
        true,
    ))
}

fn breakdown_total(
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
) -> i64 {
    input
        .max(0)
        .saturating_add(output.max(0))
        .saturating_add(cache_read.max(0))
        .saturating_add(cache_write.max(0))
        .saturating_add(reasoning.max(0))
}

fn parse_date(date_str: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()
}

/// Exact port of `message_timestamp_ms` from `crates/tokscale-cli/src/tui/data/mod.rs`.
pub fn message_timestamp_ms(timestamp: i64, date: &str) -> i64 {
    if timestamp > 0 {
        return timestamp;
    }
    parse_date(date)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| match Local.from_local_datetime(&dt) {
            chrono::LocalResult::Single(local) => local.timestamp_millis(),
            chrono::LocalResult::Ambiguous(earliest, _) => earliest.timestamp_millis(),
            chrono::LocalResult::None => dt.and_utc().timestamp_millis(),
        })
        .unwrap_or(0)
}

/// Effective timestamp of a row: the row's millisecond timestamp, falling back
/// to local midnight of its `date` when the timestamp is 0/missing. Shared by
/// snapshot aggregation and trip window filtering so undated-timestamp rows
/// are treated consistently everywhere.
pub fn effective_timestamp_ms(row: &UnifiedRowDTO) -> i64 {
    message_timestamp_ms(row.timestamp, &row.date)
}

fn normalize_agent_for_client(client: &str, agent: &str) -> String {
    if client == "opencode" {
        tokscale_core::sessions::normalize_opencode_agent_name(agent)
    } else if client == "copilot" {
        tokscale_core::sessions::normalize_copilot_agent_name(agent)
    } else {
        tokscale_core::sessions::normalize_agent_name(agent)
    }
}

/// Convert `UnifiedMessage`s into rows carrying their own provenance flags.
/// No date/client filtering happens here: the full result is the corpus cache.
fn rows_from_unified(unified: &[tokscale_core::UnifiedMessage]) -> Vec<UnifiedRowDTO> {
    // Pre-compute workspace label overrides using tokscale-core's native helper,
    // matching `crates/tokscale-cli/src/tui/data/mod.rs`.
    let mut workspace_labeler = tokscale_core::WorkspaceLabeler::default();
    let projects_label_overrides = tokscale_core::workspace_label_overrides(
        unified.iter(),
        tokscale_core::WorktreeRollup::MergeIntoRepo,
        &mut workspace_labeler,
    );

    let mut rows: Vec<UnifiedRowDTO> = Vec::with_capacity(unified.len());
    for m in unified {
        let normalized_model =
            tokscale_core::model_name_for_grouping(&m.client, &m.provider_id, &m.model_id);
        let (project_group_key, project_key, project_label) = tokscale_core::workspace_bucket(
            m,
            tokscale_core::WorktreeRollup::MergeIntoRepo,
            &mut workspace_labeler,
        );
        let resolved_label = projects_label_overrides
            .get(&project_group_key)
            .cloned()
            .unwrap_or(project_label);
        let norm_agent = m
            .agent
            .as_deref()
            .map(|a| normalize_agent_for_client(&m.client, a))
            .filter(|a| !a.trim().is_empty());

        rows.push(UnifiedRowDTO {
            client: m.client.clone(),
            model: normalized_model,
            provider: m.provider_id.clone(),
            session_id: m.session_id.clone(),
            workspace_key: project_key.or_else(|| m.workspace_key.clone()),
            workspace_label: Some(resolved_label),
            session_title: m.session_title.clone(),
            agent: norm_agent,
            timestamp: m.timestamp,
            date: m.date.clone(),
            input: m.tokens.input.max(0),
            output: m.tokens.output.max(0),
            cache_read: m.tokens.cache_read.max(0),
            cache_write: m.tokens.cache_write.max(0),
            reasoning: m.tokens.reasoning.max(0),
            cost: if m.cost.is_finite() && m.cost >= 0.0 {
                m.cost
            } else {
                0.0
            },
            message_count: m.message_count.max(0),
            is_recovery_floor: tokscale_core::recovery::is_daily(m),
            is_undated_balance: tokscale_core::claude_desktop::is_undated_balance(m),
        });
    }
    rows
}

/// Public entry for unit tests that construct `UnifiedRowDTO` directly.
#[allow(dead_code)]
pub fn build_snapshot(rows: Vec<UnifiedRowDTO>) -> UsageSnapshotDTO {
    // Normalize any raw rows passed by unit tests.
    let normalized_rows: Vec<UnifiedRowDTO> = rows
        .into_iter()
        .map(|mut r| {
            r.model = tokscale_core::model_name_for_grouping(&r.client, &r.provider, &r.model);
            r.input = r.input.max(0);
            r.output = r.output.max(0);
            r.cache_read = r.cache_read.max(0);
            r.cache_write = r.cache_write.max(0);
            r.reasoning = r.reasoning.max(0);
            if !r.cost.is_finite() || r.cost < 0.0 {
                r.cost = 0.0;
            }
            r
        })
        .collect();
    aggregate_rows_where(&normalized_rows, |_| true, true)
}

/// Client-scope matcher for cached rows. Preserves `tokscale-core`'s
/// `retain_for_requested_clients` semantics: `None`/empty means all clients;
/// matching is case-insensitive; requesting `claude` also includes
/// `cc-mirror/*`; requesting `gjc` includes `9router`; requesting `synthetic`
/// uses the synthetic-gateway matcher.
struct ClientFilter<'a> {
    requested: Option<&'a [String]>,
    include_claude_mirror: bool,
    include_gjc_9router: bool,
    include_synthetic: bool,
}

impl<'a> ClientFilter<'a> {
    fn new(clients: Option<&'a [String]>) -> Self {
        let requested = match clients {
            Some(list) if !list.is_empty() => Some(list),
            _ => None,
        };
        let has = |name: &str| {
            requested
                .map(|list| list.iter().any(|c| c.trim().eq_ignore_ascii_case(name)))
                .unwrap_or(false)
        };
        Self {
            requested,
            include_claude_mirror: has("claude"),
            include_gjc_9router: has("gjc"),
            include_synthetic: has("synthetic"),
        }
    }

    fn matches(&self, r: &UnifiedRowDTO) -> bool {
        let Some(list) = self.requested else {
            return true;
        };
        if list.iter().any(|c| c.eq_ignore_ascii_case(&r.client)) {
            return true;
        }
        if self.include_claude_mirror && r.client.starts_with("cc-mirror/") {
            return true;
        }
        if self.include_gjc_9router && r.client.eq_ignore_ascii_case("9router") {
            return true;
        }
        if self.include_synthetic
            && tokscale_core::sessions::synthetic::matches_synthetic_filter(
                &r.client,
                &r.model,
                &r.provider,
            )
        {
            return true;
        }
        false
    }
}

/// Aggregate pre-built rows, filtering by date/client in-memory without
/// cloning the full corpus. Rows are expected to carry normalized model names
/// (as produced by `scan_corpus_rows_blocking`). When `include_rows` is false
/// the returned `rows` vec stays empty (IPC-facing callers clear it anyway).
pub fn aggregate_rows_filtered(
    rows: &[UnifiedRowDTO],
    clients: Option<&[String]>,
    since: Option<&str>,
    until: Option<&str>,
    include_rows: bool,
) -> UsageSnapshotDTO {
    let client_filter = ClientFilter::new(clients);
    let has_date_filter = since.is_some() || until.is_some();
    let mut acc = SnapshotAccumulator::new();
    let mut out_rows = if include_rows {
        Vec::with_capacity(rows.len())
    } else {
        Vec::new()
    };
    for r in rows {
        // Matches tokscale-core's filter_unified_messages: any date-bounded
        // request drops undated balance rows.
        if has_date_filter && r.is_undated_balance {
            continue;
        }
        if let Some(s) = since {
            if r.date.as_str() < s {
                continue;
            }
        }
        if let Some(u) = until {
            if r.date.as_str() > u {
                continue;
            }
        }
        if !client_filter.matches(r) {
            continue;
        }
        acc.add(r);
        if include_rows {
            out_rows.push(r.clone());
        }
    }
    acc.finish(out_rows)
}

/// Aggregate rows selected by an arbitrary predicate over the cached corpus
/// (used by trip windows so no full-row clones are needed).
pub fn aggregate_rows_where<F>(
    rows: &[UnifiedRowDTO],
    include: F,
    include_rows: bool,
) -> UsageSnapshotDTO
where
    F: Fn(&UnifiedRowDTO) -> bool,
{
    let mut acc = SnapshotAccumulator::new();
    let mut out_rows = if include_rows {
        Vec::with_capacity(rows.len())
    } else {
        Vec::new()
    };
    for r in rows {
        if !include(r) {
            continue;
        }
        acc.add(r);
        if include_rows {
            out_rows.push(r.clone());
        }
    }
    acc.finish(out_rows)
}

struct DayAcc {
    tokens: i64,
    cost: f64,
    messages: i32,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
}

struct ModelAcc {
    model: String,
    provider: String,
    client: String,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    cost: f64,
    messages: i32,
}

struct SessionAcc {
    session_id: String,
    client: String,
    title: Option<String>,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    agents: Vec<String>,
    models: Vec<String>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    cost: f64,
    messages: i32,
    first_seen: i64,
    last_seen: i64,
}

struct ProjectAcc {
    workspace_key: String,
    label: String,
    clients: Vec<String>,
    models: Vec<String>,
    model_tokens: BTreeMap<String, i64>,
    tokens: i64,
    cost: f64,
    messages: i32,
    sessions: HashSet<String>,
    last_seen: i64,
}

struct SnapshotAccumulator {
    model_map: HashMap<String, ModelAcc>,
    daily_map: BTreeMap<String, DayAcc>,
    session_map: HashMap<String, SessionAcc>,
    project_map: HashMap<String, ProjectAcc>,
    client_last_seen: BTreeMap<String, i64>,
    total_messages: i32,
}

impl SnapshotAccumulator {
    fn new() -> Self {
        Self {
            model_map: HashMap::new(),
            daily_map: BTreeMap::new(),
            session_map: HashMap::new(),
            project_map: HashMap::new(),
            client_last_seen: BTreeMap::new(),
            total_messages: 0,
        }
    }

    fn add(&mut self, r: &UnifiedRowDTO) {
        let is_recovery_floor = r.is_recovery_floor;
        let is_undated_balance = r.is_undated_balance;

        let tokens = breakdown_total(r.input, r.output, r.cache_read, r.cache_write, r.reasoning);
        let msg_cost = if r.cost.is_finite() && r.cost >= 0.0 {
            r.cost
        } else {
            0.0
        };
        let row_messages = r.message_count.max(0);
        self.total_messages = self.total_messages.saturating_add(row_messages);

        let ts = effective_timestamp_ms(r);
        {
            let e = self.client_last_seen.entry(r.client.clone()).or_insert(0);
            if ts > *e {
                *e = ts;
            }
        }

        // Model entry (GroupBy::ClientModel: key = client:normalized_model, merge providers)
        {
            let key = format!("{}:{}", r.client, r.model);
            let entry = self.model_map.entry(key).or_insert_with(|| ModelAcc {
                model: r.model.clone(),
                provider: r.provider.clone(),
                client: r.client.clone(),
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
                cost: 0.0,
                messages: 0,
            });
            if !entry.provider.split(", ").any(|p| p == r.provider) {
                entry.provider = format!("{}, {}", entry.provider, r.provider);
            }
            entry.input = entry.input.saturating_add(r.input);
            entry.output = entry.output.saturating_add(r.output);
            entry.cache_read = entry.cache_read.saturating_add(r.cache_read);
            entry.cache_write = entry.cache_write.saturating_add(r.cache_write);
            entry.reasoning = entry.reasoning.saturating_add(r.reasoning);
            entry.cost += msg_cost;
            entry.messages = entry.messages.saturating_add(row_messages);
        }

        // Daily entry (matches tokscale TUI `parse_date(&msg.date)`)
        if !is_undated_balance && parse_date(&r.date).is_some() {
            let d = self.daily_map.entry(r.date.clone()).or_insert(DayAcc {
                tokens: 0,
                cost: 0.0,
                messages: 0,
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            });
            d.tokens = d.tokens.saturating_add(tokens);
            d.cost += msg_cost;
            d.messages = d.messages.saturating_add(row_messages);
            d.input = d.input.saturating_add(r.input);
            d.output = d.output.saturating_add(r.output);
            d.cache_read = d.cache_read.saturating_add(r.cache_read);
            d.cache_write = d.cache_write.saturating_add(r.cache_write);
            d.reasoning = d.reasoning.saturating_add(r.reasoning);
        }

        // Session entry (matches tokscale TUI `if !is_recovery_floor && !msg.session_id.is_empty()`)
        if !is_recovery_floor && !r.session_id.is_empty() {
            let session_key = format!("{}:{}", r.client, r.session_id);
            let s = self
                .session_map
                .entry(session_key)
                .or_insert_with(|| SessionAcc {
                    session_id: r.session_id.clone(),
                    client: r.client.clone(),
                    title: None,
                    workspace_key: None,
                    workspace_label: None,
                    agents: Vec::new(),
                    models: Vec::new(),
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    reasoning: 0,
                    cost: 0.0,
                    messages: 0,
                    first_seen: 0,
                    last_seen: 0,
                });
            s.input = s.input.saturating_add(r.input);
            s.output = s.output.saturating_add(r.output);
            s.cache_read = s.cache_read.saturating_add(r.cache_read);
            s.cache_write = s.cache_write.saturating_add(r.cache_write);
            s.reasoning = s.reasoning.saturating_add(r.reasoning);
            s.cost += msg_cost;
            s.messages = s.messages.saturating_add(row_messages);

            if ts > 0 {
                if s.first_seen == 0 || ts < s.first_seen {
                    s.first_seen = ts;
                }
                if ts > s.last_seen {
                    s.last_seen = ts;
                }
            }
            if let Some(ref title) = r.session_title {
                let trimmed = title.trim();
                if !trimmed.is_empty() {
                    s.title = Some(trimmed.to_string());
                }
            }
            if let Some(ref wk) = r.workspace_key {
                let trimmed = wk.trim();
                if !trimmed.is_empty() {
                    s.workspace_key = Some(trimmed.to_string());
                }
            }
            if let Some(ref wl) = r.workspace_label {
                let trimmed = wl.trim();
                if !trimmed.is_empty() && trimmed != "Unknown workspace" {
                    s.workspace_label = Some(trimmed.to_string());
                }
            }
            if let Some(ref agent) = r.agent {
                let trimmed = agent.trim();
                if !trimmed.is_empty() && !s.agents.iter().any(|a| a == trimmed) {
                    s.agents.push(trimmed.to_string());
                }
            }
            if !s.models.iter().any(|m| m == &r.model) {
                s.models.push(r.model.clone());
            }
        }

        // Project entry (matches tokscale TUI `project_map`)
        {
            let wk = r
                .workspace_key
                .clone()
                .unwrap_or_else(|| "(unknown)".to_string());
            let wl = r
                .workspace_label
                .clone()
                .unwrap_or_else(|| "Unknown workspace".to_string());
            let p = self
                .project_map
                .entry(wk.clone())
                .or_insert_with(|| ProjectAcc {
                    workspace_key: wk.clone(),
                    label: wl.clone(),
                    clients: Vec::new(),
                    models: Vec::new(),
                    model_tokens: BTreeMap::new(),
                    tokens: 0,
                    cost: 0.0,
                    messages: 0,
                    sessions: HashSet::new(),
                    last_seen: 0,
                });
            p.tokens = p.tokens.saturating_add(tokens);
            p.cost += msg_cost;
            p.messages = p.messages.saturating_add(row_messages);
            if ts > p.last_seen {
                p.last_seen = ts;
            }
            if !p.clients.iter().any(|c| c == &r.client) {
                p.clients.push(r.client.clone());
            }
            if !p.models.iter().any(|m| m == &r.model) {
                p.models.push(r.model.clone());
            }
            let prev = p.model_tokens.get(&r.model).copied().unwrap_or(0);
            p.model_tokens
                .insert(r.model.clone(), prev.saturating_add(tokens));
            if !is_recovery_floor && !r.session_id.is_empty() {
                p.sessions.insert(format!("{}:{}", r.client, r.session_id));
            }
        }
    }

    fn finish(self, rows: Vec<UnifiedRowDTO>) -> UsageSnapshotDTO {
        // Sort models identically to tokscale TUI (`data/mod.rs:1587-1592`)
        let mut models: Vec<ModelRowDTO> = self
            .model_map
            .into_values()
            .map(|m| {
                let tokens = breakdown_total(
                    m.input,
                    m.output,
                    m.cache_read,
                    m.cache_write,
                    m.reasoning,
                );
                ModelRowDTO {
                    model: m.model,
                    provider: m.provider,
                    client: m.client,
                    input: m.input,
                    output: m.output,
                    cache_read: m.cache_read,
                    cache_write: m.cache_write,
                    reasoning: m.reasoning,
                    tokens,
                    cost: m.cost,
                    messages: m.messages,
                }
            })
            .collect();
        models.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.provider.cmp(&b.provider))
        });

        // Total tokens & total cost: exact sum of `models` (matches `data/mod.rs:1707-1714`)
        let total_tokens: i64 = models
            .iter()
            .map(|m| m.tokens)
            .fold(0i64, i64::saturating_add);
        let total_cost: f64 = models
            .iter()
            .map(|m| if m.cost.is_finite() { m.cost } else { 0.0 })
            .sum();

        let daily: Vec<DailyDTO> = self
            .daily_map
            .into_iter()
            .map(|(date, d)| DailyDTO {
                date,
                tokens: d.tokens,
                cost: d.cost,
                messages: d.messages,
                input: d.input,
                output: d.output,
                cache_read: d.cache_read,
                cache_write: d.cache_write,
                reasoning: d.reasoning,
            })
            .collect();

        // Sessions: sorted by `last_seen DESC` (matches tokscale TUI `Tab::Sessions` default sort `SortField::Date, Descending`)
        let mut sessions: Vec<SessionRowDTO> = self
            .session_map
            .into_values()
            .map(|s| {
                let tokens = breakdown_total(
                    s.input,
                    s.output,
                    s.cache_read,
                    s.cache_write,
                    s.reasoning,
                );
                let primary_model = s
                    .models
                    .iter()
                    .find(|m| !m.eq_ignore_ascii_case("unknown"))
                    .or_else(|| s.models.first())
                    .cloned()
                    .unwrap_or_else(|| "unknown".to_string());
                let agent = if s.agents.is_empty() {
                    None
                } else {
                    Some(s.agents.join(", "))
                };
                SessionRowDTO {
                    session_id: s.session_id,
                    client: s.client,
                    model: primary_model,
                    models: s.models,
                    session_title: s.title,
                    workspace_key: s.workspace_key,
                    workspace_label: s.workspace_label,
                    agent,
                    tokens,
                    input: s.input,
                    output: s.output,
                    cache_read: s.cache_read,
                    cache_write: s.cache_write,
                    reasoning: s.reasoning,
                    cost: s.cost,
                    messages: s.messages,
                    first_seen: s.first_seen,
                    last_seen: s.last_seen,
                }
            })
            .collect();
        sessions.sort_by(|a, b| {
            b.last_seen
                .cmp(&a.last_seen)
                .then_with(|| a.client.cmp(&b.client))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });

        // Projects: sorted identically to tokscale TUI (`data/mod.rs:1696-1702`)
        let mut projects: Vec<ProjectRowDTO> = self
            .project_map
            .into_values()
            .map(|p| {
                let top_model = p
                    .model_tokens
                    .iter()
                    .max_by(|a, b| a.1.cmp(b.1))
                    .map(|(k, _)| k.clone())
                    .or_else(|| p.models.first().cloned())
                    .unwrap_or_else(|| "unknown".to_string());
                ProjectRowDTO {
                    workspace_key: p.workspace_key,
                    workspace_label: p.label,
                    tokens: p.tokens,
                    cost: p.cost,
                    messages: p.messages,
                    sessions: p.sessions.len() as i32,
                    last_seen: p.last_seen,
                    clients: p.clients,
                    top_model,
                }
            })
            .collect();
        projects.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| b.last_seen.cmp(&a.last_seen))
                .then_with(|| a.workspace_label.cmp(&b.workspace_label))
                .then_with(|| a.workspace_key.cmp(&b.workspace_key))
        });

        let mut clients_ranked: Vec<(String, i64)> = self.client_last_seen.into_iter().collect();
        clients_ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let clients: Vec<String> = clients_ranked.into_iter().map(|(c, _)| c).collect();

        UsageSnapshotDTO {
            rows,
            daily,
            models,
            sessions,
            projects,
            total_tokens,
            total_cost,
            total_messages: self.total_messages,
            clients,
        }
    }
}

/// Sync wrapper for tests / non-async callers.
#[allow(dead_code)]
pub fn parse_to_snapshot(
    home: Option<String>,
    clients: Option<Vec<String>>,
    since: Option<String>,
    until: Option<String>,
) -> Result<UsageSnapshotDTO, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;
    rt.block_on(parse_to_snapshot_async(
        home, clients, since, until, None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row(client: &str, date: &str, timestamp: i64, tokens: i64) -> UnifiedRowDTO {
        UnifiedRowDTO {
            client: client.to_string(),
            model: "m".to_string(),
            provider: "p".to_string(),
            session_id: "s".to_string(),
            workspace_key: None,
            workspace_label: None,
            session_title: None,
            agent: None,
            timestamp,
            date: date.to_string(),
            input: tokens,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
            cost: 1.0,
            message_count: 1,
            is_recovery_floor: false,
            is_undated_balance: false,
        }
    }

    #[test]
    fn empty_snapshot_is_default() {
        let s = build_snapshot(vec![]);
        assert_eq!(s.total_tokens, 0);
        assert_eq!(s.total_cost, 0.0);
        assert!(s.rows.is_empty());
        assert!(s.models.is_empty());
        assert!(s.sessions.is_empty());
    }

    #[test]
    fn aggregate_rows_filtered_filters_without_cloning_when_disabled() {
        let rows = vec![
            sample_row("claude", "2026-01-01", 1, 10),
            sample_row("codex", "2026-01-02", 2, 20),
            sample_row("Claude", "2026-01-03", 3, 30),
        ];
        let clients = vec!["claude".to_string()];
        let snap = aggregate_rows_filtered(
            &rows,
            Some(&clients),
            Some("2026-01-02"),
            Some("2026-01-03"),
            false,
        );
        assert!(snap.rows.is_empty());
        assert_eq!(snap.total_tokens, 30);
        assert_eq!(snap.clients, vec!["Claude".to_string()]);

        let with_rows = aggregate_rows_filtered(
            &rows,
            Some(&clients),
            None,
            None,
            true,
        );
        assert_eq!(with_rows.rows.len(), 2);
        assert_eq!(with_rows.total_tokens, 40);
    }

    #[test]
    fn aggregate_rows_filtered_treats_empty_clients_as_all_and_drops_undated_when_dated() {
        let mut undated = sample_row("claude", "unknown", 0, 5);
        undated.is_undated_balance = true;
        let rows = vec![sample_row("codex", "2026-01-02", 2, 20), undated];
        let all = aggregate_rows_filtered(&rows, Some(&[]), None, None, false);
        assert_eq!(all.total_tokens, 25);
        let dated = aggregate_rows_filtered(&rows, None, None, Some("2026-01-03"), false);
        assert_eq!(dated.total_tokens, 20);
    }

    #[test]
    fn aggregate_rows_filtered_preserves_flags_on_rows() {
        let mut room = sample_row("claude", "2026-01-01", 1, 10);
        room.is_recovery_floor = true;
        let rows = vec![room];
        let snap = aggregate_rows_filtered(&rows, None, None, None, true);
        assert!(snap.rows[0].is_recovery_floor);
        // Recovery-floor rows are excluded from sessions.
        assert!(snap.sessions.is_empty());
    }

    #[test]
    fn effective_timestamp_falls_back_to_date() {
        let row = sample_row("claude", "2026-01-02", 0, 1);
        let ts = effective_timestamp_ms(&row);
        assert!(ts > 0);
        assert_eq!(ts, message_timestamp_ms(0, "2026-01-02"));
        let row_ts = sample_row("claude", "2026-01-02", 12345, 1);
        assert_eq!(effective_timestamp_ms(&row_ts), 12345);
    }

    #[tokio::test]
    async fn parse_local_unified_blocking_works_inside_spawn_blocking() {
        let dir = std::env::temp_dir().join(format!(
            "tokentracker-adapter-blocking-test-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let options = tokscale_core::LocalParseOptions {
            home_dir: Some(dir.to_string_lossy().to_string()),
            use_env_roots: false,
            clients: Some(vec!["claude".to_string()]),
            since: None,
            until: None,
            year: None,
            scanner_settings: Default::default(),
        };
        let result = tokio::task::spawn_blocking(move || {
            parse_local_unified_blocking(options, None)
        })
        .await
        .expect("join blocking parse");
        let _ = std::fs::remove_dir_all(&dir);
        let messages = result.expect("empty isolated parse should succeed");
        assert!(messages.is_empty());
    }
}
