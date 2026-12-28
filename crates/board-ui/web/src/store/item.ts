// The item detail panel's state: one item's card, description and links,
// its comments and its history, kept current from the board stream.
// Framework-agnostic and unit-tested. Rules (ARCHITECTURE §5):
// - the card is versioned: a card from an event, a write or a read replaces
//   the held one only when its version is newer;
// - the description, links and dependency list are versioned separately:
//   events never carry them, so an `item_updated` naming them (or a task's
//   dependency counters, which change when a dependency is done or deleted)
//   marks the text stale and the controller re-pulls `get_item`, whose text
//   is adopted only when newer;
// - the dependency rows also change when a dependency itself changes
//   (renamed, moved between open statuses), which never advances this
//   item's version: they are adopted from any `get_item` whose cursor is no
//   older than the one they were last adopted from (and whose version is not
//   older), and the controller re-reads when an event concerns a dependency;
//   the dependents (`get_item`'s `dependents`: the tasks depending on this
//   one, on any board) are held with them under the same rule, an
//   `item_updated` naming `dependents` (an edge to this task added or
//   removed, version +1) re-pulls, and an event about a listed dependent on
//   this board re-reads like one about a dependency;
// - fields are card fields (versioned with it); an `item_updated` naming
//   only `status_category` (its status was reclassified) carries no version
//   bump, so at an equal version it updates that projection alone;
// - subscription levels (`get_item`'s `subscribers`; the card lists only the
//   ids) are versioned with the card: a read replaces them when its version
//   is newer than theirs, an `item_updated` patches them from its
//   `subscription_level` changes when its card is newer (and advances
//   them), a newer `subscribers_changed` adding an agent whose level is not
//   held (a comment mention's auto-subscription) re-pulls, and a write's
//   answer sets the written level only when newer than theirs (without
//   advancing them: events before it may be pending);
// - mentions in the title and description (`get_item`'s `mentions`, phase
//   15) belong to the exact texts they were read with: adopted from a read
//   no older than the held ones, and shown only while the held title or
//   description is still that text. An `item_updated` renaming the item to a
//   title with an `@`, or recording a mention change, wants newer ones and
//   re-pulls; the controller asks the same after its own save;
// - the comment count is a counter, applied by event `seq`, never by version;
// - the owner's `owner_active_at` moves without a version bump
//   (`owner_activity` events): it is applied by seq, only while the event's
//   owner is the card's owner, and is never a history entry;
// - comments are deduplicated by id and kept in creation order, history by
//   `seq`; both read newest first (`newest_first: true`) and page backward
//   to older items, so a live comment or event is held until the first page
//   lands and inserted at once from then on;
// - `item_deleted` is final;
// - a reload (after the board view reset: a gap in the stream) adopts a new
//   timeline once its `get_item` answers: the item as read, whatever its
//   versions (a restored snapshot may be older and may reuse version and seq
//   numbers), sequence marks restarted, and both lists emptied (contents,
//   dedup keys and held live entries) to page again from the start. Nothing
//   of the old timeline is compared with the new one;
// - attachments (`attachments.ts`): a set by id with tombstones, fed by
//   `list_attachments` pages, the attachments of every comment read and the
//   `attachment_*` events; the card's `attachment_count` is a counter by seq
//   like the comment count;
// - relations (phase 16: `get_item`'s `relations`) are ordered by seq, apart
//   from the version (a related task's change never bumps this one's): they
//   advance on every `relations_changed`, every `ItemChange::Relations` (the
//   duplicate's own move or release), every `cleared_relation` and every
//   accepted relation write's result. Each relation (the canonical, each
//   duplicate, each related task) remembers the seq of the newest source that
//   set or removed it, and a source no newer leaves it alone; a read is
//   adopted only when its cursor is no older than every one of those, so a
//   delayed read never restores a removed relation. A reload adopts its read
//   whatever;
// - comment threads (`threads.ts`, manifest feature `comment.threads`):
//   replies held under their roots from every source, and each root's
//   resolution by seq, apart from the version (resolving never bumps the
//   item); a reload empties them with the lists.
import { AttachmentSet } from "./attachments";
import { cursorSeq, cursorStoreId, isCategoryOnly, type ClearedRelation, type Comment, type Cursor, type DependencyRef, type EventEnvelope, type ItemCard, type ItemDetail, type ItemId, type Link, type MentionOccurrence, type Paged, type PageToken, type RelatedItem, type Relation, type StoreId, type SubscriptionLevel, type Attachment } from "../api/types";
import { isDeparture, readChanges } from "../history";
import { readList, readRelation } from "../relations";
import { cardOf } from "./board";
import { ThreadSet, type PendingReply } from "./threads";

/** Live comments or events held while their list is still paging (more is absurd for one item). */
export const MAX_EARLY = 1000;

const NO_MENTIONS: readonly MentionOccurrence[] = [];

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function readCard(value: unknown): ItemCard | undefined {
  if (!isRecord(value)) return undefined;
  if (typeof value.id !== "string" || typeof value.version !== "number" || typeof value.status_id !== "string") return undefined;
  return cardOf(value as unknown as ItemCard);
}

/** The attachments a history entry's comment carries (filled on every read). */
function commentAttachments(event: EventEnvelope): unknown[] {
  if (event.kind !== "comment_added" || !isRecord(event.data) || !isRecord(event.data.comment)) return [];
  const files = event.data.comment.attachments;
  return Array.isArray(files) ? files : [];
}

function readComment(value: unknown): Comment | undefined {
  if (!isRecord(value)) return undefined;
  if (typeof value.id !== "string" || typeof value.body !== "string" || typeof value.created_at !== "number") return undefined;
  return value as unknown as Comment;
}

/** Creation order, as `list_comments` returns it: `(created_at, id)`. */
function before(a: Comment, b: Comment): boolean {
  return a.created_at < b.created_at || (a.created_at === b.created_at && a.id < b.id);
}

/**
 * `item_updated` fields that change what `get_item` alone carries: the
 * description, links and dependency list (a dependency's done state moves
 * the counters).
 */
const DETAIL_FIELDS: ReadonlySet<string> = new Set(["description", "links", "dependencies", "dependents", "open_deps", "dep_count"]);

/** Events about a dependency that can change its row (title, status, done state, existence). */
// A move to another board (phase 17) too: the row's board and number change, and the re-read row (now cross-board) is then kept fresh by the cross-board re-reads.
const DEPENDENCY_EVENTS: ReadonlySet<string> = new Set(["item_updated", "item_moved", "item_claimed", "item_released", "item_deleted", "item_board_changed"]);

/** Events that change what the panel shows of the item's card. */
const CARD_EVENTS = new Set([
  "item_created",
  "item_updated",
  "item_moved",
  "item_claimed",
  "item_released",
  "owner_changed",
  "subscribers_changed",
  // Carries the card when this item's `duplicate_of` changed (a re-point, its canonical deleted).
  "relations_changed",
  // A move to another board (phase 17): the card after it, on the target board with its new number.
  "item_board_changed",
]);

/** The relation lists as last reconciled (phase 16). */
export interface RelationLists {
  /** Whether any read carried relations (the daemon has `item.relations`). */
  known: boolean;
  duplicateOf: RelatedItem | undefined;
  duplicates: readonly RelatedItem[];
  related: readonly RelatedItem[];
}

/** Related items in a stable order: by board, then number. */
function byNumber(a: RelatedItem, b: RelatedItem): number {
  return a.board_id < b.board_id ? -1 : a.board_id > b.board_id ? 1 : a.number - b.number;
}

/** A relation's freshness key: the canonical is one slot, duplicates and related tasks one each. */
function relationKey(relation: Relation): string | undefined {
  switch (relation.kind) {
    case "duplicates":
      return "of";
    case "duplicated_by":
      return `by:${relation.item.id}`;
    case "related":
      return `rel:${relation.item.id}`;
    default:
      return undefined;
  }
}

/**
 * A newest-first paged list (comments by id, history by seq; stored oldest
 * to newest) with live additions held until the first page lands. Once the
 * first page is in, live additions insert at once; older pages (`next`)
 * insert before the shown items. At most `MAX_EARLY` live entries are held
 * before the first page; past that, the held ones are dropped (never one
 * silently) and the first page is read again with no token, which now
 * includes them.
 */
class PagedList<T> {
  items: T[] = [];
  next: PageToken | undefined;
  loaded = false;
  /** The first page must be read again (held live entries overflowed before it landed). */
  reread = false;
  private readonly keys = new Set<string>();
  private early: T[] = [];
  /** Held live entries were dropped before the first page landed. */
  private earlyOverflowed = false;

  constructor(
    private readonly key: (item: T) => string,
    private readonly precedes: (a: T, b: T) => boolean,
  ) {}

  /** Every older page is read (the oldest end is reached). */
  get complete(): boolean {
    return this.loaded && this.next === undefined;
  }

  /**
   * Empties the list for a new timeline (a reload): its items, dedup keys,
   * page token and held live entries belong to the old one, where a removed
   * comment would linger and a reused seq would be dropped as a duplicate.
   */
  reset(): void {
    this.items = [];
    this.keys.clear();
    this.early = [];
    this.earlyOverflowed = false;
    this.reread = false;
    this.loaded = false;
    this.next = undefined;
  }

  /**
   * Applies a page (newest first, then older pages via `next`); returns
   * whether anything changed. If held live entries overflowed before the
   * first page landed, the stale page is discarded and `reread` asks the
   * controller to read the first page again (no token).
   */
  page(items: readonly T[], next: PageToken | undefined): boolean {
    if (!this.loaded && this.earlyOverflowed) {
      // Read before some dropped entries existed: read the first page again.
      this.earlyOverflowed = false;
      this.early = [];
      this.next = undefined;
      this.reread = true;
      return true;
    }
    const first = !this.loaded;
    let changed = first || this.next !== next || this.reread;
    this.loaded = true;
    this.next = next;
    this.reread = false;
    // Newest-first pages arrive descending; reverse order makes the first page append in O(N).
    for (let i = items.length - 1; i >= 0; i -= 1) changed = this.insert(items[i] as T) || changed;
    if (first && this.early.length > 0) {
      for (const item of this.early) changed = this.insert(item) || changed;
      this.early = [];
    }
    return changed;
  }

  /** A live addition: inserted at once once the first page is in, else held for it. */
  live(item: T): boolean {
    if (this.loaded) return this.insert(item);
    if (this.keys.has(this.key(item)) || this.earlyOverflowed) return false;
    if (this.early.length >= MAX_EARLY) {
      // Never evict one silently: drop the held ones; the first page is read again.
      this.earlyOverflowed = true;
      this.early = [];
      return false;
    }
    this.early.push(item);
    return false;
  }

  has(key: string): boolean {
    return this.keys.has(key);
  }

  private insert(item: T): boolean {
    const key = this.key(item);
    if (this.keys.has(key)) return false;
    this.keys.add(key);
    // Usually an append; otherwise a binary search keeps the order.
    const last = this.items[this.items.length - 1];
    if (last === undefined || this.precedes(last, item)) {
      this.items.push(item);
      return true;
    }
    let low = 0;
    let high = this.items.length;
    while (low < high) {
      const mid = (low + high) >> 1;
      if (this.precedes(this.items[mid] as T, item)) low = mid + 1;
      else high = mid;
    }
    this.items.splice(low, 0, item);
    return true;
  }
}

export interface ItemEventEffect {
  /** The description or links changed past what is held: re-pull `get_item`. */
  repull: boolean;
  waits?: boolean;
  /** The item was deleted (now, by this event). */
  deleted: boolean;
}

export class ItemStore {
  private currentCard: ItemCard | null = null;
  activeWaits: ItemDetail["active_waits"];
  private currentStoreId: StoreId | null = null;
  private text = "";
  private currentLinks: Link[] = [];
  private currentDeps: DependencyRef[] = [];
  private currentDependents: DependencyRef[] = [];
  /** Subscribers' levels by agent id, and the item version they are as of (-1: none). */
  private levels = new Map<string, SubscriptionLevel>();
  private levelsVersion = -1;
  /** The newest version whose levels are wanted (a subscriber was added without one). */
  private levelsWanted = -1;
  /** The cursor seq and item version of the read the dependency (and dependent) rows came from (-1: none). */
  private depsSeq = -1;
  private depCountSeq = -1;
  private depsVersion = -1;
  /** The title and description mentions as read, with the texts they are for. */
  private mentionTitle = "";
  private mentionDescription = "";
  private titleOccurrences: MentionOccurrence[] = [];
  private descriptionOccurrences: MentionOccurrence[] = [];
  /** The item version the held mentions were read at (-1: none), and the newest one wanted. */
  private mentionsVersion = -1;
  private mentionsWanted = -1;
  /** The relation lists (phase 16) and their freshness (see the header). */
  private relKnown = false;
  private relOf: RelatedItem | undefined;
  private relDuplicates: RelatedItem[] = [];
  private relRelated: RelatedItem[] = [];
  private relCache: RelationLists | null = null;
  /** As of which seq the lists are complete: the adopted read's cursor, or a stream event applied in order (-1: none). */
  private relationsSeq = -1;
  /** Per relation key, the seq of the newest source that set or removed it. */
  private relationMarks = new Map<string, number>();
  /** The newest of those marks: a read older than it is not adopted. */
  private relationsFloor = -1;
  /** Version of the held description and links (-1: none yet). */
  private textVersion = -1;
  /** The newest version known to have changed the description or links. */
  private textWanted = -1;
  private count = 0;
  private countSeq = -1;
  /** The item's sub-task counters, by seq like the comment count; `open` is absent without the feature. */
  private childTotal = 0;
  private childOpen: number | undefined = undefined;
  private childSeq = -1;
  private filesCount = 0;
  private filesCountSeq = -1;
  /** As of which seq the card's `owner_active_at` is known (-1: none). */
  private activitySeq = -1;
  private milestoneSeq = -1;
  private milestoneState = new Map<string, { name: string | null; seq: number }>();
  private currentDeleted = false;
  readonly comments = new PagedList<Comment>((c) => c.id, before);
  readonly history = new PagedList<EventEnvelope>((e) => String(e.seq), (a, b) => a.seq < b.seq);
  readonly attachments = new AttachmentSet(() => this.id);
  /** Comment threads: replies by root, resolutions by seq, `list_thread` pages, pending replies. */
  readonly threads = new ThreadSet();
  private readonly listeners = new Set<() => void>();

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  get card(): ItemCard | null { return this.currentCard; }
  get id(): ItemId | null { return this.currentCard?.id ?? null; }
  get storeId(): StoreId | null { return this.currentStoreId; }
  get description(): string { return this.text; }
  get links(): readonly Link[] { return this.currentLinks; }
  /** A subscriber's level, when known (manifest feature `item.subscription_levels`). */
  level(agent: string): SubscriptionLevel | undefined { return this.levels.get(agent); }
  /** A task's dependencies as last read (sorted by number). */
  get dependencies(): readonly DependencyRef[] { return this.currentDeps; }
  /** The tasks depending on this one as last read, on any board (sorted by board slug, then number). */
  get dependents(): readonly DependencyRef[] { return this.currentDependents; }
  /**
   * Whether a dependency or dependent row is another board's task: its
   * changes never reach this board's stream, so the panel re-reads on a
   * clock (`ItemController.refreshCrossBoard`).
   */
  get hasCrossBoardRows(): boolean {
    return this.currentDeps.some((dep) => dep.board !== undefined) || this.currentDependents.some((dep) => dep.board !== undefined);
  }
  /** The version the description and links are as of. */
  get descriptionVersion(): number { return this.textVersion; }
  get textStale(): boolean { return this.textWanted > this.textVersion; }
  /** A newer read is wanted for the title's or description's mentions. */
  get mentionsStale(): boolean { return this.mentionsWanted > this.mentionsVersion; }
  /** The title's mentions, while the card's title is the text they were read with. */
  get titleMentions(): readonly MentionOccurrence[] {
    return this.currentCard !== null && this.currentCard.title === this.mentionTitle ? this.titleOccurrences : NO_MENTIONS;
  }
  /** The description's mentions, while the held description is the text they were read with. */
  get descriptionMentions(): readonly MentionOccurrence[] {
    return this.text === this.mentionDescription ? this.descriptionOccurrences : NO_MENTIONS;
  }
  /** The relation lists (phase 16); `known` is false until a read carries them. */
  get relations(): RelationLists {
    this.relCache ??= { known: this.relKnown, duplicateOf: this.relOf, duplicates: this.relDuplicates, related: this.relRelated };
    return this.relCache;
  }
  /** Whether `id` is one of the held related items (an event about it may change its row). */
  listsRelation(id: string): boolean {
    return this.relOf?.id === id || this.relDuplicates.some((item) => item.id === id) || this.relRelated.some((item) => item.id === id);
  }
  get commentCount(): number { return this.count; }
  /** Its child tasks, and the open ones when the daemon counts them (feature `item.open_child_count`), else undefined. */
  get subTaskCounts(): { total: number; open: number | undefined } { return { total: this.childTotal, open: this.childOpen }; }
  /** The item's attachments plus its comments' (the card's counter, by seq). */
  get attachmentCount(): number { return this.filesCount; }
  get deleted(): boolean { return this.currentDeleted; }

  /**
   * Adopts a reload's `get_item` as a new timeline (called only once the
   * read succeeded): the card and text as read, whatever their versions,
   * the comment count's sequence restarted, and both lists emptied to page
   * again from the start.
   */
  adoptReload(item: ItemDetail, cursor: Cursor): void {
    if (this.currentDeleted) return;
    if (this.currentCard !== null && item.id !== this.currentCard.id) return;
    this.currentCard = cardOf(item);
    this.activeWaits = item.active_waits;
    this.text = item.description ?? "";
    this.currentLinks = item.links ? [...item.links] : [];
    this.adoptDeps(item, cursorSeq(cursor), true);
    this.levelsVersion = -1;
    this.levelsWanted = -1;
    this.adoptLevels(item);
    this.mentionsWanted = -1;
    this.adoptMentions(item, true);
    this.adoptRelations(item, cursorSeq(cursor), true);
    this.textVersion = item.version;
    this.textWanted = -1;
    this.count = item.comment_count;
    this.countSeq = cursorSeq(cursor);
    this.childTotal = item.child_count ?? 0;
    this.childOpen = item.open_child_count;
    this.childSeq = cursorSeq(cursor);
    this.filesCount = item.attachment_count ?? 0;
    this.filesCountSeq = cursorSeq(cursor);
    this.activitySeq = cursorSeq(cursor);
    this.depCountSeq = this.activitySeq;
    this.milestoneSeq = this.activitySeq;
    this.milestoneState.clear();
    if (this.currentCard.milestone !== undefined) {
      this.milestoneState.set(this.currentCard.milestone.id, { name: this.currentCard.milestone.name, seq: this.milestoneSeq });
    }
    this.comments.reset();
    this.history.reset();
    this.attachments.reset();
    this.threads.reset();
    this.notify();
  }

  /** The item is gone (a reload or re-pull answered `not_found`): final, like `item_deleted`. */
  markDeleted(): void {
    if (this.currentDeleted) return;
    this.currentDeleted = true;
    this.notify();
  }

  /** A `get_item` answer (as of `cursor`). */
  applyDetail(item: ItemDetail, cursor: Cursor): void {
    if (this.currentDeleted) return;
    if (this.currentCard !== null && item.id !== this.currentCard.id) return;
    this.currentStoreId ??= cursorStoreId(cursor);
    this.mergeCard(cardOf(item), cursorSeq(cursor));
    if (item.version >= this.textVersion) this.activeWaits = item.active_waits;
    if (item.version > this.textVersion) {
      this.text = item.description ?? "";
      this.currentLinks = item.links ? [...item.links] : [];
      this.textVersion = item.version;
    }
    this.adoptDeps(item, cursorSeq(cursor), false);
    this.adoptLevels(item);
    this.adoptMentions(item, false);
    this.adoptRelations(item, cursorSeq(cursor), false);
    this.applyCount(item.comment_count, cursorSeq(cursor));
    this.applyChildren(item.child_count, item.open_child_count, cursorSeq(cursor));
    this.applyFilesCount(item.attachment_count ?? 0, cursorSeq(cursor));
    this.notify();
  }

  /**
   * A write's answer. `text` is the description and links the write left,
   * when the caller knows them exactly (an `if_version` description edit
   * on the held text); otherwise the text is marked stale for a re-pull.
   */
  applyWritten(card: ItemCard, text?: { description: string; links: readonly Link[]; base: number }): void {
    if (this.currentDeleted) return;
    this.mergeCard(cardOf(card));
    if (text !== undefined && text.base === this.textVersion && card.version > this.textVersion) {
      this.text = text.description;
      this.currentLinks = [...text.links];
      this.textVersion = card.version;
    } else if (card.version > this.textVersion && text !== undefined) {
      this.textWanted = Math.max(this.textWanted, card.version);
    }
    this.notify();
  }

  /**
   * A level write's answer (`version`: the item's after it): shown unless
   * the held levels are already as new. The held version stays, so the
   * events before the write still apply when they arrive.
   */
  applyWrittenLevel(agent: string, level: SubscriptionLevel, version: number): void {
    if (this.currentDeleted || version <= this.levelsVersion) return;
    this.levels.set(agent, level);
    this.notify();
  }

  /**
   * An accepted relation write's answer (`mark_duplicate`, `relate_items`,
   * `unrelate_items`), as of its cursor's seq: each relation it names changes
   * unless a newer source already set it. It does not make the lists complete
   * as of that seq (other changes may still be on their way), so earlier
   * events about other relations still apply. An answer no newer than the
   * lists (a delayed reply landing after a read or event at or past its seq,
   * which also cleared the marks) is already reflected and changes nothing.
   */
  applyWrittenRelations(change: { added?: readonly Relation[]; removed?: readonly Relation[] }, seq: number): void {
    if (this.currentDeleted || seq <= this.relationsSeq) return;
    if (this.patchRelations(change.added ?? [], change.removed ?? [], seq)) this.notify();
  }

  /**
   * A `mark_duplicate` answer for this item: it duplicates `canonical` now,
   * and duplicates nothing it duplicated before; its own duplicates were
   * re-pointed to the canonical (no chains), so none is left.
   */
  applyMarked(canonical: RelatedItem, seq: number): void {
    const removed: Relation[] = this.relDuplicates.map((item) => ({ kind: "duplicated_by", item }));
    if (this.relOf !== undefined && this.relOf.id !== canonical.id) removed.push({ kind: "duplicates", item: this.relOf });
    this.applyWrittenRelations({ added: [{ kind: "duplicates", item: canonical }], removed }, seq);
  }

  /** A move, claim or release answer's `cleared_relation`: this item duplicates nothing any more. */
  applyClearedRelation(cleared: ClearedRelation, seq: number): void {
    this.applyWrittenRelations({ removed: [{ kind: "duplicates", item: cleared.canonical }] }, seq);
  }

  /** Marks the text stale up to `version` (a links write whose result set is not known exactly). */
  wantText(version: number): void {
    this.textWanted = Math.max(this.textWanted, version);
  }

  /** Wants the mentions of `version` (the viewer saved a title or description with an `@`). */
  wantMentions(version: number): void {
    this.mentionsWanted = Math.max(this.mentionsWanted, version);
  }

  /** A comment page (newest first, then older pages). */
  applyCommentsPage(page: Paged<Comment>): void {
    if (this.currentDeleted) return;
    const files = this.attachments.add(page.items.flatMap((comment) => comment.attachments ?? []));
    // Each comment as of the page's cursor: replies join their roots, roots carry their resolution.
    const seq = cursorSeq(page.cursor);
    let threads = false;
    for (const comment of page.items) threads = this.threads.note(comment, seq) || threads;
    if (this.comments.page(page.items, page.next) || files || threads) this.notify();
  }

  /** A history page (newest first, then older pages). */
  applyHistoryPage(page: Paged<EventEnvelope>): void {
    if (this.currentDeleted) return;
    const files = this.attachments.add(page.items.flatMap(commentAttachments));
    let threads = false;
    for (const event of page.items) threads = this.threads.applyEvent(event) || threads;
    if (this.history.page(page.items, page.next) || files || threads) this.notify();
  }

  /** A `list_attachments` page. */
  applyAttachmentsPage(page: Paged<Attachment>): void {
    if (this.currentDeleted) return;
    if (this.attachments.page(page.items, page.next)) this.notify();
  }

  /** The panel's own upload, from its answer (its event adds nothing new). */
  applyOwnAttachment(attachment: Attachment): void {
    if (this.currentDeleted) return;
    if (this.attachments.add([attachment])) this.notify();
  }

  /** The panel's own delete, from its answer: final, like its event. */
  applyRemovedAttachment(id: string): void {
    if (this.currentDeleted) return;
    if (this.attachments.remove(id)) this.notify();
  }

  /**
   * The signed-in agent's own comment, from `add_comment`'s answer; for a
   * reply sent as `pending`, the reply takes the pending one's place.
   */
  applyOwnComment(comment: Comment, count: number, cursor: Cursor, pending?: string): void {
    if (this.currentDeleted) return;
    this.comments.live(comment);
    this.applyCount(count, cursorSeq(cursor));
    if (pending !== undefined) this.threads.settle(pending, comment, cursorSeq(cursor));
    else this.threads.note(comment, cursorSeq(cursor));
    this.notify();
  }

  /** A reply the signed-in agent is sending: shown in its thread at once. */
  addPendingReply(root: string, body: string, author: { id: string; name: string }, now: number): PendingReply {
    const pending = this.threads.addPending(root, body, author, now);
    this.notify();
    return pending;
  }

  /** A pending reply that will not be answered on this timeline (refused, or a reload came first). */
  dropPendingReply(key: string): void {
    if (this.threads.settle(key)) this.notify();
  }

  /**
   * A `list_comments` page that the thread reader read for the threads only:
   * replies join their roots, roots carry their resolution, and the feed's
   * comment list does not change (it pages with the history).
   */
  applyReplyPage(page: Paged<Comment>): void {
    if (this.currentDeleted) return;
    const files = this.attachments.add(page.items.flatMap((comment) => comment.attachments ?? []));
    if (this.threads.applyCommentPage(page.items, cursorSeq(page.cursor), page.next === undefined) || files) this.notify();
  }

  /** One `list_thread` page of `root`'s replies. */
  applyThreadPage(root: string, page: Paged<Comment>): void {
    if (this.currentDeleted) return;
    const files = this.attachments.add(page.items.flatMap((comment) => comment.attachments ?? []));
    if (this.threads.applyThreadPage(root, page.items, page.next, cursorSeq(page.cursor)) || files) this.notify();
  }

  /**
   * Whether every reply of `root` is held: the history or the comment list
   * is complete (live replies arrive by event from then on), or
   * `list_thread` read them all.
   */
  threadComplete(root: string): boolean {
    return this.history.complete || this.comments.complete || this.threads.paged(root);
  }

  /**
   * The other item of this store an event could change a dependency row of
   * (`item_updated`, `item_moved`, `item_claimed`, `item_released`,
   * `item_deleted`, `item_board_changed`), whether or not it is listed;
   * undefined otherwise.
   */
  dependencyEventItem(event: EventEnvelope): ItemId | undefined {
    if (this.currentDeleted || !DEPENDENCY_EVENTS.has(event.kind)) return undefined;
    if (this.currentStoreId !== null && cursorStoreId(event.cursor) !== this.currentStoreId) return undefined;
    const id = event.item ?? (event.kind === "item_deleted" && isRecord(event.data) && typeof event.data.item_id === "string" ? event.data.item_id : undefined);
    return id !== undefined && id !== this.id ? id : undefined;
  }

  /**
   * Whether `id` is in the held dependency rows, or a dependent row of this
   * board (another board's events never reach this stream).
   */
  listsDependency(id: string): boolean {
    return this.currentDeps.some((dep) => dep.id === id) || this.currentDependents.some((dep) => dep.board === undefined && dep.id === id);
  }

  /**
   * Whether `event` is about one of this item's dependencies (its row may
   * show a stale title or status: the controller re-reads the item).
   */
  concernsDependency(event: EventEnvelope): boolean {
    const data = event.data;
    if (event.item === this.id && isRecord(data) && Array.isArray(data.dependency_recount_boards)) return true;
    const id = this.dependencyEventItem(event);
    if (id === undefined) return false;
    if (this.listsDependency(id)) return true;
    // A dependent on another board moving onto this one (phase 17): its
    // arrival row is on this stream, so its row is re-read at once rather
    // than at the next cross-board re-read.
    return event.kind === "item_board_changed" && this.currentDependents.some((dep) => dep.id === id);
  }

  /** Whether `event` is about this item. */
  concerns(event: EventEnvelope): boolean {
    const id = this.id;
    if (id === null) return false;
    if (event.item === id) return true;
    if (
      (event.kind === "project_milestone_created" ||
        event.kind === "project_milestone_renamed" ||
        event.kind === "project_milestones_reordered" ||
        event.kind === "project_milestone_deleted") &&
      this.currentCard?.project_id !== undefined &&
      (event.item === this.currentCard.project_id ||
        (isRecord(event.data) && event.data.project_id === this.currentCard.project_id))
    ) {
      return true;
    }
    return (event.kind === "item_deleted" || event.kind === "relations_changed") && isRecord(event.data) && event.data.item_id === id;
  }

  /** A board-stream event; events about other items are ignored. Idempotent. */
  applyEvent(event: EventEnvelope): ItemEventEffect {
    const none = { repull: false, deleted: false };
    if (this.currentDeleted || !this.concerns(event)) return none;
    if (this.currentStoreId !== null && cursorStoreId(event.cursor) !== this.currentStoreId) return none;
    const data = isRecord(event.data) ? event.data : {};
    let repull = false;
    let waits = false;
    let deleted = false;
    if (CARD_EVENTS.has(event.kind)) {
      const card = readCard(data.item);
      if (card !== undefined && card.id === this.id) {
        const fields = Array.isArray(data.fields) ? data.fields : [];
        waits = fields.includes("waiting_on") && !!card.waits?.length;
        if (event.kind === "item_updated" && isCategoryOnly(fields)) this.mergeCategory(card);
        else this.mergeCard(card, event.seq, data.dependency_counts_omitted === true);
        if (event.kind === "item_updated" && fields.some((field) => DETAIL_FIELDS.has(String(field))) && card.version > this.textVersion) {
          this.textWanted = Math.max(this.textWanted, card.version);
        }
        if (event.kind === "item_updated" && card.version > this.levelsVersion) {
          for (const change of readChanges(data) ?? []) {
            if (change.field !== "subscription_level") continue;
            if (change.to === undefined) this.levels.delete(change.agent.id);
            else this.levels.set(change.agent.id, change.to);
          }
          this.levelsVersion = card.version;
        }
        // A subscriber added without a level change (a comment mention's
        // auto-subscription): its level comes with a re-read.
        if (event.kind === "subscribers_changed" && card.version > this.levelsVersion && Array.isArray(data.added) && data.added.some((agent) => !this.levels.has(agent?.id))) {
          // Any newer read clears it: reads return the current levels.
          this.levelsWanted = card.version;
        }
        if (event.kind === "item_updated" && card.version > this.mentionsVersion) {
          const renamed = fields.includes("title") && card.title.includes("@");
          if (renamed || (readChanges(data) ?? []).some((change) => change.field === "mentions")) this.wantMentions(card.version);
        }
      }
    }
    if (event.kind === "relations_changed") {
      this.applyRelationEvent(readList(data.added, readRelation), readList(data.removed, readRelation), event.seq);
    } else if (CARD_EVENTS.has(event.kind)) {
      // The item's own relation change rides in its move or release (a mark, a reopening).
      for (const change of readChanges(data) ?? []) {
        if (change.field === "relations") this.applyRelationEvent(change.added ?? [], change.removed ?? [], event.seq);
      }
    } else if (event.kind === "comment_added") {
      const comment = readComment(data.comment);
      if (comment !== undefined) this.comments.live(comment);
      if (typeof data.comment_count === "number") this.applyCount(data.comment_count, event.seq);
      // A reply shows in its thread at once, whatever the lists' paging.
      this.threads.applyEvent(event);
    } else if (event.kind === "thread_resolved" || event.kind === "thread_reopened") {
      this.threads.applyEvent(event);
    } else if (event.kind === "attachment_added" || event.kind === "attachment_removed") {
      if (isRecord(data.attachment) && typeof data.attachment.id === "string") {
        if (event.kind === "attachment_added") this.attachments.add([data.attachment]);
        else this.attachments.remove(data.attachment.id);
      }
      if (isRecord(data.item) && typeof data.item.attachment_count === "number") this.applyFilesCount(data.item.attachment_count, event.seq);
    } else if (event.kind === "item_counters") {
      if (typeof data.comment_count === "number") this.applyCount(data.comment_count, event.seq);
      if (typeof data.child_count === "number") this.applyChildren(data.child_count, typeof data.open_child_count === "number" ? data.open_child_count : undefined, event.seq);
    } else if (event.kind === "owner_activity") {
      const owner = isRecord(data.owner) ? data.owner.id : undefined;
      if (typeof owner === "string" && typeof data.at === "number") this.applyActivity(owner, data.at, event.seq);
    } else if (event.kind === "project_milestone_created" || event.kind === "project_milestone_renamed") {
      const milestone = isRecord(data.milestone) ? data.milestone : undefined;
      const id = milestone && typeof milestone.id === "string" ? milestone.id : undefined;
      const name = milestone && typeof milestone.name === "string" ? milestone.name : undefined;
      if (id !== undefined && name !== undefined) {
        const prev = this.milestoneState.get(id);
        if (prev === undefined || event.seq >= prev.seq) {
          this.milestoneState.set(id, { name, seq: event.seq });
          if (event.kind === "project_milestone_renamed" && this.currentCard?.milestone?.id === id && event.seq >= this.milestoneSeq) {
            this.milestoneSeq = event.seq;
            if (this.currentCard.milestone.name !== name) {
              this.currentCard = { ...this.currentCard, milestone: { id, name } };
            }
          }
        }
      }
    } else if (event.kind === "project_milestone_deleted") {
      const id = typeof data.milestone_id === "string" ? data.milestone_id : undefined;
      if (id !== undefined) {
        const prev = this.milestoneState.get(id);
        if (prev === undefined || event.seq >= prev.seq) {
          this.milestoneState.set(id, { name: null, seq: event.seq });
          if (this.currentCard?.milestone?.id === id && event.seq >= this.milestoneSeq) {
            this.milestoneSeq = event.seq;
            const { milestone: _gone, ...rest } = this.currentCard;
            this.currentCard = rest;
          }
        }
      }
    } else if (event.kind === "item_deleted") {
      this.currentDeleted = true;
      deleted = true;
    }
    const projectCatalog =
      event.item !== this.id &&
      (event.kind === "project_milestone_created" ||
        event.kind === "project_milestone_renamed" ||
        event.kind === "project_milestones_reordered" ||
        event.kind === "project_milestone_deleted");
    // Bookkeeping and liveness are not history (the daemon's history skips
    // them too), and neither is a move's departure row: its arrival row is
    // the one history entry.
    if (event.kind !== "item_counters" && event.kind !== "owner_activity" && !projectCatalog && !isDeparture(event)) this.history.live(event);
    // A newer read is wanted for the text, the mentions or a subscriber's level.
    repull = this.textStale || this.mentionsStale || this.levelsWanted > this.levelsVersion;
    this.notify();
    return { repull, deleted, waits };
  }

  /** Notifies subscribers of a change outside the item (status names loaded). */
  touch(): void {
    this.notify();
  }

  /**
   * The dependency rows of a read, unless an adopted one is newer (a higher
   * cursor seq, or a higher version); `reset` adopts them whatever (a reload's
   * new timeline).
   */
  private adoptDeps(item: ItemDetail, seq: number, reset: boolean): void {
    if (!reset && (seq < this.depsSeq || item.version < this.depsVersion)) return;
    this.currentDeps = item.dependencies ? [...item.dependencies] : [];
    this.currentDependents = item.dependents ? [...item.dependents] : [];
    this.depsSeq = seq;
    this.depsVersion = item.version;
  }

  /**
   * A read's relations, unless a source newer than its cursor is held (an
   * event, a write's answer); `reset` adopts them whatever (a reload).
   */
  private adoptRelations(item: ItemDetail, seq: number, reset: boolean): void {
    const relations = item.relations;
    if (!reset && (relations === undefined || seq < this.relationsSeq || seq < this.relationsFloor)) return;
    this.relKnown = relations !== undefined;
    this.relOf = relations?.duplicate_of;
    this.relDuplicates = [...(relations?.duplicates ?? [])].sort(byNumber);
    this.relRelated = [...(relations?.related ?? [])].sort(byNumber);
    this.relationsSeq = seq;
    this.relationMarks.clear();
    this.relationsFloor = -1;
    this.relCache = null;
  }

  /**
   * A stream event's relation change (`relations_changed`, or the
   * `relations` entry of the item's own move or release). Events arrive in
   * seq order, so once applied the lists are complete as of it; one no newer
   * than the lists (a held event replayed on a newer read) changes nothing.
   */
  private applyRelationEvent(added: readonly Relation[], removed: readonly Relation[], seq: number): void {
    if (seq <= this.relationsSeq) return;
    this.patchRelations(added, removed, seq);
    this.relationsSeq = seq;
  }

  /**
   * Applies each relation change newer than its relation's mark. Removals go
   * first, so a source that removes and adds the same slot (a re-point of
   * the canonical) ends with the addition.
   */
  private patchRelations(added: readonly Relation[], removed: readonly Relation[], seq: number): boolean {
    let changed = false;
    const apply = (relation: Relation, add: boolean): void => {
      const key = relationKey(relation);
      if (key === undefined || (this.relationMarks.get(key) ?? -1) > seq || (!add && this.relationMarks.get(key) === seq)) return;
      this.relationMarks.set(key, seq);
      this.relationsFloor = Math.max(this.relationsFloor, seq);
      const item = relation.item;
      const without = (list: RelatedItem[]): RelatedItem[] => list.filter((held) => held.id !== item.id);
      switch (relation.kind) {
        case "duplicates":
          if (add) this.relOf = item;
          else if (this.relOf?.id === item.id) this.relOf = undefined;
          break;
        case "duplicated_by":
          this.relDuplicates = add ? [...without(this.relDuplicates), item].sort(byNumber) : without(this.relDuplicates);
          break;
        default:
          this.relRelated = add ? [...without(this.relRelated), item].sort(byNumber) : without(this.relRelated);
      }
      changed = true;
    };
    for (const relation of removed) apply(relation, false);
    for (const relation of added) apply(relation, true);
    if (changed) this.relCache = null;
    return changed;
  }

  /** A read's mentions, unless the held ones are from a newer version; `reset` adopts them whatever. */
  private adoptMentions(item: ItemDetail, reset: boolean): void {
    if (!reset && item.version < this.mentionsVersion) return;
    const all = Array.isArray(item.mentions) ? item.mentions : [];
    this.mentionTitle = item.title;
    this.mentionDescription = item.description ?? "";
    this.titleOccurrences = all.filter((m) => m.source?.kind === "title");
    this.descriptionOccurrences = all.filter((m) => m.source?.kind === "description");
    this.mentionsVersion = item.version;
  }

  /** A read's levels, when newer than the held ones. */
  private adoptLevels(item: ItemDetail): void {
    if (item.version <= this.levelsVersion) return;
    this.levels = new Map((item.subscribers ?? []).map((s) => [s.agent.id, s.level]));
    this.levelsVersion = item.version;
  }

  /**
   * A card as of `seq` (unknown for a write's answer). Newer by version
   * replaces the held card, except that `owner_active_at` from a newer
   * source about the same owner stays (it moves without a version bump);
   * an equal or older version can still bring a newer `owner_active_at`.
   */
  private mergeCard(card: ItemCard, seq?: number, omitted = false): void {
    let held = this.currentCard;
    if (!omitted && seq !== undefined && seq > this.depCountSeq) {
      this.depCountSeq = seq;
      if (held !== null && (held.dep_count !== card.dep_count || held.open_deps !== card.open_deps)) {
        this.currentCard = held = { ...held, dep_count: card.dep_count, open_deps: card.open_deps };
      }
    } else if (held !== null) {
      card = { ...card, dep_count: held.dep_count, open_deps: held.open_deps };
    }
    const sameOwner = held !== null && card.owner !== undefined && held.owner?.id === card.owner.id;
    if (held === null || card.version > held.version) {
      // Counters are not part of the version: keep the freshest count.
      let next = this.reconcileMilestone(card, seq);
      if (sameOwner && held?.owner_active_at !== undefined) {
        const keep = seq === undefined ? (card.owner_active_at ?? 0) < held.owner_active_at : this.activitySeq > seq;
        if (keep) next = { ...next, owner_active_at: held.owner_active_at };
      }
      this.currentCard = next;
      if (seq !== undefined) {
        this.activitySeq = Math.max(this.activitySeq, seq);
        this.milestoneSeq = Math.max(this.milestoneSeq, seq);
      }
      if (this.countSeq < 0) this.count = card.comment_count;
      return;
    }
    if (seq !== undefined && card.milestone !== undefined && held.milestone?.id === card.milestone.id) {
      const known = this.milestoneState.get(card.milestone.id);
      if (known === undefined || seq > known.seq) {
        this.milestoneState.set(card.milestone.id, { name: card.milestone.name, seq });
        if (seq > this.milestoneSeq) {
          this.milestoneSeq = seq;
          if (held.milestone.name !== card.milestone.name) {
            this.currentCard = held = { ...held, milestone: { id: card.milestone.id, name: card.milestone.name } };
          }
        }
      }
    }
    if (seq !== undefined && seq > this.activitySeq && sameOwner) {
      this.activitySeq = seq;
      if (card.owner_active_at !== undefined && card.owner_active_at !== held.owner_active_at) {
        this.currentCard = { ...held, owner_active_at: card.owner_active_at };
      }
      return;
    }
    // A write's answer (a heartbeat's, say) has no seq. The daemon only moves
    // one owner's activity forward, so a later time about the same owner wins.
    if (seq === undefined && sameOwner && card.owner_active_at !== undefined
      && (held.owner_active_at === undefined || card.owner_active_at > held.owner_active_at)) {
      this.currentCard = { ...held, owner_active_at: card.owner_active_at };
    }
  }

  private reconcileMilestone(card: ItemCard, seq?: number): ItemCard {
    const milestone = card.milestone;
    if (milestone === undefined) return card;
    const known = this.milestoneState.get(milestone.id);
    if (known !== undefined && (known.name === null || (seq !== undefined && known.seq > seq))) {
      if (known.name === null) {
        const { milestone: _gone, ...rest } = card;
        return rest;
      }
      return known.name === milestone.name ? card : { ...card, milestone: { id: milestone.id, name: known.name } };
    }
    if (seq !== undefined && (known === undefined || seq > known.seq)) {
      this.milestoneState.set(milestone.id, { name: milestone.name, seq });
    }
    return card;
  }

  /** An `owner_activity` event: applied when newer by seq and about the card's owner. */
  private applyActivity(owner: string, at: number, seq: number): void {
    const card = this.currentCard;
    if (card === null || seq <= this.activitySeq || card.owner?.id !== owner) return;
    this.activitySeq = seq;
    // Never back: a write's answer may already hold a later time for this
    // owner (it carries no seq to order it against this event).
    if (card.owner_active_at !== undefined && at <= card.owner_active_at) return;
    this.currentCard = { ...card, owner_active_at: at };
  }

  private applyFilesCount(count: number, seq: number): void {
    if (seq > this.filesCountSeq) {
      this.filesCount = count;
      this.filesCountSeq = seq;
    }
  }

  /** A status reclassification: at an equal version only the projected category changes. */
  private mergeCategory(card: ItemCard): void {
    const held = this.currentCard;
    if (held === null || card.version !== held.version) {
      this.mergeCard(card);
      return;
    }
    if (held.status_id !== card.status_id || held.status_category === card.status_category) return;
    const next: ItemCard = { ...held };
    if (card.status_category === undefined) delete next.status_category;
    else next.status_category = card.status_category;
    this.currentCard = next;
  }

  /** The sub-task counters as of `seq` (a read's cursor, an event's seq): only a newer one applies. */
  private applyChildren(total: number | undefined, open: number | undefined, seq: number): void {
    if (total === undefined || seq <= this.childSeq) return;
    this.childTotal = total;
    this.childOpen = open;
    this.childSeq = seq;
  }

  private applyCount(count: number, seq: number): void {
    if (seq > this.countSeq) {
      this.count = count;
      this.countSeq = seq;
    }
  }

  private notify(): void {
    for (const fn of this.listeners) {
      try { fn(); } catch { /* A view callback cannot interrupt the store. */ }
    }
  }
}
