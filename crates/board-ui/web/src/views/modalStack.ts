// Which of App's two questions is on top (PR #93 review run
// 1): both listen for keys at window capture, so without this the one
// opened first would keep Escape and Tab when the other opens over it.
// Part of the lazy prompts chunk.

const stack: object[] = [];

/** Puts `owner` on top of the open questions; returns its removal. */
export function enterModal(owner: object): () => void {
  stack.push(owner);
  return () => {
    const at = stack.lastIndexOf(owner);
    if (at >= 0) stack.splice(at, 1);
  };
}

/** Whether `owner` is the topmost open question (the one keys belong to). */
export function isTopModal(owner: object): boolean {
  return stack[stack.length - 1] === owner;
}

/** Focuses the topmost open modal below a closing prompt when its opener is gone. */
export function focusUnderlyingModal(closing?: HTMLElement): void {
  const under = [...document.querySelectorAll<HTMLElement>('[aria-modal="true"]')].filter((el) => el !== closing).at(-1);
  if (!under || under.contains(document.activeElement)) return;
  (under.querySelector<HTMLElement>('[data-testid="drop-message-text"]') ?? under).focus({ preventScroll: true });
}
