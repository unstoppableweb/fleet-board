# SQLite store

`SqliteStore::open` is synchronous initialization; callers opening it from an
async service should use `spawn_blocking`. All Store queries use five read-only
connections on Tokio's blocking pool. Commands use a bounded queue and a single
OS writer thread. Dropping the store closes that queue; a shutdown helper joins
the writer after accepted jobs drain, without blocking a Tokio worker. `close().await` explicitly waits for that drain.

IDs are canonical prefixed TEXT values. Ranks use `COLLATE BINARY`; status names
and board slugs use SQLite's ASCII-only `NOCASE` uniqueness. Labels use an
explicit Unicode lowercase name key. One `items` table holds tasks and project
items, with separate card and detail JSON projections alongside indexed scalar
columns. Every update maintains both projections in the same transaction.
Numbers and keys are shared by both kinds within a board; deleting an item frees
its key, while its number is never reused.

The indexes support column keyset pagination, unowned task priority selection,
board item numbers/keys, project and parent lookup, owners and subscribers, label
applications in both directions, board/item event replay, comment pagination,
and idempotency expiration. Events have no foreign keys to live board objects,
so tombstones and history survive deletion. Agent credentials are rechecked
inside each write transaction before effects or replay.

Migration `0003` resets pre-release board data, preserving agents, settings and
metadata while rotating `store_id`. The schema reset and `PRAGMA user_version`
change commit together. Before upgrading a nonempty existing file, `VACUUM INTO`
writes `<path>.pre-3.bak`, including committed WAL contents. A failed backup
aborts the upgrade. All mutation times and retention cutoffs use `WriteCtx.now`.

Migration `0006` renames item watchers to subscribers without a reset: the
`item_watchers` table becomes `item_subscribers`, and stored card keys, the
`watchers_changed` event kind, the `watch` notification topic (with its
generated text), overflow counts, frozen delivery batches and idempotency
method names are rewritten in place. `store_id` and every cursor are kept, and
`<path>.pre-6.bak` is written first.

Card reads do not load descriptions or links. Board pagination has a separate
bytewise slug index beside case-insensitive uniqueness. Claim-next obtains one
candidate per eligible task column through the partial priority index and
chooses across the bounded status set, with project and label filters applied
before selection.

Membership, active owners/subscribers, exclusive label groups, project counters,
preconditions and retry keys are enforced on the writer. Counter changes emit
absolute `item_counters` values without increasing the item's version. Owner
assignment emits `owner_changed`; subscriber changes emit `subscribers_changed`.
Claims, releases and moves store their optional message in the corresponding
event. Instructions stay on the board row until the later inbox phase.

Permanent-key retries use the same writer transaction and fingerprint check as
creation, including a fallback when concurrent status/project changes invalidate
refs after the daemon's preflight lookup. Changing a status category across Done
updates affected cards' completion timestamps and versions with item history
events, as well as project open-task counters.
