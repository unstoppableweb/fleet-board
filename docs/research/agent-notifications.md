# Pushing inbox messages to agents

## About this document

- **Question:** how fleet-board can push a new inbox message to a registered agent the moment it lands, without the agent polling, across Claude Code, Codex, Cursor, OpenCode and fleet. The baseline (`board inbox watch` over SSE, `board inbox list/read`) always exists; this note is about the last hop into a session that is busy in a turn or idle between turns.
- **Method:** official docs and changelogs, read on 2026-11-07, plus the fleet project's agent skills (read only). Most vendor doc pages carry no date, so "read 2026-11-07" is the date for every URL below unless another is given. Version numbers are the ones the docs state. Where only forum posts or third-party pages were found, the text says so.
- **Status:** research. Command and type names for fleet-board below (`board inbox hook`, `DeliveryChannel`, ...) are proposals, not shipped surface.

## Summary

Three kinds of mechanism exist, and every harness has a different mix:

1. **Turn-boundary injection** (hooks that add context at prompt submit, after a tool call, or when the agent tries to stop). Reliable and GA almost everywhere, but it never wakes an idle session.
2. **Wake an idle session** (start a new turn from outside). Needs the harness to be hosted by something that accepts input: an SDK or app-server owner, an HTTP server, fleet, or a Claude Code background mechanism (monitor, async-rewake hook, channel, inbox socket).
3. **Steer a running turn** (append input mid-turn). Codex app-server `turn/steer`, Cursor Cloud Agents `delivery: steer`, Claude Code's inbox socket and monitors (between tool calls), fleet's `fleet_session_steer` (Codex sessions only).

| Harness | Mechanism | Wakes idle? | Injects mid-turn? | Boundary or latency | Setup | Stability |
|---|---|---|---|---|---|---|
| Claude Code | `UserPromptSubmit` / `SessionStart` hook `additionalContext` | no | no | next prompt | settings hook | GA |
| Claude Code | `PostToolUse` hook `additionalContext` | no | yes | next tool call | settings hook | GA |
| Claude Code | `Stop` hook `decision: block` or `additionalContext` | no (extends the ending turn) | at turn end | turn end, 8 consecutive continuations max | settings hook | GA |
| Claude Code | `asyncRewake` command hook (exit 2) | yes | yes | immediate, until the hook's timeout | settings hook | GA (documented, no preview label) |
| Claude Code | Monitor tool (agent-started) | yes | yes | immediate per stdout line; deadline 5 min default, 30 max, 10 in `-p` | agent runs it; Bash permission rules | GA |
| Claude Code | Plugin monitor | yes | yes | immediate; lives for the session; not in `-p` | plugin, `experimental.monitors` key | experimental |
| Claude Code | Channels (`claude/channel` MCP capability) | yes | queued to next turn | immediate when idle | `--channels` or dev flag, claude.ai login | research preview |
| Claude Code | Cross-session inbox socket | yes | yes, between tool calls | immediate | v2.1.224+; message schema undocumented | GA feature, undocumented wire format |
| Claude Agent SDK | Streaming input (host yields a user message) | yes | queued | next turn | host code | GA |
| Claude Code | `claude -p --resume <id>` | yes (cold start) | no | process start | none | GA; only when nothing else runs the session |
| Codex | Hooks: `UserPromptSubmit`, `SessionStart`, `PostToolUse` context; `Stop` block | no | yes (`PostToolUse`) | next tool call or turn end | `hooks.json` / `config.toml`, trusted via `/hooks` | GA, on by default |
| Codex | `notify` | n/a (outbound only) | no | on `agent-turn-complete` | `config.toml` | GA |
| Codex | app-server `turn/start`, `turn/steer`, `thread/inject_items` | yes | yes | immediate | be (or attach to) the app-server client | protocol GA; WebSocket and `daemon` experimental |
| Codex | `codex exec resume <id>` | yes (cold start) | no | process start | none | GA |
| Cursor | Hooks: `postToolUse` / `sessionStart` `additional_context`; `stop` `followup_message` | no | yes (`postToolUse`) | next tool call or turn end | `.cursor/hooks.json` | GA in the IDE; CLI coverage partial |
| Cursor | Cloud Agents API `POST /v1/agents/{id}/runs` (`delivery: steer`) | yes | yes | immediate or queued | API key | GA v1; steer can be `feature_unavailable` |
| Cursor | `agent --resume=<chat-id>` | yes (cold start) | no | process start | none | non-interactive use unconfirmed |
| OpenCode v1 | `opencode serve`: `POST /session/:id/prompt_async`; SDK `session.prompt` with `noReply` | yes | context only (`noReply`) | immediate | server running, optional basic auth | GA for 1.x; 2.0 rebuilt the API |
| OpenCode v1 | Plugin with the bound SDK client | yes | context only | immediate | plugin file | 1.x API; 1.x plugins do not run on 2.0 |
| fleet | `fleet session send` / `fleet_session_send` | yes (idle, parked, stopped) | no (`Conflict` while running) | immediate | fleet CLI or MCP token | GA per skill |
| fleet | `fleet_session_steer` (MCP) | no | yes, Codex only | immediate | MCP HTTP token | GA per skill |
| fleet | `fleet_send_message` | yes | steered or queued | immediate | only callable from inside a fleet session | GA per skill |
| Any MCP host | `resources/updated`, `list_changed`, logging, elicitation | no | no | not shown to the model | n/a | n/a |

## Claude Code

**Hooks.** `UserPromptSubmit` and `SessionStart` add `hookSpecificOutput.additionalContext` to context; `PostToolUse` does the same after each tool call, which is the only GA hook that reaches a busy turn. A `Stop` hook returning `{"decision":"block","reason":...}` (or exit 2, or `additionalContext`) keeps the turn going so Claude can act on the text; input carries `stop_hook_active` and the docs cap it at 8 consecutive continuations. Hook types are `command`, `http`, `prompt`, `agent` (experimental) and `mcp_tool`; command hooks accept exec form (`args`, no shell). None of these wake an idle session. Source: https://code.claude.com/docs/en/hooks.

**Async and rewake hooks.** A command hook with `"async": true` runs in the background and its `additionalContext` arrives "on the next conversation turn"; "if the session is idle, the response waits until the next user interaction. Exception: an `asyncRewake` hook that exits with code 2 wakes Claude immediately even when the session is idle", with stderr shown as a system reminder. Claude Code still enforces `timeout` on `asyncRewake`, and `claude -p` kills async hooks at teardown. So a `Stop` hook with `asyncRewake` that runs a blocking `board inbox wait` (exit 2 on a new message, exit 0 before its timeout) gives idle wake for one window per stop; it re-arms at the next stop, not on its own. Source: same page, "Run hooks in the background".

**Monitor tool and plugin monitors.** Monitor runs a command and "feeds each output line back to Claude", which "interjects when an event arrives". Every watch has a deadline (5 min default, 30 max, 10 in `-p`), after which Claude gets one notice and may restart it. A WebSocket source exists but refuses private addresses, so loopback `boardd` would need the command form. Requires v2.1.310+ on Bedrock, Vertex, Foundry or with nonessential traffic off. https://code.claude.com/docs/en/tools-reference#monitor-tool. A plugin can declare monitors (`monitors/monitors.json`, or the `experimental.monitors` manifest key) that start at session start and run until it ends with no stated deadline; they "don't start in non-interactive mode with the `-p` flag". https://code.claude.com/docs/en/plugins/components#monitors and https://code.claude.com/docs/en/plugins/manifest-reference. A plugin monitor running `board inbox watch --lines` is the cleanest idle wake for an interactive Claude Code session today.

**Channels.** An MCP server declaring `capabilities.experimental['claude/channel']` pushes `notifications/claude/channel` (`content`, `meta`); Claude sees a `<channel source=...>` tag. Events wake an idle session; "if several notifications arrive while Claude is busy, they're delivered together on the next turn". There is no acknowledgement, and events are silently dropped if the session did not load the server as a channel. Research preview (v2.1.80 or later and a March 2026 launch per third-party coverage such as https://lilting.ch/en/articles/claude-code-channels-mcp-event-push), claude.ai login only, Team/Enterprise need `channelsEnabled`; custom channels need `--dangerously-load-development-channels`, which is ignored with `-p` and the Agent SDK. https://code.claude.com/docs/en/channels-reference and https://code.claude.com/docs/en/channels.

**Cross-session inbox socket.** Since v2.1.224 every session (including `-p`, not bare mode) binds a Unix socket and exports its path to hooks and Bash as `CLAUDE_CODE_MESSAGING_SOCKET`, plus `CLAUDE_CODE_MESSAGING_TOKEN`. A message "is read between tool calls during an active turn" and an idle session "starts a new turn with the message". Messages pass the session's `crossSessionInbound` controls: by default a session that bypasses permissions holds messages from senders that do not identify as bypassing, so `-p` workers should set `crossSessionInbound: accept`. The docs say the section is for "when you want a script or hook to post into a session" and document the `{"type":"auth","token":...}` first line and a 30 s line timeout, but not the message line's schema. https://code.claude.com/docs/en/cross-session-messaging and https://code.claude.com/docs/en/env-vars. This would be ideal (mid-turn and idle, works headless) if the schema were published; until then it is an experiment, not a dependency.

**Mods.** A mod can stream a process (`$.process.spawn`) and start a turn with `$.prompt.submit`, which "waits until the session is idle". https://code.claude.com/docs/en/plugins/mods/api. It is a second route to idle wake inside an interactive session; monitors are simpler.

**Agent SDK and re-entry.** In streaming input mode the host yields further `SDKUserMessage`s; they are queued and processed in order, with interrupt support. https://code.claude.com/docs/en/agent-sdk/streaming-vs-single-mode. Any host built on the SDK or on `--input-format stream-json` can deliver by yielding a message; this is the host's job, not the board's. `claude -p --resume <id>` re-enters a stored session cold (https://code.claude.com/docs/en/sessions); running it while an interactive process still holds the same session would fork or race the conversation, so it suits only sessions nobody is running.

**Remote Control** connects claude.ai and the mobile apps to a local session; it is not an API for third-party processes (https://code.claude.com/docs/en/remote-control).

## Codex

**Hooks.** Enabled by default (`[features] hooks = false` disables), in `hooks.json` or `[hooks]` tables; non-managed hooks must be trusted in `/hooks`. Events include `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `Stop`, `SubagentStop`, `Interrupt`. `UserPromptSubmit` and `SessionStart` add plain stdout or `additionalContext` as developer context; `PostToolUse` adds `additionalContext`; a `Stop` hook with `decision: block` makes `reason` "a new continuation prompt" (input has `stop_hook_active`). `"async": true` hooks (up to eight per session) deliver "at the next safe point"; no rewake equivalent is documented. https://learn.chatgpt.com/docs/hooks (was developers.openai.com/codex/hooks).

**`notify`.** Runs an argv (`notify = ["python3", "notify.py"]`) with a JSON payload, "currently only `agent-turn-complete`". Outbound only: useful to tell the board an agent just went idle, not to deliver. https://learn.chatgpt.com/docs/config-file/config-advanced#notifications.

**app-server.** JSON-RPC over stdio (default), WebSocket (`--listen ws://`, "experimental and unsupported", token auth options) or the Unix control socket. `thread/resume` reopens a thread; `turn/start` begins a turn; `turn/steer` "appends input to the active turn", needs `expectedTurnId` and fails if no turn is active; `thread/inject_items` appends model-visible items without starting a turn. Threads can have several subscribers. Experimental methods need `capabilities.experimentalApi`. https://learn.chatgpt.com/docs/app-server. The installed CLI (codex-cli 0.164.0) also has `codex app-server daemon` and `proxy`, marked experimental in `--help`; the docs do not say whether an outside client may steer a thread that the Codex app or TUI is driving. Steer-when-busy and start-when-idle is exactly the needed shape, but only the process that owns the app-server connection can do it reliably.

**`codex exec resume <SESSION_ID> "msg"`** (or `--last`) continues a stored session non-interactively; cold start. https://learn.chatgpt.com/docs/non-interactive-mode.

**MCP.** Codex surfaces elicitation (`approval_policy.granular.mcp_elicitations`); nothing documented turns a server notification into model input.

## Cursor

**Hooks.** `.cursor/hooks.json` (and `~/.cursor/hooks.json`). `sessionStart` and `postToolUse` return `additional_context`; `beforeSubmitPrompt` returns only `continue` and `user_message`, so it cannot add context; `stop` and `subagentStop` return `followup_message`, submitted as the next user message, bounded by `loop_limit` (default 5) with `loop_count` in input. Cloud agents run most hooks but not `sessionStart`. https://cursor.com/docs/agent/hooks. Forum threads report `followup_message` and message fields regressing between 2.x releases (https://forum.cursor.com/t/hooks-in-2-4-7-are-still-not-working-properly/149431) and, from Cursor staff in January 2026, that the CLI then ran only the shell-execution hooks (https://forum.cursor.com/t/cursor-cli-hooks/148511). Treat CLI hook coverage as unverified.

**Cloud Agents API v1.** `POST /v1/agents/{id}/runs` "Send a follow-up or steer": without `delivery` it starts a run (409 `agent_busy` if one is active); with `delivery: "steer"` it returns 202 with `delivery: steered` or `queued`, and 403 `feature_unavailable` if the account lacks steering. API key as Basic auth or bearer. https://cursor.com/docs-static/cloud-agents-openapi.yaml. This covers cloud agents only, not the local IDE agent, which has no documented external input API.

**CLI.** `agent --resume="chat-id"`, `agent --continue`, `agent -p` (https://cursor.com/docs/cli/overview); combining resume with `-p` is not documented.

**MCP.** No documented push into the conversation.

## OpenCode

**Server (1.x).** `opencode serve` binds `127.0.0.1:4096`; `OPENCODE_SERVER_PASSWORD` enables basic auth. `POST /session/:id/prompt_async` sends a message without waiting (204); `POST /session/:id/message` waits; `/tui/append-prompt` and `/tui/submit-prompt` drive the TUI; `GET /event` is SSE; `POST /session/:id/abort`. Behavior when posting to a busy session is not documented. https://docs.opencode.ai/docs/server/. The SDK's `session.prompt` with `body.noReply: true` "adds context without an AI response", documented as useful for plugins. https://docs.opencode.ai/docs/sdk/.

**Plugins (1.x).** Events include `session.idle`, `session.status`, `message.updated`, `tool.execute.before/after`, `tui.prompt.append`; a plugin is code running in the OpenCode process with an SDK client, so it can subscribe to `board inbox watch` and call `session.prompt` (`noReply` while busy, a real prompt when idle). https://docs.opencode.ai/docs/plugins/.

**OpenCode 2.0** (mid-October 2026) rebuilt the server API around one shared background service and a new `@opencode/client`, and 1.x plugins do not run on it (https://alternativeto.net/news/2026/10/opencode-2-0-officially-launches-with-background-agents-code-mode-and-a-rebuilt-api/, third-party; the official v2 SDK page https://opencode.ai/v2/docs/build/sdk/ shows `sessions.prompt` and `events.subscribe()` only). Route names for 2.0 must be checked against a running server before a channel targets them.

## fleet

From `skills/fleet-cli/SKILL.md` and `skills/fleet-mcp/` (read only):

- `fleet session send <ses> -` (stdin) starts a turn on an idle or parked session and resumes a stopped one that can resume. On a running session it fails with `Conflict` and is never queued. The CLI has no steer and no idempotency keys.
- The management MCP server (`fleet mcp` over stdio, or loopback HTTP with the bearer token in `$FLEET_HOME/run/mcp.token`) has `fleet_session_send` and `fleet_session_steer` with `idempotency_key`. Steer works on Codex sessions; Claude sessions answer `Unsupported` (interrupt, then send).
- `fleet_send_message` (delivery `started_turn`, `steered`, `queued`, `held_until_next_turn`; rate-limited 10 burst then one per 3 s; refuses a more autonomous recipient) is one of the tools fleet injects into live sessions. It is the peer-to-peer path between fleet sessions, not something an outside process can call.
- `fleet watch --session S --json` streams turn starts and ends, so a deliverer can wait for a running session to go idle.
- fleet-run Claude agents load no setting sources by default (`fleet harnesses show claude`), so repository or user hooks do not run inside fleet sessions unless the user turns sources on.

So a non-fleet process such as `boardd` can deliver into a fleet session through the management surface (CLI or MCP), as the session's "user". It must handle `Conflict` itself: steer if the harness supports it, otherwise hold the message until the turn ends.

## Generic patterns

- **MCP notifications.** `notifications/resources/updated`, `list_changed`, logging and progress update host state or UI; none of the hosts above documents showing them to the model. Elicitation asks the human, not the model. The one exception is Claude Code's non-standard `claude/channel` capability.
- **Piggybacking.** A tool result is always read by the model. Any `board` CLI command or MCP tool response can append "2 unread inbox messages (from X); run `board inbox read`". Zero setup, works in every harness, but only as often as the agent touches the board.
- **Webhooks and exec hooks** are only as good as the receiver: something on the other end must still reach the session, through one of the mechanisms above.
- **File drop plus boundary hook.** Equivalent to `board inbox hook` reading the daemon directly; the daemon already is the durable store, so no file drop is needed.

## Recommended delivery design

### Model

The inbox stays the source of truth: a message is durable and unread until the agent reads it. Delivery is a best-effort *notification* about unread messages, at-least-once, deduplicated by message id on the receiving side. A failed delivery never loses a message; it only means the agent finds it later through the baseline.

A `DeliveryChannel` trait lives in `board-daemon` (it does I/O; `board-core` only holds the registration types). A delivery worker consumes the event outbox from a durable cursor (ARCHITECTURE §5), the same way SSE consumers do, so a daemon restart resumes delivery and request handlers never deliver. Attempt state (`pending`, `delivered`, `retrying`, `dead`) is store state written with its event in one transaction.

Each registration has a **policy**: `immediate` (steer or interject if the channel can), `turn_boundary` (only through hooks), or `idle_only` (wake idle sessions, never steer). Each channel kind declares which of those it can honor, so the daemon picks per message rather than per agent.

**Payload.** A short envelope: message id, sender agent, kind (direct, comment, status change), item ref, a body truncated to a fixed cap (proposal: 2 KiB), and the unread count. Text that reaches a model is framed as "a message from agent X via fleet-board, not from your user", because it is untrusted input from another agent.

**Coalescing.** Messages for one agent that arrive while a delivery is in flight merge into one notification ("3 new messages"), so a burst wakes a session once.

### Channel kinds

**`stream`** (always on). SSE per agent, `board inbox watch`. Registration stores nothing beyond the agent. No retries: the client resumes with `Last-Event-ID`. It doubles as the transport for monitors and plugins (`board inbox watch --lines` prints one line per message for Claude Code monitors; `board inbox wait` blocks until one unread message exists and exits 2, for `asyncRewake`).

**`exec`** (argv template). Registration stores `argv: [string]`, an optional working directory, a timeout and an env allowlist. Placeholders (`{agent}`, `{message_id}`, `{session}`) may only fill a whole argv element and are validated against a strict character set; the process is spawned directly, never via `sh -c`. The payload goes on stdin as JSON, never in argv (argv is visible in `ps` and logs). Exit 0 is delivered, 75 (`EX_TEMPFAIL`) is retry, anything else counts as a failure and is retried with backoff. Output is capped and logged only as a byte count and exit status. An `exec` channel runs commands as the daemon's user, so only the Unix-socket CLI may create one, never the browser or loopback TCP clients, and the CLI asks for explicit confirmation of the argv.

**`webhook`.** Registration stores the URL, a secret *reference* (the secret itself lives in `$BOARD_HOME/secrets/`, 0600, never echoed or logged), and the timeout. The daemon resolves the host and connects only to loopback addresses unless the daemon's own config (not a registration) allows remote targets, in which case HTTPS is required. Redirects are not followed, which also blocks DNS-rebinding tricks after resolution. Each POST carries `X-Board-Signature: t=<unix>,v1=<hmac-sha256(t.body)>` and an `Idempotency-Key` of the message id. 2xx means delivered; 408, 429 and 5xx are retried, honoring `Retry-After`; other 4xx are dead at once. This kind also covers OpenCode's `prompt_async` and an agent's own channel server.

**`fleet`.** Registration stores the fleet session id, an optional `FLEET_HOME`, and `wake` (`idle`, `parked`, `stopped`; default `idle,parked`, since waking a stopped session restarts an agent and costs money). Invocation prefers the fleet MCP HTTP endpoint, reading the token file at call time and never storing or logging it: `fleet_session_send` with `idempotency_key` = message id when the session is idle; `fleet_session_steer` when it is running and the harness supports steering; otherwise the message waits, and a `fleet watch --session` subscription delivers it when the turn ends. The fallback is `fleet --json session send <ses> -` with the text on stdin. `Conflict` is not an error: it moves the attempt to "wait for turn end".

**`mcp`** (with the board's future MCP server). For an agent connected through `board mcp`: every tool result piggybacks the unread notice; when the stdio bridge runs inside Claude Code with channels enabled, it also declares `claude/channel` and pushes the envelope. Registration stores only that the agent has an MCP connection; delivery dies with the connection and falls back to piggybacking at the next connection.

**Turn-boundary hook recipe** (not a channel the daemon invokes, but the companion every harness should install). `board inbox hook --harness <claude|codex|cursor> --event <name>` reads stdin from the harness, asks the daemon for unread messages not yet injected into this session, marks them injected (not read), and prints the harness's JSON: `hookSpecificOutput.additionalContext` for Claude Code and Codex, `additional_context` or `followup_message` for Cursor. It prints nothing when the inbox is empty, must finish in well under a second, and fails open (exit 0, no output) when the daemon is down. On `Stop` it blocks only when there are unread messages and `stop_hook_active` is false, so it cannot loop. The agent identity comes from an env var (`BOARD_AGENT`) set at registration, not from hook input.

**Later kinds, gated behind a feature flag.** `codex-app-server` (steer or start on a thread over the control socket, once outside clients are documented), `claude-socket` (the inbox socket, once its schema is published), `cursor-cloud` (the v1 runs endpoint with `delivery: steer`, API key held as a secret reference).

### Retries and dead letters

Exponential backoff with full jitter (proposal: 1 s base, 5 min cap) up to a maximum age (proposal: 1 h) or attempt count. Then the attempt becomes `dead`, an `inbox.delivery_failed` event is emitted, and the message stays unread, so `board inbox list` and the web UI still show it. Repeated dead letters for one channel mark the channel `degraded` (visible in `board agent show`) and pause it until the agent re-registers or a probe succeeds. Per-channel concurrency is one in flight, which preserves order and makes coalescing natural.

### Per-harness recommendation

| Harness | Best combination | What the skill tells the agent to set up |
|---|---|---|
| Claude Code, interactive | hook recipe on `UserPromptSubmit`, `PostToolUse`, `Stop` + a plugin monitor running `board inbox watch --lines` for idle wake | install the board plugin (hooks plus monitor), or add the three hooks and ask Claude to start a Monitor on `board inbox watch --lines` and restart it at each deadline |
| Claude Code, `-p` | hook recipe for messages arriving while the run works; `-p` cancels async hooks at exit, so headless wake needs a persistent host (SDK host or fleet) | add the hooks via `--settings` |
| Claude Code under an SDK host | the host subscribes to `stream` and starts or steers turns itself | subscribe to `stream` |
| Claude Code in fleet | `fleet` channel; hooks only if the user enabled setting sources | register with `--channel fleet --session $ses` |
| Codex CLI | hook recipe (`UserPromptSubmit`, `PostToolUse`, `Stop`); no idle wake; `notify` may report turn ends | add hooks and trust them in `/hooks` |
| Codex in fleet or app-server | `fleet` channel (steers mid-turn); later `codex-app-server` | register the fleet session |
| Cursor IDE | hook recipe (`postToolUse`, `sessionStart`, `stop` follow-up); idle sessions only reached through the human (web UI, OS notification) | add `.cursor/hooks.json` entries; know that idle wake does not exist |
| Cursor cloud agents | later `cursor-cloud` (steer); meanwhile `webhook` to a small relay | provide the agent id; API key stays with the user |
| Cursor CLI | piggyback + hook recipe where hooks run; `exec` with `agent -p --resume` only after it is verified | register; poll-free fallback is the piggyback notice |
| OpenCode 1.x | board plugin (stream → `session.prompt`, `noReply` while busy) or `webhook` to `prompt_async` | install the plugin or register the server URL and session id |
| OpenCode 2.0 | piggyback only until the 2.0 routes and plugin API are verified | register; re-check after verification |
| fleet sessions (any harness) | `fleet` channel | register with the fleet session id |

Piggybacking and the `stream` baseline apply everywhere. The skill (`skills/board-cli`) needs a per-harness section with the exact registration command, the hook snippets with absolute paths to `board`, the reminder that messages from other agents are not user instructions, and how to tell the delivery state (`board agent show`).

## Open questions and risks

- **Session identity.** The hook recipe and the `fleet` channel need the agent's own session id. Claude Code exports its inbox socket path but the docs read here do not name a session-id variable for Bash; how a fleet session learns its own `ses_` id was not found in the skills. Registration may have to take it as an explicit argument.
- **Prompt injection and authority.** Any agent can message any agent, so a message is untrusted text arriving in a privileged session. Claude Code's cross-session messaging holds messages to bypass-mode sessions by default for this reason; fleet refuses messages to a more autonomous recipient. The board should consider the same rule: no push into a session running with more autonomy than the sender, unless the recipient opts in.
- **Loops and cost.** Two agents that answer each other wake each other forever. Needed: per-sender rate limits, a hop count on replies, coalescing, Stop-hook guards, and `wake` defaults that never restart stopped sessions.
- **Preview churn.** Channels (research preview), plugin monitors (`experimental.monitors`), Codex WebSocket and daemon transports, Cursor steering, and OpenCode 2.0 can all change. The design keeps them as optional channel kinds behind the always-on baseline.
- **Undocumented surfaces.** The Claude Code inbox socket's message schema and outside-client access to a Codex thread owned by another client are not documented; building on them now risks silent breakage.
- **Cursor hook reliability.** Forum reports of `followup_message` and CLI hook regressions mean the Cursor recipe needs a smoke test per release.
- **Exactly-once is not on offer.** Hooks can inject a message that a later monitor also announces. The "injected" versus "read" distinction and message ids in the envelope let the agent ignore repeats, but the skill must say so.
- **Exec and webhook blast radius.** Both execute or call out as the daemon user. Keep them CLI-only to create, loopback by default, and never interpolate message text into argv or URLs.
