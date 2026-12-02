import { useEffect, useRef, useState } from "react";
import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { cn } from "../lib/cn";

/**
 * Cursor-following tooltip card — faithful port of the Aceternity
 * tooltip-card source (same measurement, spring, touch and click
 * behavior), adapted to this repo: `@/lib/utils` → `../lib/cn`,
 * light-only tokens (the app is light-only), plus keyboard support the
 * original lacks (focus to open, Escape/scroll to dismiss, role=tooltip).
 *
 * Use everywhere a truncated cell or data value previously relied on the
 * native `title=` black tooltip.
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
  const [position, setPosition] = useState<{ x: number; y: number }>({
    x: 0,
    y: 0,
  });
  const contentRef = useRef<HTMLDivElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const rafRef = useRef(0);
  const tipId = useRef(`tt-${Math.random().toString(36).slice(2, 9)}`);

  useEffect(() => {
    return () => window.cancelAnimationFrame(rafRef.current);
  }, []);

  // Keyboard + scroll dismissal (the registry source has neither).
  useEffect(() => {
    if (!isVisible) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setIsVisible(false);
    };
    const onScroll = () => setIsVisible(false);
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("scroll", onScroll, true);
    return () => {
      document.removeEventListener("keydown", onKey, true);
      document.removeEventListener("scroll", onScroll, true);
    };
  }, [isVisible]);

  const calculatePosition = (mouseX: number, mouseY: number) => {
    if (!contentRef.current || !containerRef.current)
      return { x: mouseX + 12, y: mouseY + 12 };

    const container = containerRef.current;
    const containerRect = container.getBoundingClientRect();
    const viewportWidth = window.innerWidth;
    const viewportHeight = window.innerHeight;

    // Fixed estimate: no scrollHeight reads on mousemove (layout thrash).
    const tooltipWidth = 240; // min-w-[15rem] = 240px
    const tooltipHeight = 120;

    const absoluteX = containerRect.left + mouseX;
    const absoluteY = containerRect.top + mouseY;

    let finalX = mouseX + 12;
    let finalY = mouseY + 12;

    if (absoluteX + 12 + tooltipWidth > viewportWidth) {
      finalX = mouseX - tooltipWidth - 12;
    }
    if (absoluteX + finalX < 0) {
      finalX = -containerRect.left + 12;
    }
    if (absoluteY + 12 + tooltipHeight > viewportHeight) {
      finalY = mouseY - tooltipHeight - 12;
    }
    if (absoluteY + finalY < 0) {
      finalY = -containerRect.top + 12;
    }

    return { x: finalX, y: finalY };
  };

  const updateMousePosition = (mouseX: number, mouseY: number) => {
    // rAF-throttle: one position write per frame, never per pixel event.
    window.cancelAnimationFrame(rafRef.current);
    rafRef.current = window.requestAnimationFrame(() => {
      setPosition(calculatePosition(mouseX, mouseY));
    });
  };

  const handleMouseEnter = (e: React.MouseEvent<HTMLDivElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    setPosition(calculatePosition(e.clientX - rect.left, e.clientY - rect.top));
    setIsVisible(true);
  };

  const handleMouseLeave = () => {
    window.cancelAnimationFrame(rafRef.current);
    setPosition({ x: 0, y: 0 });
    setIsVisible(false);
  };

  const handleMouseMove = (e: React.MouseEvent<HTMLDivElement>) => {
    if (!isVisible) return;
    const rect = e.currentTarget.getBoundingClientRect();
    updateMousePosition(e.clientX - rect.left, e.clientY - rect.top);
  };

  const handleTouchStart = (e: React.TouchEvent<HTMLDivElement>) => {
    const touch = e.touches[0];
    const rect = e.currentTarget.getBoundingClientRect();
    setPosition(calculatePosition(touch.clientX - rect.left, touch.clientY - rect.top));
    setIsVisible(true);
  };

  const handleTouchEnd = () => {
    setTimeout(() => {
      setIsVisible(false);
      setPosition({ x: 0, y: 0 });
    }, 2000);
  };

  const handleClick = (e: React.MouseEvent<HTMLDivElement>) => {
    if (window.matchMedia("(hover: none)").matches) {
      e.preventDefault();
      if (isVisible) {
        setIsVisible(false);
        setPosition({ x: 0, y: 0 });
      } else {
        const rect = e.currentTarget.getBoundingClientRect();
        setPosition(calculatePosition(e.clientX - rect.left, e.clientY - rect.top));
        setIsVisible(true);
      }
    }
  };

  if (!content) {
    return <span className={containerClassName}>{children}</span>;
  }

  return (
    <div
      ref={containerRef}
      aria-describedby={tipId.current}
      className={cn("relative inline-block min-w-0", containerClassName)}
      onMouseEnter={handleMouseEnter}
      onMouseLeave={handleMouseLeave}
      onMouseMove={handleMouseMove}
      onTouchStart={handleTouchStart}
      onTouchEnd={handleTouchEnd}
      onClick={handleClick}
      onFocus={(e) => {
        const r = e.currentTarget.getBoundingClientRect();
        updateMousePosition(r.width / 2, r.height);
        setIsVisible(true);
      }}
      onBlur={handleMouseLeave}
    >
      {children}
      <AnimatePresence>
        {isVisible && (
          <motion.div
            key="tt"
            role="tooltip"
            id={tipId.current}
            initial={reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.96, y: 4 }}
            animate={{ opacity: 1, scale: 1, y: 0 }}
            exit={reduceMotion ? { opacity: 0 } : { opacity: 0, scale: 0.97 }}
            transition={
              reduceMotion
                ? { duration: 0 }
                : { type: "tween", duration: 0.16, ease: [0.32, 0.72, 0, 1] }
            }
            className="tnum pointer-events-none absolute z-[90] max-h-[320px] min-w-[15rem] max-w-[300px] overflow-y-auto rounded-xl border border-hairline bg-card text-[11px] leading-relaxed text-ink shadow-[0_16px_40px_-16px_rgba(16,24,40,0.35)] will-change-transform"
            style={{
              top: position.y,
              left: position.x,
            }}
          >
            <div ref={contentRef} className="break-words p-2.5">
              {content}
            </div>
          </motion.div>
        )}
      </AnimatePresence>
    </div>
  );
};

export default Tooltip;
