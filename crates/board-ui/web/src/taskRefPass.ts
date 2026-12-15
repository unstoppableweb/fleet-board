import type { AgentRef, ResolvedRef } from "./api/types";
import { redactParsed, redactText, type Block, type Inline } from "./markdown";
import { MAX_RENDER_NODES } from "./markdownDom";

type Leaf = Extract<Inline, { t: "text" }>;
type Item = ResolvedRef["item"];
export const CHIP_NODES = 14;

interface Chip {
  item: Item;
  ref: string;
  title: string;
  text: string;
  key: string;
}

const leaf = (value: string): Leaf => ({ t: "text", v: value });

function runs(blocks: Block[], visit: (run: Inline[]) => void): void {
  for (const block of blocks) {
    if (block.t === "p" || block.t === "h") visit(block.c);
    else if (block.t === "quote") runs(block.c, visit);
    else if (block.t === "list") for (const item of block.items) runs(item, visit);
    else if (block.t === "table") {
      block.head.forEach(visit);
      for (const row of block.rows) row.forEach(visit);
    }
  }
}

function rewrite(run: Inline[], replace: (part: Inline) => Inline[]): void {
  const next = run.flatMap((part) => {
    if (part.t === "em" || part.t === "strong" || part.t === "del") rewrite(part.c, replace);
    return replace(part);
  });
  run.length = 0;
  for (const part of next) run.push(part);
}

function scan(run: Inline[], accept: (part: Leaf, match: RegExpExecArray) => void): void {
  let joined = "";
  const offsets = new Map<Leaf, number>();
  function collect(list: Inline[]): void {
    for (const part of list) {
      if (part.t === "code" || part.t === "link" || part.t === "unlinked") joined += " ";
      else if ("c" in part) collect(part.c);
      else {
        if (part.t === "text" && !part.literal && part.v.includes("#")) offsets.set(part, joined.length);
        joined += part.t === "mention" ? part.label ?? part.v : part.v;
      }
    }
  }
  collect(run);
  const tokens = /\S+/g;
  let url = false;
  for (const [part, base] of offsets) {
    for (const match of part.v.matchAll(/[a-z0-9][a-z0-9-]{0,39}#([1-9][0-9]{0,15})/g)) {
      const start = base + match.index;
      const end = start + match[0].length;
      if (!Number.isSafeInteger(Number(match[1])) ||
          (start && !/[\s\p{Ps}\p{Pi}"',;*~]$/u.test(joined.slice(Math.max(0, start - 2), start))) ||
          /^[\p{L}\p{N}\p{M}_#@]/u.test(joined.slice(end, end + 2))) continue;
      while (start >= tokens.lastIndex) {
        const token = tokens.exec(joined);
        if (!token) return;
        url = /[\\/=&]|\?\S|:\S|#(?:[^0-9]|$)/.test(token[0]);
      }
      if (!url) accept(part, match);
    }
  }
}

export function taskRefPass<NodeType>(blocks: Block[], draw?: (chip: Chip) => NodeType, visible = true) {
  const refs = new Set<string>();
  const matches = new Map<Inline, RegExpExecArray[]>();
  const chips = new Map<Inline, Chip>();
  let remaining = MAX_RENDER_NODES;
  if (visible) runs(blocks, (run) => scan(run, (part, match) => {
    if (!remaining || (refs.size >= 50 && !refs.has(match[0]))) return;
    remaining--;
    refs.add(match[0]);
    let list = matches.get(part);
    if (!list) matches.set(part, list = []);
    list.push(match);
  }));
  return {
    refs: [...refs],
    limited: false,
    left: MAX_RENDER_NODES,
    links: [] as string[],
    replace(part: Leaf) {
      const chip = chips.get(part);
      if (!chip || this.left < CHIP_NODES || !draw) return;
      this.left -= CHIP_NODES;
      this.links.push(chip.key);
      return draw(chip);
    },
    compose(get: (ref: string) => Item | undefined, label?: (agent: AgentRef) => string, available = MAX_RENDER_NODES / CHIP_NODES) {
      const restore = new Map<Inline, Inline[]>();
      const pending: Array<() => void> = [];
      runs(blocks, (run) => rewrite(run, (part) => {
        const list = matches.get(part);
        if (!list || part.t !== "text") return [part];
        const result: Leaf[] = [];
        let from = 0;
        for (const match of list) {
          const key = match[0];
          const item = get(key);
          if (!item) continue;
          if (pending.length >= available) {
            this.limited = true;
            break;
          }
          if (from < match.index) result.push(leaf(part.v.slice(from, match.index)));
          from = match.index + key.length;
          const source = leaf(key);
          const ref = leaf(`${item.board_slug}#${item.number}`);
          const space = leaf(" ");
          const title = leaf(item.title);
          result.push(ref, space, title);
          restore.set(ref, [source]);
          restore.set(space, []);
          restore.set(title, []);
          pending.push(() => {
            const safeTitle = redactText(title.v);
            const text = redactText(ref.v + space.v + safeTitle);
            chips.set(source, { item, ref: ref.v, title: safeTitle, text, key });
          });
        }
        if (!from) return [part];
        if (from < part.v.length) result.push(leaf(part.v.slice(from)));
        return result;
      }));
      if (pending.length) {
        redactParsed(blocks, label);
        runs(blocks, (run) => rewrite(run, (part) => restore.get(part) ?? [part]));
        pending.forEach((finish) => finish());
      }
      return chips;
    },
  };
}
