# fleet-board plan

## Hosted federation

The [hosted federation decision](decisions/0004-hosted-federation.md) and the
[architecture contract](ARCHITECTURE.md) describe planned behavior. The
phase labels below apply within the hosted work. Its storage foundation is
fleet-board Phase 15.

### Core hosted MVP

The core hosted MVP includes shared workspaces, device replicas with SSE
delivery to local daemons, and Phase 07 direct API and basic MCP for
workspace agents. Phase 07 follows the hosted workspace and device phases.
MCP Events, MCP Tasks, MCP webhooks and MCP-specific OAuth remain outside
the core hosted release. See [ADR 0002](decisions/0002-mcp-interface.md)
for the existing MCP interface contract.

#### Internal MVP

1. **Phase 01.** Define staging access, agent credentials and the device
   contract for one board. Keep device and agent identities separate.
2. **Phases 02 and 03a.** Set up Postgres and object storage. Serve the web
   UI for one restricted staging workspace with one hosted board. An
   authorized operator enrolls two approved people with separate actor
   identities. Each person signs in with an operator-issued, one-time
   invitation. This slice has no SSO. Restore a backup from before an
   invitation was redeemed. Check that admission stays closed until
   restored invitations are invalid and session and audit reconciliation
   completes. Check that the old invitation fails and that the operator
   can issue a fresh invitation to an eligible person.
3. **Phase 07 direct API slice.** A workspace agent uses one opaque token
   scoped to the staging workspace and board. The agent finds and reads a
   task and posts an attributed comment through the hosted API.
4. **Phase 04 paired daemon slice.** The local administrator pairs one
   daemon with the allowed staging endpoint. A person approves the device
   through the OAuth device flow. The OS keychain holds the device key and
   refresh token. The link binds the local agent to that person and board.
   The daemon opens outbound `/fed/v1` HTTPS. It loads a board snapshot
   and follows board and linked-inbox changes over SSE. It resumes from
   saved cursors. The agent uses the local CLI to list and show tasks, add
   comments and read its inbox. The daemon forwards comments online. The
   hosted home checks access and records the actor. The existing local
   delivery worker pushes supported mentions and direct messages. It
   applies each user's board push choice and the recipient's wake limits.
5. **Staging acceptance.** Two enrolled people with distinct identities
   and both agents use the same board. The first person creates a task.
   Both agents read it before they comment. The workspace agent uses the
   direct API. The linked agent uses the local CLI through the paired daemon.
   Check that the second person sees both comments and their authors.
   Check inbox delivery. Use one configured `fleet` channel to check push
   for a mention and a direct message with an explicit, authorized
   association to the staging board. Set an explicit board choice that
   permits both pushes. Change the choice before a queued notice dispatches.
   Check that the worker uses the current choice.
   Check inbox-only delivery when no board choice exists and when a
   direct message has no board association. Check reconnect and revocation.
   Check that the service denies unprovisioned access and reads outside
   credential scope. Check that it rejects invitation reuse, revoked
   invitations, and invitations for people removed from the workspace.
   Check that redemption fails when the redeemer is not the intended
   enrollee.
   Check that admission and refresh reject revoked workspace access.
   Check that web sign-out clears the cookie and that the host rejects
   refresh for that session. Check that the paired device remains authorized.
   Check that an approved session with workspace access can approve device
   pairing. Check that a session without workspace access cannot approve it.
   Check that device revocation stops reads and notice delivery.
   On staging, check an older supported daemon against a newer
   service. Check that a device with no common version receives an
   upgrade error before bootstrap or replay.

Phase 04 contract checkpoints for staging:

- The replica owners check that an incomplete replacement exposes no
  affected data or cursor that skips the replacement. Check that an
  authorized fresh read sees the installed snapshot after readiness.
- Keep a v4 watcher connected during replacement. Check that it receives
  a reset before any later affected event. Reconnect from the old cursor
  and check that it resets, including when the first stream closed before
  sending the reset. Reconnect from the ready cursor and check that later
  authorized events arrive without another reset for that replacement.
  Check the view-refresh warning and that plain v4 never requires the
  future snapshot-gated mode.
- Retry confirmed keyed writes before and after replacement. Check that
  an assigned cursor stays stable. Check that a result without one uses
  its applied event cursor or the boundary of a covering snapshot on the
  same board and lineage. Check denial after access loss and that unknown
  coverage supplies no success cursor.
- Check stale attachment paths and shared blob references. A stale path
  cannot return bytes. A valid reference keeps its bytes. Check that
  pending erasure survives failure and rechecks references before retry.
- Check linked and unlinked reads on imported data, including lists,
  lookups and attachment bytes. Check that denied or unknown scope blocks
  reads and that confirmed grant loss blocks buffered output. Check that
  native board access follows its existing rules.
- The local delivery owners define where the person sets the push choice
  and how the worker reads it. Review this contract before enabling push.
- The local delivery owners define the count, interval, and behavior when
  the recipient reaches the wake limit. Approve the policy before enabling
  push. In an isolated Phase 04 test, reach the shared limit across senders
  and channels. Check the next push and continued inbox access.
- The device pairing and hosted authorization owners define the approval
  and recovery path at the device refresh cap. Approve this path before
  enabling the paired daemon on staging. Check expiry and recovery during
  staging acceptance.

Use the release process of the infrastructure repository. Review each
staging Terraform plan for unintended changes. Before each staging
Terraform apply, get separate approval from the owner who authorizes
staging infrastructure changes. The later
core release includes final sign-in, production, broader workspace and
device use, and basic MCP.

#### Core hosted phase dependencies

The table gives the dependencies for the full phases. Section numbers
refer to the architecture contract.

| Hosted phase | Planned scope | Depends on | Contract and checks |
|---|---|---|---|
| 01 | The hosted contract and decision record. | The recorded design decisions, including the bounded I/O limits | Review ADR 0004 and the architecture against the recorded decisions. |
| 02 | Postgres behind `Store` and object storage behind `BlobStore` (fleet-board Phase 15). | 01 | §§2, 5, 6, 10. Check store and blob conformance, tenant isolation, concurrent writes, migration upgrades, and upload and collection races. |
| 03a | A stateless hosted service on staging, with a shared workspace and a hosted web UI. | 02 | §§4, 5, 8, 9. Check invitation admission, session access, stream resume on another instance, and staging restore. |
| 03b | Multi-workspace tenancy, quotas and admission controls. Start with an allowlist or invitations. | 03a | §§6, 8–10. Check tenant isolation on every read and write surface, concurrent quotas, and the public registration gates below. |
| 04 | Device pairing and links, a consistent board snapshot followed by replication, forwarded writes and SSE notices to local daemons. | 03b | §§3–7, 9. Check scoped pairing, refresh and revocation, snapshot bounds, replay, redaction, claim release, and the per-board push choice. |
| 07 | Direct API and basic MCP for workspace agents, reusing hosted dispatch and authorization. | Full 04 | §§1, 4, 7–9 and ADR 0002. Check workspace and credential scope, revocation, attribution, and consistent authorization and claims across the API and MCP. |

Phase 01 closes when the architecture and decision record are merged,
the later phases name the wire contracts they implement, and
the decided contract requirements are recorded and reflected in the
affected phases.

### Follow-on phases

| Hosted phase | Planned scope | Depends on | Contract and checks |
|---|---|---|---|
| 05a | Publish laptop-home boards as read-only workspace mirrors. Warn about links that will span homes and preserve them as unavailable references. Specify the reference identifier and access-checked origin labels shown after publication. | 04 | §§1, 4–6, 9. Check that the mirror refuses writes. Check snapshot bounds, origin access checks, and redaction after unpublish. |
| 05b | Enable writes through the relay after its security review. | 05a and the relay security review | §§4, 7, 9. Check board and method scope, authorization order, provenance, result lookup, and retries that apply once. |
| 06 | Opt-in offline outbox for eligible writes and attachment upload through replicas. | 04 | §§4–7. Check guarded replay, transaction boundaries, refusal and expiry notices, and cleanup when access ends. |
| 08 | Signed hosted webhooks driven by a durable delivery queue. | 07 | §§4, 8, 9. Check outbound destination restrictions, private worker access, signatures, and delivery retries. Check that dispatch waits for reconciliation after restore. |
| 09 | Operational hardening and scale, including key-bound access and retention. | 04 through 08, with the relay security review moved ahead of 05b | §§5, 6, 8–10. Check key proofs and replay rejection, tenant isolation through the pool, shared limits, and access and redaction after retention or restore. |
| 10 | Transfer an existing board's home while preserving its identifiers. Warn before transfer and preserve links that span homes as unavailable references under existing read checks. Exercise the transfer on a copy first. | 05b | §§1, 4–7, 9. Check that one home accepts writes through failures and retries. Check identifier retention and access to unavailable references. |
| 11a | Workspace directory provisioning through SCIM, including stale-directory access rules. | Full 07 | §§3, 9. Check role and membership changes, access removal, stale-directory limits, and audited closure. |
| 11b | General-purpose account webhooks and a workspace provisioning API. | 11a and 08 | §§4, 8, 9. Check scoped provisioning access, signed events, retry safety, and recovery after restore. |
| 12 | A start, attach and pairing contract for applications that embed `boardd`. | The local-only portion is independent. Pairing depends on 04. | §§1, 4, 9. Check that two launches use one daemon. Check start and attach compatibility and preserve the pairing access checks. |

Before the multi-workspace rollout, set availability and recovery targets
and use them to select the deployment topology and database tier. Public
registration requires provider hardening, a published session and device
lifetime policy, and operational takedown and account-deletion processes.
Before device replication ships, publish the supported versions and dates
for the 90-day support window. Check that an older supported device can
bootstrap or resume with a newer service using their common capabilities.
Check that a device with no compatible version gets an
upgrade error before bootstrap or replay. Use the existing manifest model
without adding a protocol version solely for the check. Relay writes require
the security review even when the read-only mirror has already shipped.
