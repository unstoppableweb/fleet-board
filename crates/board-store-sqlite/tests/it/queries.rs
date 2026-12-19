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
        filters: board_core::ActivityFilters::default(),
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
            client_session TEXT,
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

#[tokio::test(flavor = "multi_thread")]
async fn favorite_pages_probe_only_mandatory_terms()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use board_core::filter::{Catalog, Direction, Grouping, QueryOrder, parse, resolve};
    use board_core::{ItemKind, ItemRef, PageRequest};
    use board_store::{FilterQuery, GroupQuery, Store, WriteCtx};
    use board_store_sqlite::{
        SqliteStore,
        test_support::{keyed_page_plan, set_query_small_set_cap},
    };
    use rusqlite::types::Value;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("plans.db");
    let store = SqliteStore::open(&path)?;
    let mut writer = WriteCtx {
        actor: crate::backend::test_actor(&store).await?,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&writer, crate::backend::board_input("stars")?)
        .await?
        .value
        .board;
    let mut ids = Vec::new();
    for title in ["First", "Middle", "Last"] {
        writer.now.0 += 1;
        let item = store
            .create_item(&writer, crate::backend::task_input(board.id, title)?, None)
            .await?
            .value
            .item;
        if title != "Middle" {
            store.favorite(&writer, ItemRef::Id(item.id)).await?;
        }
        ids.push(item.id);
    }
    let catalog = Catalog::new(writer.actor.id(), Timestamp(10));
    let query = FilterQuery {
        boards: vec![],
        kind: ItemKind::Task,
        filter: resolve(&parse("favorite:me")?, &catalog)?,
        order: QueryOrder::Created(Direction::Asc),
        now: Timestamp(10),
    };
    let alternative = FilterQuery {
        filter: resolve(&parse("(favorite:me OR priority>=none)")?, &catalog)?,
        ..query.clone()
    };
    for cap in [1, 2] {
        set_query_small_set_cap(&store, cap);
        let page = store
            .query_items(query.clone(), PageRequest::new(Some(1), None)?)
            .await?;
        assert_eq!(page.items[0].id, ids[0]);
        assert!(page.next.is_some());
        set_query_small_set_cap(&store, 3 - cap);
        let last = store
            .query_items(query.clone(), PageRequest::new(Some(1), page.next)?)
            .await?;
        assert_eq!(last.items[0].id, ids[2]);
        assert!(last.next.is_none());
        let grouped = store
            .query_groups(
                GroupQuery {
                    query: query.clone(),
                    group_by: Grouping::Board,
                    sub_group_by: Some(Grouping::Priority),
                },
                PageRequest::first(),
            )
            .await?;
        assert_eq!(grouped.groups[0].total, 2);
        assert_eq!(grouped.groups[0].sub_groups[0].total, 2);
        let facets = store.facet_counts(query.clone(), Grouping::Board).await?;
        assert_eq!((facets.total, facets.hidden_by_filters), (2, 1));
        assert_eq!(facets.values[0].count, 2);
        let union = store
            .query_items(alternative.clone(), PageRequest::first())
            .await?;
        assert_eq!(union.items.len(), 3);
    }
    store.close().await?;
    let connection = Connection::open(path)?;
    let token = vec![Value::Integer(2), Value::Text(ids[0].to_string())];
    for after in [None, Some(token)] {
        for (filter, cap, sparse) in [
            (&query, 2, true),
            (&query, 1, false),
            (&alternative, 2, false),
        ] {
            let plan = keyed_page_plan(&connection, filter, cap, after.clone())?;
            let driver = plan
                .iter()
                .any(|line| line.contains("SEARCH favorites") && line.contains("(agent=?)"));
            assert_eq!(driver, sparse, "{plan:?}");
            assert!(
                !plan
                    .iter()
                    .any(|line| line.contains("SCAN favorites") || line.contains("SCAN items")),
                "{plan:?}"
            );
            if !sparse {
                assert!(
                    plan.iter().any(|line| line.contains("items_kind_created")),
                    "{plan:?}"
                );
                assert!(
                    plan.iter()
                        .any(|line| line.contains("agent=?") && line.contains("item=?")),
                    "{plan:?}"
                );
            }
        }
    }
    Ok(())
}

/// A waiting-order page reads only the waits of the agents that its filter
/// names: with one agent, several agents, an OR group of `waiting:`
/// conditions, another condition (a priority), a label condition that binds
/// 5,400 ids, and one board as the scope. Each shape goes through the real
/// small-set decision, below the cap (each agent has one wait) and above it
/// (a cap of 0), for a first page and for a page after a token. Above the
/// cap, each recipient read seeks in `item_waits_active_agent_since`
/// from the page token without a sort. A small set uses the same index
/// and groups its rows by item. Neither path scans `items`.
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
        client_session: None,
    };
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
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

    // (filter, scope, a small set below the cap): an OR group never drives a
    // small set, and the label condition binds too many values for one.
    let shapes: [(&str, Vec<BoardId>, bool); 7] = [
        ("waiting:@a", Vec::new(), true),
        ("waiting:@a,@b", Vec::new(), true),
        (
            "(waiting:@a OR waiting:@b OR waiting:@c)",
            Vec::new(),
            false,
        ),
        ("waiting:@a priority>=high", Vec::new(), true),
        ("waiting:@a,@b priority>=high", Vec::new(), true),
        ("waiting:@a,@b label:bug", Vec::new(), false),
        ("waiting:@a", vec![board.id], true),
    ];
    let token = vec![
        Value::Integer(15),
        Value::Text("tsk_00000000000000000000000000".to_owned()),
    ];
    let mut failures = Vec::new();
    for (text, boards, small_below_cap) in shapes {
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
                    let uses_waits_index = |line: &String| {
                        line.contains(
                            "USING COVERING INDEX item_waits_active_agent_since (agent_id=?",
                        ) || line.contains("USING INDEX item_waits_active_agent_since (agent_id=?")
                    };
                    let is_small = plan.iter().any(|line| {
                        line.starts_with("CO-ROUTINE small")
                            || line.starts_with("MATERIALIZE small")
                    });
                    let seeks = !is_small && plan.iter().any(uses_waits_index);
                    let small = is_small && plan.iter().any(uses_waits_index);
                    let reads_other = |line: &&String| {
                        line.starts_with("SCAN items")
                            || (line.starts_with("SEARCH items USING")
                                && !line.contains("sqlite_autoindex_items_1")
                                && !line.contains("INTEGER PRIMARY KEY"))
                    };
                    let expect_small = cap > 0 && small_below_cap;
                    let from_token = plan
                        .iter()
                        .any(|line| line.contains("(agent_id=? AND (since,item_id)"));
                    if seeks == expect_small
                        || small != expect_small
                        || (seeks && later && !from_token)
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
        "SQLite {version}: expected the active recipient index and a token range for each resumed seek:\n{}",
        failures.join("\n")
    );
    Ok(())
}

/// A waiting-order page for several agents lists the same cards in the same
/// order above the small-set cap (one read per agent, merged) as below it
/// (one sorted read): both directions, pages of four, waits that share a
/// time (the id breaks the tie), and a token from one path that the other
/// path continues. An OR group never reads a small set, so its reference is
/// the same agents in one top-level condition, below the cap; tokens pass
/// between the two filters both ways. The reference is also checked against
/// the order's key.
#[tokio::test(flavor = "multi_thread")]
async fn waiting_order_merge_lists_what_the_sorted_read_lists()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use board_core::filter::{Catalog, Direction, QueryOrder, parse, resolve};
    use board_core::{
        ActorRef, AgentKind, AgentName, ItemKind, NewAgent, PageRequest, Timestamp, TokenDigest,
    };
    use board_store::{FilterQuery, Store, WriteCtx};
    use board_store_sqlite::{SqliteStore, test_support::set_query_small_set_cap};

    // (waiting since, id as text): the order's key, as SQL compares it.
    type Listed = Vec<(Option<i64>, String)>;

    /// Every page (pages of four): the first page of `first` with its
    /// small-set cap, every later page of `rest` with its cap.
    async fn list(
        store: &SqliteStore,
        first: (&FilterQuery, usize),
        rest: (&FilterQuery, usize),
        selected: &[board_core::AgentId],
    ) -> std::result::Result<Listed, Box<dyn std::error::Error>> {
        let mut listed = Vec::new();
        let mut after = None;
        loop {
            let (query, cap) = if after.is_none() { first } else { rest };
            set_query_small_set_cap(store, cap);
            let page = store
                .query_items(query.clone(), PageRequest { limit: 4, after })
                .await?;
            listed.extend(page.items.iter().map(|card| {
                (
                    card.waits
                        .iter()
                        .find(|wait| selected.contains(&wait.agent.id))
                        .map(|wait| wait.since.0),
                    card.id.to_string(),
                )
            }));
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(listed),
            }
        }
    }

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("merge.db"))?;
    let actor = crate::backend::test_actor(&store).await?;
    let ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(2), crate::backend::board_input("waiting-merge")?)
        .await?
        .value
        .board;
    let mut catalog = Catalog::new(None, Timestamp(1_000));
    catalog
        .agents
        .insert("@writer".into(), actor.id().ok_or("missing actor")?);
    let mut agents = Vec::new();
    for (n, name) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let agent = store
            .register_agent(
                &admin,
                NewAgent {
                    name: AgentName::parse(&format!("merge-{name}"))?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                TokenDigest::new([70 + u8::try_from(n)?; 32]),
            )
            .await?
            .value;
        catalog.agents.insert(format!("@{name}"), agent.id);
        agents.push(agent.id);
    }
    // Five more tasks wait on no one.
    for n in 0..38_i64 {
        let mut task = crate::backend::task_input(board.id, &format!("merge {n}"))?;
        task.owner = actor.id();
        let item = store
            .create_item(&ctx(10 + n), task, None)
            .await?
            .value
            .item;
        if n == 32 {
            store
                .set_waiting_with_replace(
                    &ctx(90),
                    item.id,
                    board_core::SetWaiting {
                        agent: agents[3],
                        question: board_core::WaitingQuestion::parse("other?")?,
                        questions: None,
                    },
                    None,
                    board_core::input::Precondition::default(),
                )
                .await?;
        }
        if n < 33 {
            store
                .set_waiting_with_replace(
                    &ctx(200 + n / 4),
                    item.id,
                    board_core::SetWaiting {
                        agent: agents[usize::try_from(n % 3)?],
                        question: board_core::WaitingQuestion::parse("ready?")?,
                        questions: None,
                    },
                    None,
                    board_core::input::Precondition::default(),
                )
                .await?;
        }
    }

    let mut failures = Vec::new();
    // (filter, the filter whose small set gives the sorted reference)
    for (text, reference) in [
        ("waiting:@a,@b", "waiting:@a,@b"),
        ("waiting:@c,@d", "waiting:@c,@d"),
        ("waiting:@b,@c", "waiting:@b,@c"),
        ("owner:@writer waiting:@b,@c", "waiting:@b,@c owner:@writer"),
        ("waiting:@a,@b,@c", "waiting:@a,@b,@c"),
        (
            "(waiting:@a OR waiting:@b OR waiting:@c)",
            "waiting:@a,@b,@c",
        ),
    ] {
        for direction in [Direction::Desc, Direction::Asc] {
            let filter =
                |text: &str| -> std::result::Result<FilterQuery, Box<dyn std::error::Error>> {
                    Ok(FilterQuery {
                        boards: Vec::new(),
                        kind: ItemKind::Task,
                        filter: resolve(&parse(text)?, &catalog)?,
                        order: QueryOrder::Waiting(direction),
                        now: Timestamp(1_000),
                    })
                };
            let selected: Vec<_> = catalog
                .agents
                .iter()
                .filter_map(|(name, id)| text.contains(name.as_str()).then_some(*id))
                .collect();
            let query = filter(text)?;
            let reference = filter(reference)?;
            let sorted = list(&store, (&reference, 1_000), (&reference, 1_000), &selected).await?;
            let mut keyed = sorted.clone();
            keyed.sort_by(|a, b| match direction {
                Direction::Desc => b.cmp(a),
                Direction::Asc => a.cmp(b),
            });
            let waits = 11
                * ["@a", "@b", "@c"]
                    .iter()
                    .filter(|name| text.contains(*name))
                    .count();
            if sorted != keyed || sorted.len() != waits || sorted.iter().any(|(at, _)| at.is_none())
            {
                failures.push(format!(
                    "{text} {direction:?}: the sorted read is off the key"
                ));
            }
            for (first, rest, path) in [
                ((&query, 1_000), (&query, 1_000), "sorted"),
                ((&query, 1_000), (&query, 0), "sorted to merge"),
                ((&query, 0), (&query, 0), "merged"),
                ((&reference, 1_000), (&query, 0), "sorted then merged"),
                ((&query, 0), (&reference, 1_000), "merged then sorted"),
            ] {
                if list(&store, first, rest, &selected).await? != sorted {
                    failures.push(format!("{text} {direction:?}: {path} differs"));
                }
            }
        }
    }
    store.close().await?;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
