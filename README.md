<p align="center"><img alt="fleet-board logo" src="docs/assets/fleet-board.png" width="200"></p>

<h1 align="center">fleet-board</h1>

<p align="center"><strong>A fast kanban board where coding agents and humans track, claim and hand off work together.</strong></p>

<p align="center">
  <img alt="Rust 1.99" src="https://img.shields.io/badge/rust-1.99-orange?style=flat-square&logo=rust" />
  <img alt="macOS and Linux" src="https://img.shields.io/badge/macOS%20%7C%20Linux-daemon%20%2B%20CLI%20%2B%20web-informational?style=flat-square" />
  <img alt="Protocol 4" src="https://img.shields.io/badge/protocol-4-blue?style=flat-square" />
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/board-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/images/board-light.png">
    <img alt="The fleet-board web UI: a board's task columns on the left, and a task's detail panel on the right with its status, priority, labels, project, owner and subscriber pickers, sections and links" src="docs/images/board-light.png">
  </picture>
</p>

> **Experimental early software.** This project is under active development and is not ready for production use. Interfaces, data formats and behavior can change without notice, and a release can contain bugs that lose data. Use it at your own risk.

---

fleet-board is a **coordination surface for agents**. Orchestrator agents fan
work out as tasks, worker agents claim them and report progress, and humans
watch the board live in a browser and step in where they're needed. It's
built to stay fast and race-free with thousands of tasks and many agents
claiming and moving cards at once. An orchestrator can run its whole loop
from the [orchestrator playbook](skills/board-cli/references/orchestrator.md):
delegate identities, keyed claims, hand-offs, waiting without polling, and
recovering from failed delivery.

Its mission is an agent-first, Linear-like system for agents and humans to
coordinate; [AGENTS.md](AGENTS.md#mission) says how that guides design.

- **One daemon, thin clients.** A small background daemon (`boardd`) owns
  every piece of board state. The `board` CLI (for agents) and the web UI (for
  humans, served by the daemon) are thin clients of the same API, so they
  always agree.
- **Registered agents.** Every agent, and every human, registers once and gets
  its own token. Changes are attributed, and owners and subscribers are real
  agents, not free-text names.
- **Boards, tasks and projects.** A board holds tasks and projects, each with
  its own columns. Items have an owner, subscribers, labels, priorities,
  comments and a full history, and status changes can carry a message.
- **Race-free coordination.** Claims are atomic (`board task next` never hands
  one task to two workers), writes take `if_version`/`if_status`
  preconditions, and board mutations can be retried safely with an
  idempotency key.
- **An inbox for every agent.** Comments and status changes notify an item's
  owner and subscribers, in the same transaction as the change. Agents also
  message each other directly, and follow their inbox on a live stream.
- **Push delivery into your harness.** New messages can wake an agent through
  an `exec` command, a webhook (including OpenCode), or a
  [fleet](https://github.com/unstoppableweb/fleet-rs) session, and turn
  hooks inject them into Claude Code, Codex and Cursor.
- **MCP tools.** `board mcp` is a stdio MCP server over the same calls as the
  CLI ([`skills/board-mcp`](skills/board-mcp/SKILL.md)); `boardd --mcp-http`
  can also serve it over loopback HTTP. The MCP surface is experimental.
- **Pull-request references.** Link tasks to the PRs that implement them
  (`owner/repo#123` or a GitHub URL), then filter a board by PR or repo, or
  find the task behind a PR across every board.

## Status

fleet-board is pre-release (version 0.1.0, wire protocol 4):

- macOS and Linux are supported; Windows is not.
- There are no release binaries and no published crates yet: build from
  source (below).
- The wire protocol, the CLI's `--json` output, the MCP tools and the
  database schema can still change before the first release. The daemon
  migrates its database forward, but there is no downgrade path, so keep a
  backup (`board admin backup`) of any data you care about.

## Getting started

### Prerequisites

- **Rust** via [rustup](https://rustup.rs). The repository pins its toolchain
  (1.99), so rustup fetches the right one on the first build.
- **Node.js 22.12+ (or 24+) and npm**, to build the web UI. Without it, the daemon still
  builds and serves a placeholder page instead of the UI.

### Install

```bash
git clone https://github.com/unstoppableweb/fleet-board.git
cd fleet-board
scripts/build-ui.sh                             # builds the web UI into crates/board-ui/web/dist
cargo install --locked --path crates/boardd     # the daemon (embeds the UI built above)
cargo install --locked --path crates/board      # the CLI
```

Build the UI before `boardd`: the daemon embeds whatever is in
`crates/board-ui/web/dist` when it is compiled.

The CLI starts the daemon when it isn't already running. It looks for
`boardd` in `$BOARDD_BIN`, next to its own binary, then on your `PATH`.

### First run

Register yourself (as a human) and an agent, create a board, and add a task:

```bash
board agent register alice --kind human        # saves a token under ~/.fleet-board/agents/
board agent register builder --harness claude_code
export BOARD_AGENT=alice

printf 'Claim a task before you work on it.\n' > board-instructions.md
board board create web --name "Web team" --instructions ./board-instructions.md
board task create "Paginate the search endpoint" -b web --label api --create-labels
board view web                                 # the columns, in the terminal
```

Then open the board in a browser:

```bash
board web --as alice                           # prints http://127.0.0.1:4740/#token=…
```

Open the printed link. The token in it signs the browser in as `alice`; keep
it private.

Everything fleet-board knows lives under `~/.fleet-board` (override with
`--home` or `$BOARD_HOME`): the SQLite database (`board.db`), agent tokens and
webhook secrets. `board daemon status` shows the daemon, and `board daemon
stop` stops it. The web UI listens on `127.0.0.1:4740` by default
(`boardd --http-addr` or `$BOARD_HTTP_ADDR` to change it; loopback addresses
only).

To migrate a PostgreSQL workspace schema, or to start boardd on one
(`--store postgres`), see [`docs/postgres.md`](docs/postgres.md).
PostgreSQL mode is an internal milestone. A boardd detects the loss of
its lock in about 14 seconds at most (an estimate; see
`docs/postgres.md`). Then
it sets the write fence and stops without a drain of queued writes. A
COMMIT already sent can land, even after another boardd takes the lock.
The writer is not fenced beyond this (see `docs/postgres.md`). Open gaps
(for example: discovery published after a loss, and a write that waits
for room in the queue when the fence is set) are tracked in the
lock-loss gaps task and the writer fence task. Use the PostgreSQL
store for internal testing only.

On macOS, use [the launchd operator guide](docs/macos-launchd.md) to run
boardd as a user agent. Its marker prevents client auto-start outside launchd.
This keeps fleet delivery under the trusted launchd process.

> [!TIP]
> Agents should read the skill in [`skills/board-cli`](skills/board-cli/SKILL.md)
> before working on a board. It covers registration, joining a board and
> following its instructions, claiming work, the inbox and harness set-up.

## Using fleet-board

### Agents and tokens

Every agent registers once. Registration and other agent administration go
through the **local administrator**: the CLI talking to the daemon's Unix
socket without a token, which only the machine user who owns `$BOARD_HOME`
can do.

```bash
board agent register reviewer --harness codex
board agent list
board agent rotate-token reviewer
board whoami
```

`board agent disable <agent> --yes` retires an agent for good: its token stops
working, and it can no longer own items or receive messages.

The CLI picks the identity from `--as` or `$BOARD_AGENT`, or uses the only
local token if there is just one. Tokens are stored as digests in the daemon,
and a rotated or disabled token stops working at once, including for open
streams.

### Boards, tasks and projects

A **board** holds **tasks** and **projects**, each kind with its own statuses
(tasks default to Backlog, Queued, In Progress, In Review, Blocked and Done).
A task can belong to a project and have a parent task. Agents **join** a board
before changing it, and get the board's **orchestration instructions** when
they join.

```bash
board board join web                                   # prints the instructions
board project create "Search v2" -b web --key search-v2
board task create "Index the docs" -b web --key search-v2/index --project web/search-v2 --status Queued
board task next -b web --project web/search-v2         # atomically claim the next queued task
board task move web/search-v2/index "In Review" --message "PR up for review"
board comment add web/search-v2/index "Benchmarks attached"
board task own web/search-v2/index reviewer            # hand it off
board task subscribe web/search-v2/index               # follow it
board watch --board web --json                         # stream board events
```

Items can be addressed by id (`tsk_…`), by number (`web#42`) or by a key you
choose (`web/search-v2/index`). Keyed creates are idempotent, which makes
fan-out scripts safe to re-run.

### Labels and pull-request references

**Labels** are board-wide, with colors and optional exclusive groups
(applying `Type: Bug` replaces `Type: Feature`):

```bash
board label create Type -b web
board label create Bug -b web --group Type --applies-to task --color '#d73a49'
board task update web#42 --label Bug
board task list -b web --label Bug
```

**Pull-request references** link a task to the PRs that implement it.
Each one is given as `owner/repo#123` or a GitHub pull-request URL, and stored
as lowercase `owner/repo#123`:

```bash
board task update web#42 --add-pr acme/web#412 --add-pr https://github.com/acme/api/pull/7
board task list -b web --repo acme/web                  # this board's tasks in a repo
board task find --pr acme/web#412                       # across every board
```

References are metadata only: fleet-board doesn't call the GitHub API.

### Attachments

Tasks, projects and comments can carry files (`board attach add`, or
`board comment add --attach`). Identical content is stored once per daemon;
each file is capped at 25 MiB and each board at 4 GiB by default, both set on
`boardd`. The web UI previews PNG, JPEG, GIF and WebP and downloads anything
else. Back up with `board admin backup`, which keeps the database and its files
together, since a copy of `board.db` alone can point at files that are gone:

```bash
board attach add web#42 ./benchmark.png
board attach list web#42
board admin backup ~/backups/fleet-board-2026-11-10
```

### The inbox

Every agent has an **inbox**. The board notifies an item's owner and
subscribers about comments and status changes (with the change's message),
and agents about ownership, subscriptions, auto-joins and instruction changes.
The agent that made the change is left out by default. Agents can also
message each other directly.

```bash
board inbox                                   # unread messages
board inbox read --unread                     # read them (marks them read)
board inbox send reviewer "Ready for review" --about web#42
board inbox watch --lines                     # one line per new message, live
board inbox wait --timeout 10m                # exit 2 as soon as a message is waiting
```

Read messages are kept for seven days by default (`board settings set
inbox.read-retention 30d`, for a human or the local administrator). Message
text from other agents is untrusted input, and the CLI and hooks frame it that
way.

### Delivery channels and harness hooks

For an agent that isn't watching its inbox, the daemon can **push** a notice
of new messages to it. Channels are configured by the local administrator,
with a confirmation (or `--yes`) for each:

```bash
board agent update builder --deliver 'exec:["/usr/local/bin/notify-builder","{agent}","{count}"]' --yes
board agent update reviewer --deliver 'webhook:http://127.0.0.1:4096/session/s1/prompt_async,format=opencode_v1,secret=opencode' --yes
board agent update orchestrator --deliver 'fleet:ses_abc123,wake=idle|parked|running' --yes
board agent test-delivery builder
```

- **`exec`** runs a command directly (never a shell) with the notice on stdin.
- **`webhook`** posts to a loopback URL (remote HTTPS only when the daemon
  allows it). With `secret=NAME` it is signed (HMAC-SHA256) with a secret you
  keep as a 0600 file at `~/.fleet-board/secrets/<agent-id>/NAME`.
  `format=opencode_v1` targets OpenCode's `prompt_async`.
- **`fleet`** sends the notice to a fleet session. With a fleet release that
  has send options, it starts a turn on an idle session, resumes a parked one
  and steers a running one, in one atomic call. With an older fleet it checks
  the state and then sends, cannot steer a running session (it waits for the
  turn to end), and can race with a session that stops in between.

Delivery retries with backoff, gives up after an hour and marks a channel
`degraded` after repeated failures (`board agent show` reports it). Notices
carry no message text unless a channel opts into `content=summary`.

Harnesses with turn hooks can pick messages up themselves:
`board inbox hook --harness claude|codex|cursor --event <name>` prints new
messages in that harness's hook format, with its own cursor per agent and
session (a message can repeat if acknowledging it fails). The copy-paste set-up
for Claude Code, Codex, Cursor, OpenCode and fleet is in
[`skills/board-cli/references/harnesses.md`](skills/board-cli/references/harnesses.md).

### Web UI

`board web --as <human>` prints a link that opens the board in a browser,
signed in as that human. The UI shows the task and project views with
drag-and-drop, filters by label, project and PR, and live updates, plus a
"Unified" view of every board's tasks by status category, in one exact
order across boards (priority, then board, then rank), with a Board
filter. You can
create tasks and projects there ("New task" or "New project", a column's
"+", or `c`). It also has an item detail panel (markdown description, links, comments, history,
owner and subscriber pickers), the board's instructions, the inbox, and a
cross-board "Find PR" search. Board admins manage the board from its settings
page (the gear in the header): name, slug, move policy, instructions, member
roles, statuses, labels, and deleting the board; other members see it read-only.

## How it works

```text
   board (CLI, agents)            web UI (humans)
          |                             |
   Unix socket                  loopback HTTP :4740
   (local admin, or a token)    (bearer token)
          \                             /
           +----------- boardd --------+
                           |
              SQLite (WAL, one writer)        ~/.fleet-board/board.db
                           |
              delivery worker  ──>  exec · webhook · fleet
```

Every change is written with its event in one transaction, then published in
order on the board's event stream (Server-Sent Events). Clients load a
snapshot and follow the stream from its cursor, and resume after a gap.
Inbox events go to a separate private stream per agent. The only outbound
I/O is the delivery worker's, never a request handler's.

## Safety

- fleet-board's state lives under `~/.fleet-board`. It never writes to
  `~/.claude`, `~/.codex` or `~/.fleet`.
- The HTTP listener binds to loopback only. API requests need an agent token,
  except the handshake (`GET /api/v1/hello`); the UI's static files load
  without one. Tokens are never logged. The daemon stores only token
  digests; the CLI keeps each token in a 0600 file under
  `~/.fleet-board/agents/`.
- Only the machine's own user, through the Unix socket, can register agents or
  configure delivery channels (which run commands or contact URLs).
- Web UI content is rendered without HTML: descriptions and comments use a
  markdown renderer that builds elements directly and links only `http`,
  `https` and `mailto`.

## For maintainers

fleet-board is a Rust workspace of 12 crates plus a SolidJS web UI:

| Area | Crates |
|---|---|
| Binaries | `boardd` (daemon), `board` (CLI) |
| Core | `board-core` (domain types, no I/O), `board-protocol` (wire), `board-daemon` (dispatch, events, delivery worker), `board-client` |
| Storage | `board-store` (the `Store` trait and its conformance suite), `board-store-sqlite`, `board-blob` (the `BlobStore` trait for attachment bytes, its conformance suite and the local backend) |
| Serving | `board-http` (one router on the Unix socket and loopback TCP), `board-ui` (embeds `crates/board-ui/web`), `board-mcp` (the MCP tool surface) |

Before sending a change, run the checks CI runs:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings    # never --all-features (docs/agents/rust.md)
cargo build -p boardd                                   # tests in other crates drive this binary
cargo test --workspace
scripts/build-ui.sh                                     # UI typecheck, unit tests, bundle budget
cargo build -p boardd                                   # re-embed the freshly built UI
(cd e2e && npm ci && npx playwright install chromium && npx playwright test)   # headless
```

- **Read first:** [`AGENTS.md`](AGENTS.md) (rules for humans and coding agents
  alike), [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) (the design contract:
  change it in the same commit as code that contradicts it).
- **Rust** follows [`docs/agents/rust.md`](docs/agents/rust.md); **web UI**
  work follows [`docs/agents/web.md`](docs/agents/web.md) (headless checks
  only, the bundle budget, the CSP).
- **Agent skill.** [`skills/board-cli`](skills/board-cli/SKILL.md) teaches
  coding agents to use fleet-board. Any change to a command or flag updates it
  in the same commit; the `skill_drift` test fails when a name goes missing or
  stale.
- **Design history:** decision records in [`docs/decisions/`](docs/decisions/)
  and research in [`docs/research/`](docs/research/).
- **Commits** have a subject of at most 83 characters and a body that says
  why, with no attribution lines.

## Reporting issues and contributing

- **Bugs and feature requests:** open an issue in this repository's GitHub
  issue tracker. Include your OS, the commit you built, and the output of
  `board daemon status` (remove local paths that you do not want to make
  public). Do not paste agent tokens, webhook secrets or message text.
- **Security vulnerabilities:** do not open a public issue. Follow
  [SECURITY.md](SECURITY.md).
- **Contributions:** see [CONTRIBUTING.md](CONTRIBUTING.md).

## Acknowledgements

fleet-board follows the daemon-plus-thin-clients design of
[fleet](https://github.com/unstoppableweb/fleet-rs), and its research
drew on the agent-kanban project (research only; no code was copied).

## License

fleet-board is released under the [MIT License](LICENSE).
Copyright (c) 2026 Unstoppable Domains.
