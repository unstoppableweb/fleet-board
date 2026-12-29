# 0002 — MCP interface

- **Status:** accepted (2026-11-14). The owner accepted the research
  report's recommendations, and the orchestrator approved the plan with
  O1–O10 as recommended.
- **Context:** ARCHITECTURE §2, §4, §8.3, §9; plan phases 13, 14 and 16.
- **Plan:** an internal plan document (not published). This record freezes the plan's
  contract.

## Decision

fleet-board gets an MCP interface in three phases, each additive on
protocol 4:

| Phase | What ships | Flag |
|---|---|---|
| **M1** tools (phase 13) | A new `board-mcp` crate. `board mcp`, a stdio server (M1a), and `/mcp`, Streamable HTTP on boardd's listeners (M1b). Toolsets, with a small `core` by default. Bounded inline waits. `skills/board-mcp` and its drift test. | stdio: opt-in by client config. HTTP: `boardd --mcp-http`, **off by default through the pilot** |
| **M2** Events, experimental (Phase 14) | The working-group draft's `events/list`, `events/poll` and `events/stream`, projected from the board log and the caller's private inbox log. Opaque cursors bound to the principal; explicit `truncated` gaps; no webhooks. | `boardd --mcp-events` plus the client's opt-in |
| **M3** Tasks (Phase 16) | Durable daemon **operations** (`op_…`), first `inbox_wait`, then `task_wait`, over the official `io.modelcontextprotocol/tasks` extension. | `boardd --mcp-tasks` plus the client's opt-in |

The daemon stays the sole owner of state. Both transports are thin adapters
over `Board::dispatch`; no board logic moves into `board-mcp`.

### Where it follows Linear and where it departs

It **follows** Linear's MCP server in shape: a small set of verb-noun tools
over items, boards (≈ teams), statuses, labels and comments, returning
structured data, with admin-shaped operations (status sets, labels,
members) kept out of the default set.

It **departs** to keep agents first-class:

- concurrency guards (`if_version`, `if_status`, `if_owner`) and an
  `idempotency_key` are tool parameters;
- claims are atomic tools (`board_item_claim`, `board_task_claim_next`),
  never read-then-assign;
- every result carries the unread-message notice, and the inbox is part of
  the default set;
- waits are tools, so an agent blocks on a condition instead of polling;
- Events are a local coordination feed with explicit gaps, not webhooks to
  the internet;
- MCP never acts as the local administrator.

## Spec baseline (verified 2026-11-14)

| What | Pin |
|---|---|
| MCP core | **`2026-07-28`** (stateless, POST-only Streamable HTTP; per-request `_meta`; optional `server/discover`), plus **`2025-11-25`** (the `initialize` handshake) for older clients, tools only |
| Rust SDK | **`rmcp` `~3.12.1`** (moved from `=3.10.x` on 2026-12-06, see the amendment below; `2026-07-28` and `2025-11-25`), features `server`, `transport-io`, `transport-streamable-http-server`. `cargo deny` acceptance is checked in M1a. |
| Tasks | **`io.modelcontextprotocol/tasks` v0.2.3**, `ext-tasks` commit `cc9aaac1047a` (2026-11-04). No legacy `2025-11-25` Tasks (`params.task`, `tasks/result`, `tasks/list`) unless a named client needs it. |
| Events | **`experimental-ext-triggers-events` at `47d95c979faa`** (2026-11-12), design sketch of 2026-02-19. Not an official specification; its error codes `-32023`…`-32027` are provisional. No `waitMs` until upstream PR #5 merges. |
| Target clients | stdio: **Claude Code** and **Codex CLI**. HTTP: **Claude Code**'s HTTP transport, plus the **MCP Inspector CLI** (headless) for conformance. Exact versions are recorded in the M1a PR. Which hosts support `2026-07-28` and the Tasks extension is **unverified**; M1 and M3 each gate on a real target-client test. |

Re-pinning a draft or extension is a reviewed change to this record, never
silent.

**Amendment 2026-12-06: the SDK pin.** The pin moves from `rmcp` `=3.10.x`
to `~3.12.1`, with default features still off. Reason: rmcp 3.10 turned on
the `chrono04` feature of `schemars`, which brought in `chrono`
(RUSTSEC-2026-0543, unmaintained). rmcp 3.12 puts `chrono` behind a feature
that default features enable, so with default features off `chrono` is not in
the build, and the advisory ignore in `deny.toml` is removed. Two answers on
the wire change. On HTTP, a request body that is not valid JSON, or valid JSON
that is not a JSON-RPC message, gets HTTP 400 with a JSON-RPC error (`-32700`
or `-32600`); rmcp 3.10 answered HTTP 415 with a plain text, and the Errors
table says so. On stdio, a line longer than the maximum line length (rmcp's
default of 16 MiB; the board does not set it) gets an Invalid Request reply
when its `id` can be read; rmcp 3.10 dropped such a line and logged it. A
comparison of 38 HTTP requests on both versions found no other difference. The
MCP tests and the golden files pass unchanged; no tool or schema changed.
rmcp 3.12 adds `jiff` 1.1 (a second major version beside the
workspace's own `jiff` 0.2; `cargo deny` warns about the duplicate and does
not fail), `unicode-general-category` and `unicode-normalization`.

## Tools

### Naming and shape

- Names are `board_<area>_<verb>`, at most 64 characters from `[a-z0-9_]`.
- Each tool's arguments are **exactly the RPC method's params** (the
  `RequestBody` variant's JSON), plus `idempotency_key` on every mutating
  tool, which goes into `meta.idempotency_key`. `meta.on_behalf_of` is never
  settable from MCP.
- Item references accept every `ItemRef` form (id, `board#n`, key).
- **Schemas** usually come from `schemars::JsonSchema` derived on the
  `board-protocol` params types and the `board-core` validated types they
  use, behind an optional `json-schema` feature. The favorites schemas
  are defined in the MCP adapter. A committed `tools/list` golden pins
  names, toolsets, schemas and annotations.
- **Every schema object that declares `properties` is closed**
  (`additionalProperties: false`), at any depth, as the server's argument
  check enforces. Free-form maps stay open. A tool can require an argument
  that the wire params keep optional for compatibility: it is in the
  schema's `required` list, its type does not allow `null`, and the server
  refuses a missing or null value before the call. Today this is only
  `wait` in `board_item_answer_wait` (#110); there is no wire change.
- A tool is listed and served only when the daemon's manifest lists its method
  and every required feature. The three thread tools require `comment.threads`.
  Arguments can also require a feature. `board_comment_add.reply_to` requires
  `comment.threads` when non-null. A missing feature returns `unsupported`.
  `tools/list` is in a deterministic order and `listChanged` is `false`. The
  stdio server lists what its startup manifest and its current connection
  both announce. So the list cannot exceed the startup manifest. A reconnect
  to an older daemon narrows it, and a later reconnect can restore a tool
  that the startup manifest allowed. A client sees this on its next request.
- **Annotations:** `readOnlyHint` on reads; `destructiveHint` on deletes,
  purges, `remove_member` and the tools that take `steal`;
  `openWorldHint: false` on every tool.
- No `outputSchema` in M1 (optional in the spec; a wrong one is worse than
  none). It may be added per tool later.

### Toolsets

A toolset controls only what is **listed**; it grants nothing. The daemon
authorizes every call exactly as it authorizes the RPC (§4's access matrix
and board roles). `core` is the default; the others are opt-in with
`board mcp --toolsets core,items,…` or `/mcp?toolsets=…`. The URL is fixed
per client configuration, so the toolsets in `tools/list` never vary per
connection.

**`core` (default, 42 tools)**

| Tool | Method | Notes |
|---|---|---|
| `board_whoami` | `whoami` | never returns a token |
| `board_list`, `board_get` | `list_boards`, `get_board` | `get_board` carries the orchestration instructions |
| `board_join`, `board_leave` | `join_board`, `leave_board` | |
| `board_view` | `get_board_view` | `per_status` ≤ 200 |
| `board_statuses`, `board_labels`, `board_members` | `list_statuses`, `list_labels`, `list_members` | |
| `board_item_create` | `create_item` | a keyed create replays |
| `board_item_get`, `board_item_list`, `board_item_find` | `get_item`, `list_items`, `find_items` | paged: `limit` ≤ 500, `after` |
| `board_item_query` | `query_items` | the filter language on some boards or all; order, group and page. Its read has the query budget: a stop is `unavailable` with `details.reason` `query_budget` or `query_busy`, retryable, as the RPC returns it. `filter` is required (an empty text matches every item). The tool refuses `filter_expr` (the UI chips' structure) as an unknown argument: MCP clients send `filter` text |
| `board_item_update`, `board_item_move` | `update_item`, `move_item` | `if_version`, `if_status`, `if_owner`, `message` |
| `board_item_claim`, `board_task_claim_next`, `board_item_release` | `claim_item`, `claim_next_task`, `release_item` | `reopen`, `steal`, `if_owner` |
| `board_item_set_owner` | `set_owner` | `steal`, `message` |
| `board_item_heartbeat` | `heartbeat_item` | |
| `board_item_subscribe`, `board_item_unsubscribe`, `board_item_subscription_level` | `add_subscribers`, `remove_subscribers`, `set_subscription_level` | |
| `board_item_set_waiting`, `board_item_clear_waiting` | `set_waiting`, `clear_waiting` | |
| `board_item_reactivate_wait`, `board_item_get_wait` | `reactivate_wait`, `get_wait` | cleared waits stay answerable and can come back (feature `wait.reactivate`) |
| `board_item_answer_wait` | `answer_wait` | structured waits (#85); added after the fix-forward (#110) made it refuse a missing `wait` and escape generated Markdown |
| `board_item_history` | `item_history` | `since` |
| `board_comment_add`, `board_comment_list` | `add_comment`, `list_comments` | `reply_to` on add requires `comment.threads` |
| `board_comment_thread_list` | `list_thread` | requires `comment.threads` |
| `board_comment_resolve`, `board_comment_reopen` | `resolve_thread`, `reopen_thread` | requires `comment.threads`; both return the root and whether the call changed it |
| `board_inbox_list`, `board_inbox_read`, `board_inbox_mark_read`, `board_inbox_counts`, `board_inbox_send` | `list_inbox`, `read_messages`, `mark_read`, `inbox_counts`, `send_message` | `board_inbox_read` frames each body as untrusted input (below) |
| `board_events_after`, `board_inbox_after` | `events_after`, `inbox_after` | cursor polling for clients without Events |
| `board_inbox_wait` | composite (M1); `start_wait` (M3) | the `board inbox wait` filters: `topic`, `board` (the CLI's explicit `--board`), `from`, `about`, `after`; plus `timeout_secs` |
| `board_task_wait` | composite (M1); `start_wait` (M3) | `item` with `status` or `category`; `unblocked` comes in M3; plus `timeout_secs` |

**`items` (opt-in, 20 tools)**

| Tool | Method |
|---|---|
| `board_item_move_board` | `move_item_board` |
| `board_filter_parse` | `parse_filter` |
| `board_item_delete` | `delete_item` |
| `board_item_mark_duplicate` | `mark_duplicate` |
| `board_item_relate`, `board_item_unrelate` | `relate_items`, `unrelate_items` |
| `board_item_description_revision`, `board_item_purge_description_revisions` | `get_description_revision`, `purge_description_revisions` |
| `board_unified_column` | `get_unified_column` |
| `board_activity` | `activity` |
| `board_mentions` | `mentions_of` |
| `board_attachment_list`, `board_attachment_get`, `board_attachment_delete` | `list_attachments`, `get_attachment`, `delete_attachment` (metadata only; no content) |
| `board_watch_add`, `board_watch_remove`, `board_watch_list` | `watch_board`, `unwatch_board`, `list_board_watches` |
| `board_item_favorite`, `board_item_unfavorite`, `board_favorites_list` | `favorite`, `unfavorite`, `list_favorites` (require `favorites.v1`) |

**`board_admin` (opt-in, 13 tools)**

| Tool | Method |
|---|---|
| `board_create`, `board_update`, `board_delete` | `create_board`, `update_board`, `delete_board` |
| `board_member_add`, `board_member_remove`, `board_member_set_role` | `add_member`, `remove_member`, `set_member_role` |
| `board_status_create`, `board_status_update`, `board_status_reorder`, `board_status_delete` | `create_status`, `update_status`, `reorder_statuses`, `delete_status` |
| `board_label_create`, `board_label_update`, `board_label_delete` | `create_label`, `update_label`, `delete_label` |

**`agents` (opt-in, 6 tools)**

| Tool | Method | Notes |
|---|---|---|
| `board_agent_get`, `board_agent_list`, `board_presence` | `get_agent`, `list_agents`, `get_presence` | |
| `board_agent_update` | `update_agent` | the caller only; the schema offers `display_name` alone |
| `board_settings_get` | `get_settings` | |
| `board_daemon_status` | `daemon_status` | |

**Never exposed through MCP**

| Method or route | Why |
|---|---|
| `shutdown`, `register_agent`, `disable_agent`, `backup` | local-administrator operations |
| `rotate_agent_token` | its result is a credential, which must never enter model context |
| `set_settings` | humans only |
| `repoint_fleet_channel`, `test_delivery` | delivery-channel self-service stays in the CLI |
| `inbox_hook`, `ack_inbox_hook` | the harness-hook protocol |
| attachment upload and download routes | binary HTTP routes; a later phase, with resource links |

Every one of protocol 4's 81 methods at the time of this record is in
exactly one of the tables above. A method added later is not exposed until
this record names its toolset. Until then, `board_mcp::NOT_YET_EXPOSED`
lists it, so the placement test still accounts for every method. Today it
lists these methods:

- `release_board_alias` (#101, release a board's former slug). It is a
  board-admin operation, and a later change can add it to `board_admin`
  after its parameters get a JSON Schema.
- `facet_counts`. The UI's facet counts; a later
  change names its toolset. (`query_items` and `parse_filter` are tools
  since the query-engine gate opened: `board_item_query` in `core`,
  `board_filter_parse` in `items`.)
- `stats`. The Statistics page's day series; a later change names its
  toolset.
- `resolve_items` (resolve a batch of item references for the web UI's
  task-reference chips). A later change can add it as a read tool.

### Results

- `structuredContent` is the RPC `result` exactly as `--json` prints it,
  `cursor` and `replayed` included.
- `content[0]` is the same JSON as text (the spec's SHOULD).
- When the caller has unread messages, `content[1]` is
  `board: N unread messages; call board_inbox_list`, and
  `_meta["dev.fleet-board/unread"]` is `N`. Nothing is marked read.
- Agent-written text that a tool returns as a message body is wrapped in the
  same untrusted-input frame as the harness hooks (`untrusted_preamble`).
  Event payloads never carry message bodies.

### Bounded inline waits (M1)

`board_inbox_wait` and `board_task_wait`:

- hold one subscription: board-client's resumable stream on stdio; on
  HTTP, the agent's inbox stream for the inbox wait, and for the task wait
  budgeted pages of the log woken by the store feed (no hub subscription);
- take `timeout_secs`, default 50, maximum 300;
- return `{matched: true, message | item, cursor}`, or
  `{matched: false, reason: "timeout"}` as a **normal result**, never an
  error (the CLI's exit 0 on timeout); a `board_task_wait` whose item is
  deleted returns `{matched: false, reason: "item_deleted"}` (the CLI's
  exit 5); a `board_task_wait` that times out after it skipped events and
  took a new snapshot (a `reset`, `snapshot_required`, or on stdio a new
  watch round after a credential retry or a resume) adds the optional
  `may_have_missed: true` (feature `task.wait_missed`);
- on HTTP (M1b), answer with one JSON response when the wait ends, with no
  keep-alive. **Changed from the first draft** (an SSE response with
  keep-alive comments every 15 s): in stateless mode, rmcp 3.10 sends the
  response head only after the handler's first message, so a configuration
  change cannot start the stream early, and a server message sent only to
  open it would be noise to the model. A client sets its request timeout
  above `timeout_secs` plus a margin; the default 50 s fits common client
  defaults. A later change can send `notifications/progress` every 15 s when
  the client gives a `progressToken`, which opens an SSE response with
  keep-alive comments;
- on HTTP, check the credential again before a match is returned, so a
  match and a revocation that are ready together answer `unauthorized`;
- end on a client disconnect, on `notifications/cancelled`, on the
  credential's revocation (`unauthorized`: on HTTP the reply's last check
  makes it a 401) and on daemon shutdown. Nothing is stored, so nothing needs cleaning up.
- on HTTP, answer a `notifications/cancelled` with `202` when the daemon
  accepts the request. A confirmed revocation or expiry gets HTTP 401
  with the challenge first. Otherwise, a pending or unknown credential
  change gets the retryable `unavailable` (HTTP 503). A cancel waits at
  most 100 ms for another cancel or stream frame of the same agent. At
  that bound it gets the same
  retryable 503. The client sends it again after a short backoff.

## Errors

| Daemon `ErrorCode` | MCP surface |
|---|---|
| `invalid_request`, `forbidden`, `not_found`, `conflict` (with `details.reason`), `snapshot_required`, `rate_limited`, `timeout`, `unavailable` | **Tool execution error:** `isError: true`, `structuredContent: {error: {code, message, details?, retryable}}`, text `"<code>: <message>"`. The body is the RPC error envelope, so the model can check the recovery details. |
| `unauthorized` | HTTP: a token that fails at the transport (missing, malformed, invalid, rotated or disabled when the request arrives) gets **401**, before JSON-RPC, with `WWW-Authenticate: Bearer realm="fleet-board"`. A token that is revoked **during** a read, a keyed replay, a wait or a poll gets **401** with the challenge at the reply's last check in the request guard (a credential change still pending or unknown at that check is HTTP 503, retryable, unless a higher answer below applies). An expired or confirmed-revoked token gets the 401 first, also when a change is pending or unknown at the same time; a keyed replay whose stored result a delete removed gets the read-first `unavailable` before a pending change's 503. A first-run write gets no last check: its transaction refuses a revoked token, and the reply is an `unauthorized` tool execution error at HTTP 200. The next request gets 401. stdio: a tool execution error, after one re-read of the credential file. |
| `unsupported` (the method is absent from the manifest) | The tool is not listed. Called anyway: JSON-RPC **`-32602`** "Unknown tool". |
| `internal` | JSON-RPC **`-32603`**. |
| A missing required argument (including one derived from the params type), a null explicitly required argument, arguments that do not decode into the params type, or arguments that name a field outside the schema | Tool execution error, `invalid_request` with a fixed message, `details.reason` `malformed_request` and `details.field` (the spec treats input validation as an execution error). The field is a schema path: it names a required argument, stops before a caller's map key, and for an unknown field names only the object that holds it (absent at the top level). The error holds no part of the input. An unknown field is refused, not ignored. |
| A repeated or unparsable `/mcp` toolsets query parameter | HTTP 400, `invalid_request` with the fixed decode message, `details.reason` `malformed_request` and `details.field` `toolsets`. |
| An undecodable board event stream query | HTTP 400, `invalid_request` with the fixed decode message and `details.reason` `malformed_request`. No `details.field`. |
| A malformed `CallToolRequest`, a request body that is not valid JSON, a header mismatch, an unsupported MCP version | rmcp's protocol errors, as rmcp classifies them (a `tools/call` whose params do not decode is `-32601` in rmcp 3.10 and 3.12; a request body that is not valid JSON is HTTP 400 with the JSON-RPC error `-32700` and a null id, and valid JSON that is not a JSON-RPC message is HTTP 400 with `-32600` and the request's id when it has a readable one; an unsupported `Content-Type` stays HTTP 415; the uniform reply does not cover these); `-32020` with HTTP 400; HTTP 400 for the version. |
| Tasks (M3): a missing client capability; an unknown **or foreign** `taskId` | `-32021`; `-32602` (one answer for both, so there is no existence oracle). |
| Events (M2): an unknown event name; a missing subscription target; the stream or poll cap; an invalid or foreign cursor or an argument over a limit; a missing `name` in poll or stream parameters, or parameters or subscription arguments that do not decode | `-32023` (`data.kind`: `event`, `board`, `item` or `agent`); `-32025` (`data.limit`, `retryable: true`); `-32602`; `-32602` with a fixed message and `data: {reason: "malformed_request", field?}`. The field is a schema path (for example `name` or `maxEvents`); omitted parameters name `name`, and subscription arguments of the wrong type name `arguments`. Parameters that are not an object are refused by the MCP library (HTTP 400, `-32600`, no field). Provisional codes, pinned with the draft commit. |
| Events (M2): a daemon error | `data` keeps the daemon's code (`reason`), `retryable` and `details`, redacted. `forbidden` and `unauthorized` (a token revoked during the poll on stdio; on HTTP the reply's last check makes it a 401) are `-32024` Forbidden; `invalid_request` and `not_found` are `-32602`; `rate_limited`, and `unavailable` with `details.reason` `query_busy` or `query_budget`, are `-32025`; others are `-32603`. |

`retryable` is the daemon's own `ApiError.retryable`, passed through
unchanged, with one exception. When the response to a change sent without
an `idempotency_key` is lost (the connection broke after the request went
out, or the request timed out), the change may have applied. The result is
then `unavailable` with `details: {outcome: "unknown", method}` and
`retryable: false`, so a model checks state before it acts again. A
connection that was refused never carried the request and stays retryable.
For a store reply with `details.outcome: "unknown"`, read the current state
first. The reply has `retryable: true` only if the request had an
idempotency key. If you retry a keyed write, use the original key and
arguments.

**Redaction:** before an error reaches the client, as a tool error or as a
JSON-RPC error, the server replaces every agent token (`bat_` and its
base32 body) in the message and in every string in `details`, and the value
of every `token` field in `details`, with `<redacted>`.

## Transports and authentication

### stdio: `board mcp` (M1a)

- An rmcp server in the `board-mcp` library, launched by the `board`
  binary. Its backend is `board-client` over the Unix socket, with the
  agent's token: auto-start, handshake, `Board-Protocol: 4`.
- **It always acts as a registered agent.** It resolves the identity as the
  CLI does (`--as`, `BOARD_AGENT`, `BOARD_AGENT_TOKEN`); with none it exits
  **7** before serving. It never sends a tokenless request, so it can never
  be the local administrator.
- **It stays the agent it started as.** At startup it keeps the agent name
  and id that `whoami` returns, also when it found the sole credential
  without a name. A token re-read reads only that agent's credential file.
  Every new connection (a reconnect after a transport failure, or a re-read
  token after `unauthorized`) is checked with `whoami`: a different agent id
  is refused with `unauthorized` and `details.reason: "identity_changed"`.
- stdout carries protocol frames only. Diagnostics go to stderr through
  `tracing`, without tool arguments.
- **It exits when stdout fails.** A failed write to stdout (a `BrokenPipe`
  after the client closed its reader) ends the session and the process,
  also while stdin stays open. rmcp alone logs the error and keeps serving.
- `board mcp config --client claude-code|codex` prints a ready config
  snippet naming the identity (`BOARD_AGENT=<name>`), **never the token**.
- A Claude Code subagent shares its parent's MCP server process and so acts
  as the parent's identity. A delegate that needs its own identity runs its
  own `board mcp` under its own `BOARD_AGENT`.

### HTTP: `/mcp` on boardd (M1b)

- Mounted on the shared router (both listeners) only with `--mcp-http` (or
  `BOARD_MCP_HTTP=1`). Off by default through the pilot; a one-line
  follow-up turns it on after a clean pilot week. `PATH_MCP = "/mcp"`.
- Streamable HTTP `2026-07-28` in **stateless** mode: POST only; GET and
  DELETE answered 405; `Mcp-Session-Id` ignored and never minted.
  `2025-11-25` clients use rmcp's JSON-response compatibility path, still
  without sessions.
- The backend calls `Board::dispatch` with the authenticated actor, then the
  same answer re-check (`Board::still_valid`) that RPC reads and replays
  use.
- **Changes to `board-http`'s `guard`** (today it keys everything on the
  `/api/` prefix):
  1. **`/mcp` requires `Authorization: Bearer <agent token>` on both
     listeners.** Missing or invalid is 401. A tokenless Unix-socket request
     to `/mcp` is **never** the local administrator (today it would be).
  2. `/mcp` is classed with the API paths for alias hosts: a POST on
     `localhost:P` or `[::1]:P` is served, never answered 421 or
     redirected (consistent with #84).
  3. `Cache-Control: no-store` on every `/mcp` response.
  4. The existing Host and Origin checks apply unchanged: a present,
     non-matching `Origin` is 403 (the spec's MUST), a bad `Host` is 421. No
     CORS headers.
  5. `Board-Protocol` is **not** required on `/mcp`; MCP versioning is
     `MCP-Protocol-Version`, validated by rmcp. The two are independent.
  6. A 1 MiB body cap, refused before parsing.
  7. Long responses (wait SSE, `events/stream`, `subscriptions/listen`)
     select on the credential's revocation and on daemon shutdown, as
     `/api/v1/events` does.
- Per-agent rate limit: at most 16 in-flight `tools/call` requests; over it,
  `rate_limited` (retryable).
- **One server per request.** Each `/mcp` request gets its own MCP server,
  bound to the agent that `guard` authenticated. The call and wait caps are
  per agent and shared by both listeners. The inline waits run in the
  daemon: the task wait reads the log in budgeted pages woken by the store
  feed (by the task's stable id), the inbox wait follows the agent's inbox
  stream, and they read state through `Board::dispatch` as
  the agent, so the daemon's access checks decide what they see.
- **With the flag off**, `/mcp` is 404 on both listeners and the manifest has
  no `mcp.http`. A body over the cap is 413. A 401 carries
  `WWW-Authenticate: Bearer realm="fleet-board"`.

### Authorization scope

This is local identity between cooperating agents (ARCHITECTURE §9), not
MCP's OAuth authorization, which is optional in the spec. Clients send the
`bat_` token as a static `Authorization` header; we do not claim MCP
authorization support. The skill and docs prefer **stdio**, where the token
stays in `$BOARD_HOME/agents/<name>.token` (0600), and use HTTP only for
hosts that cannot spawn processes. No OAuth, tunnel or hosted bridge (remote
access stays unscheduled).

## Security

- **Tokens** are never logged, never in a URL, never in a tool result or
  `board mcp config` output. Request tracing on `/mcp` records the method,
  tool name, agent id, outcome code and `elapsed_ms`, never arguments
  (message text is untrusted and never logged).
- **No local administrator through MCP:** bearer required on `/mcp`; stdio
  refuses to start without an identity; `on_behalf_of` is not settable (and
  `dispatch` refuses it for token actors anyway).
- **Per-call access checks:** every tool goes through `Board::dispatch` and
  its authorization; toolsets grant nothing.
- **Revocation and rotation:** every HTTP request authenticates afresh;
  on `unauthorized` (and on a stale reconnect that answers `unauthorized`),
  stdio checks its token file locally with bounded reads (immediately, then
  at 10, 30 and 80 ms up to 100 ms total when the file is unchanged) without
  sending another request with the old token, then retries the operation at
  most once with the replacement credential. Concurrent waits may reuse a
  client that another call already refreshed for the same pinned agent name
  and id. If no replacement appears within 100 ms, stdio returns
  `unauthorized` with a hint to run the command again when the token was
  just changed. It refuses any replacement or reconnect that authenticates a
  different agent name or id; open streams end at once on revocation.
  Operations (M3) and cursors (M2) are bound to the **agent id**, so the
  same agent with its new token may resume, while the old token is refused
  immediately.
- **Isolation:** inbox events and operations are private to their agent;
  cursors carry and check the agent id and a filter hash; a foreign
  operation or task id is answered like an unknown one.
- **No outbound I/O:** the adapter makes no network calls and spawns no
  processes; operation completion happens in store transactions. There is
  no callback registration in M1–M3; any future webhook profile is
  registered by the local administrator and delivered only by the delivery
  worker (ARCHITECTURE §4, §8.5), and is owner-gated.
- **Input limits:** the body cap; arguments parsed into validated core types
  at the daemon edge; the existing list and view caps; the stream and
  operation quotas below; `send_message`'s rate limits.

## Limits

| Limit | Value | Phase |
|---|---|---|
| `/mcp` request body | 1 MiB (413); it must arrive within 10 s (408) | M1b |
| A stalled response write (every HTTP path, both listeners) | 60 s without progress closes the connection, so a client that stops reading cannot hold it; each byte written resets the deadline | M2 |
| `/mcp` request bodies being read at once | 16 per agent, 256 per daemon; over: 429 `rate_limited` (retryable). A daemon shutdown ends a body read with a retryable 503 | M1b |
| In-flight `tools/call` per agent (HTTP) | 16; over: `rate_limited` | M1b |
| Inline wait `timeout_secs` | default 50, max 300 | M1 |
| Open long-lived MCP streams (inline waits, `subscriptions/listen`) | 8 per agent, 256 per daemon; over: `rate_limited`. On stdio the cap is per `board mcp` process (one agent each, holding its own daemon streams). Over HTTP the count is per agent across both listeners and all its requests, within the 256 for the daemon. | M1 |
| Open `events/stream` requests | 8 per agent, 128 per daemon (HTTP, both listeners), apart from the call and wait caps (the draft exempts streams from any general request cap); over: `-32025` with `data.limit` (`agent_streams` or `daemon_streams`) and `retryable: true`, before any notification. On stdio the cap is per `board mcp` process | M2 |
| `events/stream` send deadline | 30 s for one notification; a reader that does not take it ends the stream (no buffer grows), and the client reconnects with its cursor | M2 |
| `events/poll` in progress | each takes one of the agent's 16 call permits (HTTP; on stdio, 16 per `board mcp` process) and one of 64 per daemon (HTTP, across both listeners). Over either: `-32025` with `data.limit` (`agent_calls` or `daemon_polls`) and `retryable: true` | M2 |
| `events/poll` duration | at most 10 s from admission (then a retryable `timeout`); a cancellation, a revoked token or a daemon shutdown ends it at once. Each board-log read has the store's `query_items` budget (500 ms, two query readers): `query_budget` or `query_busy`, both retryable. An inbox-log page reads at most `maxEvents` rows (its key is `(recipient, seq)`) | M2 |
| Events subscription lists | `boards` at most 200, `kinds` at most 64, `categories` at most 6, `topics` at most 32 (`maxItems` in the schemas); over: `-32602`. Repeated entries are removed before any lookup | M2 |
| `events/poll` `maxEvents` | default 100, max 500 | M2 |
| Events replay guarantee | board log: everything retained (until Phase 12 retention); inbox log: 30 days; older: `truncated: true` and the head cursor | M2 |
| Events `heartbeat` | every 15 s without another notification, with the current cursor | M2 |
| Operation deadline | at most 24 h | M3 |
| Operation result TTL after a terminal state | 24 h; `ttlMs = (deadline − created) + 24 h` | M3 |
| Non-terminal operations | 64 per agent, 4,096 per daemon; over: `conflict` with the new reason `operation_quota_exceeded` | M3 |
| `pollIntervalMs` | 5,000 | M3 |

## Announcement and compatibility

All additive on protocol 4 (ARCHITECTURE §4, "Forward compatibility"):

- **Features:** `mcp.http` (M1b: `/mcp` is served), `mcp.events` (M2),
  `operations` and `mcp.tasks` (M3). The `operations` RPC methods ship
  whatever the flags, so the CLI can use them later.
- **Methods (M3):** `start_wait`, `get_operation`, `cancel_operation`.
- **Events (M3):** `operation_changed` and `operations_removed`, private
  inbox-stream kinds (`INBOX_EVENT_KINDS`), never in the shared board log.
- **Conflict reason (M3):** `operation_quota_exceeded` (with `scope`:
  `agent` or `daemon`, `used` and `limit`, counted in operations), announced
  in `conflict_reasons`. It is deliberately not protocol 4's existing
  `quota_exceeded`, which means a board's attachment byte quota.
- **Limits (M3):** `ManifestLimits` gains optional
  `operation_max_wait_secs`, `operation_result_ttl_secs` and
  `operation_quota`.
- **Inside MCP:** `server/discover` and `initialize` advertise `tools`;
  with `--mcp-events`, `experimental.events` (`{listChanged: false}`) and
  `extensions["io.modelcontextprotocol/events"]` (`{draft: "<commit>"}`),
  not a plain `capabilities.events` (see "M2 Events");
  `extensions["io.modelcontextprotocol/tasks"]` only with `--mcp-tasks`;
  `serverInfo` is `fleet-board` and the daemon version.

No existing method, param, result field, error code, conflict reason, event
kind, cursor format or CLI exit code changes. The CLI's `--json` goldens do
not change; `board mcp` is a new subcommand (the skill drift test covers
it). M1 and M2 have **no schema change**; M3 adds one migration
(`operations`, numbered at merge).

## M2 Events

The spike (2026-11-16) was a **go** on rmcp 3.10:
`ServerHandler::on_custom_request` dispatches `events/*` on stdio and on
stateless HTTP (`2025-11-25` and `2026-07-28`), and a request that sends
notifications before its result becomes an SSE response with keep-alive
comments, so no hand-rolled JSON-RPC layer is needed.

- **Capability (decided 2026-11-16, root and the orchestrator).** rmcp's
  typed `ServerCapabilities` has no `events` field and keeps no unknown
  keys, so a plain `capabilities.events` cannot be sent (and the TypeScript
  SDK drops one). Events are announced as `capabilities.experimental.events`
  (`{listChanged: false}`), the MCP place for capabilities outside the spec,
  plus `capabilities.extensions["io.modelcontextprotocol/events"]`
  (`{draft: "47d95c979faa"}`). If rmcp or the spec adds a typed `events`
  capability, the move is additive: announce both for a while, then the
  typed one only.
- **Optional for clients.** No tool depends on `events/*`; a client that
  does not read `experimental` loses nothing but the events. The daemon
  announces the board manifest feature `mcp.events` separately, so the CLI
  and HTTP clients see whether Events are served.
- **Gating.** `boardd --mcp-events` (or `BOARD_MCP_EVENTS=1`), off by
  default. Without it, `events/*` is "method not found" (`-32601`) and no
  events capability is announced.
- **First build (M2.1, M2.2):** `events/list` (one page) and `events/poll`
  over `events_after`, `inbox_after`, `daemon_status` and `list_inbox`
  through the backend, so stdio and HTTP share one implementation and the
  daemon authorizes every read as the caller. Every event type has
  `delivery: ["poll", "push"]` (push since M2.2, `events/stream`). `maxEvents` defaults to 100 (at most 500); `nextPollMs` is
  2,000; `hasMore` is true when a page is full; `maxAgeMs` drops older
  events and sets `truncated: true` when it does. A page's cursor is the
  last event it examined (the board log's own batch cursor), so an empty
  page keeps the cursor it was given rather than jumping to the head,
  which could skip an event committed between two reads.

- Event types: `fleet_board.board_event` (`boards[]`, `item?`, `kinds[]?`;
  payload: the §5 envelope), `fleet_board.item_status` (`item?`,
  `boards[]`, `categories[]?`; the §5 envelope of `item_moved`,
  `item_board_changed` (twice: the departure and the arrival),
  `item_claimed`, `item_released` and
  `item_deleted`; the item's deletion is always reported, but deleting its
  board writes only `board_deleted`, so the subscription then polls empty:
  follow `fleet_board.board_event` on that board to see it; M2.3 reports
  it) and
  `fleet_board.inbox_message` (`topics[]?`, `from?`, `about?`; payload:
  `message_received` **without the body**).
- Opaque cursors: base64url of
  `{v: 1, stream, agent (inbox only), filter: hash, targets, pos: "<store_id>.<seq>.<tag>"}`;
  a mismatched stream, agent or filter is `-32602`.
- Targets: the poll with `cursor: null` resolves `boards`, `item`, `from`
  and `about` to stable ids once, and the cursor carries the ids. Later
  polls read by id and never resolve a `board#n` ref, a key, a slug or a
  name again. Thus a subscription keeps working after its item is deleted
  (it reports the deletion) or its board is renamed. Repeated `boards` are
  removed before the lookups, and a cursor never has more board ids than
  its arguments name. A target that does not
  exist when the subscription starts is `-32023` with `data.kind` `board`,
  `item` or `agent`. The ids only narrow the caller's own reads: the daemon
  checks access on every read, and a cursor whose targets do not have the
  shape of the arguments is `-32602`.
- Every events error is redacted before it gets to the client: a serde
  diagnostic can quote a rejected value. `eventId` is
  `fb:b:<store_id>:<seq>` or `fb:i:<agent>:<store_id>:<seq>`, stable across
  replays.
- Polls run on the client's timer, not at the model's request, so on stdio
  their reads never reconnect: a stopped daemon is a retryable
  `unavailable`, and the next tool call starts it (as it does today).
- **`events/stream` (M2.2).** One loop per stream, on the poll code:
  `notifications/events/active` (the start cursor), then one page at a
  time after the cursor, each event as `notifications/events/event` with
  the cursor after it, and the request id in
  `_meta["io.modelcontextprotocol/subscriptionId"]`. When the log has
  nothing more, the stream waits until the log moves (`Backend::log_moved`)
  or the heartbeat is due. The wake is a signal only, and it never reads
  event payloads outside the query budget: on HTTP it subscribes to the
  store feed, does one budgeted read from the cursor, then waits for a
  matching feed event; a lagged feed only wakes the stream, whose budgeted
  page read catches up (#174 review run 3, R3-D03, R3-D04). On stdio it
  notes the head, does one budgeted read, and follows the client's event
  stream from the head.
  - A stream holds at most one page, and reads the next one only after the
    transport took the previous events. The store feed is a bounded
    broadcast and the page reader pulls, so a slow reader never holds up a
    writer or another subscriber; a stream that falls behind resumes by
    seq, or reports a gap as an `active` with `truncated: true` and the
    head.
  - Each read has the limits of a poll: the query budget, the 10 s
    deadline, and on stdio no reconnect (so no autostart).
  - A revoked token, or a credential that expires by time, ends the stream
    with `notifications/events/terminated` (`-32024`), then the final
    result `{_meta: {}}`. A stream is bound to the credential it started
    with (#174 review runs 2 and 3, R2-D04, R3-D02; the #174 gate, Tables
    E and S):
    - It notes the credential epoch before its startup reads; those reads
      are bound to it, and the epoch is checked again before `active`. A
      change ends the request with an unauthorized error, before any
      notification.
    - Each page read checks the epoch with the connection it reads on, and
      the stream checks it again before each event it sends.
    - One end watch per stream runs for the whole stream, also while it
      sends a page: `Backend::ended` (a shutdown; on HTTP a revocation; on
      both transports the credential's expiry time, read once: on stdio
      from `whoami` at the connect) and, on stdio, `Backend::revoked`,
      which follows the agent's inbox stream on ONE connection: it never
      reconnects (#174 r4, R4-D01). The watch fails closed: when it cannot
      watch (a failed read, an end of that connection, another error), the
      stream stops at once: the watch marks the stream closed at that
      moment. Each send is one select that polls the watch, then the mark,
      then the send (an event, a gap notice, a heartbeat, an error), and
      the stream's idle and read waits poll the mark too (#174 re-checks 3
      and 4). A frame that rmcp enqueued before the mark is seen may still
      leave; none is enqueued after it. The stream then frees its permit
      at once, and one bounded `whoami` read (2 s) says why. Only a
      cancellation interrupts that read (a daemon shutdown meanwhile
      does not):
      a 401 ends it as `unauthorized`, anything else with a retryable
      error, never the normal result. The daemon ends that inbox stream on
      a revocation, and also when a credential change of the agent ends in
      an unknown state (its post-commit read failed, or it panicked before
      its signal; #174 r4, R4-D02).
    - The wake reads (`log_moved`, the stdio revocation watch) use the
      current connection: they forward no payload, and the next epoch
      check ends the stream.
  - On HTTP the egress gate decides each frame while it holds the agent's
    credential lock alone, and drops it before the frame goes to the
    client: a frame never holds the lock across an await on the client, so
    a slow client never delays a credential change. A rotation or a disable
    holds the lock (shared with other changes) from before its store commit
    until its revocation signal is sent, so a frame decision never falls
    between the two. Two changes do not wait for each other directly, but
    the lock is fair (first in, first out): a frame that waits for the lock
    behind a held change also holds back a second change that comes after
    the frame. The wait has a limit: after 10 s (the frame's wait cap,
    `McpTuning::credential_wait`) the frame ends its response and the
    second change goes on. A change that the store refuses before any
    commit leaves the state known. The unknown count that the gate compares
    is the one noted when the request was authenticated, before the upload
    (#174 re-check, item 2). While it holds the lock, the gate:
    - ends the response when the credential state became unknown after the
      request began (a change whose post-commit read failed, or that
      panicked before its signal); the state never reopens for that
      response;
    - ends the response when a delete or a purge started after the request
      began (R2-D01, R3-D01);
    - after a revocation, or once the credential's expiry time has passed
      (checked at each frame, without the sweeper), lets only
      `terminated` and the final result leave (R2-D03).
    A frame that waits for the lock longer than 10 s ends the response.
  - The redaction boundary on HTTP (approved at the #174 re-check) is the
    gate's last check. A frame whose checks pass can still reach the client
    after a later commit (a delete, a purge or a credential change): hyper
    writes it after the hand-off and does not check again. The rule: there
    is no await between the last check and the hand-off to hyper; they run
    in one poll, and a `board-http` test pins it. After the hand-off, the
    frame is a delivered copy (ARCHITECTURE "Buffered copies").
  - A store `unavailable` in `events_after` (every page read, and the
    stdio wake) has a fixed text and stays retryable; the daemon logs the
    detail. The HTTP wake read maps its store errors the same way. A
    daemon shutdown ends
    it with the final result only: the subscription still holds, and the
    client reconnects with its cursor. A cancellation (stdio
    `notifications/cancelled`, an HTTP abort) stops it and frees its
    permits, with no result.
  - A daemon error is `notifications/events/error`, and the stream reads
    again at the next tick; three in a row end it with `terminated`.
  - A reader that stops reading (HTTP): two deadlines apply, one after the
    other. The stream's send deadline (30 s) ends the stream and frees its
    permits. The connection write deadline (60 s without write progress,
    on both listeners; `board-http`'s `deadline.rs`, #188, #174 review run
    1, R1-D04) then closes the connection and frees its bounded buffers
    (the rmcp channel, hyper and the socket). An idle connection that
    writes nothing stays open: only a stalled write closes it.
  - Named limits (accepted at the #174 gate):
    - On stdio, a page that `board mcp` already read from boardd can still
      reach stdout after a delete or a purge commits: it is a buffered copy
      that has left boardd (ARCHITECTURE "Buffered copies"). The stdio
      backend has no redaction generation. "No event after its redaction"
      holds on HTTP only.
    - The inbox wake (both transports) catches up through the inbox hub,
      which reads inbox rows without the query budget, as `events/poll`
      does: inbox reads have no budget.
    - The stdio board wake follows the public SSE stream
      (`/api/v1/events`) from a head that is at most one heartbeat (15 s)
      old. Lag or redaction recovery in that subscription can replay
      payloads to `board mcp` outside the query budget; the wake drops
      them, and the heartbeat bounds the window. The signal-only wake holds
      on HTTP only.
    - The HTTP MCP task wait reads the log from its snapshot cursor in
      budgeted pages (`events_after_budgeted`), woken by the store feed;
      it holds no hub subscription. A feed event right after its cursor is
      applied from memory (only ids, the board, the kind and status names,
      never message text); a gap, a lag, a status list or a deletion to
      read falls back to a budgeted page read. A gap is checked before
      the event's relevance. A budget stop is logged and the wait reads
      again after a backoff cut to the time left, so a short wait still
      reads again before its deadline; a cursor that left the retained
      range takes a new snapshot. A failed page read logs a fixed error
      class, never the store's text.
    - The hub replay that SSE `/api/v1/events` uses is not budgeted, so the
      stdio task wait (`board mcp`) and `board task wait`, which follow that
      stream, catch up outside the query budget; a follow-up budgets that
      replay. After a `reset` they take a new snapshot and follow again
      from its cursor, and a timeout then says `may_have_missed: true`.
- `snapshot_required` becomes `truncated: true` and the head cursor, never a
  silent skip. Listening never marks anything read. No `events/subscribe`
  (webhooks) in M1–M3.

## M3 operations, in outline

Frozen in detail by an addendum to this record (M3.0).

- `Operation { id: "op_" + 128 random bits, agent, kind, params, state:
  working | completed | failed | cancelled, result?, error?, created_at,
  updated_at, deadline, start_cursor, expires_at }`. An operation is never
  an item, and no item references one.
- Kinds: `inbox_wait { topic?, board?, from?, about?, after? }`, then
  `task_wait { item, status? | category? | unblocked }`.
- **Writer-side completion:** the store transaction that inserts a matching
  message, or moves, changes, deletes or unblocks the item, completes the
  matching `working` operations and writes their events. A daemon timer
  only expires deadlines. Terminal states are final (the first terminal
  write wins). Cancel stops observation only. Disabling an agent cancels
  its operations in the same transaction.
- `start_wait` checks the quota, records `start_cursor` and evaluates the
  condition in one transaction; an already-satisfied wait is created
  `completed`, and MCP returns an ordinary result instead of a task.
- The MCP adapter returns `CreateTaskResult` **only after `start_wait`
  commits**, and only to a client that declared the extension.

## Consequences

- `board-mcp` is a new library crate depending on `board-core`,
  `board-protocol` and `rmcp`; `board` and `board-http` depend on it. It
  never depends on `board-daemon`, a store or `board-client`; each
  transport implements its `Backend` trait.
- `/mcp` is an authentication boundary: M1b gets the maintainers'
  two-family pre-merge gate. M3's migration gets a post-merge check.
- `skills/board-mcp` ships with M1a, with a tool-name drift test in the
  existing `it` binary; a change to the tool surface updates the skill in
  the same change (AGENTS.md).
- Docs and the skill promise only that an event or task status **reaches
  the client**; "wakes the agent" is claimed per client only after a
  target-client test. The Claude Code channel push (the `mcp` delivery
  kind) is deferred until such a test shows it starts a turn.
