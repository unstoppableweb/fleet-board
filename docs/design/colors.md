# Colors

Back to [DESIGN.md](../../DESIGN.md).

## The layer rule

UI code uses color **roles** only: `--bg-*`, `--fg-*`, `--line-*`,
`--overlay-*`, `--effect-*`, `--shadow-*`, and the fleet-board roles built
on them ([below](#fleet-board-roles)). Raw values (hex, `rgb()`, `hsl()`,
`color-mix()`, named colors) are written in two places only:
`crates/board-ui/web/src/styles/tokens.css` and the legacy layer.

Why: a role carries its light and dark values together. A raw value stays
fixed while the theme around it moves, and breaks in at least one theme.

Pick a role for its job, never because its current hue looks right.

```css
/* Correct: a tinted state surface takes the -subtle role, its ink -strong */
.notice-failed {
  background: var(--bg-destructive-subtle);
  color: var(--fg-destructive-strong);
}

/* Incorrect: a raw value, and a legacy variable */
.notice-failed {
  background: #fde8e8;
  color: var(--text);
}
```

- **Source of truth**: `tokens.css`, light in `:root`, dark under
  `prefers-color-scheme: dark` (unless the page sets `data-theme="light"`).
  Only names declared there exist.
- **The legacy layer** keeps today's variables and values until the P2
  restyle moves each surface onto the roles. Its names are not roles: never
  use one in new code. Every use is counted in the design-lint baseline,
  which only shrinks ([lint](lint.md)).
- **Data-driven colors** (a label's or a status's color, which agents set
  as CSS hex) are the one exception. The daemon validates them, the view
  sets them as a custom property through the CSSOM
  (`style={{ "--label": color }}`), and CSS reads that property. Never
  build a style string (the CSP blocks it; docs/agents/web.md).

## What text or icon color do I use?

```
On a solid intent fill (--bg-accent, --bg-destructive)?
 ├── Yes → --fg-emphasis
 └── No
      ├── Primary content (a title, a value) → --fg-primary
      ├── Supporting text, one step down → --fg-secondary
      ├── Explanation on the same line or a column count → --fg-tertiary
      ├── A tab count or a shortcut hint → --fg-quaternary
      ├── Disabled → --fg-disabled
      ├── Small text in a state (a badge label) → --fg-{intent}-strong
      │      (--fg-success-strong, --fg-warning-strong,
      │       --fg-destructive-strong, --fg-special-strong; info: --fg-info)
      └── Accent ink for an accent action or link → --fg-accent
```

## What background do I use?

```
Is it the one highest-priority action?
 ├── Yes → --bg-accent with --fg-emphasis (hover: --bg-accent-hover)
 └── No
      ├── Destroys something for good → --bg-destructive
      │      (hover: --bg-destructive-hover)
      ├── A tinted state surface → --bg-{intent}-subtle
      │      (info, success, warning, destructive, special, accent)
      ├── A menu, popover or dialog → --bg-popover
      ├── A disabled control → --bg-disabled
      ├── A neutral fill (a chip, a skeleton) → --bg-muted
      ├── A quiet fill on a raised surface → --bg-subtle
      ├── A column, a raised panel → --bg-primary … --bg-quaternary,
      │      one step per level of elevation
      └── The page → --bg-base (behind it, --bg-depth)
```

- Hover, selection and press are **washes** laid over whatever is beneath:
  `--overlay-hover-subtle`, `--overlay-hover`, `--overlay-hover-strong`,
  `--overlay-selected`, `--overlay-press`. The dialog scrim is
  `--overlay-scrim`.
- Borders, dividers, selection edges and focus use `--line-*`. A focus ring
  is `--effect-ring-focus` (or a `--line-focus` outline); a hairline ring is
  `--effect-ring-base`.
- Elevation is `--shadow-surface-xxs` … `--shadow-surface-xl`,
  `--shadow-tooltip` and `--shadow-input-base`. Never write a `box-shadow`
  value.

## Board appearance colors

The picker previews preset and custom colors on the board glyph. These
colors are board data. The dark glyph preview maintains contrast on hover
and selected backgrounds. The selected swatch has a ring in its own color.
A swatch that needs more contrast has a thin neutral edge. The hue and
color area show the original color so that the hex value and the controls
agree.

## State colors

- Intent hues are fixed in every theme: info is blue, success green,
  warning orange, destructive red, special purple. Meaning survives a theme
  change.
- **The accent is for actions** (the primary button, a selected toggle, a
  focus ring), never for a state.
- Pair color with a shape, text or position. Color alone never carries a
  state: a status glyph has a shape per category, a priority icon a bar
  count, a presence dot a fill. This is also how a color-blind reader tells
  them apart.

## fleet-board roles

`tokens.css` adds roles for what Linear-style pickers, chips and glyphs
need. They name a meaning, never a hue, and are defined over the color
roles, so they follow the theme. Use them for their component only.

**Status** (`--status-*`, drawn by `StatusGlyph`, P1b). Linear has five
state types; fleet-board has six categories plus the protected Duplicate
status (ARCHITECTURE §3). The glyph's shape tells them apart:

| Category | Role | Over |
| --- | --- | --- |
| `backlog` | `--status-backlog` | `--fg-quaternary` |
| `queued` | `--status-unstarted` | `--fg-tertiary` |
| `active`, `review` | `--status-started` | `--fg-warning` |
| `done` | `--status-completed` | `--fg-special` |
| the Duplicate status | `--status-canceled` | `--fg-quaternary` |
| `blocked` | `--status-blocked` | `--fg-destructive` |

A status with its own color (set by an agent) draws its glyph in that
color instead; the shape still says the category ([markers](markers.md)).

`blocked` has no Linear state type. **Decision (P1b, 2026-11-13):** it
inks red through the destructive role, `--status-blocked` over
`--fg-destructive` (the maintainers' default; Linear also shows blocked in red),
and its own shape, a filled circle with a bar, keeps it apart from
anything else red. The role references `--fg-destructive`, so it follows
the theme and meets that ink's contrast (4.5:1 as text, more than 3:1 as a
glyph, on the light and dark surfaces). A category this build does not
know (`unknown`) draws the backlog glyph with its status name in text.

**Priority** (`--priority-*`, drawn by `PriorityIcon`, P1b). Urgent is the
only colored level (`--priority-urgent`, over `--fg-destructive`). High,
medium and low share `--fg-secondary` and differ by filled bars (three, two,
one); unfilled bars are `--priority-bar-empty`. No priority is
`--priority-none`.

**Presence** (`--presence-*`, the presence dot): active
`--presence-active` (filled), inactive `--presence-inactive` (ring),
disabled `--presence-disabled` (struck). The shape is the state, and the
state is always text too (`title`, `aria-label`).

**Chip** (`--chip-bg`, `--chip-bg-hover`, `--chip-fg`, `--chip-line`): a
neutral token for a label, a property or a filter (`Chip`, P1b). A label's
own color shows as a dot inside it, never as the chip's fill.

**Segment** (`--segment-bg`, `--segment-bg-hover`, `--segment-bg-selected`,
`--segment-fg`, `--segment-fg-value`, `--segment-line`,
`--segment-divider`): Linear's segmented filter chip
(`Status | is | In Progress | ×`) and segmented controls. The property and
operator take `--segment-fg`, the value `--segment-fg-value`, and
`--segment-divider` separates the segments.

## Never

- Raw colors outside `tokens.css` and the legacy layer, or a legacy
  variable in new code.
- A component-local light and dark pair. A role expresses the relationship
  once, in `tokens.css`.
- A solid intent at low opacity for a tint. A tint is the intent's
  `-subtle` role.
- A role name `tokens.css` does not declare. CSS drops an unknown `var()`
  silently; `fleet/token-vars` fails it ([lint](lint.md)).
- The accent, or a status role, borrowed for an unrelated meaning.

## When a role is missing

1. Confirm no existing role expresses the meaning.
2. Confirm the need recurs; a one-screen preference is not enough.
3. Add the narrowest role to `tokens.css`, named for its meaning, with a
   light value in `:root` and a dark value in the dark block. Prefer a
   reference to an existing role (`var(--fg-warning)`) over a new raw value.
4. Check contrast in light and dark: 4.5:1 for text, 3:1 for glyphs and
   control edges against the surfaces it sits on.
5. Document it here, in the same change.

## Decision: the base design system's default theme

Maintainer decision, 2026-11-13: fleet-board uses the base design system's
default theme: the
green accent (`--bg-accent` #058813, focus `--line-focus` #209424) and warm
neutrals, a full match with no blue brand override. Surfaces adopt
the roles in the P2 restyle; until then the legacy layer keeps today's
look.

## Dark palette (soft contrast)

Maintainer request, 2026-11-16: white ink on a near-black page
was harsh to read. The dark roles now use the palette of fleet-rs
`1d005a14`, which adapts the base design system's dark theme. The surface ladder moves one
step up, and primary ink is an off-white. The light theme does not change.
The accent (#058813) and focus (#209424) do not change.

| Role | Base dark | fleet-board dark |
| --- | --- | --- |
| `--bg-depth` | #060606 | #0B0B0B |
| `--bg-base` (the page) | #0B0B0B | #101010 |
| `--bg-primary` | #101010 | #161616 |
| `--bg-secondary` | #161616 | #1E1E1E |
| `--bg-tertiary` (popovers) | #1E1E1E | #262626 |
| `--bg-quaternary` (tooltips) | #262626 | #2E2E2E |
| `--bg-disabled` | #1D1D1C | #252524 |
| `--fg-primary`, `--fg-selected` | #FFFFFF | #CECECE |
| `--fg-secondary` | #B7B7B6 | #B7B7B6 |

- `--fg-emphasis` stays white. It is the ink on the solid intent fills:
  white gives 4.6:1 on `--bg-accent`, and #CECECE would give 2.9:1.
- `--bg-disabled` is fleet-rs's value. It is lighter than `--bg-secondary`,
  but a little darker than `--bg-popover` (`--bg-tertiary`, #262626), as on
  main. A disabled filled button on a menu or dialog keeps the same small
  step that it had on main.
- The legacy layer's page and default ink follow the roles in dark
  (`--bg: var(--bg-base)`, `--text: var(--fg-primary)`).

Measured contrast (WCAG 2), dark:

| Ink | On `--bg-base` | Lowest on a surface |
| --- | ---: | ---: |
| `--fg-primary` #CECECE | 12.1:1 (white was 19.0:1) | 6.2:1 (`--bg-muted` over `--bg-quaternary`) |
| `--fg-secondary` #B7B7B6 | 9.5:1 | 4.9:1 (`--bg-muted` over `--bg-quaternary`) |
| `--fg-tertiary` #8C8C8B | 5.7:1 | 2.9:1 (`--bg-muted` over `--bg-quaternary`), on main 3.2:1 |

Primary and secondary ink, the body text, stay at 4.5:1 or more on every
surface, the `--bg-muted` and `--bg-subtle` washes included. Tertiary ink
is for short explanations after a state. It keeps 4.5:1 or more on the
solid surfaces from `--bg-depth` to `--bg-secondary`. It is under 4.5:1 on
`--bg-tertiary` (4.496:1, a popover) and on `--bg-quaternary` (4.0:1, a
tooltip). It is also under 4.5:1 on most washes. The `--bg-subtle` wash
goes down to 3.3:1 (from `--bg-secondary` up). The `--bg-muted` wash goes
down to 2.9:1 (from `--bg-base` up). On main the lowest
was 3.2:1. Do not put tertiary text on a popover, a tooltip, or a
muted or subtle fill.
