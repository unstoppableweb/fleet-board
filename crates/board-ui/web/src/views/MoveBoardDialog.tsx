// "Move to board…" (phase 17, manifest feature `item.move_board`), after
// Linear's "Move to team…": a lazy chunk opened from the item panel. A board
// picker (the current board excluded, only boards the signed-in agent is a
// member of), status and project pickers defaulting to the category mapping,
// and a preview read from the target board (its statuses, labels, members,
// projects and the task's key there): the board the task lands on (its number
// is assigned on submit), the status or the "no status in this category"
// refusal, labels kept and dropped, project and parent cleared, people
// auto-joined or the member-limit refusal, a key clash, child tasks and the
// attachment quota. Move is the confirmation: it sends `move_item_board`
// under one idempotency key per choice, guarded by the card's version, and a
// refusal from the daemon shows in the dialog with the choice kept. A modal
// dialog built from the kit (`src/ui/`): ConfirmDialog's scrim and surface,
// Select, TextArea, Notice and Button. Focus stays inside (Tab wraps; a
// Select's menu is its own layer), Escape closes it (not while the move is in
// flight; an open menu closes first), and focus goes back to what opened it.
import { boardMark } from "./BoardMark";
import { HiddenDialog, wrapTab } from "../ui/Popover";
import { createEffect, createMemo, createSignal, on, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { errorCode, isApiError, newIdempotencyKey } from "../api/client";
import type { Agent, AgentRef, BoardSummary, ItemCard, Label, LabelId, MoveItemBoardResult, Rpc, Status, StatusCategory } from "../api/types";
import { recipients } from "../api/types";
import { allowsBoardSelfJoin, boardMembershipGuidance } from "../features";
import { allMembers, allProjects, hasMemberBoards, isMember, moveBoards, mapLabels, mapStatus, pickableStatuses, pool, previewJoins, previewQuota, sourceLabels, statusParam, type Person } from "../moveBoard";
import { formatBytes } from "../store/attachments";
import { conflictText } from "../store/itemController";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";
import { TextArea } from "../ui/Field";
import { Notice } from "../ui/Notice";
import { Select, type SelectOption } from "../ui/Select";
// The kit's scrim and dialog surface (ConfirmDialog's rules): imported here too, since no other
// surface may have brought ConfirmDialog into the build.
import "../ui/dialog.css";
import "../styles/move-board.css";

export interface MoveBoardDialogProps {
  hidden?: boolean;
  readOnly: boolean;
  join?: () => void;
  joining: boolean;
  rpc: Rpc;
  /** The daemon's manifest features: with `MEMBER_BOARDS_FEATURE` the boards come from one member-filtered read. */
  features?: readonly string[] | undefined;
  /** The task as the panel holds it now (the preview follows it). */
  card: Accessor<ItemCard>;
  /** The board it is on (`brd_…`), and its ref there (`intake#3`). */
  boardId: string;
  itemRef: Accessor<string>;
  /** Its status's category and role on its board; undefined until known. */
  status: Accessor<{ category: StatusCategory; role?: string } | undefined>;
  /** A label of its board, by id. */
  label: (id: LabelId) => Label | undefined;
  /** Registered agents (names and states of the people the move touches); undefined while loading. */
  agents: Accessor<Agent[] | undefined>;
  /** The signed-in agent. */
  self: string | null;
  /** The task's own files' sizes, when the panel has them all; undefined otherwise. */
  attachmentSizes: Accessor<number[] | undefined>;
  /** The per-board attachment quota (manifest `limits`), if announced. */
  quota?: number | undefined;
  /** Sends the move; `toSlug` names the target for the route the panel follows. */
  move: (move: { toBoard: string; toSlug: string; status?: string; project?: string; message?: string; ifVersion: number }, key: string) => Promise<MoveItemBoardResult>;
  /** The move succeeded: the panel follows the task to `slug#number`. */
  onMoved: (result: MoveItemBoardResult, slug: string) => void;
  onCancel: () => void;
  restoreFocus: () => void;
  onUnauthorized: () => void;
}

/** Boards whose membership is read at once. */
const MEMBERSHIP_WIDTH = 4;
/** A choice that sends no `status`: the daemon's mapping (also a duplicate's Duplicate status). */
const MAPPED = "";

/** What the target board says, read once per choice of board. */
interface Target {
  board: BoardSummary;
  statuses: Status[];
  labels: Label[];
  projects: ItemCard[];
  /** Undefined when the member list could not be read (the daemon decides). */
  members: Set<string> | undefined;
  /** The task's key on the target: free, taken by `#number`, or not known. */
  key: { taken: false } | { taken: true; number: number } | { taken: undefined } | null;
}

const CATEGORY: Record<string, string> = { backlog: "Backlog", queued: "Queued", active: "Active", review: "Review", blocked: "Blocked", done: "Done", unknown: "this" };

export function MoveBoardDialog(props: MoveBoardDialogProps): JSX.Element {
  let request = new AbortController();
  onCleanup(() => request.abort());
  const hosted = !allowsBoardSelfJoin(props.features);
  const [boards, setBoards] = createSignal<BoardSummary[] | null | false>(null);
  const [choice, setChoice] = createSignal("");
  const [target, setTarget] = createSignal<Target | null>(null);
  const [targetError, setTargetError] = createSignal(false);
  const [status, setStatus] = createSignal(MAPPED);
  const [project, setProject] = createSignal("");
  const [message, setMessage] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  // One key per choice: a retry of the same move replays it; another choice is another move.
  let key = newIdempotencyKey();
  let dialog: HTMLFormElement | undefined;
  let joinButton: HTMLButtonElement | undefined;
  // Focus starts on the board picker (the kit Select's trigger).
  createEffect(() => { if (!props.hidden) dialog?.querySelector<HTMLButtonElement>('[data-testid="move-board-target"]')?.focus(); });
  createEffect(on(() => props.readOnly, (readOnly) => {
    const active = document.activeElement;
    if (props.hidden || !dialog || (dialog.contains(active) && !active?.matches(":disabled"))) return;
    const target = readOnly && joinButton?.isConnected ? joinButton : dialog;
    target.focus();
  }, { defer: true }));
  onCleanup(() => queueMicrotask(props.restoreFocus));

  /**
   * The boards the signed-in agent is a member of: one member-filtered read
   * when the daemon can filter (`list_boards { member: true }`), else the
   * readable boards, then each board's membership (read a few at a time).
   */
  const loadBoards = async (): Promise<void> => {
    const { signal } = request;
    setBoards(null);
    try {
      const filtered = hasMemberBoards(props.features);
      const all = await moveBoards(props.rpc, props.boardId, filtered, signal);
      if (signal.aborted) return;
      const self = props.self;
      if (filtered || self === null) {
        setBoards(all);
        return;
      }
      // Show boards as their membership resolves, in the boards' order.
      const keep = new Set<string>();
      await pool(all, MEMBERSHIP_WIDTH, async (board) => {
        if (signal.aborted) return;
        const member = await isMember(props.rpc, board.id, self, signal);
        if (signal.aborted) return;
        if (member === false || (hosted && member === undefined)) return;
        keep.add(board.id);
        setBoards(all.filter((b) => keep.has(b.id)));
      });
      if (!signal.aborted && keep.size === 0) setBoards([]);
    } catch (e) {
      if (signal.aborted) return;
      if (isApiError(e) && e.code === "unauthorized") return props.onUnauthorized();
      setBoards(false);
    }
  };
  createEffect(on(() => props.hidden, (hidden) => {
    if (hidden) {
      request.abort();
      request = new AbortController();
      setBoards(null);
    } else void loadBoards();
  }));

  const destination = createMemo(() => (boards() || []).find((b) => b.id === choice()));
  /** Reads the chosen board: statuses and labels (one view read), members, projects, the key. */
  const loadTarget = async (): Promise<void> => {
    setTarget(null);
    setTargetError(false);
    const board = destination();
    if (board === undefined) return;
    const { signal } = request;
    const id = board.id;
    const card = props.card();
    try {
      const [view, members, projects, keyState] = await Promise.all([
        props.rpc("get_board_view", { board: id, kind: "task", per_status: 1 }, signal),
        allMembers(props.rpc, id, signal),
        allProjects(props.rpc, id, signal, hosted),
        card.key === undefined
          ? Promise.resolve(null)
          : props.rpc("get_item", { item: `${board.slug}/${card.key}` }, signal).then(
              (found) => (found.item.board_id === id ? { taken: true as const, number: found.item.number } : { taken: false as const }),
              (e: unknown) => (errorCode(e) === "not_found" ? { taken: false as const } : { taken: undefined }),
            ),
      ]);
      if (signal.aborted || choice() !== id) return;
      if (hosted && (members === undefined || keyState && keyState.taken === undefined)) {
        setTargetError(true);
        return;
      }
      setTarget({ board, statuses: view.columns.map((column) => column.status), labels: view.labels ?? [], projects, members, key: keyState });
    } catch (e) {
      if (signal.aborted || choice() !== id) return;
      if (isApiError(e) && e.code === "unauthorized") return props.onUnauthorized();
      setTargetError(true);
    }
  };
  const choose = (id: string): void => {
    setStatus(MAPPED);
    setProject("");
    setError(null);
    key = newIdempotencyKey();
    setChoice(id);
  };
  createEffect(on(destination, () => void loadTarget()));
  // Another status, project or message is another move.
  createEffect(on([status, project, message], () => (key = newIdempotencyKey()), { defer: true }));

  const statuses = createMemo(() => pickableStatuses(target()?.statuses ?? []));
  const mapping = createMemo(() => {
    const t = target();
    const source = props.status();
    return t === null || source === undefined
      ? undefined
      : mapStatus(source, t.statuses, props.card().duplicate_of !== undefined, hosted);
  });
  /** The status the move lands in: the picked one, else the mapping's. */
  const mappedStatus = (): Status | undefined => {
    const m = mapping();
    if (m === undefined || m.kind === "none") return undefined;
    return m.kind === "duplicate_unknown" ? m.fallback : m.status;
  };
  const landing = (): Status | undefined => (status() !== MAPPED ? statuses().find((s) => s.id === status()) : mappedStatus());
  const statusRefused = (): StatusCategory | undefined => {
    const m = mapping();
    return status() === MAPPED && m?.kind === "none" ? m.category : undefined;
  };
  const labels = createMemo(() => {
    const t = target();
    return t === null ? undefined : mapLabels(sourceLabels(props.card().labels, props.label), t.labels);
  });
  const agentById = createMemo(() => new Map((props.agents() ?? []).map((agent) => [agent.id, agent])));
  const people = (): Person[] => {
    const card = props.card();
    const person = (ref: AgentRef): Person => {
      const agent = agentById().get(ref.id);
      return agent ? { agent: { id: ref.id, name: agent.name }, active: agent.state === "active" } : { agent: ref };
    };
    const refs: AgentRef[] = [];
    if (card.owner) refs.push(card.owner);
    for (const id of card.subscriber_ids ?? []) refs.push({ id, name: agentById().get(id)?.name ?? id });
    refs.push(...recipients(card));
    return refs.map(person);
  };
  const joins = createMemo(() => {
    const members = target()?.members;
    return members === undefined ? undefined : previewJoins(people(), members, members.size);
  });
  const children = (): number => props.card().child_count ?? 0;
  const quota = createMemo(() => {
    const sizes = props.attachmentSizes();
    return sizes === undefined ? undefined : previewQuota(sizes, props.quota);
  });
  const keyTaken = (): number | undefined => {
    const k = target()?.key;
    return k?.taken === true ? k.number : undefined;
  };
  /** Whether the preview shows a refusal (the move cannot be sent as chosen). */
  const refused = (): boolean => children() > 0 || statusRefused() !== undefined || keyTaken() !== undefined || joins()?.overLimit === true || quota()?.over === true;
  const slug = (): string => destination()?.slug ?? "";
  const canMove = (): boolean => !props.hidden && !props.readOnly && target() !== null && !refused() && !busy();

  const submit = (): void => {
    const t = target();
    if (t === null || !canMove()) return;
    setBusy(true);
    setError(null);
    const { signal } = request;
    const picked = statusParam(mapping(), status());
    void props
      .move(
        {
          toBoard: t.board.id,
          toSlug: t.board.slug,
          ...(picked !== undefined ? { status: picked } : {}),
          ...(project() !== "" ? { project: project() } : {}),
          message: message(),
          ifVersion: props.card().version,
        },
        key,
      )
      .then(
        (result) => {
          setBusy(false);
          props.onMoved(result, t.board.slug);
        },
        (e: unknown) => {
          setBusy(false);
          if (signal.aborted) return;
          if (isApiError(e) && e.code === "unauthorized") return props.onUnauthorized();
          // The next try is another request (the item or the board may have changed).
          key = newIdempotencyKey();
          setError(`Could not move ${props.itemRef()}: ${conflictText(e) ?? (e instanceof Error ? e.message : "error")}`);
        },
      );
  };

  const onKeyDown = (e: KeyboardEvent): void => {
    if (props.hidden) return;
    if (e.key === "Escape") {
      // The panel closes on Escape; here it only closes the dialog (not while the move runs).
      e.preventDefault();
      e.stopPropagation();
      if (!busy()) props.onCancel();
    } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
      e.preventDefault();
      submit();
    } else if (e.key === "Tab" && dialog !== undefined) {
      wrapTab(e, dialog);
    }
  };

  const names = (agents: readonly AgentRef[]): string => redactText(agents.map((agent) => `@${agent.name}`).join(", "));

  // Names are agent-written: every option shows them with no sign-in token.
  const boardOptions = (): SelectOption[] => (boards() || []).map((board) => ({ value: board.id, label: redactText(board.slug === board.name ? board.slug : `${board.name} (${board.slug})`) }));
  // The mapped status reads as the default choice (`MAPPED`: no `status` sent); with no mapping, nothing is chosen until a pick.
  const statusOptions = (): SelectOption[] => {
    const m = mapping();
    const base = statuses().map((option) => ({ value: m?.kind === "status" && mappedStatus()?.id === option.id ? MAPPED : option.id, label: redactText(option.name) }));
    if (m?.kind === "duplicate_unknown") {
      const label = m.fallback ? `Automatic (Duplicate or ${redactText(m.fallback.name)})` : "Automatic (Duplicate if linked)";
      return [{ value: MAPPED, label }, ...base];
    }
    return base;
  };
  const projectOptions = (): SelectOption[] => [{ value: "", label: "No project" }, ...(target()?.projects ?? []).map((option) => ({ value: option.id, label: redactText(`#${option.number} ${option.title}`) }))];

  return (
    <HiddenDialog.Provider value={() => !!props.hidden}>
      {/* The kit's scrim and dialog surface (ConfirmDialog's); a press on the scrim keeps focus and the input. */}
      <div class="ui-scrim" hidden={props.hidden} onPointerDown={(e) => e.preventDefault()} />
      <form
        ref={dialog}
        class="ui-dialog move-board-dialog"
        hidden={props.hidden}
        inert={props.hidden}
        tabindex={-1}
        role="dialog"
        aria-modal={props.hidden ? undefined : "true"}
        aria-labelledby="move-board-title"
        data-testid="move-board"
        data-target={slug()}
        data-ready={target() !== null ? "true" : "false"}
        onSubmit={(e) => {
          e.preventDefault();
          submit();
        }}
        onKeyDown={onKeyDown}
      >
        <h2 class="ui-dialog-title" id="move-board-title">
          {/* The ref is an identifier: mono; the question around it stays sans (docs/design/typography.md). */}
          Move <span class="move-board-ref">{props.itemRef()}</span> to another board
        </h2>
        <div class="move-board-body">
          <Show when={props.readOnly}>
            <Notice actions={props.join ? (
              <Button ref={(el) => (joinButton = el)} variant="primary" size="sm" busy={props.joining} onClick={() => props.join?.()}>
                {props.joining ? "Joining…" : "Join board"}
              </Button>
            ) : undefined}>
              {boardMembershipGuidance("Join the source board to move this task.", props.join !== undefined)}
            </Notice>
          </Show>
          <Show when={error()}>
            {(text) => (
              <Notice intent="danger" testid="move-board-error">
                {redactText(text())}
              </Notice>
            )}
          </Show>
          <Select label="Board" size="md" testid="move-board-target" placeholder="Choose a board" options={boardOptions()} value={choice()} disabled={busy()} onChange={choose} />
          <Show when={boards() === false}>
            <Notice intent="danger" testid="move-board-boards-error" actions={<Button size="sm" onClick={() => void loadBoards()}>Retry</Button>}>
              Could not list the boards.
            </Notice>
          </Show>
          <Show when={boards() === null}>
            <p class="move-board-note" role="status">Loading boards…</p>
          </Show>
          <Show when={boards() && (boards() || []).length === 0}>
            <p class="move-board-note" data-testid="move-board-no-boards">
              You are not a member of any other board.
            </p>
          </Show>
          <Show when={target()}>
            <div class="move-board-row">
              {/* A task in the Duplicate-role status lands in the target's: no status to pick (the daemon refuses one). */}
              <Show when={mapping()?.kind !== "duplicate"}>
                <Select label="Status" size="md" testid="move-board-status" placeholder="Choose a status" options={statusOptions()} value={status()} disabled={busy()} onChange={setStatus} />
              </Show>
              <Select label="Project" size="md" testid="move-board-project" options={projectOptions()} value={project()} disabled={busy()} onChange={setProject} />
            </div>
          </Show>
          <Show when={targetError()}>
            <Notice intent="danger" testid="move-board-target-error" actions={<Button size="sm" onClick={() => void loadTarget()}>Retry</Button>}>
              Could not read board {slug()}.
            </Notice>
          </Show>
          <Show when={destination() && target() === null && !targetError()}>
            <p class="move-board-note" role="status">
              Reading board {slug()}…
            </p>
          </Show>
          <Show when={target()}>
            {(t) => (
              <ul class="move-board-preview" data-testid="move-board-preview" aria-label="What the move does">
                <li data-testid="move-board-ref">
                  Becomes {boardMark(t().board)} <strong>{t().board.slug}#…</strong>; its number is assigned when it moves, and {props.itemRef()} keeps opening it.
                </li>
                <li data-testid="move-board-status-preview" data-refusal={statusRefused() !== undefined ? "true" : undefined}>
                  <Show
                    when={statusRefused() === undefined}
                    fallback={<span class="move-board-refusal">{`${t().board.slug} has no ${CATEGORY[statusRefused() ?? "unknown"] ?? statusRefused()} status. Pick a status to move it.`}</span>}
                  >
                    Status: {(() => {
                      const m = mapping();
                      if (m?.kind === "duplicate") return "Duplicate (it stays a duplicate)";
                      if (m?.kind === "duplicate_unknown" && status() === MAPPED) {
                        return m.fallback
                          ? `Duplicate (or ${redactText(m.fallback.name)} if unlinked)`
                          : "Duplicate (if linked; pick a status if unlinked)";
                      }
                      return redactText(landing()?.name ?? "…");
                    })()}
                  </Show>
                </li>
                <Show when={labels()}>
                  {(l) => (
                    <Show when={l().kept.length + l().dropped.length > 0}>
                      <li data-testid="move-board-labels">
                        <Show when={l().kept.length > 0}>
                          <span data-testid="move-board-labels-kept">Labels kept: {redactText(l().kept.map((k) => k.to.name).join(", "))}. </span>
                        </Show>
                        <Show when={l().dropped.length > 0}>
                          <span data-testid="move-board-labels-dropped">{redactText(`Dropped (${t().board.slug} has no label of that name): ${l().dropped.map((d) => d.name).join(", ")}.`)}</span>
                        </Show>
                      </li>
                    </Show>
                  )}
                </Show>
                <Show when={props.card().project_id !== undefined && project() === ""}>
                  <li data-testid="move-board-project-cleared">Its project is cleared (projects stay on their board).</li>
                </Show>
                <Show when={props.card().parent_id !== undefined}>
                  <li data-testid="move-board-parent-cleared">Its parent task is cleared (parents stay on their board).</li>
                </Show>
                <Show when={joins()}>
                  {(j) => (
                    <>
                      <Show when={j().join.length > 0}>
                        <li data-testid="move-board-joins" data-refusal={j().overLimit ? "true" : undefined}>
                          <Show when={!j().overLimit} fallback={<span class="move-board-refusal">{`Joining ${names(j().join)} would pass ${t().board.slug}'s limit of 1,000 members.`}</span>}>
                            {`${names(j().join)} ${j().join.length === 1 ? "joins" : "join"} ${t().board.slug}, to keep owning, following or answering it.`}
                          </Show>
                        </li>
                      </Show>
                      <Show when={j().inactive.length > 0}>
                        <li data-testid="move-board-inactive">{`${names(j().inactive)} ${j().inactive.length === 1 ? "is" : "are"} not active, so not joined; ${j().inactive.length === 1 ? "it keeps its" : "they keep their"} place on the task.`}</li>
                      </Show>
                    </>
                  )}
                </Show>
                <Show when={target()?.members === undefined}>
                  <li class="move-board-note">Could not read {t().board.slug}'s members; people who are not members join when it moves.</li>
                </Show>
                <Show when={keyTaken()}>
                  {(number) => (
                    <li data-testid="move-board-key" data-refusal="true">
                      <span class="move-board-refusal">{redactText(`Its key ${props.card().key ?? ""} is taken on ${t().board.slug} by #${number()}.`)}</span>
                    </li>
                  )}
                </Show>
                <Show when={children() > 0}>
                  <li data-testid="move-board-children" data-refusal="true">
                    <span class="move-board-refusal">{`It has ${children()} child ${children() === 1 ? "task" : "tasks"}; move ${children() === 1 ? "it" : "them"} first.`}</span>
                  </li>
                </Show>
                <Show when={quota()}>
                  {(q) => (
                    <Show when={q().files > 0}>
                      <li data-testid="move-board-quota" data-refusal={q().over ? "true" : undefined}>
                        <Show
                          when={!q().over}
                          fallback={<span class="move-board-refusal">{`Its files (${formatBytes(q().bytes)}) pass the attachment quota of a board (${formatBytes(q().quota ?? 0)}).`}</span>}
                        >
                          {`${q().files} ${q().files === 1 ? "file" : "files"} (${formatBytes(q().bytes)}) move to ${t().board.slug}'s attachment quota${q().quota !== undefined ? ` of ${formatBytes(q().quota ?? 0)}` : ""}.`}
                        </Show>
                      </li>
                    </Show>
                  )}
                </Show>
                <li class="move-board-note">History, comments, files, dependencies and relations come along.</li>
              </ul>
            )}
          </Show>
          <Show when={target()}>
            <TextArea label="Message (optional)" testid="move-board-message" rows={2} maxLength={4096} placeholder="Why it moved" value={message()} disabled={busy()} onInput={setMessage} onSubmit={submit} />
          </Show>
        </div>
        <div class="ui-dialog-actions">
          <Button testid="move-board-cancel" shortcut="Escape" disabled={busy()} onClick={() => props.onCancel()}>
            Cancel
          </Button>
          <Button type="submit" variant={props.readOnly ? "secondary" : "primary"} testid="move-board-submit" shortcut="Mod+Enter" busy={busy()} disabled={!canMove() && !busy()}>
            {busy() ? "Moving…" : slug() !== "" ? `Move to ${slug()}` : "Move"}
          </Button>
        </div>
      </form>
    </HiddenDialog.Provider>
  );
}

export default MoveBoardDialog;
