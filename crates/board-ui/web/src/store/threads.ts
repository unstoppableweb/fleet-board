// Comment threads (manifest feature `comment.threads`):
// replies grouped under their root comment, each root's resolution, the
// replies read with `list_thread`, and the signed-in agent's replies still
// in flight. Held by the item store (`ItemStore.threads`), so a reload's new
// timeline empties it. Framework-agnostic and unit-tested (item.test.ts).
//
// Rules (a critical contract, AGENTS.md "Test policy"):
// - a reply names its root (`reply_to` on the comment, or on its
//   `comment_added` event). It is held under that root from every source (a
//   history or comment page, a `list_thread` page, a live event, the
//   signed-in agent's own `add_comment` answer), deduplicated by id and kept
//   in creation order `(created_at, id)`. The feed never shows a reply as an
//   entry of its own: a reply whose root the feed does not hold yet waits,
//   unseen, until the root arrives (a root is always older than its replies);
// - a root's resolution (`resolved_at`, `resolved_by`,
//   `resolved_by_comment`) is ordered by seq, never by arrival: each source
//   carries the seq it is known as of (an event its own seq, a page or a
//   write's answer its cursor's seq), and it applies only when that seq is
//   newer than the one the held resolution came from. So a page read before
//   a `thread_reopened` it answers after never resolves the thread again,
//   and a `comment_added` (the root as written, open) never reopens one;
// - a reply sent from the panel shows at once as pending (its own key). The
//   write's answer replaces it with the reply by id (the reply's event,
//   before or after the answer, never adds a second one); a refusal removes
//   it, so no ghost reply stays. Its own event, when it arrives first, takes
//   its place at once: the first pending reply of that thread by the same
//   agent with the same body, sent before that event's seq (a newer seq than
//   any set held at the send, so an older reply of the same text never
//   counts: every source moves that watermark, a page by its cursor's seq,
//   so a reply that a `list_thread` or comment page brought before the send
//   never matches by its late event), also when a comment page brought the
//   reply before its event.
//   The reply is then posted (`posted`): the answer changes nothing, and a
//   lost answer is not a refusal. A reply taken as one pending reply's own
//   (by its event or its answer) never takes another's place, so a replay of
//   its event matches nothing;
// - `reset` (a reload's new timeline) forgets everything: nothing of the old
//   timeline is compared with the new one.
import type { AgentRef, Comment, EventEnvelope, PageToken } from "../api/types";
import type { ItemController, UploadOutcome } from "./itemController";

export interface OwedFile {
  file: File;
  key: string;
}

export async function uploadReplyFiles(controller: ItemController, reply: string, files: readonly OwedFile[]): Promise<{ outcome: UploadOutcome; missed: OwedFile[] }> {
  try {
    const outcome = await controller.uploadAttachments(files.map(({ file, key }) => ({ name: file.name, blob: file, key })), reply);
    const missed = files.filter(({ key }) => outcome.failed.some((failure) => failure.key === key));
    return { outcome, missed };
  } catch (error) {
    return { outcome: { attached: [], failed: files.map(({ file }) => ({ name: file.name, error })) }, missed: [...files] };
  }
}

/** The manifest feature behind replies, `list_thread`, `resolve_thread` and `reopen_thread`. */
export const THREADS_FEATURE = "comment.threads";

/** A thread with more replies than this shows the first, "N more replies" and the last. */
export const COLLAPSE_OVER = 3;

/** A root's resolution as held. */
export interface Resolution {
  at: number;
  by: AgentRef | undefined;
  /** The reply that answers the thread, if one was chosen. */
  answer: string | undefined;
}

/** A reply the signed-in agent sent whose answer has not arrived yet. */
export interface PendingReply {
  key: string;
  root: string;
  body: string;
  author: AgentRef;
  created_at: number;
  /** The newest seq the set held when it was sent: only a newer event can be its own. */
  after: number;
  /** Its own event's reply, which took its place (it is posted), until `settle`. */
  reply?: Comment;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function readComment(value: unknown): Comment | undefined {
  if (!isRecord(value) || typeof value.id !== "string" || typeof value.body !== "string" || typeof value.created_at !== "number") return undefined;
  return value as unknown as Comment;
}

/** The root a comment replies to, from the comment or its `comment_added` event; undefined for a root. */
export function replyRoot(comment: Comment, event?: EventEnvelope): string | undefined {
  if (typeof comment.reply_to === "string") return comment.reply_to;
  if (event !== undefined && isRecord(event.data) && typeof event.data.reply_to === "string") return event.data.reply_to;
  return undefined;
}

/** A root's resolution as a comment carries it (null: open). */
export function resolutionOf(comment: Comment): Resolution | null {
  if (typeof comment.resolved_at !== "number") return null;
  return { at: comment.resolved_at, by: comment.resolved_by, answer: comment.resolved_by_comment };
}

/** Creation order, as `list_comments` and `list_thread` return it. */
function byCreation(a: { created_at: number; id: string }, b: { created_at: number; id: string }): number {
  return a.created_at - b.created_at || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
}

/**
 * What a thread shows of its replies: all of them, or (more than
 * `COLLAPSE_OVER`, not expanded) the first, a count of those between, and
 * the last.
 */
export function collapseReplies<T>(replies: readonly T[], expanded: boolean): { head: readonly T[]; hidden: number; tail: readonly T[] } {
  if (expanded || replies.length <= COLLAPSE_OVER) return { head: replies, hidden: 0, tail: [] };
  return { head: replies.slice(0, 1), hidden: replies.length - 2, tail: replies.slice(-1) };
}

export class ThreadSet {
  /** Replies by root, by id. */
  private replies = new Map<string, Map<string, Comment>>();
  /** Each root's replies in creation order, rebuilt when its replies change. */
  private sorted = new Map<string, readonly Comment[]>();
  /** Each root's resolution and the seq it is known as of. */
  private roots = new Map<string, { resolution: Resolution | null; seq: number }>();
  /** `list_thread` paging per root: the next token, or complete. */
  private paging = new Map<string, { next: PageToken | undefined; complete: boolean }>();
  private pendingReplies: PendingReply[] = [];
  private pendingKey = 0;
  /** The newest seq any source carried (an event's, or a page's or an answer's cursor): a send records it. */
  private newest = -1;
  /** The thread reader read the comment list to its end: every root's replies are held. */
  private allPaged = false;
  /** Replies taken as the signed-in agent's own pending replies (by their event or their answer). */
  private claimed = new Set<string>();

  reset(): void {
    this.replies.clear();
    this.sorted.clear();
    this.roots.clear();
    this.paging.clear();
    this.pendingReplies = [];
    this.newest = -1;
    this.allPaged = false;
    this.claimed.clear();
  }

  /**
   * A comment as known at `seq` (its event's seq, or the cursor seq of the
   * page or answer that carried it). A reply joins its root's replies; a
   * root's resolution applies when `seq` is newer than the held one's.
   * Returns whether anything changed.
   */
  note(comment: Comment, seq: number, event?: EventEnvelope): boolean {
    if (seq > this.newest) this.newest = seq;
    const root = replyRoot(comment, event);
    if (root !== undefined) {
      const added = this.addReply(root, comment);
      // A reply's event takes the place of its own pending reply, if one waits, also when a comment
      // page brought the reply first; never for a reply already taken as one (a replay of its event).
      const own = event !== undefined && !this.claimed.has(comment.id) ? this.pendingOf(root).find((p) => p.author.id === comment.author.id && p.body === comment.body && seq > p.after) : undefined;
      if (own === undefined) return added;
      own.reply = comment;
      this.claimed.add(comment.id);
      return true;
    }
    const held = this.roots.get(comment.id);
    if (held !== undefined && held.seq >= seq) return false;
    const resolution = resolutionOf(comment);
    this.roots.set(comment.id, { resolution, seq });
    return held === undefined ? resolution !== null : !sameResolution(held.resolution, resolution);
  }

  /** A board event (its item already checked): replies and the two thread events. Returns whether anything changed. */
  applyEvent(event: EventEnvelope): boolean {
    if (!isRecord(event.data)) return false;
    if (event.kind === "comment_added") {
      const comment = readComment(event.data.comment);
      return comment !== undefined && this.note(comment, event.seq, event);
    }
    if (event.kind === "thread_resolved" || event.kind === "thread_reopened") {
      const root = readComment(event.data.root);
      return root !== undefined && this.note(root, event.seq);
    }
    return false;
  }

  /**
   * One `list_thread` page of `root`'s replies (requested with the token
   * `nextPage` gave), read as of `seq` (its cursor's seq). Its replies are
   * known as of `seq`, so a send after it records `seq`, and their events
   * (at or before it) never take a later pending reply's place.
   */
  applyThreadPage(root: string, items: readonly Comment[], next: PageToken | undefined, seq: number): boolean {
    if (seq > this.newest) this.newest = seq;
    let changed = false;
    for (const reply of items) changed = this.addReply(root, reply) || changed;
    this.paging.set(root, { next, complete: next === undefined });
    return changed;
  }

  /**
   * A `list_comments` page that the thread reader read for the threads only
   * (each comment as of `seq`, the page's cursor seq); `done`: the last
   * page, so every root's replies are held.
   */
  applyCommentPage(items: readonly Comment[], seq: number, done: boolean): boolean {
    let changed = done && !this.allPaged;
    if (done) this.allPaged = true;
    for (const comment of items) changed = this.note(comment, seq) || changed;
    return changed;
  }

  /** Whether the thread reader has read every reply of `root` (its `list_thread` pages, or the comment list to its end). */
  paged(root: string): boolean {
    return this.allPaged || this.paging.get(root)?.complete === true;
  }

  /** The token of `root`'s next `list_thread` page (undefined: the first, or none left). */
  nextPage(root: string): PageToken | undefined {
    return this.paging.get(root)?.next;
  }

  /** A reply the signed-in agent is sending: shown at once, until `settle`. */
  addPending(root: string, body: string, author: AgentRef, now: number): PendingReply {
    this.pendingKey += 1;
    const pending = { key: `pending:${this.pendingKey}`, root, body, author, created_at: now, after: this.newest };
    this.pendingReplies = [...this.pendingReplies, pending];
    return pending;
  }

  /** The reply whose event took the place of the pending reply `key` (it is posted), until `settle`. */
  posted(key: string): Comment | undefined {
    return this.pendingReplies.find((p) => p.key === key)?.reply;
  }

  /** Ends a pending reply: its answer's reply (as of the answer's cursor seq) takes its place, or (refused) nothing does. */
  settle(key: string, reply?: Comment, seq = -1): boolean {
    const before = this.pendingReplies.length;
    this.pendingReplies = this.pendingReplies.filter((p) => p.key !== key);
    if (reply !== undefined) this.claimed.add(reply.id);
    const added = reply !== undefined && this.note(reply, seq);
    return added || this.pendingReplies.length !== before;
  }

  resolution(root: string): Resolution | null {
    return this.roots.get(root)?.resolution ?? null;
  }

  /** `root`'s replies in creation order. */
  repliesOf(root: string): readonly Comment[] {
    const held = this.sorted.get(root);
    if (held !== undefined) return held;
    const replies = [...(this.replies.get(root)?.values() ?? [])].sort(byCreation);
    this.sorted.set(root, replies);
    return replies;
  }

  /** `root`'s pending replies, oldest first. */
  pendingOf(root: string): readonly PendingReply[] {
    return this.pendingReplies.filter((p) => p.root === root && p.reply === undefined);
  }

  private addReply(root: string, reply: Comment): boolean {
    let held = this.replies.get(root);
    if (held === undefined) {
      held = new Map();
      this.replies.set(root, held);
    }
    if (held.has(reply.id)) return false;
    held.set(reply.id, reply);
    this.sorted.delete(root);
    return true;
  }
}

function sameResolution(a: Resolution | null, b: Resolution | null): boolean {
  if (a === null || b === null) return a === b;
  return a.at === b.at && a.by?.id === b.by?.id && a.answer === b.answer;
}
