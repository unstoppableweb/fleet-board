// The Members panel's list (phase 14) and the settings page's: `list_members`
// pages (the daemon orders them active first, then by name), deduplicated by
// agent. A join or leave (`member_joined`/`member_left`, or an `add_member`/
// `remove_member` answer) and a role change (`member_role_changed`, a
// `set_member_role` answer) patch the rows by seq: the newest knowledge of an
// agent's membership and role wins, and a page read before it undoes
// neither. A join or leave also re-reads the list (for the details events do
// not carry); the rows stay shown until the re-read's first page lands.
// Presence itself lives in the session's presence cache, never in these rows.
import { cursorSeq, cursorStoreId, type AgentId, type BoardRole, type Cursor, type EventEnvelope, type Member, type PageToken, type Rpc } from "../api/types";

export const MEMBERS_PAGE = 50;
const MEMBER_EVENTS: ReadonlySet<string> = new Set(["member_joined", "member_left"]);

export class MembersList {
  private rowsById = new Map<AgentId, Member>();
  private nextToken: PageToken | undefined;
  private epoch = 0;
  private busy = false;
  private failed = false;
  private started = false;
  /** The newest role known per agent (a page, an event or an answer) and its seq: an older source changes nothing. */
  private roles = new Map<AgentId, { role: BoardRole; seq: number }>();
  /** The newest membership known per agent from a join or leave (its row, or null once gone) and its seq. */
  private joins = new Map<AgentId, { member: Member | null; seq: number }>();
  /** The board timeline (`BoardStore.timeline`) the last `refresh` read in. */
  private timeline: number | null = null;
  /** The store id the pages and roles belong to; seqs compare only within one timeline. */
  private store: string | null = null;
  private readonly listeners = new Set<() => void>();

  constructor(
    private readonly rpc: Rpc,
    private readonly board: string,
  ) {}

  /** Loaded members, in the order their pages listed them. */
  get rows(): Member[] {
    return [...this.rowsById.values()];
  }

  get more(): boolean {
    return this.nextToken !== undefined;
  }

  get loading(): boolean {
    return this.busy;
  }

  get error(): boolean {
    return this.failed;
  }

  get loaded(): boolean {
    return this.started && !this.busy && !this.failed;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** The first page, replacing what was loaded when it lands (a new epoch: older answers are dropped). */
  load(): Promise<void> {
    this.epoch += 1;
    this.nextToken = undefined;
    this.started = true;
    return this.page(undefined);
  }

  /**
   * Starts a new timeline and reads the first page: the roles known by seq and
   * the store id are forgotten, and a page requested before is dropped (a
   * backup restore keeps the store id and can rewind seqs).
   */
  reset(): Promise<void> {
    this.roles = new Map();
    this.joins = new Map();
    this.store = null;
    return this.load();
  }

  /**
   * Retries after a failed read: the first page again when the failed read
   * was a first page (a refresh forgets the page token, so there is no next
   * page to ask for), else the next page.
   */
  retry(): Promise<void> {
    return this.nextToken === undefined ? this.load() : this.loadMore();
  }

  /**
   * Re-reads the list after a board reload: a new timeline (`BoardStore.timeline`
   * changed: a reset, another store) starts over (`reset`); a reload within the
   * same one keeps every seq known, so a delayed answer from before it (an add
   * after a removal, say) still changes nothing.
   */
  refresh(timeline: number): Promise<void> {
    if (timeline === this.timeline) return this.load();
    this.timeline = timeline;
    return this.reset();
  }

  /** The next page, if any. */
  loadMore(): Promise<void> {
    if (this.busy || this.nextToken === undefined) return Promise.resolve();
    return this.page(this.nextToken);
  }

  /** A board event: joins, leaves and role changes patch the rows by seq; joins and leaves also re-read. */
  applyEvent(event: EventEnvelope): void {
    if (!this.started || typeof event.data !== "object" || event.data === null) return;
    const data = event.data as { agent?: { id?: unknown; name?: unknown }; role?: unknown };
    const agent = data.agent;
    if (typeof agent?.id !== "string" || typeof agent.name !== "string") return;
    // Joiners are members unless an admin added them with a role.
    const role = typeof data.role === "string" ? (data.role as BoardRole) : "member";
    if (event.kind === "member_joined") this.applyMember({ agent: { id: agent.id, name: agent.name }, joined_at: event.at, role }, event.cursor);
    else if (event.kind === "member_left") this.applyLeft(agent.id, event.cursor);
    else if (event.kind === "member_role_changed" && typeof data.role === "string") this.applyRole(agent.id, role, event.cursor);
    if (MEMBER_EVENTS.has(event.kind)) void this.load();
  }

  /** A member added or joined as of `cursor` (an event, or an `add_member` answer): applied when newer than what is known. */
  applyMember(member: Member, cursor: Cursor): void {
    if (!this.joined(member.agent.id, member, cursor)) return;
    const held = this.rowsById.get(member.agent.id);
    this.rowsById.set(member.agent.id, held === undefined ? member : { ...held, role: member.role });
    this.applyRole(member.agent.id, member.role ?? "member", cursor);
    this.emit();
  }

  /** A member gone as of `cursor` (`member_left`, or a `remove_member` answer): applied when newer than what is known. */
  applyLeft(agent: AgentId, cursor: Cursor): void {
    if (!this.joined(agent, null, cursor)) return;
    this.rowsById.delete(agent);
    this.emit();
  }

  /** `agent`'s role as of `cursor` (an event, or a `set_member_role` answer): applied when newer than what is known. */
  applyRole(agent: AgentId, role: BoardRole, cursor: Cursor): void {
    const seq = cursorSeq(cursor);
    // Before the first page answers, the first cursor seen sets the store: a
    // role change that lands first is kept, and that older page keeps it.
    this.store ??= cursorStoreId(cursor);
    if (cursorStoreId(cursor) !== this.store || (this.roles.get(agent)?.seq ?? -1) >= seq) return;
    this.roles.set(agent, { role, seq });
    const row = this.rowsById.get(agent);
    if (row !== undefined && row.role !== role) {
      this.rowsById.set(agent, { ...row, role });
      this.emit();
    }
  }

  /** Records `agent`'s membership as of `cursor` when it is newer than what is known; whether it was. */
  private joined(agent: AgentId, member: Member | null, cursor: Cursor): boolean {
    const seq = cursorSeq(cursor);
    this.store ??= cursorStoreId(cursor);
    if (cursorStoreId(cursor) !== this.store || (this.joins.get(agent)?.seq ?? -1) >= seq) return false;
    this.joins.set(agent, { member, seq });
    return true;
  }

  private async page(after: PageToken | undefined): Promise<void> {
    const epoch = this.epoch;
    this.busy = true;
    this.failed = false;
    this.emit();
    try {
      const result = await this.rpc("list_members", { board: this.board, limit: MEMBERS_PAGE, ...(after ? { after } : {}) });
      if (epoch !== this.epoch) return;
      if (cursorStoreId(result.cursor) !== this.store) {
        this.store = cursorStoreId(result.cursor);
        this.roles = new Map();
        this.joins = new Map();
      }
      const seq = cursorSeq(result.cursor);
      // A re-read's first page replaces the rows shown until now.
      if (after === undefined) this.rowsById = new Map();
      for (const member of result.items) {
        // Left or removed after this page was read.
        if (this.joins.get(member.agent.id)?.member === null && (this.joins.get(member.agent.id)?.seq ?? -1) > seq) continue;
        // Present as of this page: an older join or removal answer changes nothing.
        if ((this.joins.get(member.agent.id)?.seq ?? -1) < seq) this.joins.set(member.agent.id, { member, seq });
        const known = this.roles.get(member.agent.id);
        if (known !== undefined && known.seq > seq) this.rowsById.set(member.agent.id, { ...member, role: known.role });
        else {
          this.rowsById.set(member.agent.id, member);
          this.roles.set(member.agent.id, { role: member.role ?? "member", seq });
        }
      }
      // Joined or added after this page was read.
      for (const [agent, known] of this.joins) {
        if (known.member !== null && known.seq > seq && !this.rowsById.has(agent)) this.rowsById.set(agent, { ...known.member, role: this.roles.get(agent)?.role ?? known.member.role });
      }
      this.nextToken = result.next;
    } catch (error) {
      if (epoch !== this.epoch) return;
      this.failed = true;
      if (typeof error === "object" && error !== null && (error as { code?: unknown }).code === "unauthorized") throw error;
    } finally {
      if (epoch === this.epoch) {
        this.busy = false;
        this.emit();
      }
    }
  }

  private emit(): void {
    for (const listener of this.listeners) listener();
  }
}
