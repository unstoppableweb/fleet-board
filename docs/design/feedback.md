# Feedback: loading, notices, errors, toasts, confirmations

Back to [DESIGN.md](../../DESIGN.md). Wording: [content](content.md).

```
What are you telling the user?
 ├── A state to know about while they keep working → Notice (P1b)
 ├── An outcome to see once, then lose → a toast
 ├── Content is on its way → the loading sequence
 ├── The live connection or the data is catching up → a quiet in-place state
 ├── Something failed → see "Which failure container?"
 ├── A question before an action → ConfirmDialog (P1b)
 └── There is nothing here yet → an empty state
```

## Loading

Every load follows one sequence:

1. **0 to 200 ms**: nothing shows, in space reserved from the first
   render, so a fast load never flashes.
2. **After 200 ms**: the content's final layout with its real headings,
   column names and labels, and only the values standing in as
   `--bg-muted` blocks at their final size. The content replaces them in
   place. No shimmer; a slow pulse at most, and none under reduced motion.
3. **After about 8 s**: one quiet line below says what is still coming
   ("Loading 1 of 3 boards…").

- Never a page-sized spinner. A spinner lives only inside the control
  whose work runs: a busy button keeps its width and shows the verb in
  progress (Saving…).
- A lazy panel's placeholder (`lazyPanel`, docs/agents/web.md) sits in the
  panel's own place, quiet, and is replaced in place.
- A list that pages shows its next page arriving at the end; rows already
  shown never move.

## Live state

fleet-board is live: the stream can drop, a board can reload, a column can
reorder. Say so quietly, where it happens, and keep everything usable:

- The connection: the top bar's "Reconnecting…" chip, never a blocking
  overlay. The views keep working with what they have.
- A column or panel catching up: "Refreshing…" in quiet ink in its header,
  with its writes disabled and their reason in the tooltip.
- A change that lands under the user's draft (the description changed, a
  question was replaced): a notice beside the draft that says what changed.
  The draft is kept; nothing typed is ever lost.

## Notice

`Notice` (P1b) for a state to know while working: a refused write, a
reload that touched a draft, a missing feature in an older daemon.

- One neutral surface for every intent; the leading glyph's ink carries the
  meaning. Never tint the box, the copy or the buttons.
- Lead with the state, then the explanation on the same line. Never a
  heading stacked over a subtitle to say one thing.
- Actions are `sm` buttons at the end; on a narrow host they move to their
  own row under the copy.
- It sits next to what it is about: in the panel above the section, in a
  dialog above the footer.

## Which failure container?

```
What failed?
 ├── A whole place (the board, the item panel's first load) → an error in
 │     place of the content, with Retry; the top bar and toolbar stay
 ├── Part of a place (a page of comments, a column's next page) → one
 │     line where that part would be, with Retry
 ├── An action
 │    ├── Inside an open dialog → the error inside the dialog, which
 │    │     stays open with the input kept
 │    └── Otherwise → a Notice by the control, or a toast when the
 │          control is gone (a refused drag rolls the card back and toasts)
 └── A field → the error under the field, after submit
```

- Every retry says **Retry** (today's wording across the UI). While
  retrying, the failure stays on screen until it settles, so nothing blanks
  between tries.
- Say our own sentence about what failed and what to do. A daemon reason is
  shown only when it helps the user act, in plain words
  (`already owned by @name`), never as a raw code.
- A lazy chunk that fails to load offers Retry, then Reload: a tab left
  open across a `boardd` upgrade asks for chunks that are gone.

## Row status words

A one-word failed or refused state on a row (Failed, Refused) is
destructive ink at the row's own size, with no glyph and no pill. A failure
that needs a sentence or a retry is a `Notice`. Where an item stands is
still a `StatusGlyph` ([markers](markers.md)).

## Toasts

For an outcome to see once: "Not allowed", an item deleted under the open
panel, a move the board's policy refused.

- One toast area, bottom center of the viewport, on `--z-index-toast`. A toast
  is a short sentence; an action (Undo, Open) is optional.
- Success toasts leave after a few seconds; failure toasts stay until
  closed. Hover and focus hold the clock.
- Toasts are announced (`role="status"` for success, `role="alert"` for a
  failure) and never steal focus.
- Never a toast for something the screen already shows (a moved card).

## Confirmations

`ConfirmDialog` (P1b) for every confirmation. Ask only before an action
that loses something or takes over someone's work; a routine move never
asks.

- The title is a question naming the object: `Reassign from @x?`. Then
  one sentence about what happens next.
- The action repeats the verb (Reassign). `destructive` only when
  something is lost for good; otherwise `primary`.
- Cancel carries `Esc`. A non-destructive dialog focuses its action, which
  Enter runs. A destructive dialog focuses Cancel, so Enter never deletes.
- While it runs, the action shows its spinner at the same width and the
  dialog cannot be dismissed.
- If the world changed while the user decided (an owner changed), the
  dialog asks again with the new facts, and says so.
- Esc closes the dialog only, never the panel under it.

## Empty states

Say why the state exists and what the user can do next, as a sentence and
one action. No frame, no dashed box: it sits where the content would.

- An empty column is quiet and keeps its header and `+`.
- An empty list inside a panel or menu is one quiet line at the row's
  height ("No subscribers").
- A filter that hides everything shows the no-matches state
  ([search](search.md)).
- A signed-out view says how to sign in (`board web --as <human>`) and
  keeps what can still be read.
