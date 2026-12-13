// The task page's header: breadcrumbs, the copy
// actions and previous / next within the view the page was opened from. It
// rides in the item panel's lazy chunk; the page and the peek share every
// section below it (ItemPanel.tsx), only the layout differs.
import { createEffect, createMemo, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import type { ItemKind } from "../api/types";
import type { Openable, PageWalk } from "./itemOpener";
import { itemHash, parseRoute } from "../route";
import { panelItemRefs } from "../relations";
import { redactText } from "../safeLinks";
import { registerShortcut } from "../ui/shortcuts";
import { IconButton } from "../ui/Button";
import { BranchIcon, ChevronDownIcon, ChevronUpIcon, CloseIcon, HashIcon, LinkIcon } from "../ui/icons";
import "../styles/task-page.css";
import { writeClipboard } from "../egress";

/** The page's place in the view it came from: "3 / 89", and the items either side. */
export interface PageSiblings {
  /** 1-based, or null when the open item only anchors navigation. */
  index: number | null;
  total: number;
  /** Opens the previous or next task of the view as a page; null at either end. */
  prev: (() => void) | null;
  next: (() => void) | null;
}

/** The page's place in the view it came from (its shown cards, in order), or null when not in it. */
export function pageSiblings(walk: PageWalk): Accessor<PageSiblings | null> {
  return createMemo(() => {
    const key = walk.key();
    if (key === null) return null;
    const rows: Openable[] = [];
    let at = -1;
    for (const id of walk.order()) {
      const item = walk.card(id);
      if (item === undefined) continue;
      if (item.key === key) at = rows.length;
      rows.push(item);
    }
    if (at < 0) return null;
    const to = (item: Openable | undefined): (() => void) | null => (item === undefined ? null : () => walk.open(item));
    return { index: walk.anchorOnly?.() ? null : at + 1, total: rows.length, prev: to(rows[at - 1]), next: to(rows[at + 1]) };
  });
}

/** Longest branch name the copy offers (git allows far more; Linear's are about this). */
const BRANCH_MAX = 60;

/**
 * A git branch name for a task: `<slug>-<n>-<title-slug>`, lower-case ASCII
 * letters, digits and single hyphens, capped at a word boundary. Accents fold
 * to their letters (`café` → `cafe`); other scripts drop out, leaving the
 * ref alone.
 */
export function branchName(slug: string, number: number, title: string): string {
  const clean = (text: string): string =>
    text
      .normalize("NFKD")
      .replace(/[̀-ͯ]/g, "")
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "");
  const head = [clean(slug) || "item", String(number)].join("-");
  let tail = clean(title);
  const room = BRANCH_MAX - head.length - 1;
  if (room <= 0) return head;
  if (tail.length > room) {
    const cut = tail.slice(0, room + 1);
    const at = cut.lastIndexOf("-");
    tail = at > 0 ? cut.slice(0, at) : tail.slice(0, room);
  }
  return tail === "" ? head : `${head}-${tail}`;
}

/**
 * The address of an item page to share: the app's own origin and path with
 * the item's hash, and nothing else. A sign-in token never rides along: it
 * lives only in a token link's fragment, which is replaced here.
 */
export function pageLink(hash: string): string {
  return `${location.origin}${location.pathname}${hash}`;
}

export interface PageHeaderProps {
  /** The board's slug (the first crumb). */
  slug: string;
  addressBoard?: string;
  /** The board view's address (the first crumb's link). */
  boardHref: string;
  /** The task's parent, else its project, as a crumb: its text and optional address. */
  middle?: { text: string; href?: string | undefined } | undefined;
  blocked: boolean;
  title: string;
  kind: ItemKind;
  number: number;
  siblings: PageSiblings | null;
  close: () => void;
  /** Says what was copied (or that copying failed). */
  notify: (text: string, ok: boolean) => void;
  /** Extra header tools (Move to board…). */
  children?: JSX.Element;
}

/** Writes `text` to the clipboard; false when the browser refuses. */
async function copy(text: string): Promise<boolean> {
  try {
    await writeClipboard(text);
    return true;
  } catch {
    return false;
  }
}

export function PageHeader(props: PageHeaderProps): JSX.Element {
  const refs = createMemo(() => panelItemRefs(props.slug, props.number, props.addressBoard));
  const copyRef = (): void => void copy(refs().address).then((ok) => props.notify(ok ? `Copied ${refs().label}` : "Could not copy the ID", ok));
  const copyBranch = (): void => {
    // The title is agent-written: a token in it never reaches the clipboard, even in part.
    const name = branchName(props.slug, props.number, redactText(props.title));
    void copy(name).then((ok) => props.notify(ok ? `Copied branch ${name}` : "Could not copy the branch name", ok));
  };
  const copyLink = (): void => {
    const hash = itemHash(props.addressBoard ?? props.slug, props.kind, props.number, parseRoute(location.hash)?.tab);
    void copy(pageLink(hash)).then((ok) => props.notify(ok ? "Copied the link" : "Could not copy the link", ok));
  };
  const step = (to: (() => void) | null | undefined): void => to?.();
  // Linear's keys: ⌘. copies the ID, ⌘⇧. the branch, ⌘⇧, the link. A shifted
  // `.` arrives as `>` on most layouts (`,` as `<`), so the shifted spellings
  // are registered too, and the unshifted chord checks Shift itself.
  createEffect(() => {
    if (props.blocked) return;
    const offs = [
      registerShortcut({ id: "page.copy-ref", key: "Mod+.", scope: "panel", label: "Copy ID", run: (e) => (e.shiftKey ? copyBranch() : copyRef()) }),
      registerShortcut({ id: "page.copy-branch", key: "Mod+>", scope: "panel", label: "Copy branch name", run: copyBranch }),
      registerShortcut({ id: "page.copy-link", key: "Mod+<", scope: "panel", label: "Copy link", run: copyLink }),
      registerShortcut({ id: "page.next", key: "j", scope: "panel", label: "Next task", run: () => step(props.siblings?.next) }),
      registerShortcut({ id: "page.prev", key: "k", scope: "panel", label: "Previous task", run: () => step(props.siblings?.prev) }),
    ];
    onCleanup(() => offs.forEach((off) => off()));
  });
  return (
    <header class="panel-head page-head" data-testid="page-head">
      <nav class="page-crumbs" aria-label="Breadcrumbs">
        <a href={props.boardHref} data-testid="page-crumb-board">
          {props.slug}
        </a>
        <Show when={props.middle}>
          {(middle) => (
            <>
              <span class="page-crumb-sep" aria-hidden="true">
                ›
              </span>
              <Show
                when={middle().href}
                fallback={
                  <span class="page-crumb-middle" data-testid="page-crumb-middle">
                    {redactText(middle().text)}
                  </span>
                }
              >
                {(href) => (
                  <a href={href()} class="page-crumb-middle" data-testid="page-crumb-middle">
                    {redactText(middle().text)}
                  </a>
                )}
              </Show>
            </>
          )}
        </Show>
        <span class="page-crumb-sep" aria-hidden="true">
          ›
        </span>
        <span class="item-ref" data-testid="item-ref" aria-current="page">
          {refs().label}
        </span>
      </nav>
      <span class="spacer" />
      <Show when={!props.blocked}>
        <div class="page-copy" role="group" aria-label="Copy">
          <IconButton size="sm" label="Copy ID" shortcut="Mod+." icon={HashIcon} testid="page-copy-ref" onClick={copyRef} />
          <IconButton size="sm" label="Copy branch name" shortcut="Mod+Shift+." icon={BranchIcon} testid="page-copy-branch" onClick={copyBranch} />
          <IconButton size="sm" label="Copy link" shortcut="Mod+Shift+," icon={LinkIcon} testid="page-copy-link" onClick={copyLink} />
        </div>
      </Show>
      {props.children}
      <Show when={props.siblings}>
        {(s) => (
          <div class="page-nav" role="group" aria-label="Tasks in this view">
            <Show when={s().index !== null}>
              <span class="page-pos muted" data-testid="page-position">
                {s().index} / {s().total}
              </span>
            </Show>
            <IconButton size="sm" label="Previous task" shortcut="k" icon={ChevronUpIcon} testid="page-prev" disabled={s().prev === null} onClick={() => step(s().prev)} />
            <IconButton size="sm" label="Next task" shortcut="j" icon={ChevronDownIcon} testid="page-next" disabled={s().next === null} onClick={() => step(s().next)} />
          </div>
        )}
      </Show>
      <IconButton size="sm" label="Close task page" shortcut="Escape" icon={CloseIcon} testid="item-close" onClick={() => props.close()} />
    </header>
  );
}
