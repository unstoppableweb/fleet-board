// The item panel's inline title editor (phase 15), a lazy chunk (`lazyPanel`
// in `ItemPanel.tsx`): renaming is rare, so its code stays out of the first
// load and of the item panel's chunk (docs/agents/web.md, "Bundle budget");
// the title and its rendered mentions are the panel's. Save with Enter or Save; Escape or Cancel leaves
// the editor (not the panel); an `if_version` conflict keeps the draft and
// shows the newer title, and saving again replaces it. The draft starts from
// the title's projection (`tokenProjection.ts`): a sign-in
// token shows as a `‹token hidden N›` marker, and a save puts each marker
// left back as its token.
import { createSignal, onCleanup, onMount, Show, type JSX } from "solid-js";
import { countEdits, registerDraft } from "../navGuard";
import { Button } from "../ui/Button";
import { uid } from "../ui/ids";
import { outcomeNotes } from "../mentionNotes";
import { redactText } from "../safeLinks";
import { projectTokens } from "../tokenProjection";
import { TokenNote } from "./TokenNote";
import type { ItemController, TitleBase } from "../store/itemController";
import { MentionField, type MentionDirectory } from "./MentionField";

export interface TitleEditorProps {
  controller: ItemController;
  /** The panel's write wrapper (busy state, notices, unauthorized). */
  write: (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;
  /** Whether the panel is reloading or the viewer is a non-member. */
  frozen: () => boolean;
  directory: MentionDirectory | undefined;
  /** The title and version the edit starts from. */
  base: TitleBase;
  /** Saved: the mention notes to show under the title. */
  onSaved: (notes: string[]) => void;
  onCancel: () => void;
}

export function TitleEditor(p: TitleEditorProps): JSX.Element {
  const shown = projectTokens(p.base.title);
  const noteId = uid("title-tokens");
  const [draft, setDraft] = createSignal(shown.text);
  const [base, setBase] = createSignal<TitleBase>(p.base);
  const [busy, setBusy] = createSignal(false);
  // A changed title asks before a move or a session switch drops it (`navGuard.ts`).
  // Dirty against the title it opened with, as projected: a hidden token is no edit.
  onCleanup(registerDraft("the title", () => draft().trim() !== shown.text.trim()));
  const [conflict, setConflict] = createSignal<{ title: string; reason: "changed" | "reloaded" } | null>(null);
  let input: HTMLInputElement | undefined;
  onMount(() => {
    input?.focus();
    input?.select();
  });
  const save = (): void => {
    if (busy() || p.frozen()) return;
    const from = base();
    const text = shown.restore(draft()).trim();
    if (text === "") return;
    if (text === from.title && conflict() === null) {
      p.onCancel();
      return;
    }
    let outcome: Awaited<ReturnType<ItemController["saveTitle"]>> | undefined;
    void p
      .write("rename the item", setBusy, async () => {
        outcome = await p.controller.saveTitle(text, from);
        if (!outcome.ok && !outcome.conflict) throw outcome.error;
      })
      .then((ok) => {
        if (!ok || outcome === undefined) return;
        if (outcome.ok) {
          p.onSaved(outcomeNotes(outcome.outcome));
          return;
        }
        // Saving again replaces the newer title: the user has now seen it.
        const newer = p.controller.titleBase();
        if (newer === null) return;
        setConflict({ title: newer.title, reason: outcome.conflict ? outcome.reason : "changed" });
        setBase(newer);
      });
  };
  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === "Enter") {
      e.preventDefault();
      save();
    }
  };
  /** Escape anywhere in the editor (its field, Save or Cancel) leaves the editor, not the panel. */
  const onEscape = (e: KeyboardEvent): void => {
    if (e.key !== "Escape" || e.isComposing) return;
    e.preventDefault();
    e.stopPropagation();
    p.onCancel();
  };
  return (
    <div ref={countEdits} class="title-editor" data-testid="title-editor" data-draft onKeyDown={onEscape}>
      <Show when={conflict()}>
        {(newer) => (
          <p class="notice error conflict" role="alert" data-testid="title-conflict" data-reason={newer().reason}>
            {newer().reason === "reloaded"
              ? `The board reloaded while you were editing, so nothing was saved. The title is now “${redactText(newer().title)}”; your draft is kept. Save again to replace it.`
              : `Someone renamed it meanwhile to “${redactText(newer().title)}”; your draft is kept. Save again to replace it.`}
          </p>
        )}
      </Show>
      <MentionField directory={p.directory}>
        <input
          type="text"
          ref={input}
          class="editor title-input"
          data-testid="title-input"
          aria-label="Title"
          aria-describedby={shown.hidden > 0 ? noteId : undefined}
          maxLength={300}
          value={draft()}
          onInput={(e) => setDraft(e.currentTarget.value)}
          onKeyDown={onKeyDown}
        />
      </MentionField>
      <TokenNote id={noteId} hidden={shown.hidden} />
      <div class="editor-actions">
        <span class="spacer" />
        <Button variant="secondary" size="sm" testid="title-cancel" disabled={busy()} onClick={() => p.onCancel()}>
          Cancel
        </Button>
        <Button variant={p.frozen() ? "secondary" : "primary"} size="sm" testid="title-save" disabled={busy() || p.frozen() || draft().trim() === ""} onClick={save}>
          {busy() ? "Saving…" : "Save"}
        </Button>
      </div>
    </div>
  );
}

export default TitleEditor;
