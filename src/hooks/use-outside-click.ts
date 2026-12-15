import { useEffect, useRef } from "react";

/**
 * Hand-vendored `useOutsideClick` (Aceternity pattern) without pulling the
 * shadcn registry into this Vite + Tauri repo. Calls `callback` when a
 * pointer interaction lands outside `ref`.
 *
 * - `enabled` (optional, default true) skips attaching document listeners
 *   entirely while the owner is closed.
 * - `callback` is kept in a ref so inline closures never re-subscribe the
 *   document listeners on every parent render.
 */
export function useOutsideClick(
  ref: React.RefObject<HTMLElement | null>,
  callback: (event: MouseEvent | TouchEvent) => void,
  enabled = true,
) {
  const callbackRef = useRef(callback);

  useEffect(() => {
    callbackRef.current = callback;
  });

  useEffect(() => {
    if (!enabled) return;
    const listener = (event: MouseEvent | TouchEvent) => {
      const el = ref.current;
      if (!el || el.contains(event.target as Node)) {
        return;
      }
      callbackRef.current(event);
    };

    document.addEventListener("mousedown", listener);
    document.addEventListener("touchstart", listener);

    return () => {
      document.removeEventListener("mousedown", listener);
      document.removeEventListener("touchstart", listener);
    };
  }, [ref, enabled]);
}
