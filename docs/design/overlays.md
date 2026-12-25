# Overlays: menus, pickers, popovers, dialogs, panels

Back to [DESIGN.md](../../DESIGN.md). Keyboard and selection inside menus:
[interaction](interaction.md).

Every overlay comes from a primitive (P1b, `src/ui/`). The primitive owns
the portal, placement, collision with the viewport, dismissal, focus and
layer; the caller owns the open state, the trigger and the contents. Never
position an overlay yourself.

```
What opens?
 ├── A list of actions (⋯, right-click on a card) → Menu
 ├── A choice with a check on the current value → Menu with radio or
 │     checkbox items, or Select in a form
 ├── Search, then pick (a property picker, @ mentions) → Combobox
 ├── A small panel off a control (a short form, a preview) → Popover
 ├── A question before an action → ConfirmDialog
 ├── A task the user completes or cancels (create an item, a drop
 │     message) → a modal dialog
 ├── An item, or a board-wide panel (inbox, activity, members,
 │     instructions) → a side panel beside the board
 └── Help on hover or focus → Tooltip
```

## Menus

`Menu` (P1b), after Linear's menus:

- Each row: an optional leading glyph, the label, and the shortcut at the
  end in `--fg-quaternary` (menus teach shortcuts). A row with a submenu
  ends with a chevron instead.
- **Submenus** open beside their row, on hover or →, and close with ← or
  Esc. One submenu open at a time. A property's values (Status → each
  status) are a submenu, as in Linear.
- **Checkbox and radio items** for choices, with a check on the chosen
  ones. A checkbox menu stays open while the user picks.
- **Type-to-filter**: typing while a menu is open filters its rows (and a
  submenu's), as Linear's do.
- Groups split by a divider; the destructive row is last, in its own group.
- A right-click menu on a card opens at the pointer and is the same menu as
  the card's `⋯` (when cards gain one); never two lists of the same actions.

```tsx
// Correct (P1b): the primitive places the menu
<Menu trigger={moreButton} items={items} />

// Incorrect: a menu positioned by hand
<div class="my-menu" style={{ position: "absolute", top: "32px" }}>…</div>
```

## Combobox

`Combobox` (P1b) is the one list you search, then pick from: a field over
menu rows. Typing filters (or asks the daemon, for agents); arrows, Home
and End move the current row while focus stays in the field; Enter or a
click picks. The current row takes the hover wash, never the accent. It
owns the `combobox`, `listbox` and `option` roles and its empty ("No
matches") and loading states. The `@` mention list is one: an exact handle first,
then members, then other agents and humans. Until the member read has ended, the list is
ranked by handle only: Enter or Tab pressed then waits for the read and picks
the first row of the ranked list, unless the user does anything in the field
meanwhile (any key except a modifier alone, a click, a change of the selection
that the user makes, a pointer move over a row, more typing) or the read fails.
Before it inserts, by key or by mouse, the list reads the text and the
selection again, and the row must still be in the list. A row the user moved to
keeps the highlight when the list is ranked again, until it leaves the list; a pointer that rests where
the list opens does not choose a row. From the first `@` of an editing session
until the field loses focus or a pick ends it, the field says where the member
read stands: `data-members` is `pending`, `ranked` or `failed`.

## Popovers

`Popover` (P1b) is a small panel tied to a control: a short form (Ask…, a
link to add), a preview. It sits on the menu surface. Opening moves focus
into it and keeps Tab inside; Esc and an outside press close it, and focus
goes back to the control. A menu or select opened from inside it is part of
it. While an action it started runs, an outside press does not close it.
Name it with `aria-label` or `aria-labelledby`.

The board icon and color picker opens with focus in Search icons. Each
group of choices has one tab stop. Arrow keys move between its choices.
Escape closes the custom color area first and the picker on the next
press. An outside press keeps an unapplied picker draft open so navigation can
ask before discarding it. The confirmation is above the picker. On a phone,
the picker fills the available width. Color and icon choices have 44 px
targets, and the actions stay visible below the
scroll area. At 360 × 640 px, Custom color stays open and the top of the
icon grid remains visible.

## Dialogs

A modal dialog is for a task the user completes or cancels: the create
form, the drop message. Until P1b decides a dialog primitive, follow the
create form:

- It sits on `--bg-popover` with `--shadow-surface-xl`, above the
  `--overlay-scrim`, on `--z-index-modal`.
- Its title is the dialog's own; its actions are in the footer, Cancel
  first, the completing action last ([buttons](buttons.md#dialog-actions)).
- Focus moves in and is trapped (Tab wraps); Esc closes it and returns
  focus to what opened it.
- While its completing action runs, it cannot be dismissed: closing would
  hide the result, not stop the write. It shows a failure in place and
  keeps the input.

Confirmations are `ConfirmDialog`, never a dialog built by hand
([feedback](feedback.md#confirmations)).

## Side panels

The item panel and the board-wide panels open at the side, over the board,
on `--z-index-drawer`, and keep the columns in view. One shares the place
at a time: opening the inbox closes members, opening an item closes
activity. Esc or Close closes the panel and puts focus back on what opened
it. A panel's URL (`…/i/<n>`) makes it linkable and Back closes it.

## Command palette

Quick open (`src/search/Palette.tsx`; Linear's `⌘K`) is a
`Combobox` in a modal dialog on `--z-index-spotlight`, on the popover
surface: its field keeps focus, the arrows move the current row, Enter or a
click runs it, Esc (or a press on the scrim) closes it and focus returns to
what opened it. It is a shell over providers (`src/search/providers.ts`),
listed in groups in their order; a failing provider leaves the others'
rows. Today's providers find items first, then append boards (plus Unified) once the other providers settle. An exact board slug pins first if the highlight is still on the first row, and Enter opens the highlighted row now. A later command-palette change adds commands with their
shortcuts from the registry, acting on the focused, hovered or open item
like the single keys; the palette adds a way in and never holds a command
no other control offers. It is a lazy chunk: only its shortcut ships in the
first load.

## Tooltips

`Tooltip` (P1b): a label, optionally its shortcut, on `--bg-tooltip-inverse`
with `--fg-tooltip-inverse` and `--shadow-tooltip`, on `--z-index-tooltip`.
It appears after a short delay on hover and at once on keyboard focus.
Whether a control gets one at all: [interaction](interaction.md#tooltips).

## Layers

Every overlay takes its layer from `--z-index-*`, lowest to highest:
`raised` (a dragged card's lift), `sticky` (column headers, the top bar),
`drawer` (side panels), `modal` (dialogs and their scrim), `dropdown`
(menus, popovers, pickers, including those opened from a dialog), `toast`,
`tooltip`, `spotlight` (the command palette). Never a numeric `z-index`
above 0 ([lint](lint.md)). Because menus sit above modals, a menu closes as soon as a
press or focus goes outside it (`ui/dismiss.ts`), and on Esc: a dialog
opened while a header menu is open (`c` from the Settings toggle, say)
takes focus and so closes the menu, which never stays drawn over the
scrim.

## Surfaces

Menus, popovers and pickers share one surface: `--bg-popover`,
`--shadow-surface-md`, `--radius-lg`, rows on `--radius-row` inset inside
it. A menu never takes a border and a shadow of its own.
