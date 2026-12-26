# Design lint

Back to [DESIGN.md](../../DESIGN.md).

The design lint keeps new UI code on the tokens while today's code moves
onto them surface by surface (the P2 restyle). It lives in
`crates/board-ui/web/lint/`, a dev-only package with its own
`package.json` (typescript-eslint parses with TypeScript 6; the app builds
with TypeScript 7). Nothing in it reaches the bundle.

`scripts/build-ui.sh` and CI's web job run it after the typecheck:

```bash
cd crates/board-ui/web
(cd lint && npm ci)
node lint/ratchet.mjs          # stylelint + ESLint against the baseline
node lint/check-disables.mjs   # disable comments against the allowlist
```

## What it checks

**CSS** (`src/**/*.css`, stylelint, `lint/stylelint.config.mjs`):

| Rule | Asks for |
| --- | --- |
| `color-no-hex`, `color-named`, `function-disallowed-list` | no raw colors: no hex, named colors, `rgb()`, `hsl()`, `color-mix()` and the like |
| `fleet/token-vars` | every `var(--name)` is a token in `src/styles/tokens.css`, or a property the same file sets on a component selector (a card's `--accent`); a legacy variable is reported |
| `declaration-property-value-allowed-list` | `z-index` from `--z-index-*`; `box-shadow` from `--shadow-*`/`--effect-*`; radii from `--radius-*`; margin, padding and gaps from `--space-*` (or `0`, `auto`); `font-size` from `--text-*`, `font-weight` from `--font-weight-*`, `font-family` from `--font-sans`/`--font-mono`, `line-height` from `--text-*--line-height` (or `inherit`, `normal`, and `1` to center a glyph), and the `font` shorthand built from those (or `inherit`) |
| `declaration-property-value-disallowed-list` | no `transition: all`: name the property that moves |

`tokens.css`, the reference roles used only by the catalogue
(`catalogue-tokens.css`), and the legacy layer (`legacy.css`) are where
values are written, so these rules skip them. Move a reference role's
definitions to `tokens.css` when an app component adopts it.

**TSX** (`src/**/*.{ts,tsx}`, ESLint, `lint/eslint.config.mjs`):

| Rule | Asks for |
| --- | --- |
| `fleet-design/no-inline-style-design` | a JSX `style` sets no color (any color property), background, border, outline, shadow, spacing, size (logical sizes too) or type, in any object it can evaluate to: through `?:`, `&&`, `||`, `??`, spreads, and a `const` bound to an object literal; a custom property (`"--label": color`), a transform or a run-time position is fine |
| `solid/style-prop` | Solid's object form of `style` (the CSP blocks string styles) |
| `solid/no-innerhtml` | no `innerHTML`: agent-written text is text (docs/agents/web.md) |

## The ratchet

`lint/baseline.json` counts today's problems per file and rule. `node
lint/ratchet.mjs`:

- **fails on a new problem**: a count above its baseline, or a file or rule
  the baseline doesn't list. Fix it with a token or a class.
- **fails on a fixed problem** until you lock the improvement in with
  `node lint/ratchet.mjs --write`, which lowers the counts and never raises
  one. Commit the lowered baseline with the fix.
- `--init` rewrites the baseline from scratch. It is only for the
  stylesheet split, which moves counts between files, and, in the PR
  that adds the lint, for its own rule changes and its merges of main
  (CSS that landed before the lint existed); never use it to admit new
  problems.

A P2 surface PR lowers its files' counts, ideally to zero, and attaches
headless before and after screenshots ([process](process.md)).

To see the problems behind a count, with their lines:

```bash
cd crates/board-ui/web
node lint/ratchet.mjs --list src/styles/card.css
```

## Disable comments

A design rule is not turned off in code. No comment can hide a problem
from the count: ESLint runs with `noInlineConfig` (an `eslint-disable…`
or `/* eslint rule: "off" */` comment has no effect) and stylelint with
`ignoreDisables`. `node lint/check-disables.mjs`
also fails on an `eslint-disable…` or `stylelint-disable…` comment that
names a design rule (on any line of the comment), or names no rule (which
means all of them), and on an inline ESLint config comment that names one,
unless
`lint/disable-allowlist.json` lists that file and rule with a reason; and
on an allowlist entry whose comment is gone, so the list only shrinks. An
agreed exception (a data-driven color, say) is rare and gets a reason a
reviewer can check.

## The legacy layer

`src/styles/legacy.css` keeps today's variables (`--bg`, `--surface`,
`--text`, `--muted`, `--focus`, `--cat-*`, `--p-*`, …) and their values,
so the UI looks the same until a surface moves onto the roles. Every use
of one is a `fleet/token-vars` problem in the baseline. When the last use
is gone, the variable is deleted from `legacy.css`; when the file is empty,
it goes.

## Splitting the stylesheet

`src/styles.css` is an index of `@import`s: the tokens, the legacy layer,
the base rules and one file per surface under `src/styles/`. The split is
made by `crates/board-ui/web/scripts/split-styles.mjs` from the section
comments (`/* ---- Name ---- */`) of the single stylesheet, so a branch
that still edits the old `styles.css` can be split again after a rebase
(see the script's header). The lazy panels share styles through
`views/panelStyles.ts` and `views/sidePanelStyles.ts`. Keep the attachment
list and chips in `attachments.css`, which `views/panelStyles.ts` imports.
Only `AttachmentPreview.tsx` imports `attachment-preview.css`.
Move only lint-clean rules between files to keep the ratchet's per-file counts.
