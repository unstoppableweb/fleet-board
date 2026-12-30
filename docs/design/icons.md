# Icons

Back to [DESIGN.md](../../DESIGN.md).

## Source

fleet-board's icons are small inline SVG components drawn in-house: no
icon font, no icon package (a runtime dependency needs a decision record,
docs/agents/web.md), no `<img>` of an SVG, and no `data:` URL (the CSP
blocks it). Today they live beside the components that use them (the card's
comment, child, subscriber and paperclip icons in `views/Card.tsx`); P1b
gathers them under `src/ui/` with the primitives.

Every icon:

- is drawn on a 16 × 16 `viewBox` with a stroke of `currentColor`, so it
  takes the ink of the text around it (a [color](colors.md) role);
- is `aria-hidden="true"`; the control or the text beside it carries the
  name;
- keeps one stroke width across the set at one size.

If the right icon does not exist, use a clear text label or no icon. Never
use emoji, initials, punctuation or Unicode glyphs (`✓`, `×`, `▸`) as
interface icons, and never fabricate a logo.

## Sizes

Size an icon in CSS on the element that holds it, at one of these steps:

| px | Use |
| --- | --- |
| 12 | Glyphs in badges and chips, small chevrons, card meta counts |
| 14 | The default: buttons, menu rows, list rows, icons in text |
| 16 | Left navigation, compact icon buttons, status and priority glyphs in rows |
| 20 | Top-bar icons |

Keep the glyph size independent of its hit area: a 14 px glyph in a 28 px
button. Never size an icon with `width`/`height` attributes on the `<svg>`
at the call site, or an inline style.

## Left navigation

The rail and phone drawer share the local SVG components in `src/ui/icons.tsx`.
The three board destination drawings load with `src/views/LeftNav.tsx`.
The drawings use the repository's MIT license. Destination icons use a
16 × 16 view box, a 1.4 stroke and the row's text color.

Inbox uses a tray, My tasks a person with a check, Waiting on me a clock,
and All tasks stacked lists. Favorites uses a star and Find PR uses a
magnifier. Within a board, Tasks uses a checklist, Projects a box, and
Settings a gear. Preferences uses sliders, My Activity a pulse on the
identity button, and sign-in help an arrow into a door.

The Boards heading and board rows use a small filled triangle after the
label. The Waiting on me quick view uses the same triangle. It points
right when closed and down when open.
Tasks, Projects and Settings have a 12 px inset under their board row.

## Board identity

`EntityIcon` shows the board's drawing beside its name in the rail, the
board picker and the board header. It uses the same quiet outline style
as Linear. The header uses a plain heading. The drawing and its color
come from the same board data as the name.

General settings also preview the draft glyph beside Change in the Icon
and color row.

The drawings use the 24 × 24 Lucide Static 0.468.0 set. The browser draws
the paths from local code. The 59 alternatives to `kanban` load in one
chunk on demand. The built UI serves the
[Lucide and Feather licenses](../../crates/board-ui/web/public/LICENSE-LUCIDE.txt).
An unknown name uses `kanban`. A missing color uses one of nine presets
chosen from the board ID, so renaming the board keeps its color.
The default drawing uses the same space and color while a drawing loads.
It stays visible if the chunk fails to load.

The glyph uses a display shade that reaches 3:1 on the normal, hover and
selected backgrounds in either theme. The shade applies only to the
glyph. The name carries the accessible label.

## One concept, one component

A concept that recurs (comment, attachment, subscriber, close, more,
chevron) has exactly one icon component, and every surface renders it.
Change the glyph in that one place, never at a call site.

```tsx
// Correct: the shared concept icon
import { PaperclipIcon } from "./Card";
<PaperclipIcon />

// Incorrect: a second paperclip drawn where it is used
<svg viewBox="0 0 16 16"><path d="…" /></svg>
```

## Status, priority and presence glyphs

These are markers, not icons: `StatusGlyph`, `PriorityIcon` (P1b) and the
presence dot own their shapes and roles ([markers](markers.md)). Never draw
a status circle or priority bars with a generic icon.

## Glyph details

- A glyph must read at the smallest size it renders. If it smudges there,
  simplify its interior and keep its silhouette.
- A filled state (a selected star, a filled presence dot) is the outline
  shape filled in, not a different drawing.
- Directional glyphs (chevrons, arrows) point where things go: a submenu
  chevron points to the submenu, a disclosure chevron turns down when open.

## Agents and people

There are no avatars. An agent or a human is its name (display name, else
`@handle`) with the presence dot before it ([markers](markers.md)). Never a
hand-made circle of initials, and never a color hashed from a name: a
color would read as a meaning. A future avatar is a design decision with
its own primitive.
