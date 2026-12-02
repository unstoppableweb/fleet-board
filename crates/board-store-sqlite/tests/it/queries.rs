//! The activity feed's query plan, formerly a unit test in `src/queries.rs`.

use board_core::{ActivityKind, ActivityQuery, ActivityScope, ActivitySince, Timestamp};
use board_store_sqlite::test_support::activity_sql;
use rusqlite::Connection;

#[test]
fn project_activity_uses_bounded_indexed_sequence_ranges()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let query = ActivityQuery {
        scope: ActivityScope::Project(board_core::ProjectId::new()),
        kinds: vec![ActivityKind::Handoff],
        since: Some(ActivitySince::Timestamp(Timestamp(500))),
    };
    let kinds = ["owner_changed", "item_claimed", "item_released"];
    let (sql, values) = activity_sql(&query, Some(99), 11, Some(500), &kinds, 21)?;
    assert_eq!(sql.matches("at>=?").count(), 2);
    assert_eq!(sql.matches("kind IN (?,?,?)").count(), 2);
    assert_eq!(sql.matches("LIMIT ?").count(), 3);

    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE events(
            seq INTEGER PRIMARY KEY,
            tag INTEGER NOT NULL,
            at INTEGER NOT NULL,
            board_id TEXT,
            item_id TEXT,
            actor TEXT,
            actor_name TEXT NOT NULL,
            actor_parent TEXT,
            via TEXT,
            surface TEXT,
            redacted INTEGER NOT NULL DEFAULT 0,
            kind TEXT NOT NULL,
            data TEXT NOT NULL,
            project_id TEXT,
            from_project_id TEXT
         );
         CREATE INDEX events_project ON events(project_id,seq);
         CREATE INDEX events_from_project ON events(from_project_id,seq);",
    )?;
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let details = statement
        .query_map(rusqlite::params_from_iter(values), |row| {
            row.get::<_, String>(3)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(details.iter().any(|detail| {
        detail.contains("SEARCH events USING INDEX events_project")
            && detail.contains("project_id=?")
            && detail.contains("seq>?")
            && detail.contains("seq<?")
    }));
    assert!(details.iter().any(|detail| {
        detail.contains("SEARCH events USING INDEX events_from_project")
            && detail.contains("from_project_id=?")
            && detail.contains("seq>?")
            && detail.contains("seq<?")
    }));
    Ok(())
}

/// A waiting-order page reads only the waits of the agents that its filter
/// names: with one agent, several agents, an OR group of `waiting:`
/// conditions, another condition (a priority), a label condition that binds
/// 5,400 ids, and one board as the scope. Each shape goes through the real
/// small-set decision, below the cap (each agent has one wait) and above it
/// (a cap of 0), for a first page and for a page after a token. Above the
/// cap, a top-level condition with one agent seeks in `items_waiting_since`
/// (migration `0041`) and sorts nothing; every other page searches
/// `items_waiting_on` on `waiting_on`. No page scans `items` or reads another
/// index of it. The check asserts the access path, not the exact plan text.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_order_pages_read_the_waiting_index()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use board_core::filter::{Catalog, CatalogLabel, Direction, QueryOrder, parse, resolve};
    use board_core::{
        ActorRef, AgentKind, AgentName, BoardId, ItemKind, LabelId, NewAgent, Timestamp,
        TokenDigest,
    };
    use board_store::{FilterQuery, Store, WriteCtx};
    use board_store_sqlite::{SqliteStore, test_support::keyed_page_plan};
    use rusqlite::types::Value;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("plans.db");
    let store = SqliteStore::open(&path)?;
    let actor = crate::backend::test_actor(&store).await?;
    let ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
    };
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
    };
    let board = store
        .create_board(&ctx(2), crate::backend::board_input("waiting-plans")?)
        .await?
        .value
        .board;
    let mut catalog = Catalog::new(None, Timestamp(100));
    for (n, name) in ["a", "b", "c"].into_iter().enumerate() {
        let agent = store
            .register_agent(
                &admin,
                NewAgent {
                    name: AgentName::parse(&format!("plan-{name}"))?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                TokenDigest::new([60 + u8::try_from(n)?; 32]),
            )
            .await?
            .value;
        let now = 10 + i64::try_from(n)?;
        let item = store
            .create_item(
                &ctx(now),
                crate::backend::task_input(board.id, &format!("wait on {name}"))?,
                None,
            )
            .await?
            .value
            .item;
        store
            .set_waiting(
                &ctx(now + 10),
                item.id,
                board_core::SetWaiting {
                    agent: agent.id,
                    question: board_core::WaitingQuestion::parse("ready?")?,
                    questions: None,
                },
                board_core::input::Precondition::default(),
            )
            .await?;
        catalog.agents.insert(format!("@{name}"), agent.id);
    }
    // `label:bug` binds 5,400 ids: a driver that bound its agents a second
    // time would fail the bound-value estimate and fall back to a read of
    // every task.
    for _ in 0..5_400 {
        catalog.labels.push(CatalogLabel {
            id: LabelId::new(),
            name: "bug".to_owned(),
            group: None,
        });
    }
    store.close().await?;
    let conn = Connection::open(&path)?;

    // (filter, scope, one agent in a top-level condition)
    let shapes: [(&str, Vec<BoardId>, bool); 7] = [
        ("waiting:@a", Vec::new(), true),
        ("waiting:@a,@b", Vec::new(), false),
        (
            "(waiting:@a OR waiting:@b OR waiting:@c)",
            Vec::new(),
            false,
        ),
        ("waiting:@a priority>=high", Vec::new(), true),
        ("waiting:@a,@b priority>=high", Vec::new(), false),
        ("waiting:@a,@b label:bug", Vec::new(), false),
        ("waiting:@a", vec![board.id], true),
    ];
    let token = vec![
        Value::Integer(15),
        Value::Text("tsk_00000000000000000000000000".to_owned()),
    ];
    let mut failures = Vec::new();
    for (text, boards, one_agent) in shapes {
        for direction in [Direction::Desc, Direction::Asc] {
            let query = FilterQuery {
                boards: boards.clone(),
                kind: ItemKind::Task,
                filter: resolve(&parse(text)?, &catalog)?,
                order: QueryOrder::Waiting(direction),
                now: Timestamp(100),
            };
            for cap in [1_000_usize, 0] {
                for after in [None, Some(token.clone())] {
                    let later = after.is_some();
                    let plan = keyed_page_plan(&conn, &query, cap, after)?;
                    let seeks = one_agent && cap == 0;
                    let index = if seeks {
                        "items_waiting_since"
                    } else {
                        "items_waiting_on"
                    };
                    let searches = |line: &&String| {
                        [
                            format!("SEARCH items USING INDEX {index} (waiting_on=?"),
                            format!("SEARCH items USING COVERING INDEX {index} (waiting_on=?"),
                        ]
                        .iter()
                        .any(|start| line.starts_with(start.as_str()))
                    };
                    let reads_other = |line: &&String| {
                        line.starts_with("SCAN items")
                            || (line.starts_with("SEARCH items USING")
                                && !line.contains("items_waiting_on")
                                && !line.contains("items_waiting_since")
                                && !line.contains("INTEGER PRIMARY KEY"))
                    };
                    if !plan.iter().any(|line| searches(&line))
                        || plan.iter().any(|line| reads_other(&line))
                        || (seeks && plan.iter().any(|line| line.contains("TEMP B-TREE")))
                    {
                        failures.push(format!(
                            "{text} {direction:?} cap={cap} token={later}: {plan:?}"
                        ));
                    }
                }
            }
        }
    }
    let version: String = conn.query_row("SELECT sqlite_version()", [], |row| row.get(0))?;
    assert!(
        failures.is_empty(),
        "SQLite {version}: shapes off their access path (above the cap, one agent searches items_waiting_since on waiting_on and sorts nothing; every other page searches items_waiting_on on waiting_on):\n{}",
        failures.join("\n")
    );
    Ok(())
}
