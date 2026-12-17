import { createSignal, onCleanup, type JSX } from "solid-js";
import { errorCode } from "../api/client";
import { TITLE_SEARCH_FEATURE, type BoardSummary, type PageToken, type Rpc } from "../api/types";
import { redactText } from "../safeLinks";
import { Combobox } from "../ui/Combobox";
import type { MenuItem } from "../ui/Menu";

export function toggleChoice(ids: readonly string[], id: string, max: number): readonly string[] {
  if (ids.includes(id)) return ids.filter((value) => value !== id);
  return ids.length < max ? [...ids, id] : ids;
}

export type ProjectLabel = { label: string; board: string };

export function BoardActivityFilter(props: {
  boards: ReadonlyMap<string, BoardSummary>;
  selected: readonly string[];
  change: (ids: readonly string[]) => void;
}): JSX.Element {
  const [query, setQuery] = createSignal("");
  const option = (id: string, label: string, keywords?: string): MenuItem => ({
    id, label, keywords, kind: "checkbox",
    get checked() { return props.selected.includes(id); },
    get disabled() { return !props.selected.includes(id) && props.selected.length >= 200; },
  });
  return (
    <Combobox
      label={props.selected.length ? `Boards (${props.selected.length})` : "Boards"}
      ariaLabel="Boards"
      testid="activity-boards"
      multiple
      value={query}
      onValue={setQuery}
      items={[
        ...props.selected.filter((id) => !props.boards.has(id)).map((id) => option(id, "Unavailable board")),
        ...Array.from(props.boards.values(), (board) => option(board.id, redactText(board.name), board.slug)),
      ]}
      placeholder="Search boards"
      onSelect={(item) => {
        props.change(toggleChoice(props.selected, item.id, 200));
        setQuery("");
        return "keep";
      }}
    />
  );
}

export function ProjectActivityFilter(props: {
  rpc: Rpc;
  features?: readonly string[];
  boards: ReadonlyMap<string, BoardSummary>;
  selected: readonly string[];
  labels: ReadonlyMap<string, ProjectLabel>;
  onLabel: (id: string, value?: ProjectLabel) => void;
  change: (ids: readonly string[]) => void;
}): JSX.Element {
  const titleSearch = props.features?.includes(TITLE_SEARCH_FEATURE);
  const [query, setQuery] = createSignal("");
  let pending: AbortController | undefined;
  const option = (id: string, label: string, board?: string): MenuItem => ({
    id, label, data: board === undefined ? undefined : { board }, kind: "checkbox",
    get checked() { return props.selected.includes(id); },
    get disabled() { return !props.selected.includes(id) && props.selected.length >= 50; },
  });
  const search = async (text: string): Promise<readonly MenuItem[]> => {
    pending?.abort();
    const abort = pending = new AbortController();
    const signal = abort.signal;
    const title = text.trim();
    if (!title) return props.selected.map((id) => {
      const remembered = props.labels.get(id);
      return option(id, remembered?.label ?? "Selected project", remembered?.board);
    });
    const rows: MenuItem[] = [];
    const add = (card: { id: string; board_id: string; number: number; title: string }): void => {
      const slug = props.boards.get(card.board_id)?.slug;
      rows.push(option(card.id, redactText(`${slug ?? "Board"}#${card.number} ${card.title}`), card.board_id));
    };
    if (/^[\w-]+(?:#\d+|\/[\w.:/-]{1,128})$/.test(title)) {
      const result = await props.rpc("get_item", { item: title }, signal).catch((error) => {
        const code = errorCode(error);
        if (code !== "not_found") throw error;
      });
      signal.throwIfAborted();
      if (result?.item.kind === "project") add(result.item);
    }
    if (!rows.length && titleSearch) {
      let after: PageToken | undefined;
      for (let page = 0; page < 5 && rows.length < 20; page += 1) {
        const result = await props.rpc("find_items", { title, kind: "project", limit: 20 - rows.length, after }, signal);
        signal.throwIfAborted();
        result.items.forEach(add);
        after = result.next;
        if (after === undefined) break;
      }
    }
    return rows;
  };
  onCleanup(() => pending?.abort());
  return (
    <Combobox
      label={props.selected.length ? `Projects (${props.selected.length})` : "Projects"}
      ariaLabel="Projects"
      testid="activity-projects"
      multiple
      maxLength={256}
      value={query}
      onValue={(text) => {
        pending?.abort();
        setQuery(text);
      }}
      items={search}
      placeholder={titleSearch ? "Search projects" : "Enter board#number"}
      emptyText={query().trim() ? "No matching projects." : titleSearch ? "Type a project title." : "Enter a project reference."}
      onSelect={(item) => {
        const ids = toggleChoice(props.selected, item.id, 50);
        if (ids.includes(item.id) && item.data?.board !== undefined) props.onLabel(item.id, { label: item.label, board: item.data.board });
        else props.onLabel(item.id);
        props.change(ids);
        setQuery("");
        return "keep";
      }}
    />
  );
}
