// Scroll positions kept across a remount of the same views: when a session
// heals (hello answering after a failure, `session.ts`), its views remount
// with the agent and the manifest, and a scrolled column or board would
// otherwise jump back to the start. Each scrolled element is found again by
// its position in the DOM, which the remounted views rebuild the same way.

interface Saved {
  /** Child indexes from the root down to the element. */
  path: number[];
  top: number;
  left: number;
}

function pathOf(element: Element, root: Element): number[] {
  const path: number[] = [];
  let node: Element | null = element;
  while (node !== null && node !== root) {
    const parent: Element | null = node.parentElement;
    if (parent === null) break;
    path.unshift(Array.prototype.indexOf.call(parent.children, node) as number);
    node = parent;
  }
  return path;
}

function resolve(path: readonly number[], root: Element): Element | null {
  let node: Element | null = root;
  for (const index of path) {
    node = node?.children.item(index) ?? null;
    if (node === null) return null;
  }
  return node;
}

/** Every scrolled element under (and including) `root`. */
export function captureScroll(root: Element): Saved[] {
  const saved: Saved[] = [];
  for (const element of [root, ...root.querySelectorAll("*")]) {
    if (element.scrollTop > 0 || element.scrollLeft > 0) saved.push({ path: pathOf(element, root), top: element.scrollTop, left: element.scrollLeft });
  }
  return saved;
}

/**
 * Scrolls each saved element back once it exists again and its content is
 * long enough, for up to `deadlineMs` (the views load their data again
 * first). An element the viewer has scrolled meanwhile is left alone.
 * Returns a function that stops trying.
 */
export function restoreScroll(root: Element, saved: readonly Saved[], deadlineMs = 5000): () => void {
  let pending = saved;
  const until = performance.now() + deadlineMs;
  let frame = 0;
  const step = (): void => {
    pending = pending.filter((s) => {
      const element = resolve(s.path, root);
      if (element === null) return true;
      if (element.scrollTop > 0 || element.scrollLeft > 0) return false;
      if (element.scrollHeight - element.clientHeight < s.top || element.scrollWidth - element.clientWidth < s.left) return true;
      element.scrollTop = s.top;
      element.scrollLeft = s.left;
      return false;
    });
    if (pending.length > 0 && performance.now() < until) frame = requestAnimationFrame(step);
  };
  if (pending.length > 0) frame = requestAnimationFrame(step);
  return () => cancelAnimationFrame(frame);
}
