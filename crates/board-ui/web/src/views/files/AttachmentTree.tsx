import { createEffect, createMemo, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { attachmentPath, type Attachment } from "../../api/types";
import { redactText } from "../../safeLinks";
import { ChevronRightIcon } from "../../ui/icons";
import { SearchField } from "../../ui/SearchField";
import type { AttachmentsEnv } from "../Attachments";
import { attachmentGroups, attachmentIndex, attachmentSearchLimit } from "../attachmentTree";
import "../../styles/attachment-tree.css";

export type AttachmentFocus = { id?: string | null; button: number };

interface TreeProps {
  env: AttachmentsEnv;
  files: readonly Attachment[];
  row: (file: Attachment) => JSX.Element;
  leave: (target: AttachmentFocus | undefined) => void;
}

export default function AttachmentTree(props: TreeProps): JSX.Element {
  const { env } = props;
  const { controller, track } = env;
  const { attachments } = controller.store;
  let focused: AttachmentFocus | undefined;
  let pending: typeof focused;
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
    pending = undefined;
    setCollapsed(new Set<string>());
    setQuery(value);
  }

  env.clearSearch = () => {
    if (!query()) return false;
    search("");
    return true;
  };
  onCleanup(() => {
    delete env.clearSearch;
    props.leave(pending ?? focused);
  });

  const more = (target: EventTarget | null) => target instanceof Element && target.matches(".attachments-section .more");
  function bind(input: HTMLInputElement): void {
    field = input;
    input.addEventListener("blur", event => {
      if (!more(event.relatedTarget)) pending = undefined;
    });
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

  const fileId = (node: HTMLElement) => node.firstElementChild?.getAttribute("data-id");
  function focusIn(event: FocusEvent): void {
    pending = undefined;
    if (!(event.target instanceof Element)) return;
    const row = event.target.closest<HTMLElement>("[role=treeitem]");
    if (!row) return;
    if (active) tabStops(active, -1);
    active = row;
    tabStops(row, 0);
    focused = { id: fileId(row), button: [...row.querySelectorAll<Element>("button")].indexOf(event.target) };
  }

  function focusOut(): void {
    queueMicrotask(() => {
      if (!tree.contains(document.activeElement)) focused = undefined;
    });
  }

  createEffect(async () => {
    const target = pending;
    if (complete() === false && target?.id) {
      let current = true;
      onCleanup(() => { current = false; });
      for (let attempt = 0; attempt < 2; attempt++) {
        const result = await controller.fetchAttachment(target.id);
        if (!current || pending !== target) return;
        if (result !== false) break;
      }
      pending = undefined;
      if (document.activeElement === field) (active ?? tree).focus();
    }
  });

  const managesFiles = createMemo(() => {
    track();
    return env.admin() || controller.store.card?.owner?.id === env.self;
  });
  createEffect(() => {
    managesFiles();
    groups();
    exceptions();
    const lost = active && !tree.contains(active);
    const position = active ? nodes.indexOf(active) : 0;
    nodes = [...tree.querySelectorAll<HTMLElement>("[role=treeitem]")];
    if (!active || lost) active = nodes[position] ?? nodes.at(-1);
    for (const node of nodes) tabStops(node, node === active ? 0 : -1);
    if (lost && focused && document.activeElement === document.body) {
      if (!attachments.loaded && focused.id) pending = focused;
      focused = undefined;
      (active ?? field).focus();
    }
    const target = pending;
    if (target) {
      const row = nodes.find(node => fileId(node) === target.id);
      if (row || complete()) {
        pending = undefined;
        const owner = document.activeElement;
        if (owner === field || owner === document.body || more(owner)) {
          (row?.querySelectorAll("button")[target.button] ?? row ?? active)?.focus();
        }
      }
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
          <li role="treeitem" aria-label={path}>
            {props.row(node)}
            <Show when={parent && query()}><div class="attachment-meta muted">{path}</div></Show>
          </li>
        );
      }
      const expanded = () => exceptions().has(node) !== !!query();
      return (
        <li role="treeitem" aria-label={redactText(node)} aria-expanded={expanded()}>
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
        tabIndex={-1} onKeyDown={keys} onFocusIn={focusIn} onFocusOut={focusOut}>
        {branch("")}
      </ul>
    </>
  );
}
