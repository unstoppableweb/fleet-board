// A collapsed run of the activity feed: one summary
// row, "Show 5 events: changed project, priority and labels", that expands in
// place, as in Linear. Open, it lists the events (the panel renders each) and
// offers the net view (`netRows`: an actor's A → B → A within 10 minutes reads
// "no net change"). Open groups and the net view are remembered per viewer
// (local storage, best effort). The grouping is `store/feedGroups.ts`.
import { createEffect, createSignal, For, Show, untrack, type JSX } from "solid-js";
import { netRows, type FeedGroup as Group, type GroupSlot, type NetRow } from "../store/feedGroups";
import type { FeedEntry } from "../store/feed";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";
import { ChevronDownIcon } from "../ui/icons";
import { ChevronRightIcon } from "../ui/panelIcons";
import { uid } from "../ui/ids";
import "../styles/feed-groups.css";

const OPEN_KEY = "fleet-board.feed.open";
const NET_KEY = "fleet-board.feed.net";
/** The most open groups remembered (the oldest are forgotten first). */
const OPEN_CAP = 200;

function readOpen(): string[] {
  try {
    const raw = JSON.parse(localStorage.getItem(OPEN_KEY) ?? "[]") as unknown;
    return Array.isArray(raw) ? raw.filter((key): key is string => typeof key === "string") : [];
  } catch {
    return [];
  }
}

function writeOpen(keys: readonly string[]): void {
  try {
    localStorage.setItem(OPEN_KEY, JSON.stringify(keys.slice(-OPEN_CAP)));
  } catch {
    // Private mode or full storage: the group still opens, only not remembered.
  }
}

const [net, setNet] = createSignal(((): boolean => {
  try {
    return localStorage.getItem(NET_KEY) === "1";
  } catch {
    return false;
  }
})());

/** The remembered keys a group answers to: one per event in it (`<item>:g:<seq>`). */
const memberKeys = (item: string, group: Group): string[] => group.entries.map((entry) => `${item}:g:${entry.seq}`);

export function FeedGroup(p: {
  slot: GroupSlot;
  /** Scopes the remembered open state (groups' keys are seqs of one item). */
  item: string;
  /** Renders one event of the group (the panel's history row). */
  render: (entry: FeedEntry) => JSX.Element;
}): JSX.Element {
  const group = (): Group => p.slot.group();
  const stored = (): string => `${p.item}:${p.slot.key}`;
  // The open state is the slot's (it outlives a remount when groups merge). Open when any of its events'
  // keys is remembered: its key can change as rows join it, and a merged group was open as either part.
  const open = (): boolean => p.slot.open();
  const setOpen = (value: boolean): void => void p.slot.setOpen(value);
  createEffect(() => {
    const remembered = new Set(readOpen());
    if (!untrack(open) && memberKeys(p.item, group()).some((key) => remembered.has(key))) setOpen(true);
  });
  const listId = uid("feed-group");
  const toggle = (): void => {
    const next = !open();
    setOpen(next);
    const mine = new Set([stored(), ...memberKeys(p.item, group())]);
    const others = readOpen().filter((key) => !mine.has(key));
    writeOpen(next ? [...others, stored()] : others);
  };
  const toggleNet = (on: boolean): void => {
    setNet(on);
    try {
      localStorage.setItem(NET_KEY, on ? "1" : "0");
    } catch {
      // Not remembered; the view still changes.
    }
  };
  // The net rows are built anew; the plain list keeps the feed's entry objects, so a live event that
  // joins the group does not rebuild the rows already shown (an open revision diff, focus).
  const netCache = new Map<string, NetRow>();
  const netted = (): NetRow[] => netRows(group(), netCache);
  return (
    <li class="history-group" data-testid="feed-group" data-key={p.slot.key} data-count={group().entries.length}>
      <div class="history-group-head">
        <Button variant="ghost" size="sm" class="history-group-toggle" testid="feed-group-toggle" aria-expanded={open()} aria-controls={listId} onClick={toggle}>
          <span class="history-group-chevron" aria-hidden="true">
            {open() ? <ChevronDownIcon /> : <ChevronRightIcon />}
          </span>
          <span class="history-group-summary" title={group().summary}>
            {open() ? "Hide" : "Show"} {group().summary}
          </span>
        </Button>
        <Show when={open()}>
          <label class="history-group-net">
            <input type="checkbox" data-testid="feed-group-net" checked={net()} onChange={(e) => toggleNet(e.currentTarget.checked)} />
            Net changes
          </label>
        </Show>
      </div>
      <Show when={open()}>
        <ol class="history" id={listId}>
          <Show when={net()} fallback={<For each={group().entries}>{(entry) => p.render(entry)}</For>}>
            <For each={netted()}>
              {(row) =>
                row.type === "entry" ? (
                  p.render(row.entry)
                ) : (
                  <li class="history-entry history-noop" data-testid="feed-noop">
                    <div class="history-line">
                      <span class="history-actor">{redactText(row.actor) || "administrator"}</span> <span class="history-text">made no net change to {row.field}</span>
                      <span class="muted">({row.entries.length} changes)</span>
                    </div>
                  </li>
                )
              }
            </For>
          </Show>
        </ol>
      </Show>
    </li>
  );
}
