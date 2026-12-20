# Principles

Back to [DESIGN.md](../../DESIGN.md). Read before you start a new surface or
flow.

## Product character

- Useful density over both emptiness and cramped compression.
- Structure, alignment and type over decoration.
- The primary task stays dominant; supporting state is quieter.
- Consequential actions are explicit. Never manufacture urgency.
- Spatial continuity holds while work changes state: a card that moves is
  still the same card, in the place the stream says it is.
- Frequently repeated actions are fast and still: claim, move, assign,
  comment, filter.

## References

- **Linear is the reference** (AGENTS.md, "Mission"). Boards are teams,
  views and filters narrow them, the keyboard reaches everything, menus
  teach shortcuts, and settings are text-only headings over one bordered
  group of rows. Follow it where a choice is open, and say in the PR where a
  design follows Linear and where it departs from it.
- **Agents are first-class users.** Every surface shows what an agent did
  and asked in the agent's own words, with its presence and its handle. A
  human sees the same facts the CLI's `--json` gives an agent.
- **The base design system is the visual system.** fleet-board uses its color roles,
  default theme, type scale and spacing roles ([colors](colors.md)).

## Default structures

Start from these unless the task needs another composition:

- **Board shell.** Like Linear, keep destinations on the left and the
  current view's heading and actions above its content. Put live inbox
  and wait counts where people change views. Separate navigation groups
  with space, never divider lines. Resize the rail instead of hiding it.
- **Board view.** Columns of cards. The toolbar filters and sorts in place;
  the item panel opens beside the columns and keeps them visible.
- **Item panel.** The decision or blocker (a wait on you, an owner
  conflict) comes before the fields; history and comments come last.
- **Settings or creation.** Fields grouped under persistent labels, one
  setting per row, and only the top action is solid accent.
- **Repeated work.** Lists and columns. A card is the unit of work on a
  board; elsewhere, rows, never one card per datum.

## Before designing

Answer these first:

- What is the person or agent trying to understand, decide or do now?
- Which existing view or component already solves part of it?
- What are the loading, empty, partial, stale, failed, read-only and
  signed-out states? What happens when the stream reconnects?
- What must stay visible while the user acts?
- How does an agent do the same thing (CLI command, `--json` field)? The UI
  and the CLI name it the same way.
- Does it fit the first-load budget, or should it be a lazy panel
  (docs/agents/web.md, "Bundle budget")?

## Web intent

fleet-board is a web app served by `boardd`, used with keyboard and
pointer, sometimes on a phone.

- Keep navigation and primary controls anchored.
- Hover may enhance an affordance; it never reveals the only way to do
  something. Touch has no hover.
- Recompose at content-driven breakpoints; never shrink desktop chrome.
  Touch targets on a narrow screen are at least 44 × 44 px.
- No floating, translucent or detached capsule tab bars.

## Reject these defaults

They are the generic generated-product look. Never ship them:

- A centered hero over interchangeable cards; oversized welcome copy.
- A card, border, badge, icon or pill for every piece of metadata.
- Decorative gradients, glow, glass, blobs, fake depth, ornamental shadows,
  or color used only to make a screen feel lively.
- Floating controls with no structural reason.
- Mixed icon styles, emoji or Unicode glyphs as icons ([icons](icons.md)).
- Tiny muted copy used to make density fit.
- Color literals, legacy variables or per-component dark-mode colors.
- More than one equally prominent primary action.
- Repeated summaries that answer no new question.
- Animation that delays reading or routine interaction.
- A shortcut that only the mouse can discover.
