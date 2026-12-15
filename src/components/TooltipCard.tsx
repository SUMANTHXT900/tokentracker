import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { cn } from "../lib/cn";

const FALLBACK_W = 240;
const FALLBACK_H = 96;
const EDGE = 8;
const GAP = 12;

/** Viewport-fixed placement: flip before the edges and clamp inside the viewport. */
function placeFixed(x: number, y: number, w: number, h: number) {
  const vw = typeof window !== "undefined" ? window.innerWidth : 1024;
  const vh = typeof window !== "undefined" ? window.innerHeight : 768;
  let left = x + GAP;
  if (left + w > vw - EDGE) left = x - w - GAP;
  left = Math.max(EDGE, Math.min(left, Math.max(EDGE, vw - w - EDGE)));
  let top = y + GAP;
  if (top + h > vh - EDGE) top = y - h - GAP;
  top = Math.max(EDGE, Math.min(top, Math.max(EDGE, vh - h - EDGE)));
  return { left, top };
}

/**
 * Cursor-following tooltip card — faithful port of the Aceternity
 * tooltip-card source (same measurement, spring, touch and click
 * behavior), adapted to this repo: `@/lib/utils` → `../lib/cn`,
 * light-only tokens (the app is light-only), plus keyboard support the
 * original lacks (focus to open, Escape/scroll to dismiss, role=tooltip).
 *
 * The visible tooltip is portaled to document.body with `position: fixed`
 * viewport coordinates and measured against its real size, so
 * overflow-hidden / content-visibility ancestors can never clip it.
 * No portal or document listeners exist while hidden.
 */
export const Tooltip = ({
  content,
  children,
  containerClassName,
}: {
  content: string | React.ReactNode;
  children: React.ReactNode;
  containerClassName?: string;
}) => {
  const reduceMotion = useReducedMotion() ?? false;
  const [isVisible, setIsVisible] = useState(false);
  const [pointer, setPointer] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const [tipSize, setTipSize] = useState<{ w: number; h: number }>({ w: 0, h: 0 });
  const contentRef = useRef<HTMLDivElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const rafRef = useRef(0);
  const touchTimerRef = useRef(0);
  const tipId = useId();

  const clearTouchTimer = useCallback(() => {
    if (touchTimerRef.current) {
      window.clearTimeout(touchTimerRef.current);
      touchTimerRef.current = 0;
    }
  }, []);

  useEffect(() => {
    return () => {
      window.cancelAnimationFrame(rafRef.current);
      if (touchTimerRef.current) window.clearTimeout(touchTimerRef.current);
    };
  }, []);

  // Measure the actual rendered tooltip so flipping/clamping uses real bounds.
  useLayoutEffect(() => {
    if (!isVisible) {
      if (tipSize.w !== 0 || tipSize.h !== 0) setTipSize({ w: 0, h: 0 });
      return;
    }
    const el = contentRef.current;
    if (!el) return;
    const w = el.offsetWidth;
    const h = el.offsetHeight;
    if (w !== tipSize.w || h !== tipSize.h) setTipSize({ w, h });
  });

  // Keyboard + scroll dismissal only while visible.
  useEffect(() => {
    if (!isVisible) return;
    const hide = () => {
      clearTouchTimer();
      window.cancelAnimationFrame(rafRef.current);
      setIsVisible(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") hide();
    };
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("scroll", hide, true);
    return () => {
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("scroll", hide, true);
    };
  }, [isVisible, clearTouchTimer]);

  const position = useMemo(
    () =>
      placeFixed(
        pointer.x,
        pointer.y,
        tipSize.w || FALLBACK_W,
        tipSize.h || FALLBACK_H,
      ),
    [pointer, tipSize],
  );

  const updateMousePosition = (clientX: number, clientY: number) => {
    // rAF-throttle: one position write per frame, never per pixel event.
    window.cancelAnimationFrame(rafRef.current);
    rafRef.current = window.requestAnimationFrame(() => {
      setPointer({ x: clientX, y: clientY });
    });
  };

  const hide = () => {
    window.cancelAnimationFrame(rafRef.current);
    clearTouchTimer();
    setPointer({ x: 0, y: 0 });
    setIsVisible(false);
  };

  const handleMouseEnter = (e: React.MouseEvent<HTMLDivElement>) => {
    clearTouchTimer();
    window.cancelAnimationFrame(rafRef.current);
    setPointer({ x: e.clientX, y: e.clientY });
    setIsVisible(true);
  };

  const handleMouseMove = (e: React.MouseEvent<HTMLDivElement>) => {
    if (!isVisible) return;
    updateMousePosition(e.clientX, e.clientY);
  };

  const handleTouchStart = (e: React.TouchEvent<HTMLDivElement>) => {
    clearTouchTimer();
    const touch = e.touches[0];
    if (!touch) return;
    window.cancelAnimationFrame(rafRef.current);
    setPointer({ x: touch.clientX, y: touch.clientY });
    setIsVisible(true);
  };

  const handleTouchEnd = () => {
    clearTouchTimer();
    touchTimerRef.current = window.setTimeout(() => {
      touchTimerRef.current = 0;
      setIsVisible(false);
      setPointer({ x: 0, y: 0 });
    }, 2000);
  };

  const handleClick = (e: React.MouseEvent<HTMLDivElement>) => {
    if (window.matchMedia("(hover: none)").matches) {
      e.preventDefault();
      clearTouchTimer();
      if (isVisible) {
        hide();
      } else {
        window.cancelAnimationFrame(rafRef.current);
        setPointer({ x: e.clientX, y: e.clientY });
        setIsVisible(true);
      }
    }
  };

  if (!content) {
    return <span className={containerClassName}>{children}</span>;
  }

  return (
    <>
      <div
        ref={containerRef}
        aria-describedby={isVisible ? tipId : undefined}
        className={cn("relative inline-block min-w-0", containerClassName)}
        onMouseEnter={handleMouseEnter}
        onMouseLeave={hide}
        onMouseMove={handleMouseMove}
        onTouchStart={handleTouchStart}
        onTouchEnd={handleTouchEnd}
        onTouchCancel={hide}
        onClick={handleClick}
        onFocus={(e) => {
          clearTouchTimer();
          const r = e.currentTarget.getBoundingClientRect();
          window.cancelAnimationFrame(rafRef.current);
          setPointer({ x: r.left + r.width / 2, y: r.bottom });
          setIsVisible(true);
        }}
        onBlur={hide}
      >
        {children}
      </div>
      {isVisible && typeof document !== "undefined"
        ? createPortal(
            <AnimatePresence>
              <motion.div
                key="tt"
                role="tooltip"
                id={tipId}
                initial={reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 4 }}
                animate={{ opacity: 1, scale: 1, y: 0 }}
                transition={
                  reduceMotion
                    ? { duration: 0 }
                    : { type: "tween", duration: 0.16, ease: [0.32, 0.72, 0, 1] }
                }
                className="tnum pointer-events-none fixed z-[200] max-h-[320px] min-w-[15rem] max-w-[300px] overflow-y-auto rounded-xl border border-hairline bg-card text-[11px] leading-relaxed text-ink shadow-[0_16px_40px_-16px_rgba(16,24,40,0.35)] will-change-transform"
                style={{ left: position.left, top: position.top }}
              >
                <div ref={contentRef} className="break-words p-2.5">
                  {content}
                </div>
              </motion.div>
            </AnimatePresence>,
            document.body,
          )
        : null}
    </>
  );
};

export default Tooltip;
