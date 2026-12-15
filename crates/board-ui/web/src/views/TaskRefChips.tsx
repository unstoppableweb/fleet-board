import { createMemo, createRoot, createSignal, onCleanup, type Accessor } from "solid-js";
import { allowsBoardSelfJoin } from "../features";
import { parseMarkdown, redactText } from "../markdown";
import { blocksDom, MAX_RENDER_NODES, type MarkdownMentions } from "../markdownDom";
import { itemHash } from "../route";
import { REFRESH_MS, TaskRefs } from "../store/taskRefs";
import { CHIP_NODES, taskRefPass } from "../taskRefPass";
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
    const version = () => `${controller.timeline}:${controller.reloading}:${controller.isDisposed}:${controller.store.storeId}`;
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
      if (scope.blocked() || controller.reloading || controller.isDisposed || !store || !props.self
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

export function render(scope: TaskRefScope, text: string, mentions: MarkdownMentions | undefined, previous: Node[] | undefined): Node[] {
  const blocks = parseMarkdown(text, mentions?.spans, mentions?.label);
  const pass = taskRefPass(blocks);
  const store = pass.refs.length ? panel(scope) : undefined;
  const chips = store && pass.compose((ref) => store.get(ref), mentions?.label, store.available);
  let used = 0;
  const nodes = blocksDom<Node>(blocks, document, mentions, {
    left: MAX_RENDER_NODES,
    replace(inline, budget) {
      const chip = chips?.get(inline);
      if (!chip || budget.left < CHIP_NODES) return;
      used++;
      budget.left -= CHIP_NODES;
      const { item, ref, title } = chip;
      const board = item.board_id === scope.props.boardId && !scope.props.addressBoard ? item.board_slug : item.board_id;
      const category = item.status_category;
      const status = /^(backlog|queued|active|review|blocked|done|duplicate)$/.test(category)
        ? category.charAt(0).toUpperCase() + category.slice(1) : "Unknown status";
      const link = (
        <a class="md-ref-chip" href={itemHash(board, item.kind, item.number)} aria-label={redactText(`${ref}, ${status}: ${title}`)}>
          <StaticChip label={chip.text} icon={() => <StatusGlyph category={category} />}>
            <span class="md-ref-id">{ref}</span>{" "}<span>{title}</span>
          </StaticChip>
        </a>
      ) as HTMLAnchorElement;
      keys.set(link, chip.key);
      return link;
    },
  });
  if (store) {
    const [revision, update] = createSignal(0, { equals: false });
    onCleanup(store.watch(pass.refs, () => update(0), used, pass.limited && used === chips?.size));
    revision();
  }
  keepFocus(previous, nodes);
  return nodes;
}
