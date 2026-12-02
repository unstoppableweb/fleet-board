# Ubuntu development setup

fleet-board is a Rust 2024 workspace with 12 crates, a `boardd` daemon, a
`board` CLI, and a SolidJS/TypeScript web UI built with Vite. The daemon owns
an embedded SQLite database and serves HTTP and server-sent events over a
Unix socket and loopback TCP. Vitest tests the web code; Playwright tests it
against a real daemon in headless Chromium.

Audited at commit `77ec0ff7cea701e41c0965d3445015bdbfb76d71`, 2026-11-13.

Sources: `README.md:317`, `docs/ARCHITECTURE.md:36`,
`docs/ARCHITECTURE.md:71`, `crates/board-ui/web/package.json:10`,
`e2e/playwright.config.ts:5`.

The audit used file reads, version probes, dpkg and apt-cache queries, and
read-only vendor downloads inspected in memory. It installed nothing and ran
no build or test. The commands below are instructions for a subsequent setup.
Installed versions later in this document describe the audited environment,
not additional version pins.

## Quick start on Ubuntu

Run from the repository root on Ubuntu 26.04 x86_64. The apt package names
below were checked against the local Ubuntu 26.04 package index. A fresh
machine needs administrator access for apt; the audited environment already
has all packages in this first command.

```bash
sudo apt-get update
sudo apt-get install -y \
  git curl ca-certificates build-essential cmake pkg-config \
  bash dash perl-base procps netcat-openbsd coreutils findutils \
  sed grep gzip tar xz-utils

# Install rustup and the repository's exact toolchain if absent.
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | \
  sh -s -- -y --profile minimal --default-toolchain 1.99.0
. "$HOME/.cargo/env"
rustup component add --toolchain 1.99.0 rustfmt clippy

# Node 24.22.1 already meets the requirements on the audited environment.
node --version
npm --version
# On a host with mise that still needs Node, run these two commands:
# mise install node@24.22.1
# eval "$(mise env node@24.22.1)"

# Installs UI packages, typechecks, runs unit tests, builds, checks size.
scripts/build-ui.sh

# Build AFTER the UI so boardd embeds the real application.
cargo build --locked -j 8 -p boardd -p board

# Repository Rust checks, sequentially, using the same target directory.
cargo fmt --all --check
cargo clippy --locked -j 8 --workspace --all-targets -- -D warnings
cargo test --locked -j 8 --workspace

# Separate npm project. The Playwright command installs OS dependencies
# and its managed browser binaries; it may request sudo for apt.
(
  cd e2e
  npm ci
  npx playwright install --with-deps chromium
  npx playwright test
)
```

Rustup is the repository's documented Rust installer. Node can come from
mise or an official Node distribution; mise itself is not a repo requirement.
There is no npm version pin. Use an npm release supporting lockfile format 3;
the audited npm 11.19.1 is compatible with that format. Do not replace these
two npm projects with a root-level install or a pnpm workspace.

Sources: `README.md:65`, `scripts/build-ui.sh:9`,
`docs/agents/rust.md:19`, `docs/agents/rust.md:28`,
`.github/workflows/ci.yml:100`, `.github/workflows/ci.yml:107`,
`.github/workflows/ci.yml:108`.

To run the daemon locally without using a real board data root:

```bash
./target/debug/boardd \
  --home "$(mktemp -d /tmp/fleet-board-dev.XXXXXX)" \
  --http-addr 127.0.0.1:0 --exit-with-pid "$$"
```

This runs in the foreground. Stop it with Ctrl-C. Its discovery file records
the chosen socket and HTTP address. The CLI can use the same data directory
with `--home`. Do not aim experiments at a personal board data root. Do not
open browser windows or run headed Playwright in this repository.

Sources: `crates/boardd/src/main.rs:22`, `crates/boardd/src/main.rs:68`,
`docs/agents/rust.md:45`, `docs/agents/web.md:8`.

## Runtimes, package managers and exact versions

| Component | Required version or policy | Audit probe | Source |
|---|---|---|---|
| OS | Linux with Unix sockets, permissions and signals; this guide targets Ubuntu 26.04 x86_64 | Ubuntu 26.04.1 LTS, Linux 7.0.0-43-generic, x86_64, glibc 2.43 | `README.md:58`; `crates/boardd/src/main.rs:4`; `crates/boardd/src/main.rs:192` |
| Rust, rustc and Cargo | Exact toolchain **1.99.0**; minimum declared Rust **1.99**, edition **2024** | `rustup`, `rustc`, `cargo` absent from PATH | `rust-toolchain.toml:1`; `Cargo.toml:5`; `.github/workflows/ci.yml:63` |
| rustfmt and Clippy | Components of Rust **1.99.0** | Unavailable with Rust absent | `rust-toolchain.toml:3` |
| Node.js | For the full UI pipeline, **22.12+ within 22.x, 24.x, or 26+**; Node 23/25 do not satisfy locked Vitest's engine range | **24.22.1**, meets requirements | `crates/board-ui/web/package.json:7`; `crates/board-ui/web/package-lock.json:2057`; `crates/board-ui/web/package-lock.json:2188` |
| Node in CI | CI selects major **22**, not an exact patch | Installed 24.x differs from CI's major but is supported | `.github/workflows/ci.yml:93` |
| npm / npx | npm, no exact pin or `packageManager` field; both lockfiles use format **3** | npm **11.19.1** | `scripts/build-ui.sh:10`; `crates/board-ui/web/package-lock.json:4`; `e2e/package-lock.json:3` |
| pnpm / Corepack | Not used by repository scripts or CI | pnpm **12.11.2**, Corepack present; not needed | `scripts/build-ui.sh:10`; `.github/workflows/ci.yml:95` |
| Python | Not required for ordinary builds | Python **3.14.4** on PATH | [Web UI icon guidance](agents/web.md#bundle-budget) |
| uv / uvx | Not used; no Python dependency manifest | uv **0.13.7**, both commands present; not needed | Repository manifest inventory |

The root UI `engines.node` says only `>=22`. The locked tools narrow that:
Vite requires `^20.19.0 || >=22.12.0`, while Vitest requires
`^22.12.0 || ^24.0.0 || >=26.0.0`. Use the intersection, not the root
declaration alone. The README's Node 22.12+ or 24+ wording also needs this
Vitest qualification. Sources: `README.md:69`,
`crates/board-ui/web/package-lock.json:2057`,
`crates/board-ui/web/package-lock.json:2188`.

### Repository-local JavaScript tools

Install these through `npm ci` in their own directories, with development
dependencies and platform optional dependencies enabled. No global TypeScript,
Vite, Vitest or Playwright install is needed.

| Project | Exact versions | Source |
|---|---|---|
| `crates/board-ui/web` | SolidJS **1.9.18**, TypeScript **7.0.2**, Vite **8.3.6**, vite-plugin-solid **2.11.15**, Vitest **5.1.0** | `crates/board-ui/web/package.json:15` |
| UI native npm binaries | Rolldown Linux x64 GNU binding **1.2.16**, Lightning CSS Linux x64 GNU **1.33.0**, TypeScript Linux x64 **7.0.2** | `crates/board-ui/web/package-lock.json:532`; `crates/board-ui/web/package-lock.json:1592`; `crates/board-ui/web/package-lock.json:904` |
| `e2e` | `@playwright/test`, `playwright`, `playwright-core` all **1.65.0** | `e2e/package-lock.json:13`; `e2e/package-lock.json:29`; `e2e/package-lock.json:45` |

The native npm binaries are downloaded platform packages. The lockfile does
not establish a node-gyp build requirement on Linux. Its install-script
entry for `fsevents` is an optional macOS package. Do not omit optional
dependencies, since npm also labels the required platform binaries optional.

## Ubuntu system packages

### Build and test tools

| Ubuntu package | Purpose | Audit state | Repo evidence |
|---|---|---|---|
| `build-essential` | C/C++ compilers, make, libc development files and linker toolchain for native Cargo dependencies | Installed **12.12ubuntu2.26.04.2**; GCC/G++ toolchain **15.2**, binutils **2.46** | `Cargo.lock:104`; `Cargo.lock:1211`; `Cargo.lock:1574` |
| `cmake` | Available native build path for AWS-LC | Installed **4.2.3** | `Cargo.lock:104`; `Cargo.lock:512` |
| `pkg-config` | Native-library discovery in Cargo build dependencies | Installed **2.5.1** | `Cargo.lock:104`; `Cargo.lock:1211` |
| `git` | Clone and ordinary contribution workflow | Installed **2.53.0** | `README.md:74` |
| `curl`, `ca-certificates` | Toolchain downloads and TLS trust; native certificate store for remote HTTPS delivery | Installed, curl **8.18.0** | `README.md:67`; `Cargo.lock:1654`; `Cargo.lock:1676` |
| `bash` | All four repository shell scripts | Installed **5.3.9** | `scripts/build-ui.sh:1`; `scripts/check-ui-budget.sh:1` |
| `dash` | Ubuntu's `/bin/sh`, used by delivery test fixtures | Installed | `crates/board-daemon/src/delivery/tests.rs:118` |
| `perl-base` | `perl -0ne` parses the bundle entry points | Installed, Perl **5.40.1** | `scripts/check-ui-budget.sh:36` |
| `coreutils`, `findutils`, `sed`, `grep`, `gzip` | Script utilities, gzip size checks, process fixtures | Installed; required hardcoded executables checked | `scripts/check-ui-budget.sh:29`; `scripts/check-ui-budget.sh:44`; `scripts/check-ui-budget.sh:78`; `crates/board-daemon/src/delivery/tests.rs:164` |
| `procps` | External `ps` and `kill`, including daemon and process-group tests | Installed **4.0.4**; `/bin/ps`, `/bin/kill` executable | `crates/board-daemon/src/delivery/tests.rs:153`; `crates/board-client/src/lib.rs:1263`; `crates/boardd/tests/lifecycle.rs:208` |
| `netcat-openbsd` | Supplies **`/usr/bin/nc`**, used to synchronize delivery process tests | Installed **1.234-1**; exact executable exists | `crates/board-daemon/src/delivery/tests.rs:121`; `crates/board-daemon/src/delivery/tests.rs:188` |
| `tar`, `xz-utils` | Rust/Node installer archive support | Installed | Installer support; not a runtime dependency |

These system tools have no repository-specific version pin. Their installed
versions were probed, but compilation was not attempted.

### Native Rust libraries

SQLite is bundled by `rusqlite`; do not install a database server or require
`libsqlite3-dev`. The lockfile records `rusqlite` **0.41.1** and
`libsqlite3-sys` **0.39.1**. The system `sqlite3` **3.46.1** executable is
installed and can help debugging, but is not the SQLite engine linked by the
daemon. Migrations are embedded and applied on open, with no global migration
CLI. Sources: `Cargo.toml:49`, `Cargo.lock:1211`, `Cargo.lock:1596`,
`docs/ARCHITECTURE.md:1647`.

HTTPS uses reqwest with Rustls and default features disabled. The lockfile
contains AWS-LC native build dependencies and `ring`, so this is not a
Rust-only compilation. The build prerequisites above cover the compiler,
CMake and discovery tools. It contains no `openssl-sys` or bindgen dependency.
Neither `libssl-dev` nor `libsqlite3-dev` is installed; neither is a gap for
the audited configuration. Clang **21.1.8** is available but is not a separate
repo requirement. `libsecret-1-dev` is also installed but not required by
fleet-board. Sources: `Cargo.toml:49`, `Cargo.toml:53`, `Cargo.lock:94`,
`Cargo.lock:104`, `Cargo.lock:1574`, `Cargo.lock:1640`.

No Go, Java/JDK, Bun, Deno, Ruby, Lean, Tectonic, global FFmpeg, Prisma,
Electron, or Python virtual environment is required by the audited workflow.
The JNI and Apple/Windows dependencies in the Cargo lockfile include other
target platforms; their presence does not require those SDKs on Ubuntu.
Sources: workspace and npm manifests; `Cargo.lock:1676`.

### Playwright browser and Ubuntu 26.04 dependencies

`e2e/playwright.config.ts:16` uses Desktop Chrome settings with
`headless: true`, no `channel` and no executable override. Playwright therefore
needs its managed Chromium, not the installed Google Chrome.

| Download | Version required by Playwright 1.65.0 | Audit state |
|---|---|---|
| Chromium / Chrome for Testing | **158.0.8127.18**, revision **1254** | Default Playwright cache absent |
| Chromium headless shell | **158.0.8127.18**, revision **1254** | Default Playwright cache absent |
| Playwright FFmpeg helper | Revision **1013**, dependency of the Chromium install | Default Playwright cache absent |
| System Google Chrome | Not selected by repo config | Installed **157.0.8103.78**; differs from managed browser version |

The exact browser revisions and native package list were read from
`browsers.json` and the `ubuntu26.04-x64` dependency table in `lib/coreBundle.js`
inside the official [playwright-core 1.65.0 archive](https://registry.npmjs.org/playwright-core/-/playwright-core-1.65.0.tgz).
The archive's SHA-512 matched `e2e/package-lock.json:48`. It was inspected in
memory without extracting or executing it. Its host detection explicitly
recognizes Ubuntu 26.04. These details are tied to the locked release, not an
assumption based on an older Ubuntu support matrix.

All Chromium shared libraries from that dependency table are installed:

```text
libasound2t64 libatk-bridge2.0-0t64 libatk1.0-0t64 libatspi2.0-0t64
libcairo2 libcups2t64 libdbus-1-3 libdrm2 libgbm1 libglib2.0-0t64
libnspr4 libnss3 libpango-1.0-0 libx11-6 libxcb1 libxcomposite1
libxdamage1 libxext6 libxfixes3 libxkbcommon0 libxrandr2
```

The dependency installer's common tools and fonts have these states:

| Packages | Audit state | Necessity |
|---|---|---|
| `xvfb`, `fonts-noto-color-emoji`, `libfontconfig1`, `libfreetype6`, `fonts-liberation` | Installed | Included by Playwright's dependency installer; Xvfb is not needed to display an explicitly headless test |
| `fonts-unifont`, `xfonts-cyrillic`, `xfonts-scalable`, `fonts-ipafont-gothic`, `fonts-wqy-zenhei`, `fonts-tlwg-loma-otf`, `fonts-freefont-ttf` | **Absent**, apt candidates available | Install for the complete Playwright/CI dependency set and multilingual font coverage; not established as blockers for the current English smoke paths |

For manual provisioning instead of Playwright's `--with-deps`, the full
Ubuntu 26.04 Chromium dependency set is:

```bash
sudo apt-get install -y \
  libasound2t64 libatk-bridge2.0-0t64 libatk1.0-0t64 libatspi2.0-0t64 \
  libcairo2 libcups2t64 libdbus-1-3 libdrm2 libgbm1 libglib2.0-0t64 \
  libnspr4 libnss3 libpango-1.0-0 libx11-6 libxcb1 libxcomposite1 \
  libxdamage1 libxext6 libxfixes3 libxkbcommon0 libxrandr2 \
  xvfb fonts-noto-color-emoji fonts-unifont libfontconfig1 libfreetype6 \
  xfonts-cyrillic xfonts-scalable fonts-liberation fonts-ipafont-gothic \
  fonts-wqy-zenhei fonts-tlwg-loma-otf fonts-freefont-ttf
(cd e2e && npx playwright install chromium)
```

Run `npm ci` in `e2e` first. Prefer the quick-start `--with-deps` command to
keep the package list aligned with future Playwright upgrades. Do not install
Firefox or WebKit for the current configuration. No NVIDIA, CUDA, ROCm,
Android SDK or hardware-specific graphics SDK is required by this test setup.

## Services and infrastructure

| Service or infrastructure | Requirement |
|---|---|
| `boardd` | Required application daemon, built from this repo. Foreground process or automatically started by the CLI. No systemd service installation is required. |
| Filesystem | Writable private data root with Unix sockets, file locks and Unix permissions. SQLite database, credentials and attachment files live there. Use temporary roots for tests. |
| Local networking | Loopback TCP available. Normal default port is 4740; tests select an available port. No external reverse proxy is needed. |
| PostgreSQL / Redis / MySQL | Not used. PostgreSQL is a future backend design, not a present setup dependency. |
| Docker / Compose / Kubernetes | No Dockerfile, Compose or devcontainer configuration found. Not required for the checked-in workflow. |
| Cloud storage | Attachments use the local blob backend. No bucket or cloud credentials required. |
| Internet during bootstrap | Rust distribution and Cargo registries, npm registry, and Playwright browser downloads. Optional cargo-deny also needs advisory data. Running the local board does not require these services. |

Sources: `README.md:82`, `README.md:112`, `README.md:194`,
`docs/ARCHITECTURE.md:60`, `docs/ARCHITECTURE.md:78`,
`docs/ARCHITECTURE.md:1922`, `crates/boardd/src/main.rs:176`,
`e2e/global-setup.ts:89`.

## Global CLIs and optional integrations

| Tool | Version / install source | Audit state | When needed |
|---|---|---|---|
| `board`, `boardd` | Build from this checkout, workspace version **0.1.0** | Not on PATH; `target/debug` binaries absent | Core application. Global installation is optional. |
| `cargo-deny` | Exact **0.20.2**; `cargo install --locked --version 0.20.2 cargo-deny` | Absent | Optional locally; required to reproduce dependency-policy CI. |
| `fleet` | No numeric version pinned; vendor `unstoppableweb/fleet-rs`; prefer a release with send-options support described in fleet-rs #39 | Absent | Only fleet delivery. Tests use fake fleet executables, not an installed fleet. |
| Claude Code, Codex, Cursor | No versions pinned by this repo; obtain from each vendor | `claude` and `codex` commands present, compatibility not tested; Cursor not established | Only their optional harness hooks. No agent product subscription is needed for board development itself. |
| OpenCode | Optional **1.x** webhook format; **2.0 unsupported** in current repo documentation | Not required for audit | Only OpenCode webhook delivery. |
| `gh`, `jq`, `rg`, git-lfs | No required version pin | Commands present | Contribution/inspection conveniences, not application prerequisites. PR references do not call GitHub APIs. |

Sources: `Cargo.toml:5`, `.github/workflows/deny.yml:41`,
`docs/agents/rust.md:25`, `skills/board-cli/references/harnesses.md:130`,
`skills/board-cli/references/harnesses.md:142`,
`skills/board-cli/references/harnesses.md:168`,
`crates/board-daemon/src/delivery/tests.rs:393`, `README.md:194`.

After building the UI, optional user-level application installation is:

```bash
cargo install --locked -j 8 --path crates/boardd
cargo install --locked -j 8 --path crates/board
```

Keep both binaries discoverable together. The CLI searches the daemon
override, its own executable directory, then PATH. A source-built daemon
embeds the UI; Node/npm are not needed to run that compiled binary. Without
a UI build, Rust still compiles a daemon serving a placeholder page.
Sources: `README.md:74`, `README.md:85`, `docs/agents/web.md:89`,
`crates/board-ui/build.rs:17`.

## Accounts, credentials and environment variable names

No external account, API key or cloud credential is required to build, test
or run the board. A local board identity and token are created through
`board agent register`. Tests create their own identities. Tokens stay in
private credential files and must not be copied into this document or logs.
GitHub credentials are only needed for authenticated repository contribution,
not storing PR references. Optional AI harnesses need their own vendor access.
Sources: `README.md:128`, `README.md:194`, `README.md:300`,
`crates/board/src/main.rs:2398`, `e2e/global-setup.ts:104`.

The table lists names only. None is a required pre-existing credential for
the default development/test workflow.

| Names | Purpose / source |
|---|---|
| `BOARD_HOME` | Data-root override, CLI and daemon; `crates/board/src/args.rs:20`, `crates/boardd/src/main.rs:27` |
| `BOARD_AGENT`, `BOARD_AGENT_TOKEN` | Local identity selection or explicit bearer token; `crates/board/src/args.rs:23`, `crates/board/src/identity.rs:36` |
| `BOARD_SLUG`, `BOARD_IDEMPOTENCY_KEY` | Default board and retry key; `crates/board/src/args.rs:26` |
| `BOARD_REQUEST_TIMEOUT`, `BOARD_NOTICE` | CLI request timeout and inbox notice behavior; `crates/board/src/main.rs:453`, `crates/board/src/main.rs:215` |
| `BOARDD_BIN` | Built daemon override for CLI/tests; `README.md:85`, `e2e/global-setup.ts:83` |
| `BOARD_HTTP_ADDR`, `BOARD_PRESENCE_WINDOW`, `BOARD_ALLOW_REMOTE_HTTPS` | Daemon network, presence and outbound-webhook settings; `crates/boardd/src/main.rs:29` |
| `BOARD_ATTACHMENT_MAX_BYTES`, `BOARD_ATTACHMENT_QUOTA_BYTES`, `BOARD_ATTACHMENT_TOTAL_BYTES` | Attachment limits; `crates/boardd/src/main.rs:38` |
| `BOARD_FLEET_BIN`, `FLEET_HOME` | Optional fleet executable and session data; `crates/boardd/src/main.rs:62`, `crates/board-daemon/src/delivery/channels.rs:497` |
| `OPENCODE_SERVER_PASSWORD` | Optional OpenCode receiver authentication; `skills/board-cli/references/harnesses.md:132` |
| `BOARD_UI_DIST` | Override directory to embed at Rust build time; `crates/board-ui/build.rs:18` |
| `UI_BUDGET_KB`, `UI_TOTAL_BUDGET_KB` | Bundle budget overrides; `scripts/check-ui-budget.sh:13` |
| `UI_SHOTS_DIR`, `CI` | Screenshot mode and CI retries; `e2e/playwright.config.ts:3`, `e2e/playwright.config.ts:10` |
| `BOARD_E2E_HOME`, `KEEP_BOARD_HOME`, `BOARD_EXIT_WITH_PID` | Harness-created temporary root, retention option and test-daemon lifetime; `e2e/global-setup.ts:92`, `e2e/global-setup.ts:110`, `e2e/global-teardown.ts:88` |
| `CARGO_BUILD_JOBS`, `CARGO_TARGET_DIR` | Cargo scheduling/output; run Cargo sequentially with eight jobs and the worktree's shared target directory, never per-agent target directories; `docs/agents/rust.md:28` |
| `CARGO_TERM_COLOR`, `RUSTFLAGS`, `RUST_BACKTRACE`, `CARGO_PROFILE_DEV_DEBUG` | Optional CI diagnostics and warning/debug settings; `.github/workflows/ci.yml:27` |
| `HOME`, `PATH` | Standard process environment; `crates/boardd/src/main.rs:112`, `crates/boardd/src/main.rs:340` |
| `PLAYWRIGHT_BROWSERS_PATH` | Optional upstream browser-cache override, not configured by the repo; unset during audit |

`boardd --log` accepts tracing filter syntax. A comment mentions `RUST_LOG`,
but the daemon explicitly uses its CLI argument; do not assume it reads
that environment variable. Source: `crates/boardd/src/main.rs:65`.

Webhook signing secrets are named files under the selected board data root,
not a required collection of environment variables. Custom exec delivery
programs can request additional environment names in their channel config.
Sources: `skills/board-cli/references/harnesses.md:34`,
`skills/board-cli/references/harnesses.md:132`.

## Bootstrap, first tests and screenshots

The quick-start block runs the supported complete path. For individual work:

| Goal | Command from repo root | Prerequisite |
|---|---|---|
| Check Rust formatting | `cargo fmt --all --check` | rustfmt |
| Check Rust warnings | `cargo clippy --locked -j 8 --workspace --all-targets -- -D warnings` | Rust and native build tools |
| Full Rust suite | `cargo test --locked -j 8 --workspace` | Build daemon first for deterministic binary availability |
| Focused Rust integration suite | `cargo test --locked -j 8 -p board --test it` | `cargo build --locked -j 8 -p boardd` first |
| UI checks and bundle | `scripts/build-ui.sh` | Node/npm and shell tools; includes npm bootstrap |
| UI-only typecheck | `cd crates/board-ui/web && npm run typecheck` | UI npm dependencies installed |
| UI unit tests | `cd crates/board-ui/web && npm test` | UI npm dependencies; no browser or daemon |
| Browser smoke suite | `cd e2e && npx playwright test` | E2E npm dependencies, managed Chromium and newly built UI embedded in daemon |
| Screenshot suite | `scripts/ui-screenshots.sh "$PWD/target/ui-shots"` | Same as browser tests; output directory must be absolute |
| Dependency policy | `cargo deny --locked check` | cargo-deny 0.20.2; network for advisory data |

Sources: `docs/agents/rust.md:19`, `docs/agents/rust.md:39`,
`docs/agents/web.md:37`, `crates/board-ui/web/vite.config.ts:35`,
`scripts/ui-screenshots.sh:9`, `.github/workflows/deny.yml:44`.

Use one Cargo invocation at a time and eight build jobs even on machines
with many cores. Do not set a separate Cargo target directory for each task
or agent. Vitest is already capped at four workers; Playwright uses one.
The E2E setup makes a private temporary board root, chooses a loopback port,
creates local identities, and stops/removes its daemon state on teardown.
No manual service, seed database or credential setup is needed for it.
Sources: `docs/agents/rust.md:28`, `crates/board-ui/web/vite.config.ts:38`,
`e2e/playwright.config.ts:9`, `e2e/global-setup.ts:82`,
`e2e/global-teardown.ts:27`.

## Gaps observed during the audit

| Gap | Required action | Scope |
|---|---|---|
| Rust toolchain and components absent | Install rustup, Rust 1.99.0, rustfmt and Clippy | Required for all source development/build/test |
| Both `node_modules` directories absent | Run each project's npm bootstrap as shown above | Required for UI work and browser tests |
| UI `dist` and debug binaries absent | Build UI, then Rust binaries | Required to run the complete local application |
| Managed Chromium and headless shell absent | Install via locked Playwright 1.65.0 | Required for browser tests and screenshots |
| Seven font packages absent | Use Playwright's dependency installer or the exact apt list above | Full CI dependency parity and multilingual font coverage |
| cargo-deny absent | Install 0.20.2 if running dependency-policy checks locally | Optional local tooling |
| fleet absent | Obtain compatible fleet from its vendor if using fleet delivery | Optional integration |

No Node version mismatch was found for this installed Node release. System
Chrome's different version is not a blocker for development once the managed
browser is downloaded. `PLAYWRIGHT_BROWSERS_PATH` was unset and the default
browser cache was absent; no alternate shared browser installation was
assumed. All inspected Chromium shared-library packages were installed.

## Uncertainties and portability work

- No installation, compilation, unit test, browser launch or runtime smoke
  test was performed. Package presence is verified; working builds and
  browser launches remain for the installation agent to prove.
- The Rust 1.99.0 distribution manifest returned HTTP 200 during the audit.
  This establishes availability of the pinned manifest, not successful
  installation of every component or compilation with the installed C/C++
  toolchain. No toolchain pin was changed.
- To update the app icons, use the owner-supplied artwork and follow the
  [web UI icon guidance](agents/web.md#bundle-budget). Vite copies the
  committed images from `crates/board-ui/web/public`. Ordinary builds need
  no icon tool or Python package.
- CI runs on GitHub-hosted Linux only (`.github/workflows/ci.yml`). Ubuntu
  development needs no Mac.
- Native npm binaries must remain enabled. The audit inspected manifests,
  not their execution on this glibc version. No source compilation fallback
  or additional node-gyp dependency was demonstrated.
- Fleet has no numeric version floor in this repo. Its send-options behavior
  matters more than a guessed version; check the chosen vendor release
  against `skills/board-cli/references/harnesses.md:168`. OpenCode 2.0
  delivery is explicitly unsupported at `skills/board-cli/references/harnesses.md:138`.
- There is no root JS workspace, mise/tool-versions pin, Python environment,
  Go module, Gemfile, Docker/devcontainer configuration, Makefile, justfile,
  or environment template in the audited checkout.
  `CLAUDE.md:1` delegates to `AGENTS.md`. Planned MCP, PostgreSQL and cloud
  blob backends do not create present installation requirements.
  Sources: `docs/ARCHITECTURE.md:87`, `docs/ARCHITECTURE.md:2276`.

## Rechecking a different Ubuntu host

These probes do not install packages or launch the application:

```bash
cat /etc/os-release
uname -smr
command -v rustup rustc cargo node npm perl cmake pkg-config nc ps kill
node --version
npm --version
cmake --version
pkg-config --version
dpkg-query -W build-essential cmake pkg-config perl-base procps netcat-openbsd
apt-cache policy fonts-unifont xfonts-cyrillic xfonts-scalable \
  fonts-ipafont-gothic fonts-wqy-zenhei fonts-tlwg-loma-otf fonts-freefont-ttf
```

After Rust is deliberately installed, `rustup toolchain list` and
`rustup component list --toolchain 1.99.0 --installed` can confirm it. Avoid
using a first `cargo --version` as a supposedly read-only probe on an
unprepared rustup host: the repository pin can trigger a toolchain download.
