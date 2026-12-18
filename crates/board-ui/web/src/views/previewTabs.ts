import { batch, createEffect, createMemo, createSignal, on, onCleanup, type Accessor, type Signal } from "solid-js";
import { uid } from "../ui/ids";
import type { Attachment } from "../api/types";
import type { AttachmentsEnv } from "./Attachments";
import { attachmentPath } from "./attachmentName";

export interface PreviewProps {
  env: AttachmentsEnv;
  request: Accessor<string>;
  clicks: Map<string, Attachment>;
  blocked: Accessor<boolean>;
  opener: () => HTMLElement | undefined;
  address: (id: string | null, explicit?: boolean) => void;
  close: (focus: boolean) => void;
}

export interface PreviewTab {
  id: string;
  label: string;
  name: string;
  title: string;
  mode: Signal<boolean>;
  whole: boolean;
  top: number;
  left: number;
}

export function previewTabs(props: PreviewProps, focus: () => void) {
  const { controller, track } = props.env;
  const files = controller.store.attachments;
  const [tabs, setTabs] = createSignal<PreviewTab[]>([]);
  const [selected, setSelected] = createSignal<PreviewTab | undefined>(undefined, { equals: false });
  const [link, setLink] = createSignal<string>();
  const [retry, setRetry] = createSignal<() => void>();
  const live = createMemo(() => {
    track();
    return props.blocked() || controller.reloading ? undefined : files.all;
  });
  const active = createMemo(() => {
    if (link() && retry()) return;
    const tab = selected();
    return tab && live()?.find(entry => entry.id === tab.id);
  });

  function add(file: Attachment): PreviewTab {
    const { id, name } = file;
    const known = tabs().find(tab => tab.id === id);
    if (known) return known;
    const title = attachmentPath(file, props.env.paths) ?? name;
    const tab = { id, name, title, label: uid("file"), mode: createSignal(false), whole: false, top: 0, left: 0 };
    setTabs([...tabs(), tab]);
    return tab;
  }

  function select(tab: PreviewTab, move = true, explicit = true): void {
    batch(() => {
      setLink(undefined);
      setSelected(tab);
    });
    props.address(tab.id, explicit);
    if (move) queueMicrotask(focus);
  }

  function remove(tab: PreviewTab, user = true): void {
    const index = tabs().indexOf(tab);
    if (index < 0) return;
    const remaining = tabs().filter(other => other !== tab);
    const next = selected() === tab ? remaining[index] ?? remaining.at(-1) : selected();
    const focused = document.activeElement;
    const lost = focused?.closest(".preview-tab")?.contains(document.getElementById(tab.label)) ||
      (selected() === tab && focused?.closest(".preview-body, .preview-actions")) ||
      (!next && focused?.closest(".preview-divider, .preview"));
    setTabs(remaining);
    setSelected(next);
    if (!link() || user) {
      if (!next) return props.close(user || !!lost);
      select(next, user || !!lost);
    }
  }

  createEffect(on(props.request, id => {
    if (!id) return;
    const clicked = props.clicks.get(id);
    for (const queued of props.clicks.values()) if (!files.wasRemoved(queued.id)) add(queued);
    props.clicks.clear();
    const move = clicked ? document.activeElement === props.opener()
      : active()?.id !== id && !!document.activeElement?.closest(".preview");
    const file = clicked ?? files.all.find(entry => entry.id === id);
    if (clicked && files.wasRemoved(id)) {
      const previous = tabs().at(-1);
      if (previous) select(previous, move, !!clicked);
      else props.close(move);
    } else if (file) select(add(file), move, !!clicked);
    else setLink(id);
  }));

  createEffect(() => {
    track();
    for (const tab of tabs()) if (files.wasRemoved(tab.id)) remove(tab, false);
  });

  const ready = createMemo(() => {
    track();
    return live() && controller.store.id ? controller.timeline : undefined;
  });
  createEffect(on(ready, timeline => {
    if (timeline === undefined) return;
    let current = true;
    onCleanup(() => { current = false; });
    const pending = new Set<string>();
    function check(id: string): void {
      if (files.has(id) || pending.has(id)) return;
      pending.add(id);
      void controller.fetchAttachment(id).then(result => {
        pending.delete(id);
        if (!current || files.has(id)) return;
        if (result === false && (link() ?? selected()?.id) === id) setRetry(() => () => check(id));
        if (result !== "missing") return;
        const tab = tabs().find(entry => entry.id === id);
        if (tab) remove(tab, false);
        if (link() !== id) return;
        setLink(undefined);
        const previous = selected();
        if (previous) props.address(previous.id);
        else props.close(false);
      });
    }
    createEffect(() => {
      onCleanup(() => setRetry(undefined));
      const id = link() ?? selected()?.id;
      if (id) check(id);
      for (const tab of tabs()) check(tab.id);
    });
  }));
  createEffect(() => {
    const id = link();
    const file = id && live()?.find(entry => entry.id === id);
    if (file) select(add(file), !!document.activeElement?.closest(".preview"), false);
  });
  return { tabs, selected, active, retry, select, remove, link };
}
