// A board's former slugs (manifest feature
// `board.alias_release`): the slugs a rename left behind, which keep old
// links and references resolving until an admin releases one. Read with
// `get_board` (its `aliases`, sorted as the daemon gives them) and kept live
// from the board stream's `board_updated` (a release names its slug in
// `released_alias`). Reads and events reconcile by seq, the way the board
// store reconciles a page with events: every read newer than the last read
// applies (the first one always), and a release newer than a read's cursor
// stays applied on top of it, whichever arrives first. A new timeline (a
// restore: another store id, or `reset` after the board store's timeline
// changed) forgets every seq. Framework-agnostic; imported only by the lazy
// board settings page, so none of it is in the first load.
import { errorCode, errorReason } from "../api/client";
import { cursorSeq, cursorStoreId, type Cursor, type EventEnvelope } from "../api/types";

/** `get_board { aliases }`, `release_board_alias`, `board_updated { released_alias }`, `conflict/too_many_aliases`. */
export const ALIAS_RELEASE_FEATURE = "board.alias_release";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Releases kept to replay over a later read (a release is rare; a timeline's are few). */
const MAX_RELEASES = 1000;

export class AliasList {
  private list: string[] | null = null;
  private storeId: string | null = null;
  /** The seq of the read the list was last rebuilt from; -1 before the first read. */
  private readSeq = -1;
  /**
   * Releases by slug, at the seq of the newest one: applied on top of any
   * read older than it. The guard is per slug: a release applies to its slug
   * unless that slug already holds a release at the same or a newer seq (a
   * replay), so our own release's answer never hides another admin's older
   * release of another slug that the stream delivers after it.
   */
  private releases = new Map<string, number>();

  /** The former slugs as held, null until the first read. */
  get aliases(): readonly string[] | null {
    return this.list;
  }

  /**
   * Forgets every seq (the board store's timeline changed: a restore can
   * rewind seqs in the same store). The list stays shown until the next read
   * replaces it.
   */
  reset(): void {
    this.storeId = null;
    this.readSeq = -1;
    this.releases.clear();
  }

  /** A `get_board` answer; absent `aliases` is none. A read older than the last read is ignored. */
  applyRead(aliases: readonly string[] | undefined, cursor: Cursor): void {
    const store = cursorStoreId(cursor);
    if (this.storeId !== null && store !== this.storeId) this.reset();
    const seq = cursorSeq(cursor);
    if (seq < this.readSeq) return;
    this.storeId = store;
    this.readSeq = seq;
    // Releases newer than the read happened after it: they stay applied.
    this.list = (aliases ?? []).filter((slug) => (this.releases.get(slug) ?? -1) <= seq);
  }

  /** `slug` was released at `seq` (an event, or the release's own answer) in the timeline held. */
  applyReleased(slug: string, seq: number): void {
    if (seq <= (this.releases.get(slug) ?? -1)) return;
    // Re-inserted so the oldest-touched slug is the one dropped past the cap.
    this.releases.delete(slug);
    this.releases.set(slug, seq);
    if (this.releases.size > MAX_RELEASES) this.releases.delete(this.releases.keys().next().value as string);
    // A read at or after the release already reflects it (the slug may even be back, renamed into again).
    if (this.list !== null && seq > this.readSeq) this.list = this.list.filter((alias) => alias !== slug);
  }

  /**
   * A board stream event: a release (`released_alias`) is applied here
   * ("released"); a slug rename adds a former slug, so the caller reads the
   * board again ("reread"); anything else is "none". An event of another
   * store than the reads' is not this timeline's.
   */
  applyEvent(event: EventEnvelope): "released" | "reread" | "none" {
    if (event.kind !== "board_updated" || !isRecord(event.data)) return "none";
    if (this.storeId !== null && cursorStoreId(event.cursor) !== this.storeId) return "none";
    const slug = event.data.released_alias;
    if (typeof slug === "string") {
      this.applyReleased(slug, event.seq);
      return "released";
    }
    const fields = Array.isArray(event.data.fields) ? event.data.fields : [];
    return fields.includes("slug") || fields.includes("aliases") ? "reread" : "none";
  }
}

/** A former-slug refusal in words (the cap on a rename, a release of a slug gone meanwhile); undefined for the rest. */
export function aliasError(error: unknown): string | undefined {
  if (errorCode(error) === "conflict" && errorReason(error) === "too_many_aliases") {
    const details = isRecord(error) && isRecord(error.details) ? error.details : {};
    const limit = typeof details.limit === "number" ? details.limit : 32;
    return `This board already keeps ${limit} former slugs; release one first.`;
  }
  if (errorCode(error) === "not_found") return "That former slug isn't this board's any more; the list is refreshed.";
  return undefined;
}
