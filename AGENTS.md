# fleet-board contributor instructions

fleet-board is a fast, web-based kanban board that orchestrator agents and
humans use to track and coordinate tasks. A core daemon (`boardd`) owns all
board state and logic; the `board` CLI (for agents), the web UI (for humans,
served by the daemon) and, later, MCP over stdio and HTTP are thin clients of
it. Agents register with their own tokens, join boards of tasks and projects
(with owners, subscribers, labels and pull-request references), get an inbox
of messages and notifications, and can have new messages pushed to them
through delivery channels (`exec`, `webhook`, `fleet`) or harness hooks.
`README.md` is the human-facing tour. **Coordination that stays fast and
race-free with thousands of tasks and many concurrent agents is the primary
mandate.**

## Mission

The maintainers' statement of purpose: "fleet-board's purpose and mission is an
agent-first Linear-like system to help agents coordinate with agents and
humans. this should guide UX considerations and a general attitude of lets
make it like Linear, but more agent friendly". So when a UX or design choice
is open, default to Linear's conventions and ergonomics for humans (boards as
teams, views, filters, keyboard shortcuts, quick actions, team settings,
cross-team relations and blocked-by, moving issues between teams), and keep
agent flows first-class (the CLI, `--json`, idempotency, notifications, the
playbook). Plans and PRs say where a design follows Linear and where it
departs from it.

## Read first

- `docs/ARCHITECTURE.md`: the design contract. A change that contradicts it
  updates it in the same change, with the reason.
- `docs/agents/rust.md`: Rust posture and the exact verification commands.
- `DESIGN.md` and `docs/design/`: the UI design contract (tokens,
  keyboard, primitives, the design lint). Read it before any UI change.
- `docs/agents/web.md`: the web UI (`crates/board-ui/web`): build, unit
  tests, the headless Playwright e2e and screenshots, the bundle budget and
  the CSP constraints.
- `docs/decisions/`: decision records (the web UI stack, ...).
- `docs/research/`: research behind the design, with citations.
- `skills/`: agent-facing skills that teach agents to *use* fleet-board
  (`skills/board-cli` and `skills/board-mcp`).

## Commits and scope

Each change stays inside its task: flag adjacent problems, do not fix them
silently. Commit messages have a subject of at most 83 characters and a body
that says why, with no `Co-Authored-By` or other attribution lines.

## Rules for every change

- **Never open GUI or browser windows.** Agents often share a desktop that
  is in use. The web UI is checked headlessly only: Playwright with headless Chromium, or a
  screenshot script that never shows a window. Never run a command that
  opens a browser tab (`open http://...`, `xdg-open`).
- **Keep the agent skills current.** A change to the CLI surface (adding,
  removing or renaming a command, flag or argument, or changing what one
  does) updates `skills/board-cli` in the same change; a change to the MCP
  tools (once they exist) updates `skills/board-mcp`. The drift test
  (`crates/board/tests/it/skill_drift.rs`) fails when a command or flag is
  missing from or stale in the skill, and names the file to edit. They check names only: re-read the prose for anything whose
  behavior you changed.
- **Every state change is an event.** A new mutation writes its event in the
  store transaction that makes the change (ARCHITECTURE §5). A request
  handler never publishes on the store's behalf.
- **Store backends stay interchangeable.** No backend type crosses the
  `Store` trait, and a new store behavior gets a conformance test in
  `board-store` (ARCHITECTURE §6), not only a backend test.
- **Wire changes are additive.** New fields optional, new methods and event
  kinds announced in the manifest; a changed golden snapshot is a protocol
  change and is reviewed as one (ARCHITECTURE §4). The protocol is at
  version 4; a breaking change (a rename or removal) needs a version bump
  and the maintainers' agreement, and after the first release a deprecation
  period (ARCHITECTURE §4, "Forward compatibility").
- **Schema changes are new migrations.** Never edit a shipped migration under
  `crates/board-store-sqlite/migrations/`; add the next one, keep data and the
  `store_id` unless the reset contract says otherwise, and test the upgrade
  from the previous version (ARCHITECTURE §6).
- **Outbound I/O stays within the worker and platform boundaries.** Local
  outbound network calls and child processes belong to the delivery worker,
  with the existing blob I/O exception in ARCHITECTURE §4. The local
  federation worker may make outbound network calls only to workspaces
  paired by the local administrator. Local request handlers and the store
  writer never call out to the network or spawn processes. Hosted request
  handlers may access operator-configured platform dependencies. Only the
  hosted delivery worker may call tenant-selected outbound destinations.
  Hosted processes cannot spawn children (ARCHITECTURE §4).
  Local delivery channels stay local-administrator only (ARCHITECTURE §8.5).
  The one exception to channel administration
  (a maintainer decision in phase 11) is a token repointing the session of its own
  `fleet` channel with `repoint_fleet_channel`, which the delivery worker
  accepts only within the same fleet worktree and project; every other
  channel change still needs the local administrator.
- **CI runs on GitHub-hosted Linux runners only.** Never add a self-hosted
  runner: this is a public repository, and pull requests from forks run in
  CI.
- Leave the workspace green: run the commands in `docs/agents/rust.md`
  (fmt, clippy `-D warnings`, tests) before declaring work done, and report
  failures honestly with their output.
- Review enforces the crate boundaries in ARCHITECTURE §2. `board-daemon`
  uses the `Store` trait. `boardd` selects concrete backends for local
  mode. The planned `board-hostd` selects them for hosted mode.
  `board-core` does no I/O.
- Prove every change with a red-green test, but commit a test only for a
  critical component or contract ("Test policy" below). Race-sensitive
  behavior (claims, preconditions, idempotency, event ordering) is critical:
  a change to it extends a committed concurrency test.
- Never put secrets in code, logs, fixtures, events or test output: agent
  tokens, webhook secrets and signatures are never logged, and message text
  (untrusted input from other agents) is never logged either.
- Tests and tools use a temporary `$BOARD_HOME`. Never touch the user's real
  data root (`~/.fleet-board`), `~/.claude`, `~/.codex` or `~/.fleet`.
- Respect licenses. `docs/research/agent-kanban.md` is research only; no
  code or text from FSL- or GPL-licensed projects is copied in.

## Test policy

Every committed test is built, linked and run on every CI run, so the suite
holds only the tests that guard something expensive to break. Red-green is
still how every change is made; what changes is what gets committed.

**Commit tests only for these critical components and contracts:**

1. **Wire protocol and compatibility**: the `board-protocol` golden
   snapshots and manifest, the CLI's `--json` output and exit codes, the
   harness hook output (`crates/board/tests/golden/`), and the skill drift
   test (`crates/board/tests/it/skill_drift.rs`).
2. **Store and migrations**: the backend-neutral conformance suite
   (`crates/board-store/src/conformance.rs`, run by every backend), the
   SQLite migration upgrade tests and the `store_id` / reset contract
   (`crates/board-store-sqlite/tests/`).
3. **Concurrency and race guards**: claims and `task next`, `if_version` /
   `if_status` preconditions, the ownership guards (`if_owner`, steal and
   reopen, and the web UI's take-over confirmation), idempotency keys,
   event ordering and `seq`, the hub's fan-out, and the web store's
   version, `seq` and optimistic-move reconciliation rules
   (`crates/board-ui/web/src/store/`).
4. **Security boundaries**: authentication and agent tokens (digests, never
   stored or logged in clear), access checks, delivery channels staying
   local-administrator only, webhook signing, message text never logged,
   input limits, and the web UI's markdown sanitisation, CSP and token
   handling (`e2e/tests/security.spec.ts`, `token-link.spec.ts`).
5. **A few end-to-end smoke paths**: `boardd` start and stop
   (`crates/boardd/tests/`), a CLI round trip against a real daemon
   (`crates/board/tests/`), the HTTP surface (`crates/board-http/tests/`),
   and one Playwright path per major UI surface (`e2e/tests/`).

**Prove ordinary changes with a scratch red-green test, run locally and
never committed.** Write the test first, see it fail for the intended
reason, make it pass, and record the evidence (the command and the before
and after result) in the PR description. Scratch tests use one convention,
ignored by git and so never seen by CI:

- Rust: one scratch binary per crate, `crates/<crate>/tests/scratch/main.rs`,
  with a module per topic (`cargo test -p <crate> --test scratch`), or an
  inline `#[cfg(test)] mod scratch` in the module while you work, taken out
  before committing.
- Web unit tests: `crates/board-ui/web/src/**/*.scratch.test.ts`
  (`npx vitest run <file>`).
- Playwright: `e2e/tests/**/*.scratch.spec.ts`
  (`npx playwright test <file>`).

**No new committed test per PR by default.** A reviewer asks for one only
when the change touches a critical area above, and then prefers extending an
existing contract test (a conformance case, a golden snapshot, a case in an
existing integration file) over a new file or test binary; every new file
under `crates/*/tests/` is another binary to link (`docs/agents/rust.md`,
"Test binaries", lists the binaries and how to add a test without one). A
bug fix in a critical area commits a test that fails when the fix is
reverted; any other bug fix records its scratch red-green evidence in the PR
instead. Never delete or
weaken a failing test to make CI green.
