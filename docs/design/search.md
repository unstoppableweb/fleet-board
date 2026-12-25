# Search and filters

Back to [DESIGN.md](../../DESIGN.md). Other inputs: [forms](forms.md).
Filter behavior per view: docs/agents/web.md ("Board filters and sort",
"Unified view").

## Filter in place, after Linear

A view is narrowed where it stands; filtering never opens another page.

- **The toolbar** carries the view's filters and sort, then its primary
  action. Up to three common filters may sit inline as dropdown chips (the
  board's Label, Project and PR filters today); the rest go behind one
  **Filter** control that counts what is on (`Filter · 2`).
- **Filter** opens a `Menu` (P1b) of properties; each property opens its
  values in a submenu, with type-to-filter, the marker of each value and
  checkbox items for several. This is Linear's filter menu.
- **An applied filter is a segmented `Chip`** (P1b):
  `Label | is | bug | ×`. Click the value to change it, the operator to
  flip it, × to remove it ([markers](markers.md#chip)). Chips sit in a row
  under the toolbar, in the order they were added.
- **Clear filters** removes every filter at once. Sort is not a filter and
  stays.
- **Sort** is its own dropdown at the end of the toolbar, showing what it
  keeps (`Sort: Rank`).
- A dropdown chip shows its current value and a chevron; it has no fill
  until hovered or open. Toolbar chips are capsules beside rectangular
  fields: they are chips, not fields.

```tsx
// Correct (P1b): a filter is a segmented chip in the filter row
<Chip segments={[property, operator, value]} onRemove={remove} />

// Incorrect: a filter button inside a search field, "…" in the placeholder
<TextField placeholder="Search cards…" trailing={<FilterButton />} />
```

Filters run on the client over the cards loaded so far. A view whose
columns are still paging says so where the order or count depends on it,
never with a wrong exact number.

## Search fields

- A search field leads with the search glyph and has the field's
  rectangle and `--radius-row` corners. With a query, its end shows a
  Clear button.
- Esc clears the query, then a second Esc leaves the field.
- Placeholder: `Search {things}` or `Find {thing}`, no ellipsis.
- Never put buttons inside the field other than Clear.

The board and unified views' search (`SearchField`) is
the view's free-text filter: it sits first among the filters, narrows the
columns live with the fuzzy matcher (`src/search/fuzzy.ts`: title first,
then the ref, key, labels, owner and PRs; prefix and word starts beat a
subsequence, which beats a typo) and keeps the columns in rank order.
Local mode keeps the query in the address as `?q=` (at most 256 characters).
Hosted mode keeps the query in page memory.
`/` focuses it. Clear filters clears it too.
In local mode, an address that names a search (Back, Forward, a shared link) brings it;
one without (an item link in a panel) keeps the current search. If the
matcher's chunk fails to load, the field says `Search didn't load.` with
**Retry**, and the query hides nothing.

## Attachment search

The Attachments section shows search for a folder or multiple files.
With `attachment.paths` in the manifest, search the redacted `path ?? name`.
Only `path` defines folders. Without the feature, search the redacted
`name` only. Filter the tree in place. Keep the query local.
If the split preview is open, Escape closes it first, even from this field.
Then Escape clears the query. Escape in the empty field returns focus to
the tree. Do not close the item panel on the same key press.

## Quick open

Linear opens things by keyboard: a command menu and a search. **Quick
open** (`⌘K` / `Ctrl+K`) is the palette shell: a
`Combobox` in a modal dialog ([overlays](overlays.md#command-palette)) that
asks a list of providers and shows their results in groups, each best
first, with the matched letters highlighted. Today it finds items first — the
view's loaded cards (fuzzy), then the daemon's title search for items not
loaded yet (`find_items { title }`, a substring, following `next` for a
few pages until the group is full) — and appends boards returned by the
board list (matched by name and slug) followed by the Unified view once
the other providers settle. An exact board slug pins first if the highlight
is still on the first row, and Enter opens the highlighted row now. Enter opens the item: in the unified
view, an item from a board the view didn't load (one created since) opens
on its own board. Quick open works beside an attachment preview. It doesn't
open over a modal dialog, so Esc stays that dialog's. A later command-palette change
adds providers of commands with their shortcuts, which run the same actions
as the buttons and menus; every command stays reachable from a visible
control. **Find PR** stays in the top bar.

## No matches

When filters or a search hide every card, the view says so in place:
`No matches` (the wording the board and unified views share), one
sentence on what is filtered, and one action, **Clear filters**. Columns
keep their headers. A field never says "no results" itself.
