// Pull-request references in the UI: chips (cards and the detail panel) and
// the header's "Find PR" toggle. The panel's add/remove section is
// `PullRequestsSection.tsx` (with the item panel) and the Find PR menu
// `FindPrMenu.tsx` (loaded when it opens). A chip links only through
// `pullRequestUrl` of the parsed canonical reference; a string that does not
// parse is shown as text, never a link.
import { createEffect, createSignal, For, Show, type JSX } from "solid-js";
import type { Manifest, Rpc } from "../api/types";
import { compactRefs, parsePullRequest, pullRequestUrl } from "../pullRequests";
import { redactText } from "../safeLinks";
import { dismissOutside } from "../ui/dismiss";
import { SearchIcon } from "../ui/icons";
import { lazyPanel } from "./lazy";
import type { FindState } from "./FindPrMenu";

/** The manifest feature behind PR references, `list_items`' PR filters and `find_items`. */
export const PR_FEATURE = "task.pull_requests";

export function hasPullRequests(manifest: Manifest | null): boolean {
  return manifest?.features.includes(PR_FEATURE) ?? false;
}

/**
 * One reference: a link to its pull request on GitHub (new tab), or text when
 * it does not parse. The text sits in a left-to-right `bdi`, so a chip styled
 * to truncate from the start (cards) keeps the `repo#number` end visible.
 */
export function PrChip(props: { value: string }): JSX.Element {
  // A reference that holds a sign-in token is text, redacted, never a link:
  // its URL would carry the token (PR #106 gate).
  const parsed = () => {
    const ref = parsePullRequest(props.value);
    return ref !== null && redactText(ref.canonical) === ref.canonical ? ref : null;
  };
  return (
    <Show
      when={parsed()}
      fallback={
        <span class="pr-chip" data-testid="pr-chip" data-pr={redactText(props.value)}>
          {redactText(props.value)}
        </span>
      }
    >
      {(ref) => (
        <a
          class="pr-chip"
          href={pullRequestUrl(ref())}
          target="_blank"
          rel="noopener noreferrer nofollow"
          draggable={false}
          data-testid="pr-chip"
          data-pr={ref().canonical}
          title={`Pull request ${ref().canonical}`}
        >
          <bdi dir="ltr">{ref().canonical}</bdi>
        </a>
      )}
    </Show>
  );
}

/** References a card shows in full; the rest are "+N" (the card's top row is narrow and fixed-height). */
export const CARD_PRS = 1;

/** A card's references, compact: the first one and "+N". */
export function CardPrs(props: { refs: readonly string[] | undefined }): JSX.Element {
  const compact = () => compactRefs(props.refs, CARD_PRS);
  return (
    <Show when={compact().shown.length > 0}>
      <span class="card-prs" data-testid="card-prs" data-count={props.refs?.length ?? 0}>
        <For each={compact().shown}>{(ref) => <PrChip value={ref} />}</For>
        <Show when={compact().more > 0}>
          <span class="pr-chip pr-more" data-testid="pr-more" title={redactText((props.refs ?? []).slice(CARD_PRS).join(", "))}>
            +{compact().more}
          </span>
        </Show>
      </span>
    </Show>
  );
}

/** What the Find PR menu holds while closed: the text and the last answer, so it reopens as it was. */
/** What the Find PR menu holds while closed: the text and the last answer, so it reopens as it was. */
export interface FindMemory {
  query: string;
  state: FindState;
}

/** The menu (`FindPrMenu.tsx`), loaded the first time it opens. */
const FindPrMenu = lazyPanel(() => import("./FindPrMenu").then((m) => m.FindPrMenu), "Find PR");

/**
 * The header's "Find PR": a toggle and its menu, which searches every board
 * by a pull-request reference or `owner/repo` (`FindPrMenu.tsx`).
 */
export function FindPr(props: { rpc: Rpc; onUnauthorized: () => void }): JSX.Element {
  const [open, setOpen] = createSignal(false);
  const memory: FindMemory = { query: "", state: { phase: "idle" } };
  let root: HTMLDivElement | undefined;
  createEffect(() => {
    if (open()) dismissOutside(root, () => setOpen(false));
  });
  return (
    <div
      class="settings find-pr"
      ref={root}
      // Esc closes the menu from anywhere in it, the toggle included: while the
      // menu's chunk loads, focus is still on the toggle.
      onKeyDown={(e) => {
        if (e.key === "Escape" && open()) {
          e.preventDefault();
          e.stopPropagation();
          setOpen(false);
        }
      }}
    >
      <button
        type="button"
        class="tool"
        data-testid="find-pr-toggle"
        title="Find PR"
        aria-expanded={open()}
        aria-controls="find-pr"
        onClick={() => setOpen(!open())}
      >
        <span class="topbar-icon" aria-hidden="true">
          <SearchIcon />
        </span>
        <span class="topbar-label">Find PR</span>
      </button>
      <Show when={open()}>
        <div
          class="settings-menu find-pr-menu"
          id="find-pr"
          role="dialog"
          aria-label="Find tasks by pull request"
          data-testid="find-pr"
        >
          <FindPrMenu rpc={props.rpc} onUnauthorized={props.onUnauthorized} close={() => setOpen(false)} memory={memory} />
        </div>
      </Show>
    </div>
  );
}
