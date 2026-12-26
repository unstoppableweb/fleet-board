// Activity history views shared by the item panel's feed and the board
// activity panel: an entry's rows of parts (status, label, agent and PR
// chips, related-item links, the "description edited" revision). Both
// panels are lazy, so this module is a lazy chunk they share; the on-demand
// description diff (`RevisionDiff.tsx`) loads lazily from here
// (`lazy.tsx`). Every agent-written value is a text node, never HTML, and
// shows no sign-in token (`redactText`); label colors are CSS
// hex only, set through the CSSOM.
import { For, Show, useContext, type Accessor, type JSX } from "solid-js";
import { type Described, type Part } from "../history";
import { itemHash, panelItemHash } from "../route";
import { redactText } from "../safeLinks";
import { formatBytes } from "../store/attachments";
import { HEX } from "./context";
import { Navigation } from "./Navigation";
import { PrChip } from "./PullRequests";
import { lazyPanel } from "./lazy";
import "./panelStyles";

function Sign(props: { sign: "+" | "-" | undefined }): JSX.Element {
  return (
    <Show when={props.sign}>
      {(sign) => (
        <span class="sign" aria-label={sign() === "+" ? "added" : "removed"}>
          {sign() === "+" ? "+" : "−"}
        </span>
      )}
    </Show>
  );
}

export interface PartContext {
  slug: () => string;
  addressBoard?: string | undefined;
  /** This board's id: an item part naming another board links there (phase 16 relations). */
  boardId?: () => string;
  /** Another board's slug, when known (else its id is the link's board). */
  boardSlug?: (board: string) => string | undefined;
  /** Opens (or closes) the diff of a description revision; absent: the revision is text. */
  revision?: (revision: number) => void;
  /** The revision whose diff is open. */
  openRevision?: Accessor<number | null>;
}

export const useBoardLabel = () => useContext(Navigation)?.client.boardLabel ?? ((_id: string | undefined, name: string) => name);
function PartView(props: { part: Part; ctx: PartContext }): JSX.Element {
  const boardLabel = useBoardLabel();
  const part = props.part;
  switch (part.t) {
    case "text":
      return <span class="act-text">{redactText(part.text)}</span>;
    case "status":
      return (
        <span class="status-chip" data-testid="status-chip" data-category={part.category}>
          {redactText(part.name)}
        </span>
      );
    case "label": {
      const colored = part.color !== undefined && HEX.test(part.color);
      return (
        <span class="label act-label" classList={{ colored }} data-testid="label-chip" data-sign={part.sign} data-label={redactText(part.name)} style={colored ? { "--label": part.color as string } : {}}>
          <Sign sign={part.sign} />
          <span class="label-text">{redactText(part.name)}</span>
        </span>
      );
    }
    case "agent":
      return (
        <span class="agent-chip" data-testid="agent-chip" data-sign={part.sign}>
          <Sign sign={part.sign} />
          {redactText(`@${part.name}`)}
        </span>
      );
    case "pr":
      return (
        <span class="act-pr" data-sign={part.sign}>
          <Sign sign={part.sign} />
          <PrChip value={part.ref} />
        </span>
      );
    case "file":
      return (
        <span class="file-chip" data-testid="file-chip" title={redactText(part.size === undefined ? part.name : `${part.name} (${formatBytes(part.size)})`)}>
          {redactText(part.name)}
        </span>
      );
    case "item": {
      const board = part.board;
      // Every item part names its board (`describeEvent`: a snapshot's own, else its event's), so one on
      // another board than this view's (a cross-board task, or this task's board before it moved) links
      // there by id and is named by its recorded slug, else that board's current one.
      const other = (): string | undefined => (board !== undefined && board !== props.ctx.boardId?.() ? (part.slug ?? props.ctx.boardSlug?.(board) ?? board) : undefined);
      return (
        <a class="act-item" href={board !== undefined && other() !== undefined ? itemHash(board, part.kind, part.number) : panelItemHash(props.ctx, part.kind, part.number)} data-testid="act-item">
          {redactText(`${boardLabel(board, other() ?? "")}#${part.number} ${part.title}`)}
        </a>
      );
    }
    case "ref":
      // A recorded ref (a move's from and to): its slug as it was, linked by the board's id, so an old
      // number on a renamed board still opens the task (the view redirects to its current route).
      return (
        <a class="act-item" href={itemHash(part.board, "task", part.number)} data-testid="act-ref" data-board={part.board} data-number={part.number}>
          {boardLabel(part.board, part.slug ?? part.board)}#{part.number}
        </a>
      );
    case "revision": {
      const open = props.ctx.revision;
      if (open === undefined) return <span class="act-text">(revision {part.revision})</span>;
      return (
        <button
          type="button"
          class="link-button"
          data-testid="revision-toggle"
          data-revision={part.revision}
          aria-expanded={props.ctx.openRevision?.() === part.revision}
          onClick={() => open(part.revision)}
        >
          revision {part.revision}
        </button>
      );
    }
  }
}

/** One row of parts, separated by spaces (so the row's text reads as a sentence). */
export function Row(props: { parts: readonly Part[]; ctx: PartContext }): JSX.Element {
  return (
    <For each={props.parts}>
      {(part, index) => (
        <>
          {index() > 0 ? " " : ""}
          <PartView part={part} ctx={props.ctx} />
        </>
      )}
    </For>
  );
}

/** An entry's rows after its headline (the headline sits on the meta line). */
export function MoreRows(props: { described: Described; ctx: PartContext }): JSX.Element {
  return (
    <For each={props.described.rows.slice(1)}>
      {(row) => (
        <div class="history-sub" data-testid="history-change">
          <Row parts={row} ctx={props.ctx} />
        </div>
      )}
    </For>
  );
}


/** What the revision diff reads and purges (the item controller). */
export interface RevisionSource {
  descriptionRevision(revision: number): Promise<{ text: string; previous: string }>;
  purgeDescriptionRevisions(): Promise<void>;
}

/** The "description edited" diff, loaded the first time one is opened. */
export const RevisionDiff = lazyPanel(() => import("./RevisionDiff").then((m) => m.default), "the revision");
