# 0001 — Web UI stack

- **Status:** accepted (2026-11-06), pending the maintainers' confirmation
- **Context:** ARCHITECTURE §8.2

## Decision

The web UI is **SolidJS + TypeScript, built with Vite**, with a small
hand-written pointer drag-and-drop module, plain CSS with custom properties,
and no component library. The built files are embedded into the `board-ui`
crate at compile time and served by `boardd`.

## What mattered

1. **Rendering large boards and patching live.** Thousands of cards per
   project, and events arriving continuously from many agents. An event must
   update one card or splice one id into a column, not re-render a column or
   the board.
2. **Bundle size and first load.** The UI is opened often, sometimes on
   slow machines that are already running many agents. Budget: ≤ 80 KB
   gzipped JS + CSS.
3. **Drag-and-drop** across columns and within a column, with optimistic
   moves, touch and keyboard support, and a clean revert on conflict.
4. **Build complexity.** The Rust build must not need Node; the UI build
   should be one command and fast.
5. **Contributor familiarity**, since agents and humans both maintain it.

## Options

| Option | Runtime (gz) | Update model | DnD | Build | Verdict |
|---|---|---|---|---|---|
| **SolidJS + Vite** | ~7 KB | fine-grained signals; keyed `<For>` moves DOM nodes, no diff | hand-rolled pointer module (~300 lines) or `@thisbeyond/solid-dnd` | Vite, seconds | **chosen** |
| Svelte 5 + Vite | ~10–15 KB (compiled, grows per component) | fine-grained (runes) | `svelte-dnd-action` or hand-rolled | Vite, seconds | close second |
| React 19 + Vite | ~45–60 KB (react + react-dom) | VDOM diff of subtrees; needs `memo`/virtualisation discipline at scale | dnd-kit (mature) | Vite | heavier; re-render risk on hot paths |
| Rust → WASM (Leptos, Dioxus, Yew) | 150–400 KB WASM | fine-grained (Leptos) | JS interop or custom | trunk/wasm-bindgen, slow incremental builds | one language, but payload and build cost too high |
| htmx + server-rendered HTML | ~14 KB | swap HTML fragments | Sortable.js | none | fights optimistic DnD and per-card patching from SSE |
| Vanilla TS | 0 | hand-rolled | hand-rolled | esbuild | smallest, but we would write and maintain our own reactive layer |

## Why Solid over Svelte 5

Both meet every criterion. Solid wins narrowly:
- its runtime is smaller and does not grow with the number of components;
- a column is an ordered array of ids rendered with a keyed `<For>`, and a
  move becomes a DOM-node move, which is exactly how the event model works
  (ARCHITECTURE §5);
- JSX keeps it readable for contributors who know React, without React's
  re-render semantics.

If the owner prefers Svelte, the switch is contained: the API client, the
event store and the DnD module are framework-agnostic TypeScript, and only
the view components would change.

## Consequences

- Node ≥ 22 and npm are needed to build the UI (`crates/board-ui/web`).
  `cargo build` without a built UI embeds a fallback page that explains how
  to build it, so Rust-only contributors and the Linux CI job do not need
  Node. A dedicated CI job builds the UI and runs the headless e2e.
- Visual and interaction checks run headlessly with Playwright's headless
  Chromium, never in a visible window.
