# Rust posture

This file is authoritative for this repository: every agent working here
reads it before running a verification step, and it takes precedence over
any default a skill would otherwise assume. Keep it short enough to read in
full.

## Detected facts

| Fact | Value | Source |
|---|---|---|
| Edition | 2024 | `[workspace.package].edition` |
| MSRV | 1.99 (toolchain pinned to 1.99.0) | `rust-version`, `rust-toolchain.toml`, `clippy.toml` |
| Async runtime | tokio (multi-thread) | `[workspace.dependencies]` |
| `no_std` | no; std is linked | crate roots |
| Unsafe policy | denied (`unsafe_code = "deny"`); no crate needs it today. A crate that ever does opts in with a crate-level `#![expect(unsafe_code, reason = "...")]`, and every block carries `// SAFETY:` | `[workspace.lints]` |
| License of our crates | MIT (maintainer decision, 2026-11-12); text in `LICENSE` | `[workspace.package].license`, `deny.toml` |

## Commands

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check            # if cargo-deny is installed; CI always runs it
```

Each worktree has one target directory, its own `target/`, shared by its
sub-agents and delegates. Never set a per-agent or per-task
`CARGO_TARGET_DIR` (no `target/agents/<name>`), and never run `cargo clean`.
Run cargo commands one at a time, with `CARGO_BUILD_JOBS=8`. Use
`cargo check` or `cargo clippy` between edits, and while iterating test only
what you touched: `cargo test -p <crate> --lib <filter>` or
`cargo test -p <crate> --test <name>`.

Never use `--all-features`: it turns on the test-only features
`board-store/conformance` and the `test-support` features of `board-http`,
`board-mcp`, `board-store-sqlite` and `board-ui`, which crates enable only
in their dev-dependencies (`board-mcp`'s through `board-http`'s). A
release or pilot build with it would hold
test hooks; `cargo install` builds no dev-dependencies, so the pilot binary
does not.

Binaries in other packages: Cargo sets `CARGO_BIN_EXE_<name>` only for a
package's own binaries. Tests that drive `boardd` from another package find
it through `$BOARDD_BIN`, else `$CARGO_TARGET_DIR/debug/boardd`, else next to
the test's own binary. `cargo test --workspace` builds it; for a single
package run `cargo build -p boardd` first.

**Test daemons must not outlive their test.** Every harness that starts or
autostarts `boardd` (the CLI and lifecycle tests, the Playwright global
setup) sets `BOARD_EXIT_WITH_PID` to its own pid, so the daemon stops when
the test process dies even if it is killed before its drop guard or
teardown runs. The CLI harness's drop guard (`Board` in
`crates/board/tests/it/cli.rs`) stops its daemon on success and on panic,
checks that the recorded pid has exited and kills it when it has not. It
signals a recorded pid only after `ps` shows it is a `boardd` whose command
line names that test's own `--home`: a pid can outlive its daemon and be
reused by another process, the live pilot daemon included. Never kill
daemons by name or from a process list (`pkill boardd`, `killall boardd`);
match the test's home.
`boardd` also exits by itself, within about two seconds, once its `--home`
directory is gone, so a test whose temporary home is removed cannot leave
its daemon behind either. Scratch tests and shell experiments do the same: in Rust,
set `BOARD_EXIT_WITH_PID` to `std::process::id()` on the command; in a
script, `export BOARD_EXIT_WITH_PID=$$` and add
`trap 'board daemon stop' EXIT` (with the script's `BOARD_HOME`). Never
point a test at `~/.fleet-board`.

### Test binaries

Every test binary is built, linked and scanned on every run, so the
workspace keeps as few as it can (`cargo test --workspace --no-run` lists
them). Each crate has at most one integration binary
(`tests/it/main.rs` with a module per area, or the existing
`board-http/tests/http.rs` and `boardd/tests/lifecycle.rs`), and a library
or binary target links a unit-test binary only when it has unit tests:

| Target | Test binary |
|---|---|
| `board-core`, `board-protocol`, `board-client`, `board-daemon`, `board-blob`, `board-mcp` libs | unit tests next to the code |
| `board` (CLI) binary | unit tests next to the code, plus `tests/it` |
| `board-blob`, `board-daemon`, `board-store-sqlite` | `tests/it` |
| `board-http` | `tests/http.rs`, which also holds `board-ui`'s asset-table tests |
| `boardd` | `tests/lifecycle.rs` |
| `board-store-postgres` | `tests/it`, built only with its `pg-tests` feature. It needs a disposable PostgreSQL server, so `cargo test --workspace` does not build it. |
| `boardd` bin; `board-store`, `board-http`, `board-store-sqlite`, `board-ui` libs | none: `test = false` in their `Cargo.toml` |

Run the `board-store-postgres` binary only against a disposable local
PostgreSQL 17 server. Use a Unix socket or a loopback address. The test
refuses other hosts and connects without TLS. The TLS cases of `tests/it/connect.rs`
need a second server with TLS on a loopback address:
`BOARD_TEST_POSTGRES_TLS_URL` is its URL, `BOARD_TEST_POSTGRES_CA_FILE` the CA file
that signed its certificate (for `127.0.0.1` and `localhost`), and
`BOARD_TEST_POSTGRES_WRONG_CA_FILE` a CA file that did not. They skip with a
notice when none is set and `CI` is unset. They fail when `CI` is set and any is
missing. Connect as a database superuser
in `BOARD_TEST_POSTGRES_URL` so the fixture can create and remove schemas
and login roles. Do not install statement auditing extensions on this
server. The fixture generates passwords on the server and reads them in memory.

Both `trust` and `scram-sha-256` authentication work. If the server uses
password authentication, supply the superuser password through the
connection variable. The fixture generates separate passwords for the
migrator and runtime roles. Both roles connect to the database that the
superuser connection opened, even if the connection omits `dbname`.

`BOARD_TEST_POSTGRES_URL=<connection> cargo test --locked -p board-store-postgres --features pg-tests --test it`.
The `postgres` CI job runs it against a service container.

The live `boardd migrate` case of `boardd/tests/lifecycle.rs` is `#[ignore]`d,
the `rust` job (no server) skips it. Run it with the same variable:
`BOARD_TEST_POSTGRES_URL=<connection> cargo test --locked -p boardd --test lifecycle -- --ignored boardd_migrate`
(build `boardd` first). The `postgres` CI job runs it.

The `postgres` CI job also runs the ignored
`start_reports_an_untrusted_postgres_certificate` case in
`crates/boardd/tests/lifecycle.rs`. The case checks that boardd reports an
untrusted server certificate. It uses `BOARD_TEST_POSTGRES_TLS_URL` for
the server URL and `BOARD_TEST_POSTGRES_WRONG_CA_FILE` for a CA file that
did not sign the server certificate.

No crate has a doc example, so every library sets `doctest = false`; a crate
that gains one removes that line.

**Adding a test without a new binary.** Put it in the crate's existing
integration binary: a case in an existing module, or a new module declared
in `tests/it/main.rs`. Never add a top-level file under `tests/`, and never
remove `test = false` to add a unit test to one of the crates above. When the
test needs a crate-private item, expose the minimum through the crate's
`#[doc(hidden)] pub mod test_support` (`board-http`, `board-store-sqlite` and
`board-ui` have one) and use it from the integration binary. Each crate
builds its module only with its `test-support` feature. Only
dev-dependencies enable it (the crate's own, and those of the crates whose
tests use the hooks; also `--all-features`, which release and pilot builds
never use), so no test hook is in a release `boardd`. A hook that production
code calls (a probe slot) has an empty type without the feature, so its
call compiles away. CI checks that build with `cargo clippy -p boardd
--bins`. A crate with unit tests already (the first rows) keeps them next
to the code.

## Posture

- **Errors**: `thiserror` enums in library crates; `anyhow` only in the
  binaries (`boardd`, `board`) and in tests. Error types never expose a
  dependency's error type across a crate boundary that promises neutrality
  (the `Store` trait returns `StoreError`, never `rusqlite::Error`).
- **No `unwrap`/`expect` outside tests** (denied by lint). `#[test]`
  functions and `#[cfg(test)]` modules may use them (`clippy.toml`); helper
  functions in an integration-test file are not `#[test]` code, so a file
  whose helpers use them opts in with a file-level
  `#![expect(clippy::unwrap_used, ..., reason = "...")]` (only when needed:
  an unfulfilled expectation is itself a warning).
- **No `println!` in libraries** (`print_stdout` warns); the CLI opts out
  locally where stdout is the product.
- **Logging**: `tracing` with structured fields (`board`, `item`, `seq`,
  `method`, `actor`, `elapsed_ms`), never interpolated strings. Never log a
  token, a webhook secret or signature, a cookie or an `Authorization`
  header, at any level; never log message bodies, and never log full
  descriptions or comments at info level.
- **Async**: never block a tokio worker (SQLite runs on the store's writer
  thread and on `spawn_blocking` readers); never hold a lock across
  `.await`; every channel is bounded unless a comment says why it cannot be.
- **Performance**: no O(n) scans over a board's items or an item's
  subscribers on a per-event path; every list is keyset-paginated with a limit; avoid
  per-event allocation you can avoid on hot paths.
- **Public surface**: none. Every crate is `publish = false` and internal to
  this workspace; `unreachable_pub` still applies, so `pub` means "used by
  another crate".
- **Testing**: `AGENTS.md` "Test policy" decides what is committed, and it
  overrides the `rust-testing` skill wherever they differ: committed tests
  only for the critical components it names, scratch red-green tests
  (`crates/<crate>/tests/scratch/main.rs`, ignored by git) for everything else.
  When a committed test is warranted: property tests (`proptest`) for pure
  algorithms whose results are persisted or on the wire (ranks, refs,
  parsing); golden snapshots (`insta`) for the wire; the store conformance
  suite for storage semantics; end-to-end tests drive real binaries in a
  temporary `$BOARD_HOME`. Each crate has at most one integration test
  binary; add a module or a case to it, never a new top-level file under
  `tests/` ("Test binaries" above).
- **Tooling**: `cargo deny` in CI. `cargo hack`, `cargo udeps` and `miri`
  are not used.
