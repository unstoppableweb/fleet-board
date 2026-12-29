import { For, Show, type JSX } from "solid-js";
import { waitText, type ItemCard, type Label } from "../api/types";
import { absoluteTime, activeAgo, minuteNow } from "./clock";
import { HEX, type BoardCtx } from "./context";
import { itemHash } from "../route";
import { CardPrs } from "./PullRequests";
import { PresenceDot } from "./Presence";
import { redactText } from "../safeLinks";
import { MilestoneIcon } from "../ui/icons";
import { PriorityIcon, priorityName } from "../ui/Glyph";
import { estimateLabel, estimatesOn } from "../estimate";
import { dueLabel, dueMark, todaySignal } from "../due";

const maxLabels = (c: ItemCard, note: boolean): number => {
  const crowded = note || !!c.waiting_on || (c.open_deps ?? 0) > 0 || !!c.duplicate_of;
  const counts = [c.child_count, c.subscriber_count, c.attachment_count, c.comment_count].filter(Boolean).length;
  if (c.owner && (crowded || (c.owner_active_at && counts >= 2))) return 0;
  return c.owner || crowded || c.kind === "project" || counts >= 2 ? 1 : 2;
};

const CommentIcon = (): JSX.Element => (
  <svg viewBox="0 0 16 16" aria-hidden="true">
    <path d="M2 3.5A1.5 1.5 0 0 1 3.5 2h9A1.5 1.5 0 0 1 14 3.5v6a1.5 1.5 0 0 1-1.5 1.5H7l-3 3v-3h-.5A1.5 1.5 0 0 1 2 9.5z" />
  </svg>
);

const ChildIcon = (): JSX.Element => (
  <svg viewBox="0 0 16 16" aria-hidden="true">
    <path d="M3 2v8a2 2 0 0 0 2 2h5M3 6h7" />
    <circle cx="12" cy="6" r="1.6" />
    <circle cx="12" cy="12" r="1.6" />
  </svg>
);

const SubscriberIcon = (): JSX.Element => (
  <svg viewBox="0 0 16 16" aria-hidden="true">
    <path d="M4 11V7a4 4 0 0 1 8 0v4l1.5 1.5h-11zM6.5 14h3" />
  </svg>
);

/** "blocked by N" on a task with open dependencies; nothing without. */
export function BlockedBadge(props: { open: number | undefined }): JSX.Element {
  const open = (): number => props.open ?? 0;
  return (
    <Show when={open() > 0}>
      <span
        class="blocked-badge"
        data-testid="blocked-badge"
        data-open-deps={open()}
        role="img"
        aria-label={`Blocked by ${open()} open ${open() === 1 ? "dependency" : "dependencies"}`}
        title={`Blocked by ${open()} open ${open() === 1 ? "dependency" : "dependencies"}`}
      >
        blocked by {open()}
      </span>
    </Show>
  );
}

/**
 * "Duplicate of #7" on a task closed as a duplicate (phase 16), linking to
 * its canonical task's panel, on that task's board when it is elsewhere
 * (`board#7`). A click follows the link: it neither opens this card nor drags.
 */
function DuplicateChip(props: { card: ItemCard; ctx: BoardCtx }): JSX.Element {
  return (
    <Show when={props.card.duplicate_of}>
      {(of) => {
        const other = (): string | undefined => (of().board_id === props.card.board_id ? undefined : (props.ctx.boardSlug(of().board_id) ?? of().board_id));
        return (
          <a class="duplicate-chip" data-testid="duplicate-chip" data-of={of().id} href={itemHash(other() === undefined ? props.ctx.slug() : of().board_id, "task", of().number)} title="Closed as a duplicate: open the canonical task">
            Duplicate of {other() ?? ""}#{of().number}
          </a>
        );
      }}
    </Show>
  );
}

/** A label chip: its name as text, its catalog color through the CSSOM (CSP). */
export function LabelChip(props: { label: Label }): JSX.Element {
  const color = (): JSX.CSSProperties => {
    const value = props.label.color;
    return value && HEX.test(value) ? { "--label": value } : {};
  };
  return (
    <span class="label" classList={{ colored: !!props.label.color && HEX.test(props.label.color) }} data-label={redactText(props.label.name)} style={color()} title={redactText(props.label.description ?? props.label.name)}>
      <span class="label-text">{redactText(props.label.name)}</span>
    </span>
  );
}

/** One task or project card. Every agent-written string is rendered as text, never HTML. */
export function Card(props: { id: string; top: number; ctx: BoardCtx }): JSX.Element {
  const card = (): ItemCard | undefined => {
    props.ctx.view.card(props.id);
    return props.ctx.store.card(props.id);
  };
  const pending = (): boolean => {
    props.ctx.view.card(props.id);
    return props.ctx.store.isPending(props.id);
  };
  // Label ids resolve through the board's catalog; an id it does not know (yet) is not shown.
  const labels = (): Label[] => {
    props.ctx.view.labels();
    const found: Label[] = [];
    for (const id of card()?.labels ?? []) {
      const label = props.ctx.store.label(id);
      if (label) found.push(label);
    }
    return found;
  };
  const labelCap = (c: ItemCard): number => maxLabels(c, props.ctx.statusNote?.(c) !== undefined);
  const extraLabels = (c: ItemCard): Label[] => labels().slice(labelCap(c));
  const ref = (c: ItemCard): string => `${props.ctx.slug()}#${c.number}`;
  /**
   * A hint, not a guard: under the `owner` move policy a known non-admin
   * cannot move someone else's (or an unowned) card. The daemon decides; a
   * refused drag rolls back and says why.
   */
  const locked = (c: ItemCard): string | undefined => {
    props.ctx.view.board();
    const store = props.ctx.store;
    if (store.movePolicy !== "owner" || store.admin !== false || (c.owner !== undefined && c.owner.id === store.self)) return undefined;
    return c.owner !== undefined ? redactText(`Only @${c.owner.name} or a board admin can move this card`) : "Only a board admin can move unowned cards on this board";
  };
  /** The estimate's label, only while the board's scale is on; a value off the scale shows its points. */
  const estimate = (c: ItemCard): string | null => {
    props.ctx.view.board();
    const scale = props.ctx.store.board()?.estimate_scale;
    return c.estimate !== undefined && estimatesOn(scale) ? estimateLabel(scale, c.estimate) : null;
  };
  const parentRef = (c: ItemCard): string | null => {
    if (!c.parent_id) return null;
    const parent = props.ctx.store.card(c.parent_id);
    return parent ? `#${parent.number}` : "parent";
  };
  const mine = () => card()?.waits?.find((wait) => wait.agent.id === props.ctx.store.self);
  const recipient = () => mine()?.agent ?? card()?.waiting_on;
  const extra = (count = card()?.waits?.length ?? 1) => count > 1 ? ` +${count - 1}` : "";
  const waiting = () => `Waiting on @${recipient()?.name}${extra()}`;
  const tooltip = () => redactText([waiting(), waitText(card(), mine())].filter(Boolean).join(": "));
  const blocked = (c: ItemCard): string =>
    (c.duplicate_of ? `, duplicate of #${c.duplicate_of.number}` : "") +
    ((c.open_deps ?? 0) > 0 ? `, blocked by ${c.open_deps} open ${c.open_deps === 1 ? "dependency" : "dependencies"}` : "") +
    (c.waiting_on ? `, ${waiting()}` : "") +
    (c.milestone ? `, milestone ${c.milestone.name}` : "") +
    (c.priority !== "none" && c.priority !== "unknown" ? `, ${priorityName(c.priority)} priority` : "");
  const progress = (c: ItemCard): JSX.CSSProperties => {
    const total = c.task_count ?? 0;
    const done = total - (c.open_task_count ?? 0);
    return { "--done": total > 0 ? `${Math.round((done / total) * 100)}%` : "0%" };
  };
  return (
    <Show when={card()}>
      {(c) => (
        <article
          class="card"
          classList={{ pending: pending(), [`prio-${c().priority}`]: true, [`kind-${c().kind}`]: true }}
          data-task={props.id}
          data-kind={c().kind}
          data-ref={ref(c())}
          data-version={c().version}
          data-locked={locked(c()) !== undefined ? "true" : undefined}
          title={locked(c())}
          tabindex="0"
          aria-roledescription={`draggable ${c().kind}`}
          aria-keyshortcuts="Enter Space Shift+Space"
          aria-label={redactText(`${ref(c())}: ${c().title}${blocked(c())}`)}
          style={{ transform: `translateY(${props.top}px)` }}
        >
          <div class="card-top">
            <span class="card-ref" title={ref(c())}>
              <Show when={props.ctx.boardChip} fallback={<span class="ref-slug">{props.ctx.slug()}</span>}>
                {(chip) => (
                  <span class="board-chip" data-testid="board-chip" title={redactText(chip().name())}>
                    {chip().mark()} {chip().slug()}
                  </span>
                )}
              </Show>
              <span class="ref-num">#{c().number}</span>
            </span>
            <Show when={parentRef(c())}>
              {(p) => (
                <span class="card-parent" title="Sub-task">
                  ↳ {p()}
                </span>
              )}
            </Show>
            <CardPrs refs={c().pull_requests} />
            <Show when={c().due}>
              {(due) => {
                const today = todaySignal();
                const mark = (): string | undefined => dueMark(due(), today(), c().completed_at !== undefined || c().status_category === "done");
                return (
                  <span class="due-text" data-testid="card-due" data-mark={mark()}>
                    <span class="sr-only">{mark() === "overdue" ? "Overdue, due " : mark() === "soon" ? "Due soon, " : "Due "}</span>
                    {dueLabel(due(), today())}
                  </span>
                );
              }}
            </Show>
            <Show when={estimate(c())}>
              {(label) => (
                <span class="estimate-text" data-testid="card-estimate">
                  <span class="sr-only">Estimate </span>
                  {label()}
                </span>
              )}
            </Show>
            <span class="spacer" />
            <button
              type="button"
              class="prio-btn"
              tabindex="-1"
              data-testid="priority-button"
              data-priority={c().priority}
              aria-keyshortcuts="p"
              title={`Priority: ${priorityName(c().priority)} (P)`}
              onClick={(e) => props.ctx.pickPriority(props.id, e.currentTarget)}
            >
              <PriorityIcon priority={c().priority} />
            </button>
          </div>
          <div class="card-title" title={redactText(c().title)}>
            {redactText(c().title)}
          </div>
          <div class="card-meta">
            <Show when={props.ctx.statusNote?.(c())}>
              {(name) => (
                <span class="status-note" data-testid="status-note" title={`Board status: ${redactText(name())}`}>
                  {redactText(name())}
                </span>
              )}
            </Show>
            <DuplicateChip card={c()} ctx={props.ctx} />
            <BlockedBadge open={c().open_deps} />
            <Show when={recipient()}>
              {(on) => <span class="waiting-chip" data-testid="waiting-chip" data-agent={on().id} role="img" aria-label={tooltip()} title={tooltip()}>Waiting on <span>{redactText(`@${on().name}`)}</span><span>{extra()}</span></span>}
            </Show>
            <Show when={c().owner}>
              {(owner) => (
                <>
                  <PresenceDot ui={props.ctx.presence} agent={owner()} />
                  <span class="owner" data-owner={redactText(owner().name)} title={redactText(`Owner: @${owner().name}`)}>
                    {redactText(`@${owner().name}`)}
                  </span>
                </>
              )}
            </Show>
            <Show when={c().owner !== undefined ? c().owner_active_at : undefined}>
              {(at) => (
                <span class="owner-active" data-testid="owner-active" data-active-at={at()} title={`Owner last active ${absoluteTime(at())}`}>
                  {activeAgo(at(), minuteNow())}
                </span>
              )}
            </Show>
            <Show when={c().milestone}>
              {(m) => <MilestoneBadge name={m().name} />}
            </Show>
            <Show when={labels().length > 0}>
              <span class="labels">
                <For each={labels().slice(0, labelCap(c()))}>{(label) => <LabelChip label={label} />}</For>
                <Show when={extraLabels(c()).length > 0}>
                  <span class="label more" title={redactText(extraLabels(c()).map((l) => l.name).join(", "))}>
                    +{extraLabels(c()).length}
                  </span>
                </Show>
              </span>
            </Show>
            <span class="spacer" />
            <Show when={c().kind === "project"}>
              <span
                class="progress"
                data-progress={`${c().open_task_count ?? 0}/${c().task_count ?? 0}`}
                title={`${c().open_task_count ?? 0} of ${c().task_count ?? 0} tasks open`}
                style={progress(c())}
              >
                <span class="progress-bar" aria-hidden="true" />
                {c().open_task_count ?? 0}/{c().task_count ?? 0} open
              </span>
            </Show>
            <Show when={(c().child_count ?? 0) > 0}>
              {/* Sub-task progress: done/total once the daemon counts open children, else the count. */}
              <span class="count" title={done(c()) === undefined ? `${c().child_count} sub-tasks` : `${done(c())} of ${c().child_count} sub-tasks done`} data-children={c().child_count} data-done={done(c())}>
                <ChildIcon />
                {done(c()) === undefined ? c().child_count : `${done(c())}/${c().child_count}`}
              </span>
            </Show>
            <Show when={c().subscriber_count > 0}>
              <span class="count" title={`${c().subscriber_count} subscribers`} data-subscribers={c().subscriber_count}>
                <SubscriberIcon />
                {c().subscriber_count}
              </span>
            </Show>
            <Show when={(c().attachment_count ?? 0) > 0}>
              <span class="count" title={`${c().attachment_count} attachments`} data-attachments={c().attachment_count}>
                <PaperclipIcon />
                {c().attachment_count}
              </span>
            </Show>
            <Show when={c().comment_count > 0}>
              <span class="count" title={`${c().comment_count} comments`} data-comments={c().comment_count}>
                <CommentIcon />
                {c().comment_count}
              </span>
            </Show>
          </div>
        </article>
      )}
    </Show>
  );
}

export function MilestoneBadge(p: { name: string }): JSX.Element {
  const name = () => redactText(p.name);
  return (
    <span class="label milestone-badge" data-testid="milestone-badge" title={`Milestone: ${name()}`}>
      {MilestoneIcon()}
      <span class="label-text">{name()}</span>
    </span>
  );
}

/** The paperclip of a card's attachment count (and of the panel's attach controls). */
/** A task's done sub-tasks, or undefined when the daemon does not count open ones (never read as 0). */
const done = (card: ItemCard): number | undefined => (card.open_child_count === undefined ? undefined : (card.child_count ?? 0) - card.open_child_count);

export const PaperclipIcon = (): JSX.Element => (
  <svg viewBox="0 0 16 16" aria-hidden="true">
    <path d="M13 7.5 8 12.5a3 3 0 0 1-4.24-4.24l5.3-5.3a2 2 0 0 1 2.83 2.83L6.6 11.1a1 1 0 0 1-1.42-1.42L10 4.9" />
  </svg>
);
