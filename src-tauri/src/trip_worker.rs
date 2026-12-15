//! Trip auto-stop worker: enforces `after` / `idle` stop modes.
//!
//! Pure decision logic lives in `trips::check_auto_stop`. This worker only
//! schedules checks (every 60s, only when an auto trip is active), reads the
//! shared corpus cache for idle activity, marks the trip stopped atomically
//! under the trip operation lock, clears `active_trip` if it matches,
//! persists, and emits `trip://stopped { trip_id, reason }`. Frontend refetches
//! trips.

use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager};

use crate::adapter::UnifiedRowDTO;
use crate::trips::{self, TripConfig};

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn start_trip_worker(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        use tokio::time::{sleep, Duration};
        loop {
            sleep(Duration::from_secs(60)).await;

            // Collect auto trips needing a check (clone to avoid holding lock).
            let candidates: Vec<TripConfig> = match app.try_state::<crate::AppState>() {
                Some(state) => state
                    .trips
                    .lock()
                    .map(|t| t.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| t.ended_at_ms.is_none() && t.stop_mode != "manual")
                    .collect(),
                None => continue,
            };

            if candidates.is_empty() {
                continue;
            }

            // Single shared corpus scan per tick: derive all idle last-activity
            // maxima from the cached corpus instead of N full priced scans.
            // A failed scan must NOT look like "zero activity": skip idle
            // candidates for this tick instead of auto-stopping them.
            let mut idle_rows: Option<Arc<Vec<UnifiedRowDTO>>> = None;
            let mut idle_scan_failed = false;
            if candidates.iter().any(|t| t.stop_mode == "idle") {
                match app.try_state::<crate::AppState>() {
                    Some(state) => {
                        state.ensure_pricing().await;
                        // Refresh if the corpus is older than ~50s (the worker
                        // ticks every 60s), covering clients not watched by
                        // notify while still reusing a just-completed scan.
                        match state
                            .ensure_corpus_recent(std::time::Duration::from_secs(50))
                            .await
                        {
                            Ok(corpus) => idle_rows = Some(corpus.rows.clone()),
                            Err(err) => {
                                eprintln!("tokentracker: trip worker scan failed: {err}");
                                idle_scan_failed = true;
                            }
                        }
                    }
                    None => idle_scan_failed = true,
                }
            }

            for trip in candidates {
                if trip.stop_mode == "idle" && idle_scan_failed {
                    continue;
                }
                // Single clock read per trip so the check and the close agree.
                let now = now_ms();
                let (reason, ended_at) = if trip.stop_mode == "after" {
                    match trips::check_auto_stop(&trip, now, None) {
                        Some(reason) => {
                            // Retroactive close at the deadline (matches
                            // `reconcile_on_startup`), not at the 60s tick.
                            let deadline = trip
                                .started_at_ms
                                .saturating_add(trip.stop_after_ms.unwrap_or(0).max(0));
                            (Some(reason), deadline)
                        }
                        None => (None, 0),
                    }
                } else if trip.stop_mode == "idle" {
                    // Idle needs last activity: filter the shared tick corpus.
                    // Uses the same case-insensitive client scope and effective
                    // timestamp fallback as trip detail/baseline aggregation.
                    let last = idle_rows.as_ref().and_then(|rows| {
                        rows.iter()
                            .filter(|r| {
                                trips::row_in_trip_window(r, trip.started_at_ms, None)
                                    && trips::client_in_trip_scope(
                                        &r.client,
                                        trip.clients.as_deref(),
                                    )
                            })
                            .map(crate::adapter::effective_timestamp_ms)
                            .max()
                    });
                    match trips::check_auto_stop(&trip, now, last) {
                        Some(reason) => {
                            let anchor = last.unwrap_or(trip.started_at_ms);
                            let deadline =
                                anchor.saturating_add(trip.idle_after_ms.unwrap_or(0).max(0));
                            (Some(reason), deadline.min(now))
                        }
                        None => (None, 0),
                    }
                } else {
                    (None, 0)
                };

                if let Some(reason) = reason {
                    // Atomically re-check + mark stopped + clear active + persist
                    // under the same trip operation lock used by manual commands.
                    // Skip trips that already ended (manual stop/delete won):
                    // never overwrite an existing end time or emit duplicates.
                    let stopped_id = {
                        let state = match app.try_state::<crate::AppState>() {
                            Some(s) => s,
                            None => continue,
                        };
                        let op = state.lock_trip_ops();
                        let stopped = {
                            let mut trips = state
                                .trips
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            match trips.iter_mut().find(|t| t.id == trip.id) {
                                Some(t) if t.ended_at_ms.is_none() => {
                                    *t = trips::trip_stop_at(
                                        t.clone(),
                                        ended_at,
                                        Some(reason.clone()),
                                    );
                                    Some(t.id.clone())
                                }
                                _ => None,
                            }
                        };
                        let Some(stopped_id) = stopped else {
                            continue;
                        };
                        {
                            let mut active = state
                                .active_trip
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if active.as_ref().map(|a| a.id.as_str())
                                == Some(stopped_id.as_str())
                            {
                                *active = None;
                            }
                        }
                        // Persist BEFORE emitting: a crash between emit and
                        // persist previously left disk still "active",
                        // resurrecting the trip on restart.
                        crate::persist_trips(&state);
                        drop(op);
                        stopped_id
                    };

                    let _ = app.emit(
                        "trip://stopped",
                        serde_json::json!({ "trip_id": stopped_id, "reason": reason }),
                    );
                    // Best-effort OS notification (silent fail in browser/dev).
                    #[cfg(desktop)]
                    {
                        use tauri_plugin_notification::NotificationExt;
                        let reason_label = match reason.as_str() {
                            "time-elapsed" => "Time limit reached",
                            "idle-timeout" => "Idle timeout",
                            "manual" => "Manual stop",
                            other => other,
                        };
                        let _ = app
                            .notification()
                            .builder()
                            .title("Focus session stopped")
                            .body(format!("{} · {}", trip.name, reason_label))
                            .show();
                    }
                }
            }
        }
    });
}
