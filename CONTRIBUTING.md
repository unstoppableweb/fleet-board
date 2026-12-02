# Contributing to fleet-board

Thank you for your interest. fleet-board is experimental early software
(see the [README](README.md)), so interfaces still change. For a large
change, open an issue first and describe the plan, so we can agree on the
design before you write the code.

Report security problems privately: see [SECURITY.md](SECURITY.md).

## Build

You need:

- Rust through [rustup](https://rustup.rs) (the repository pins the
  toolchain);
- a C toolchain, because the SQLite library is compiled from source (on
  macOS, the Xcode command line tools; on Debian or Ubuntu,
  `build-essential`, `cmake` and `pkg-config`);
- Node.js 22.12+ (or 24+) with npm, for the web UI.

macOS and Linux are supported. For a full Ubuntu set-up, see
[`docs/ubuntu-dev-setup.md`](docs/ubuntu-dev-setup.md).

```bash
scripts/build-ui.sh        # the web UI: typecheck, unit tests, bundle budget
cargo build -p boardd -p board
```

## Test

Run the checks that CI runs before you open a pull request:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
scripts/build-ui.sh        # build the UI first: boardd embeds it
cargo build -p boardd      # tests in other crates and the e2e tests use this binary
cargo test --workspace
(cd e2e && npm ci && npx playwright install chromium && npx playwright test)
```

On Linux, use `npx playwright install --with-deps chromium` once to also
install the browser's system libraries (it needs administrator access).

- Tests use a temporary `$BOARD_HOME`. Never point a test at your real data
  root (`~/.fleet-board`).
- The browser tests run headless only.
- [`docs/agents/rust.md`](docs/agents/rust.md) and
  [`docs/agents/web.md`](docs/agents/web.md) have the details.

## Pull requests

- Read [`AGENTS.md`](AGENTS.md) first. Its rules apply to humans and coding
  agents alike. The design contract is
  [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md): a change that contradicts
  it updates it in the same pull request. UI changes follow
  [`DESIGN.md`](DESIGN.md).
- Keep each pull request to one change. Say what it changes and why, and
  how you tested it (the commands and their results).
- Prove each change with a test that fails before the change and passes
  after it. Commit the test only when it guards a critical contract (the
  wire protocol, the store and its migrations, concurrency and race guards,
  security boundaries, or an end-to-end smoke path); see "Test policy" in
  `AGENTS.md`.
- Wire changes are additive, and schema changes are new migrations (never
  edit a shipped migration).
- A change to a CLI command or flag updates
  [`skills/board-cli`](skills/board-cli/SKILL.md) in the same pull request.
- Commit messages have a subject of at most 83 characters and a body that
  says why, with no attribution lines.
- Never put agent tokens, webhook secrets or message text in code, logs,
  fixtures or test output.

By contributing, you agree that your contribution is licensed under the
[MIT License](LICENSE) of this project.
