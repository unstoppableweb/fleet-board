import { createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { errorCode } from "../api/client";
import { countEdits, registerDraft } from "../navGuard";
import type { ItemController } from "../store/itemController";
import { redactText } from "../safeLinks";
import { PrChip } from "./PullRequests";
import { addForm, ColumnRow, SectionAdd, SectionHeading } from "./addForm";
import { Button } from "../ui/Button";
import { onItemAction, restoreItemFocus, type ItemActionRequest } from "./itemActions";
import { navIcon } from "../ui/icons";

import { capped, GUTTER_LIST_CAP } from "./capped";

const PullRequestIcon = () => navIcon("M4 6v4m8 0V6L8 2m0 4V2h4M3 4a1 1 0 1 0 2 0 1 1 0 1 0-2 0m0 8a1 1 0 1 0 2 0 1 1 0 1 0-2 0m8 0a1 1 0 1 0 2 0 1 1 0 1 0-2 0");

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;

/**
 * The panel's "Pull requests" section (tasks only): plain links with a remove button, and,
 * behind "Add PR" (`addForm`), an input that takes either form, sent as
 * typed. The daemon canonicalizes and validates; its `invalid_request`
 * message shows inline. Writes follow the
 * panel's rules (`write`, disabled while a reload is pending).
 */
export function PullRequestsSection(p: { controller: ItemController; track: () => void; write: Write; frozen: () => boolean; readOnly: () => boolean; action: ItemActionRequest }): JSX.Element {
  const [busy, setBusy] = createSignal(false);
  const [input, setInput] = createSignal("");
  // A pull request typed and not added asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a pull request", () => input().trim() !== ""));
  const [invalid, setInvalid] = createSignal<string | null>(null);
  const adder = addForm();
  onItemAction(p.action, "prs", p.frozen, adder.openPolitely);
  const frozen = p.frozen;
  const refs = (): readonly string[] => {
    p.track();
    return p.controller.store.card?.pull_requests ?? [];
  };
  let addButton: HTMLButtonElement | undefined;
  const rows = capped(refs);
  const add = (e: SubmitEvent): void => {
    e.preventDefault();
    const value = input().trim();
    if (value === "" || busy() || frozen()) return;
    setInvalid(null);
    let refused: string | null = null;
    void p
      .write("add the pull request", setBusy, async () => {
        try {
          await p.controller.addPullRequest(value);
        } catch (error) {
          if (errorCode(error) !== "invalid_request") throw error;
          refused = error instanceof Error ? error.message : "invalid pull request reference";
        }
      })
      .then((ok) => {
        if (!ok) return;
        if (refused !== null) setInvalid(refused);
        else setInput("");
      });
  };
  const remove = (ref: string): void => {
    setInvalid(null);
    void p.write("remove the pull request", setBusy, () => p.controller.removePullRequest(ref)).then(() => restoreItemFocus(addButton));
  };
  return (
    <section class="item-section pr-section" data-single={refs().length === 1 && !adder.open() || undefined} aria-labelledby="item-prs-head" data-testid="pr-section" hidden={refs().length === 0 && !adder.open() && input().trim() === ""}>
      <SectionHeading id="item-prs-head" action={
        <Show when={!frozen() && (refs().length || adder.open())}>
          <SectionAdd label="Add pull request" testid="pr-open" adder={adder} button={(el) => (addButton = el)} />
        </Show>
      }>
        Pull requests <span class="muted" classList={{ "sr-only": refs().length <= GUTTER_LIST_CAP }} data-testid="pr-count">{refs().length}</span>
      </SectionHeading>
      <Show when={refs().length > 0}>
        <ul class="column-list" data-testid="item-prs">
          <For each={rows.shown()}>
            {(ref) => (
              <ColumnRow class="pr-entry" testid="pr-entry" data={{ pullRequest: redactText(ref) }}
                disabled={busy() || frozen()} readOnly={p.readOnly()}
                remove={{ label: redactText(`Remove pull request ${ref}`), testid: "pr-remove", click: () => remove(ref) }}>
                <PullRequestIcon />
                <PrChip value={ref} />
              </ColumnRow>
            )}
          </For>
        </ul>
      </Show>
      {rows.more()}
      {/* A typed reference is a draft (the guard asks before it is dropped): it stays in view while it holds text. */}
      <Show when={adder.open() || input().trim() !== ""}>
        <form
          ref={(el) => {
            // Edits count for the draft guard (`navGuard.ts`); the toggle finds the input.
            countEdits(el);
            adder.form(el);
          }}
          class="link-form pr-form" hidden={p.readOnly()}
          data-testid="pr-form"
          data-draft
          onSubmit={add}
          onKeyDown={(e) => adder.onKeyDown(e)}
        >
          <input
            type="text"
            aria-label="Pull request (owner/repo#123 or GitHub URL)"
            placeholder="owner/repo#123 or a PR URL"
            data-testid="pr-input"
            maxLength={2048}
            aria-invalid={invalid() !== null}
            value={input()}
            onInput={(e) => {
              setInput(e.currentTarget.value);
              setInvalid(null);
            }}
          />
          <Button size="sm" type="submit" testid="pr-add" disabled={busy() || frozen() || input().trim() === ""}>
            {busy() ? "Saving…" : "Add"}
          </Button>
        </form>
      </Show>
      <Show when={invalid()}>
        {(message) => (
          <p class="notice error pr-invalid" role="alert" data-testid="pr-invalid">
            {message()}
          </p>
        )}
      </Show>
    </section>
  );
}

