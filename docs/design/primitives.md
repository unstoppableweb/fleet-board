# Primitives

Back to [DESIGN.md](../../DESIGN.md).

The shared Solid primitives live in `crates/board-ui/web/src/ui/`. Look
here before writing markup: a primitive's variants are the complete list of
what exists, and a caller's class only places it ([DESIGN.md](../../DESIGN.md),
"Non-negotiables"). Every primitive builds its keyboard behaviour, ARIA
and light and dark looks in, using only the token roles.

## Rules

- **Import from the primitive's own file** (`../ui/Menu`, `../ui/Button`),
  never from an index. Each file imports its own CSS, so the app bundles
  only the primitives it uses and their rules. There is deliberately no
  `index.ts`.
- **CSS uses token roles only** (`src/ui/*.css`); the design lint holds it
  to zero problems, with no baseline ([lint](lint.md)).
- **Overlays come from `Popover`.** Never position an overlay yourself. The
  primitive owns the portal, the placement (`place.ts`), dismissal, focus
  (a `dialog` panel takes it on open and gives it back to its opener on
  close) and the layer ([overlays](overlays.md)). A popover opened inside
  another (a Select or Combobox in a small form) is its child layer on its
  own (`LayerContext`), so a pick there never counts as an outside press.
- **Focus is visible at every stop.** Buttons, fields, the Select, Tabs and
  Retry draw `--effect-ring-focus` on `:focus-visible` (in `button.css`
  the rule comes last, with the variants' specificity, so no variant's own
  box-shadow can hide it). Menu rows show the hover wash, and chip
  segments, which sit flush, an inset 2 px `--line-focus` outline. The
  screenshot spec's focus test tabs through the whole catalogue in light
  and dark and fails on any control without a visible indicator, or with
  a ring clipped by an overflow ancestor.
- **Shortcuts come from the registry** (`shortcuts.ts`); never add a
  `keydown` listener for a shortcut by hand ([interaction](interaction.md)).

## The kit

| File | Exports | Use for |
| --- | --- | --- |
| `Button.tsx` | `Button`, `IconButton` | every action, in the approved variants: `secondary`, `primary`, `destructive`, `ghost-destructive`, `ghost`, `link`; sizes `sm` (28 px), `md` (32 px); `busy` (a press does nothing, a submit button included); `shortcut` (an id or key from the registry). `IconButton` takes a `label`, which is both its `aria-label` and its tooltip ([buttons](buttons.md)) |
| `Menu.tsx` | `MenuList`, `Menu`, `MenuButton`, `MenuItem` | the one list core every menu and picker shares (below) |
| `Combobox.tsx` | `Combobox` | search, then pick: a field over `MenuList` in listbox mode; optionally controlled (`value`, `onValue`), so a form can clear it after a pick or submit its text (`views/ItemPicker.tsx`). Its list is at least the field's width and stays under the field (shorter, scrolling) while 120 px fit there (`Popover`'s `matchAnchor`); a field too near the bottom scrolls up into view when it takes focus |
| `Select.tsx` | `Select`, `SelectMany`, `SelectTrigger` | a form choice: a field trigger that opens `Menu` with a check on the chosen row. With nothing chosen it shows its `placeholder` ("Choose a board") in `--fg-tertiary` (`data-empty`), never as its accessible value. `SelectMany` is the same trigger over checkbox rows, as for the create form's labels. The create form's Owner and Subscribers fields use `SelectTrigger` with the shared searchable `MemberPicker`. |
| `Popover.tsx` | `Popover` | a small panel off a control, and the layer under every menu |
| `layers.tsx` | `useLayer`, `LayerProvider` | the layer registry (each open layer and the one it opened from), so a ConfirmDialog or Tooltip inside a popover counts as inside it; its own module, so Tooltip (on the first load through Button) doesn't pull in Popover |
| `menuFilter.ts` | `matchesQuery`, `highlight` | the Menu core's filtering (pure). A row's own `spans` (from `src/search/fuzzy.ts`, the omni-search's matcher) replace its substring highlight |
| `place.ts` | `place`, `pointRect` | the placement geometry (pure): beside a rectangle or a point, flipped, then clamped into the viewport |
| `Chip.tsx` | `Chip`, `SegmentedChip` | a token the user acts on or removes; Linear's segmented filter chip (`property \| operator \| value ×`) |
| `Glyph.tsx`, `StatusGlyph.tsx` | `PriorityIcon`, `priorityName`; `StatusGlyph` | how urgent an item is, and where it stands (by category, its own color allowed) ([markers](markers.md)). `StatusGlyph` is its own module: the first load imports `Glyph.tsx` for the cards' priority icon, so a value re-export there would put the status glyph in the entry chunk |
| `Marker.tsx` | `Badge`, `Count`, `Dot` | a word, a number, a meaning with no text |
| `Field.tsx` | `TextField`, `TextArea` | text input with a label, help and error ([forms](forms.md)) |
| `SearchField.tsx` | `SearchField` | a search over what is in view: the search glyph, Clear with a query, the focusing key while empty, Esc clears then leaves ([search](search.md)) |
| `Notice.tsx` | `Notice` | a state to know while working ([feedback](feedback.md)) |
| `ConfirmDialog.tsx` | `ConfirmDialog` | every confirmation (focus stays inside: a press on the scrim or the surface never takes it out). Inside a popover it is that popover's child layer (`useLayer` from `layers.tsx`), so pressing it never closes the popover. Optional `actionTestid`, `cancelTestid` and `data` (the dialog's `data-*` state) keep a migrated dialog's test hooks, as the item panel's take-over question does |
| `Tooltip.tsx`, `tooltipOverlay.tsx` | `Tooltip` | an icon-only control's name and shortcut, or why a control is disabled; keeps `aria-describedby` on mount and loads the overlay (`tooltipOverlay.tsx`, `place.ts`, `tooltip.css`) on the first hover or keyboard focus intent |
| `Tabs.tsx` | `Tabs` | peer views in one context |
| `shortcuts.ts` | `registerShortcut`, `listShortcuts`, `keyLabel`, `shortcutKey`, `isTypingTarget` | the shortcut registry |
| `icons.tsx`, `ids.ts` | the primitives' line icons; unique ids for ARIA wiring | internal helpers |

## Menu, Combobox and the pickers

`MenuList` is the core that the property pickers, filter chips, context
menus and the command palette build on:

- **Rows:**
  - `kind`: `action`, `checkbox` (several; the menu stays open) or `radio` (one; a check on the chosen row);
  - a leading `icon` slot (a status glyph, a priority icon, a presence dot, an avatar);
  - the label, with the filter's match highlighted;
  - a trailing `count`, and a `shortcut` hint from the registry;
  - `disabled`, and `destructive` (in its own last group);
  - `group` (consecutive groups split by a divider);
  - `title` (the full text when cut off);
  - `data` (`data-*` attributes);
  - `submenu`: nested rows that open beside the row.
- **Sources:** an array, or an async function asked with the filter text.
  An async source shows loading, empty and error states (with Retry); it
  starts loading, so an open never says "No matches" before the first
  answer. **The rows remember the query they answer:** from the moment the
  filter text changes until the answer to it arrives, the rows on screen are
  stale (the list loads, and an answer to an older query is dropped). Enter
  or Space on stale rows never picks one: the pick waits for the answer,
  then takes its first match, or "Create" when nothing matches ("Create"
  waits too, since the answer may hold the label the user typed). New text
  (more typing, Esc clearing a filter) or a failed ask drops the waiting
  pick, so a later answer (Retry's) never picks on its own. Retry asks at
  once. A press on a row the user can see picks that row. Each new answer
  makes its first match current.
- **Filtering:**
  - In a menu, typing filters the rows (type-to-filter), Backspace edits the filter, and Esc clears it before closing.
  - In listbox mode the caller's field passes `query`.
- **Long lists:** `maxItems` (default 200) caps the rendered rows, and the footer says how many there are. A custom `footer` replaces it ("Show N options with no matches").
- **Create:** `create` adds a "Create 'x'" row while the filter matches no label exactly.
- **Keyboard, menu mode** (roving focus over `menuitem`, `menuitemcheckbox` and `menuitemradio`):
  - Up, Down, Home and End move;
  - Enter or Space picks;
  - → opens a submenu, and ← or Esc closes it back to its row;
  - ← does nothing in a top-level menu;
  - Tab, from the menu or any submenu, closes every layer and moves on from the trigger to the next control;
  - opened from the keyboard, the first row has focus (a Select's: its chosen row, `autoFocus: "checked"`); opened by a click, the list has focus and the first arrow paints the current row;
  - an async source still loading keeps focus on its list, and the first row takes it when the rows arrive (so a submenu's keys never fall back to its parent).
- **Keyboard, listbox mode** (a Combobox): focus stays in the field, which drives the list through `MenuListApi` and `aria-activedescendant` (which follows the current row through filters and async answers). The rows are `option`s. A press on the list never takes focus from the field, so a pick by pointer leaves the field focused, and focus leaving the field (Tab, Shift+Tab, a press elsewhere) closes the list. Focus opens the list on its first row; Down or Up on a closed list (after Esc or a pick) opens it on its first or last row.
- **Live updates:** when rows change while open (a stream update, or a pick such as "All boards" that removes its own row), a row that leaves hands over to the row now in its place, else the last one. If it had focus, focus moves there (to the list when no row is left), so the open menu keeps the keyboard. Only a list that has left the document hands focus back to the trigger (`returnFocus`). After the user's own filter change, the current row keeps focus if it is still listed.
- **Async errors** show their message over the rows kept from the last answer (which may be stale), and Retry is the list's last row, so the arrows (or a Combobox's field) reach it like any row.
- **Disabled rows** never take the current row, from the keyboard or a hover, so Enter never lands on one. Each list handles only the keys that start inside it, never a submenu's.
- **`Menu`** puts a `MenuList` in a `Popover` anchored to a trigger, to a point (a right-click: `pointRect(x, y)`), or to the focused item's element (opened by a shortcut). Esc or a pick returns focus to `returnFocus`; an outside press leaves focus where it went. **A row that opens a dialog** ("Delete…" → ConfirmDialog, "Edit details…" → a dialog Popover): an action pick moves focus to `returnFocus` before `onSelect` runs, so the dialog remembers the trigger, not a row that leaves with the menu, and focus comes back to the trigger when the dialog closes. `ConfirmDialog` and `Popover` also take a `returnFocus` fallback for an opener that has left the document.
- **`MenuButton`** is a menu button (WAI-ARIA) with `aria-haspopup`, `aria-expanded`, `aria-controls` and the Menu. While the menu is open and the trigger has focus, ↓ and ↑ move into the list and Esc closes it. The unified view's Board filter is the first one.

## Shortcut registry

```ts
// One declaration, with a scope and a label; returns the unregister function.
onCleanup(registerShortcut({ id: "item.create", key: "c", scope: "board", label: "New task", run: () => openCreate() }));
```

- A key without a modifier never fires while typing (a field, a text
  area, a contenteditable), inside a dialog, on auto-repeat, during an
  input method's composition, or with a modifier held.
- `Mod+k` (⌘ on Apple platforms, Ctrl elsewhere) fires while typing only
  with `whileTyping: true`.
- `listShortcuts()` lists everything registered (for the future `?`
  sheet); `keyLabel(key)` shows a key the way menus and buttons do.

## Catalogue

`src/ui/catalogue/` is a page of every primitive in its variants and
states. It stands in for Storybook and is built on its own
(`vite.catalogue.config.ts`, into `dist-catalogue/`), so it never ships in
`dist/` and costs the bundle nothing. `scripts/ui-screenshots.sh` builds it
and captures `ui-catalogue.png`, `ui-menu.png` (a menu with an open
submenu), `ui-confirm.png` and `ui-focus-<variant>.png` (each button
variant focused), each light and dark (the `-dark` files).
Add a primitive's variants to the catalogue in the change that adds them.
