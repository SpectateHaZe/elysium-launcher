// Lightweight focus trap action for modals, sheets, and dialogs.
const FOCUSABLE =
  'button:not([disabled]), [href], input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

export function trapFocus(node: HTMLElement) {
  const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;

  const focusables = () =>
    [...node.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((el) => el.offsetParent !== null);

  // Move focus inside if nothing inside already has focus (respects autofocus).
  queueMicrotask(() => {
    if (!node.contains(document.activeElement)) {
      const first = focusables()[0] ?? node;
      if (first === node && !node.hasAttribute("tabindex")) node.setAttribute("tabindex", "-1");
      first.focus({ preventScroll: true });
    }
  });

  function onkeydown(e: KeyboardEvent) {
    if (e.key !== "Tab") return;
    const list = focusables();
    if (list.length === 0) {
      e.preventDefault();
      return;
    }
    const first = list[0]!;
    const last = list[list.length - 1]!;
    if (e.shiftKey) {
      if (document.activeElement === first || !node.contains(document.activeElement)) {
        e.preventDefault();
        last.focus();
      }
    } else if (document.activeElement === last || !node.contains(document.activeElement)) {
      e.preventDefault();
      first.focus();
    }
  }

  node.addEventListener("keydown", onkeydown);
  return {
    destroy() {
      node.removeEventListener("keydown", onkeydown);
      if (prev && prev.isConnected) prev.focus({ preventScroll: true });
    },
  };
}
