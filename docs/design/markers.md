# Markers and status

Back to [DESIGN.md](../../DESIGN.md). Their colors:
[colors](colors.md#fleet-board-roles).

Small markers come from one vocabulary of primitives (P1b, `src/ui/`):
`StatusGlyph`, `PriorityIcon`, `Badge`, `Count`, `Dot` and `Chip`. Never
build a local pill, dot or glyph.

```
What does the marker show?
 ├── Where an item stands (its status) → StatusGlyph, with the status
 │     name in text or a tooltip
 ├── How urgent it is → PriorityIcon
 ├── Whether an agent or human is live → the presence dot
 ├── A word: a state or a role (admin, Draft) → Badge
 ├── A number → Count
 ├── A meaning with no text (unread, filter on) → Dot
 └── A token the user can act on or remove (a label, a property, a
       filter, a PR ref) → Chip
```

Before adding a marker, ask whether plain text in the row would do.
Routine metadata stays plain; a marker must make scanning materially
better.

## StatusGlyph

Following Linear, an item's status is one glyph per category, drawn at
14 px in rows and cards and 16 px in the panel, in its `--status-*` role:

| Category | Shape (Linear's) |
| --- | --- |
| `backlog` | dashed circle |
| `queued` | empty circle |
| `active` | circle partly filled |
| `review` | circle mostly filled |
| `done` | filled circle with a check |
| the Duplicate status | filled circle with a cross |
| `blocked` | fleet-board's own; no Linear type ([colors](colors.md#fleet-board-roles)) |

- A board's statuses can be renamed; the glyph follows the **category**,
  the text follows the **name**. Never pick a glyph by status name.
- A status's own color, when one is set, inks its glyph, as in Linear and
  as the column header does today (a data-driven custom property,
  [colors](colors.md#the-layer-rule)). Without one, the category's role
  applies. The shape carries the category either way.
- Pair it with the name in text, or in a tooltip and `aria-label` where it
  stands alone (a column header shows both).

```tsx
// Correct (P1b)
<StatusGlyph category={status.category} />
<span>{status.name}</span>

// Incorrect: a hand-picked icon and color for one status
<CheckIcon class="green" />
```

## PriorityIcon

Following Linear: three bars of rising height. High fills three, medium
two, low one, in their role; unfilled bars are `--priority-bar-empty`.
Urgent is a filled square with an exclamation mark in
`--priority-urgent`, the only colored level. No priority is three short
dashes in `--priority-none`. The name (Urgent, High, Medium, Low, No
priority) is always the accessible name and the tooltip.

## Presence dot

Before an agent's or a human's name: on a card's owner, in the panel's
owner and subscribers, comment authors, inbox senders, members. Filled for
active, a ring for inactive, struck for disabled, dashed for expired, in
the `--presence-*` roles. Its `title` and `aria-label` say the state in
words (`@name: last seen 3h ago`). Never color a name by presence.

## Badge

A small capsule with a `--text-2xs` label at 450, the tone's `-subtle`
fill and its `-strong` ink. Never bordered, uppercase or accent.

Tones (P1b): `neutral` (default: roles, kinds), `info` (something new),
`success`, `warning` (something running out), `danger`, `special`. Use a
tone only for that state; a role like `admin` is `neutral`.

## Count

- In a column header: plain `--fg-tertiary` text with tabular figures.
  On the column surface, contrast is 5.61:1 in light and 5.38:1 in dark.
- Beside a tab label: plain `--fg-quaternary` text, proportional figures
  unless the stream updates it in place.
- On an icon (the inbox): a small tabular capsule, capped (`99+`).
  Neutral by default; unread uses the info tone.
- A count the view knows is partial says so (`50+`, "Ordered among 50
  loaded of 120"), never a wrong exact number.

## Dot

6 px, for a meaning with no text: unread (info), filter on (neutral),
connection lost (destructive). Pass a label when the dot alone carries the
meaning. Where an item stands is a `StatusGlyph`, not a dot.

## Chip

A token the user acts on: a label, a property in a picker, a filter, a
pull-request ref, "waiting on @x". 24 px, `--radius-row`, `--text-xs`, an
optional leading glyph and an optional remove button, on the `--chip-*`
roles.

- A **label** chip leads with a dot in the label's own color (a
  data-driven custom property, [colors](colors.md#the-layer-rule)); the
  chip itself stays neutral.
- A **task reference** in saved Markdown uses a same-tab link around a
  static `Chip`. It shows a `StatusGlyph`, the current reference and title.
  The link name includes the category, for example "web#4, Done: Fix the queue".
  The title can truncate. The tooltip keeps the full redacted text. Tab moves
  to the link. Enter follows it. A live update keeps focus on that occurrence.
- `onClick` makes it an action (opens its picker); hover is instant.
- `onRemove` adds a remove button named `Remove <label>`.
- **Segments** (Linear's filter chip): `Status | is | In Progress | ×`.
  Each segment is its own button on the `--segment-*` roles: the property
  opens the property list, the operator toggles (is, is not), the value
  opens the value picker, × removes the filter ([search](search.md)).
- A long value truncates; the full value is in its tooltip.

```tsx
// Correct (P1b)
<Chip onRemove={() => removeLabel(label.id)}>{label.name}</Chip>

// Incorrect: a local pill
<span class="pill-blue">{label.name}</span>
```
