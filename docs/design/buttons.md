# Buttons and actions

Back to [DESIGN.md](../../DESIGN.md).

## Button

`Button` and `IconButton` (P1b, `src/ui/`) for every action. Until they
land, reuse the nearest existing button class; never add a new look.
Navigation styled as a button is a link (`<a href="#/…">`). A confirmation
is `ConfirmDialog` ([feedback](feedback.md#confirmations)). A full-width
row that opens an item is a row, not a button ([layout](layout.md)).

Variants (P1b; approved by the maintainers on 2026-11-13, matching
the base design system's and Linear's density). Nothing else exists; an unlisted variant is
a bug:

- `secondary`: the default, every routine action.
- `primary`: the single highest-priority action in the view or dialog
  (New task, Save, Create). `--bg-accent` with `--fg-emphasis`. One per
  view: two primaries means no hierarchy.
- `destructive`: solid `--bg-destructive`, only when something is lost for
  good, and only as a confirmation's action or standing alone.
- `ghost-destructive`: a quiet destructive action beside others (Remove
  next to Edit).
- `ghost`: toolbar, top-bar and row actions; no fill until hovered.
- `link`: an action inside a sentence (Retry, Join board). Accent ink,
  underlined on hover, the size of the text around it.

```
Is it the single most important action in the view?
 ├── Yes → primary
 └── No
      ├── Does it destroy something for good?
      │    ├── It confirms, or stands alone → destructive
      │    └── It sits beside routine actions → ghost-destructive
      ├── Is it inside a sentence? → link
      ├── Is it in a toolbar, the top bar or a row? → ghost
      └── Default → secondary
```

Sizes: `sm` (28 px) in toolbars, rows, the item panel, menus and dialogs;
`md` (32 px, default) elsewhere. Buttons are capsules (`--radius-full`).
Fields and dropdown triggers are rounded rectangles ([forms](forms.md)).

```tsx
// Correct (P1b)
<Button size="sm" onClick={openCreate} shortcut="c">New task</Button>

// Incorrect: an invented variant, and a class that restyles
<Button variant="tertiary" class="tall-blue">New task</Button>
```

Rules:

- One button family per surface: buttons in one toolbar, panel section or
  dialog share one size.
- **Icon-only** is `IconButton`, with an `aria-label` that names the
  action (Close, More actions). Its tooltip names it too, with the
  shortcut ([interaction](interaction.md#tooltips)).
- **Shortcut**: a labelled button shows its shortcut after the label, from
  the shortcut registry ([interaction](interaction.md#keyboard)), never a
  key typed into the label.
- **Disabled**: dims its ink, ignores hover and press, and takes no fill
  if it had none. Say why in a tooltip when the reason is not obvious
  (Sign in to answer, Only a board admin can edit).
- **Busy** (a write in flight): `aria-disabled`, keeps its width, shows
  the verb in progress (Saving…). Never a page-sized spinner.
- Action buttons fit their labels; never stretch one to a field's width.
- A class on `Button` places it; it never changes its height, padding,
  radius, type, color or states.

## The item panel's actions

The panel header puts its actions at the end of the title row, in this
order, Close last:

```
[⋯ More] [secondary…] [Primary] [×]
```

- Keep the visible actions to the one or two used on most visits. Rarer
  actions, toggles and the destructive action go in `⋯ More` (a `Menu`,
  [overlays](overlays.md)). The destructive row is last, below a divider,
  and still confirms.
- Every action in `⋯ More` shows its shortcut, so the menu teaches it.
- An action that waits on something (a reload in flight, a save) stays,
  disabled, with its reason; only an action that can never apply to the
  item is hidden (Edit instructions for a known non-admin).
- Writes that belong to a field (change the owner, add a label) live in
  that field's picker, not in the header.

## Dialog actions

A dialog's own actions sit in its footer, bottom right: Cancel first, the
action that completes the dialog last. Never beside the title. Cancel
carries `Esc`; the completing action carries `Ctrl/⌘ Enter` when the
dialog has a text area (as the create form does). Confirmations follow
[feedback](feedback.md#confirmations).

## Agent flows

Every action a person can take has a CLI equivalent an agent can take,
named the same way. A button's label uses the board's words (claim, move,
release, subscribe, wait on), not UI-only synonyms, so a human and an
agent can talk about the same action.
