# Forms and controls

Back to [DESIGN.md](../../DESIGN.md). Searching and filtering:
[search](search.md). Menus and pickers: [overlays](overlays.md).

Fields are primitives (P1b, `src/ui/`): `TextField`, `TextArea`, `Select`,
and the `Menu`/`Combobox` pickers. A new form never hand-styles a raw
`<input>`, `<textarea>` or `<select>`; until P1b lands, reuse the existing
field classes.

```
What input do you need?
 ├── Free text, one line → TextField
 ├── Rename a title where it sits → inline edit (as the panel's title)
 ├── Free text, several lines, markdown → TextArea (with the @ autocomplete
 │     where agents can be mentioned)
 ├── A search or a filter → see search
 ├── An item property (status, priority, owner, labels, project) →
 │     a Combobox picker off the property (Linear's pattern)
 ├── One of a short fixed list in a form → Select
 ├── 2 to 4 short peer views or modes → a segmented control (the
 │     Tasks / Projects switch, on the --segment-* roles)
 └── On or off, applied at once → a checkbox row with its label
```

## Labels, help and errors

- Every field has a visible label, wired to it (`for`/`id` or wrapping
  `<label>`). A placeholder is never the label.
- Help text sits under the field in `--fg-tertiary`; the error, when
  there is one, comes first, under the field.
- Label: `--text-xs` at 450 in `--fg-primary`. Help: `--text-xs` in
  `--fg-tertiary`.
- An optional field says so: `Description (optional)`. Required fields
  carry no marker.
- Show an error after submit, not while the user is still typing, and keep
  the input. An `aria-invalid` field takes the destructive edge
  (`--line-destructive`).

## Text fields

- **Fields are rounded rectangles; only buttons are capsules.** A 28 px
  field (panels, toolbars, settings rows) takes `--radius-row`; a 36 px
  field (a dialog form) takes `--radius-lg`.
- At rest: the field's surface and its edge (`--shadow-input-base`, a
  `--line-*` hairline). Focused: the focus ring (`--effect-ring-focus`).
  A field never fills on hover or focus; only a disabled one takes
  `--bg-disabled`.
- `--text-s` in a 36 px field, `--text-xs` in a 28 px one.
- A text area keeps its resize grip clear of the rounded corner, and
  `Ctrl/⌘ Enter` submits its form (comments, the create form, the quick
  reply).
- Fields with a byte limit (a wait's question, a drop message) refuse
  before sending and say the limit in words; they never cut the text.

```tsx
// Correct (P1b)
<TextField label="Title" value={title()} onInput={setTitle} />

// Incorrect: a raw input with its own look and an accent ring
<input class="my-input" style={{ border: "2px solid green" }} />
```

## Board icon and color

In General, a valid icon or color pick updates the draft and previews the
board glyph beside Change and in the header. The section marks it as not saved
until Save writes it.
Reset restores default appearance in the draft. Custom color offers a
saturation and brightness area, a hue slider and a hex field. The hex
field accepts three or six hex digits with a leading `#`. The server
stores six lowercase digits. Press Enter or Tab to apply a three-digit color.
Invalid text stays in the open picker and does not change the draft. Closing
the picker keeps the last valid choice.

## Edit in place

The panel's title renames where it sits: no box at rest, the focus ring
while editing, the same type as the text it replaces so nothing moves.
Enter or Save commits, Esc or Cancel restores the saved value and leaves
the field, and an unchanged value never writes. It needs an `aria-label`.

## Drafts

People type into a live board, so drafts are protected:

- A draft survives a failed save, a reload and a change under it; the user
  decides what to do with the newer text (docs/agents/web.md, "Item detail
  panel").
- A retry of the same draft reuses its idempotency key; an edited draft
  gets a new one (`draftKey.ts`). A double submit never creates two items.
- While a write is in flight the field is read-only, not cleared; it clears
  once the write succeeds.
- A draft the page keeps wherever the user goes (a comment thread's reply,
  a structured answer) asks nothing on a move, a close or a switch; it
  comes back when its place opens again, and only a reload or closing the
  tab warns. A draft that is not kept (the comment box, the editors) asks
  first ("Discard unsaved changes?").

## Property pickers

Following Linear, a property is changed through a picker opened from its
value, never through a separate form:

- `Combobox` (P1b): type to filter, arrows to move, Enter to pick.
- Single choice (status, priority, owner, project) uses radio items with
  a check on the current value; several (labels, subscribers) use checkbox
  items and stay open while the user picks.
- Each option leads with its marker (`StatusGlyph`, `PriorityIcon`,
  presence dot, label dot) and shows its shortcut when it has one.
- A picker lists only what applies: an agent picker for a wait leaves out
  the signed-in human; labels one per group where the board says so.
- One picker per property serves every surface that sets it: the item
  panel and the create form today, a card's menu or a command palette if
  they come.

## Select

`Select` (P1b) is drawn by the app, not the browser: a field trigger with
a chevron that opens the app's `Menu`, a check on the chosen row. It
matches the height of the fields and buttons beside it. With nothing
chosen it shows a specific placeholder ("Choose a board", no "…") in
`--fg-tertiary`; the placeholder is never the field's value. `SelectMany`
is the same trigger over checkbox rows, for several choices in a form. A toolbar's filter
and sort dropdowns are chips, not fields ([search](search.md)).

## Choices

- A single on/off setting (the Settings menu's "Ask for a message when I
  move a card…") is a checkbox with its label as one clickable row. It
  applies at once.
- Checked marks use the accent (`--bg-accent` with `--fg-emphasis`); an
  unchecked mark is a `--fg-quaternary` edge. Focus shows the focus ring.
- Expose the checked state natively, or with `role` and `aria-checked` on
  menu items.

## Settings rows

In a settings group ([views](views.md#settings)) controls are 28 px: a
label and its help on the left, the control on the right. Action buttons
fit their labels. A row keeps the same minimum height with or without a
help line; longer content grows the row, never clips.
