// The item panel's activity feed: the item's history (the canonical feed)
// with its comments interleaved, Linear-style. Pure and unit-tested.
//
// Rules (phase 01 "Feed reconciliation"):
// - a comment comes from its `comment_added` history entry; the separately
//   loaded comment list only adds the comments the loaded history does not
//   carry yet (the signed-in agent's own comment from `add_comment`'s
//   answer, before its event) — deduplicated by comment id, so the
//   optimistic entry is replaced by its event under the same key;
// - entries with a seq (every history entry, and comments from theirs) are
//   in seq order: the store's total order, the order `item_history` returns.
//   Their `at` is not monotonic in seq (the store reads the clock before it
//   serializes concurrent writes), so time never reorders them;
// - an entry without a seq (a list-only comment: the own comment before its
//   event, or one the loaded history does not reach) is placed by time:
//   after the last sequenced entry whose `at` is at or before its
//   `created_at`; several in the same place go by `(created_at, id)`;
// - while the history is still paging (newest first), a list comment older
//   than the oldest loaded event (`min at`) is held back, so the feed stays
//   a contiguous stretch of time instead of showing comments before the
//   loaded window; with no history page in at all (still loading, or
//   failed), the comments show on their own (`HistoryProgress` "none");
// - `item_counters` are bookkeeping and `owner_activity` is liveness, not
//   activity; an `item_updated`
//   recording only subscribers echoes its `subscribers_changed` event (the
//   change shows once, from the latter); with subscription levels the
//   `item_updated` carries the level too, and the `subscribers_changed` of
//   the same write is the one left out (`withoutSubscriberPairs`);
// - a move's departure row (`item_board_changed` with `departure`) is not
//   the item's activity: its arrival row is the one entry (the daemon's
//   item history skips it too);
// - `thread_resolved` and `thread_reopened` (comment threads) are not rows:
//   their thread shows its state in place (`threads.ts`), where the feed
//   keeps the thread by its root's entry;
// - a reload empties both lists (`ItemStore.adoptReload`), and so the feed.
import type { Comment, EventEnvelope } from "../api/types";
import { isDeparture, isSubscriberEcho, readComment, withoutSubscriberPairs } from "../history";

export type FeedEntry =
  | { type: "event"; key: string; at: number; seq: number; event: EventEnvelope }
  | { type: "comment"; key: string; at: number; seq: number; comment: Comment; event?: EventEnvelope };

/** The `seq` of an entry that has none (a comment without its event yet). */
const NO_SEQ = Number.MAX_SAFE_INTEGER;

/**
 * Entries of the last merge by key: an unchanged entry keeps its object, so
 * a keyed list (Solid's `For`) does not rebuild its row (comments render
 * markdown) on every change of the item.
 */
export type FeedCache = Map<string, FeedEntry>;

function sameEntry(a: FeedEntry, b: FeedEntry): boolean {
  if (a.type !== b.type || a.at !== b.at || a.seq !== b.seq) return false;
  if (a.type === "event") return b.type === "event" && a.event === b.event;
  return b.type === "comment" && a.comment === b.comment && a.event === b.event;
}

/**
 * Places entries without a seq among the sequenced ones (in seq order):
 * each goes after the last sequenced entry whose `at` is at or before its
 * own, never moving a sequenced entry; those in one place by `(at, key)`.
 */
function placeByTime(sequenced: readonly FeedEntry[], unsequenced: FeedEntry[]): FeedEntry[] {
  // slot[k]: the entries placed before sequenced[k] (k = length: after all).
  const slots = new Map<number, FeedEntry[]>();
  for (const entry of unsequenced) {
    let slot = 0;
    for (let k = sequenced.length - 1; k >= 0; k -= 1) {
      if ((sequenced[k] as FeedEntry).at <= entry.at) {
        slot = k + 1;
        break;
      }
    }
    const held = slots.get(slot);
    if (held) held.push(entry);
    else slots.set(slot, [entry]);
  }
  const byTime = (a: FeedEntry, b: FeedEntry): number => a.at - b.at || (a.key < b.key ? -1 : a.key > b.key ? 1 : 0);
  const out: FeedEntry[] = [];
  for (let k = 0; k <= sequenced.length; k += 1) {
    const placed = slots.get(k);
    if (placed) out.push(...placed.sort(byTime));
    if (k < sequenced.length) out.push(sequenced[k] as FeedEntry);
  }
  return out;
}

/** How far the history is loaded: no page yet (or failed), some pages, or every page. */
export type HistoryProgress = "none" | "partial" | "complete";

export function historyProgress(list: { loaded: boolean; complete: boolean }): HistoryProgress {
  return list.complete ? "complete" : list.loaded ? "partial" : "none";
}

export function mergeFeed(history: readonly EventEnvelope[], comments: readonly Comment[], progress: HistoryProgress, cache?: FeedCache): FeedEntry[] {
  const sequenced: FeedEntry[] = [];
  const seen = new Set<string>();
  let oldestAt = Number.POSITIVE_INFINITY;
  for (const event of history) if (event.at < oldestAt) oldestAt = event.at;
  for (const event of withoutSubscriberPairs(history)) {
    if (event.kind === "item_counters" || event.kind === "owner_activity" || event.kind === "thread_resolved" || event.kind === "thread_reopened" || isSubscriberEcho(event) || isDeparture(event)) continue;
    const comment = event.kind === "comment_added" ? readComment((event.data as { comment?: unknown } | null)?.comment) : undefined;
    if (comment !== undefined) {
      if (seen.has(comment.id)) continue;
      seen.add(comment.id);
      sequenced.push({ type: "comment", key: `c:${comment.id}`, at: event.at, seq: event.seq, comment, event });
    } else {
      sequenced.push({ type: "event", key: `e:${event.seq}`, at: event.at, seq: event.seq, event });
    }
  }
  sequenced.sort((a, b) => a.seq - b.seq);
  const horizon = progress === "partial" ? oldestAt : Number.NEGATIVE_INFINITY;
  const unsequenced: FeedEntry[] = [];
  for (const comment of comments) {
    if (seen.has(comment.id) || comment.created_at < horizon) continue;
    seen.add(comment.id);
    unsequenced.push({ type: "comment", key: `c:${comment.id}`, at: comment.created_at, seq: NO_SEQ, comment });
  }
  const entries = unsequenced.length === 0 ? sequenced : placeByTime(sequenced, unsequenced);
  if (cache === undefined) return entries;
  const out = entries.map((entry) => {
    const held = cache.get(entry.key);
    return held !== undefined && sameEntry(held, entry) ? held : entry;
  });
  cache.clear();
  for (const entry of out) cache.set(entry.key, entry);
  return out;
}
