import { createMemo, createRoot, createSignal, onCleanup, type Accessor } from "solid-js";
import { allowsBoardSelfJoin } from "../features";
import { parseMarkdown, redactText } from "../markdown";
import { blocksDom, MAX_RENDER_NODES, type MarkdownMentions } from "../markdownDom";
import { itemHash } from "../route";
import { TaskRefs } from "../store/taskRefs";
import { CHIP_NODES, taskRefPass } from "../taskRefPass";
import { Chip } from "../ui/Chip";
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
      const timer = setInterval(refresh, 30_000);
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

function watch(scope: TaskRefScope, refs: string[]): TaskRefs | undefined {
  const binding = panels.get(scope) ?? bind(scope);
  panels.set(scope, binding);
  binding.documents++;
  const store = binding.current();
  const [revision, update] = createSignal(0, { equals: false });
  const release = store?.watch(refs, () => update(0));
  revision();
  onCleanup(() => {
    release?.();
    if (--binding.documents === 0) queueMicrotask(() => {
      if (binding.documents === 0) {
        panels.delete(scope);
        binding.dispose();
      }
    });
  });
  return store;
}

function links(nodes: Node[]): HTMLAnchorElement[] {
  return nodes.flatMap((node) => node instanceof Element ? [...node.querySelectorAll("a")] : []);
}

function keepFocus(previous: Node[] | undefined, nodes: Node[]): void {
  const active = document.activeElement;
  if (!(active instanceof HTMLAnchorElement) || !previous?.some((node) => node.contains(active))) return;
  const key = keys.get(active);
  const same = (link: HTMLAnchorElement) => key ? keys.get(link) === key : link.href === active.href;
  const before = links(previous);
  const after = links(nodes);
  const next = after.filter(same)[before.filter(same).indexOf(active)] ?? after[Math.min(before.indexOf(active), after.length - 1)];
  const row = active.closest<HTMLElement>("[tabindex]");
  queueMicrotask(() => {
    if (!active.isConnected && document.activeElement === document.body) (next ?? row)?.focus({ preventScroll: true });
  });
}

export function render(scope: TaskRefScope, text: string, mentions: MarkdownMentions | undefined, previous: Node[] | undefined): Node[] {
  const blocks = parseMarkdown(text, mentions?.spans, mentions?.label);
  const pass = taskRefPass(blocks);
  const store = pass.refs.length ? watch(scope, pass.refs) : undefined;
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
          <Chip label={chip.text} icon={() => <StatusGlyph category={category} />}>
            <span class="md-ref-id">{ref}</span>{" "}<span>{title}</span>
          </Chip>
        </a>
      ) as HTMLAnchorElement;
      keys.set(link, chip.key);
      return link;
    },
  });
  if (store && used) {
    store.available -= used;
    onCleanup(() => { store.available += used; });
  }
  keepFocus(previous, nodes);
  return nodes;
}
