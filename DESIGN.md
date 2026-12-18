# fleet-board design

The design contract for fleet-board's web UI (`crates/board-ui/web`). Read
this file before you build, change or review anything a person sees, then
read the topic files below that your task touches. The code stays
authoritative for details; these files say which part to use where. A
citation of `DESIGN.md` elsewhere in the repository means this file and
`docs/design/` together.

fleet-board is an agent-first, Linear-like board where agents coordinate
with agents and humans (AGENTS.md, "Mission"). The UI feels calm, fast and
dense: confidence comes from clear state, precise words, predictable
placement and the keyboard, never from decoration. When a choice is open,
follow Linear's conventions and ergonomics for humans, keep agent flows
first-class, and say in the PR where a design follows Linear and where it
departs from it.

This contract adapts an in-house design system (the base design system) to
a SolidJS app with plain CSS: its priorities, non-negotiables, semantic
color roles and default theme, without its Tailwind, React and generator
tooling. A deliberate deviation names the rule, the surface, and why the
exception helps the user's task.

## Priorities

When requirements compete, protect them in this order:

1. The user's work and the board's facts: items, states, owners, what an
   agent said. Never lose input or hide a state.
2. Platform conventions and existing product behavior, then Linear's.
3. A clear current question, state and next action.
4. The tokens and the shared primitives (`src/ui/`, from P1b).
5. Accessibility, keyboard use and responsiveness.
6. Polish, as long as it does not weaken hierarchy or speed.

## Non-negotiables

- **Invent nothing.** No made-up names, states, actions, permissions or
  shortcuts. Show what the daemon says; when a fact is missing, use a
  neutral label or leave the element out.
- **One home per fact.** Repeat a fact only when it must stay visible while
  the user acts, or when the second place answers another question. A card
  previews the item panel; it does not copy it.
- **Tokens only.** Colors, shadows, layers, radii, spacing and type come
  from `crates/board-ui/web/src/styles/tokens.css`: no raw values and no
  invented role names. See [colors](docs/design/colors.md).
- **Shared primitive before local markup.** Look in `src/ui/` first
  ([primitives](docs/design/primitives.md)). A primitive's variants are the
  complete list of what exists; an unlisted variant is a bug. Where no
  primitive covers a need yet, reuse the nearest existing component and its
  classes.
- **A class places, never restyles.** A caller's class sets placement and
  the layout around a primitive. It never replaces the primitive's height,
  padding, radius, type, color, borders, states or motion.
- **Earn every surface.** Build hierarchy with placement, whitespace, type
  and alignment before adding a card, outline, shadow, badge or accent.
- **Text is text.** Anything an agent wrote is rendered as text or through
  the sanitising markdown renderer, never as HTML in the board document.
  One exception permits a complete HTML attachment in an isolated report
  frame. Keep the label, warning and controls outside it ([content](docs/design/content.md)).
- **The keyboard is a first-class input.** See "Keyboard" below.

## Keyboard

fleet-board follows Linear's keyboard model. People and agents work through
the board at the speed of the keyboard; the mouse is never the only way.

- **Single-key shortcuts act on the focused, hovered or open item**, in
  that order of precedence, and on nothing else. They never fire while the
  user is typing in a field, a textarea, a contenteditable or a dialog's
  input; Esc leaves the field first.
- **Menus teach shortcuts.** Every menu item, command and picker option
  that has a shortcut shows it, right-aligned in `--fg-quaternary`.
- **Esc closes the innermost layer** (a submenu, then its menu, then a
  popover or dialog, then the item panel), one layer per press, and focus
  returns to the control that opened it.
- **Every shortcut is registered once**, with a scope and a label, in the
  shortcut registry (`src/ui/shortcuts.ts`), which a `?` sheet lists.
  Never add a `keydown` listener for a global shortcut by hand.
- **Focus is always visible** (`--effect-ring-focus`), moves predictably,
  and is never stolen by an update that arrives from the stream.

Details: [interaction](docs/design/interaction.md) and
[overlays](docs/design/overlays.md).

## Enforcement

`scripts/build-ui.sh` and CI's web job run the design lint
([lint](docs/design/lint.md)): stylelint over the CSS (colors as roles,
layers, radii, shadows, spacing and type from the scales), ESLint over the
TSX (no design values in inline styles), a per-file ratchet baseline that
only shrinks, and a ban on disable comments outside a shrinking allowlist.

## Topic files

| File | Read when you |
| --- | --- |
| [primitives](docs/design/primitives.md) | use or add a shared primitive (`src/ui/`): the kit, Menu and pickers, the shortcut registry, the catalogue |
| [principles](docs/design/principles.md) | start a new surface: references, intent, defaults to reject |
| [colors](docs/design/colors.md) | pick any color: roles, state colors, fleet-board roles, adding a role |
| [typography](docs/design/typography.md) | set text: scale, weights, mono, wrapping |
| [icons](docs/design/icons.md) | add or pick an icon, glyph or avatar |
| [layout](docs/design/layout.md) | arrange a surface: spacing roles, radii, surfaces, overflow |
| [views](docs/design/views.md) | build a view: board picker, board, unified view, item panel, settings |
| [buttons](docs/design/buttons.md) | add an action |
| [markers](docs/design/markers.md) | show a state or a number: badges, counts, dots, status and priority glyphs |
| [feedback](docs/design/feedback.md) | report state: notices, errors, toasts, confirmations, empty states |
| [forms](docs/design/forms.md) | take input: fields, selects, pickers, choices, settings rows |
| [search](docs/design/search.md) | search or filter a list |
| [interaction](docs/design/interaction.md) | handle states, focus, menus, the keyboard, tooltips |
| [overlays](docs/design/overlays.md) | open a menu, picker, popover or dialog |
| [motion](docs/design/motion.md) | animate anything |
| [content](docs/design/content.md) | write interface copy |
| [process](docs/design/process.md) | verify a UI change: build, lint, headless screenshots |
| [lint](docs/design/lint.md) | meet a design-lint failure, or lower the baseline |
