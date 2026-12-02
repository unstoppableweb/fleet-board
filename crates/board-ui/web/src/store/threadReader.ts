// The thread reader: it reads the replies of shown
// roots that the panel does not hold yet, when neither the history nor the
// comment list is complete (a long task). A lazy chunk of its own:
// `ItemController.wantThread` imports it only then, so a typical task open
// never loads it.
//
// - First the comment list: each comment page carries the replies of every
//   root (with `reply_to`), where `list_thread` reads one root a call, so one
//   read serves all the shown roots. The reader reads it on from where the
//   panel's own comment list stops, with a cursor of its own, and gives the
//   pages to the threads only (`ItemStore.applyReplyPage`): the feed's
//   comment list, which pages with the history, does not change. One batch
//   of `MAX_THREAD_PAGES` pages of `THREAD_PAGE`, skipped when the comments
//   left (the card's count) are more than one batch holds. The last page
//   completes every thread.
// - Then, for a root still incomplete, `list_thread`: one thread at a time,
//   once per root and request epoch, in batches of `MAX_THREAD_PAGES` pages
//   (2,000 replies); a thread still incomplete after a batch goes to the back
//   of the queue for its next one, so other threads get their turn.
// - A failed read (a comment page or a thread page) is read again after
//   `THREAD_RETRY_MS`, unless the panel closed, a reload started or the
//   thread is complete meanwhile.
// - A reload's new epoch while a read awaits a page: the old page applies
//   nothing, and the read starts again for the new epoch (comments first)
//   when roots were asked in it meanwhile.
import type { Comment, Paged, PageToken } from "../api/types";
import type { ItemStore } from "./item";

/** Replies (or comments) per page of a thread read. */
export const THREAD_PAGE = 100;
/** The pages one batch of a read follows. */
const MAX_THREAD_PAGES = 20;
/** A failed read is read again after this pause. */
const THREAD_RETRY_MS = 5_000;

/** What the reader needs of its item controller. */
export interface ThreadHost {
  readonly store: ItemStore;
  /** The request epoch: it changes on a reload and when the panel closes. */
  epoch(): number;
  /** The panel closed, or a reload's read is in flight: no read starts. */
  idle(): boolean;
  /** One `list_thread` page (with `root`) or `list_comments` page of the item; undefined when it comes from another store. */
  list(params: { root: string; limit: number; after?: PageToken } | { limit: number; after?: PageToken }): Promise<Paged<Comment> | undefined>;
  setTimer(fn: () => void, ms: number): unknown;
}

export class ThreadReader {
  /** Threads whose replies `list_thread` reads, one at a time, and the epoch they were asked in. */
  private queue: string[] = [];
  private asked = new Set<string>();
  private epoch = -1;
  private reading = false;
  /** The comment list's next page for the threads (null: not started in this epoch). */
  private after: PageToken | undefined | null = null;

  constructor(private readonly host: ThreadHost) {}

  /** Reads every reply of `root`, once per root and request epoch. */
  want(root: string): void {
    const host = this.host;
    if (host.idle() || host.store.threadComplete(root)) return;
    if (this.epoch !== host.epoch()) {
      this.epoch = host.epoch();
      this.asked.clear();
      this.queue = [];
      this.after = null;
    }
    if (this.asked.has(root)) return;
    this.asked.add(root);
    this.queue.push(root);
    void this.read();
  }

  private live(epoch: number): boolean {
    return epoch === this.host.epoch() && epoch === this.epoch;
  }

  /** Reads `root` again after a pause, unless the read is moot by then. */
  private retry(epoch: number, root?: string): void {
    const store = this.host.store;
    this.host.setTimer(() => {
      if (!this.live(epoch) || this.host.idle() || (root === undefined ? !this.queue.some((r) => !store.threadComplete(r)) : store.threadComplete(root))) return;
      if (root !== undefined) this.queue.push(root);
      void this.read();
    }, THREAD_RETRY_MS);
  }

  private async read(): Promise<void> {
    if (this.reading) return;
    this.reading = true;
    try {
      // A reload while a read awaited (`want` started a new epoch meanwhile): start again for it, comments
      // first, so its roots are read; a page of the old epoch applies nothing.
      for (let epoch = this.epoch; ; epoch = this.epoch) {
        await this.readEpoch(epoch);
        if (this.epoch === epoch || !this.live(this.epoch) || this.host.idle()) return;
      }
    } finally {
      this.reading = false;
    }
  }

  /** One epoch's read: the comment list's batch, then `list_thread` for each root still incomplete, until the epoch moves on. */
  private async readEpoch(epoch: number): Promise<void> {
    const host = this.host;
    const store = host.store;
    if (!(await this.comments(epoch))) return;
    while (this.epoch === epoch) {
      const root = this.queue.shift();
      if (root === undefined) return;
      try {
        let n = 0;
        for (; n < MAX_THREAD_PAGES && this.live(epoch) && !store.threadComplete(root); n += 1) {
          const after = store.threads.nextPage(root);
          const page = await host.list(after === undefined ? { root, limit: THREAD_PAGE } : { root, limit: THREAD_PAGE, after });
          if (page === undefined || epoch !== host.epoch()) break;
          store.applyThreadPage(root, page);
        }
        // A batch's bound reached with the thread still incomplete: its next batch, after the others.
        if (n === MAX_THREAD_PAGES && this.live(epoch) && !store.threadComplete(root)) this.queue.push(root);
      } catch {
        // Read again after a pause (never a retry per store change); the page it brings notifies the view.
        this.retry(epoch, root);
      }
    }
  }

  /** The comment list's batch for the threads; false when a page failed (read again after a pause) or came from another store. */
  private async comments(epoch: number): Promise<boolean> {
    const host = this.host;
    const store = host.store;
    const list = store.comments;
    if (store.commentCount - list.items.length > THREAD_PAGE * MAX_THREAD_PAGES) return true;
    for (let n = 0; n < MAX_THREAD_PAGES && this.live(epoch) && this.queue.some((root) => !store.threadComplete(root)); n += 1) {
      // From where the panel's list stops: its pages' replies are held already.
      const after = this.after === null ? list.next : this.after;
      let page: Paged<Comment> | undefined;
      try {
        page = await host.list(after === undefined ? { limit: THREAD_PAGE } : { limit: THREAD_PAGE, after });
      } catch {
        this.retry(epoch);
        return false;
      }
      if (page === undefined || epoch !== host.epoch()) return false;
      this.after = page.next;
      store.applyReplyPage(page);
    }
    return true;
  }
}
