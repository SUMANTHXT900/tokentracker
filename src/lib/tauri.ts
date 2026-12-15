import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useQuery, type QueryClient, type QueryFilters } from "@tanstack/react-query";

/**
 * Frontend mirrors of backend DTOs.
 * Source of truth: src-tauri/src/adapter.rs (tokscale-core).
 * Always uses real tokscale-core data: via Tauri IPC inside the desktop app,
 * or via the Vite real-data bridge (`/__tokentracker/*`) when opened in a browser.
 */

export interface UnifiedRowDTO {
  client: string;
  model: string;
  provider: string;
  session_id: string;
  workspace_key: string | null;
  workspace_label: string | null;
  timestamp: number;
  date: string; // YYYY-MM-DD
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  reasoning: number;
  cost: number;
  message_count: number;
}

export interface DailyDTO {
  date: string;
  tokens: number;
  cost: number;
  messages: number;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  reasoning: number;
}

export interface ModelRowDTO {
  model: string;
  provider: string;
  client: string;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  reasoning: number;
  tokens: number;
  cost: number;
  messages: number;
}

export interface SessionRowDTO {
  session_id: string;
  client: string;
  model: string;
  models?: string[];
  session_title?: string | null;
  workspace_key?: string | null;
  workspace_label?: string | null;
  agent?: string | null;
  tokens: number;
  input?: number;
  output?: number;
  cache_read?: number;
  cache_write?: number;
  reasoning?: number;
  cost: number;
  messages: number;
  first_seen: number;
  last_seen: number;
}

export interface ProjectRowDTO {
  workspace_key: string;
  workspace_label: string;
  tokens: number;
  cost: number;
  messages: number;
  sessions: number;
  last_seen?: number;
  clients?: string[];
  top_model?: string;
}

export interface UsageSnapshotDTO {
  rows: UnifiedRowDTO[];
  daily: DailyDTO[];
  models: ModelRowDTO[];
  sessions: SessionRowDTO[];
  projects: ProjectRowDTO[];
  total_tokens: number;
  total_cost: number;
  total_messages: number;
  clients: string[];
}

export interface RescanResultDTO {
  scanned_files: number;
  new_records: number;
  took_ms: number;
}

export interface LiveStatusDTO {
  watching: boolean;
  last_scan_at: string | null;
  pending_files: number;
  errors: string[];
}

export type TripScope = { kind: "all" } | { kind: "clients"; clients: string[] };
export type StopMode =
  | { kind: "manual" }
  | { kind: "after"; hours: number }
  | { kind: "idle"; minutes: number };

export interface TripDTO {
  trip_id: string;
  name: string;
  scope: TripScope;
  stop: StopMode;
  started_at: string;
  stopped_at: string | null;
  stop_reason: string | null;
  resumed?: boolean;
  /** True while the backend has this trip as the running session. */
  active: boolean;
}

export interface TripDeltaDTO {
  tokens: number;
  cost: number;
  messages: number;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  reasoning: number;
}

export interface TripClientDTO {
  client: string;
  tokens: number;
  cost: number;
  messages: number;
}

export interface TripDetailDTO {
  trip: TripDTO;
  baseline: { totals: { tokens: number; cost: number }; by_model: ModelRowDTO[] };
  deltas: TripDeltaDTO;
  models: ModelRowDTO[];
  clients: TripClientDTO[];
  sessions: number;
  duration_ms: number;
  top_model: string | null;
  peak_day: DailyDTO | null;
  daily: DailyDTO[];
}

export interface DeletedTripDTO {
  trip_id: string;
  was_active: boolean;
}

export interface Filters {
  clients: string[];
  since: string | null; // YYYY-MM-DD
  until: string | null; // YYYY-MM-DD
}

const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

/** Canonical filter: sorted/deduped clients, validated dates. Shared by Query keys + IPC. */
export function normalizeFilters(f: Partial<Filters> | null | undefined): Filters {
  const rawClients = Array.isArray(f?.clients) ? f.clients : [];
  const clients = [
    ...new Set(
      rawClients
        .filter((c): c is string => typeof c === "string")
        .map((c) => c.trim())
        .filter(Boolean),
    ),
  ].sort();
  let since = typeof f?.since === "string" ? f.since.trim() || null : null;
  let until = typeof f?.until === "string" ? f.until.trim() || null : null;
  if (since && !DATE_RE.test(since)) since = null;
  if (until && !DATE_RE.test(until)) until = null;
  if (since && until && since > until) {
    // Clamp inverted ranges instead of sending a silently-empty scan.
    const t = since;
    since = until;
    until = t;
  }
  return { clients, since, until };
}

export function filterKey(f: Filters): [string, string, string | null, string | null] {
  const n = normalizeFilters(f);
  return ["usage", n.clients.join(","), n.since, n.until];
}

/**
 * Invalidate matching queries without cancelling in-flight Tauri fetches.
 * If a matching query was already fetching (possibly with pre-mutation data),
 * schedule exactly one follow-up refetch once that fetch settles.
 */
export function invalidateNonCancelling(
  queryClient: QueryClient,
  filters: QueryFilters,
): Promise<void> {
  const hadInflight = queryClient.isFetching(filters) > 0;
  const first = queryClient.invalidateQueries(filters, { cancelRefetch: false });
  if (!hadInflight) return first;
  return first
    .then(() => queryClient.invalidateQueries(filters, { cancelRefetch: false }))
    .catch(() => {});
}

export interface DebouncedVoid {
  (): void;
  /** Permanently cancel any pending invocation (safe to call in effect cleanup). */
  cancel(): void;
}

/** Trailing-edge debounce for watcher invalidations (750ms). */
export function debounceVoid(fn: () => void, ms: number): DebouncedVoid {
  let t = 0;
  let cancelled = false;
  const debounced = (() => {
    if (cancelled) return;
    window.clearTimeout(t);
    t = window.setTimeout(() => {
      t = 0;
      if (!cancelled) fn();
    }, ms);
  }) as DebouncedVoid;
  debounced.cancel = () => {
    cancelled = true;
    window.clearTimeout(t);
    t = 0;
  };
  return debounced;
}

function hasTauriIpc(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export async function cmdSnapshot(f: Filters): Promise<UsageSnapshotDTO> {
  const n = normalizeFilters(f);
  if (hasTauriIpc()) {
    return invoke<UsageSnapshotDTO>("get_usage_snapshot", {
      clients: n.clients.length > 0 ? n.clients : null,
      since: n.since,
      until: n.until,
    });
  }

  // Browser dev mode: fetch real tokscale-core snapshot from Vite bridge.
  // Failures (including file:// preview with no bridge) throw so callers
  // surface an error instead of faking zero usage.
  const params = new URLSearchParams();
  if (n.clients.length > 0) params.set("clients", n.clients.join(","));
  if (n.since) params.set("since", n.since);
  if (n.until) params.set("until", n.until);
  const qs = params.toString();
  const res = await fetch(`/__tokentracker/snapshot${qs ? `?${qs}` : ""}`);
  if (!res.ok) {
    throw new Error(`snapshot HTTP ${res.status}`);
  }
  return (await res.json()) as UsageSnapshotDTO;
}

export async function cmdRescan(): Promise<RescanResultDTO> {
  if (hasTauriIpc()) {
    return invoke<RescanResultDTO>("rescan_now", {});
  }
  try {
    const res = await fetch("/__tokentracker/rescan");
    if (res.ok) return (await res.json()) as RescanResultDTO;
  } catch {
    // ignore
  }
  return { scanned_files: 0, new_records: 0, took_ms: 0 };
}

export async function cmdLiveStatus(): Promise<LiveStatusDTO> {
  if (hasTauriIpc()) {
    return invoke<LiveStatusDTO>("get_live_status", {});
  }
  try {
    const res = await fetch("/__tokentracker/live-status");
    if (res.ok) return (await res.json()) as LiveStatusDTO;
  } catch {
    // ignore
  }
  return { watching: false, last_scan_at: null, pending_files: 0, errors: [] };
}

export async function cmdListTrips(): Promise<TripDTO[]> {
  // Browser dev bridge has no trip store; desktop must surface IPC errors so
  // the logbook can show a retry state instead of a false empty list.
  if (!hasTauriIpc()) return [];
  return invoke<TripDTO[]>("list_trips");
}

export async function cmdStartTrip(
  name: string,
  scope: TripScope,
  stop: StopMode,
): Promise<TripDTO> {
  return invoke<TripDTO>("start_trip", { name, scope, stop });
}

export async function cmdStopTrip(tripId: string): Promise<TripDTO> {
  // Tauri v2 camelCases command arguments; the Rust parameter is `trip_id`,
  // so it must arrive as `tripId`.
  return invoke<TripDTO>("stop_trip", { tripId });
}

export async function cmdGetTrip(tripId: string): Promise<TripDetailDTO> {
  // Same Tauri v2 argument mapping as stop_trip.
  return invoke<TripDetailDTO>("get_trip", { tripId });
}

export async function cmdDeleteTrip(tripId: string): Promise<DeletedTripDTO> {
  // Same Tauri v2 argument mapping as stop_trip.
  return invoke<DeletedTripDTO>("delete_trip", { tripId });
}

export async function onUsageUpdated(cb: (payload?: unknown) => void): Promise<() => void> {
  try {
    // Static import: @tauri-apps/api/window already pulls in the event module,
    // and keeping this static avoids a dynamic-import build warning. Outside
    // Tauri `listen` rejects and callers get a harmless no-op unsubscribe.
    return await listen<unknown>("usage://updated", (e) => {
      cb(e.payload);
    });
  } catch {
    return () => {};
  }
}

export async function onTripStopped(
  cb: (info: { trip_id: string; reason: string }) => void,
): Promise<() => void> {
  try {
    return await listen<{ trip_id: string; reason: string }>("trip://stopped", (e) => {
      cb(e.payload);
    });
  } catch {
    return () => {};
  }
}

export function useSnapshot(f: Filters, options?: { enabled?: boolean }) {
  const n = normalizeFilters(f);
  return useQuery({
    queryKey: filterKey(n),
    queryFn: () => cmdSnapshot(n),
    enabled: options?.enabled ?? true,
    staleTime: 15_000,
    gcTime: 10 * 60_000,
    // Keep previous data visible while a new filter/range loads; callers
    // inspect `isPlaceholderData` to label it as stale/syncing.
    placeholderData: (prev) => prev,
    refetchOnWindowFocus: false,
    // Refetch stale/invalidated cached snapshots when a view mounts (e.g.
    // UsageDetail periods after watcher invalidations while unmounted).
    refetchOnMount: true,
    structuralSharing: true,
    // A snapshot failure may mean a slow scan; never auto-rerun it. The UI
    // exposes a manual Retry instead.
    retry: false,
  });
}

export function useLiveStatus() {
  return useQuery({
    queryKey: ["live-status"],
    queryFn: cmdLiveStatus,
    staleTime: 10_000,
    gcTime: 5 * 60_000,
    placeholderData: (prev) => prev,
    refetchOnWindowFocus: false,
    retry: 1,
  });
}

export function useTrips(options?: { enabled?: boolean }) {
  return useQuery({
    queryKey: ["trips"],
    queryFn: cmdListTrips,
    enabled: options?.enabled ?? true,
    staleTime: 10_000,
    gcTime: 5 * 60_000,
    placeholderData: (prev) => prev,
    refetchOnWindowFocus: false,
    retry: 1,
    // Poll only while a live session exists; watcher/stop events are the
    // primary freshness signal and callers can disable the hook entirely.
    refetchInterval: (query) => {
      const trips = query.state.data;
      return trips?.some((t) => t.active || !t.stopped_at) ? 15_000 : false;
    },
  });
}

export function useTripDetail(tripId: string | null, live: boolean) {
  return useQuery({
    queryKey: ["trip", tripId],
    queryFn: () => cmdGetTrip(tripId as string),
    enabled: !!tripId,
    staleTime: 10_000,
    gcTime: 5 * 60_000,
    // No placeholderData: never flash another trip's detail while loading this id.
    refetchOnWindowFocus: false,
    // Refetch an invalidated/stale cached detail when a trip view remounts.
    refetchOnMount: true,
    retry: 1,
    refetchInterval: live ? 15_000 : false,
  });
}
