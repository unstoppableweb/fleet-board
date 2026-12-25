import { createSignal, onCleanup, type JSX } from "solid-js";
import { errorCode } from "../api/client";
import { TITLE_SEARCH_FEATURE, type BoardSummary, type PageToken, type Rpc } from "../api/types";
import { redactText } from "../safeLinks";
import { observeItems } from "../store/observeBoards";
import { Combobox } from "../ui/Combobox";
import type { MenuItem } from "../ui/Menu";

export function toggleChoice<Value extends string>(ids: readonly Value[], id: Value, max = Infinity): readonly Value[] {
  if (ids.includes(id)) return ids.filter((value) => value !== id);
  return ids.length < max ? [...ids, id] : ids;
}

function filterLabel(name: string, count: number): string {
  return count ? `${name} (${count})` : name;
}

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
      label={filterLabel("Boards", props.selected.length)}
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
  labels: Map<string, MenuItem>;
  change: (ids: readonly string[]) => void;
}): JSX.Element {
  const titleSearch = props.features?.includes(TITLE_SEARCH_FEATURE);
  const hint = titleSearch ? "Enter a project title" : "Enter board#number";
  const [query, setQuery] = createSignal("", { equals: false });
  let pending: AbortController | undefined;
  let continuation: { after: PageToken; rows: MenuItem[] } | undefined;
  let next: typeof continuation;
  const more = { id: "more", label: "Load more" };
  const edit = (text: string): void => {
    pending?.abort();
    continuation = next = undefined;
    setQuery(text);
  };
  const option = (id: string, label: string, board: string): MenuItem => ({
    id, label, data: { board }, kind: "checkbox",
    get checked() { return props.selected.includes(id); },
    get disabled() { return !props.selected.includes(id) && props.selected.length >= 50; },
  });
  const search = async (text: string): Promise<readonly MenuItem[]> => {
    pending?.abort();
    const abort = pending = new AbortController();
    const signal = abort.signal;
    const title = text.trim();
    if (!title) return props.selected.map((id) => {
      const item = props.labels.get(id);
      return option(id, item?.label ?? "Selected project", item?.data?.board ?? "");
    });
    const rows: MenuItem[] = continuation?.rows.slice() ?? [];
    const add = (card: { id: string; board_id: string; number: number; title: string }): void => {
      const slug = props.boards.get(card.board_id)?.slug;
      rows.push(option(card.id, redactText(`${slug ?? "Board"}#${card.number} ${card.title}`), card.board_id));
    };
    if (!continuation && /^[\w-]+(?:#\d+|\/[\w.:/-]{1,128})$/.test(title)) {
      const result = await props.rpc("get_item", { item: title }, signal).catch((error) => {
        const code = errorCode(error);
        if (code !== "not_found" && !(titleSearch && code === "invalid_request")) throw error;
      });
      signal.throwIfAborted();
      if (result?.item.kind === "project") {
        observeItems(props.rpc, [result.item]).forEach(add);
        return rows;
      }
    }
    if (titleSearch) {
      let after: PageToken | undefined = continuation?.after;
      const end = rows.length + 20;
      for (let page = 0; page < 5 && rows.length < end; page += 1) {
        const result = await props.rpc("find_items", { title, kind: "project", limit: end - rows.length, after }, signal);
        signal.throwIfAborted();
        observeItems(props.rpc, result.items).forEach(add);
        after = result.next;
        if (after === undefined) break;
      }
      next = after === undefined ? undefined : { after, rows };
      if (next) return [...rows, more];
    }
    return rows;
  };
  onCleanup(() => pending?.abort());
  return (
    <Combobox
      label={filterLabel("Projects", props.selected.length)}
      ariaLabel="Projects"
      testid="activity-projects"
      multiple
      maxLength={256}
      maxItems={Infinity}
      value={query}
      onValue={edit}
      items={search}
      placeholder={hint}
      emptyText={query().trim() ? undefined : hint}
      onSelect={(item) => {
        if (item === more) {
          if (next) {
            continuation = next;
            next = undefined;
            setQuery(query());
          }
          return "keep";
        }
        const ids = toggleChoice(props.selected, item.id, 50);
        if (ids.includes(item.id)) props.labels.set(item.id, item);
        props.change(ids);
        edit("");
        return "keep";
      }}
    />
  );
}
