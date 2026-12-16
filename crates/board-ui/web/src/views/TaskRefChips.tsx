import { createMemo, createRoot, createSignal, onCleanup, type Accessor } from "solid-js";
import { allowsBoardSelfJoin } from "../features";
import { parseMarkdown, redactText } from "../markdown";
import { blocksDom, type MarkdownMentions } from "../markdownDom";
import { itemHash } from "../route";
import { REFRESH_MS, TaskRefs } from "../store/taskRefs";
import { taskRefPass } from "../taskRefPass";
import { StaticChip } from "../ui/StaticChip";
import { StatusGlyph } from "../ui/StatusGlyph";
import type { TaskRefScope } from "./ItemPanel";
import "../styles/task-refs.css";

interface Binding {
  current: Accessor<TaskRefs | undefined>;
  dispose: () => void;
  documents: number;
}

const panels = new WeakMap<TaskRefScope, Binding>();
const keys = new WeakMap<HTMLAnchorElement, string>();

function bind(scope: TaskRefScope): Binding {
  const { controller, props } = scope;
  return createRoot((dispose) => {
    const source = "timeline" in controller ? controller : controller.store;
    const version = () => `${source.timeline}:${source.reloading}:${controller.isDisposed}:${controller.store.storeId}`;
    const [timeline, setTimeline] = createSignal(version());
    const [epoch, reload] = createSignal(0, { equals: false });
    const member = createMemo(() => !props.membershipFailed && props.member());
    onCleanup(controller.store.subscribe(() => setTimeline(version())));
    onCleanup(props.onReload(() => reload(0)));
    const current = createMemo(() => {
      epoch();
      timeline();
      const store = controller.store.storeId;
      const board = props.boardId;
      if (scope.blocked() || source.reloading || controller.isDisposed || !store || !props.self
          || !props.features?.includes("item.resolve_refs")) return;
      const local = allowsBoardSelfJoin(props.features) ? board : undefined;
      if (!local && !member()) return;
      const refs = new TaskRefs(props.rpc, store, props.onUnauthorized, local);
      const refresh = () => {
        if (document.visibilityState !== "hidden") refs.refresh();
      };
      onCleanup(props.tap((event) => refs.applyEvent(event, props.self)));
      const timer = setInterval(refresh, REFRESH_MS);
      window.addEventListener("focus", refresh);
      document.addEventListener("visibilitychange", refresh);
      onCleanup(() => {
        clearInterval(timer);
        window.removeEventListener("focus", refresh);
        document.removeEventListener("visibilitychange", refresh);
        refs.dispose();
      });
      return refs;
    });
    return { current, dispose, documents: 0 };
  }, null);
}

function panel(scope: TaskRefScope): TaskRefs | undefined {
  const binding = panels.get(scope) ?? bind(scope);
  panels.set(scope, binding);
  binding.documents++;
  onCleanup(() => {
    if (--binding.documents === 0) queueMicrotask(() => {
      if (binding.documents === 0) {
        panels.delete(scope);
        binding.dispose();
      }
    });
  });
  return binding.current();
}

function links(nodes: Node[]): HTMLAnchorElement[] {
  return nodes.flatMap((node) => node instanceof Element ? [...node.querySelectorAll("a")] : []);
}

const resume = new WeakMap<Node[], { key: string; index: number; row: HTMLElement | null }>();
const keyOf = (link: HTMLAnchorElement) => keys.get(link) ?? link.href;

function keepFocus(previous: Node[] | undefined, nodes: Node[]): void {
  if (!previous) return;
  const active = document.activeElement;
  let saved = resume.get(previous);
  if (active instanceof HTMLAnchorElement && previous.some((node) => node.contains(active))) {
    const key = keyOf(active);
    const index = links(previous).filter((link) => keyOf(link) === key).indexOf(active);
    saved = { key, index, row: active.closest<HTMLElement>("[tabindex]") };
  } else if (!saved || active !== saved.row) return;
  const { key, index, row } = saved;
  const next = links(nodes).filter((link) => keyOf(link) === key)[index];
  if (!next && row) {
    const bookmark = saved;
    resume.set(nodes, bookmark);
    if (active !== row) row.addEventListener("blur", () => { bookmark.row = null; }, { once: true });
  }
  queueMicrotask(() => {
    if (document.activeElement === (active === row ? row : document.body)) (next ?? row)?.focus({ preventScroll: true });
  });
}

function isVisible(element: Element): boolean {
  return element.checkVisibility?.() ?? !!element.getClientRects().length;
}

export function render(scope: TaskRefScope, text: string, mentions: MarkdownMentions | undefined, previous: Node[] | undefined): Node[] {
  const blocks = parseMarkdown(text, mentions?.spans, mentions?.label);
  const card = scope.controller.store.card;
  const project = typeof card !== "function" && card?.kind === "project";
  const visible = !project || (previous?.[0] instanceof Element && isVisible(previous[0]));
  const pass = taskRefPass(blocks, (chip) => {
    const { item, ref, title, text } = chip;
    const board = item.board_id === scope.props.boardId && !scope.props.addressBoard ? item.board_slug : item.board_id;
    const category = item.status_category === "done" ? "closed" : item.status_category;
    const status = /^(backlog|queued|active|review|blocked|closed|duplicate)$/.test(category)
      ? category.charAt(0).toUpperCase() + category.slice(1) : "Unknown status";
    const href = itemHash(board, item.kind, item.number);
    const name = redactText(`${ref}, ${status}: ${title}`);
    const link = (
      <a class="md-ref-chip" href={href} aria-label={name}>
        <StaticChip label={text} icon={() => <StatusGlyph category={category} />}>
          <span class="md-ref-id">{ref}</span>{" "}<span>{title}</span>
        </StaticChip>
      </a>
    ) as HTMLAnchorElement;
    keys.set(link, chip.key);
    return link;
  }, visible);
  const store = pass.refs.length ? panel(scope) : undefined;
  const chips = store && pass.compose((ref) => store.get(ref), mentions?.label, store.available);
  const nodes = blocksDom<Node>(blocks, document, mentions, pass);
  const [revision, update] = createSignal(0, { equals: false });
  const refresh = () => update(0);
  if (store) onCleanup(store.watch(pass.refs, refresh, pass.links, pass.limited && pass.links.length === chips?.size));
  const first = nodes[0];
  if (project && first instanceof Element) {
    const check = () => {
      if (first.isConnected && isVisible(first) !== visible) refresh();
    };
    const observer = new ResizeObserver(() => requestAnimationFrame(check));
    observer.observe(first);
    if (visible) requestAnimationFrame(check);
    onCleanup(() => observer.disconnect());
  }
  revision();
  keepFocus(previous, nodes);
  return nodes;
}
