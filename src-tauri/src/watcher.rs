//! Live file watcher: notify-based with debounce.
//!
//! No `tokscale_core` parsing here — this only observes the filesystem,
//! invalidates the backend corpus cache, and emits `usage://updated`. The
//! frontend refetches via `get_usage_snapshot` (which keeps previous data, so
//! UI never flashes).

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

const MAX_ERRORS: usize = 10;
/// Trailing edge debounce: wait for this much quiet before invalidating.
const DEBOUNCE_QUIET: Duration = Duration::from_millis(800);
/// Minimum spacing between emitted `usage://updated` events.
const MIN_EMIT_INTERVAL: Duration = Duration::from_secs(3);
/// Hard cap for the pending-file counter exposed via `get_live_status`.
const MAX_PENDING: i32 = 500;

#[derive(Debug, Clone, Serialize)]
pub struct UsageUpdatedPayload {
    pub at: String,
    pub kind: String,
}

pub struct WatcherState {
    pub running: AtomicBool,
    /// Once-per-process guard: set when `start_watcher` has been called, while
    /// `running` only becomes true once at least one root is actively watched.
    pub started: AtomicBool,
    pub errors: Mutex<Vec<String>>,
    pub pending: Mutex<i32>,
}

impl Default for WatcherState {
    fn default() -> Self {
        Self {
            running: AtomicBool::new(false),
            started: AtomicBool::new(false),
            errors: Mutex::new(Vec::new()),
            pending: Mutex::new(0),
        }
    }
}

fn record_error(app: &AppHandle, message: String) {
    eprintln!("tokentracker: {message}");
    if let Some(state) = app.try_state::<WatcherState>() {
        if let Ok(mut errors) = state.errors.lock() {
            errors.push(message);
            let len = errors.len();
            if len > MAX_ERRORS {
                errors.drain(0..len - MAX_ERRORS);
            }
        }
    }
}

fn set_running(app: &AppHandle, running: bool) {
    if let Some(state) = app.try_state::<WatcherState>() {
        state.running.store(running, Ordering::SeqCst);
    }
}

fn bump_pending(app: &AppHandle) {
    if let Some(state) = app.try_state::<WatcherState>() {
        if let Ok(mut pending) = state.pending.lock() {
            *pending = pending.saturating_add(1).min(MAX_PENDING);
        }
    }
}

fn reset_pending(app: &AppHandle) {
    if let Some(state) = app.try_state::<WatcherState>() {
        if let Ok(mut pending) = state.pending.lock() {
            *pending = 0;
        }
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for part in rel.split('/') {
        if !part.is_empty() {
            path.push(part);
        }
    }
    path
}

/// Candidate roots to watch. Only existing dirs are kept, deduplicated, and
/// capped to avoid handle exhaustion. SQLite parents are watched (not files)
/// so WAL commits surface as dir events. Unrelated IDE roots (e.g.
/// `.config/Code`) are intentionally excluded; notify events are also filtered
/// to usage-log paths/extensions below to avoid scan storms.
fn candidate_roots() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut add = |path: PathBuf| {
        if roots.len() >= 16 || !path.is_dir() {
            return;
        }
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            roots.push(path);
        }
    };

    // Home-relative roots for the heavy / common local sources.
    for rel in [
        ".claude/projects",
        ".codex/sessions",
        ".codex/archived_sessions",
        ".local/share/opencode",
        ".opencode",
        ".gemini/tmp",
        ".gemini/sessions",
        ".gemini/antigravity/conversations",
        ".gemini/antigravity-cli/conversations",
        ".cursor",
        ".config/tokscale",
    ] {
        add(join_rel(&home, rel));
    }

    // Env-root overrides (CLAUDE_CONFIG_DIR, CODEX_HOME, GEMINI_CLI_HOME,
    // XDG_DATA_HOME, TOKSCALE_CONFIG_DIR) when set.
    if let Some(dir) = env_dir("CLAUDE_CONFIG_DIR") {
        add(dir.join("projects"));
    }
    if let Some(dir) = env_dir("CODEX_HOME") {
        add(dir.join("sessions"));
        add(dir.join("archived_sessions"));
    }
    if let Some(dir) = env_dir("GEMINI_CLI_HOME") {
        add(dir.join("tmp"));
    }
    if let Some(dir) = env_dir("XDG_DATA_HOME") {
        add(dir.join("opencode"));
    }
    if let Some(dir) = env_dir("TOKSCALE_CONFIG_DIR") {
        add(dir);
    }

    // The platform's actual tokscale config/cache root (on Windows this is
    // `%APPDATA%/tokscale`, not `~/.config/tokscale`).
    add(tokscale_core::paths::get_config_dir());

    roots
}

fn is_ignored_component(component: &str) -> bool {
    let lower = component.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "node_modules"
            | ".git"
            | "extensions"
            | "plugins"
            | "cache"
            | "caches"
            | ".cache"
            | "cacheddata"
            | "gpucache"
            | "code cache"
            | "service worker"
            | "blob_storage"
            | "logs"
            | "crashpad"
            | "dawncache"
            | "dawn_graphite_cache"
            | "dawn_webgpu_cache"
            | "shadercache"
            | "vulkaninfo"
            | "workspacestorage"
            | "__pycache__"
            | ".tmp"
            | "temp"
    )
}

/// True when a notify path is plausibly a usage-log file we care about.
///
/// Accepts JSON/JSONL/CSV logs, compressed JSONL variants, and SQLite
/// database/sidecar files; rejects cache/tmp/plugin/extension trees and
/// unrelated file types so a busy config directory cannot trigger rescans.
pub fn is_relevant_watch_path(path: &Path) -> bool {
    let mut has_component = false;
    for component in path.components() {
        if let std::path::Component::Normal(part) = component {
            let Some(name) = part.to_str() else { continue };
            has_component = true;
            if is_ignored_component(name) {
                return false;
            }
        }
    }
    if !has_component {
        return false;
    }
    let Some(file_name) = path.file_name() else {
        return false;
    };
    let name = file_name.to_string_lossy().to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    // Ignore temp/lock/log/pid files and tokscale pricing cache temp names.
    if name.ends_with(".tmp")
        || name.ends_with(".lock")
        || name.ends_with(".log")
        || name.ends_with(".pid")
    {
        return false;
    }
    if name.contains(".tmp") && name.starts_with('.') {
        return false;
    }
    // SQLite main files and WAL/SHM/journal sidecars (opencode.db + channels).
    if name.ends_with(".db")
        || name.ends_with(".db-wal")
        || name.ends_with(".db-shm")
        || name.ends_with(".db-journal")
        || name.ends_with(".sqlite")
        || name.ends_with(".sqlite-wal")
        || name.ends_with(".sqlite-shm")
        || name.ends_with(".sqlite3")
        || name.ends_with(".sqlite3-wal")
        || name.ends_with(".sqlite3-shm")
    {
        return true;
    }
    if name.ends_with(".jsonl")
        || name.ends_with(".json")
        || name.ends_with(".csv")
    {
        return true;
    }
    // Codex supports compressed/suffixed JSONL rollouts (e.g. .jsonl.zst).
    if let Some(pos) = name.find(".jsonl.") {
        if pos > 0 {
            return true;
        }
    }
    false
}

fn event_kind_relevant(kind: &notify::EventKind) -> bool {
    use notify::EventKind::*;
    !matches!(kind, Access(_))
}

/// Start watcher once per process. Safe to call from `.setup()`.
pub fn start_watcher(app: AppHandle) {
    {
        let Some(state) = app.try_state::<WatcherState>() else {
            return;
        };
        if state.started.swap(true, Ordering::SeqCst) {
            return;
        }
        state.running.store(false, Ordering::SeqCst);
    }

    let roots = candidate_roots();
    if roots.is_empty() {
        record_error(&app, "watcher: no session dirs found".to_string());
        set_running(&app, false);
        return;
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let app_for_thread = app.clone();
    let tx_for_thread = tx.clone();

    std::thread::spawn(move || {
        let app_for_callback = app_for_thread.clone();
        let tx_for_callback = tx_for_thread;
        let mut watcher: RecommendedWatcher = match Watcher::new(
            move |res: Result<notify::Event, notify::Error>| match res {
                Ok(event) => {
                    if !event_kind_relevant(&event.kind) || event.paths.is_empty() {
                        return;
                    }
                    if event.paths.iter().any(|path| is_relevant_watch_path(path)) {
                        let _ = tx_for_callback.send(());
                    }
                }
                Err(e) => {
                    // Surface notify errors instead of dropping them silently.
                    record_error(&app_for_callback, format!("watcher notify error: {e}"));
                }
            },
            notify::Config::default().with_poll_interval(Duration::from_secs(2)),
        ) {
            Ok(w) => w,
            Err(e) => {
                record_error(&app_for_thread, format!("watcher init failed: {e}"));
                set_running(&app_for_thread, false);
                return;
            }
        };

        let mut watched = 0usize;
        for root in &roots {
            match watcher.watch(root, RecursiveMode::Recursive) {
                Ok(()) => watched += 1,
                Err(e) => record_error(
                    &app_for_thread,
                    format!("watcher watch failed ({}): {e}", root.display()),
                ),
            }
        }
        if watched == 0 {
            record_error(
                &app_for_thread,
                "watcher inactive: no roots could be watched".to_string(),
            );
            set_running(&app_for_thread, false);
            return;
        }
        set_running(&app_for_thread, true);
        // Keep the watcher alive; events flow via the channel.
        loop {
            std::thread::park();
        }
    });
    // Only the watcher thread's callback holds the sender now; when the thread
    // exits (init failure / shutdown) `rx.recv()` returns None and the async
    // loop ends cleanly instead of busy-spinning.
    drop(tx);

    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
        use tokio::time::{sleep, sleep_until, Instant};

        let mut last_emit: Option<Instant> = None;
        loop {
            // Wait for the first event of a burst.
            if rx.recv().await.is_none() {
                set_running(&app_clone, false);
                break;
            }
            bump_pending(&app_clone);
            let mut channel_closed = false;

            // Trailing debounce: coalesce a burst until DEBOUNCE_QUIET of quiet.
            loop {
                tokio::select! {
                    maybe = rx.recv() => match maybe {
                        Some(()) => bump_pending(&app_clone),
                        None => {
                            channel_closed = true;
                            break;
                        }
                    },
                    _ = sleep(DEBOUNCE_QUIET) => break,
                }
            }

            // Enforce a minimum emit interval WITHOUT dropping trailing events:
            // events arriving while waiting are merged into this pending burst.
            if let Some(last) = last_emit {
                let elapsed = last.elapsed();
                if elapsed < MIN_EMIT_INTERVAL {
                    let deadline = Instant::now() + (MIN_EMIT_INTERVAL - elapsed);
                    loop {
                        tokio::select! {
                            _ = sleep_until(deadline) => break,
                            maybe = rx.recv(), if !channel_closed => match maybe {
                                Some(()) => bump_pending(&app_clone),
                                None => {
                                    channel_closed = true;
                                    break;
                                }
                            },
                        }
                    }
                }
            }

            // Drain anything already queued so the emit covers the full burst.
            while rx.try_recv().is_ok() {
                bump_pending(&app_clone);
            }
            reset_pending(&app_clone);
            // Invalidate the corpus cache BEFORE emitting so the snapshot the
            // frontend fetches in response scans fresh data. Never touch
            // last_scan_at here: that timestamp reflects a completed scan.
            if let Some(app_state) = app_clone.try_state::<crate::AppState>() {
                app_state.invalidate_corpus();
            }
            last_emit = Some(Instant::now());
            let _ = app_clone.emit(
                "usage://updated",
                UsageUpdatedPayload {
                    at: chrono::Utc::now().to_rfc3339(),
                    kind: "fs".to_string(),
                },
            );

            if channel_closed && rx.is_empty() {
                set_running(&app_clone, false);
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relevant_path_filter_accepts_usage_logs_and_rejects_noise() {
        assert!(is_relevant_watch_path(Path::new(
            "C:\\Users\\u\\.claude\\projects\\p\\session.jsonl"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.codex/sessions/2026/01/a.jsonl"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.codex/archived_sessions/a.jsonl.zst"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.local/share/opencode/opencode.db-wal"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.local/share/opencode/opencode-stable.db"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.config/tokscale/settings.json"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.config/tokscale/cursor-cache/usage-2026.json"
        )));
        assert!(is_relevant_watch_path(Path::new(
            "/home/u/.gemini/tmp/123/chats/session-abc.json"
        )));

        assert!(!is_relevant_watch_path(Path::new(
            "/home/u/.config/tokscale/cache/pricing-litellm.json"
        )));
        assert!(!is_relevant_watch_path(Path::new(
            "/home/u/.cursor/extensions/ms.foo/package.json"
        )));
        assert!(!is_relevant_watch_path(Path::new(
            "/home/u/.claude/projects/p/notes.txt"
        )));
        assert!(!is_relevant_watch_path(Path::new(
            "/home/u/.claude/projects/cache/x.json"
        )));
        assert!(!is_relevant_watch_path(Path::new(
            "/home/u/.opencode/node_modules/pkg/package.json"
        )));
        assert!(!is_relevant_watch_path(Path::new(
            "/home/u/.local/share/opencode/opencode.db.lock"
        )));
    }

    #[test]
    fn event_kind_filter_ignores_access_events() {
        assert!(!event_kind_relevant(&notify::EventKind::Access(
            notify::event::AccessKind::Read
        )));
        assert!(event_kind_relevant(&notify::EventKind::Create(
            notify::event::CreateKind::File
        )));
        assert!(event_kind_relevant(&notify::EventKind::Modify(
            notify::event::ModifyKind::Data(notify::event::DataChange::Content)
        )));
    }
}
