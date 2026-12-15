import { useCallback, useEffect, useRef, useState } from "react";
import { DownloadSimple } from "@phosphor-icons/react";
import { check } from "@tauri-apps/plugin-updater";
import { getVersion } from "@tauri-apps/api/app";
import { relaunch } from "@tauri-apps/plugin-process";
import { cn } from "./lib/cn";

/** Notify-only updater: stable channel, everything user-gated via toasts. */
export type UpdateCheckState =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "uptodate"; at: string }
  | { kind: "failed"; at: string };

export type UpdateDownloadState =
  | { kind: "idle" }
  | { kind: "working"; bytes: number; total: number | null; phase: "downloading" | "installing" }
  | { kind: "ready" }
  | { kind: "failed"; message: string };

/** No progress event for this long while downloading → treat as stalled. */
const STALL_TIMEOUT_MS = 60_000;
/** Hard ceiling for check + download + install before surfacing a timeout. */
const OVERALL_TIMEOUT_MS = 10 * 60_000;
/** Rust-side request timeout for manifest checks. The JS race timers use
 *  CHECK_TIMEOUT_MS + 5s as a backstop so a slow-but-valid response is not
 *  failed just before the backend answers. */
const CHECK_TIMEOUT_MS = 30_000;

/** Turn plugin/backend failures into actionable copy with a next step. */
function toUpdateError(e: unknown): string {
  const raw = e instanceof Error ? e.message : typeof e === "string" ? e : "";
  const msg = raw.replace(/^Error:\s*/, "").trim();
  const lower = msg.toLowerCase();
  if (!msg || lower === "[object object]") {
    return "The update failed before any details arrived. Check your connection, then Retry.";
  }
  if (/(timeout|timed out|deadline)/.test(lower)) {
    return "The update timed out. Check your connection, then Retry.";
  }
  if (/(offline|network|econn|enotfound|failed to fetch|fetch failed|connection)/.test(lower)) {
    return `No connection to the update server (${msg}). Reconnect, then Retry.`;
  }
  if (/(signature|verify|verification|pubkey|hash|checksum|integrity)/.test(lower)) {
    return "Signature verification failed — the download was rejected and nothing was installed. Retry; if it repeats, reinstall from the latest release.";
  }
  if (/(404|not found|latest\.json)/.test(lower)) {
    return "The update manifest was not found on the release server. Retry; if it repeats, reinstall from the latest release.";
  }
  return `${msg} — nothing was installed. Retry, or reinstall from the latest release.`;
}

/** Release an Update plugin handle without letting close() errors escape. */
function closeUpdateHandle(update: Awaited<ReturnType<typeof check>> | null | undefined): void {
  if (!update) return;
  try {
    const pending = update.close();
    if (pending && typeof pending.catch === "function") pending.catch(() => {});
  } catch {
    /* release-only */
  }
}

/**
 * The boot check is scheduled from mount on an idle callback (≤6s deferral)
 * and deliberately does NOT wait for the usage snapshot: the check is a
 * small Rust-side network request, and gating it on first-scan completion
 * made updates appear dead on machines with large agent logs (the scan can
 * take minutes, so the check — and any update offer — never fired).
 */
export function useUpdater() {
  const [available, setAvailable] = useState<null | {
    version: string;
    body: string | undefined;
  }>(null);
  const [checked, setChecked] = useState(false);
  const [checkState, setCheckState] = useState<UpdateCheckState>({ kind: "idle" });
  const [appVersion, setAppVersion] = useState<string | null>(null);
  const [download, setDownload] = useState<UpdateDownloadState>({ kind: "idle" });
  /** Toast announcer hidden for this session; the offer itself stays in Settings. */
  const [snoozed, setSnoozed] = useState(false);
  /** Release-notes popup visibility. */
  const [notesOpen, setNotesOpen] = useState(false);
  /** Version successfully installed this session but not yet restarted into. */
  const [installedVersion, setInstalledVersion] = useState<string | null>(null);
  const installedVersionRef = useRef<string | null>(null);
  /** True when the installed payload is waiting on a restart (survives dismiss). */
  const [restartPending, setRestartPending] = useState(false);
  /** Last completed check (any outcome) — drives Settings "last checked". */
  const [lastCheckedAt, setLastCheckedAt] = useState<string | null>(null);
  /** Last check failure, human-readable — drives Settings error copy. */
  const [checkError, setCheckError] = useState<string | null>(null);
  /** True while a downloadAndInstall flight is outstanding (re-entry guard). */
  const activeDownloadRef = useRef(false);
  /** Generation counter: stale flights (e.g. after a timeout) may not touch state. */
  const downloadRunRef = useRef(0);
  /** Re-entry guard for manual update checks. */
  const checkingRef = useRef(false);
  /** Run generation shared by boot + manual checks: only the newest may commit. */
  const checkRunRef = useRef(0);
  /** True once a user-triggered check/download has run; suppresses the boot check. */
  const manualCheckRanRef = useRef(false);
  /** True once the one-shot boot check settled; prevents re-runs on ready toggles. */
  const bootCheckFinishedRef = useRef(false);
  /** Timer against a never-settling boot check; cleared on unmount. */
  const bootTimeoutRef = useRef(0);
  /** Manual check timeout timer; cleared on settle/unmount. */
  const manualCheckTimerRef = useRef(0);

  useEffect(() => {
    // Unmount: clear pending check timers and invalidate in-flight check runs so
    // late settlements only release handles (in finally) and never set state.
    return () => {
      if (bootTimeoutRef.current) window.clearTimeout(bootTimeoutRef.current);
      bootTimeoutRef.current = 0;
      if (manualCheckTimerRef.current) window.clearTimeout(manualCheckTimerRef.current);
      manualCheckTimerRef.current = 0;
      checkRunRef.current += 1;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    getVersion()
      .then((v) => {
        if (!cancelled) setAppVersion(v);
      })
      .catch(() => {
        /* browser dev — no app version */
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const applyResult = useCallback(
    (update: Awaited<ReturnType<typeof check>>) => {
      const at = new Date().toISOString();
      setLastCheckedAt(at);
      setCheckError(null);
      // Plugin contract: check() resolves non-null iff an update is
      // available. (`available` is deprecated and always true — the old
      // code branched on it inconsistently between check and download.)
      if (update) {
        const version = update.version;
        const body = update.body;
        // Metadata-only handle: the real download re-checks on click, so
        // release this backend resource immediately instead of leaking it.
        closeUpdateHandle(update);
        setAvailable({ version, body });
        if (!activeDownloadRef.current) {
          setDownload({ kind: "idle" });
        }
        // A fresh offer un-snoozes the announcer.
        setSnoozed(false);
        // Re-offered version we already installed this session = the binary
        // is simply still old until restart — pending, not a fresh offer.
        // (Feed has no update at all → definitely not pending.)
        setRestartPending(installedVersionRef.current != null && version === installedVersionRef.current);
        setCheckState({ kind: "idle" });
        return;
      }
      setAvailable(null);
      setRestartPending(false);
      setCheckState({ kind: "uptodate", at });
    },
    [],
  );

  useEffect(() => {
    let cancelled = false;
    let timer = 0;
    let idleId: number | null = null;
    const w = window as unknown as {
      requestIdleCallback?: (cb: () => void, opts?: { timeout: number }) => number;
      cancelIdleCallback?: (id: number) => void;
    };
    const stopBootTimer = () => {
      if (bootTimeoutRef.current) {
        window.clearTimeout(bootTimeoutRef.current);
        bootTimeoutRef.current = 0;
      }
    };

    const runBootCheck = async () => {
      if (cancelled) return;
      if (bootCheckFinishedRef.current) {
        setChecked(true);
        return;
      }
      // Browser dev has no updater plugin; skip quietly instead of recording failures.
      if (!("__TAURI_INTERNALS__" in window)) {
        bootCheckFinishedRef.current = true;
        setChecked(true);
        return;
      }
      // A manual check already started/finished — never race it with boot state.
      if (manualCheckRanRef.current) {
        bootCheckFinishedRef.current = true;
        setChecked(true);
        return;
      }
      const run = ++checkRunRef.current;
      const isCurrent = () => !cancelled && checkRunRef.current === run;
      let update: Awaited<ReturnType<typeof check>> | null = null;
      let timedOut = false;
      let finished = false;
      try {
        const checkPromise = check({ timeout: CHECK_TIMEOUT_MS });
        // If the timeout/stale path wins, release a handle that resolves later.
        const tracked = checkPromise.then((u) => {
          if (finished && u) closeUpdateHandle(u);
          return u;
        });
        const timeoutPromise = new Promise<never>((_, reject) => {
          stopBootTimer();
          bootTimeoutRef.current = window.setTimeout(() => {
            timedOut = true;
            reject(new Error("update check timed out"));
          }, CHECK_TIMEOUT_MS + 5_000);
        });
        update = await Promise.race([tracked, timeoutPromise]);
        if (timedOut || !isCurrent()) return;
        // Records "up to date" for null results too; closes the handle.
        applyResult(update);
        update = null;
      } catch (e) {
        if (!isCurrent()) return;
        const at = new Date().toISOString();
        setLastCheckedAt(at);
        setCheckState({ kind: "failed", at });
        setCheckError(toUpdateError(e));
      } finally {
        finished = true;
        stopBootTimer();
        if (update) {
          try {
            await update.close();
          } catch {
            /* release-only */
          }
          update = null;
        }
        if (!cancelled) {
          bootCheckFinishedRef.current = true;
          setChecked(true);
        }
      }
    };

    // Defer off the critical path: boot snapshot IPC wins over update check.
    // requestIdleCallback when available, else 6s timeout.
    if (typeof w.requestIdleCallback === "function") {
      idleId = w.requestIdleCallback(
        () => {
          idleId = null;
          void runBootCheck();
        },
        { timeout: 6000 },
      );
    } else {
      timer = window.setTimeout(() => {
        timer = 0;
        void runBootCheck();
      }, 6000);
    }
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
      stopBootTimer();
      if (idleId !== null && typeof w.cancelIdleCallback === "function") {
        w.cancelIdleCallback(idleId);
      }
    };
  }, [applyResult]);

  const checkNow = useCallback(async () => {
    if (checkingRef.current) return;
    checkingRef.current = true;
    manualCheckRanRef.current = true;
    const run = ++checkRunRef.current;
    const isCurrent = () => checkRunRef.current === run;
    setCheckState({ kind: "checking" });
    setCheckError(null);
    let update: Awaited<ReturnType<typeof check>> | null = null;
    // Manual checks still time out instead of hanging the Settings UI.
    if (manualCheckTimerRef.current) window.clearTimeout(manualCheckTimerRef.current);
    const timer = window.setTimeout(() => {
      manualCheckTimerRef.current = 0;
      if (!isCurrent()) return;
      // Invalidate this run so a late result cannot overwrite newer state or
      // clear a newer check's guard.
      checkRunRef.current += 1;
      checkingRef.current = false;
      const at = new Date().toISOString();
      setLastCheckedAt(at);
      setCheckState({ kind: "failed", at });
      setCheckError("The update check timed out. Check your connection, then Retry.");
      setChecked(true);
    }, CHECK_TIMEOUT_MS + 5_000);
    manualCheckTimerRef.current = timer;
    try {
      update = await check({ timeout: CHECK_TIMEOUT_MS });
      if (!isCurrent()) return; // timed out or superseded — handle closed below
      applyResult(update);
      update = null; // applyResult already closed it
    } catch (e) {
      if (!isCurrent()) return;
      const at = new Date().toISOString();
      setLastCheckedAt(at);
      setCheckState({ kind: "failed", at });
      setCheckError(toUpdateError(e));
    } finally {
      window.clearTimeout(timer);
      if (manualCheckTimerRef.current === timer) manualCheckTimerRef.current = 0;
      if (update) {
        try {
          await update.close();
        } catch {
          /* release-only */
        }
      }
      // Only the run that still owns the guard may clear it.
      if (isCurrent()) {
        checkingRef.current = false;
        setChecked(true);
      }
    }
  }, [applyResult]);

  const startDownload = useCallback(async () => {
    // Re-entry guard: concurrent downloadAndInstall calls race on a single
    // backend update resource and the loser never settles (stuck toast).
    if (activeDownloadRef.current) return;
    activeDownloadRef.current = true;
    manualCheckRanRef.current = true;
    const run = ++downloadRunRef.current;
    const isCurrent = () => downloadRunRef.current === run;
    setDownload({ kind: "working", bytes: 0, total: null, phase: "downloading" });
    setNotesOpen(false);

    let update: Awaited<ReturnType<typeof check>> | null = null;
    let lastActivityAt = Date.now();
    let lastProgressEmit = 0;
    // Stall detection only applies between the first byte and download
    // finish: the manifest fetch (before Started) and the installer phase
    // (after Finished) legitimately produce no progress events, and the old
    // timer failed those phases spuriously after 60s.
    let downloadStarted = false;
    let installing = false;
    let stallTimer: number | null = null;
    let overallTimer: number | null = null;
    const clearTimers = () => {
      if (stallTimer !== null) window.clearInterval(stallTimer);
      if (overallTimer !== null) window.clearTimeout(overallTimer);
      stallTimer = null;
      overallTimer = null;
    };
    const releaseUpdate = async () => {
      const current = update;
      update = null;
      if (current) {
        try {
          await current.close();
        } catch {
          /* release-only */
        }
      }
    };
    const fail = async (message: string) => {
      // Invalidate this run so a late-settling download promise cannot
      // clobber the surfaced error with a stale transition.
      downloadRunRef.current += 1;
      clearTimers();
      activeDownloadRef.current = false;
      // Release eagerly: a stalled downloadAndInstall promise may never settle.
      await releaseUpdate();
      setDownload({ kind: "failed", message });
    };

    // Watchdogs arm before check() so a hung manifest fetch stalls loudly too.
    stallTimer = window.setInterval(() => {
      if (!isCurrent() || !downloadStarted || installing) return;
      if (Date.now() - lastActivityAt > STALL_TIMEOUT_MS) {
        void fail("The download stalled — no data for a while. Check your connection, then Retry.");
      }
    }, 10_000);
    overallTimer = window.setTimeout(() => {
      if (!isCurrent()) return;
      void fail("The download timed out. Check your connection, then Retry.");
    }, OVERALL_TIMEOUT_MS);

    try {
      update = await check({ timeout: CHECK_TIMEOUT_MS });
      if (!isCurrent()) return;
      if (!update) {
        clearTimers();
        activeDownloadRef.current = false;
        const at = new Date().toISOString();
        setAvailable(null);
        setRestartPending(false);
        setDownload({ kind: "idle" });
        setLastCheckedAt(at);
        setCheckError(null);
        setCheckState({ kind: "uptodate", at });
        setChecked(true);
        return;
      }
      let downloaded = 0;
      lastActivityAt = Date.now();
      lastProgressEmit = lastActivityAt;
      const targetVersion = update.version;
      await update.downloadAndInstall((ev) => {
        if (!isCurrent()) return;
        lastActivityAt = Date.now();
        if (ev.event === "Started") {
          downloadStarted = true;
          downloaded = 0;
          lastProgressEmit = Date.now();
          setDownload({
            kind: "working",
            bytes: 0,
            total: ev.data.contentLength ?? null,
            phase: "downloading",
          });
        } else if (ev.event === "Progress") {
          downloaded += ev.data.chunkLength;
          // Throttle progress state updates: each setState re-renders the App
          // root, and chunk events can arrive many times per second.
          const now = Date.now();
          if (now - lastProgressEmit >= 150) {
            lastProgressEmit = now;
            setDownload((prev) =>
              prev.kind === "working" ? { ...prev, bytes: downloaded, phase: "downloading" } : prev,
            );
          }
        } else if (ev.event === "Finished") {
          installing = true;
          // Bytes are all here; the awaited promise now finalizes the install.
          setDownload((prev) =>
            prev.kind === "working" ? { ...prev, bytes: downloaded, phase: "installing" } : prev,
          );
        }
      }, { timeout: OVERALL_TIMEOUT_MS });
      if (!isCurrent()) return;
      clearTimers();
      activeDownloadRef.current = false;
      setAvailable(null);
      setInstalledVersion(targetVersion);
      installedVersionRef.current = targetVersion;
      setRestartPending(true);
      setCheckError(null);
      setDownload({ kind: "ready" });
    } catch (e) {
      if (!isCurrent()) return;
      await fail(toUpdateError(e));
    } finally {
      clearTimers();
      // Releases the handle on success and on stale runs too (fail() already
      // released it on timeout/stall/error; releaseUpdate is then a no-op).
      await releaseUpdate();
    }
  }, []);

  const dismissUpdate = useCallback(() => {
    // Dismissing never clears a pending restart: the payload is installed,
    // only the reboot is deferred. A later re-check re-offers the same
    // version, which applyResult recognizes as pending (not fresh).
    setAvailable(null);
    setDownload({ kind: "idle" });
    setNotesOpen(false);
    setSnoozed(false);
  }, []);

  /**
   * "Download later": hide the toast announcer for this session, but keep the
   * offer itself — Settings still offers the download, and the next launch
   * re-announces it. "Close" (dismissUpdate) clears the offer entirely.
   */
  const snoozeUpdate = useCallback(() => {
    setNotesOpen(false);
    setSnoozed(true);
  }, []);

  const openNotes = useCallback(() => {
    setNotesOpen(true);
  }, []);

  const closeNotes = useCallback(() => {
    setNotesOpen(false);
  }, []);

  const relaunchNow = useCallback(async () => {
    try {
      await relaunch();
    } catch (e) {
      setDownload({ kind: "failed", message: toUpdateError(e) });
    }
  }, []);

  return {
    available,
    checked,
    checkState,
    checkError,
    lastCheckedAt,
    restartPending,
    installedVersion,
    appVersion,
    checkNow,
    download,
    snoozed,
    notesOpen,
    openNotes,
    closeNotes,
    snoozeUpdate,
    startDownload,
    dismissUpdate,
    relaunchNow,
  };
}

/** Humanize a byte count (progress events report chunk bytes, not a total). */
export function fmtBytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let v = n;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u += 1;
  }
  return `${v >= 100 ? Math.round(v) : v.toFixed(1)} ${units[u]}`;
}

function ToastShell({
  title,
  body,
  icon,
  actions,
  tone = "info",
}: {
  title: string;
  body?: string;
  icon: React.ReactNode;
  actions: React.ReactNode;
  tone?: "info" | "ready" | "error";
}) {
  return (
    <div
      role="status"
      className="pointer-events-auto w-[360px] max-w-[calc(100vw-2rem)] rounded-2xl border border-[#e5e5ea] bg-white/95 p-4 shadow-[0_12px_32px_-12px_rgba(16,24,40,0.25)] backdrop-blur-xl"
    >
      <div className="flex items-start gap-3">
        <span
          className={cn(
            "flex h-9 w-9 shrink-0 items-center justify-center rounded-xl",
            tone === "error"
              ? "bg-red-50 text-red-600"
              : tone === "ready"
                ? "bg-[#006b27]/10 text-[#006b27]"
                : "bg-[#0070eb]/10 text-[#0058bc]",
          )}
          aria-hidden
        >
          {icon}
        </span>
        <div className="min-w-0 flex-1">
          <p className="text-[13px] font-semibold text-[#1c1c1e]">{title}</p>
          {body && <p className="mt-0.5 text-[12px] leading-relaxed text-[#717786]">{body}</p>}
          <div className="mt-2.5 flex flex-wrap gap-1.5">{actions}</div>
        </div>
      </div>
    </div>
  );
}

function ToastButton({
  children,
  onClick,
  primary,
  disabled,
  ariaLabel,
}: {
  children: React.ReactNode;
  onClick: () => void;
  primary?: boolean;
  disabled?: boolean;
  ariaLabel?: string;
}) {
  return (
    <button
      onClick={onClick}
      disabled={disabled}
      aria-label={ariaLabel}
      className={cn(
        "rounded-full px-3.5 py-1.5 text-[12px] font-semibold transition-all duration-300 ease-[cubic-bezier(0.32,0.72,0,1)] active:scale-[0.97] disabled:cursor-wait disabled:opacity-50 motion-reduce:transition-none",
        primary
          ? "bg-[#0070eb] text-white shadow-sm hover:bg-[#0058bc]"
          : "border border-[#e5e5ea] bg-white text-[#414755] hover:border-[#0070eb]/40 hover:text-[#0058bc]",
      )}
    >
      {children}
    </button>
  );
}

/**
 * Release-notes popup: shows what the update contains, then the user picks
 * Download now (jumps to Settings and starts), Download later (snoozes the
 * announcer until next launch; the offer stays in Settings), or Close
 * (dismisses the offer entirely). Notes render as plain text — never HTML.
 */
function UpdateNotesDialog({
  version,
  body,
  onDownloadNow,
  onDownloadLater,
  onClose,
}: {
  version: string;
  body: string | undefined;
  onDownloadNow: () => void;
  onDownloadLater: () => void;
  onClose: () => void;
}) {
  const primaryRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const prev = document.activeElement as HTMLElement | null;
    primaryRef.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      prev?.focus?.();
    };
  }, [onClose]);
  return (
    <div className="pointer-events-auto fixed inset-0 z-[80] flex items-center justify-center bg-[#1a1b1f]/30 p-4 backdrop-blur-sm">
      <div
        role="dialog"
        aria-modal="true"
        aria-label={`Update v${version} release notes`}
        className="w-full max-w-lg rounded-2xl border border-[#e5e5ea] bg-white p-5 shadow-[0_24px_64px_-16px_rgba(16,24,40,0.35)]"
      >
        <p className="text-[13px] font-semibold text-[#1c1c1e]">What&apos;s new in v{version}</p>
        <div className="mt-2 max-h-64 overflow-y-auto whitespace-pre-wrap rounded-xl border border-[#e5e5ea] bg-[#faf9fe] p-3 text-[13px] leading-relaxed text-[#414755]">
          {body?.trim() ? body : "No release notes were provided for this version."}
        </div>
        <div className="mt-4 flex flex-wrap gap-1.5">
          <button
            ref={primaryRef}
            onClick={onDownloadNow}
            aria-label={`Download update v${version} now`}
            className="rounded-full bg-[#0070eb] px-3.5 py-1.5 text-[12px] font-semibold text-white shadow-sm transition-all duration-300 ease-[cubic-bezier(0.32,0.72,0,1)] hover:bg-[#0058bc] active:scale-[0.97] motion-reduce:transition-none"
          >
            Download now
          </button>
          <button
            onClick={onDownloadLater}
            aria-label="Download later, remind me on next launch"
            className="rounded-full border border-[#e5e5ea] bg-white px-3.5 py-1.5 text-[12px] font-semibold text-[#414755] transition-all duration-300 ease-[cubic-bezier(0.32,0.72,0,1)] hover:border-[#0070eb]/40 hover:text-[#0058bc] active:scale-[0.97] motion-reduce:transition-none"
          >
            Download later
          </button>
          <button
            onClick={onClose}
            aria-label="Close update notification"
            className="rounded-full border border-[#e5e5ea] bg-white px-3.5 py-1.5 text-[12px] font-semibold text-[#414755] transition-all duration-300 ease-[cubic-bezier(0.32,0.72,0,1)] hover:border-[#0070eb]/40 hover:text-[#0058bc] active:scale-[0.97] motion-reduce:transition-none"
          >
            Close
          </button>
        </div>
      </div>
    </div>
  );
}

/**
 * Thin announcer only: when an update is available the toast offers
 * [View update] (opens the release-notes popup) and [Later] (snoozes until
 * next launch). All downloading, installing, restarting, and retrying happens
 * in Settings → App updates — never inside a toast.
 * Everything is user-gated; nothing downloads, installs, or restarts alone.
 */
export function UpdateToasts({
  updater,
  onDownloadNow,
}: {
  updater: ReturnType<typeof useUpdater>;
  onDownloadNow: () => void;
}) {
  const { available, download, snoozed, notesOpen, restartPending } = updater;

  return (
    <div
      aria-live="polite"
      className="pointer-events-none fixed bottom-4 right-4 z-[70] flex flex-col items-end gap-2"
    >
      {available && download.kind === "idle" && !restartPending && !snoozed && !notesOpen && (
        <ToastShell
          title={`Update available — v${available.version}`}
          body="See what's new, then choose when to download."
          icon={<DownloadSimple size={18} weight="bold" />}
          actions={
            <>
              <ToastButton primary onClick={updater.openNotes} ariaLabel="View update release notes">
                View update
              </ToastButton>
              <ToastButton onClick={updater.snoozeUpdate} ariaLabel="Remind me on next launch">
                Later
              </ToastButton>
            </>
          }
        />
      )}
      {notesOpen && available && (
        <UpdateNotesDialog
          version={available.version}
          body={available.body}
          onDownloadNow={onDownloadNow}
          onDownloadLater={updater.snoozeUpdate}
          onClose={updater.dismissUpdate}
        />
      )}
    </div>
  );
}
