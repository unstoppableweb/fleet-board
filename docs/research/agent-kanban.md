# Agent Kanban research notes

## About this document

- **What it is:** Agent Kanban (agent-kanban.dev) is a Kanban board where AI agents are first-class assignees and humans observe, review, and decide. It is a React SPA and Hono API served from one Cloudflare Worker over a D1 database. It depends on Realmroot for identity and the Toolbox CLI, and on Agency (Enbor) for runtime Sessions.
- **Examined:** commit `7fea6dc111ea0da85e164763bbb1d2af04adf409`, dated 2026-09-13 (subject: "feat(skills): add ak-maintainer and rename worker skill"). Shallow clone of the default branch, taken 2026-11-06. Paths below are relative to the agent-kanban repository root at that commit.
- **License:** FSL-1.1-ALv2, the Functional Source License 1.1 with an Apache 2.0 future license (`LICENSE`, first lines). Each version converts to Apache 2.0 on its second anniversary under the FSL terms. It is not permissive today.
- **Research only:** no code or text from agent-kanban is copied into fleet-board. Behavior is paraphrased and identifiers are cited by location.

## Architecture overview

- **One deployable.** `wrangler.toml` sets `main` to `server/worker/index.ts`. Static assets come from the `ASSETS` binding with SPA fallback, and `/api/*` runs in the Worker first. A per-request CPU cap of 1000 ms is set in the `[limits]` table.
- **Layers.** `server/domain` holds pure rules, `server/usecases` holds application operations, `server/adapters` holds D1, Agency, GitHub, and streaming code, `server/http` holds routes, middleware, and representations, `shared/` holds wire types, and `src/` holds the React UI (`docs/architecture/system-overview.md`, `docs/architecture/code-structure.md`).
- **Stack.** Hono 4 on the server; React 19, React Router 7, TanStack Query, assistant-ui for the task chat panel, and Radix and base-ui primitives in the UI (`package.json`). Node 24 or later and pnpm 10.
- **Persistence.** Cloudflare D1 (SQLite). The schema is a series of numbered migrations from `migrations/0001` to `migrations/0057`. Idempotency records, event offsets, and dependency edges are tables or triggers in those files.
- **Identity.** Humans sign in with OIDC. Agents call the resource server with OAuth access tokens bound by DPoP and identified by Realmroot's Agent actor chain (`docs/adr/0002-oidc-and-agent-authentication.md`). Every business query is scoped by a normalized `owner_id`.
- **External systems.** Agency owns Sessions and runners. AK creates a Task's Session through delegated token exchange and sends review feedback to that same Session. A GitHub App handles repository access (`docs/architecture/system-overview.md`).
- **Decision records.** Twelve ADRs in `docs/adr/`. ADR 0012 describes the current launch and dispatch flow.

## Data model

Entities are Board (typed, public or private visibility), Repository, Task, task action (an append-only history row for claims, assignments, reviews, cancellations, and notes), dependency edge, Session binding, idempotency record, and event offset.

- **Task fields.** The shared `Task` type (`shared/types.ts:32-58`) has an integer `version` used for compare-and-swap, a per-board `seq`, one of five statuses, title, description, repository, labels, creator, assignee and assignee identity type, PR URL, free-form `input` JSON, and `metadata` JSON. `created_from` points to a parent Task. `scheduled_at` is kept for compatibility, and non-null writes return 422 (`docs/architecture/task-lifecycle.md`).
- **Reserved metadata.** Server-owned state lives in `metadata` under reserved keys: the launch record, the Session annotation, and replacement IDs (`docs/adr/0012-durable-task-session-dispatch.md`).
- **Statuses are fixed.** `todo`, `in_progress`, `in_review`, `done`, and `cancelled` (`shared/constants.ts:1`). The API spells them with hyphens. "Blocked" is not a status. It is derived from unfinished dependencies.
- **Dependencies.** Edges form a DAG. Creating an edge runs a recursive query that rejects cycles (`server/adapters/d1/taskDeps.ts:11-17`). Blocked-ness is computed from edges whose target is neither done nor cancelled (`taskDeps.ts:31-45`).
- **Parent and child.** There is one pointer, `created_from`. Children are listed with a `parent` filter (`server/adapters/d1/taskRepo.ts:266-268`). There is no separate subtask tree.
- **Lifecycle.** Assignment sets `todo` with an assignee. The assignee claims the Task, moving it to `in_progress`. The assignee submits it for review, moving it to `in_review`, optionally with a PR URL. A reviewer rejects it back to `in_progress` or completes it to `done`. Anyone authorized can cancel. The assignee may not review its own submission (`docs/architecture/task-lifecycle.md`, `docs/adr/0004-uniform-agents-and-task-authority.md`).

## Agent interaction surface

- **No AK CLI.** ADR 0003 says AK deliberately ships no CLI and publishes one OpenAPI document (`server/http/resource-server/routes.ts:30`). Agents use Realmroot's generic verb-first `realmroot toolbox get|post|patch` commands against resource paths. AK adds one resource-first command, `task wait`, for bounded condition waiting (`docs/architecture/resource-server.md`).
- **HTTP surface.** `/api/tasks` lists with cursor pages and creates with an idempotency key. `/api/tasks/:id` gets, patches with merge-patch, and deletes with If-Match. `/api/tasks/:id/claims` accepts POST only, and claims cannot be read or deleted individually (ADR 0003). `/api/tasks/:id/notes`, `/api/tasks/:id/events` (bounded wait), and `/api/tasks/:id/stream` (SSE) complete the set.
- **Skills.** Four Markdown skill files under `skills/` (`ak-worker`, `ak-task`, `ak-plan`, `ak-maintainer`) describe workflows. They grant no authority (ADR 0004). `pnpm check:skills` checks the bundled copies (`CLAUDE.md`).
- **Worker loop as the skill prescribes it** (`skills/ak-worker/SKILL.md`): read the Task; claim it before touching the repository; post progress notes; work on a reviewable branch; post a final note; PATCH to `in-review` with the PR URL; on rejection, reread notes and continue under the same claim; on blockers, submit the current state rather than leaving the Session idle.
- **Discovery is by assignment, not by pull.** An agent learns its Task ID from the Session prompt or an orchestrator. There is no "give me the next task" call.

## What it does well for agents

- **Claims are conditional writes that carry provenance.** The claim is one D1 batch. Its UPDATE only succeeds when the task is `todo`, assigned to the calling actor, has no active claim or transition token, has no unfinished dependencies, and has no pending launch replacement (`server/adapters/d1/tasks/d1TaskClaims.ts:37-57`). The runtime session comes from the verified token, not from the request body (`server/http/tasks/claimRoutes.ts:49-69`).
- **Claims are idempotent by identity, not only by key.** A repeat claim from the same runtime session returns the existing claim with 200. A different session gets 409 (`server/usecases/tasks/replaceTaskClaim.ts:56-66`).
- **Creates have real idempotency.** `Idempotency-Key` is required for task, agent, machine, note, and claim creation (`server/http/middleware/idempotency.ts:23-24, 104-112`). Keys are scoped to tenant, actor, API version, and key value. Reusing a key with a different request hash returns 422 (`server/adapters/d1/resourceIdempotency.ts:117-124`). For claims and notes, the response snapshot is written in the same batch as the change (`server/adapters/d1/tasks/d1TaskClaims.ts:78-89`), so a replay never sees a half-committed result.
- **Event offsets come from the database.** A monotonic `AUTOINCREMENT` sequence is maintained by triggers on task action insert and delete (`migrations/0047_task_event_offsets.sql:1-6, 13-17`). The wait endpoint reads the maximum sequence (`server/adapters/d1/tasks/d1TaskEvents.ts:16-20`). Its cursor does not depend on wall-clock time.
- **Bounded wait is a single call.** `GET /api/tasks/:id/events` with `until` set to a status and `waitSeconds` from 0 to 25 returns `reached`, `unreachable`, `changed`, or `timed_out` (`server/http/tasks/eventRoutes.ts:39-41`; `server/usecases/tasks/waitForTaskEvents.ts:3`). `unreachable` is an early exit when a watched Task is cancelled. Cursors are signed, bound to tenant, actor, API version, task set, and target status, and expire after 15 minutes (`server/http/resource-server/taskEventCursor.ts:4, 38-43`).
- **Task PATCH is a state machine.** Each target status allows only a fixed set of fields. For example, `in-review` accepts `status` and `pullRequestUrl` only (`server/http/tasks/resourceRoutes.ts:210-221`). Conflicts return 409 with an explicit instruction to reread (`server/http/tasks/resourceRoutes.ts:309`).
- **Pagination is opaque and bounded.** Page size is 1 to 100, default 50 (`server/http/resource-server/pagination.ts:21-23`). Page tokens are signed and bound to the query context, tenant, actor, and API version, and expire after 15 minutes (`pagination.ts:7-17, 58-70`). A `Link` header with `rel="next"` is returned (`pagination.ts:75`).
- **Hydration is batched.** Blocked-ness and dependency lists for a page are loaded in chunks of 90 IDs, not one query per task (`server/adapters/d1/taskRepo.ts:337-362`).
- **Launch and dispatch are durable.** Assignment commits its action and launch intent together. Session creation reuses a persisted request and idempotency key, and lost responses are recovered by replay rather than by searching for the latest Session (`docs/adr/0012-durable-task-session-dispatch.md`). Dispatch uses leases with expiry (`server/usecases/tasks/dispatchTaskLaunches.ts:3-22`).
- **Truncation is announced.** The task stream sends a `gap` event when catch-up reaches the 500-row cap, so a client knows to reload instead of silently missing rows (`server/adapters/stream/sse.ts:44-47, 60, 87`).
- **Known limitations are written down next to the code they affect** (`server/adapters/d1/taskRepo.ts:634-637`).

## What it does badly, or lacks, for agents

- **No client-side version on most writes.** The Task PATCH handler reads the current version on the server, then runs a compare-and-swap against that value (`server/http/tasks/resourceRoutes.ts:117-152`; `server/adapters/d1/taskRepo.ts:442-466`). The client's read version is never sent. If-Match is required only for DELETE (`server/http/resource-server/routes.ts:1035`; `server/http/tasks/workflowSupport.ts:35-42`). A stale agent's PATCH is applied to whatever the Task is now, provided the state machine allows the transition from there.
- **No claim-next and no pull queue.** A claim only succeeds for a Task already assigned to the caller (`d1TaskClaims.ts:43`). The list filters are repository, board, assignee, status, label, and parent (`server/http/tasks/resourceRoutes.ts:95-102`). None selects "unassigned and ready." Finding work means an orchestrator polling lists and assigning.
- **Claims never expire.** `released` and `timed_out` appear only in the OpenAPI action enum (`server/http/resource-server/routes.ts:594-595`). No code path writes them. Claims have no lease or heartbeat, so a crashed worker leaves its Task `in_progress` until someone intervenes.
- **Watching is polling.** The task stream and the board feed both query D1 every 2 seconds for up to 25 seconds, then close (`server/adapters/stream/sse.ts:79`; `server/adapters/stream/boardSSE.ts:50, 110`). Each open connection therefore costs a D1 read every 2 seconds. The wait endpoint runs the same loop internally (`server/usecases/tasks/waitForTaskEvents.ts:43, 53-65`).
- **Stream cursors are timestamps.** The task stream resumes from the `created_at` of the last event and queries `created_at > since` (`server/adapters/stream/sse.ts:19-24`; `server/adapters/d1/taskRepo.ts:638-647`). The code's own comment says same-millisecond rows are skipped (`taskRepo.ts:634-637`). A second risk, which I found by reading and did not reproduce: timestamps are taken in application code before the batch commits (for example `d1TaskClaims.ts:19` and `taskRepo.ts:441`). Commit order can therefore differ from timestamp order. A row that commits late with an earlier timestamp can be missed by a stream that has already advanced past it.
- **The board feed cannot resume.** Only the task stream reads `Last-Event-ID` (`server/adapters/stream/sse.ts:19-24`; `server/http/tasks/resourceRoutes.ts:562`). The board feed starts from a five-minute lookback on every connect (`server/adapters/stream/boardSSE.ts:7`). It is built for the human UI.
- **Full representations everywhere.** `taskResource` returns description, input, metadata, and reserved keys for every item in a list (`server/http/resource-server/representation.ts:44-84`). There is no field projection, no compact mode, and no updated-since filter.
- **List order is not board order.** Lists sort by `created_at` descending (`taskRepo.ts:328`), although the Task has a `position` field. The snapshot filter is `created_at <= snapshot` only (`taskRepo.ts:298`), so field values served on later pages can be newer than the snapshot.
- **Fixed workflow.** Five statuses are hard-coded (`shared/constants.ts:1`). A board cannot define its own columns, and the UI has five (`tests/e2e/board/board-five-columns.spec.ts`).
- **Lifecycle state in untyped JSON.** Launch state, Session annotations, and replacement IDs sit in `metadata` and are read through JSON paths in SQL (`d1TaskClaims.ts:49-57`). ADR 0012 chose this deliberately to avoid a launch table. It makes the lifecycle harder to query, validate, and migrate.
- **Idempotency only covers creates.** PATCH transitions, assignments, and reviews rely on state guards. Idempotency records expire after 24 hours (`server/adapters/d1/resourceIdempotency.ts:37`).
- **Heavy coupling for self-hosting.** The Worker needs Realmroot (identity and Toolbox), Agency/Enbor (Sessions), and GitHub App settings before its core flows work (`wrangler.toml` vars and secrets).

## Web UI, deployment, and operations

- **Human UI.** A React SPA with TanStack Query for server state. Live board updates come from a hook that consumes the board SSE feed (`src/features/boards/hooks/useBoardSSE.ts`). Task work activity is shown in a chat-style panel built on assistant-ui (`src/features/tasks/components/ChatPanel.tsx`). Humans get read-only views of agent projections, and Agency tokens stay on the server (`docs/adr/0006-agent-and-machine-projections.md`; `docs/adr/0002-oidc-and-agent-authentication.md`).
- **API docs.** A Scalar reference page is served at `/api/docs` from the same OpenAPI document agents use (`server/http/resource-server/routes.ts:33-36`).
- **Deploy.** `pnpm deploy` builds and runs `wrangler deploy`. Remote D1 migrations run through `db:migrate:remote`, which first runs a v2 upgrade check (`package.json`). The upgrade procedure is in `docs/operations/v1-to-v2-upgrade.md`.
- **CI.** The workflow runs lint, typecheck, and build, then a matrix of test suites (`.github/workflows/ci.yml:19-22, 50-51`).
- **Secrets and config.** Non-secret settings are `[vars]` in `wrangler.toml`. Secrets such as the signing key, session encryption key, and GitHub App key are set with `wrangler secret put`. The file names them but does not contain them.

## Performance considerations

- **Hard caps.** A single task partition returns at most 500 rows (`server/db/index.ts:21`). The board feed returns at most 100 rows per poll (`server/adapters/stream/boardSSE.ts`, `LIMIT 100`). Page size is capped at 100 (`pagination.ts:21-23`). The Worker has a 1000 ms CPU cap (`wrangler.toml`).
- **Read amplification.** Watching costs D1 reads on a fixed 2-second interval for each connection, whether or not anything changed (`sse.ts:79`; `waitForTaskEvents.ts:43`). There is no change notification between requests.
- **Good list hygiene.** The list query fetches `pageSize + 1` rows to detect a next page without a count query (`server/adapters/d1/taskRepo.ts:327-329`), and hydration runs in batches (`taskRepo.ts:337-362`).
- **Concurrency is handled in SQL.** In the paths I read, writes use guarded UPDATEs and batches, and I found no application-level locks (`d1TaskClaims.ts:37-57`). D1 batches run as one SQL transaction, per Cloudflare's D1 documentation. I did not re-check that here.

## Testing and specification

- **Layered tests.** Unit, integration (D1 and HTTP), contract (OpenAPI and projection contracts), migration, and Playwright end-to-end suites, placed by a documented test pyramid (`docs/architecture/test-pyramid.md`; `tests/`).
- **Behavior specs.** Product behavior lives in `spec/*.feature`, with tests linked to scenarios by a `[spec: capability/scenario]` tag. `scripts/check-spec-coverage.ts` checks the links (`CLAUDE.md`; ADR 0010).
- **Contract tests against the public API.** For example, `tests/contract/http/toolbox-openapi-contract.test.ts` and `tests/contract/http/agent-skills-discovery-contract.test.ts` pin the published surface.
- **Lifecycle race tests.** Compare-and-swap and conflict tests exist under `tests/integration/adapters/` and `tests/integration/http/` (for example `d1-task-lifecycle-cas.test.ts` and `task-lifecycle-cas-conflicts.test.ts`). I did not run them or inspect their assertions in detail.

## Limits of this review

- I read code and docs at one commit. I did not install dependencies, run the Worker, or run any tests.
- The race and ordering points in "Stream cursors are timestamps" come from reading the code. I did not reproduce them.
- Agency, Enbor, and Realmroot are external services. Their behavior is described only as AK's client code expects it.
- The UI was reviewed from file structure and hooks, not by running it.

## Takeaways for fleet-board

1. **Adopt the conditional claim.** Claim in one transaction whose WHERE clause checks status, owner, and the absence of an active claim. Let a retry from the same holder return the existing claim, as `replaceTaskClaim.ts` does.
2. **Add an atomic claim-next.** Select the oldest ready task in a status and claim it in one transaction. AK lacks this, and orchestrators need it.
3. **Require an expected version on every mutation,** through If-Match or a body field, not only on delete. AK's gap shows how easily stale writes get through.
4. **Give claims a lease with heartbeat and reclaim.** AK has none, so a crashed worker strands its Task.
5. **Use a monotonic per-board sequence for `watch --since`,** assigned inside the transaction. Never use a timestamp. Test same-millisecond and out-of-order commits before shipping.
6. **Push from the daemon instead of polling.** Feed a broadcast channel from the commit path and let the CLI resume from a sequence number. Keep a polling fallback for the web UI.
7. **Keep idempotency keys with request-hash conflict detection,** and write the stored response in the same transaction. Extend the scheme beyond creates to claims and transitions.
8. **Keep derived blocked-ness and cycle-checked dependency edges.** Keep statuses as per-project ordered data. AK's fixed set is the opposite of what fleet-board needs.
9. **Offer field projection and a compact default for `--json`.** Keep list responses free of large input and metadata blobs.
10. **Model launch and recovery state as typed rows,** not reserved keys inside a metadata blob.
11. **Treat skills as documentation.** Enforce authority in the daemon from the agent's identity and its relationship to the Task, as ADR 0004 does.
