# 0004 — Hosted storage contract

**Status.** Phase 02 freezes the store and blob requirements and the restore
invariant below. The bounded I/O decision still applies. See the
[architecture](../ARCHITECTURE.md#postgres-later) and [plan](../PLAN.md#hosted-storage).

**Not frozen.** Phase 03a owns staging and invitation implementation.
Phase 07 owns direct API credentials. Phase 04 owns pairing, replica wire
formats, local cursor mapping, push, and recipient scope for linked boardless
messages. Phase 03b owns wider grants.

## PostgreSQL

### Store parity

Keep PostgreSQL behind `Store`. Backend types stay behind the trait.
Both backends preserve schema parity and existing store semantics.
SQLite remains the local default, and the local storage path stays the
same. The board home is the write authority. Run the existing `Store`
conformance suite on both backends.

### Workspace isolation

Bind each handle to one workspace and its stable `store_id`. Scope keys
and references to the workspace. Enforce read and write isolation. Deny
access without workspace context. A pooled connection cannot retain the
prior workspace's scope. Only the authorized recipient can read inbox data.
Use two disposable workspaces to check cross-workspace reads and writes,
missing scope, pool reuse, and recipient isolation.

### Write guards

Preserve claim eligibility and order, version and ownership guards, and
cross-row invariants. Check current authorization and preconditions at
the write boundary. Serialize changes that affect the same invariant.
Acquire the event counter after the domain guards. Test competing claims,
preconditions, membership and graph changes, and rejection of unsafe
fallback to lower-ranked work.

### Keyed writes

Commit the keyed outcome, mutation, and cursor together. Do not execute
the mutation again for a matching retry. Reject different input with the
same key. Before the daemon returns any stored result, it must verify
current workspace membership and the applicable board or recipient grant.
On SQLite and PostgreSQL, Phase 02 moves both early keyed replay and
upload replay behind this current-access check.
Only the board home confirms a forwarded write.
A snapshot alone cannot confirm a write. Phase 04 defines the mapping to a
local cursor. Test concurrent retries, rollback, changed input, and replay
after access loss.

### Events and snapshots

Store ordered events and their mutation in one transaction. Preserve the
workspace cursor and its link to the committed change. A snapshot and its
cursor must describe the same state. Preserve redaction semantics. Test
concurrent commit order, snapshot and cursor agreement, replay, and
redaction. Agree with Phase 04 on the storage input before freezing any
schema that supplies it. Phase 04 defines replica export and reset formats.

### Migrations and evidence

Use additive, numbered migrations. Preserve data, `store_id`, and supported
schema overlap. Test upgrade from the preceding version and run conformance.
Phase 03a owns rollout.

Keep the SQLite and PostgreSQL conformance, migration, and isolation checks.
Use the existing runbook to measure writes with 50 clients and catch-up
for 10,000 events on disposable fixtures. Record configuration and results
for the store review and gate.

## Object storage

### Blob parity

Keep object storage interchangeable with local disk behind `BlobStore`.
The local disk path stays the same. Resolve objects through authorized
workspace metadata. Prefix keys with the workspace. Deduplication stays
within each workspace. Run blob conformance on disposable storage. Check
workspace isolation and the unchanged disk path.

### Blob changes and erasure

Validate staged bytes before create-only publish. Serialize reuse and
collection with a PostgreSQL state row per workspace and digest. Guard
deletion by object generation and recheck remaining references under the
same guard. Race upload and reuse against removal. Check that a stale
delete cannot remove a new generation.

Record pending erasure durably. Before retry, recheck state, generation,
and valid references. Keep bytes with a valid reference. Test partial
failure and restart. Keep the existing erasure and recovery checks.

## Deployment and recovery

Phase 03a owns deployment and provider configuration. Document matching
database and blob recovery inputs and verify them together. After a
restore, keep admission and authenticated access closed until reconciliation
establishes current authority. Never treat a rolled-back access record as
current authority. Never redeem any invitation recovered from backup, during
or after reconciliation. If enrollment is still authorized, the operator
issues a fresh one-time invitation. Verify this in staging, including direct
token and device access.

## Bounded I/O decision

The local federation worker may make outbound calls only to workspaces
paired by the local administrator. Hosted request handlers may use only
platform dependencies configured by the operator. Only the hosted delivery
worker may contact tenant-selected destinations. Hosted processes cannot
spawn children. The existing
[blob I/O exception](../ARCHITECTURE.md#attachment-transport-and-blob-io)
still applies. Update contributor rules with the implementation that
requires these limits.
