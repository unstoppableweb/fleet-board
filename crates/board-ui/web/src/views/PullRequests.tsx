// Pull-request references in the UI: chips (cards and the detail panel) and
// the navigation feature check. The panel's add/remove section is
// `PullRequestsSection.tsx` (with the item panel) and the Find PR menu
// `FindPrMenu.tsx` (loaded when it opens). A chip links only through
// `pullRequestUrl` of the parsed canonical reference; a string that does not
// parse is shown as text, never a link.
import { For, Show, type JSX } from "solid-js";
import type { Manifest } from "../api/types";
import { compactRefs, parsePullRequest, pullRequestUrl } from "../pullRequests";
import { redactText } from "../safeLinks";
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
