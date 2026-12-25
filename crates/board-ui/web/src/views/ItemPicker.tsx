// The item pickers (P2c): a task found by part of its title,
// as in Linear. P1b's Combobox with an async source, `find_items { title,
// kind, prefer_board }` (manifest feature `item.title_search`): this board's
// matches first, then other boards', each row `board#n title` with its status
// glyph and status. A typed `#12` or `board#12` still works through the
// kit's "Create" row ("Add #12"), and a form's own submit (an Add button)
// sends the text as typed. Built for reuse: the same Combobox
// core, the icon, count and shortcut slots, and a create row.
import { createSignal, onCleanup, type JSX } from "solid-js";
import type { ItemCard, ItemKind, Rpc, StatusCategory } from "../api/types";
import { Combobox } from "../ui/Combobox";
import { StatusGlyph } from "../ui/StatusGlyph";
import type { MenuItem } from "../ui/Menu";
import { searchItems } from "./itemSearch";
import { redactText } from "../safeLinks";

const looksLikeRef = (text: string): boolean => /^(?:#?\d+|[\w-]+#\d+)$/.test(text.trim());

export { looksLikeRef };

/** At most this many matches are shown. */
const PICKER_LIMIT = 20;
/** At most this many requests per search: the daemon reads a bounded number of rows per request. */
const PICKER_PAGES = 5;
/** The daemon's bound on the title text. */
const TITLE_MAX = 256;


const CATEGORY_NAME: Record<StatusCategory, string> = {
  backlog: "Backlog",
  queued: "Queued",
  active: "Active",
  review: "In review",
  blocked: "Blocked",
  done: "Done",
  unknown: "Unknown",
};

export interface ItemPickerProps {
  rpc: Rpc;
  /** The daemon has `item.title_search`; without it the field takes typed references only. */
  titleSearch: boolean;
  label: string;
  placeholder?: string;
  /** The board whose matches come first (its id or slug). */
  preferBoard: () => string;
  kind?: ItemKind;
  /** Matches never offered (the item itself, items already linked). */
  exclude?: (card: ItemCard) => boolean;
  /** A board's slug by id, for naming its tasks. */
  slugOf: (boardId: string) => string | undefined;
  /** A status's name, when the caller knows the board's statuses (else its category is shown). */
  statusName?: (card: ItemCard) => string | undefined;
  value: () => string;
  onValue: (text: string) => void;
  /** A match picked (its `board#n` reference and card), or a typed reference added. */
  onPick: (ref: string, card?: ItemCard) => void;
  invalid?: boolean;
  disabled?: boolean;
  maxLength?: number;
  testid?: string;
}

export function ItemPicker(p: ItemPickerProps): JSX.Element {
  // Slugs read for boards the caller did not know (a row names a board by slug, never its id).
  const slugs = new Map<string, string>();
  const refOf = (card: ItemCard): string => `${p.slugOf(card.board_id) ?? slugs.get(card.board_id) ?? card.board_id}#${card.number}`;
  const cards = new Map<string, ItemCard>();
  // The last search stopped at its bound with pages unread: its empty state is not final.
  const [more, setMore] = createSignal(false);
  // Each search's number: only the latest sets `more` (a late, superseded one never does).
  let latest = 0, pending: AbortController | undefined;
  onCleanup(() => pending?.abort());
  const source = async (query: string): Promise<readonly MenuItem[]> => {
    pending?.abort(); const { signal } = (pending = new AbortController());
    const text = query.trim();
    const search = (latest += 1);
    setMore(false);
    if (!p.titleSearch || text === "" || text.length > TITLE_MAX || looksLikeRef(text)) return [];
    const found = await searchItems(p.rpc, text, { preferBoard: p.preferBoard(), kind: p.kind, exclude: p.exclude, want: PICKER_LIMIT, maxPages: PICKER_PAGES, slugOf: (id) => p.slugOf(id) ?? slugs.get(id), stale: () => search !== latest, signal }).catch((e) => (signal.aborted ? null : Promise.reject(e)));
    if (!found) return [];
    for (const [id, slug] of found.slugs) slugs.set(id, slug);
    if (search === latest) setMore(found.more);
    return found.items.map((card): MenuItem => {
      cards.set(card.id, card);
      const category = card.status_category ?? "unknown";
      // This board's rows by number (as the panel names them), so the title keeps the room;
      // the full ref and title on hover, and the full ref is what a pick sends.
      const here = card.board_id === p.preferBoard();
      return {
        id: card.id,
        // Agent-written: shown with no sign-in token; picking uses the card, never the label.
        label: redactText(`${here ? `#${card.number}` : refOf(card)} ${card.title}`),
        title: redactText(`${refOf(card)} ${card.title}`),
        icon: () => <StatusGlyph category={category} size="sm" />,
        count: redactText(p.statusName?.(card) ?? CATEGORY_NAME[category] ?? ""),
        data: { ref: refOf(card) },
        testid: "item-pick-row",
      };
    });
  };
  return (
    <Combobox
      label={p.label}
      hideLabel
      items={source}
      placeholder={p.placeholder}
      value={p.value}
      onValue={p.onValue}
      maxLength={p.maxLength}
      invalid={p.invalid}
      disabled={p.disabled}
      emptyText={p.titleSearch ? (more() ? "No match in the tasks searched so far." : "No task has that in its title.") : "Type a task number, like #12."}
      // Only while pages remain unread: the menu draws a footer's bar whenever one is given.
      footer={more() ? () => <p class="item-pick-more">More tasks than one search reads: type more of the title to narrow it.</p> : undefined}
      create={looksLikeRef(p.value()) ? { label: (query) => `Add ${query.trim()}`, run: (query) => p.onPick(query.trim()) } : undefined}
      onSelect={(item) => {
        const card = cards.get(item.id);
        p.onPick(item.data?.ref ?? item.label, card);
      }}
      testid={p.testid}
    />
  );
}
