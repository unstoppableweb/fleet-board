// The rich comment input, loaded lazily by the item panel
// (`lazy.tsx`): a plain-text contenteditable where a picked member becomes an
// inline chip with their live status, Linear-style, made agent-aware.
//
// - Typing `@` and a prefix opens the typeahead (board members first, then
//   other agents and people, `suggestAgents`); arrows move, Enter or Tab
//   picks, Escape closes the list only. Not after `\@`, in code (a closed or
//   still-open backtick span, a fence), in a URL or an email address: there
//   the daemon would not read a mention either (`richText.ts`).
// - A chip is one unit: Backspace right after it (Delete right before it)
//   removes it whole; pasted text's `@names` become chips.
// - The value is the stored text (`serialize`): each chip as `@handle`, so it
//   stays a real mention that notifies and renders as before everywhere.
// - A chip shows a presence dot and `@handle` (bidi-isolated, labelled by
//   the handle), its status as its title and accessible description, and a
//   flag when the item waits on that member; it follows presence live. Its
//   push-reach mark follows the handle, and the mark's
//   words join the status; the mark's module loads on the first `@` or chip.
//
// The DOM is the source of truth while typing (native text editing, IME);
// a pick, a paste and a chip deletion read it into the model, apply the
// pure operation and rebuild it. Agent-written names are text nodes only.
import { createEffect, createMemo, createSignal, For, on, onCleanup, onMount, Show, type Accessor, type JSX } from "solid-js";
import type { Agent, BoardRole } from "../api/types";
import { highlightedIndex, listMemberRoles, MODIFIER_KEYS, suggestAgents } from "../mentionSuggest";
import { chipStatus, deleteBackward, deleteForward, demoteChips, normalize, parseText, pick, queryAt, replaceRange, serialize, sliceSegments, type ChipAgent, type Pos, type RichQuery, type Segment } from "../richText";
import { noteEdit } from "../navGuard";
import { minuteNow } from "./clock";
import type { MentionDirectory } from "./MentionField";
import { redactText } from "../safeLinks";
import { withStyles } from "../lazyStyles";
import { setClipboardData } from "../egress";

export interface RichInputProps {
  /** The stored text; setting another value (a clear after posting) rebuilds the editor. */
  value: string;
  onInput: (value: string) => void;
  /** Without one there is no typeahead and pasted names stay text. */
  directory?: MentionDirectory;
  /** The agent the item waits on, if any: its chips are flagged. */
  waitingOn?: Accessor<string | undefined>;
  label: string;
  placeholder: string;
  testid: string;
  /** `comment` (3 lines) or `reply` (2 lines). */
  size?: "comment" | "reply";
  readOnly?: boolean;
  /** Keys the list does not take (Ctrl/Cmd+Enter posts, for instance). */
  onKeyDown?: (event: KeyboardEvent) => void;
  /** Receives the editor element (focus, tests). */
  ref?: (element: HTMLDivElement) => void;
  /**
   * Files pasted or dropped into the editor (an image copied to the clipboard, say): the host
   * attaches them to the comment. Without it, files are ignored (and never delete a selection).
   */
  onFiles?: (files: File[]) => void;
}

let inputs = 0;

/**
 * The push-reach mark, loaded with a dynamic `import()` on
 * the first `@` or chip, never with the task panel (docs/agents/web.md,
 * "Bundle budget"). A failed load is forgotten, so the next `@` or chip
 * change imports again; until it loads, no mark and no push words show.
 */
type MarkModule = typeof import("./DeliveryMark");
let markModule: MarkModule | undefined;
let markPending: Promise<MarkModule> | undefined;

function loadMark(): Promise<MarkModule> {
  markPending ??= withStyles(() => import("./DeliveryMark")).then(
    (module) => (markModule = module),
    (error: unknown) => {
      markPending = undefined;
      throw error;
    },
  );
  return markPending;
}

type MemberRead = "pending" | "ranked" | "failed";
type Roles = { roles: Accessor<ReadonlyMap<string, BoardRole | undefined>>; state: Accessor<MemberRead>; want: () => void };

/** Each directory's member roles (one panel's board), read once when first needed; `state` says where that read stands. */
const memberRoles = new WeakMap<MentionDirectory, Roles>();

function rolesOf(directory: MentionDirectory): Roles {
  let entry = memberRoles.get(directory);
  if (entry === undefined) {
    const [roles, setRoles] = createSignal<ReadonlyMap<string, BoardRole | undefined>>(new Map());
    const [state, setState] = createSignal<MemberRead>("pending");
    let asked = false;
    entry = {
      roles,
      state,
      want: () => {
        if (asked) return;
        asked = true;
        // A rejected read leaves the suggestions as they are, unranked, and chips show no role.
        listMemberRoles(directory.rpc, directory.boardId).then(
          (read) => {
            setRoles(read);
            setState("ranked");
          },
          () => setState("failed"),
        );
      },
    };
    memberRoles.set(directory, entry);
  }
  return entry;
}

// ---- The DOM <-> model glue --------------------------------------------------------

const CHIP = "chip";

/** Whether a node is one of this editor's chips. */
const isChip = (node: Node): node is HTMLElement => node instanceof HTMLElement && node.dataset[CHIP] !== undefined;

/**
 * The editor's content as segments. A trailing `<br>` (the browser's or ours)
 * is layout only. A chip carries only its agent's id; `nameOf` gives the
 * handle it serializes to, from the editor's memory, so a handle never sits
 * in the DOM (a token-shaped one would show a token).
 */
function readModel(root: HTMLElement, nameOf: (id: string) => string): Segment[] {
  const out: Segment[] = [];
  const walk = (parent: Node): void => {
    parent.childNodes.forEach((node, index) => {
      if (node.nodeType === Node.TEXT_NODE) out.push({ t: "text", text: node.nodeValue ?? "" });
      else if (isChip(node)) {
        const id = node.dataset.agent ?? "";
        out.push({ t: "chip", agent: { id, name: nameOf(id) } });
      }
      else if (node.nodeName === "BR") {
        if (!(parent === root && index === root.childNodes.length - 1)) out.push({ t: "text", text: "\n" });
      } else if (node.nodeName === "DIV" || node.nodeName === "P") {
        // A line the browser wrapped in a block (contenteditable without plaintext-only).
        if (out.length > 0) out.push({ t: "text", text: "\n" });
        walk(node);
      } else walk(node);
    });
  };
  walk(root);
  return normalize(out);
}

/** The caret units a node holds (text: its length, a chip or a line break: one). */
function unitsOf(node: Node, root: HTMLElement): number {
  if (node.nodeType === Node.TEXT_NODE) return (node.nodeValue ?? "").length;
  if (isChip(node)) return 1;
  if (node.nodeName === "BR") return node.parentNode === root && node === root.lastChild ? 0 : 1;
  let sum = node.nodeName === "DIV" || node.nodeName === "P" ? (node.previousSibling ? 1 : 0) : 0;
  node.childNodes.forEach((child) => (sum += unitsOf(child, root)));
  return sum;
}

/** A DOM position (container, offset) as a model position. */
function domToPos(root: HTMLElement, container: Node, offset: number): Pos {
  let pos = 0;
  let found = false;
  const walk = (parent: Node): void => {
    const children = Array.from(parent.childNodes);
    for (let i = 0; i < children.length && !found; i += 1) {
      const node = children[i] as Node;
      if (parent === container && i === offset) {
        found = true;
        return;
      }
      if (node === container) {
        pos += node.nodeType === Node.TEXT_NODE ? offset : 0;
        if (node.nodeType !== Node.TEXT_NODE) walk(node);
        found = true;
        return;
      }
      if (isChip(node) && node.contains(container)) {
        pos += 1;
        found = true;
        return;
      }
      if (node.contains(container)) {
        if ((node.nodeName === "DIV" || node.nodeName === "P") && node.previousSibling) pos += 1;
        walk(node);
        return;
      }
      pos += unitsOf(node, root);
    }
  };
  walk(root);
  return pos;
}

/** The current selection as model positions, if it is in the editor. */
function selectionRange(root: HTMLElement): { from: Pos; to: Pos } | null {
  const selection = root.ownerDocument.getSelection();
  if (!selection || selection.rangeCount === 0) return null;
  const range = selection.getRangeAt(0);
  if (!root.contains(range.startContainer) || !root.contains(range.endContainer)) return null;
  return { from: domToPos(root, range.startContainer, range.startOffset), to: domToPos(root, range.endContainer, range.endOffset) };
}

/** Puts the caret at a model position of a freshly rendered (flat) editor. */
/** Scrolls the editor so a caret it placed is in view (after an Enter at the bottom of a long draft). */
function reveal(root: HTMLElement, range: Range): void {
  let rect = range.getBoundingClientRect();
  if (rect.top === 0 && rect.bottom === 0) {
    // A caret between nodes (after a newline's `<br>`) has no rectangle: measure a marker there.
    const marker = root.ownerDocument.createElement("span");
    range.insertNode(marker);
    rect = marker.getBoundingClientRect();
    marker.remove();
    const selection = root.ownerDocument.getSelection();
    selection?.removeAllRanges();
    selection?.addRange(range);
  }
  // Right after a newline the browser measures the caret at the end of the line before; the
  // caret shows on the next line, one line further down.
  const node = range.startContainer;
  const afterNewline = node.nodeType === Node.TEXT_NODE && range.startOffset > 0 && (node as Text).data[range.startOffset - 1] === "\n";
  const extra = afterNewline ? Number.parseFloat(getComputedStyle(root).lineHeight) || 20 : 0;
  const box = root.getBoundingClientRect();
  const bottom = rect.bottom + extra;
  if (bottom > box.bottom) root.scrollTop += bottom - box.bottom;
  else if (rect.top < box.top) root.scrollTop -= box.top - rect.top;
}

function placeCaret(root: HTMLElement, pos: Pos): void {
  const selection = root.ownerDocument.getSelection();
  if (!selection) return;
  let left = pos;
  const range = root.ownerDocument.createRange();
  for (let i = 0; i < root.childNodes.length; i += 1) {
    const node = root.childNodes[i] as Node;
    const size = unitsOf(node, root);
    if (node.nodeType === Node.TEXT_NODE && left <= size) {
      range.setStart(node, left);
      range.collapse(true);
      selection.removeAllRanges();
      selection.addRange(range);
      reveal(root, range);
      return;
    }
    if (left === 0) {
      range.setStart(root, i);
      range.collapse(true);
      selection.removeAllRanges();
      selection.addRange(range);
      reveal(root, range);
      return;
    }
    left -= size;
  }
  range.selectNodeContents(root);
  range.collapse(false);
  selection.removeAllRanges();
  selection.addRange(range);
      reveal(root, range);
}

/**
 * The editor's main component. One instance per comment box; the list's
 * options and chips are built from agent-written names as text only.
 */
export function RichInput(props: RichInputProps): JSX.Element {
  let root!: HTMLDivElement;
  const listId = `rich-mention-list-${(inputs += 1)}`;
  const directory = (): MentionDirectory | undefined => props.directory;
  const members = (): ReturnType<typeof rolesOf> | undefined => {
    const d = directory();
    return d === undefined ? undefined : rolesOf(d);
  };
  /** An editing session: from the first `@` until the editor loses focus or a pick ends it. */
  const [session, setSession] = createSignal(false);
  /** Where the member read stands, for the editing session. */
  const membersState = (): MemberRead | undefined => {
    const m = members();
    return m !== undefined && session() ? m.state() : undefined;
  };
  const agentsByName = createMemo(() => new Map((directory()?.agents() ?? []).map((a) => [a.name.toLowerCase(), a])));
  const agentsById = createMemo(() => new Map((directory()?.agents() ?? []).map((a) => [a.id, a])));
  /** A pasted or stored name as a chip: only active agents the directory knows. */
  /**
   * Whether an agent can be mentioned now: active in the directory and not
   * disabled or expired by its live presence (the directory is read once;
   * presence follows changes), so a pick or a paste never makes a chip the
   * daemon would refuse as `disabled`.
   */
  const mentionable = (agent: Agent): boolean => {
    if (agent.state !== "active") return false;
    const live = directory()?.presenceOf?.({ id: agent.id, presence: agent.presence })?.state;
    return live !== "disabled" && live !== "expired";
  };
  const resolve = (name: string): ChipAgent | undefined => {
    const agent = agentsByName().get(name);
    return agent !== undefined && mentionable(agent) ? { id: agent.id, name: agent.name } : undefined;
  };
  /**
   * Each chip's handle by its agent's id, in this editor's memory only: the
   * chip in the DOM carries the id, never the handle.
   */
  const chipNames = new Map<string, string>();
  /** The mark's module once loaded (shared by every input); asked for by `wantMark`. */
  const [mark, setMark] = createSignal<MarkModule | undefined>(markModule);
  let alive = true;
  onCleanup(() => (alive = false));
  const wantMark = (): void => {
    if (mark() !== undefined) return;
    loadMark().then(
      (module) => {
        if (alive) setMark(() => module);
      },
      () => {
        // No marks; the next `@` or chip change tries again.
      },
    );
  };
  const chipName = (id: string): string => chipNames.get(id) ?? agentsById().get(id)?.name ?? "";
  /** The editor's content as segments, its chips named from memory. */
  const model = (): Segment[] => readModel(root, chipName);

  const [query, setQuery] = createSignal<RichQuery | null>(null);
  /** The agent the user moved to (arrow keys, the pointer); null: the first row. */
  const [activeId, setActiveId] = createSignal<string | null>(null);
  /** An Enter or Tab pressed before the member ranking was final: it picks once the read has ended. */
  let waiting = false;
  /** Goes up on every user event in the editor: a key, an input, a click, a change of the selection, a pointer move over a row. */
  let touched = 0;
  /** The touch counter when the waiting key was queued. */
  let queuedAt = 0;
  /** Typing was the last thing to move the caret: the next selection event is its own, not a change of the user's. */
  let typed = false;
  const [empty, setEmpty] = createSignal(true);
  /** Bumped whenever chips may have been added or removed: their statuses are refreshed. */
  const [chips, bumpChips] = createSignal(0, { equals: false });
  /** How many chips the editor held after the last input (typing alone leaves the set as it was). */
  let chipCount = 0;
  /** The value the editor's content serializes to, as last told to the caller. */
  let last = "";
  /** The editing mode this browser supports: plain text only where it can. */
  const [mode, setMode] = createSignal<"plaintext-only" | "true">("true");

  const suggestions = createMemo((): Agent[] => {
    const q = query();
    const d = directory();
    if (q === null || d === undefined) return [];
    const ids = new Set(members()?.roles().keys() ?? []);
    return suggestAgents((d.agents() ?? []).filter(mentionable), ids, q.prefix);
  });
  const open = (): boolean => suggestions().length > 0;
  const selected = (): number => highlightedIndex(suggestions(), activeId());
  /** The agent the user moved to, while it is still listed: one that left the list is no choice. */
  const chosen = (): string | null => {
    const id = activeId();
    return id !== null && suggestions().some((agent) => agent.id === id) ? id : null;
  };
  // The choice ends when its row leaves the list: a wider prefix later does not bring it back.
  createEffect(() => {
    const id = activeId();
    if (id !== null && !suggestions().some((agent) => agent.id === id)) setActiveId(null);
  });
  const optionId = (index: number): string => `${listId}-${index}`;

  // ---- Rendering the model --------------------------------------------------------

  const chipElement = (agent: ChipAgent): HTMLElement => {
    const doc = root.ownerDocument;
    const chip = doc.createElement("span");
    chip.className = "mention-chip";
    chip.contentEditable = "false";
    chip.dataset[CHIP] = "";
    // The id only: the handle stays in `chipNames`, never in an attribute.
    chip.dataset.agent = agent.id;
    chipNames.set(agent.id, agent.name);
    chip.setAttribute("data-testid", "mention-chip");
    chip.setAttribute("role", "img");
    // Labelled by the handle; the status is the description and the title.
    chip.setAttribute("aria-label", redactText(`@${agent.name}`));
    const dot = doc.createElement("span");
    dot.className = "presence-dot";
    dot.setAttribute("aria-hidden", "true");
    const name = doc.createElement("bdi");
    name.className = "mention-chip-name";
    name.textContent = redactText(`@${agent.name}`);
    // The "waiting" flag is the stylesheet's (`::after`, from `data-waited`): no text to copy.
    chip.append(dot, name);
    return chip;
  };

  /** Rebuilds the editor from a model (flat: text nodes and chips; a `<br>` keeps a trailing newline visible). */
  const render = (segments: readonly Segment[], caret?: Pos): void => {
    const doc = root.ownerDocument;
    const nodes: Node[] = segments.map((segment) => (segment.t === "text" ? doc.createTextNode(segment.text) : chipElement(segment.agent)));
    const tail = segments[segments.length - 1];
    if (tail?.t === "text" && tail.text.endsWith("\n")) nodes.push(doc.createElement("br"));
    root.replaceChildren(...nodes);
    if (caret !== undefined) placeCaret(root, caret);
    chipCount = segments.filter((segment) => segment.t === "chip").length;
    bumpChips(0);
  };

  /** Tells the caller the new value, after any change to the content. */
  const changed = (): void => {
    const value = serialize(model());
    setEmpty(value === "");
    if (value !== last) {
      last = value;
      // A paste, a drop, a cut, undo or a pick changes the model with no DOM
      // input event: count it here, so a Discard consent taken before it is
      // void (`navGuard.ts`, PR #93 review run 4).
      noteEdit();
      props.onInput(value);
    }
  };

  // ---- Undo and redo ----------------------------------------------------------------
  // Every rebuilding edit replaces the editor's nodes, which empties the browser's own undo
  // history, so the editor keeps one: model and caret snapshots, taken before each rebuilding
  // edit (`apply`) and, for typing the browser does itself, once per burst (a pause, or another
  // kind of input). Mod+Z, Mod+Shift+Z, Ctrl+Y and `beforeinput` history events run it.
  interface Snapshot {
    segments: Segment[];
    pos: Pos;
  }
  const HISTORY = 100;
  const undoStack: Snapshot[] = [];
  const redoStack: Snapshot[] = [];
  let burst: { kind: string; at: number } | null = null;
  const snapshot = (): Snapshot => {
    const segments = model();
    return { segments, pos: selectionRange(root)?.to ?? segments.reduce((n, seg) => n + (seg.t === "text" ? seg.text.length : 1), 0) };
  };
  /** Records the state before an edit (and forgets what was undone: a new edit ends redo). */
  const record = (): void => {
    undoStack.push(snapshot());
    if (undoStack.length > HISTORY) undoStack.shift();
    redoStack.length = 0;
  };
  const restore = (from: Snapshot[], to: Snapshot[]): void => {
    const target = from.pop();
    if (target === undefined || props.readOnly) return;
    touched += 1;
    to.push(snapshot());
    burst = null;
    render(target.segments, target.pos);
    changed();
    update();
  };
  const undo = (): void => restore(undoStack, redoStack);
  const redo = (): void => restore(redoStack, undoStack);
  /** Before the browser's own edits (typing, deleting, an input method): one snapshot per burst. */
  const onBeforeInput = (e: InputEvent): void => {
    if (e.inputType === "historyUndo" || e.inputType === "historyRedo") {
      e.preventDefault();
      if (e.inputType === "historyUndo") undo();
      else redo();
      return;
    }
    if (props.readOnly) return;
    const now = performance.now();
    if (burst === null || burst.kind !== e.inputType || now - burst.at > 1000) record();
    burst = { kind: e.inputType, at: now };
  };

  /**
   * Applies an edit's result: render it (a chip the edit left where the
   * daemon would read no mention turns back into text), put the caret,
   * report the value, re-read the query. Every edit goes through here, and
   * each is one step of the undo history.
   */
  const apply = (edit: { segments: Segment[]; pos: Pos }): void => {
    touched += 1;
    record();
    burst = null;
    const result = demoteChips(edit.segments, edit.pos);
    render(result.segments, result.pos);
    changed();
    update();
  };

  // ---- The typeahead ---------------------------------------------------------------

  /** Re-reads the `@prefix` at the caret (after typing, a click or a caret move). */
  const update = (): void => {
    // A read-only box (posting, posted) offers no picks.
    if (directory() === undefined || props.readOnly) {
      setQuery(null);
      setSession(false);
      return;
    }
    // An editor without focus starts no session and asks for no read.
    const range = document.activeElement === root ? selectionRange(root) : null;
    const q = range !== null && range.from === range.to ? queryAt(model(), range.to) : null;
    if (q !== null) {
      members()?.want();
      wantMark();
      setSession(true);
    }
    const before = query();
    setQuery(q);
    if (q === null || before === null || before.start !== q.start) setActiveId(null);
  };

  /** Reads the text and the selection again before a pick: false when the query the list was opened for is gone or changed (start or prefix). */
  const unchanged = (): boolean => {
    const before = query();
    update();
    const now = query();
    return before !== null && now !== null && now.start === before.start && now.prefix === before.prefix;
  };
  const choose = (agent: Agent | undefined): void => {
    const q = query();
    if (agent === undefined || q === null) return;
    setQuery(null);
    setSession(false);
    if (props.readOnly) return;
    apply(pick(model(), q, { id: agent.id, name: agent.name }));
    root.focus();
  };
  // The waiting key takes the first row of the ranked list once the member read has ended, if the user did nothing in the editor since and the read did not fail.
  createEffect(
    on(
      () => members()?.state() ?? "ranked",
      (read) => {
        if (read === "pending" || !waiting) return;
        waiting = false;
        if (read === "failed" || touched !== queuedAt || !unchanged()) return;
        choose(suggestions()[0]);
      },
    ),
  );

  // ---- Events ------------------------------------------------------------------------

  /** When the last input-method composition ended (`performance.now()`), for Safari's commit Enter. */
  let compositionEnded = Number.NEGATIVE_INFINITY;

  /**
   * The editor's keys. A key that belongs to an input-method composition is
   * not the editor's: while composing (`isComposing`), reported with keyCode
   * 229 (WebKit's "processed by the IME"), or an Enter just after
   * `compositionend` (Safari confirms a CJK conversion with an Enter keydown
   * that arrives after the composition ended, `isComposing` false). Such a
   * key never inserts a newline, picks a member or posts (Ctrl/Cmd+Enter in
   * both boxes runs after this guard).
   */
  const onKeyDown = (e: KeyboardEvent): void => {
    if (!MODIFIER_KEYS.has(e.key)) touched += 1;
    // The input method's own keys: left to it (its default commits the conversion).
    if (e.isComposing || e.keyCode === 229) return;
    // Safari's commit Enter after `compositionend`: swallowed, so neither the browser nor the editor adds a newline.
    if (e.key === "Enter" && performance.now() - compositionEnded < 500) {
      e.preventDefault();
      return;
    }
    if (open()) {
      const count = suggestions().length;
      let taken = true;
      switch (e.key) {
        case "ArrowDown":
          setActiveId(suggestions()[(selected() + 1) % count]?.id ?? null);
          break;
        case "ArrowUp":
          setActiveId(suggestions()[(selected() + count - 1) % count]?.id ?? null);
          break;
        case "Enter":
        case "Tab": {
          // Ctrl/Cmd+Enter posts; Shift+Tab moves focus back: neither picks.
          if (e.ctrlKey || e.metaKey || (e.key === "Tab" && e.shiftKey)) {
            taken = false;
            break;
          }
          // Re-read the query first: a selection made since (Ctrl/Cmd+A; its `selectionchange`
          // may not have arrived yet) leaves no query, and the key then does its normal job.
          if (!unchanged()) {
            taken = false;
            break;
          }
          // Before the member ranking is final the first row is not settled: the key waits for it, unless the user moved to a row.
          if ((members()?.state() ?? "ranked") === "pending" && chosen() === null) {
            waiting = true;
            queuedAt = touched;
          } else choose(suggestions()[selected()]);
          break;
        }
        case "Escape":
          // Closes the list only: not the editor, not the panel.
          setQuery(null);
          break;
        default:
          taken = false;
      }
      if (taken) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
    }
    // Undo and redo: the editor's own history (its rebuilds empty the browser's).
    const mod = e.metaKey || e.ctrlKey;
    if (mod && !e.altKey && (e.key === "z" || e.key === "Z" || (e.key === "y" && e.ctrlKey && !e.metaKey))) {
      e.preventDefault();
      if (e.key === "y" || e.shiftKey) redo();
      else undo();
      return;
    }
    props.onKeyDown?.(e);
    if (e.defaultPrevented || props.readOnly) return;
    const range = selectionRange(root);
    if (range === null) return;
    if ((e.key === "Backspace" || e.key === "Delete") && range.from === range.to) {
      const segments = model();
      const result = e.key === "Backspace" ? deleteBackward(segments, range.from) : deleteForward(segments, range.from);
      if (result !== null) {
        e.preventDefault();
        apply(result);
      }
      return;
    }
    if (e.key === "Enter" && !e.ctrlKey && !e.metaKey && !e.altKey) {
      // A newline as text, the same in every browser.
      e.preventDefault();
      apply(replaceRange(model(), range.from, range.to, [{ t: "text", text: "\n" }]));
    }
  };

  /** The files a clipboard or a drop carries, if any. */
  const filesOf = (data: DataTransfer | null): File[] => Array.from(data?.files ?? []);

  const onPaste = (e: ClipboardEvent): void => {
    if (props.readOnly) return;
    // Files (an image copied from a screenshot or a page): attached, never pasted as text, and
    // a clipboard holding only a file never deletes the selection.
    const files = filesOf(e.clipboardData);
    const pasted = e.clipboardData?.getData("text/plain");
    if (files.length > 0 && props.onFiles) {
      e.preventDefault();
      noteEdit();
      props.onFiles(files);
      return;
    }
    // Files and no host to take them (a board without attachments): the text, if any, still
    // pastes; a clipboard holding only a file changes nothing (no deleted selection).
    if (files.length > 0 && (pasted === undefined || pasted === "")) {
      e.preventDefault();
      return;
    }
    const range = selectionRange(root);
    if (pasted === undefined || range === null) return;
    e.preventDefault();
    const normalized = pasted.replace(/\r\n?/g, "\n");
    const inserted = directory() === undefined ? [{ t: "text" as const, text: normalized }] : parseText(normalized, resolve);
    // A pasted name after a backslash or inside code already in the box is not a mention: no chip.
    apply(replaceRange(model(), range.from, range.to, inserted));
  };

  /**
   * A drop: files are attached (as a paste of files is); text goes in as plain text through the
   * same path as a paste, at the drop point, so dropped markup (a forged chip) is never read as
   * a chip, in any browser.
   */
  /** A drag that started in the editor (its own selection): a drop moves it, never copies. */
  let dragged: { from: Pos; to: Pos } | null = null;
  const onDragStart = (): void => {
    const range = selectionRange(root);
    dragged = range !== null && range.from !== range.to ? range : null;
  };
  const onDragOver = (e: DragEvent): void => {
    if (props.readOnly) return;
    e.preventDefault();
    // The panel refuses stray drops (`dropEffect = "none"`): this one is the editor's.
    e.stopPropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = dragged !== null ? "move" : "copy";
  };
  /** The model position under the pointer: Chromium's `caretRangeFromPoint` or the standard `caretPositionFromPoint` (Firefox). */
  const posAtPoint = (x: number, y: number): Pos | null => {
    const doc = root.ownerDocument;
    const range = doc.caretRangeFromPoint?.(x, y);
    if (range && root.contains(range.startContainer)) return domToPos(root, range.startContainer, range.startOffset);
    const position = (doc as Document & { caretPositionFromPoint?: (x: number, y: number) => { offsetNode: Node; offset: number } | null }).caretPositionFromPoint?.(x, y);
    if (position && root.contains(position.offsetNode)) return domToPos(root, position.offsetNode, position.offset);
    return null;
  };
  const onDrop = (e: DragEvent): void => {
    e.preventDefault();
    e.stopPropagation();
    const source = dragged;
    dragged = null;
    if (props.readOnly) return;
    const files = filesOf(e.dataTransfer);
    if (files.length > 0) {
      if (props.onFiles) noteEdit();
      props.onFiles?.(files);
      return;
    }
    const current = model();
    const at = posAtPoint(e.clientX, e.clientY);
    if (source !== null) {
      // A move within the editor: its chips move with it, as they are.
      if (at === null || (at >= source.from && at <= source.to)) return;
      const moved = sliceSegments(current, source.from, source.to);
      const removed = replaceRange(current, source.from, source.to, []);
      const target = at > source.to ? at - (source.to - source.from) : at;
      apply(replaceRange(removed.segments, target, target, moved));
      return;
    }
    const text = e.dataTransfer?.getData("text/plain") ?? "";
    if (text === "") return;
    const range = selectionRange(root);
    const where = at ?? range?.to;
    if (where === undefined) return;
    const normalized = text.replace(/\r\n?/g, "\n");
    const inserted = directory() === undefined ? [{ t: "text" as const, text: normalized }] : parseText(normalized, resolve);
    apply(replaceRange(current, where, where, inserted));
  };
  const onDragEnd = (): void => {
    dragged = null;
  };

  /**
   * Copy and cut give the stored text (`@handle` for a chip), never a chip's
   * rendering, and never a sign-in token (`redactText`): the
   * clipboard is a copy the viewer may paste anywhere.
   */
  const onCopy = (e: ClipboardEvent, cut: boolean): void => {
    const range = selectionRange(root);
    if (range === null || range.from === range.to || e.clipboardData === null) return;
    const segments = model();
    setClipboardData(e.clipboardData, redactText(serialize(sliceSegments(segments, range.from, range.to))));
    e.preventDefault();
    if (cut && !props.readOnly) apply(replaceRange(segments, range.from, range.to, []));
  };

  /**
   * A browser edit that leaves the editor empty (deleting the last character)
   * keeps a filler `<br>`, and the caret would sit behind the placeholder.
   * With an empty value everything left in the editor is such filler, so it is
   * cleared. The value is read from the editor now, not from the last report:
   * a composition can end before its input event, with its text already there.
   * The caller skips this while an input method is composing.
   */
  const clearFiller = (): void => {
    if (root.childNodes.length > 0 && serialize(model()) === "") render([], 0);
  };

  const onInput = (e: InputEvent): void => {
    typed = true;
    touched += 1;
    // A chip an edit put after a backslash, in code or in a URL is no longer a mention: it turns back into text.
    const range = selectionRange(root);
    const demoted = demoteChips(model(), range?.to ?? 0);
    if (demoted.changed) render(demoted.segments, range === null ? undefined : demoted.pos);
    changed();
    if (!e.isComposing && empty()) clearFiller();
    update();
    // The chips' statuses are rewritten only when the set of chips changed (render bumps itself).
    const count = root.querySelectorAll(".mention-chip").length;
    if (!demoted.changed && count !== chipCount) bumpChips(0);
    chipCount = count;
  };

  const onKeyUp = (e: KeyboardEvent): void => {
    // A caret move re-reads the query, list open or not: a pick must replace the `@prefix` at the caret.
    if (e.key === "ArrowLeft" || e.key === "ArrowRight" || e.key === "Home" || e.key === "End") update();
    // Up and Down move in an open list; otherwise they move the caret.
    else if ((e.key === "ArrowUp" || e.key === "ArrowDown") && !open()) update();
  };

  onMount(() => {
    // Plain text only where the browser supports it (no pasted markup, no bold);
    // an older browser refuses the value (Firefox before 136 throws) and gets `true`.
    try {
      root.contentEditable = "plaintext-only";
    } catch {
      // Not supported: the fallback below.
    }
    setMode(root.contentEditable === "plaintext-only" ? "plaintext-only" : "true");
    last = props.value;
    render(demoteChips(parseText(props.value, resolve)).segments);
    setEmpty(props.value === "");
    props.ref?.(root);
  });

  // A value set from outside (cleared after posting) rebuilds the editor.
  createEffect(
    on(
      () => props.value,
      (value) => {
        if (value === last) return;
        last = value;
        // A value set from outside (a posted comment cleared) starts a new history: no undo
        // back into what was sent.
        undoStack.length = 0;
        redoStack.length = 0;
        burst = null;
        const focused = root.ownerDocument.activeElement === root;
        const segments = demoteChips(parseText(value, resolve)).segments;
        render(segments, focused ? segments.reduce((n, s) => n + (s.t === "text" ? s.text.length : 1), 0) : undefined);
        setEmpty(value === "");
        setQuery(null);
      },
      { defer: true },
    ),
  );

  createEffect(() => {
    if (props.readOnly) setQuery(null);
    root.contentEditable = props.readOnly ? "false" : mode();
    root.setAttribute("aria-readonly", props.readOnly ? "true" : "false");
  });

  // Chips follow their member's presence, role and the item's wait, live.
  createEffect(() => {
    chips();
    const now = minuteNow();
    const d = directory();
    const waiting = props.waitingOn?.();
    const roles = members()?.roles();
    const byId = agentsById();
    const marks = mark();
    root.querySelectorAll<HTMLElement>(".mention-chip").forEach((chip) => {
      const id = chip.dataset.agent ?? "";
      const agent = byId.get(id);
      const presence = d?.presenceOf?.({ id, presence: agent?.presence });
      const status = chipStatus(agent, presence, roles?.get(id), waiting !== undefined && waiting === id, now);
      // The push-reach mark from the agent's `list_agents` row, once its module
      // has loaded; none without a summary.
      const reach = marks?.deliveryText(agent?.delivery, now);
      const text = reach === undefined ? status.text : `${status.text} · ${reach}`;
      chip.title = redactText(`@${chipName(id)} · ${text}`);
      chip.setAttribute("aria-description", redactText(text));
      const kind = marks?.deliveryMark(agent?.delivery) ?? null;
      const shown = chip.querySelector<HTMLElement>(".delivery-mark");
      if ((shown?.dataset.mark ?? null) !== kind) {
        shown?.remove();
        if (marks !== undefined && kind !== null) chip.querySelector(".mention-chip-name")?.after(marks.deliveryMarkElement(kind));
      }
      chip.dataset.kind = agent?.kind ?? "unknown";
      chip.dataset.waited = status.waitedOn ? "true" : "false";
      const dot = chip.querySelector<HTMLElement>(".presence-dot");
      if (dot) {
        dot.hidden = status.dot === null;
        dot.dataset.state = status.dot ?? "inactive";
      }
    });
  });
  // Chips need the roles and the mark; ask once a chip exists.
  createEffect(() => {
    chips();
    if (root.querySelector(".mention-chip")) {
      members()?.want();
      wantMark();
    }
  });

  createEffect(() => {
    root.setAttribute("aria-expanded", open() ? "true" : "false");
    if (open()) root.setAttribute("aria-activedescendant", optionId(selected()));
    else root.removeAttribute("aria-activedescendant");
  });

  // The selected option stays in view as the arrows move (the list may extend below the panel's fold).
  createEffect(() => {
    if (!open()) return;
    root.ownerDocument.getElementById(optionId(selected()))?.scrollIntoView({ block: "nearest" });
  });

  // Any selection change (Ctrl/Cmd+A, Shift+arrows, a click elsewhere) re-reads the query, so a
  // following Enter or Tab never picks at a stale `@prefix`.
  // (`document`, not `root.ownerDocument`: this runs before the editor element exists.)
  const onSelection = (): void => {
    if (root === undefined || document.activeElement !== root) return;
    if (typed) typed = false;
    else touched += 1;
    if (query() !== null) update();
  };
  document.addEventListener("selectionchange", onSelection);
  onCleanup(() => document.removeEventListener("selectionchange", onSelection));

  onCleanup(() => setQuery(null));

  return (
    <div class="mention-field rich-field">
      <div
        ref={root}
        class={`editor rich-input rich-input-${props.size ?? "comment"}`}
        tabIndex={props.readOnly ? 0 : undefined}
        data-testid={props.testid}
        role="combobox"
        aria-autocomplete="list"
        aria-controls={listId}
        aria-haspopup="listbox"
        // A label or placeholder may name agent-written text (a question's header, the asker): no token.
        aria-label={redactText(props.label)}
        aria-keyshortcuts="Control+Enter Meta+Enter"
        data-placeholder={props.placeholder === undefined ? undefined : redactText(props.placeholder)}
        aria-placeholder={props.placeholder === undefined ? undefined : redactText(props.placeholder)}
        data-empty={empty() ? "true" : "false"}
        data-members={membersState()}
        spellcheck={true}
        onKeyDown={onKeyDown}
        onKeyUp={onKeyUp}
        onInput={onInput}
        onBeforeInput={onBeforeInput}
        onPaste={onPaste}
        onDragStart={onDragStart}
        onDragOver={onDragOver}
        onDrop={onDrop}
        onDragEnd={onDragEnd}
        onCompositionEnd={() => {
          compositionEnded = performance.now();
          clearFiller();
        }}
        onCopy={(e) => onCopy(e, false)}
        onCut={(e) => onCopy(e, true)}
        onClick={() => {
          touched += 1;
          update();
        }}
        onBlur={() => {
          waiting = false;
          setQuery(null);
          setSession(false);
        }}
      />
      <Show when={open()}>
        <ul class="mention-list" id={listId} role="listbox" aria-label="Mention a member" data-testid="mention-list">
          <For each={suggestions()}>
            {(agent, index) => (
              <li
                id={optionId(index())}
                class="mention-option"
                role="option"
                aria-selected={index() === selected()}
                data-testid="mention-option"
                // The agent's id, never its handle (a token-shaped one would show a token); picking uses `agent`.
                data-agent={agent.id}
                data-member={members()?.roles().has(agent.id) ? "true" : "false"}
                // Before the editor's blur: picking keeps the focus in the editor.
                onMouseDown={(e) => {
                  e.preventDefault();
                  // The text and the selection are read again, and the pressed row must still be in the list.
                  if (unchanged() && suggestions().some((row) => row.id === agent.id)) choose(agent);
                }}
                // A real pointer move chooses a row; a pointer that rests where the list opens does not.
                onMouseMove={() => {
                  touched += 1;
                  setActiveId(agent.id);
                }}
              >
                <strong class="mention-option-name">{redactText(`@${agent.name}`)}</strong>
                <Show when={agent.display_name && agent.display_name !== agent.name}>
                  <span class="mention-option-display">{redactText(agent.display_name ?? "")}</span>
                </Show>
                <span class="mention-option-kind">{agent.kind === "human" ? "person" : "agent"}</span>
                {directory()?.presence?.(agent)}
                {/* The slot is always there: a mark arriving with its module moves nothing. */}
                <span class="delivery-slot">
                  <Show when={mark()} keyed>
                    {(marks) => <marks.DeliveryMark delivery={agent.delivery} />}
                  </Show>
                </span>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

export default RichInput;
