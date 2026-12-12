# Process and verification

Back to [DESIGN.md](../../DESIGN.md). Commands and the UI's layout:
docs/agents/web.md. Test policy: AGENTS.md, "Test policy".

**Never open a browser window.** Everything runs headless: Playwright with
headless Chromium, and PNGs you read from disk (docs/agents/web.md, "Rule
zero").

## Workflow

For any UI change:

1. Name the user's task, the person's and the agent's (what the CLI does).
2. Find the closest shipped view, component and Linear pattern.
3. Choose roles from `tokens.css` and the primitives in `src/ui/` before
   writing local styles.
4. Build the smallest complete behavior, with its non-happy states:
   loading, empty, failed, read-only, signed out, reconnecting.
5. Prove it with a red-green test (below).
6. Build, lint and check the budget.
7. Capture headless screenshots, before and after.
8. Say in the PR where the design follows Linear and where it departs.

## Build and lint

```bash
scripts/build-ui.sh   # npm ci, typecheck, design lint, unit tests, vite build, budget
```

- The **design lint** (`lint/ratchet.mjs`, `lint/check-disables.mjs`) runs
  inside the build. Its baseline only shrinks: fix a counted problem and
  lower the baseline with `node lint/ratchet.mjs --write` in the same
  change; never raise a count or add a disable comment
  ([lint](lint.md)).
- The **bundle budget** (`scripts/check-ui-budget.sh`) runs last. A new
  panel that most sessions never open is lazy (docs/agents/web.md,
  "Bundle budget"). Report the first-load and total figures in the PR when
  they change.
- The PR total cap follows main. Measure main and the PR with the same
  build and gzip settings. Record the main commit, the measured totals,
  and the PR's own delta in bytes for review. The cap is main's measured
  total plus the reviewed delta plus 100 B. If main grows, measure again
  and keep the reviewed delta. Take any increase in the PR's own delta
  back to review.
- To run the check with the PR cap, supply both the current main total
  and the reviewed delta in bytes. The check computes the cap and
  requires at least 100 B of room. With those inputs, the computed cap
  takes precedence over `UI_TOTAL_BUDGET_KB`.

  ```bash
  UI_MAIN_TOTAL_BYTES="$main_total" UI_REVIEWED_DELTA_BYTES="$reviewed_delta" \
    scripts/check-ui-budget.sh /path/to/pr/dist
  ```

## Screenshots

`scripts/ui-screenshots.sh "$PWD/target/ui-shots"` runs the e2e suite
headless and writes each view's PNG, light and dark. For a UI change:

- Capture the affected surfaces **before** (on the base branch) and
  **after**, in **light and dark**, at a **narrow** (390 px) and a **wide**
  (1280 px) viewport. Where the suite has no shot at the width you need,
  take it from a scratch spec (`e2e/tests/**/*.scratch.spec.ts`, never
  committed) that sets the viewport.
- Read the PNGs; check them against these docs, not just "looks fine".
- Attach before and after to the PR. A P2 restyle PR shows every surface
  it touched.

## Verify

Check every affected surface for:

- Light and dark, with equal hierarchy and contrast.
- Narrow and wide: no clipped labels, controls or content, no horizontal
  scroll outside the board.
- The keyboard: every action reachable, shortcuts never firing in fields,
  Esc closing the innermost layer, focus visible and returned
  ([interaction](interaction.md#keyboard)).
- Screen-reader names on icon-only controls and markers.
- Reduced motion.
- Long agent-written text, empty and dense boards (thousands of cards),
  live updates arriving mid-action, errors, loading, a non-member and a
  signed-out viewer.

Automated checks catch mechanical failures; they do not replace looking at
the screenshots.

## Test plans

Follow the repository's test policy (AGENTS.md):

- Every change is proven red-green. Ordinary UI changes use a **scratch**
  test, never committed: web unit tests in `src/**/*.scratch.test.ts`
  (`npx vitest run <file>`), Playwright in
  `e2e/tests/**/*.scratch.spec.ts`. Record the command and the before and
  after result in the PR.
- **Commit** a test only for a critical contract: the web store's version,
  `seq` and optimistic-move rules, the take-over confirmation, markdown
  sanitising, the CSP and token handling, and one Playwright path per
  major surface. Prefer extending an existing spec to a new file.
- A larger effort writes its test plan (Arrange, Act, Assert) before it
  starts and reports the results before it merges.

## Primitives and rules

Primitives in `src/ui/` take props and callbacks; they never read the
store, the router or the API client. Promote a view's composition into
`src/ui/` only once it repeats. When a review correction repeats, make it
durable in the narrowest place: intent in these docs, visual mechanics in
tokens or primitives, detectable failures in the design lint.
