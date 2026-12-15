# Architecture — tokentracker

> Local-first token/cost tracker. Tauri v2 + React + local log parsing through `tokscale-core`.
> Status: reflects the v0.8.0 implementation. `package.json`, `src/`, and `src-tauri/Cargo.toml` are owned by their respective code; this document describes how they fit together.

## 1. Engine

- **Engine crate: `tokscale-core v4.19.1` (pinned).**
  - Upstream: `tokscale-core` library from [github.com/junhoyeo/tokscale](https://github.com/junhoyeo/tokscale). See `ATTRIBUTION.md`.
  - Reuse scope: **core parsing/aggregation lib only**. No TUI code, no upstream frontend code, no submit/leaderboard modules.
  - Pin: exact tag `v4.19.1` in `src-tauri/Cargo.toml`; bumps are manual + reviewed.
  - License: MIT (attributed, see `ATTRIBUTION.md`).

### Adapter boundary

```
Frontend (React/TS, src/) 
  └─ invoke() ─> Tauri commands (src-tauri/src/lib.rs, adapter-backed)
                    └─ Adapter layer (src-tauri/src/adapter.rs) + in-memory corpus cache
                         └─ tokscale-core v4.19.1 (pure lib: parse + aggregate + caches)
                              └─ Local sources: JSONL logs (Codex sessions, Claude projects, …)
                                                and SQLite databases where used by a client
```

Rules:

1. `tokscale-core` is never called from frontend. All access goes through `adapter.rs` / Tauri commands.
2. Adapter responsibilities:
   - Resolve source paths per OS (macOS/Linux/Windows) via `tokscale-core`'s scanners.
   - Normalize upstream `UnifiedMessage` rows into local `UsageRecord` fields (client, model, provider, session, workspace, timestamp, token breakdown, cost, message count) and aggregate them into snapshot rollups (daily, models, sessions, projects, clients).
   - Parse through `tokscale-core`, which owns its **persistent source-message cache** (`source-message-cache-v2` shards plus a lock file under its local cache directory, `%APPDATA%\tokscale\cache` on Windows; fingerprint-checked per source file). Warm scans re-parse only changed or new sources. The app layer on top keeps an **in-memory corpus/snapshot cache** with **single-flight** deduplication: concurrent snapshot requests share one parse, and repeated reads avoid re-scanning until invalidated.
   - There is no app-level SQLite/fixture cache and no file-cursor table: `src-tauri` reads agent logs through `tokscale-core` on demand and never blocks a read on a separate writer process.
   - Compute pricing via `tokscale-core`'s public catalogs (disk cache, 1-hour TTL, lazy initialization; optional local `custom-pricing.json` overrides — see §4).
   - Expose trip-mode filtering (time-window lenses, see §6).
3. Upstream upgrades must not change `UsageRecord` schema without a migration + spec update here.

## 2. Tauri commands (stable API surface)

Registered from `src-tauri/src/lib.rs` (`tauri::generate_handler!`). Frontend may only use these:

| Command | Args | Returns | Notes |
|---|---|---|---|
| `get_usage_snapshot` | `{ clients?: string[], since?: string, until?: string }` | `UsageSnapshotDTO` | Primary read path. Filtered by validated YYYY-MM-DD dates and client allow-list; returns daily/models/sessions/projects rollups (top 500 sessions/projects, raw `rows` cleared to cap IPC payload). Served by the in-memory corpus cache + single-flight parse. |
| `cmd_scan` | `{ home?: string, clients?: string[], since?: string, until?: string }` | `UsageSnapshotDTO` | Low-level scan command (optional explicit home); not used by the dashboard. |
| `rescan_now` | `{}` | `{ scanned_files, new_records, took_ms }` | Manual rescan trigger; server-side 5s debounce. `new_records` is reported as 0 (delta tracking lives in `tokscale-core`'s cache, not here). |
| `get_live_status` | `{}` | `{ watching: bool, last_scan_at, pending_files, errors[] }` | Watcher heartbeat; errors are surfaced here. |
| `list_trips` | `{}` | `TripDTO[]` | Trip history. |
| `start_trip` | `{ name: string, scope: TripScope, stop: StopMode }` | `TripDTO` | See §6. Rejects if another trip is running. |
| `stop_trip` | `{ trip_id: string }` | `TripDTO` | Manual stop; idempotent, emits `trip://stopped` only on running→stopped. |
| `delete_trip` | `{ trip_id: string }` | `{ trip_id, was_active }` | Removes a trip (and clears the active slot if it matches). |
| `get_trip` | `{ trip_id: string }` | `TripDetailDTO { baseline, deltas, daily[] }` | Live time-window delta: reads the shared corpus cache (refreshing on invalidation) and filters rows to the trip's `[started_at, ended_at_or_now]` + client scope; aggregated detail is memoized per trip + generations. |
| `check_for_updates` | — | — | Frontend-only: `src/updater.tsx` calls `check()` from `@tauri-apps/plugin-updater`; no Tauri command. |

Legacy `cmd_trip_start` / `cmd_trip_stop` remain registered alongside the frontend trip API. There is no persisted settings command.

No `submit_*`, no `leaderboard_*`, no `telemetry_*` commands. Any PR adding one must update this doc + privacy section or be rejected.

Events emitted (backend → frontend):

| Event | Payload | When |
|---|---|---|
| `usage://updated` | `{ at: ISO, kind: "fs" }` from the watcher; empty payload from the pricing refresh | Watcher debounce fires after agent logs change, or the 3-hour pricing refresh swaps in a new catalog. Frontend invalidates the usage snapshot query. |
| `trip://stopped` | `{ trip_id: string, reason: "manual" \| "after" \| "idle" }` | Manual stop, auto-stop worker, or trip close. |

## 3. Frontend pages & state

Owned by frontend code (`src/`). Single-page shell — no URL router and no telemetry-gated routes. Navigation is local UI state in `src/store.ts` (Zustand):

| Page | Main UI |
|---|---|
| `overview` | Hero totals, daily chart, model donut, activity heatmap, sessions/projects summaries |
| `usage` | Day/week/month detail and period comparisons (lazy `UsageDetail`) |
| `sessions` | Searchable session ledger |
| `projects` | Per-workspace tokens/cost/model mix |
| `models` | Model breakdown with cache/reasoning telemetry |
| `calendar` | Coding-cadence heatmap |
| `trips` | Focus session list, setup modal, and live delta view (see §6) |
| `cards` | Share-card studio (`PngCards`, lazy; `html-to-image` lazy-loaded on export) |
| `settings` | Update status/check and local status; no account/login UI |

State:

- Data fetching via TanStack Query (`src/lib/tauri.ts`) keyed by snapshot filters, `["live-status"]`, `["trips"]`, `["trip", id]`; invalidated on Tauri `usage://updated` / `trip://stopped` events with coalesced, non-cancelling refresh loops. Active trips use a 15s liveness poll (live trip detail while open); no analytics or beacons.
- Heavy UI is code-split with `React.lazy`: chart components (which import ECharts) and large modals are separate async chunks. Vite `manualChunks` groups ECharts+zrender+tslib (`charts`), React (`vendor`), Motion (`motion`), and TanStack Query (`query`), so `charts` only loads when a chart renders and never blocks first paint.
- UI fonts (JetBrains Mono, Outfit, Plus Jakarta Sans; latin-subset variable WOFF2) are bundled from `src/assets/fonts/` via `@font-face` rules in `src/index.css` with `font-display: swap`. No external font request is made.

## 4. Network / privacy guarantee

1. **No submit / leaderboard / telemetry.** Upstream `tokscale` TUI ships opt-in submit + leaderboard; we do **not** compile or expose those modules. `grep -r "submit\|leaderboard\|telemetry" src-tauri/src` must be empty in CI (add as lint step).
2. **Outbound network is limited to two functions:**
   - **(a) Pricing catalogs — automatic.** Cost lookup is delegated to `tokscale-core`, which loads three public datasets and caches each on disk for **1 hour** (`pricing/cache.rs`, `CACHE_TTL_SECS = 3600`): LiteLLM (`raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json`), OpenRouter (`openrouter.ai/api/v1/models`, then `openrouter.ai/api/v1/models/{id}/endpoints` for catalog entries whose prefix is in a static author map), and models.dev (`models.dev/api.json`). The pricing service initializes lazily from the on-disk cache on first use and never blocks a snapshot on the network; any failed source degrades to its stale cache, so offline use keeps the last catalog. At startup, if any cache file is missing or older than 1h, and every 3 hours after that, a headless `--refresh-pricing` helper process runs in the background (a fresh process is required because the in-process service is a `OnceCell`, so the 1-hour disk TTL is re-checked). Only when the refreshed catalog actually differs semantically from the previous one does the app rebuild the service, swap it into `AppState`, bump the pricing generation, and emit `usage://updated` so the dashboard recalculates costs. There is no user-triggered pricing refresh button.
   - **(b) Update check — notify-only.** `tauri-plugin-updater` GETs `https://github.com/SUMANTHXT900/tokentracker/releases/latest/download/latest.json` once at launch and when the user clicks Settings → Updates → Check for updates. The URL has no `{{current_version}}` placeholder and no query parameters; the only client-derived value is the plugin's User-Agent (`tauri-plugin-updater/<plugin version>`). Downloads, installs, and restarts happen only after explicit user clicks; bundles are signature-verified.
   - **(Fonts are not network traffic.)** The UI typefaces are self-hosted: latin-subset variable WOFF2 files live in `src/assets/fonts/`, bundled by Vite and declared with `@font-face` in `src/index.css`. The production CSP (`font-src 'self' data:`) allows them; no request is made to Google Fonts or any font host.
   - Nothing else: no analytics, crash reporting, telemetry, accounts, or other background calls.
3. **No usage data is sent.** Pricing requests are catalog-only: the OpenRouter per-model calls iterate the full public `/models` response filtered by a static author-prefix map (`pricing/openrouter.rs::get_author_provider_name`), not the user's used models. No request includes a token count, cost, model-usage list, session ID/title, workspace/project name, path, or identifier. **Never sent to any server:** prompt/message content, session titles, token counts, costs, model usage, workspace/project names, file paths, API keys/credentials, or any user identifier.
4. **Filesystem scope:** the backend reads known local agent-log roots (Codex, Claude, and the other supported `tokscale-core` clients) plus its own app-data (e.g. `trips.json`, window state). `tokscale-core` maintains its local cache (persistent source-message cache shards and pricing catalogs) under its own cache directory (`%APPDATA%\tokscale\cache` on Windows); optional `custom-pricing.json` is read from its config directory. The frontend is not granted filesystem/dialog/notification plugin permissions. No full-disk sweep, and file contents are never uploaded.
5. **Local data stays local:** parsed rows (model, tokens, cost, timestamps, session ID/title, workspace label) and aggregation rollups are returned only over local IPC; `trips.json`, window state, and `tokscale-core`'s local cache stay on disk on this machine. Prompt/message bodies are not part of `UsageSnapshotDTO`.
6. **Updates:** notify-only stable GitHub Releases (see `.github/workflows/release.yml`); Tauri v2 updater config uses only `pubkey`, `endpoints`, and optional Windows install mode. No beta/nightly auto-channel.

## 5. Live watcher & data refresh design

Goal: dashboard feels live (≈2–5s lag) without re-parsing GBs of JSONL on every event.

```
notify (RecommendedWatcher, recursive on existing agent roots, max 16)
  │  non-access create/modify/remove on relevant usage-log paths
  ▼
trailing debounce (800 ms quiet window, ≥3 s between emits; bursts merge)
  │  no parsing in the watcher thread
  ▼
invalidate in-memory corpus cache → app.emit("usage://updated", { at, kind: "fs" })
  ▼
frontend listener invalidates the snapshot query → get_usage_snapshot
  ▼
backend in-memory corpus cache + single-flight parse
  └─ tokscale-core persistent source-message cache skips unchanged files
```

Details:

- **Watcher signals; IPC reads parse.** The notify thread only filters events, coalesces bursts, invalidates the backend corpus cache, and emits `usage://updated`. There is no app-level `cache.sqlite`, cursor table, SQLite WAL reader, or periodic poll loop in this repo: parsing happens when the frontend refetches `get_usage_snapshot` (or `get_trip` / the trip worker requests the corpus).
- **Watched roots & filtering:** existing candidate dirs for local agent logs (Claude, Codex, OpenCode, Gemini, Cursor, tokscale config, plus `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `GEMINI_CLI_HOME` / `XDG_DATA_HOME` / `TOKSCALE_CONFIG_DIR` overrides) are deduplicated and capped at 16. Events on cache/tmp/node_modules/extension trees, lock/tmp/log files, or unrelated extensions are ignored so a busy config directory cannot trigger scan storms.
- **Debounce/throttle:** events extend an 800 ms quiet window (trailing debounce) and emits are spaced at least 3 s apart without dropping trailing events (bursts arriving during the wait merge into the next emit). The corpus cache is invalidated before the emit, and `last_scan_at` is only updated when a scan completes. `WatcherState` tracks `running` (true only once at least one root is actually watched), `pending`, and a bounded `errors` list (last 10) for `get_live_status`.
- **Warm scan cost:** `tokscale-core`'s persistent source-message cache (`source-message-cache-v2` shards, fingerprint-checked per source file) skips unchanged sources; only changed/new files are re-parsed. The backend's in-memory corpus cache serves repeat reads and single-flight deduplicates concurrent scans; `rescan_now` forces a fresh scan and is debounced server-side (5 s).
- **Trip auto-stop worker:** runs every 60 s only when a non-manual trip is active; when any idle trip is active it uses the shared corpus, forcing a rescan if the cached snapshot is older than ~50 s so clients outside the watcher roots still count as activity (skipping idle checks for that tick if the scan fails, rather than treating failure as zero activity), checks `after`/`idle` deadlines using the same client-scope and timestamp rules as trip detail, stops under the trip operation lock, persists before emitting `trip://stopped`, and reconciles idle trips on the first scan after a restart.
- **Emit:** `app.emit("usage://updated", payload)` via `tauri::Emitter`. The frontend registers listeners through `src/lib/tauri.ts` (`onUsageUpdated`, `onTripStopped`) and invalidates React Query caches. No polling from the frontend.

## 6. Trip mode spec

Trips = scoped, time-window-bounded cost lenses (e.g. "weekend hack", "client X sprint"), surfaced in the UI as Focus sessions.

### 6.1 Setup modal (`TripSetupModal`)

Step 1 — Scope (required, radio):

- `All` — all clients/sources (default).
- `Specific clients` — multi-select checkboxes for available clients. At least one required if not All. Stored as `TripScope { kind: "all" } | { kind: "clients", clients: ["codex","claude"] }`.

Step 2 — Stop mode (required, radio + conditional input):

- `manual` — runs until user clicks Stop. No timer.
- `after: N hours` — number input (0.5–168h). The 60-second trip worker stops the trip at `started_at + N` and emits `trip://stopped { reason: "after" }` (retroactive `ended_at` at the deadline; startup reconcile uses reason `time-elapsed` for already-expired trips).
- `idle: M minutes` — number input (5–480m). The trip worker scans live rows for the trip's client scope, finds the latest in-scope record timestamp, and auto-stops once there has been no in-scope activity for M minutes; emits `trip://stopped { reason: "idle" }`.

Step 3 — Name (text, default `Trip <date>`), current baseline preview, Confirm.

### 6.2 Baseline + persistence (as built)

- Trips are time-window lenses, not copies of data: `TripConfig { started_at_ms, ended_at_ms?, clients?, stop_mode, stop_reason? }`. `get_trip` reads the shared corpus cache (refreshing on watcher/pricing invalidation) and derives (a) the in-window delta over `[started_at, ended_at_or_now]` filtered by client allow-list, and (b) a baseline of all same-scope usage strictly before `started_at_ms` (totals + per-model). Deltas and daily rollups always reflect current logs and pricing.
- Trips persist in `trips.json` (Tauri app-data dir), written atomically on every start/stop/auto-stop/delete and loaded in `setup()`. Closing the app never loses a trip.
- On startup restore: active trips are flagged `resumed`; expired `after` trips are closed retroactively at their deadline (`started_at + N`, reason `time-elapsed`); `idle` trips reconcile via the worker's next scan (≤60s). Usage from while the app was closed is included automatically — it lives in the agent logs on disk.
- Deltas are **not** stored counters — they are recomputed live from logs via the backend's cached parse path.

### 6.3 Edge cases

- Corrupt `trips.json` → quarantined aside (`trips.json.corrupt-<ts>`), history restarts empty — one bad write never bricks trips.
- Scope `clients` unknown to this build still filter by exact match, no migration needed.
- Restart with an active trip: manual trips resume live (delta covers the closed interval); `after` trips past deadline close at the deadline; `idle` trips close on the worker's next scan if quiet.

---

*Engine pin + reuse disclosed in `ATTRIBUTION.md`. Privacy deltas from upstream (removed submit/leaderboard) intentional.*
