// A comment's size limit, as the daemon enforces it (`MAX_COMMENT_BYTES`, 16 KiB of UTF-8):
// the comment box and the quick reply show the size near the limit and refuse to post past it,
// instead of letting the daemon refuse a long draft (#56 gate, Low). Only the item panel's
// chunk imports this.
import { Show, type JSX } from "solid-js";

export const MAX_COMMENT_BYTES = 16 * 1024;

export const commentBytes = (text: string): number => new TextEncoder().encode(text).length;

/** The size once the draft passes 90% of the limit; over it, an error. */
export function CommentSize(p: { text: string }): JSX.Element {
  const bytes = (): number => commentBytes(p.text);
  return (
    <Show when={bytes() > MAX_COMMENT_BYTES * 0.9}>
      <span class={bytes() > MAX_COMMENT_BYTES ? "notice error comment-size" : "muted comment-size"} role="status" data-testid="comment-size">
        {bytes() > MAX_COMMENT_BYTES ? `Too long to post: ${(bytes() / 1024).toFixed(1)} of 16 KiB.` : `${(bytes() / 1024).toFixed(1)} of 16 KiB`}
      </span>
    </Show>
  );
}
