# Layout and surfaces

Back to [DESIGN.md](../../DESIGN.md). The views themselves:
[views](views.md).

## Hierarchy

- Build hierarchy with placement, measure, spacing and type before adding a
  surface or a border.
- Equal things look equal: items with one role share one style and one
  alignment everywhere (every card, every column header, every panel
  section).
- Align repeated controls, labels, values and actions to shared edges and
  baselines.
- Reading text (a description, a comment, the board instructions) gets a
  comfortable measure, about 70 characters; never stretch prose across a
  wide surface. Columns, diffs and history get the width their task needs.

## Spacing

- One spacing owner per group: the parent's `gap`, never competing child
  margins.
- One component keeps one rhythm: an equal inset on every side, one gap.
- Judge spacing by drawn ink, not boxes. Count a control's own padding: a
  nominal gap looks too wide when the control adds its own inset.
- Inside one surface, everything that meets an edge uses one inset. A
  corner control sits as far from the top as from the side.
- Margins, padding and gaps take a spacing **role**, named for what it
  separates (the lint allows only these, `0` and `auto`):

  | Role | px | Separates |
  | --- | ---: | --- |
  | `--space-tight` | 4 | a label and its description, an icon and its text |
  | `--space-inline` | 8 | controls in one row, cards in a column |
  | `--space-item` | 12 | items in one group, a heading and its box |
  | `--space-group` | 16 | groups in a panel, fields in a form |
  | `--space-block` | 20 | blocks in the item panel or a dialog body |
  | `--space-section` | 24 | sections of a view, a dialog's side inset |
  | `--space-page` | 32 | major regions, a view's top and bottom room |
  | `--space-hero` | 40 | empty states, first run |

  Other sizes (2, 6, 10, 14 px) are not layout spacing: move them to the
  nearest role, or keep them inside the primitive that owns them.

```css
/* Correct: the parent owns the gap */
.panel-section {
  display: flex;
  flex-direction: column;
  gap: var(--space-item);
}

/* Incorrect: children space themselves, with off-scale values */
.panel-section > * + * {
  margin-top: 10px;
}
```

## Do I need a card or a border?

```
Can whitespace, alignment or type express the grouping?
 ├── Yes → no surface
 └── No
      ├── Does a light boundary suffice? → a hairline divider (--line-*)
      └── Does it signal interaction, selection, warning, elevation,
          or an independently actionable unit (a task card)?
           ├── Yes → a surface from its primitive
           └── No → rethink the hierarchy, not the border
```

- Never nest cards in cards, or use borders to repair weak hierarchy.
- Never force unequal content into equal cards.
- Never combine a full outline and a shadow unless the primitive owns both.

## Surfaces and elevation

- A surface type has one look. Menus, popovers, dialogs and tooltips take
  their background, shadow, radius and layer from their primitive
  ([overlays](overlays.md)), never copied values.
- Elevation is the `--shadow-*` scale; a hairline ring is
  `--effect-ring-base`. Never write a `box-shadow` value.
- Layers come from `--z-index-*` (raised, sticky, drawer, modal, dropdown,
  toast, tooltip, spotlight). Never a numeric `z-index` above 0.
- Radii are `--radius-*` and owned by the component: capsules
  (`--radius-full`) for buttons, badges and dots; `--radius-row` for list
  rows, menu rows and 28 to 32 px fields; `--radius-md` for cards. A large
  radius never makes a container more meaningful.
- Corners nest. A rounded control inside a rounded surface uses the
  surface's radius minus its inset, or is a full capsule.

## The shell

At 900 px or wider, reserve the [left nav](views.md#left-nav) before
its board list loads. The other track is `minmax(0, 1fr)`. Keep at least
600 px for the view. The rail starts at 240 px. Its range is 200–360 px,
so at 900 px the maximum is 300 px. Restore the preferred width when
space returns. Drag the outside edge to resize it without animation.
There is no desktop toggle, hidden mode or hover preview.

Use warm background roles, muted group headings and 28 px rows. Use
`--fg-tertiary` at rest and `--fg-primary` on hover, keyboard focus and the
current row. Keep the hover and selected overlays and the focus ring.
Use spacing, not rules, between groups. Scroll the board tree separately
and let the entire rail scroll on short screens.

Below 900 px, give the view the whole width. Open the same navigation
in a modal drawer, `min(280px, 85vw)` wide. Use 44 px targets, including
the Waiting on me quick view button.

Fit the full item page in the content column below the top bar. When the
column is 900 px wide or less, put task properties below the title and
project properties below the main text. With the default rail, this change
occurs at a window width of 1,140 px. Do not scroll the page horizontally.

## The top bar

Keep one slim row for the current view. Only a narrow screen has an
Open navigation button. Keep the title at least 48 px wide. Truncate it
with an ellipsis and put the full text in its title. Use the heading's
content width, not the window width. Below 700 px omit the slug or count.
Below 540 px move Instructions, Activity and Members into More actions.
Keep search, layouts and filters in the toolbar below. Wide columns
scroll inside the board, never on the page.

## The item panel

A side panel up to 640 px wide, the whole width on phones, and nothing
inside it wider than it (P2b): the feed's and the
fields' grid tracks may shrink (`minmax(0, 1fr)`), so one wide code block
or URL never widens the feed; code blocks scroll in their own box; long
words and URLs wrap; selects never exceed their cell. The fields keep
Linear's label and value side by side down to 360 px. The panel's
waiting block keeps its structure for the structured waits form (#72).

## The board

- **Columns** sit side by side and the board scrolls horizontally: the one
  deliberate horizontal scroll, as on Linear's board. Below 600 px each
  column takes most of the width and snaps into place.
- **Cards have a fixed height.** Columns window their cards by that height
  (`ROW` in `views/context.ts`, matched in CSS), so thousands of cards stay
  fast. A card's content fits its height: titles clamp, meta truncates. A
  change to the card's height changes both together.
- A column header (status glyph, name, count, `+`) stays visible while the
  column scrolls.

## Lists and rows

- Routine values show plainly. A marker only where it materially improves
  scanning ([markers](markers.md)).
- A row that opens or selects something takes the hover wash
  (`--overlay-hover`) and, when selected, `--overlay-selected` with
  `aria-current` or `aria-selected`. A row that does nothing has no hover.
- Row actions: one or two always-visible quiet buttons, or a `⋯` menu for
  more ([buttons](buttons.md), [overlays](overlays.md)). Hover may reveal
  them on a pointer device, but focus reveals them too and touch shows them.
- Adding an item never reorders others; a new row joins in its place.
- When space runs out, the least important text gives way first: names and
  titles truncate; refs, counts and times keep their width.

## Overflow and scroll

- Horizontal scroll is the board's alone. Elsewhere, recompose or
  prioritize; never let content overflow the page or vanish silently.
- Set breakpoints where content stops working (the views use 600 px), never
  at device names.
- Agent-written text breaks rather than widening its container.

## Reserved space

Dynamic content reserves its space so it never shifts layout: a count that
arrives later, a presence dot, a "Waiting on you" number. Reserve only for
content that will arrive.
