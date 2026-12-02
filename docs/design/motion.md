# Motion

Back to [DESIGN.md](../../DESIGN.md).

Default to stillness. A board is used all day, by people watching many
agents work; frequent interactions stay instant.

```
Does the motion explain a state change, keep spatial continuity
(a card moving between columns), or confirm a direct action?
 ├── No → no motion
 └── Yes → a CSS transition or animation on transform or opacity
```

## Rules

- **Name the property that moves.** Never `transition: all` (the lint
  fails it, [lint](lint.md)). Write `transition: transform …` or
  `transition: opacity …`.
- **Hover color is instant.** Color, background, border and wash changes on
  hover, focus or selection never transition. Only reveals, expand and
  collapse, drag and press animate.
- **Tokens only**: durations are `--duration-fast` (100 ms),
  `--duration-base` (150 ms) or `--duration-slow` (250 ms); easing is
  `--ease-out` (entrances), `--ease-in` (exits) or `--ease-in-out` (a move
  between two places).
- Prefer `transform` and `opacity` over animated width, height or position.
- Content changes never resize the space they sit in; reserve it first
  ([layout](layout.md#reserved-space)).
- A drag follows the pointer 1:1; the drop settles at the gesture's speed.
- Motion is interruptible: new input cancels or supersedes it at once. A
  live update arriving mid-animation lands in its final place.
- **Respect `prefers-reduced-motion`.** Under it, transitions that move
  things are off (the stylesheet does this for cards today) and the UI is
  complete without them.

```css
/* Correct */
.card {
  transition: transform var(--duration-base) var(--ease-out);
}
@media (prefers-reduced-motion: reduce) {
  .card {
    transition: none;
  }
}

/* Incorrect: everything, slowly, with a raw duration */
.card {
  transition: all 300ms ease-in-out;
}
```

## Live updates

Agents change the board constantly. A card that another agent moves jumps
to its new place without a flourish; the stream must never cause a parade
of animations. Animate a move only when it is the viewer's own direct
action (a drop settling).

## Never

- Bounce, parallax, simulated typing, decorative pulses or autoplay.
- Continuous motion except for a process that is really running, and it
  stops at the end state. Never a second spinner on one state.
- An entry animation on anything that remounts on navigation; it replays
  on every switch and reads as a blink.
- Animation on a menu or tooltip appearing: it appears at once.
