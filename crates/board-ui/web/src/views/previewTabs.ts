import { batch, createEffect, createMemo, createSignal, on, onCleanup, type Accessor, type Signal } from "solid-js";
import { uid } from "../ui/ids";
import type { AttachmentsEnv } from "./Attachments";

export interface PreviewProps {
  env: AttachmentsEnv;
  request: Accessor<string>;
  clicks: Set<string>;
  blocked: Accessor<boolean>;
  opener: () => HTMLElement | undefined;
  address: (id: string | null) => void;
  close: (focus: boolean) => void;
}

export interface PreviewTab {
  id: string;
  label: string;
  mode: Signal<boolean>;
  whole: boolean;
  top: number;
  left: number;
}

export function previewTabs(props: PreviewProps, focus: () => void) {
  const { controller, track } = props.env;
  const files = controller.store.attachments;
  const [tabs, setTabs] = createSignal<PreviewTab[]>([]);
  const [selected, setSelected] = createSignal<PreviewTab>();
  const [link, setLink] = createSignal<string>();
  const live = createMemo(() => {
    track();
    return props.blocked() || controller.reloading ? undefined : files.all;
  });
  const file = (tab: PreviewTab) => live()?.find(entry => entry.id === tab.id);
  const active = createMemo(() => {
    const tab = selected();
    return tab && file(tab);
  });

  function add(id: string): PreviewTab {
    const known = tabs().find(tab => tab.id === id);
    if (known) return known;
    const tab = { id, label: uid("file"), mode: createSignal(false), whole: false, top: 0, left: 0 };
    setTabs([...tabs(), tab]);
    return tab;
  }

  function select(tab: PreviewTab, move = true): void {
    batch(() => {
      setLink(undefined);
      setSelected(tab);
    });
    props.address(tab.id);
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
    const clicked = props.clicks.has(id);
    for (const queued of props.clicks) if (!files.wasRemoved(queued)) add(queued);
    props.clicks.clear();
    const move = clicked ? document.activeElement === props.opener() : !!document.activeElement?.closest(".preview");
    if (files.has(id)) select(add(id), move);
    else if (clicked && files.wasRemoved(id)) {
      const previous = tabs().at(-1);
      if (previous) select(previous, move);
      else props.close(move);
    } else setLink(id);
  }));

  createEffect(() => {
    track();
    for (const tab of tabs()) if (files.wasRemoved(tab.id)) remove(tab, false);
  });

  const missing = createMemo(() => {
    track();
    if (!live() || !controller.store.id) return;
    const id = link() ?? selected()?.id;
    return id && !files.has(id) ? id : undefined;
  });
  createEffect(on(missing, id => {
    if (!id) return;
    let current = true;
    onCleanup(() => { current = false; });
    void controller.fetchAttachment(id).then(() => {
      if (!current || files.has(id)) return;
      batch(() => {
        const tab = selected();
        setLink(undefined);
        if (!tab) props.close(false);
        else if (tab.id === id) remove(tab, false);
        else props.address(tab.id);
      });
    });
  }));
  createEffect(() => {
    const id = link();
    if (id && live() && files.has(id)) select(add(id), !!document.activeElement?.closest(".preview"));
  });
  return { tabs, selected, file, active, select, remove, link };
}
