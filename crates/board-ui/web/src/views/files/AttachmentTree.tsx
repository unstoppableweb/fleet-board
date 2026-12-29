import { createEffect, createMemo, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { attachmentPath, type Attachment } from "../../api/types";
import { redactText } from "../../safeLinks";
import { ChevronRightIcon } from "../../ui/panelIcons";
import { SearchField } from "../../ui/SearchField";
import type { AttachmentsEnv } from "../Attachments";
import type { AttachmentFocus } from "../AttachmentsSection";
import { attachmentGroups, attachmentIndex, attachmentSearchLimit } from "../attachmentTree";
import "../../styles/attachment-tree.css";

interface TreeProps {
  env: AttachmentsEnv;
  files: readonly Attachment[];
  row: (file: Attachment) => JSX.Element;
  focus: AttachmentFocus;
  readOnly?: boolean;
}

export default function AttachmentTree(props: TreeProps): JSX.Element {
  const { env, focus } = props;
  const { controller, track } = env;
  const { attachments } = controller.store;
  const [query, setQuery] = createSignal("");
  const files = createMemo(() => props.files);
  const index = createMemo(() => attachmentIndex(files(), env.paths));
  const groups = createMemo(() => attachmentGroups(index(), query()));
  const [manual, setManual] = createSignal(new Set<string>());
  const [collapsed, setCollapsed] = createSignal(new Set<string>());
  const exceptions = () => query() ? collapsed() : manual();
  let field!: HTMLInputElement;
  let tree!: HTMLUListElement;
  let nodes: HTMLElement[] = [];
  let active: HTMLElement | undefined;

  function search(value: string): void {
    focus.pending = undefined;
    setCollapsed(new Set<string>());
    setQuery(value);
  }

  env.clearSearch = () => {
    if (!query()) return false;
    const owner = document.activeElement;
    if (owner instanceof HTMLButtonElement && field.parentElement?.contains(owner)) owner.click();
    else search("");
    return true;
  };
  onCleanup(() => {
    delete env.clearSearch;
    const inSearch = field.parentElement?.contains(document.activeElement);
    if (focus.pending || inSearch || document.activeElement === tree) {
      const file = attachments.all[0];
      if (!file) {
        focus.pending = undefined;
        tree.parentElement?.querySelector("button")?.focus();
      } else if (focus.pending?.id !== file.id) focus.pending = { id: file.id, control: inSearch ? -2 : -1 };
    }
  });

  function bind(input: HTMLInputElement): void {
    field = input;
    input.addEventListener("keydown", event => {
      if (event.key !== "Escape" || event.isComposing || event.defaultPrevented) return;
      event.stopPropagation();
      event.preventDefault();
      if (!event.repeat && !env.dismissPreview() && !env.clearSearch?.()) (active ?? tree).focus();
    }, true);
  }

  const limit = () => attachmentSearchLimit(files().length);
  const complete = createMemo(() => {
    track();
    return attachments.loaded ? attachments.complete : undefined;
  });
  const searching = createMemo(() => {
    track();
    return query() && complete() === false && attachments.retryCap === undefined && !controller.reloading;
  });
  createEffect(() => {
    track();
    const remaining = limit();
    if (searching() && remaining && !controller.attachmentsLoading) void controller.loadMoreAttachments(remaining);
  });
  const empty = () => query() && !groups().size && complete();

  function tabStops(node: HTMLElement, value: number): void {
    node.tabIndex = value;
    if (!node.hasAttribute("aria-expanded")) {
      for (const button of node.querySelectorAll("button")) {
        button.tabIndex = button.matches(".attachment-name") ? -1 : value;
      }
    }
  }

  function focusIn(event: FocusEvent): void {
    if (!(event.target instanceof Element)) return;
    const row = event.target.closest<HTMLElement>("[role=treeitem]");
    if (!row) return;
    if (active) tabStops(active, -1);
    active = row;
    tabStops(row, 0);
  }

  createEffect(async () => {
    const target = focus.pending;
    if (complete() === false && target?.id && !attachments.has(target.id)) {
      let current = true;
      onCleanup(() => { current = false; });
      for (let attempt = 0; attempt < 2; attempt++) {
        const result = await controller.fetchAttachment(target.id);
        if (!current || focus.pending !== target) return;
        if (result !== false) break;
      }
      focus.pending = undefined;
      if (document.activeElement === field) (active ?? tree).focus();
    }
  });

  const managesFiles = createMemo(() => {
    track();
    return env.admin() || controller.store.card?.owner?.id === env.self;
  });
  createEffect(() => {
    managesFiles();
    // Joining can restore a Remove button without replacing its row.
    void props.readOnly;
    groups();
    exceptions();
    const lost = active && !tree.contains(active);
    const position = active ? nodes.indexOf(active) : 0;
    nodes = [...tree.querySelectorAll<HTMLElement>("[role=treeitem]")];
    if (!active || lost) active = nodes[position] ?? nodes.at(-1);
    for (const node of nodes) tabStops(node, node === active ? 0 : -1);
    const target = focus.pending;
    if (target) {
      const loaded = target.id && attachments.has(target.id);
      if (loaded && nodes.some(node => node.firstElementChild?.getAttribute("data-id") === target.id)) return;
      if (!target.id || loaded || complete() || attachments.wasRemoved(target.id)) {
        focus.pending = undefined;
        (active ?? field).focus();
      } else if (lost) field.focus();
    }
  });

  function keys(event: KeyboardEvent): void {
    if (event.altKey || event.metaKey || event.ctrlKey || event.shiftKey || event.isComposing || !active) return;
    const target = event.target;
    if (target !== active && !(target instanceof Element && target.matches(".attachment-name"))) return;
    const at = nodes.indexOf(active);
    const expanded = active.getAttribute("aria-expanded");
    let next: HTMLElement | undefined | null;
    switch (event.key) {
      case "Home": next = nodes[0]; break;
      case "End": next = nodes.at(-1); break;
      case "ArrowDown": next = nodes[at + 1]; break;
      case "ArrowUp": next = nodes[at - 1]; break;
      case "ArrowLeft":
        if (expanded === "true") active.querySelector("button")?.click();
        else next = active.parentElement?.closest<HTMLElement>("[role=treeitem]");
        break;
      case "ArrowRight":
        if (expanded === "false") active.querySelector("button")?.click();
        else if (expanded) next = nodes[at + 1];
        break;
      case "Enter": {
        if (target !== active || event.repeat) return;
        const button = active.querySelector("button");
        if (!expanded) button?.focus();
        button?.click();
        break;
      }
      default: return;
    }
    event.preventDefault();
    next?.focus();
  }

  function branch(parent: string): JSX.Element {
    return <For each={groups().get(parent)}>{node => {
      if (typeof node !== "string") {
        const path = redactText(attachmentPath(node, env.paths) ?? node.name);
        return (
          <li role="treeitem" tabIndex={-1} aria-label={path}>
            {props.row(node)}
            <Show when={parent && query()}><div class="attachment-meta muted">{path}</div></Show>
          </li>
        );
      }
      const expanded = () => exceptions().has(node) !== !!query();
      let folder!: HTMLLIElement;
      onCleanup(() => {
        if (document.activeElement === folder) focus.pending = { control: -1 };
      });
      return (
        <li ref={folder} role="treeitem" aria-label={redactText(node)} aria-expanded={expanded()}>
          <button type="button" class="attachment-folder" tabIndex={-1} onClick={event => {
            event.currentTarget.parentElement?.focus();
            const paths = new Set(exceptions());
            if (!paths.delete(node)) paths.add(node);
            if (query()) setCollapsed(paths);
            else setManual(paths);
          }}>
            <ChevronRightIcon />{redactText(node).split("/").at(-1)}
          </button>
          <Show when={expanded()}><ul class="attachments" role="group">{branch(node)}</ul></Show>
        </li>
      );
    }}</For>;
  }

  return (
    <>
      <SearchField label="Search attachments" placeholder="Search attachments" ref={bind} value={query()} onInput={search} onEnter={() => nodes[0]?.focus()} />
      <div role="status" class="muted">{searching() ? limit() ? "Searching…" : `Showing the first ${files().length} files; refine the search` : empty() ? "No matching attachments" : ""}</div>
      <ul ref={tree} class="attachments attachment-tree" data-testid="attachments" role="tree" aria-label="Attachments"
        tabIndex={-1} onKeyDown={keys} onFocusIn={focusIn}>
        {branch("")}
      </ul>
    </>
  );
}
