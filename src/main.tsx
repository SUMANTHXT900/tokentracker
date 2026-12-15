import React from "react";
import ReactDOM from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { getCurrentWindow } from "@tauri-apps/api/window";
import App from "./App";
import "./index.css";

const qc = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 15_000,
      gcTime: 10 * 60_000,
      retry: 1,
      refetchOnWindowFocus: false,
      refetchOnMount: false,
      structuralSharing: true,
    },
  },
});

/** Top-level safety net: a render throw shows recovery UI instead of a blank window. */
class AppErrorBoundary extends React.Component<
  { children: React.ReactNode },
  { error: Error | null }
> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error, info: React.ErrorInfo) {
    console.error("[tokentracker] UI crashed", error, info.componentStack);
  }

  private retry = () => {
    // Drop possibly poisoned cache entries so the retried render starts clean.
    try {
      qc.clear();
    } catch {
      /* ignore */
    }
    this.setState({ error: null });
  };

  render() {
    if (!this.state.error) return this.props.children;
    const message = this.state.error.message || String(this.state.error);
    return (
      <div
        role="alert"
        className="flex min-h-dvh items-center justify-center bg-[#faf9fe] p-6 text-[#1c1c1e]"
      >
        <div className="w-full max-w-md rounded-2xl border border-[#e5e5ea] bg-white p-6 shadow-[0_12px_32px_-16px_rgba(16,24,40,0.18)]">
          <p className="font-mono text-[10px] font-semibold uppercase tracking-[0.18em] text-[#717786]">
            TokenTracker
          </p>
          <h1 className="mt-2 text-lg font-semibold tracking-tight">Something went wrong</h1>
          <p className="mt-1 text-[13px] leading-relaxed text-[#717786]">
            The interface hit an unexpected error. Your local logs and usage data are untouched.
          </p>
          <p className="mt-3 break-words rounded-xl border border-[#e5e5ea] bg-[#f4f3f8] p-2.5 font-mono text-[11px] leading-relaxed text-[#414755]">
            {message}
          </p>
          <div className="mt-4 flex flex-wrap gap-2">
            <button
              type="button"
              onClick={this.retry}
              className="rounded-full bg-[#0070eb] px-4 py-1.5 text-[12px] font-semibold text-white transition-colors hover:bg-[#0058bc] focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary active:scale-[0.97] motion-reduce:transition-none"
            >
              Try again
            </button>
            <button
              type="button"
              onClick={() => window.location.reload()}
              className="rounded-full border border-[#e5e5ea] bg-white px-4 py-1.5 text-[12px] font-semibold text-[#414755] transition-colors hover:border-[#0070eb]/40 hover:text-[#0058bc] focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary active:scale-[0.97] motion-reduce:transition-none"
            >
              Reload app
            </button>
          </div>
        </div>
      </div>
    );
  }
}

/**
 * The native window starts hidden (tauri.conf `visible: false`) to avoid a
 * white flash. Reveal it once the shell has actually painted two frames —
 * even while the boot snapshot is still loading, so BootOverlay is visible.
 * A timer guards against rAF being paused in a hidden window; the backend
 * also has a 2s fallback show.
 */
function revealWindowAfterPaint() {
  if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) return;
  let revealed = false;
  const reveal = () => {
    if (revealed) return;
    revealed = true;
    try {
      const pending = getCurrentWindow().show();
      if (pending && typeof pending.catch === "function") pending.catch(() => {});
    } catch {
      /* release-only */
    }
  };
  requestAnimationFrame(() => {
    requestAnimationFrame(reveal);
  });
  window.setTimeout(reveal, 1200);
}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <AppErrorBoundary>
      <QueryClientProvider client={qc}>
        <App />
      </QueryClientProvider>
    </AppErrorBoundary>
  </React.StrictMode>,
);

revealWindowAfterPaint();
