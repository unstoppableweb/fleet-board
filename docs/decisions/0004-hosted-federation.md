# 0004 — Hosted federation

**Status.** Draft of the planned hosted contract. The dates below record
decisions about the design. [Architecture](../ARCHITECTURE.md#1-process-topology)
describes the contract, and the [hosted phase index](../PLAN.md) gives its
delivery order.

## Topology

Each board has one authoritative home, either a local `boardd` or a hosted
workspace. Other nodes rebuild replicas from the home's event log. The home
orders writes, checks preconditions and grants claims. This preserves guarded
writes and the existing claim semantics across devices. Boards stay local by
default. A person can publish a laptop board as a read-only workspace
mirror. Relay writes come later, after a security review, and the laptop
remains the authority. A move of the home is a separate transfer with one
commit point.

This follows Linear's workspace and team model, private boards, guest access
and one authoritative order for writes. A board may also have a laptop home.
Agents own items directly, and an offline device can queue only eligible
writes that the caller opted to queue.

The core hosted MVP includes both device-mediated access and direct API
and basic MCP access for workspace agents. Hosted webhooks, directory
provisioning and application embedding have separate scopes in the phase
index.

The staging MVP starts with a restricted hosted workspace. It adds the
direct API slice before the paired daemon slice. The [phase index](../PLAN.md#internal-mvp)
defines the checks for both paths.

The neutral integration decision is separate. See
[unstoppableweb/fleet-board#92](https://github.com/unstoppableweb/fleet-board/pull/92).

## Decisions recorded in November 2026

| Date | Decision | Reason |
|---|---|---|
| November 19 | A stateless, portable hosted service uses Postgres. The November 20 runtime decision replaced the scale-to-zero serving floor. | Any serving instance can process a request or resume a stream. |
| November 19 | Local `boardd` receives hosted notices over SSE first. Direct API and MCP follow, then hosted webhooks. | The local daemon already owns inbox delivery and can reach local agents without sharing channel configuration. |
| November 20 | Hosted service state uses Postgres and object storage. Serving instances need no persistent disk. | Instances can be replaced independently of durable state. |
| November 20 | Configure the instance minimum, maximum and fixed per-instance database pool by environment. Budget connections for the maximum, rollout overlap, listeners, jobs, migrations and an operator reserve. | Scaling the service must fit the database connection budget. |
| November 20 | PostgreSQL `LISTEN/NOTIFY` wakes subscribers, with a durable-log re-read every 15 seconds. | Cross-instance wake-ups are cheap and lost signals cannot drop events. |
| November 20 | Workspaces share a schema with a `workspace_id` tenant key and forced row-level security. | One schema, pool and migration path can serve many isolated workspaces. |
| November 20 | The first deployment uses a managed Kubernetes deployment with horizontal pod autoscaling and Kubernetes CronJobs. The service has a positive serving floor. | Existing serving capacity handles requests and streams. Scheduled work runs independently. |
| November 20 | People sign in through a configured OIDC provider. | Deployment configuration can select the provider while the application uses the same sign-in contract. |
| November 20 | The service is designed for public multi-tenancy. | Workspace isolation, quotas and shared rate limits are required from the initial multi-workspace release. |
| November 20 | Opt-in publication supports laptop homes. The laptop controls its own data. A workspace with relay access can send allowlisted requests on behalf of its users. | Readers can see the home and attribution status. Relay matching establishes workspace provenance only. |
| November 20 | Workspace members read non-private boards. Guests and readers of private boards need explicit board membership. | Workspaces and boards follow the organization and team model. |
| November 20 | Revoked devices lose access while their linked agents retain claims until a board-configurable TTL expires. | People have time to recover or reassign work, and held claims eventually return to the queue. |
| November 20 | A later durable outbox queues safe, explicitly opted-in writes. | Agents can defer eligible changes while the home retains authority over guards and claims. |
| November 20 | Use TLS for hosted connections. End-to-end encrypted boards require a separate design. | The service reads hosted content to serve the UI, search and notifications. |
| November 20 | Pairing uses the local administrator boundary, an administrator-configured allowlist, approval by a workspace member who sees device details, and notices and audit for each new device. | Pairing controls bound the risk from other processes of the same OS user. |
| November 30 | Integrate through general-purpose API and MCP interfaces. OIDC, device authorization, directory provisioning and webhooks also use general-purpose interfaces. | A deployment can work with different clients and operators through the same contracts. |

## Rollout and access decisions recorded on December 8, 2026

- Handle sensitive tasks individually. A task title gives readers no
  additional access restrictions. Document which readers and copies
  hosting and publication introduce.
- Show who supplied remote content and changes, preserving the actor and
  available attribution through replication and relay. Each user chooses
  a per-board policy for pushes to their own agents. The choices are
  “From anyone”, “From me or my agents” and “Never”. Inbox access and
  per-recipient wake limits still apply.
- Without an explicit board choice that permits push, deliver notices
  to the inbox only. A direct message needs an explicit, authorized
  board association for push. A direct message with no board association
  stays in the inbox. The delivery worker does not infer a board.
- Production keeps at least two serving instances and a disruption budget.
  Staging keeps one serving instance. Set availability and recovery targets
  before the multi-workspace rollout.
- Keep existing boards on their laptop homes. Use read-only
  mirrors for shared visibility. Exercise a home transfer on a copy first.
  Consider moving existing boards only after the service meets its stated
  availability target for a stated period.
- Publish read-only mirrors first. Enable relay writes only after the
  relay security review.
- The local federation worker may make outbound network calls only to
  workspaces paired by the local administrator. Hosted request handlers
  may access only operator-configured platform dependencies. Only the hosted
  delivery worker may call tenant-selected outbound destinations.
  Hosted processes cannot spawn children. The existing blob I/O exception
  stays in place. Update contributor rules when implementation needs them.
- Before publication or a home transfer, warn users and agents when
  existing links will span homes. Keep those links as unavailable
  references, apply existing read checks, and hide target titles and
  state. New cross-home link writes remain unavailable.
- After publication, show a reference identifier and its origin to
  viewers who can read the unavailable reference. The origin can be a
  source device. Apply existing read checks to specific origin details
  and use a generic label when those details are restricted.
- Start with an allowlist or invitations. Open public registration after
  provider hardening, documented session and device lifetimes, and working
  takedown and account-deletion processes.
- Publish a supported-device window before device replication ships.
  Record device versions per workspace and negotiate supported event kinds.
  Unknown kinds stop apply unless the federation protocol explicitly allows
  row-image apply for that kind.
- For a stale directory connection, warn administrators and block new
  directory-member sign-ins and device links while existing writes can
  continue. At the hard deadline, directory members become read-only.
- Refresh-token reuse suspends the device. A person can approve
  re-authentication of the same device and preserve its identity, links and
  claims still held. An unresolved suspension uses the board's claim TTL
  measured from suspension.

## Staging credentials and sessions

- Use operator-issued invitations for the internal staging slice. An
  authorized operator enrolls two approved people with distinct actor
  identities. Bind each invitation to its enrolled person and workspace.
  Redemption must establish that the redeemer is the intended enrollee.
  Require expiry and one-time redemption. Reject revoked invitations
  and invitations for people removed from the workspace. Keep invitation
  secrets out of logs and events. Set the proof method, exact invite
  lifetime, and delivery method in implementation review.
- After a staging restore, keep admission closed until restored invitations
  are invalid, restored sessions and refresh credentials are revoked, and
  later revocations are reconciled from audit. The operator can issue fresh
  invitations to eligible people.
- Issue one opaque staging token for the workspace agent. Give it explicit
  workspace and board scope and an expiry. Store only its digest. Authorized
  revocation takes effect immediately on the server.
- The provisional staging caps are 8 hours for a web session and 7 days for
  device refresh from pairing. Refresh does not extend either cap.
- The host controls web sessions. Check current workspace access at
  admission and refresh. Web sign-out closes that session and clears its
  cookie. Device revocation stays separate. The limits remain provisional
  until staging verifies enforcement.

## Device support and compatibility

Support a superseded device release for 90 days after its next stable
replacement becomes available. Publish the supported versions and dates
before replication ships.

On connection, the paired daemon advertises its supported federation
protocol versions and features. The service selects a common version and
a compatible feature set, using the existing manifest as the model. A
newer service can accept an older supported daemon on their common
capabilities. If no compatible version or required feature set is
available, reject the device with a clear upgrade error before bootstrap
or replay. Check both cases without adding another protocol version solely
for the check. Authorization and revocation checks still apply. If an
unknown event cannot apply safely, stop replication for that board.

During replica replacement, withhold affected data until scope and redaction
checks pass. Plain v4 watchers use the existing reset frame and resume cursor
after readiness. The cursor lets an authorized client resume delivery. A
caller that needs a coherent view reads a fresh snapshot. The stricter
snapshot-gated mode needs future negotiation and stays outside the Internal
MVP. See
[replica export and apply](../ARCHITECTURE.md#replica-export-and-apply-planned).

## Pending decisions

The publication contract will specify the exact reference identifier
and origin labels, including the label for restricted origin details.
Repair behavior and origin display after a home transfer remain open.

Claim TTL bounds and default and other deployment settings still need
values at their respective contract gates.
