# Interaction

Back to [DESIGN.md](../../DESIGN.md). Menus, pickers and dialogs:
[overlays](overlays.md).

Interactive parts define each state that applies: default, hover, active
(pressed), focus-visible, selected, disabled, busy, error.

## Basics

- Native elements and semantics before ARIA recreations: a `<button>` for
  an action, an `<a href>` for navigation.
- Every icon-only control has an action-oriented accessible name.
- Visible labels activate their controls.
- The pointing hand is for links. Buttons, cards and menu rows keep the
  arrow.
- Never hide a required control or feedback behind hover.
- One overlay of a kind is open at a time; opening the next replaces it.
  The board's side panels (inbox, instructions, activity, members) share
  one place.
- Keep destructive actions apart from routine ones.

## Keyboard

fleet-board follows Linear's keyboard model: everything a pointer can do,
the keyboard can do, and the frequent things take one key.

- **Single-key shortcuts act on the focused, hovered or open item**, in
  that order: the card with focus, else the card under the pointer, else
  the item open in the panel. With none of them, a single-key item
  shortcut does nothing.
- **They never fire while typing**: not in a field, a textarea, a
  `contenteditable`, or any input inside a dialog. Modified keys (`Ctrl`,
  `⌘`, `Alt`) and auto-repeat do not trigger them either. Esc leaves the
  field first; then the shortcut works. (The `c` shortcut checks exactly
  this today.)
- **Menus teach shortcuts.** Every menu item, picker option and button
  that has a shortcut shows it: trailing, plain, in `--fg-quaternary` in a
  menu row; after the label in a button; in the tooltip of an icon-only
  control. People learn the key by seeing it where they click.
- **Esc closes the innermost layer** and returns focus to its trigger: a
  submenu, then its menu, then a popover or dialog, then the item panel.
  One layer per press. Esc in a dialog never closes the panel under it.
- **Registered once.** Every shortcut is declared in the shortcut registry
  (`src/ui/shortcuts.ts`) with its key, a **scope** (global, board,
  card, panel, menu) and a **label**. Buttons, menus and tooltips read the
  key from it, and a future `?` sheet lists it. Never add a `keydown`
  listener for a shortcut by hand.
- **Choosing a key.** A new shortcut takes Linear's key for the same
  action where Linear has one, and never shadows a browser or assistive
  technology key.
- **Navigation.** `[` is its only global shortcut. Focus the current link,
  its folded parent or the first available destination. Below 900 px it
  opens the drawer. Tab and Shift+Tab stay in the drawer. Esc, Close or
  the scrim returns focus to Open navigation. A route change dismisses the
  drawer. Respect typing, dialogs, menus and drags. `[` also works on
  full item pages. Enter follows links. Enter or Space toggles a disclosure.
  After navigation from the rail or drawer, or on Skip to content, focus
  the full item page, the view heading or the content area, in that order.
  If an item page opens while the drawer is open, close the drawer and
  focus the page. The user can open the drawer again.
- **Navigation width.** Focus the vertical separator. Left and Right move
  8 px, or 32 px with Shift. Home and End select the limits. Double-click
  or Enter resets to 240 px. Esc cancels a drag.
- **Shortcuts today**: `c` (new item), `/` (the view's search),
  `⌘K` / `Ctrl+K` (quick open, also from a field), Enter on a focused card or a
  click (open its task page), Space on the focused or hovered card
  (peek: the side panel over the view; Space or Esc closes it, Enter on the peek
  opens the page), Esc (close the innermost layer; the task page returns to the
  view with its scroll, filter and focused card), `Ctrl/⌘ Enter` (submit a text
  area), and the keyboard drag (Shift+Space picks a card up, the arrows move it,
  Space or Enter drops it, Esc cancels).
- **In the board and unified views**: `v` switches between Board and List (in
  Unified, when server-ordered paging is available). In List, `j` / Down Arrow
  selects the next row and `k` / Up Arrow the previous row, across expanded
  groups. Enter opens the selected item's page.
- In a single board's task or project List, `Shift+J` and `Shift+K` focus the
  first row of the next or previous nonempty, expanded status group. The
  shortcuts stop at the ends.
- **On the task page**: `J` / `K` (next and previous task of the view it was
  opened from), `⌘.` / `Ctrl+.` (copy the ID, `board#n`), `⌘⇧.` (copy the
  branch name, `<slug>-<n>-<title>`) and `⌘⇧,` (copy the link), Linear's keys.
  The view's single keys (`c`, `/`, Space) wait while the page covers it.
- **In the activity feed** (the task page and the peek, with comment threads):
  `R` replies to the focused comment, Linear's key. Focus on a root, a reply
  or a control of its thread card opens that thread's composer and moves
  focus into it; the reply goes to the root. With focus elsewhere, `R` does
  nothing. Registered as `comment.reply` (scope `panel`); no other `r` is
  registered in any scope, and `⌘R` / `Ctrl+R` stays the browser's reload
  (the registry matches exact modifiers). The closed composer, and a root's
  Reply button when the root has no replies yet, show the key.
- **In the Waiting on you view** (`#/waiting`): in the list, `J` / `K` and
  Arrow Down / Arrow Up select the next and previous row (the selection
  opens the item at once), `Home` and `End` the first and last row, and
  `Enter` or `O` moves the focus into the item. The list is a `listbox`, so
  these keys are local to it (as in a menu) and the registry does not see
  them. In the item, the task page's `J` / `K` walk the list's order, and
  `Esc` moves the focus back to the list (also at narrow widths). The item
  stays open on wide layouts.
- **In the item panel**: `Shift D` opens the due date picker (Target date on
  a project), Linear's key. Registered as `item.due` (scope
  `panel`); the Due date button shows the key. In the picker's month grid
  the arrows move one day or one week, Page Up and Page Down one month, Home
  and End to the week's ends, Enter or Space picks, and Esc closes it.

```ts
// Correct: one declaration, with a scope and a label (primitives.md)
onCleanup(registerShortcut({ id: "item.create", key: "c", scope: "board", label: "New task", run: () => openCreate() }));

// Incorrect: an ad hoc global listener
document.addEventListener("keydown", (e) => { if (e.key === "c") openCreate(); });
```

## Focus

- Focus is always visible on `:focus-visible`: the ring is
  `--effect-ring-focus` (or a `--line-focus` outline where a ring does not
  fit). Never `outline: none` without a replacement.
- Focus moves predictably: into a dialog or popover when it opens, back to
  the trigger when it closes. Dialogs trap focus.
- **The stream never steals focus.** A live update re-renders around the
  focused element. A card that moves away while focused keeps its focus in
  its new place; a card deleted while focused passes focus to its
  neighbor.
- Inside a menu, the keyboard's current row takes the hover wash, not the
  focus ring.

## Hover, selection and press

- Hover and selection are washes over the surface: `--overlay-hover`
  (`-subtle`, `-strong` for quieter or stronger surfaces),
  `--overlay-selected`, `--overlay-press`. Never a darker copy of the
  background.
- Color feedback on hover is **instant**: no transition on color,
  background or border ([motion](motion.md)).
- A selected menu or picker row shows a check, not a persistent fill. The
  fill is for hover or keyboard position only.
- A selected card or row keeps `--overlay-selected` and exposes it
  (`aria-selected`, `aria-current`).

## Menu keyboard behavior

- Opened from the keyboard: the first enabled row is current.
- Opened by click: the current row is not painted until the first arrow
  key; Enter works at once.
- Typing filters the rows (type-to-filter); arrows move, Home and End jump,
  Enter picks, → opens a submenu, ← closes it.
- A real pointer move takes the current row; a still pointer under
  scrolling content does not.
- A menu whose rows change while open (a live update) stays open; if the
  current row leaves, the first enabled row takes its place.

## Tooltips

```
Is the control icon-only, or do you need to say why it is unavailable?
 ├── Yes → Tooltip (P1b)
 └── No (the label is visible) → no tooltip
```

- A tooltip names the action and its shortcut, or the reason a control is
  disabled. It never repeats a visible label.
- Use `Tooltip`, not a native `title`, on controls: a native title lags,
  ignores keyboard focus and stacks on a real tooltip. A native `title`
  stays only on plain text cut off by truncation, to show the full value.
- Esc closes a showing tooltip and stops there.

## Tabs

`Tabs` (P1b) for peer views in one stable context (the board's Tasks and
Projects). The selected tab is shown by an underline or a segment fill,
never by weight. Arrow keys move between tabs. Tabs never stand in for
navigation, and a tab and a filter never split one fact.

## Drag and drop

- Every drag has a keyboard path (above) and a touch path.
- A move is optimistic: the card goes where it is dropped at once, and
  rolls back with a toast if the daemon refuses it.
- While dragging, a column that cannot take the card shows it (no-drop),
  and the drop target is clear.

## State changes

- Loading follows [feedback](feedback.md#loading).
- Switching views never blanks the screen: keep the current view until the
  next can render, then swap in one step.
- A question waiting on the user (a wait, an owner conflict) takes over the
  place where the answer goes, not a bar elsewhere.
- When a one-time action resolves, replace its control with the outcome
  (Posted). Reversible controls stay.
