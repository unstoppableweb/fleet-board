// The item panel's description editor, a lazy chunk (`lazyPanel` in
// `ItemPanel.tsx`): editing is rare next to reading, so its code stays out of
// the item panel's chunk (docs/agents/web.md, "Bundle budget"); the
// description and its rendered mentions are the panel's. The edit starts from the held text
// and that text's own version (`beginEdit`); a save that stops on a newer
// change, or on a reload since the edit began, keeps the draft and shows the
// current text, and saving again replaces it. The draft starts from the
// text's projection (`tokenProjection.ts`): each sign-in
// token shows as a `‹token hidden N›` marker, and a save puts each marker
// left back as its token; the raw values stay in this component's memory.
import { createSignal, onCleanup, Show, type JSX } from "solid-js";
import { countEdits, registerDraft } from "../navGuard";
import { Button } from "../ui/Button";
import { uid } from "../ui/ids";
import { outcomeNotes } from "../mentionNotes";
import { projectTokens } from "../tokenProjection";
import { TokenNote } from "./TokenNote";
import type { EditBase, ItemController } from "../store/itemController";
import { Markdown } from "./Markdown";
import { MentionField, type MentionDirectory } from "./MentionField";

export interface DescriptionEditorProps {
  controller: ItemController;
  /** The panel's write wrapper (busy state, notices, unauthorized). */
  write: (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>) => Promise<boolean>;
  /** Whether the panel is reloading (saving is disabled meanwhile). */
  frozen: () => boolean;
  directory: MentionDirectory | undefined;
  /** The text, version and timeline the edit starts from. */
  base: EditBase;
  /** Saved: the mention notes to show under the description. */
  onSaved: (notes: string[]) => void;
  onCancel: () => void;
}

export function DescriptionEditor(p: DescriptionEditorProps): JSX.Element {
  const shown = projectTokens(p.base.text, true);
  const noteId = uid("description-tokens");
  const [draft, setDraft] = createSignal(shown.text);
  const [base, setBase] = createSignal<EditBase>(p.base);
  const [busy, setBusy] = createSignal(false);
  // A draft changed from the text the edit opened with asks before a move or a session switch drops it (`navGuard.ts`).
  // Dirty against the text it opened with, as projected: a hidden token is no edit.
  onCleanup(registerDraft("the description", () => draft() !== shown.text));
  /** The current text a save stopped on (a newer change, or a reload since the edit began); the draft is kept. */
  const [conflict, setConflict] = createSignal<(EditBase & { reason: "changed" | "reloaded" }) | null>(null);
  const save = (): void => {
    if (busy() || p.frozen()) return;
    let outcome: Awaited<ReturnType<ItemController["saveDescription"]>> | undefined;
    void p
      .write("save the description", setBusy, async () => {
        outcome = await p.controller.saveDescription(shown.restore(draft()), base());
        if (!outcome.ok && !outcome.conflict) throw outcome.error;
      })
      .then((ok) => {
        if (!ok || outcome === undefined) return;
        if (outcome.ok) {
          p.onSaved(outcomeNotes(outcome.outcome));
          return;
        }
        // Saving again replaces the current text: the user has now seen it.
        // The base is that text's own version on the current timeline.
        const newer = p.controller.rebaseEdit();
        setConflict({ ...newer, reason: outcome.conflict ? outcome.reason : "changed" });
        setBase(newer);
      });
  };
  return (
    <>
      <Show when={conflict()}>
        {(newer) => (
          <div class="notice error conflict" role="alert" data-testid="description-conflict" data-reason={newer().reason}>
            <p>
              {newer().reason === "reloaded"
                ? "The board reloaded while you were editing, so nothing was saved. Review the current description below; your draft is kept. Save again to replace it."
                : `Someone changed the description meanwhile (version ${newer().version}). Their text is below; your draft is kept. Save again to replace it.`}
            </p>
            <Show when={newer().text.trim() !== ""} fallback={<p class="muted">(Their description is empty.)</p>}>
              <Markdown text={newer().text} class="conflict-text" testid="description-theirs" />
            </Show>
          </div>
        )}
      </Show>
      <MentionField directory={p.directory}>
        <textarea
          class="editor"
          ref={countEdits}
          data-testid="description-editor"
          aria-label="Description (markdown)"
          aria-describedby={shown.hidden > 0 ? noteId : undefined}
          rows={10}
          maxLength={65536}
          value={draft()}
          onInput={(e) => setDraft(e.currentTarget.value)}
        />
      </MentionField>
      <TokenNote id={noteId} hidden={shown.hidden} />
      {/* `data-draft`: Escape on Save or Cancel never closes the panel under the draft. */}
      <div class="editor-actions" data-draft>
        <span class="muted">Markdown; raw HTML is shown as text.</span>
        <span class="spacer" />
        <Button variant="secondary" size="sm" testid="description-cancel" disabled={busy()} onClick={() => p.onCancel()}>
          Cancel
        </Button>
        <Button variant={p.frozen() ? "secondary" : "primary"} size="sm" testid="description-save" disabled={busy() || p.frozen()} onClick={save}>
          {busy() ? "Saving…" : "Save"}
        </Button>
      </div>
    </>
  );
}

export default DescriptionEditor;
