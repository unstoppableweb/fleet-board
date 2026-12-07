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

const ARIA = ["role", "aria-autocomplete", "aria-controls", "aria-expanded", "aria-activedescendant"] as const;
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
  const optionId = (index: number): string => `${listId}-${index}`;

  field.setAttribute("role", "combobox");
  field.setAttribute("aria-autocomplete", "list");
  field.setAttribute("aria-controls", listId);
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
  // The waiting key takes the first row of the final ranking once the member read has ended.
  createEffect(
    on(members.settled, (ended) => {
      if (!ended || !waiting) return;
      waiting = false;
      pick(suggestions()[selected()]);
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
        setActiveId(suggestions()[(selected() + 1) % count]?.id ?? null);
        break;
      case "ArrowUp":
        setActiveId(suggestions()[(selected() + count - 1) % count]?.id ?? null);
        break;
      case "Enter":
      case "Tab":
        // Before the member ranking is final the first row is not settled: the key waits for it, unless the user moved to a row.
        if (!members.settled() && activeId() === null) waiting = true;
        else pick(suggestions()[selected()]);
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
  const onKeyUp = (e: Event): void => {
    if (CARET_KEYS.has((e as KeyboardEvent).key)) update();
  };
  field.addEventListener("input", update);
  field.addEventListener("keydown", onKeyDown);
  field.addEventListener("keyup", onKeyUp);
  field.addEventListener("click", update);
  field.addEventListener("blur", close);
  onCleanup(() => {
    field.removeEventListener("input", update);
    field.removeEventListener("keydown", onKeyDown);
    field.removeEventListener("keyup", onKeyUp);
    field.removeEventListener("click", update);
    field.removeEventListener("blur", close);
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
                pick(agent);
              }}
              onMouseEnter={() => setActiveId(agent.id)}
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
