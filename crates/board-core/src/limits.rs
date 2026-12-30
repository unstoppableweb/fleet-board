//! Every size and count bound of the domain (ARCHITECTURE §3). The CLI skill
//! lists them; interfaces validate against these constants only.

/// Longest board slug, in bytes (`[a-z0-9][a-z0-9-]*`).
pub const MAX_SLUG_LEN: usize = 40;
/// Maximum number of reserved former slugs retained by one board.
pub const MAX_BOARD_ALIASES: u64 = 32;
/// Longest board or status name, in characters.
pub const MAX_NAME_LEN: usize = 80;
/// Longest immutable agent handle, in bytes.
pub const MAX_AGENT_NAME_LEN: usize = 64;
/// Longest agent harness reference, in bytes.
pub const MAX_HARNESS_REF_BYTES: usize = 1024;
/// Largest board description, in bytes.
pub const MAX_BOARD_DESCRIPTION_BYTES: usize = 4 * 1024;
/// Largest board instructions, in bytes.
pub const MAX_INSTRUCTIONS_BYTES: usize = 64 * 1024;
/// Largest status-change message, in bytes.
pub const MAX_STATUS_MESSAGE_BYTES: usize = 4 * 1024;
/// Maximum board members.
pub const MAX_BOARD_MEMBERS: usize = 1_000;
/// Fewest statuses one board/item-kind set may have.
pub const MIN_STATUSES: usize = 1;
/// Most statuses one board/item-kind set may have.
pub const MAX_STATUSES: usize = 32;
/// Longest item title, in characters.
pub const MAX_TITLE_LEN: usize = 300;
/// Largest item description (markdown), in bytes.
pub const MAX_DESCRIPTION_BYTES: usize = 64 * 1024;
/// Default Markdown byte cap for one wiki page.
pub const DEFAULT_WIKI_PAGE_BYTES: u64 = 1024 * 1024;
/// Largest configurable Markdown byte cap for one wiki page.
pub const MAX_WIKI_PAGE_BYTES: u64 = 2 * 1024 * 1024;
/// Default number of prior revisions retained per wiki page.
pub const DEFAULT_WIKI_PRIOR_REVISIONS: u32 = 20;
/// Largest configurable number of prior revisions retained per wiki page.
pub const MAX_WIKI_PRIOR_REVISIONS: u32 = 100;
/// Default byte cap for current and retained Markdown in one wiki vault.
pub const DEFAULT_WIKI_VAULT_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest configurable byte cap for current and retained Markdown in one wiki vault.
pub const MAX_WIKI_VAULT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Default page count cap for one wiki import.
pub const DEFAULT_WIKI_IMPORT_PAGES: u32 = 1_000;
/// Largest configurable page count cap for one wiki import.
pub const MAX_WIKI_IMPORT_PAGES: u32 = 5_000;
/// Longest item key, in bytes.
pub const MAX_KEY_LEN: usize = 128;
/// Most labels on one item.
pub const MAX_LABELS: usize = 32;
/// Most subscribers on one item.
pub const MAX_SUBSCRIBERS: usize = 64;
/// Most labels on one board.
pub const MAX_BOARD_LABELS: usize = 500;
/// Most milestones on one project.
pub const MAX_PROJECT_MILESTONES: usize = 64;
/// Longest milestone name, in Unicode characters.
pub const MAX_MILESTONE_NAME_LEN: usize = 80;
/// Longest label name, in characters.
pub const MAX_LABEL_NAME_LEN: usize = 64;
/// Longest label description, in Unicode characters.
pub const MAX_LABEL_DESCRIPTION_CHARS: usize = 500;
/// Most links on one item.
pub const MAX_LINKS: usize = 32;
/// Most free-form fields on one item.
pub const MAX_ITEM_FIELDS: usize = 32;
/// Longest field key, in bytes (ASCII).
pub const MAX_FIELD_KEY_LEN: usize = 64;
/// Longest field value, in characters.
pub const MAX_FIELD_VALUE_CHARS: usize = 512;
/// Most `field` filters in one query.
pub const MAX_FIELD_FILTERS: usize = 8;
/// Most pull-request references on one task.
pub const MAX_PULL_REQUESTS: usize = 32;
/// Longest pull-request reference as sent (before the parser drops a URL's
/// query or fragment), in bytes.
pub const MAX_PULL_REQUEST_REF_BYTES: usize = 2048;
/// Most task dependencies on one task.
pub const MAX_DEPENDENCIES: usize = 64;
/// Most tasks that may depend on one task.
pub const MAX_DEPENDENTS: usize = 256;
/// Longest link target, in bytes.
pub const MAX_LINK_TARGET_LEN: usize = 2048;
/// Longest link title, in characters.
pub const MAX_LINK_TITLE_LEN: usize = 200;
/// Largest comment body (markdown), in bytes.
pub const MAX_COMMENT_BYTES: usize = 16 * 1024;
/// Saved earlier texts kept per comment; an edit past it drops the oldest.
pub const MAX_COMMENT_REVISIONS: usize = 20;
/// Agents listed per reaction name in a reaction summary (the count is exact).
pub const MAX_REACTION_AGENTS_SHOWN: usize = 100;
/// Largest rendered legacy wait question or structured wait group, in bytes.
pub const MAX_WAITING_QUESTION_BYTES: usize = 16 * 1024;
/// Most active waits allowed on one item.
pub const MAX_ACTIVE_WAITS_PER_ITEM: usize = 32;
/// Longest wait question preview carried on an item card, in Unicode characters.
pub const MAX_WAIT_PREVIEW_CHARS: usize = 500;
/// Longest optional reason on a deliberate wait clear, in Unicode characters.
pub const MAX_WAIT_CLEAR_REASON_CHARS: usize = 500;
/// Number of structured questions in one wait group.
pub const MAX_WAIT_QUESTIONS: usize = 10;
/// Longest structured wait question id, in ASCII bytes.
pub const MAX_WAIT_QUESTION_ID_BYTES: usize = 64;
/// Longest structured wait question header, in Unicode characters.
pub const MAX_WAIT_QUESTION_HEADER_CHARS: usize = 24;
/// Longest structured wait question prompt, in Unicode characters.
pub const MAX_WAIT_QUESTION_PROMPT_CHARS: usize = 2_000;
/// Most options on one structured wait question.
pub const MAX_WAIT_OPTIONS: usize = 8;
/// Longest structured wait option label, in Unicode characters.
pub const MAX_WAIT_OPTION_LABEL_CHARS: usize = 80;
/// Longest structured wait option description, in Unicode characters.
pub const MAX_WAIT_OPTION_DESCRIPTION_CHARS: usize = 500;
/// Longest structured wait context reference, in bytes.
pub const MAX_WAIT_CONTEXT_BYTES: usize = 2_048;
/// Longest freeform answer to one structured wait question, in bytes.
pub const MAX_WAIT_ANSWER_FREEFORM_BYTES: usize = 2 * 1024;
/// Most of the newest events of one item that the lookup of its latest
/// cleared wait reads (`get_wait`, `reactivate_wait`, `answer_wait` on a
/// cleared wait). A cleared wait that is older than this many events of its
/// item is not found.
pub const WAIT_LOOKUP_EVENTS: i64 = 500;
/// Largest inbox message body (markdown), in bytes.
pub const MAX_MESSAGE_BODY_BYTES: usize = 16 * 1024;
/// Longest inbox message subject, in Unicode characters.
pub const MAX_MESSAGE_SUBJECT_CHARS: usize = 200;
/// Maximum recipients on one direct message.
pub const MAX_MESSAGE_RECIPIENTS: usize = 100;
/// Maximum agents in the `delivery.urgent_senders` setting.
pub const MAX_URGENT_SENDERS: usize = 100;
/// Maximum unread direct messages and notifications for one agent.
pub const MAX_UNREAD_MESSAGES: u64 = 10_000;
/// Unread threshold (80%) that triggers one inbox warning notification.
pub const INBOX_WARNING_THRESHOLD: u64 = 8_000;
/// Extra unread rows allowed above the limit for `mentioned` and `waiting_on`.
pub const MAX_OVERFLOW_PRIORITY_NOTICES: u64 = 500;
/// Maximum number of item entries in an overflow digest.
pub const MAX_OVERFLOW_ITEMS: usize = 50;
/// Private inbox events are retained for this many days.
pub const INBOX_EVENT_RETENTION_DAYS: u64 = 30;
/// Maximum ids in one `messages_removed` stream event.
pub const MAX_MESSAGES_REMOVED_PER_EVENT: usize = 1_000;
/// Default read-message retention, in seconds.
pub const DEFAULT_READ_RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;
/// Smallest accepted read-message retention, in seconds.
pub const MIN_READ_RETENTION_SECONDS: u64 = 60 * 60;
/// Largest accepted read-message retention, in seconds.
pub const MAX_READ_RETENTION_SECONDS: u64 = 365 * 24 * 60 * 60;
/// Longest idempotency key, in bytes.
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;
/// How long the store keeps an idempotency key, in milliseconds: for this
/// long, a retry with the key replays the first result.
pub const IDEMPOTENCY_KEY_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Longest client request timeout (`BOARD_REQUEST_TIMEOUT`), in milliseconds.
/// `board mcp` retries a keyed change once after a lost or stalled reply, so
/// one call can wait twice this long. That stays well inside the key
/// retention, so a late retry replays and never applies the change twice.
pub const MAX_REQUEST_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;
const _: () = assert!(2 * MAX_REQUEST_TIMEOUT_MS < IDEMPOTENCY_KEY_RETENTION_MS.unsigned_abs());
/// Longest rank the store keeps before it re-spaces the column.
pub const MAX_RANK_LEN: usize = 64;
/// Default page size of every list.
pub const DEFAULT_PAGE_LIMIT: u32 = 100;
/// Largest page size of every list.
pub const MAX_PAGE_LIMIT: u32 = 500;
/// Default number of cards per column in a board view.
pub const DEFAULT_BOARD_PER_STATUS: u32 = 50;
/// Largest number of cards per column in a board view.
pub const MAX_BOARD_PER_STATUS: u32 = 200;
/// Longest title text criterion (`find_items { title }`), in characters.
pub const MAX_TITLE_QUERY_CHARS: usize = 256;
/// Most items one title search reads per request before it returns what it
/// matched with a continuation token (a bounded scan).
pub const TITLE_SCAN_BUDGET: usize = 10_000;
/// Largest number of boards one unified-column request may name.
pub const MAX_UNIFIED_BOARDS: usize = 200;
/// Largest number of raw presence-state filters in one agent-list request.
pub const MAX_PRESENCE_FILTER_STATES: usize = 16;
/// Maximum number of agent ids accepted by `get_presence`.
pub const MAX_GET_PRESENCE_AGENTS: usize = 200;
/// Most item references in one `resolve_items` request.
pub const MAX_RESOLVE_REFS: usize = 100;
/// Maximum attachments associated with one comment.
pub const ATTACHMENTS_PER_COMMENT: u64 = 20;
/// Default maximum size of one attachment, in bytes.
pub const ATTACHMENT_MAX_BYTES_DEFAULT: u64 = 25 * 1024 * 1024;
/// Smallest supported maximum attachment size, in bytes.
pub const ATTACHMENT_MAX_BYTES_MIN: u64 = 1024;
/// Largest supported maximum attachment size, in bytes.
pub const ATTACHMENT_MAX_BYTES_MAX: u64 = 1024 * 1024 * 1024;
/// Default per-board attachment quota, in bytes.
pub const ATTACHMENT_QUOTA_BYTES_DEFAULT: u64 = 4 * 1024 * 1024 * 1024;
/// Default total attachment storage cap across the daemon, in bytes.
pub const ATTACHMENT_TOTAL_BYTES_DEFAULT: u64 = 64 * 1024 * 1024 * 1024;

/// Most conditions in one filter, counting each inside an OR group.
pub const MAX_FILTER_CONDITIONS: usize = 32;
/// Most values in one filter condition (`label:a,b,…`).
pub const MAX_FILTER_VALUES: usize = 50;
/// Longest filter text, in bytes.
pub const MAX_FILTER_TEXT_BYTES: usize = 2 * 1024;
/// The time, in milliseconds, that one `query_items` page (also one
/// `get_unified_column` page) can spend in the store. When the time ends,
/// the store stops the page and the request fails as `unavailable`. The
/// expected p95 at 10,000 tasks × 10 boards is less than 50 ms.
pub const QUERY_PAGE_BUDGET_MS: u64 = 500;
/// Most days in one `stats` range.
pub const STATS_MAX_DAYS: i64 = 180;
/// Most events one `stats` read walks. A range with more events gives a
/// result with `truncated` (the same result each time).
pub const STATS_MAX_EVENTS: u64 = 50_000;
/// The time, in milliseconds, that one `stats` read can spend in the store.
/// After it, the read fails as `unavailable`, as a `query_items` page does.
pub const STATS_BUDGET_MS: u64 = 2_000;
/// How far, in milliseconds, an event's `at` can be out of `seq` order and
/// still count in the right day of a `stats` range. The daemon takes `at`
/// when a request starts and the writer gives `seq` at the commit.
pub const STATS_SLACK_MS: i64 = 10 * 60_000;
/// Most projects, and most owners, that one `stats` read filters by.
pub const STATS_MAX_FILTER_VALUES: usize = 50;
/// Most groups one grouped `query_items` or one `facet_counts` returns.
/// The groups after this many, in the group order, are left
/// out and the result says it is truncated.
pub const MAX_QUERY_GROUPS: usize = 100;
/// Most sub-groups one grouped `query_items` returns, counted across all its
/// groups.
pub const MAX_QUERY_SUB_GROUPS: usize = 400;
/// Maximum serialized byte size of one `/api/v1/rpc` reply body.
/// A reply that exceeds this ceiling is refused as `unavailable`.
pub const MAX_RPC_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// The most index entries that the small-set path of a `query_items` page
/// reads. A filter condition with an index (an owner, a
/// creator, a parent, a project or a label) selects its rows through that
/// index when it matches this many entries or fewer. Then the page sorts
/// only those rows. Above the cap, the page uses the usual walk.
pub const QUERY_SMALL_SET_CAP: usize = 1_000;
/// The most small-set candidates that one `query_items` page counts.
/// Each count reads at most `QUERY_SMALL_SET_CAP + 1`
/// index entries, so the probe reads at most about 8,008 entries. When no
/// counted candidate is at or below the cap, the page uses the usual walk.
pub const QUERY_SMALL_SET_PROBES: usize = 8;
