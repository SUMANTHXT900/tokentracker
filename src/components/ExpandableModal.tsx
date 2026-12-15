import { useEffect, useId, useRef } from "react";
import { createPortal } from "react-dom";
import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { X } from "@phosphor-icons/react";
import { useOutsideClick } from "../hooks/use-outside-click";
import { cn } from "../lib/cn";

const FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled])",
  "textarea:not([disabled])",
  "input:not([disabled])",
  "select:not([disabled])",
  '[tabindex]:not([tabindex="-1"])',
].join(",");

/**
 * Pop-out detail modal in the Aceternity expandable-card spirit: dimmed
 * backdrop, spring-pop panel, Escape and outside-click to dismiss.
 *
 * Hand-vendored on `motion/react` (already shipped) rather than the shadcn
 * registry, which targets Next.js projects and would fight this Vite +
 * Tauri codebase. Table rows open their full inspector here instead of
 * expanding inline, so the grid never jumps and long values get real room.
 *
 * Rendered through a document.body portal so overflow-hidden /
 * content-visibility ancestors can never clip or trap the fixed overlay.
 * Listeners, scroll lock and focus management only attach while `open`; the
 * previous focus target is restored on close.
 */
export default function ExpandableModal({
  open,
  onClose,
  label,
  children,
  wide,
}: {
  open: boolean;
  onClose: () => void;
  label: string;
  children: React.ReactNode;
  wide?: boolean;
}) {
  const panelRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  const openerRef = useRef<HTMLElement | null>(null);
  const headingId = useId();
  const reduceMotion = useReducedMotion() ?? false;

  useEffect(() => {
    onCloseRef.current = onClose;
  });

  // Focus + scroll lock + keys depend ONLY on `open`, so parent re-renders
  // (e.g. a fresh inline onClose) never re-lock scroll or steal focus.
  useEffect(() => {
    if (!open) return;
    const opener =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    openerRef.current = opener;
    const prevOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    closeRef.current?.focus();

    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        e.preventDefault();
        onCloseRef.current();
        return;
      }
      if (e.key !== "Tab") return;
      const panel = panelRef.current;
      if (!panel) return;
      const focusables = Array.from(
        panel.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR),
      ).filter((el) => el.tabIndex !== -1 && el.offsetParent !== null);
      if (focusables.length === 0) {
        e.preventDefault();
        panel.focus();
        return;
      }
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const active = document.activeElement;
      if (e.shiftKey) {
        if (active === first || !panel.contains(active)) {
          e.preventDefault();
          last.focus();
        }
      } else if (active === last || !panel.contains(active)) {
        e.preventDefault();
        first.focus();
      }
    };
    // Capture phase so row-level Escape handlers don't fire first.
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("keydown", onKey, true);
      document.body.style.overflow = prevOverflow;
      const prev = openerRef.current;
      openerRef.current = null;
      if (prev && prev.isConnected) {
        prev.focus({ preventScroll: true });
      }
    };
  }, [open]);

  useOutsideClick(
    panelRef,
    () => {
      onCloseRef.current();
    },
    open,
  );

  if (typeof document === "undefined") return null;

  return createPortal(
    <AnimatePresence>
      {open && (
        <>
          <motion.div
            key="backdrop"
            initial={{ opacity: 0 }}
            animate={{ opacity: 1 }}
            exit={{ opacity: 0 }}
            transition={{ duration: 0.2 }}
            aria-hidden
            className="fixed inset-0 z-[100] h-full w-full bg-[#1a1b1f]/30 backdrop-blur-[2px]"
          />
          <div
            key="wrapper"
            className="fixed inset-0 z-[101] grid place-items-center overflow-y-auto p-4 sm:p-6"
          >
            <motion.div
              key="panel"
              ref={panelRef}
              role="dialog"
              aria-modal="true"
              aria-labelledby={headingId}
              tabIndex={-1}
              initial={
                reduceMotion
                  ? { opacity: 0 }
                  : { opacity: 0, scale: 0.96, y: 16 }
              }
              animate={{ opacity: 1, scale: 1, y: 0 }}
              exit={
                reduceMotion
                  ? { opacity: 0 }
                  : { opacity: 0, scale: 0.97, y: 8 }
              }
              transition={{ type: "spring", stiffness: 380, damping: 32 }}
              className={cn(
                "relative flex max-h-[90dvh] w-full flex-col overflow-hidden rounded-3xl border border-hairline bg-card shadow-[0_32px_80px_-24px_rgba(16,24,40,0.4)] focus:outline-none",
                wide ? "max-w-[720px]" : "max-w-[560px]",
              )}
            >
              <span id={headingId} className="sr-only">
                {label}
              </span>
              <button
                ref={closeRef}
                type="button"
                onClick={() => onCloseRef.current()}
                aria-label={`Close ${label}`}
                className="absolute right-3 top-3 z-10 flex h-8 w-8 items-center justify-center rounded-full border border-hairline bg-card text-ink-2 shadow-sm transition-all duration-200 hover:bg-tray hover:text-ink active:scale-95 motion-reduce:transition-none"
              >
                <X size={14} weight="bold" aria-hidden />
              </button>
              <div className="min-h-0 overflow-y-auto">{children}</div>
            </motion.div>
          </div>
        </>
      )}
    </AnimatePresence>,
    document.body,
  );
}
