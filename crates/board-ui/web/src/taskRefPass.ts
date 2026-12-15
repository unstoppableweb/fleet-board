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
  const pieces: string[] = [];
  const offsets = new Map<Leaf, number>();
  let offset = 0;
  function collect(list: Inline[], eligible: boolean): void {
    for (const part of list) {
      if ("c" in part) collect(part.c, eligible && part.t !== "link" && part.t !== "unlinked");
      else {
        if (eligible && part.t === "text" && !part.literal && part.v.includes("#")) offsets.set(part, offset);
        const value = part.t === "mention" ? part.label ?? part.v : part.v;
        pieces.push(value);
        offset += value.length;
      }
    }
  }
  collect(run, true);
  if (!offsets.size) return;
  const joined = pieces.join("");
  let tokenEnd = 0;
  let url = false;
  for (const [part, base] of offsets) {
    for (const match of part.v.matchAll(/[a-z0-9][a-z0-9-]{0,39}#([1-9][0-9]{0,15})/g)) {
      const start = base + match.index;
      const end = start + match[0].length;
      if (!Number.isSafeInteger(Number(match[1])) ||
          (start && !/[\s\p{Ps}\p{Pi}"',;*~]$/u.test(joined.slice(Math.max(0, start - 2), start))) ||
          /^[\p{L}\p{N}\p{M}_#@]/u.test(joined.slice(end, end + 2))) continue;
      if (start >= tokenEnd) {
        let left = start;
        while (left > 0 && !/\s/.test(joined.charAt(left - 1))) left--;
        tokenEnd = end;
        while (tokenEnd < joined.length && !/\s/.test(joined.charAt(tokenEnd))) tokenEnd++;
        url = /[\\/=&]|\?\S|:\S|#(?:[^0-9]|$)/.test(joined.slice(left, tokenEnd));
      }
      if (!url) accept(part, match);
    }
  }
}

export function taskRefPass(blocks: Block[]) {
  const refs = new Map<string, number>();
  const matches = new Map<Inline, RegExpExecArray[]>();
  let remaining = MAX_RENDER_NODES;
  runs(blocks, (run) => scan(run, (part, match) => {
    if (!remaining || (refs.size >= 50 && !refs.has(match[0]))) return;
    remaining--;
    refs.set(match[0], 0);
    let list = matches.get(part);
    if (!list) matches.set(part, list = []);
    list.push(match);
  }));
  return {
    refs: [...refs.keys()],
    compose(get: (ref: string) => Item | undefined, label?: (agent: AgentRef) => string, available = MAX_RENDER_NODES / CHIP_NODES) {
      const chips = new Map<Inline, Chip>();
      const restore = new Map<Inline, Inline[]>();
      const pending: Array<() => void> = [];
      runs(blocks, (run) => rewrite(run, (part) => {
        const list = matches.get(part);
        if (!list || part.t !== "text") return [part];
        const result: Leaf[] = [];
        let from = 0;
        for (const match of list) {
          if (pending.length >= available) break;
          const key = match[0];
          const item = get(key);
          if (!item) continue;
          if (from < match.index) result.push(leaf(part.v.slice(from, match.index)));
          from = match.index + key.length;
          const count = (refs.get(key) ?? 0) + 1;
          refs.set(key, count);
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
            chips.set(source, { item, ref: ref.v, title: safeTitle, text, key: `${key}:${count}` });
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
