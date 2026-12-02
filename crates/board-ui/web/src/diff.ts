// A small line diff for "description edited": the common prefix and suffix
// are trimmed, the middle is an LCS over lines (bounded: past MAX_CELLS the
// middle is shown as removed then added). Pure and unit-tested; the view
// renders lines as text, never HTML.

export type DiffOp = " " | "+" | "-";

export interface DiffLine {
  op: DiffOp;
  text: string;
}

/** Unchanged lines folded away between changes. */
export interface DiffSkip {
  op: "skip";
  count: number;
}

/** The largest LCS table (lines × lines) computed; descriptions are at most 64 KiB. */
export const MAX_CELLS = 4_000_000;

function lines(text: string): string[] {
  return text === "" ? [] : text.replace(/\r\n?/g, "\n").split("\n");
}

export function lineDiff(before: string, after: string): DiffLine[] {
  const a = lines(before);
  const b = lines(after);
  let start = 0;
  while (start < a.length && start < b.length && a[start] === b[start]) start += 1;
  let endA = a.length;
  let endB = b.length;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) {
    endA -= 1;
    endB -= 1;
  }
  const out: DiffLine[] = a.slice(0, start).map((line) => ({ op: " ", text: line }));
  const midA = a.slice(start, endA);
  const midB = b.slice(start, endB);
  const n = midA.length;
  const m = midB.length;
  if (n === 0 || m === 0 || (n + 1) * (m + 1) > MAX_CELLS) {
    for (const line of midA) out.push({ op: "-", text: line });
    for (const line of midB) out.push({ op: "+", text: line });
  } else {
    // table[i][j]: the LCS length of midA[i..] and midB[j..].
    const width = m + 1;
    const table = new Uint32Array((n + 1) * width);
    for (let i = n - 1; i >= 0; i -= 1) {
      for (let j = m - 1; j >= 0; j -= 1) {
        table[i * width + j] = midA[i] === midB[j] ? (table[(i + 1) * width + j + 1] as number) + 1 : Math.max(table[(i + 1) * width + j] as number, table[i * width + j + 1] as number);
      }
    }
    let i = 0;
    let j = 0;
    while (i < n && j < m) {
      if (midA[i] === midB[j]) {
        out.push({ op: " ", text: midA[i] as string });
        i += 1;
        j += 1;
      } else if ((table[(i + 1) * width + j] as number) >= (table[i * width + j + 1] as number)) {
        out.push({ op: "-", text: midA[i] as string });
        i += 1;
      } else {
        out.push({ op: "+", text: midB[j] as string });
        j += 1;
      }
    }
    for (; i < n; i += 1) out.push({ op: "-", text: midA[i] as string });
    for (; j < m; j += 1) out.push({ op: "+", text: midB[j] as string });
  }
  for (const line of a.slice(endA)) out.push({ op: " ", text: line });
  return out;
}

/** Keeps `context` unchanged lines around each change and folds longer unchanged runs. */
export function foldDiff(diff: readonly DiffLine[], context = 2): Array<DiffLine | DiffSkip> {
  const keep = new Array<boolean>(diff.length).fill(false);
  diff.forEach((line, index) => {
    if (line.op === " ") return;
    for (let k = Math.max(0, index - context); k <= Math.min(diff.length - 1, index + context); k += 1) keep[k] = true;
  });
  const out: Array<DiffLine | DiffSkip> = [];
  let skipped = 0;
  diff.forEach((line, index) => {
    if (keep[index]) {
      if (skipped > 0) out.push({ op: "skip", count: skipped });
      skipped = 0;
      out.push(line);
    } else {
      skipped += 1;
    }
  });
  if (skipped > 0) out.push({ op: "skip", count: skipped });
  return out;
}
