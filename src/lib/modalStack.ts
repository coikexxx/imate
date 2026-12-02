import { useEffect, useId, useRef, type RefObject } from "react";

const activeModals: string[] = [];

export function pushModal(id: string): void {
  const existing = activeModals.indexOf(id);
  if (existing >= 0) activeModals.splice(existing, 1);
  activeModals.push(id);
}

export function popModal(id: string): void {
  const index = activeModals.lastIndexOf(id);
  if (index >= 0) activeModals.splice(index, 1);
}

export function isTopModal(id: string): boolean {
  return activeModals.length > 0 && activeModals[activeModals.length - 1] === id;
}

export function resetModalStackForTest(): void {
  activeModals.length = 0;
}

export function shouldCloseTopModal(
  id: string,
  event: { key: string; defaultPrevented: boolean; isComposing?: boolean },
): boolean {
  if (event.key !== "Escape" || event.defaultPrevented || event.isComposing) return false;
  return isTopModal(id);
}

export function nextTrappedFocusIndex(
  count: number,
  currentIndex: number,
  shiftKey: boolean,
): number | null {
  if (count <= 0) return null;
  if (currentIndex < 0) return shiftKey ? count - 1 : 0;
  if (!shiftKey && currentIndex >= count - 1) return 0;
  if (shiftKey && currentIndex <= 0) return count - 1;
  return null;
}

const FOCUSABLE_SELECTOR =
  'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])';

function listFocusable(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    (el) => el.getClientRects().length > 0,
  );
}

/** 统一管理模态弹窗栈：仅栈顶响应 Escape 关闭、锁定 Tab 焦点循环，并在关闭后恢复原焦点。 */
export function useModalLayer(containerRef: RefObject<HTMLElement | null>, onClose: () => void): void {
  const id = useId();
  const closeRef = useRef(onClose);
  closeRef.current = onClose;

  useEffect(() => {
    if (typeof document === "undefined") return;
    const previousFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    pushModal(id);

    const container = containerRef.current;
    if (container && !container.contains(document.activeElement)) {
      const initial = listFocusable(container)[0] ?? container;
      initial.focus();
    }

    function handleKeyDown(event: KeyboardEvent) {
      if (shouldCloseTopModal(id, event)) {
        event.preventDefault();
        event.stopPropagation();
        closeRef.current();
        return;
      }
      if (event.key !== "Tab" || !isTopModal(id)) return;
      const box = containerRef.current;
      if (!box) return;
      const focusables = listFocusable(box);
      if (focusables.length === 0) {
        event.preventDefault();
        box.focus();
        return;
      }
      const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      const currentIndex = active ? focusables.indexOf(active) : -1;
      const nextIndex = nextTrappedFocusIndex(focusables.length, currentIndex, event.shiftKey);
      if (nextIndex !== null) {
        event.preventDefault();
        focusables[nextIndex]?.focus();
      }
    }

    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      popModal(id);
      if (previousFocus && document.contains(previousFocus)) {
        previousFocus.focus();
      }
    };
  }, [id, containerRef]);
}
