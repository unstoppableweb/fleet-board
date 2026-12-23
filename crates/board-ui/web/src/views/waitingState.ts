// The "Waiting on" section's state that outlives it (`WaitingSection.tsx`), in a
// module of its own, in the item panel's chunk: the panel's light section
// (`WaitingShell.tsx`) reads it to know whether the full section must load
// (a form or a reply draft left open), without importing that section.
import type { WaitQuestion } from "../api/types";
import { BoardMap } from "../store/access";
import type { ReplyDraft } from "../store/quickReply";

/** A structured wait whose form is shown: its group id, its questions, who asked. */
export interface Held {
  waitId: string | undefined;
  questions: WaitQuestion[];
  asker: string | undefined;
}

/** The panel's question forms for one item, as left: the current group, the replaced ones, the group this tab answered. */
export interface PanelForms {
  held: Held | null;
  replaced: readonly { held: Held; why: string }[];
  answered: string | null;
}

// For the page's life, by agent and item (`${agent}\n${item}`): closing the panel, opening
// another item or a session remount brings an item's closed forms (and, through the form's
// own store, their drafts) back. Another identity in the tab never sees them.
export const panelForms = new BoardMap<PanelForms>();
export const replyDrafts = new BoardMap<readonly ReplyDraft[]>();

