// One item's attachments (its own and its comments'), for the panel's
// Attachments section and the comment chips. Framework-agnostic.
// Rules (phase 13, ARCHITECTURE §5):
// - an attachment never changes once written, so the set is keyed by id and
//   a read only adds what it does not hold;
// - a removal is final: `attachment_removed` (or the panel's own delete)
//   leaves a tombstone, so a page or comment read from before it (an older
//   response than the last applied seq) never restores the attachment;
// - sources are `list_attachments` pages (the item's and its comments',
//   ordered by id), the `attachments` of every comment read, the panel's own
//   uploads and the events; a reload (a new timeline) empties it.
import type { Attachment, AttachmentId, CommentId, ItemId, PageToken } from "../api/types";

/** Content types previewed as an `<img>` from a `blob:` URL: rasters only, never SVG or HTML. */
export const PREVIEW_TYPES: ReadonlySet<string> = new Set(["image/png", "image/jpeg", "image/gif", "image/webp"]);

/** Text types the preview shows as text (`text/markdown` renders; the others are monospace). */
export const TEXT_PREVIEW_TYPES: ReadonlySet<string> = new Set(["text/markdown", "text/plain", "text/csv", "text/x-log", "application/json"]);

/** How much of a text attachment the preview reads first; the stream is cancelled there. */
export const TEXT_PREVIEW_MAX = 256 * 1024;

/** The largest text file "Show all" reads whole; past it, the preview offers the download. */
export const SHOW_ALL_MAX = 2 * 1024 * 1024;

export type PreviewKind = "image" | "markdown" | "json" | "text" | "none";

/**
 * How an attachment previews, from a content type (its essence, parameters
 * ignored): a raster `image`, rendered `markdown`, pretty-printed `json`,
 * monospace `text`, or `none` (a download). Judged by the stored type and
 * the response's, never the name; never SVG or HTML.
 */
export function previewKind(contentType: string): PreviewKind {
  const essence = (contentType.split(";")[0] ?? "").trim().toLowerCase();
  if (PREVIEW_TYPES.has(essence)) return "image";
  if (essence === "text/markdown") return "markdown";
  if (essence === "application/json") return "json";
  return TEXT_PREVIEW_TYPES.has(essence) ? "text" : "none";
}

/** Whether an attachment shows inline as a raster image: judged by its stored `content_type`, never its name. */
export function isPreviewable(attachment: Pick<Attachment, "content_type">): boolean {
  return previewKind(attachment.content_type) === "image";
}

/** The largest pretty-printed JSON the preview builds; past it, the file shows as it is. */
export const PRETTY_JSON_MAX = 1024 * 1024;
/** The deepest nesting the preview pretty-prints. */
export const PRETTY_JSON_DEPTH = 64;

/** Whether JSON `text` nests deeper than PRETTY_JSON_DEPTH: one pass, before anything is parsed. */
function tooDeep(text: string): boolean {
  let depth = 0;
  let inString = false;
  for (let i = 0; i < text.length; i += 1) {
    const c = text[i];
    if (inString) {
      if (c === "\\") i += 1;
      else if (c === '"') inString = false;
    } else if (c === '"') inString = true;
    else if (c === "[" || c === "{") {
      depth += 1;
      if (depth > PRETTY_JSON_DEPTH) return true;
    } else if (c === "]" || c === "}") depth -= 1;
  }
  return false;
}

/** Thrown by `prettyBounded` when the output would pass PRETTY_JSON_MAX or the nesting PRETTY_JSON_DEPTH. */
const TOO_BIG = Symbol("too big");

/** How much of one string is escaped at a time, so no step builds more than a few times this. */
const STRING_CHUNK = 4096;

/**
 * `JSON.stringify(value, null, 2)` for a value from `JSON.parse`, counting
 * the output as it is built and stopping (null) as soon as it would pass
 * PRETTY_JSON_MAX characters: the expansion is never built, even for values
 * that print longer than they are written (`1e20`, escapes, indentation).
 */
function prettyBounded(value: unknown): string | null {
  const parts: string[] = [];
  let size = 0;
  const push = (part: string): void => {
    size += part.length;
    if (size > PRETTY_JSON_MAX) throw TOO_BIG;
    parts.push(part);
  };
  const pushString = (text: string): void => {
    // Every character prints as at least one: stop before escaping what cannot fit.
    if (size + text.length + 2 > PRETTY_JSON_MAX) throw TOO_BIG;
    push('"');
    for (let i = 0; i < text.length; ) {
      let end = Math.min(i + STRING_CHUNK, text.length);
      // Never split a surrogate pair (each half alone would print escaped).
      const last = text.charCodeAt(end - 1);
      if (end < text.length && last >= 0xd800 && last <= 0xdbff) end -= 1;
      push(JSON.stringify(text.slice(i, end)).slice(1, -1));
      i = end;
    }
    push('"');
  };
  const walk = (v: unknown, indent: string, depth: number): void => {
    if (v === null || typeof v === "boolean" || typeof v === "number") {
      push(JSON.stringify(v));
      return;
    }
    if (typeof v === "string") {
      pushString(v);
      return;
    }
    if (depth >= PRETTY_JSON_DEPTH) throw TOO_BIG;
    const inner = `${indent}  `;
    if (Array.isArray(v)) {
      if (v.length === 0) return push("[]");
      push("[");
      v.forEach((item: unknown, i) => {
        push(i === 0 ? `\n${inner}` : `,\n${inner}`);
        walk(item, inner, depth + 1);
      });
      push(`\n${indent}]`);
      return;
    }
    const record = v as Record<string, unknown>;
    const keys = Object.keys(record);
    if (keys.length === 0) return push("{}");
    push("{");
    keys.forEach((key, i) => {
      push(i === 0 ? `\n${inner}` : `,\n${inner}`);
      pushString(key);
      push(": ");
      walk(record[key], inner, depth + 1);
    });
    push(`\n${indent}}`);
  };
  try {
    walk(value, "", 0);
  } catch (error) {
    if (error === TOO_BIG) return null;
    throw error;
  }
  return parts.join("");
}

/**
 * JSON text as the preview shows it: pretty-printed with two spaces when the
 * whole file parses and the result stays within PRETTY_JSON_MAX characters
 * and PRETTY_JSON_DEPTH levels, else as it is (a cut-off head, not JSON
 * after all, or a file built to expand). The bound holds while printing.
 */
export function prettyJson(text: string, whole: boolean): string {
  if (!whole || text.length > PRETTY_JSON_MAX || tooDeep(text)) return text;
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return text;
  }
  return prettyBounded(value) ?? text;
}

/** The previous or next attachment in a group (a comment's, or the item's own), wrapping around; null alone. */
export function stepAttachment<T extends { id: string }>(group: readonly T[], id: string, delta: 1 | -1): T | null {
  if (group.length < 2) return null;
  const at = group.findIndex((a) => a.id === id);
  if (at < 0) return null;
  return group[(at + delta + group.length) % group.length] ?? null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** An attachment from an event or a read, or undefined when malformed. */
export function readAttachment(value: unknown): Attachment | undefined {
  if (!isRecord(value)) return undefined;
  const { id, item_id, name, size, content_type, uploader, created_at, comment_id } = value;
  if (typeof id !== "string" || typeof item_id !== "string" || typeof name !== "string" || typeof size !== "number" || typeof content_type !== "string" || typeof created_at !== "number") return undefined;
  if (!isRecord(uploader) || typeof uploader.id !== "string" || typeof uploader.name !== "string") return undefined;
  if (comment_id !== undefined && typeof comment_id !== "string") return undefined;
  return value as unknown as Attachment;
}

/** A size in human units (binary: 1 KB = 1024 B), e.g. `512 B`, `1.5 KB`, `25 MB`. */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "?";
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  const rounded = value < 10 ? Math.round(value * 10) / 10 : Math.round(value);
  return `${rounded} ${units[unit]}`;
}

/**
 * Whether to offer removal: the uploader, the item's owner or a board admin
 * (`board.roles`). The daemon's `forbidden` is the final word.
 */
export function canRemoveAttachment(attachment: Pick<Attachment, "uploader">, self: string | null, owner: string | undefined, admin = false): boolean {
  if (admin) return true;
  return self !== null && (attachment.uploader.id === self || owner === self);
}

/** An attachment refusal in words for a notice, or undefined for errors the caller words itself. */
export function attachmentErrorText(error: unknown, name?: string): string | undefined {
  if (!isRecord(error)) return undefined;
  const details = isRecord(error.details) ? error.details : {};
  const what = name === undefined ? "the file" : name;
  switch (details.reason) {
    case "too_large":
      return typeof details.limit === "number" ? `${what} is larger than the ${formatBytes(details.limit)} limit` : `${what} is too large`;
    case "quota_exceeded":
      return typeof details.limit === "number" ? `the board's ${formatBytes(details.limit)} of attachments is used up` : "the board's attachment quota is used up";
    case "too_many_attachments":
      return `a comment can carry at most ${typeof details.limit === "number" ? details.limit : 20} attachments`;
    case "attachment_removal":
      return `only the uploader, the item's owner or a board admin may remove ${what}`;
    default:
      return undefined;
  }
}

/**
 * A multi-file upload's outcome in words, for the panel's notice: which
 * files attached and why each other one did not. Empty when all attached.
 */
export function uploadSummary(outcome: { attached: ReadonlyArray<Pick<Attachment, "name">>; failed: ReadonlyArray<{ name: string; error: unknown }> }): string {
  if (outcome.failed.length === 0) return "";
  const reasons = outcome.failed.map(({ name, error }) => `${name} (${attachmentErrorText(error) ?? (error instanceof Error ? error.message : "error")})`);
  const failed = `Could not attach ${reasons.join(", ")}.`;
  if (outcome.attached.length === 0) return failed;
  return `Attached ${outcome.attached.map((a) => a.name).join(", ")}. ${failed}`;
}

function byId(a: Attachment, b: Attachment): number {
  return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
}

export class AttachmentSet {
  private readonly held = new Map<AttachmentId, Attachment>();
  /** Removed ids: final for this timeline (ids are never reused). */
  private readonly removed = new Set<AttachmentId>();
  private sorted: Attachment[] | null = [];
  private byComment: Map<CommentId, Attachment[]> | null = new Map();
  /** The `list_attachments` paging: the next token, and whether any page is in. */
  next: PageToken | undefined;
  loaded = false;

  constructor(private readonly item: () => ItemId | null) {}

  get size(): number {
    return this.held.size;
  }

  /** Every held attachment in upload order (ids are UUIDv7). */
  get all(): readonly Attachment[] {
    this.sorted ??= [...this.held.values()].sort(byId);
    return this.sorted;
  }

  /** Whether `list_attachments` has more pages. */
  get complete(): boolean {
    return this.loaded && this.next === undefined;
  }

  /** A comment's attachments in upload order. */
  forComment(comment: CommentId): readonly Attachment[] {
    if (this.byComment === null) {
      const index = new Map<CommentId, Attachment[]>();
      for (const attachment of this.all) {
        if (attachment.comment_id === undefined) continue;
        const list = index.get(attachment.comment_id);
        if (list === undefined) index.set(attachment.comment_id, [attachment]);
        else list.push(attachment);
      }
      this.byComment = index;
    }
    return this.byComment.get(comment) ?? [];
  }

  has(id: AttachmentId): boolean {
    return this.held.has(id);
  }

  wasRemoved(id: AttachmentId): boolean {
    return this.removed.has(id);
  }

  /** Adds attachments read or written (a page, a comment read, an upload's answer, an event); returns whether any was new. */
  add(attachments: Iterable<unknown>): boolean {
    let changed = false;
    const item = this.item();
    for (const value of attachments) {
      const attachment = readAttachment(value);
      if (attachment === undefined || (item !== null && attachment.item_id !== item)) continue;
      if (this.removed.has(attachment.id) || this.held.has(attachment.id)) continue;
      this.held.set(attachment.id, attachment);
      changed = true;
    }
    if (changed) this.invalidate();
    return changed;
  }

  /** A removal (its event, or the panel's own delete): final. Returns whether anything changed. */
  remove(id: AttachmentId): boolean {
    this.removed.add(id);
    if (!this.held.delete(id)) return false;
    this.invalidate();
    return true;
  }

  /** A `list_attachments` page. */
  page(items: readonly Attachment[], next: PageToken | undefined): boolean {
    const changed = !this.loaded || this.next !== next;
    this.loaded = true;
    this.next = next;
    return this.add(items) || changed;
  }

  /** Empties the set for a new timeline (a reload): tombstones included. */
  reset(): void {
    this.held.clear();
    this.removed.clear();
    this.next = undefined;
    this.loaded = false;
    this.invalidate();
  }

  private invalidate(): void {
    this.sorted = null;
    this.byComment = null;
  }
}
