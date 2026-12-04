# Typography

Back to [DESIGN.md](../../DESIGN.md).

## Fonts

`--font-sans` for the interface, `--font-mono` for identifiers. Both start
with the base design system's faces (Inter, JetBrains Mono) and fall back to system fonts.
The CSP serves no external fonts and the bundle ships none, so Inter and
JetBrains Mono are used only when they are installed locally; the system
stack is the design's real baseline. Never add a font file or a font URL.

## Scale

Sizes are rem, so the browser's zoom and text size apply. Each size has a
paired line height: set both.

| Size | px / line | Use |
| --- | --- | --- |
| `--text-xl` | 20 / 28 | The item panel's title ([views](views.md#headings)) |
| `--text-m` | 16 / 24 | Section headings, larger body |
| `--text-s` | 14 / 20 | Default body, fields, button labels, descriptions |
| `--text-xs` | 13 / 18 | Dense rows: cards, menus, toolbars, settings controls |
| `--text-2xs` | 11 / 12 | Badge labels |
| `--text-3xs` | 10 / 14 | A count on an icon |

```css
/* Correct */
.card-title {
  font-size: var(--text-xs);
  line-height: var(--text-xs--line-height);
  font-weight: var(--font-weight-medium);
}

/* Incorrect: a raw size and a numeric weight */
.card-title {
  font-size: 12.5px;
  font-weight: 600;
}
```

## Weights

`--font-weight-normal` (400), `--font-weight-medium` (450) and
`--font-weight-bold` (500). Nothing heavier. Use 400 and 450 for almost
everything; 500 is for the rare label that must hold its own beside 450.

## Rules

- Type is system-owned. A surface picks a step of the scale and never
  tunes size, weight, line height or letter spacing locally. If the scale
  cannot express a recurring need, extend it in `tokens.css`.
- Never change weight on hover or selection; it shifts layout.
- Sentence case for headings, buttons, menus, labels and column names.
  Never uppercase labels with added letter spacing.
- Carry hierarchy inside a line with ink and weight, not size: the state in
  `--fg-primary` at 450, its explanation in `--fg-tertiary` at 400, same
  size. Never a smaller size as a hierarchy step.
- Rewrite or reflow before you shrink important text.

## Monospace

Mono is for identifiers only: an item ref (`web#12`), a board slug in a
ref, an id (`brd_…`), a pull-request ref, a command (`board web --as …`), a
path, a hash, code in markdown. Never for sentences, names, labels or whole
rows. In a row, only the identifier is mono. Dates people read are not
identifiers: they stay in `--font-sans`.

## Figures

A number that changes in place (a column total or badge count the stream
updates) or sits stacked with other numbers takes
`font-variant-numeric: tabular-nums`, so its digits stay still. A number
in running text (an age, a ref) stays proportional, the default.

## Wrapping

- Wrap short interface prose to avoid an orphan word
  (`text-wrap: pretty`), not to even out lines.
- A title on a card clamps to its lines (cards have a fixed height; see
  [layout](layout.md)). A title in the panel wraps in full.
- Agent-written text can be long and unbroken. Let it break
  (`overflow-wrap: anywhere`) rather than overflow. Markdown table cells
  break only between words; a wide table scrolls inside its own box.
