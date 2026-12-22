import { mayRedact, redactEdits } from "../safeLinks";
import { redactShown } from "./previewCut";

type CsvResult = { rows: string[][]; header: boolean } | { error: string };
export const hiddenCsv = { error: "Shown as source, because this file contains a hidden value." };

function dataField(value: string): boolean {
  const field = value.trim();
  return !field || Number.isFinite(Number(field)) || /^(?:true$|false$|\d{4}-\d\d-\d\d)/i.test(field);
}

export function parseCsv(text: string): CsvResult {
  const rows: string[][] = [];
  const quotes = { error: "Invalid CSV quotes. Showing source." };
  let offset = text.startsWith("\uFEFF") ? 1 : 0;
  let cells = 0;
  while (offset < text.length) {
    const row: string[] = [];
    if (text[offset] !== "\r" && text[offset] !== "\n") {
      for (;;) {
        if (rows.length === 10000 || cells === 100000 || row.length === 256) {
          return { error: "Table limit: 10,000 rows, 100,000 cells or 256 columns. Showing source." };
        }
        let field: string;
        if (text[offset] === '"') {
          const start = ++offset;
          for (;;) {
            offset = text.indexOf('"', offset);
            if (offset < 0) return quotes;
            if (text[offset + 1] !== '"') break;
            offset += 2;
          }
          field = text.slice(start, offset++).replaceAll('""', '"');
          if (offset < text.length && !",\r\n".includes(text[offset]!)) return quotes;
        } else {
          const start = offset;
          while (offset < text.length && !",\r\n".includes(text[offset]!)) {
            if (text[offset] === '"') return quotes;
            offset++;
          }
          field = text.slice(start, offset);
        }
        if (mayRedact(field) && redactShown(field, true) !== field) return hiddenCsv;
        row.push(field);
        cells++;
        if (text[offset] !== ",") break;
        offset++;
      }
      if (rows[0] && row.length !== rows[0].length) {
        return { error: `Row ${rows.length + 1} has ${row.length} fields. Expected ${rows[0].length}. Showing source.` };
      }
      rows.push(row);
    }
    if (text[offset] === "\r") offset++;
    if (text[offset] === "\n") offset++;
  }
  if (!rows[0]) return { error: "No CSV rows found. Showing source." };
  if (mayRedact(text)) {
    const edges = new Set<number>();
    let joined = "";
    for (const row of rows) for (const field of row) {
      edges.add(joined.length);
      joined += field.trim();
    }
    if (redactEdits(joined, edges, true, false).length) return hiddenCsv;
  }
  const header = rows[0].some(field => /[a-z]/i.test(field)) && rows.some((row, index) => index > 0 && row.some(dataField));
  return { rows, header };
}
