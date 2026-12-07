// The `@` autocomplete's list (phase 15), loaded lazily by `MentionField` on
// the first `@` (docs/agents/web.md, "Bundle budget"): typing `@` and a
// prefix lists agents, board members first, then other agents and humans
// (`suggestAgents`); arrow keys move, Enter or Tab picks, Escape closes the
// list (and only the list); the field gets `@name `. Agent-written names are
// rendered as text. Once loaded it listens to the field itself and makes it
// a combobox (`aria-expanded`, `aria-activedescendant`); a key it takes stops
// there, so the field's own handlers (Enter saves a title, Escape closes the
// panel) never see it. Until it loads the field is a plain input.
import { createEffect, createMemo, createSignal, For, on, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import type { Agent } from "../api/types";
import { highlightedIndex, insertMention, listMemberIds, mentionQuery, suggestAgents, type MentionQuery } from "../mentionSuggest";
import type { MentionDirectory, MentionMenuHost } from "./MentionField";
import { redactText } from "../safeLinks";
import { DeliveryMark } from "./DeliveryMark";

let lists = 0;

/** Each directory's member ids (one panel's board), read once when its list is first used; `settled` once that read has ended. */
const memberLists = new WeakMap<MentionDirectory, { ids: Accessor<ReadonlySet<string>>; settled: Accessor<boolean>; want: () => void }>();

function membersOf(directory: MentionDirectory): { ids: Accessor<ReadonlySet<string>>; settled: Accessor<boolean>; want: () => void } {
  let entry = memberLists.get(directory);
  if (entry === undefined) {
    const [ids, setIds] = createSignal<ReadonlySet<string>>(new Set());
    const [settled, setSettled] = createSignal(false);
    let asked = false;
    entry = {
      ids,
      settled,
      want: () => {
        if (asked) return;
        asked = true;
        // Without the list, suggestions are just not ranked by membership.
        listMemberIds(directory.rpc, directory.boardId).then(
          (read) => {
            setIds(read);
            setSettled(true);
          },
          () => setSettled(true),
        );
      },
    };
    memberLists.set(directory, entry);
  }
  return entry;
}

const ARIA = ["role", "aria-autocomplete", "aria-controls", "aria-expanded", "aria-activedescendant", "data-members"] as const;
const CARET_KEYS: ReadonlySet<string> = new Set(["ArrowLeft", "ArrowRight", "Home", "End"]);

export function MentionMenu(host: MentionMenuHost): JSX.Element {
  const field = host.field;
  const listId = `mention-list-${(lists += 1)}`;
  const members = membersOf(host.directory);
  const [query, setQuery] = createSignal<MentionQuery | null>(null);
  /** The agent the user moved to (arrow keys, the pointer); null: the first row. */
  const [activeId, setActiveId] = createSignal<string | null>(null);
  /** An Enter or Tab pressed before the member ranking was final: it picks once the read has ended. */
  let waiting = false;
  /** Goes up on every change of the selection in the field, even one that puts the caret back where it was. */
  let selection = 0;
  /** The selection counter when the waiting key was queued. */
  let queuedAt = 0;
  /** Typing was the last thing to move the caret: the next selection event is its own, not a change of the user's. */
  let typed = false;
  const suggestions = createMemo((): Agent[] => {
    const q = query();
    if (q === null) return [];
    // A handle shaped like a sign-in token is not offered here: a pick would
    // write it whole into the plain field's value, and it is another
    // member's text (PR #106 gate). The comment box mentions it as a chip.
    return suggestAgents(host.directory.agents() ?? [], members.ids(), q.prefix).filter((agent) => redactText(`@${agent.name}`) === `@${agent.name}`);
  });
  const open = (): boolean => suggestions().length > 0;
  const selected = (): number => highlightedIndex(suggestions(), activeId());
  /** The agent the user moved to, while it is still listed: one that left the list is no choice. */
  const chosen = (): string | null => {
    const id = activeId();
    return id !== null && suggestions().some((agent) => agent.id === id) ? id : null;
  };
  const optionId = (index: number): string => `${listId}-${index}`;

  field.setAttribute("role", "combobox");
  field.setAttribute("aria-autocomplete", "list");
  field.setAttribute("aria-controls", listId);
  // The state of the member read, as the editor has applied it: "ranked" once the read has ended.
  createEffect(() => field.setAttribute("data-members", members.settled() ? "ranked" : "pending"));
  createEffect(() => {
    field.setAttribute("aria-expanded", open() ? "true" : "false");
    if (open()) field.setAttribute("aria-activedescendant", optionId(selected()));
    else field.removeAttribute("aria-activedescendant");
  });

  /** Re-reads the `@prefix` before the caret (after typing, a click or a caret move). */
  const update = (): void => {
    const caret = field.selectionStart ?? field.value.length;
    const q = field.selectionEnd === caret ? mentionQuery(field.value, caret) : null;
    if (q !== null) members.want();
    const before = query();
    setQuery(q);
    if (q === null || before === null || before.start !== q.start) setActiveId(null);
    // A waiting key belongs to the text it was pressed on; a re-read that finds the same text keeps it.
    if (q === null || before === null || before.start !== q.start || before.prefix !== q.prefix) waiting = false;
  };
  const close = (): void => {
    waiting = false;
    setQuery(null);
  };
  const pick = (agent: Agent | undefined): void => {
    const q = query();
    if (agent === undefined || q === null) return;
    const next = insertMention(field.value, q, field.selectionStart ?? field.value.length, agent.name);
    field.value = next.value;
    field.setSelectionRange(next.caret, next.caret);
    setQuery(null);
    // The caller's `onInput` takes the new value, as after typing.
    field.dispatchEvent(new Event("input", { bubbles: true }));
    field.focus();
  };
  /** Reads the text and the selection again before a pick: false when the query the list was opened for is gone (Select All, a caret move the list did not see). */
  const unchanged = (): boolean => {
    const before = query();
    update();
    const now = query();
    return before !== null && now !== null && now.start === before.start;
  };
  // The waiting key takes the first row of the settled ranking once the member read has ended, if nothing changed since.
  createEffect(
    on(members.settled, (ended) => {
      if (!ended || !waiting) return;
      // The selection changed since the key (even back to the same place): the key is dropped; else the text is read again.
      if (selection !== queuedAt) waiting = false;
      else update();
      if (!waiting) return;
      waiting = false;
      pick(suggestions()[0]);
    }),
  );
  /** Takes the keys an open list handles; any other key is left to the field. */
  // (`Event`: the field is a textarea or an input, whose listener types differ.)
  const onKeyDown = (event: Event): void => {
    const e = event as KeyboardEvent;
    if (!open() || e.isComposing) return;
    const count = suggestions().length;
    switch (e.key) {
      case "ArrowDown":
        waiting = false;
        setActiveId(suggestions()[(selected() + 1) % count]?.id ?? null);
        break;
      case "ArrowUp":
        waiting = false;
        setActiveId(suggestions()[(selected() + count - 1) % count]?.id ?? null);
        break;
      case "Enter":
      case "Tab":
        // A selection made since (Select All) leaves no query: the key then does its normal job.
        if (!unchanged()) return;
        // Before the member ranking is final the first row is not settled: the key waits for it, unless the user moved to a row.
        if (!members.settled() && chosen() === null) {
          waiting = true;
          queuedAt = selection;
        } else pick(suggestions()[selected()]);
        break;
      case "Escape":
        // Closes the list only: not the editor, not the panel.
        waiting = false;
        setQuery(null);
        break;
      default:
        return;
    }
    e.preventDefault();
    e.stopPropagation();
  };
  /** A change of the selection or a click: a key waiting for the member read is dropped, and the text is read again. */
  const touch = (): void => {
    selection += 1;
    update();
  };
  const onKeyUp = (e: Event): void => {
    if (CARET_KEYS.has((e as KeyboardEvent).key)) touch();
  };
  const onSelection = (): void => {
    if (document.activeElement !== field) return;
    if (typed) typed = false;
    else selection += 1;
  };
  const onInput = (): void => {
    typed = true;
    update();
  };
  field.addEventListener("input", onInput);
  field.addEventListener("keydown", onKeyDown);
  field.addEventListener("keyup", onKeyUp);
  field.addEventListener("click", touch);
  field.addEventListener("select", onSelection);
  field.addEventListener("blur", close);
  document.addEventListener("selectionchange", onSelection);
  onCleanup(() => {
    field.removeEventListener("input", onInput);
    field.removeEventListener("keydown", onKeyDown);
    field.removeEventListener("keyup", onKeyUp);
    field.removeEventListener("click", touch);
    field.removeEventListener("select", onSelection);
    field.removeEventListener("blur", close);
    document.removeEventListener("selectionchange", onSelection);
    for (const name of ARIA) field.removeAttribute(name);
  });
  // The `@` that loaded this module was typed before it arrived.
  update();

  return (
    <Show when={open()}>
      <ul class="mention-list" id={listId} role="listbox" aria-label="Mention an agent" data-testid="mention-list">
        <For each={suggestions()}>
          {(agent, index) => (
            <li
              id={optionId(index())}
              class="mention-option"
              role="option"
              aria-selected={index() === selected()}
              data-testid="mention-option"
              // The agent's id, never its handle (a token-shaped one would show a token).
              data-agent={agent.id}
              data-member={members.ids().has(agent.id) ? "true" : "false"}
              // Before the field's blur: picking keeps the focus in the field.
              onMouseDown={(e) => {
                e.preventDefault();
                // The text and the selection are read again: a press after Select All inserts nothing.
                if (unchanged()) pick(agent);
              }}
              // A real pointer move chooses a row; a pointer that rests where the list opens does not.
              onMouseMove={() => {
                waiting = false;
                setActiveId(agent.id);
              }}
            >
              <strong class="mention-option-name">{redactText(`@${agent.name}`)}</strong>
              <Show when={agent.display_name && agent.display_name !== agent.name}>
                <span class="mention-option-display">{redactText(agent.display_name ?? "")}</span>
              </Show>
              <Show when={agent.kind === "human"}>
                <span class="mention-option-kind">human</span>
              </Show>
              {/* The presence badge (phase 14), from `directory.presence`. */}
              {host.directory.presence?.(agent)}
              {/* The push-reach mark, from the `list_agents` row, in a fixed slot. */}
              <span class="delivery-slot">
                <DeliveryMark delivery={agent.delivery} />
              </span>
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

export default MentionMenu;
