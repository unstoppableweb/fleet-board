import { createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { type Link, LINK_KINDS } from "../api/types";
import { countEdits, registerDraft } from "../navGuard";
import { accessLink, redactText, safeHref, shownTarget, UNLINKED_TITLE } from "../safeLinks";
import type { ItemController } from "../store/itemController";
import { Button } from "../ui/Button";
import { CloseIcon } from "../ui/icons";

export { PullRequestsSection } from "./PullRequestsSection";

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

function LinkTarget(props: { link: Link }): JSX.Element {
  // An access link to this daemon, or any target holding a board-format
  // token: its title or redacted target, marked, never a link, so the token
  // isn't in an href either (PR #90 review run 4).
  const unlinked = (): boolean => accessLink(props.link.target) || shownTarget(props.link.target) !== props.link.target.trim();
  const href = (): string | null => (unlinked() ? null : safeHref(props.link.target));
  const text = (): string => (props.link.title ? redactText(props.link.title) : shownTarget(props.link.target));
  return (
    <Show
      when={href()}
      fallback={
        <span class="link-text" classList={{ unlinked: unlinked() }} title={unlinked() ? UNLINKED_TITLE : undefined} data-testid="link-text">
          {text()}
        </span>
      }
    >
      {(url) => (
        <a href={url()} rel="noopener noreferrer nofollow" target="_blank" data-testid="link-anchor">
          {text()}
        </a>
      )}
    </Show>
  );
}

export default function ItemLinks(p: { controller: ItemController; track: () => void; write: Write; startAdding?: boolean }): JSX.Element {
  const store = p.controller.store;
  /** A reload's read is in flight: nothing may start a page or a write. */
  const frozen = (): boolean => {
    p.track();
    return p.controller.reloading;
  };
  const [busy, setBusy] = createSignal(false);
  const [adding, setAdding] = createSignal(p.startAdding === true);
  const [kind, setKind] = createSignal<string>("url");
  const [target, setTarget] = createSignal("");
  const [title, setTitle] = createSignal("");
  // An open link form with a target or a title typed asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a link", () => adding() && (target().trim() !== "" || title().trim() !== "")));
  const links = (): readonly Link[] => {
    p.track();
    return store.links;
  };
  const add = (e: SubmitEvent): void => {
    e.preventDefault();
    const value = target().trim();
    if (value === "" || busy()) return;
    const link: Link = { kind: kind() as Link["kind"], target: value, ...(title().trim() ? { title: title().trim() } : {}) };
    void p.write("add the link", setBusy, () => p.controller.addLink(link)).then((ok) => {
      if (!ok) return;
      setTarget("");
      setTitle("");
      setAdding(false);
    });
  };
  return (
    <section class="item-section" aria-labelledby="item-links-head">
      <div class="section-head">
        <h3 id="item-links-head">Links</h3>
        <span class="spacer" />
        <Show when={!adding()}>
          <Button variant="secondary" size="sm" testid="link-add" onClick={() => setAdding(true)}>
            Add link
          </Button>
        </Show>
      </div>
      <Show when={links().length > 0}>
        <ul class="item-links" data-testid="item-links">
          <For each={links()}>
            {(link) => (
              <li data-testid="item-link" data-kind={link.kind}>
                <span class="link-kind">{link.kind}</span>
                <LinkTarget link={link} />
                <span class="spacer" />
                <button
                  type="button"
                  class="chip-x"
                  aria-label={`Remove link ${link.title ? redactText(link.title) : shownTarget(link.target)}`}
                  data-testid="link-remove"
                  disabled={busy() || frozen()}
                  onClick={() => void p.write("remove the link", setBusy, () => p.controller.removeLink(link))}
                >
                  <CloseIcon />
                </button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <Show when={adding()}>
        <form ref={countEdits} class="link-form" data-testid="link-form" onSubmit={add}>
          <select aria-label="Link kind" value={kind()} onChange={(e) => setKind(e.currentTarget.value)}>
            <For each={LINK_KINDS}>{(k) => <option value={k}>{k}</option>}</For>
          </select>
          <input
            type="text"
            aria-label="Link target"
            placeholder="A URL, branch or commit"
            data-testid="link-target"
            maxLength={2048}
            value={target()}
            onInput={(e) => setTarget(e.currentTarget.value)}
          />
          <input type="text" aria-label="Link title" placeholder="Title (optional)" maxLength={300} value={title()} onInput={(e) => setTitle(e.currentTarget.value)} />
          <Button size="sm" type="submit" testid="link-save" disabled={busy() || frozen() || target().trim() === ""}>
            Add
          </Button>
          <Button variant="secondary" size="sm" onClick={() => setAdding(false)}>
            Cancel
          </Button>
        </form>
      </Show>
    </section>
  );
}
