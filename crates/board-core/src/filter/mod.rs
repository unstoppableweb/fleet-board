//! The filter language: one structure and one text
//! grammar for every list, filter bar, saved view, CLI query and MCP tool.
//!
//! - [`parse`] turns the canonical text into a [`FilterExpr`], validating each
//!   value's syntax, and [`print`] writes it back canonically.
//! - [`resolve`] maps names (statuses, labels, agents, boards, items) to ids
//!   against a scope's catalog, giving a [`ResolvedFilter`].
//! - [`eval`] decides the card-evaluable conditions from an item card alone
//!   (shared JSON vectors check the TypeScript evaluator against it).
//! - [`order`] names the orders `query_items` sorts by.
//! - [`group`] names the properties `query_items` groups by and
//!   `facet_counts` counts.

pub mod ast;
pub mod eval;
pub mod group;
pub mod order;
pub mod parse;
pub mod resolve;

pub use ast::{Condition, FilterExpr, FilterField, FilterOp, PredicateClass, Term};
pub use eval::{EvalContext, eval};
pub use group::{
    FacetCounts, FacetValue, GroupBy, GroupedPage, Grouping, ItemGroup, NONE_KEY, UnknownGroupBy,
    UnknownGroupKey, category_key, other_filters, resolve_group_by,
};
pub use order::{Direction, QueryOrder, UnknownOrder};
pub use parse::{FilterParseError, from_structure, parse, print};
pub use resolve::{
    Catalog, CatalogBoard, CatalogLabel, CatalogStatus, DueValue, ResolveError, ResolvedCondition,
    ResolvedFilter, ResolvedTerm, ResolvedValues, resolve,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentId, BoardId, LabelId, StatusId, Timestamp};

    /// The shared vectors: the Rust evaluator must give every expected answer.
    #[test]
    fn shared_vectors() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/vectors/filter-eval.json")).unwrap();
        let base = doc["base"].as_object().unwrap().clone();
        let cases = doc["cases"].as_array().unwrap();
        assert!(
            cases.len() >= 60,
            "the vectors cover every card-evaluable predicate"
        );
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let mut card = base.clone();
            for (key, value) in case["card"].as_object().unwrap() {
                card.insert(key.clone(), value.clone());
            }
            let card: crate::ItemCard = serde_json::from_value(serde_json::Value::Object(card))
                .unwrap_or_else(|e| panic!("{name}: card: {e}"));
            let filter: ResolvedFilter = serde_json::from_value(case["filter"].clone())
                .unwrap_or_else(|e| panic!("{name}: filter: {e}"));
            let expect = case["expect"].as_bool();
            assert_eq!(eval(&filter, &card), expect, "{name}");
        }
    }

    /// Every example in the filter documentation round-trips:
    /// text, then structure, then the same canonical text.
    #[test]
    fn examples_round_trip() {
        for (text, canonical) in [
            (
                r#"status:"In Progress" owner:@me label:bug,perf -label:wontfix priority>=high board:fleet-* updated<7d stale:4h"#,
                r#"status:"In Progress" owner:@me label:bug,perf -label:wontfix priority>=high board:fleet-* updated<7d stale:4h"#,
            ),
            ("owner:@me stale:4h", "owner:@me stale:4h"),
            (
                "priority>=high status-category:active",
                "priority>=high status-category:active",
            ),
            ("category:active", "status-category:active"),
            ("board:fleet-*", "board:fleet-*"),
            ("updated<7d", "updated<7d"),
            ("created>2026-11-01", "created>2026-11-01"),
            ("completed<2026-11-01T12:30Z", "completed<2026-11-01T12:30Z"),
            ("updated>2W", "updated>2w"),
            ("label:frontend+urgent", "label:frontend+urgent"),
            ("label:none -owner:none", "label:none -owner:none"),
            (
                "is:blocked -has:pr has:attachments has:subtasks",
                "is:blocked -has:pr has:attachments has:subtasks",
            ),
            (
                "pr:Acme/Web#12 repo:acme/api",
                "pr:acme/web#12 repo:acme/api",
            ),
            (
                "field.env:prod -field.region:eu",
                "field.env:prod -field.region:eu",
            ),
            (
                "parent:none project:#3 parent:web#12",
                "parent:none project:#3 parent:web#12",
            ),
            (
                "subscriber:@me waiting:@me mentioned:@me creator:@writer",
                "subscriber:@me waiting:@me mentioned:@me creator:@writer",
            ),
            ("owner-state:disabled", "owner-state:disabled"),
            (
                "(status:Todo OR owner:@me) priority:urgent",
                "(status:Todo OR owner:@me) priority:urgent",
            ),
            ("login  bug", "login bug"),
            (
                r#""fix the login" title:"two words""#,
                r#""fix the login" "two words""#,
            ),
            (r#"title:"status:x""#, r#""status:x""#),
            ("-status:Done,Cancelled", "-status:Done,Cancelled"),
            ("PRIORITY:HIGH", "priority:high"),
            ("board:Fleet-Web,OPS", "board:fleet-web,ops"),
            ("board:Fleet-*", "board:fleet-*"),
            (
                "priority:none -priority:none,low",
                "priority:none -priority:none,low",
            ),
            // Points, comparisons, "not estimated", and its negation.
            ("estimate:3", "estimate:3"),
            ("estimate:03,5", "estimate:3,5"),
            ("estimate>=3 estimate<=8", "estimate>=3 estimate<=8"),
            (
                "estimate:none -estimate:none",
                "estimate:none -estimate:none",
            ),
            ("-estimate:1,2", "-estimate:1,2"),
            // Dates, comparisons, the relative words, and "no due date".
            ("due:2026-11-20", "due:2026-11-20"),
            ("due:2026-11-20,2026-11-21", "due:2026-11-20,2026-11-21"),
            (
                "due>=2026-11-01 due<=2026-11-30",
                "due>=2026-11-01 due<=2026-11-30",
            ),
            ("due:Overdue -due:soon", "due:overdue -due:soon"),
            ("due:none -due:none", "due:none -due:none"),
            ("", ""),
        ] {
            let expr = parse(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(print(&expr), canonical, "{text}");
            assert_eq!(
                parse(canonical).unwrap(),
                expr,
                "{canonical} parses to the same structure"
            );
            assert_eq!(
                print(&parse(canonical).unwrap()),
                canonical,
                "{canonical} is a fixed point"
            );
        }
    }

    #[test]
    fn favorite_filter_uses_only_the_signed_in_caller() {
        let expression = parse("favorite:me").expect("favorite:me must parse");
        let structure = |op: &str, values: &[&str]| -> FilterExpr {
            serde_json::from_value(serde_json::json!({
                "all":[{"field":"favorite", "op":op, "values":values}]
            }))
            .unwrap()
        };
        let valid = structure("is", &["me"]);
        assert_eq!(expression, valid);
        assert_eq!(print(&from_structure(&valid).unwrap()), "favorite:me");
        let mut catalog = Catalog::new(None, Timestamp(0));
        let other = AgentId::new();
        catalog.agents.insert("me".into(), other);
        catalog.agents.insert("@other".into(), other);
        assert!(resolve(&valid, &catalog).is_err());
        let caller = AgentId::new();
        catalog.me = Some(caller);
        let resolved = resolve(&valid, &catalog).unwrap();
        let [ResolvedTerm::Condition(condition)] = resolved.all.as_slice() else {
            panic!("expected one condition");
        };
        assert_eq!(condition.class, PredicateClass::Server);
        assert_eq!(condition.values, ResolvedValues::Agents(vec![caller]));

        for text in [
            "favorite:@me",
            "favorite:other",
            "favorite:@other",
            "favorite:ME",
            "favorite:none",
            "-favorite:me",
            "favorite:me,me",
            "favorite:me,@other",
            "favorite>=me",
            "favorite:",
            "(favorite:other OR priority:high)",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
        assert!(parse(&format!("favorite:{other}")).is_err());
        for invalid in [
            structure("is", &["@other"]),
            structure("is", &[&other.to_string()]),
            structure("is", &["me", "me"]),
            structure("is", &[]),
            structure("empty", &[]),
            structure("is_not", &["me"]),
            structure("any_of", &["me"]),
            structure("any_of", &["me", "@other"]),
        ] {
            assert!(from_structure(&invalid).is_err(), "{invalid:?}");
            assert!(resolve(&invalid, &catalog).is_err(), "{invalid:?}");
        }
    }

    /// A structure goes through the one grammar: one that the text form can't
    /// express is refused, never run as a weaker filter (`filter_expr`).
    #[test]
    fn structures_keep_their_shape() {
        let condition = |field, op, values: &[&str]| {
            Term::Condition(Condition {
                field,
                key: None,
                op,
                values: values.iter().map(|v| (*v).to_owned()).collect(),
            })
        };
        for bad in [
            condition(FilterField::Owner, FilterOp::True, &[]),
            condition(FilterField::Title, FilterOp::Contains, &["a", "b"]),
            condition(FilterField::Status, FilterOp::Is, &[]),
        ] {
            let expr = FilterExpr { all: vec![bad] };
            assert!(from_structure(&expr).is_err(), "{expr:?}");
        }
        let one_of = FilterExpr {
            all: vec![condition(FilterField::Priority, FilterOp::AnyOf, &["high"])],
        };
        assert_eq!(print(&from_structure(&one_of).unwrap()), "priority:high");
    }

    /// `none` is a priority level, so `priority:none` is `is none`, never `empty`
    /// (the store compiles it to the level; the evaluators must agree).
    #[test]
    fn priority_none_is_a_level() {
        let expr = parse("priority:none").unwrap();
        let condition = expr.conditions().next().unwrap();
        assert_eq!(
            (condition.op, condition.values.as_slice()),
            (FilterOp::Is, ["none".to_owned()].as_slice())
        );
    }

    #[test]
    fn errors_carry_a_position() {
        for (text, position, expected) in [
            ("nope:x", 0, "a field"),
            ("status:\"open", 12, "a closing \""),
            ("priority>=extreme", 10, "a priority"),
            ("estimate:65", 9, "an estimate (0 to 64)"),
            ("estimate>=M", 10, "an estimate (0 to 64)"),
            ("-estimate>=3", 9, ":"),
            (
                "due:2026-02-30",
                4,
                "a due date (YYYY-MM-DD, overdue or soon)",
            ),
            ("due>=soon", 5, "a date YYYY-MM-DD"),
            ("-due>=2026-11-01", 4, ":"),
            ("(status:a", 9, ")"),
            ("(status:a status:b)", 10, "OR"),
            ("((owner:@me OR owner:none))", 1, "a condition"),
            ("status:a OR status:b", 9, "a condition"),
            ("updated<soon", 8, "a duration (7d) or a date (2026-11-01)"),
            ("label:a,", 8, "a value"),
            ("is:fast", 3, "blocked"),
            ("-board:fleet-*", 7, "board:prefix*"),
            ("board:fleet-*,web", 6, "board:prefix*"),
            ("-board:web,fleet-*", 7, "board:prefix*"),
            ("title:\"\"", 6, "text"),
            ("title:\"  \"", 6, "text"),
            ("created:none", 8, "< or >"),
            // A signed part is not a date or a time (the test run on #39).
            (
                "created>2026-11-01T-1:00Z",
                8,
                "a duration (7d) or a date (2026-11-01)",
            ),
            (
                "created>2026-11-01T10:-1Z",
                8,
                "a duration (7d) or a date (2026-11-01)",
            ),
            (
                "created>2026-11-01T10:00:-1Z",
                8,
                "a duration (7d) or a date (2026-11-01)",
            ),
            (
                "created>+026-11-01",
                8,
                "a duration (7d) or a date (2026-11-01)",
            ),
            (
                "created>2026-+1-01",
                8,
                "a duration (7d) or a date (2026-11-01)",
            ),
            (
                "created>2026-11--1",
                8,
                "a duration (7d) or a date (2026-11-01)",
            ),
            // A multi-byte last character is not a duration unit (no panic).
            ("updated<é", 8, "a duration (7d) or a date (2026-11-01)"),
            ("updated>4日", 8, "a duration (7d) or a date (2026-11-01)"),
            ("stale:4é", 6, "a duration (4h)"),
        ] {
            let error = parse(text).expect_err(text);
            assert_eq!(
                (error.position, error.expected.as_str()),
                (position, expected),
                "{text}: {}",
                error.message
            );
        }
        let long = "a ".repeat(crate::limits::MAX_FILTER_TEXT_BYTES);
        assert!(parse(&long).is_err());
        // The limit holds for the canonical text too, so a text that parses
        // always prints to a text that parses again (the test run on #39):
        // 32 `owner:<57 bytes>` grow by an `@` each when printed.
        let name = "a".repeat(57);
        let grows = vec![format!("owner:{name}"); 32].join(" ");
        assert!(grows.len() <= crate::limits::MAX_FILTER_TEXT_BYTES);
        let error = parse(&grows).expect_err("the canonical text passes the limit");
        assert_eq!(error.expected, "a shorter filter");
        assert!(error.message.contains("canonical"), "{}", error.message);
        let fits = vec![format!("owner:{name}"); 30].join(" ");
        let expr = parse(&fits).unwrap();
        assert_eq!(parse(&print(&expr)).unwrap(), expr);
        let many = (0..=crate::limits::MAX_FILTER_CONDITIONS)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(parse(&many).is_err());
    }

    #[test]
    fn classes() {
        use PredicateClass::{Card, Server};
        let expr = parse("status:Todo title:x mentioned:@me updated<7d updated<2026-01-01 stale:4h owner-state:active is:blocked").unwrap();
        let classes: Vec<PredicateClass> = expr.conditions().map(Condition::class).collect();
        assert_eq!(
            classes,
            vec![Card, Server, Server, Server, Card, Server, Server, Card]
        );
        // A date is a card condition; `overdue` and `soon` read the day.
        let expr = parse("due:2026-11-20 due:overdue due:soon due:none").unwrap();
        let classes: Vec<PredicateClass> = expr.conditions().map(Condition::class).collect();
        assert_eq!(classes, vec![Card, Server, Server, Card]);
    }

    fn id<T: std::str::FromStr>(raw: &str) -> T
    where
        T::Err: std::fmt::Debug,
    {
        raw.parse().unwrap()
    }

    #[test]
    fn resolution() {
        let me: AgentId = id("agt_00000000000000000000000004");
        let mut catalog = Catalog::new(Some(me), Timestamp(10 * 86_400_000));
        let (b1, b2): (BoardId, BoardId) = (
            id("brd_00000000000000000000000004"),
            id("brd_00000000000000000000000008"),
        );
        catalog.boards = vec![
            CatalogBoard {
                id: b1,
                slug: "fleet-web".into(),
            },
            CatalogBoard {
                id: b2,
                slug: "ops".into(),
            },
        ];
        let (s1, s2): (StatusId, StatusId) = (
            id("sts_00000000000000000000000004"),
            id("sts_00000000000000000000000008"),
        );
        catalog.statuses = vec![
            CatalogStatus {
                id: s1,
                name: "In Progress".into(),
            },
            CatalogStatus {
                id: s2,
                name: "in progress".into(),
            },
        ];
        let (group, member): (LabelId, LabelId) = (
            id("lbl_0000000000000000000000000g"),
            id("lbl_0000000000000000000000000c"),
        );
        catalog.labels = vec![
            CatalogLabel {
                id: group,
                name: "area".into(),
                group: None,
            },
            CatalogLabel {
                id: member,
                name: "ui".into(),
                group: Some(group),
            },
            CatalogLabel {
                id: id("lbl_00000000000000000000000010"),
                name: "Équipe".into(),
                group: None,
            },
        ];

        let resolved = resolve(
            &parse(r#"status:"In Progress" owner:@me label:area board:fleet-* updated<1d"#)
                .unwrap(),
            &catalog,
        )
        .unwrap();
        let values: Vec<&ResolvedValues> = resolved
            .all
            .iter()
            .map(|t| match t {
                ResolvedTerm::Condition(c) => &c.values,
                ResolvedTerm::Any { .. } => unreachable!(),
            })
            .collect();
        assert_eq!(
            values[0],
            &ResolvedValues::Statuses(vec![s1, s2]),
            "a status name matches on every board in scope"
        );
        assert_eq!(values[1], &ResolvedValues::Agents(vec![me]));
        assert_eq!(
            values[2],
            &ResolvedValues::Labels(vec![vec![member, group]]),
            "a group carries its members"
        );
        assert_eq!(values[3], &ResolvedValues::Boards(vec![b1]));
        assert_eq!(values[4], &ResolvedValues::Times(vec![9 * 86_400_000]));

        assert_eq!(
            resolve(&parse("board:elsewhere").unwrap(), &catalog)
                .unwrap()
                .all
                .len(),
            1,
            "a board outside the scope narrows, never errors"
        );
        assert_eq!(
            resolve(&parse("label:équipe board:FLEET-WEB").unwrap(), &catalog)
                .unwrap()
                .all
                .iter()
                .map(|t| match t {
                    ResolvedTerm::Condition(c) => c.values.clone(),
                    ResolvedTerm::Any { .. } => unreachable!(),
                })
                .collect::<Vec<_>>(),
            [
                ResolvedValues::Labels(vec![vec![id("lbl_00000000000000000000000010")]]),
                ResolvedValues::Boards(vec![b1]),
            ],
            "label names fold Unicode case, and board slugs fold case"
        );
        assert!(
            resolve_group_by(&GroupBy::LabelGroup("équipe".into()), &catalog).is_ok(),
            "a label group's name folds Unicode case too"
        );
        let error = resolve(&parse("label:nope").unwrap(), &catalog).unwrap_err();
        assert_eq!(error.value, "nope");
        assert!(
            resolve(&parse("owner:@someone").unwrap(), &catalog).is_err(),
            "an agent the caller didn't look up is unknown"
        );
        catalog.me = None;
        assert!(resolve(&parse("owner:@me").unwrap(), &catalog).is_err());
    }
}
