//! The wire methods and manifest features this store never serves.

use board_store::StoreGaps;

/// What `PgStore::gaps` reports. The test below ties these two lists to the
/// group table, to the stubs in `store_impl.rs` and to the protocol names.
#[rustfmt::skip]
pub(super) const GAPS: StoreGaps = StoreGaps {
    methods: &[
        "delete_item", "delete_board", "test_delivery", "delivery_report", "inbox_hook",
        "ack_inbox_hook", "send_message", "list_inbox", "read_messages", "mark_read",
        "inbox_counts", "inbox_after", "favorite", "unfavorite", "list_favorites",
        "repoint_fleet_channel", "resolve_items", "find_items",
        "query_items", "facet_counts", "stats", "get_unified_column", "parse_filter",
        "list_attachments", "get_attachment", "delete_attachment", "backup", "list_thread",
        "resolve_thread", "reopen_thread", "edit_comment", "list_comment_revisions",
        "delete_comment", "purge_comment_revisions", "react", "unreact", "list_reactions",
    ],
    features: &[
        "inbox.delivery", "delivery.recovery", "delivery.summary", "delivery.urgency",
        "delivery.lanes", "delivery.maybe_started", "delivery.status", "inbox.hook", "inbox",
        "inbox.stream", "inbox.more", "query", "query.due", "query.waiting_order", "stats",
        "favorites.v1", "item.resolve_refs", "item.title_search", "board.unified_column", "attachments",
        "attachment.paths",
        "comment.threads", "comment.edit", "comment.delete", "comment.reactions", "wiki.write",
        "wiki.read", "wait.target_expired",
    ],
};

#[cfg(test)]
mod tests {
    use super::GAPS;
    use std::collections::BTreeSet;

    /// One operation group: the `Store` functions that answer `Unsupported`,
    /// and the wire methods and manifest features dropped with them.
    struct Group {
        store_fns: &'static [&'static str],
        methods: &'static [&'static str],
        features: &'static [&'static str],
    }

    #[rustfmt::skip]
    const GROUPS: &[Group] = &[
        Group { // delete
            store_fns: &["delete_item", "delete_board"],
            methods: &["delete_item", "delete_board"],
            features: &[],
        },
        Group { // delivery
            store_fns: &[
                "claim_delivery", "finish_delivery_with_failure", "delivery_is_current",
                "renew_delivery", "delivery_counts", "next_delivery_due", "maintain_deliveries",
                "claim_channel_probes", "test_delivery_succeeded", "delivery_probe_failed",
                "delivery_report", "scope_delivery_items",
            ],
            methods: &["test_delivery", "delivery_report"],
            features: &[
                "inbox.delivery", "delivery.recovery", "delivery.summary", "delivery.urgency",
                "delivery.lanes", "delivery.maybe_started", "delivery.status",
            ],
        },
        Group { // hooks
            store_fns: &["inbox_hook", "ack_inbox_hook"],
            methods: &["inbox_hook", "ack_inbox_hook"],
            features: &["inbox.hook"],
        },
        Group { // inbox
            store_fns: &[
                "send_message", "list_inbox", "read_messages", "mark_read", "unread_count",
                "inbox_counts", "list_inbox_for_member", "scope_inbox_items",
            ],
            methods: &[
                "send_message", "list_inbox", "read_messages", "mark_read", "inbox_counts",
                "inbox_after",
            ],
            features: &["inbox", "inbox.stream", "inbox.more", "wait.target_expired"],
        },
        Group {
            store_fns: &[],
            methods: &["favorite", "unfavorite", "list_favorites"],
            features: &["favorites.v1"],
        },
        Group { // fleet repoint
            store_fns: &["repoint_fleet_channel", "accept_fleet_repoint", "refuse_fleet_repoint"],
            methods: &["repoint_fleet_channel"],
            features: &[],
        },
        Group { // query engine
            store_fns: &[
                "resolve_items", "query_items", "query_groups", "facet_counts",
                "stats", "query_items_in_scope", "query_groups_in_scope",
                "facet_counts_in_scope", "filter_catalog",
            ],
            methods: &[
                "resolve_items", "find_items", "query_items", "facet_counts", "stats",
                "get_unified_column", "parse_filter",
            ],
            features: &[
                "query", "query.due", "query.waiting_order", "stats", "item.resolve_refs",
                "item.title_search", "board.unified_column",
            ],
        },
        Group { // attachments and backup
            store_fns: &[
                "checked_blob_erasures", "recorded_blob_erasures", "add_attachment",
                "delete_attachment", "list_attachments", "get_attachment", "attachment_blob",
                "attachment_keys_referenced", "attachment_parent_deleted",
                "attachment_admission", "attachment_bytes_total", "backup",
                "list_attachments_for_member", "attachment_blob_for_member",
            ],
            methods: &["list_attachments", "get_attachment", "delete_attachment", "backup"],
            features: &["attachments", "attachment.paths"],
        },
        Group { // comment threads, edits, deletes and reactions
            store_fns: &[
                "list_thread", "list_thread_for_member", "resolve_thread", "reopen_thread",
                "edit_comment", "list_comment_revisions", "list_comment_revisions_for_member",
                "delete_comment", "purge_comment_revisions", "react", "unreact",
                "list_reactions", "list_reactions_for_member",
            ],
            methods: &[
                "list_thread", "resolve_thread", "reopen_thread", "edit_comment",
                "list_comment_revisions", "delete_comment", "purge_comment_revisions", "react",
                "unreact", "list_reactions",
            ],
            features: &["comment.threads", "comment.edit", "comment.delete", "comment.reactions"],
        },
        Group { // wiki
            store_fns: &[
                "create_wiki_page", "update_wiki_page", "append_wiki_page", "read_wiki_page",
                "list_wiki_pages", "list_wiki_revisions",
            ],
            methods: &[],
            features: &["wiki.write", "wiki.read"],
        },
        Group { // hosted scoped reads
            store_fns: &[
                "watch_visibility", "get_board_for_member", "board_memberships",
                "list_statuses_for_member",
            ],
            methods: &[],
            features: &[],
        },
    ];

    fn union(pick: fn(&Group) -> &'static [&'static str]) -> BTreeSet<&'static str> {
        let all: Vec<_> = GROUPS
            .iter()
            .flat_map(|group| pick(group).iter().copied())
            .collect();
        let set: BTreeSet<_> = all.iter().copied().collect();
        assert_eq!(
            all.len(),
            set.len(),
            "a name is in two groups or twice in one"
        );
        set
    }

    /// The function name that follows `fn ` on a line, if any.
    fn fn_name(line: &str) -> Option<&str> {
        let rest = line.split_once("fn ")?.1;
        Some(
            rest.split(|c: char| !c.is_alphanumeric() && c != '_')
                .next()?,
        )
        .filter(|n| !n.is_empty())
    }

    /// The quoted names between two markers.
    fn quoted<'a>(text: &'a str, from: &str, to: &str) -> BTreeSet<&'a str> {
        let part = text.split_once(from).expect("start marker").1;
        let part = part.split_once(to).expect("end marker").0;
        part.split('"').skip(1).step_by(2).collect()
    }

    #[test]
    fn the_gap_lists_match_the_stubs_and_the_protocol() {
        assert_eq!(
            (
                GAPS.methods.contains(&"find_items"),
                GAPS.features.contains(&"wait.target_expired")
            ),
            (true, true),
            "recipient search and expiry notices must remain manifest gaps"
        );
        assert!(
            GAPS.features.contains(&"item.title_search"),
            "recipient filtering must not advertise standalone title search"
        );
        let own = include_str!("store_impl.rs");
        let trait_src = include_str!("../../../board-store/src/lib.rs");
        let rpc = include_str!("../../../board-protocol/src/rpc.rs");
        let handshake = include_str!("../../../board-protocol/src/handshake.rs");

        // Stubs: a one-line `fn` of this store whose body is `Err(deferred(`.
        let mut stubs: BTreeSet<&str> = own
            .lines()
            .filter(|line| line.contains("Err(deferred"))
            .filter_map(fn_name)
            .collect();
        // Inherited: a `Store` default whose body names `Unsupported`, when
        // this store does not define a function of that name.
        let defined: BTreeSet<&str> = own.lines().filter_map(fn_name).collect();
        let body = trait_src.split_once("pub trait Store:").expect("trait").1;
        let body = body.split("\n}\n").next().expect("trait end");
        let mut current = "";
        for line in body
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
        {
            if line.starts_with("    ") && !line.starts_with("     ") {
                current = fn_name(line).unwrap_or(current);
            }
            if (line.contains("Unsupported(") || line.contains("unsupported()"))
                && !defined.contains(current)
            {
                stubs.insert(current);
            }
        }
        assert_eq!(
            union(|g| g.store_fns),
            stubs,
            "the stubs and the table differ"
        );

        let methods = union(|g| g.methods);
        let features = union(|g| g.features);
        assert_eq!(
            methods,
            GAPS.methods.iter().copied().collect(),
            "gap methods"
        );
        assert_eq!(
            features,
            GAPS.features.iter().copied().collect(),
            "gap features"
        );

        let wire = quoted(rpc, "METHOD_NAMES: [&str; ", "];");
        assert!(
            methods.is_subset(&wire),
            "not a wire method: {:?}",
            methods.difference(&wire)
        );
        // `pub const NAME: &str = "text";` in `pub mod feature`, and the
        // names `Manifest::current` lists as `feature::NAME`.
        let consts = handshake
            .split_once("pub mod feature")
            .expect("feature mod")
            .1;
        let consts = consts.split("\n}\n").next().expect("feature mod end");
        let named: Vec<(&str, &str)> = consts
            .lines()
            .filter_map(|line| line.trim().strip_prefix("pub const "))
            .filter_map(|line| Some((line.split(':').next()?, line.split('"').nth(1)?)))
            .collect();
        let listed = handshake.split_once("features: [").expect("feature list").1;
        let listed = listed.split(']').next().expect("feature list end");
        let current: BTreeSet<&str> = named
            .iter()
            .filter(|(ident, _)| listed.contains(&format!("feature::{ident},")))
            .map(|(_, name)| *name)
            .collect();
        assert!(
            features.is_subset(&current),
            "not a manifest feature: {:?}",
            features.difference(&current)
        );
    }
}
