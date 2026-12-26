import { createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { type Link, LINK_KINDS } from "../api/types";
import { countEdits, registerDraft } from "../navGuard";
import { accessLink, redactText, safeHref, shownTarget, UNLINKED_TITLE } from "../safeLinks";
import type { ItemController } from "../store/itemController";
import { Button } from "../ui/Button";
import { onItemAction, restoreItemFocus, type ItemActionRequest } from "./itemActions";
import { addForm, ColumnRow, SectionAdd, SectionHeading } from "./addForm";
import { LinkIcon } from "../ui/icons";

import { capped } from "./capped";

export { PullRequestsSection } from "./PullRequestsSection";

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

export default function ItemLinks(p: { controller: ItemController; track: () => void; write: Write; frozen: () => boolean; readOnly: () => boolean; action: ItemActionRequest }): JSX.Element {
  const store = p.controller.store;
  const frozen = p.frozen;
  const [busy, setBusy] = createSignal(false);
  const adder = addForm();
  const adding = adder.open;
  onItemAction(p.action, "links", frozen, adder.openPolitely);
  const [kind, setKind] = createSignal<string>("url");
  const [target, setTarget] = createSignal("");
  const [title, setTitle] = createSignal("");
  // An open link form with a target or a title typed asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a link", () => adding() && (target().trim() !== "" || title().trim() !== "")));
  const links = (): readonly Link[] => {
    p.track();
    return store.links;
  };
  const rows = capped(links, undefined, (link) => `${link.kind}:${link.target}`);
  let addButton: HTMLButtonElement | undefined;
  const add = (e: SubmitEvent): void => {
    e.preventDefault();
    const value = target().trim();
    if (value === "" || busy() || frozen()) return;
    const name = title().trim();
    const link: Link = { kind: kind() as Link["kind"], target: value, ...(name ? { title: name } : {}) };
    void p.write("add the link", setBusy, () => p.controller.addLink(link)).then((ok) => {
      if (!ok) return;
      setTarget("");
      setTitle("");
      adder.close();
    });
  };
  const remove = (link: Link): void => {
    void p.write("remove the link", setBusy, () => p.controller.removeLink(link)).then(() => restoreItemFocus(addButton));
  };
  return (
    <section class="item-section" aria-labelledby="item-links-head" hidden={links().length === 0 && !adding()}>
      <SectionHeading id="item-links-head" action={
        <Show when={!frozen() && links().length > 0}>
          <SectionAdd label="Add link" testid="link-add" adder={adder} button={(el) => (addButton = el)} />
        </Show>
      }>Links</SectionHeading>
      <Show when={links().length > 0}>
        <ul ref={rows.bind} class="column-list item-links" data-testid="item-links">
          <For each={rows.shown()}>
            {(link) => {
              // An access link to this daemon, or any target holding a board-format
              // token: its title or redacted target, marked, never a link, so the token
              // isn't in an href either (PR #90 review run 4).
              const unlinked = () => accessLink(link.target) || shownTarget(link.target) !== link.target.trim();
              const text = () => link.title ? redactText(link.title) : shownTarget(link.target);
              return (
                <ColumnRow testid="item-link" data={{ kind: link.kind }} disabled={busy() || frozen()}
                  readOnly={p.readOnly()} remove={{ label: `Remove ${link.kind} link ${text()}`, testid: "link-remove", click: () => remove(link) }}>
                  <LinkIcon />
                  <span class="muted">{link.kind}</span>
                  <Show when={unlinked() ? null : safeHref(link.target)} fallback={
                    <span class="column-text link-text" classList={{ unlinked: unlinked() }} title={unlinked() ? UNLINKED_TITLE : undefined} data-testid="link-text">
                      {text()}
                    </span>
                  }>
                    {(url) => <a href={url()} rel="noopener noreferrer nofollow" target="_blank" class="column-text" title={`${text()} (${link.kind})`} data-testid="link-anchor">{text()}</a>}
                  </Show>
                </ColumnRow>
              );
            }}
          </For>
        </ul>
        {rows.more()}
      </Show>
      <Show when={adding()}>
        <form ref={(el) => { countEdits(el); adder.form(el); }} class="link-form" hidden={p.readOnly()} data-testid="link-form" data-draft onSubmit={add} onKeyDown={(e) => adder.onKeyDown(e)}>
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
          <Button variant="secondary" size="sm" onClick={() => adder.close()}>
            Cancel
          </Button>
        </form>
      </Show>
    </section>
  );
}
