//! `query_items` cases:
//!
//! - every field and operator of the filter language, OR groups, `@me`,
//!   slug prefixes and priority ranges
//! - every order in both directions across boards
//! - paging that walks a filtered set to the end with no duplicate and no gap
//! - the bounds

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use board_core::{
    AgentId, BoardId, ContentType, Description, FieldKey, FieldValue, ItemCard, ItemFields, ItemId,
    ItemKind, ItemRef, LabelAppliesTo, LabelName, LabelRef, NewLabel, PageRequest, Priority,
    PullRequestRef, StatusCategory, Timestamp, WaitingQuestion,
    filter::{
        Catalog, CatalogBoard, CatalogLabel, CatalogStatus, Direction, FilterField, FilterOp,
        QueryOrder, ResolvedFilter,
    },
    input::{ItemPatch, MoveTo, NewItem, Position, Precondition},
};

use super::{CaseResult, board_input, context, context_as, item_input, status_input, task_id};
use crate::{BoardWithStatuses, FilterQuery, NewAttachment, Store, StoreError};

/// One minute, the fixtures' clock step: absolute dates in a filter have
/// minute resolution.
const MINUTE: i64 = 60_000;

fn internal(error: impl std::fmt::Display) -> StoreError {
    StoreError::Internal(error.to_string())
}

/// Parses and resolves a filter's text against a catalog.
fn resolve(catalog: &Catalog, text: &str) -> CaseResult<ResolvedFilter> {
    let expr = board_core::filter::parse(text).map_err(|e| internal(format!("{text}: {e}")))?;
    board_core::filter::resolve(&expr, catalog).map_err(|e| internal(format!("{text}: {e}")))
}

/// Reads every page of a query: no page is longer than `limit`, and no card
/// is listed twice (in a page or across pages).
pub(super) async fn read_all(
    store: &Arc<dyn Store>,
    query: &FilterQuery,
    limit: u32,
) -> CaseResult<Vec<ItemCard>> {
    let mut cards: Vec<ItemCard> = Vec::new();
    let mut seen = HashSet::new();
    let mut after = None;
    for _ in 0..1_000 {
        let page = store
            .query_items(query.clone(), PageRequest { limit, after })
            .await?;
        assert!(page.items.len() <= usize::try_from(limit).unwrap_or(usize::MAX));
        for card in page.items {
            assert!(seen.insert(card.id), "{} listed twice", card.title);
            assert_eq!(card.kind, query.kind);
            assert!(card.status_category.is_some());
            cards.push(card);
        }
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(cards),
        }
    }
    Err(internal("the query never ended: a token repeats a page"))
}

fn titles(cards: &[ItemCard]) -> Vec<String> {
    cards.iter().map(|card| card.title.to_string()).collect()
}

/// The fixture for the filter cases.
struct FilterFixture {
    store: Arc<dyn Store>,
    catalog: Catalog,
    boards: Vec<BoardWithStatuses>,
    /// Every task, by title.
    tasks: BTreeMap<String, ItemCard>,
}

impl FilterFixture {
    fn query(&self, filter: ResolvedFilter) -> FilterQuery {
        FilterQuery {
            boards: Vec::new(),
            kind: ItemKind::Task,
            filter,
            order: QueryOrder::Created(Direction::Asc),
            now: self.catalog.now,
        }
    }

    /// Every task, in the `created` order (the order the cases read in).
    fn all(&self) -> Vec<&ItemCard> {
        let mut cards: Vec<&ItemCard> = self.tasks.values().collect();
        cards.sort_by_key(|card| (card.created_at, card.id.to_string()));
        cards
    }

    /// The titles of the tasks `holds` accepts, in the `created` order.
    fn expect(&self, holds: impl Fn(&ItemCard) -> bool) -> Vec<String> {
        self.all()
            .into_iter()
            .filter(|card| holds(card))
            .map(|card| card.title.to_string())
            .collect()
    }

    async fn run(&self, text: &str, limit: u32) -> CaseResult<Vec<String>> {
        let filter = resolve(&self.catalog, text)?;
        Ok(titles(
            &read_all(&self.store, &self.query(filter), limit).await?,
        ))
    }
}

fn task(
    board: &BoardWithStatuses,
    status: usize,
    title: &str,
    priority: Priority,
) -> CaseResult<NewItem> {
    let mut input = item_input(
        board.board.id,
        Some(board.task_statuses[status].id),
        title,
        Position::Bottom,
        None,
        None,
    )?;
    input.priority = priority;
    Ok(input)
}

fn labels(names: &[&str]) -> CaseResult<Vec<LabelRef>> {
    Ok(names
        .iter()
        .map(|name| LabelRef::parse(name))
        .collect::<Result<_, _>>()?)
}

fn fields(pairs: &[(&str, &str)]) -> CaseResult<ItemFields> {
    let mut fields = ItemFields::new();
    for (key, value) in pairs {
        fields.insert(
            FieldKey::parse(key).map_err(internal)?,
            FieldValue::parse(value).map_err(internal)?,
        );
    }
    Ok(fields)
}

/// Three boards (`qf-web`, `qf-api`, `zz-ops`), three people, labels with a
/// group, and tasks that between them set every filtered property.
async fn filter_fixture(
    store: Arc<dyn Store>,
    comment_mention_fallback: bool,
) -> CaseResult<FilterFixture> {
    let me_ctx = context(store.as_ref(), MINUTE).await?;
    let me = me_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let statuses = || -> CaseResult<_> {
        Ok(Some(vec![
            status_input("Todo", StatusCategory::Queued)?,
            status_input("Doing", StatusCategory::Active)?,
            status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let mut boards = Vec::new();
    for slug in ["qf-web", "qf-api", "zz-ops"] {
        boards.push(
            store
                .create_board(&me_ctx, board_input(slug, statuses()?)?)
                .await?
                .value,
        );
    }
    let mut people = BTreeMap::new();
    for name in ["qf-alice", "qf-bob"] {
        let ctx = context_as(store.as_ref(), name, MINUTE).await?;
        for board in &boards {
            store.join_board(&ctx, board.board.id).await?;
        }
        people.insert(name, ctx);
    }
    let alice_ctx = people
        .get("qf-alice")
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    let alice = alice_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let bob = people
        .get("qf-bob")
        .and_then(|ctx| ctx.actor.id())
        .ok_or(StoreError::Unauthorized)?;
    let (web, api, ops) = (&boards[0], &boards[1], &boards[2]);

    // Labels: `area` is a group with the member `ui`.
    let label = |name: &str, group| -> CaseResult<NewLabel> {
        Ok(NewLabel {
            name: LabelName::parse(name)?,
            color: None,
            description: None,
            group,
            applies_to: LabelAppliesTo::Any,
        })
    };
    let mut catalog_labels = Vec::new();
    for (board, name) in [(web, "bug"), (web, "perf"), (api, "bug")] {
        let made = store
            .create_label(&me_ctx, board.board.id, label(name, None)?)
            .await?
            .value;
        catalog_labels.push(CatalogLabel {
            id: made.id,
            name: name.to_owned(),
            group: None,
        });
    }
    let area = store
        .create_label(&me_ctx, web.board.id, label("area", None)?)
        .await?
        .value;
    let ui = store
        .create_label(&me_ctx, web.board.id, label("ui", Some(area.id))?)
        .await?
        .value;
    catalog_labels.push(CatalogLabel {
        id: area.id,
        name: "area".into(),
        group: None,
    });
    catalog_labels.push(CatalogLabel {
        id: ui.id,
        name: "ui".into(),
        group: Some(area.id),
    });

    let mut clock = 2 * MINUTE;
    let mut tick = || {
        clock += MINUTE;
        clock
    };
    let mut created: BTreeMap<String, ItemCard> = BTreeMap::new();
    let create = async |store: &Arc<dyn Store>,
                        ctx: &crate::WriteCtx,
                        input: NewItem|
           -> CaseResult<ItemCard> {
        Ok(store.create_item(ctx, input, None).await?.value.item)
    };

    // Estimates on the web and api boards; ops keeps estimates off.
    for board in [web, api] {
        store
            .update_board(
                &context(store.as_ref(), MINUTE).await?,
                board.board.id,
                board_core::BoardPatch {
                    estimate_scale: Some(board_core::EstimateScale::Linear),
                    ..board_core::BoardPatch::default()
                },
            )
            .await?;
    }
    let mut w1 = task(web, 0, "Fix login crash", Priority::High)?;
    w1.owner = Some(me);
    w1.estimate = Some(board_core::Estimate::try_from(3)?);
    // Due dates against the fixture's reference date 2026-11-16.
    w1.due = Some(board_core::DueDate::parse("2026-11-20")?);
    w1.labels = labels(&["bug"])?;
    w1.subscribers = vec![bob];
    w1.pull_requests = vec![PullRequestRef::parse("acme/web#1")?];
    w1.fields = fields(&[("env", "prod")])?;
    w1.description = Description::parse("ping @qf-bob")?;
    let w1_ctx = context(store.as_ref(), tick()).await?;
    let w1 = match store.create_item(&w1_ctx, w1.clone(), None).await {
        Ok(written) => written.value.item,
        Err(StoreError::Unsupported(_)) if comment_mention_fallback => {
            w1.description = Description::default();
            let item = create(&store, &w1_ctx, w1).await?;
            store
                .add_comment(
                    &w1_ctx,
                    item.id,
                    board_core::CommentBody::parse("ping @qf-bob")?,
                    board_core::CommentKind::Comment,
                    None,
                    board_core::Precondition::default(),
                )
                .await?;
            store.get_item(item.id).await?.value.card
        }
        Err(error) => return Err(error),
    };

    let mut w2 = task(web, 1, "Signup flow", Priority::Urgent)?;
    w2.owner = Some(alice);
    w2.labels = labels(&["bug", "perf"])?;
    w2.fields = fields(&[("env", "dev")])?;
    w2.due = Some(board_core::DueDate::parse("2026-11-10")?);
    let mut alice_now = alice_ctx.clone();
    alice_now.now = Timestamp(tick());
    let w2 = create(&store, &alice_now, w2).await?;

    // Done below, so its past due date is not overdue.
    let mut w3 = task(web, 1, "Write docs", Priority::None)?;
    w3.due = Some(board_core::DueDate::parse("2026-11-01")?);
    let w3 = create(&store, &context(store.as_ref(), tick()).await?, w3).await?;

    let mut w4 = task(web, 0, "Login button color", Priority::Low)?;
    // Day 8 after the reference date: not "soon" (the window ends at day 7).
    w4.due = Some(board_core::DueDate::parse("2026-11-24")?);
    w4.owner = Some(bob);
    w4.labels = labels(&["ui"])?;
    w4.parent = Some(task_id(w1.id)?);
    let w4 = create(&store, &context(store.as_ref(), tick()).await?, w4).await?;

    let mut w5 = task(web, 1, "Blocked migration", Priority::Medium)?;
    // Day 7 after the reference date: the last day of "soon".
    w5.due = Some(board_core::DueDate::parse("2026-11-23")?);
    w5.dependencies = vec![task_id(w1.id)?];
    w5.pull_requests = vec![PullRequestRef::parse("acme/api#7")?];
    let w5 = create(&store, &context(store.as_ref(), tick()).await?, w5).await?;

    let mut p1 = item_input(
        web.board.id,
        None,
        "Project one",
        Position::Bottom,
        None,
        None,
    )?;
    p1.kind = ItemKind::Project;
    let p1 = create(&store, &context(store.as_ref(), tick()).await?, p1).await?;
    let ItemId::Project(p1_id) = p1.id else {
        return Err(internal("a project fixture expected"));
    };
    let mut w6 = task(web, 0, "Project task", Priority::Low)?;
    w6.project = Some(p1_id);
    let w6 = create(&store, &context(store.as_ref(), tick()).await?, w6).await?;

    let mut a1 = task(api, 1, "API login token", Priority::High)?;
    a1.owner = Some(me);
    a1.estimate = Some(board_core::Estimate::try_from(1)?);
    a1.due = Some(board_core::DueDate::parse("2026-11-16")?);
    a1.labels = labels(&["bug"])?;
    let a1 = create(&store, &context(store.as_ref(), tick()).await?, a1).await?;
    let mut a2 = task(api, 0, "API cleanup", Priority::Urgent)?;
    a2.estimate = Some(board_core::Estimate::try_from(5)?);
    // Done below, so its near due date is not "soon".
    a2.due = Some(board_core::DueDate::parse("2026-11-18")?);
    let a2 = create(&store, &context(store.as_ref(), tick()).await?, a2).await?;
    let mut o1 = task(ops, 0, "Ops ÜBERSICHT rota", Priority::Urgent)?;
    o1.owner = Some(alice);
    let o1 = create(&store, &context(store.as_ref(), tick()).await?, o1).await?;

    let first_wait = tick();
    store
        .set_waiting(
            &context(store.as_ref(), first_wait).await?,
            w2.id,
            board_core::SetWaiting {
                agent: bob,
                question: WaitingQuestion::parse("ready?").map_err(internal)?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    for (item, since) in [(w2.id, first_wait + 1), (w1.id, first_wait + 2)] {
        alice_now.now = Timestamp(since);
        store
            .set_waiting_with_replace(
                &alice_now,
                item,
                board_core::SetWaiting {
                    agent: me,
                    question: WaitingQuestion::parse("Check this?").map_err(internal)?,
                    questions: None,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    store
        .add_attachment(
            &context(store.as_ref(), tick()).await?,
            NewAttachment {
                item: w3.id,
                comment: None,
                blob: super::attachments::fixture_blob_digest("query-fixture", 4)?,
                name: board_core::AttachmentName::sanitize("notes.txt"),
                content_type: ContentType::parse("text/plain").map_err(internal)?,
                quota_bytes: u64::MAX,
                total_quota_bytes: u64::MAX,
                if_owner: None,
                if_board: None,
            },
        )
        .await?;
    for (item, board) in [(w3.id, web), (a2.id, api)] {
        store
            .move_item(
                &context(store.as_ref(), tick()).await?,
                item,
                MoveTo {
                    status: board.task_statuses[2].id,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    // A later owner write refreshes one owner's activity (for `stale`).
    store
        .update_item(
            &context(store.as_ref(), tick() + 30 * MINUTE).await?,
            a1.id,
            ItemPatch {
                priority: Some(Priority::High),
                title: Some(board_core::ItemTitle::parse("API login token v2")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;

    for item in [w2.id, w3.id, a1.id, p1.id] {
        store.favorite(&me_ctx, ItemRef::Id(item)).await?;
    }
    store.favorite(&alice_ctx, ItemRef::Id(o1.id)).await?;
    for card in [w1, w2, w3, w4, w5, w6, a1, a2, o1] {
        let card = store.get_item(card.id).await?.value.card;
        created.insert(card.title.to_string(), card);
    }
    let mut catalog = Catalog::new(Some(me), Timestamp(clock + 40 * MINUTE));
    catalog.today = board_core::DueDate::parse("2026-11-16")?;
    for board in &boards {
        catalog.boards.push(CatalogBoard {
            id: board.board.id,
            slug: board.board.slug.to_string(),
        });
        for status in board.task_statuses.iter().chain(&board.project_statuses) {
            catalog.statuses.push(CatalogStatus {
                id: status.id,
                name: status.name.to_string(),
            });
        }
    }
    catalog.labels = catalog_labels;
    catalog.agents.insert("@qf-alice".into(), alice);
    catalog.agents.insert("@qf-bob".into(), bob);
    let web_ref = |card: &ItemCard| format!("qf-web#{}", card.number);
    catalog.items.insert(web_ref(&p1), p1.id);
    for card in created.values() {
        if card.board_id == web.board.id {
            catalog.items.insert(web_ref(card), card.id);
        }
    }
    Ok(FilterFixture {
        store,
        catalog,
        boards,
        tasks: created,
    })
}

/// Every field of the filter language.
const FIELDS: [FilterField; 29] = [
    FilterField::Status,
    FilterField::StatusCategory,
    FilterField::Owner,
    FilterField::Creator,
    FilterField::Subscriber,
    FilterField::WaitingOn,
    FilterField::Mentioned,
    FilterField::Favorite,
    FilterField::Project,
    FilterField::Parent,
    FilterField::Board,
    FilterField::Priority,
    FilterField::Estimate,
    FilterField::Due,
    FilterField::Label,
    FilterField::Blocked,
    FilterField::HasPr,
    FilterField::HasAttachments,
    FilterField::HasSubtasks,
    FilterField::Pr,
    FilterField::Repo,
    FilterField::Field,
    FilterField::Title,
    FilterField::Created,
    FilterField::Updated,
    FilterField::StatusChanged,
    FilterField::Completed,
    FilterField::Stale,
    FilterField::OwnerState,
];

/// Every operator of the filter language.
const OPS: [FilterOp; 18] = [
    FilterOp::Is,
    FilterOp::IsNot,
    FilterOp::AnyOf,
    FilterOp::NoneOf,
    FilterOp::Empty,
    FilterOp::NotEmpty,
    FilterOp::Prefix,
    FilterOp::AtLeast,
    FilterOp::AtMost,
    FilterOp::IncludesAny,
    FilterOp::IncludesAll,
    FilterOp::IncludesNone,
    FilterOp::Contains,
    FilterOp::Before,
    FilterOp::After,
    FilterOp::True,
    FilterOp::False,
    FilterOp::LongerThan,
];

/// Checks `query_items` filters:
///
/// - Each card-evaluable filter selects exactly what the card evaluator
///   (`filter::eval`) accepts.
/// - Each server-only filter (mentions, title text, relative times, `stale`,
///   owner state) selects the expected tasks.
/// - Together the cases use every field and every operator.
pub async fn query_items_filter_contract(store: Arc<dyn Store>) -> CaseResult {
    filter_cases(store, true, false).await
}

/// The full filter contract including groups and facets, seeding the
/// mention fixture via a comment when item-description mentions are
/// deferred.
#[doc(hidden)]
pub async fn query_items_filter_with_comment_mentions_contract(
    store: Arc<dyn Store>,
) -> CaseResult {
    filter_cases(store, true, true).await
}

/// The filter cases without the `query_groups` and `facet_counts`
/// assertions, for a store that serves `query_items` before them.
#[doc(hidden)]
pub async fn query_items_filter_without_groups_contract(store: Arc<dyn Store>) -> CaseResult {
    filter_cases(store, false, true).await
}

async fn filter_cases(
    store: Arc<dyn Store>,
    include_groups: bool,
    comment_mention_fallback: bool,
) -> CaseResult {
    let fx = Box::pin(filter_fixture(store, comment_mention_fallback)).await?;
    let task_ref = |title: &str| -> CaseResult<String> {
        fx.tasks
            .get(title)
            .map(|card| format!("qf-web#{}", card.number))
            .ok_or_else(|| internal(format!("no task {title}")))
    };
    let project = fx
        .tasks
        .get("Project task")
        .and_then(|card| card.project_id)
        .map(|id| ItemId::from(id).to_string())
        .ok_or_else(|| internal("no project"))?;
    let project_ref = fx
        .catalog
        .items
        .iter()
        .find(|(_, id)| id.to_string() == project)
        .map(|(text, _)| text.clone())
        .ok_or_else(|| internal("no project ref"))?;
    let (parent, w5) = (task_ref("Fix login crash")?, task_ref("Blocked migration")?);
    let minute = |n: i64| format!("1970-01-01T00:{n:02}Z");

    // Card-evaluable: the card evaluator is the model.
    let card_cases: Vec<String> = [
        "",
        "status:Todo",
        "status:Todo,Doing",
        "-status:Done",
        "-status:Todo,Done",
        "status-category:active",
        "category:queued,done",
        "-category:done",
        "-category:done,active",
        "owner:@me",
        "owner:@qf-alice,@qf-bob",
        "-owner:@me",
        "-owner:@me,@qf-alice",
        "owner:none",
        "-owner:none",
        "creator:@qf-alice",
        "creator:@me,@qf-alice",
        "-creator:@me",
        "-creator:@me,@qf-bob",
        "subscriber:@qf-bob",
        "subscriber:@qf-bob,@qf-alice",
        "-subscriber:@qf-bob",
        "-subscriber:@me,@qf-bob",
        "subscriber:none",
        "-subscriber:none",
        "waiting:@me",
        "-waiting:@me",
        "waiting:@qf-bob",
        "waiting:@qf-bob,@me",
        "-waiting:@qf-bob",
        "-waiting:@qf-bob,@me",
        "waiting:none",
        "-waiting:none",
        "board:qf-web",
        "board:qf-web,zz-ops",
        "-board:qf-web",
        "-board:qf-web,qf-api",
        "board:qf-*",
        "board:zz-*",
        "board:nowhere-*",
        "priority:high",
        "priority:high,urgent",
        "-priority:high",
        "-priority:none,low",
        "priority>=high",
        "priority>=none",
        "priority<=low",
        "priority<=urgent",
        "label:bug",
        "label:bug,ui",
        "label:bug+perf",
        "label:area",
        "-label:bug",
        "-label:bug,area",
        "label:none",
        "-label:none",
        "is:blocked",
        "-is:blocked",
        "has:pr",
        "-has:pr",
        "has:attachments",
        "-has:attachments",
        "has:subtasks",
        "-has:subtasks",
        "pr:acme/web#1",
        "pr:acme/web#1,acme/api#7",
        "-pr:acme/web#1",
        "-pr:acme/web#1,acme/api#7",
        "repo:acme/api",
        "repo:acme/api,acme/web",
        "-repo:acme/web",
        "-repo:acme/web,acme/api",
        "field.env:prod",
        "field.env:prod,dev",
        "-field.env:prod",
        "-field.env:prod,dev",
        "field.env:none",
        "-field.env:none",
        "completed:none",
        "-completed:none",
        "estimate:3",
        "estimate:1,5",
        "-estimate:5",
        "-estimate:1,3",
        "estimate>=3",
        "estimate<=1",
        "estimate>=0",
        "estimate:none",
        "-estimate:none",
        "(estimate>=5 OR owner:@me)",
        "due:2026-11-20",
        "due:2026-11-20,2026-11-01",
        "-due:2026-11-20",
        "-due:2026-11-20,2026-11-10",
        "due>=2026-11-16",
        "due<=2026-11-16",
        "due:none",
        "-due:none",
        "(due:none OR priority:urgent)",
        "(owner:@me OR priority:urgent)",
        "(label:perf OR is:blocked) -status:Done",
        "(board:zz-* OR status:Doing) priority>=medium",
        "status:Doing owner:@qf-alice label:bug,perf -label:ui priority>=high board:qf-*",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain([
        format!("project:{project_ref}"),
        format!("-project:{project_ref}"),
        "project:none".to_owned(),
        "-project:none".to_owned(),
        format!("parent:{parent}"),
        format!("parent:{parent},{w5}"),
        format!("-parent:{parent}"),
        format!("-parent:{parent},{w5}"),
        "parent:none".to_owned(),
        "-parent:none".to_owned(),
        format!("created<{}", minute(6)),
        format!("created>{}", minute(6)),
        format!("updated>{}", minute(9)),
        format!("status-changed<{}", minute(9)),
        format!("completed>{}", minute(0)),
        format!("completed<{}", minute(59)),
    ])
    .collect();
    let mut used: BTreeSet<(String, String)> = BTreeSet::new();
    let mut note = |text: &str| -> CaseResult {
        let expr = board_core::filter::parse(text).map_err(|e| internal(format!("{text}: {e}")))?;
        for condition in expr.conditions() {
            used.insert((
                format!("{:?}", condition.field),
                format!("{:?}", condition.op),
            ));
        }
        Ok(())
    };
    for text in &card_cases {
        note(text)?;
        let filter = resolve(&fx.catalog, text)?;
        assert!(
            fx.tasks
                .values()
                .all(|card| board_core::filter::eval(&filter, card).is_some()),
            "{text}: the card evaluator decides every card-evaluable case"
        );
        let expected = fx.expect(|card| board_core::filter::eval(&filter, card) == Some(true));
        assert_eq!(fx.run(text, 200).await?, expected, "{text}");
        assert_eq!(fx.run(text, 2).await?, expected, "{text}, pages of 2");
    }

    for text in [
        "waiting:@me",
        "waiting:@qf-bob,@me",
        "(waiting:@me OR waiting:@qf-bob)",
    ] {
        let mut query = fx.query(resolve(&fx.catalog, text)?);
        query.order = QueryOrder::Waiting(Direction::Desc);
        assert_eq!(
            titles(&read_all(&fx.store, &query, 1).await?),
            ["Fix login crash", "Signup flow"],
            "{text}"
        );
    }

    // Server-only: explicit expectations.
    let now = fx.catalog.now.0;
    let owned_before = |cutoff: i64| {
        fx.expect(|card| {
            card.owner.is_some() && card.owner_liveness_at().is_some_and(|at| at.0 < cutoff)
        })
    };
    let owner_ids: HashSet<AgentId> = fx
        .tasks
        .values()
        .filter_map(|card| card.owner.as_ref().map(|owner| owner.id))
        .collect();
    assert!(owner_ids.len() >= 3, "three owners");
    let everyone_but =
        |excluded: &[&str]| fx.expect(|card| !excluded.contains(&card.title.as_str()));
    let server_cases: Vec<(String, Vec<String>)> = vec![
        (
            "favorite:me".into(),
            vec![
                "Signup flow".into(),
                "Write docs".into(),
                "API login token v2".into(),
            ],
        ),
        (
            "(favorite:me OR board:zz-ops)".into(),
            fx.expect(|card| {
                card.board_id == fx.boards[2].board.id
                    || matches!(
                        card.title.as_str(),
                        "Signup flow" | "Write docs" | "API login token v2"
                    )
            }),
        ),
        ("mentioned:@qf-bob".into(), vec!["Fix login crash".into()]),
        (
            "mentioned:@qf-bob,@qf-alice".into(),
            vec!["Fix login crash".into()],
        ),
        (
            "-mentioned:@qf-bob".into(),
            everyone_but(&["Fix login crash"]),
        ),
        (
            "-mentioned:@qf-bob,@qf-alice".into(),
            everyone_but(&["Fix login crash"]),
        ),
        ("mentioned:none".into(), everyone_but(&["Fix login crash"])),
        ("-mentioned:none".into(), vec!["Fix login crash".into()]),
        (
            "login".into(),
            fx.expect(|card| card.title.as_str().to_lowercase().contains("login")),
        ),
        (
            r#"title:"API""#.into(),
            fx.expect(|card| card.title.as_str().contains("API")),
        ),
        ("übersicht".into(), vec!["Ops ÜBERSICHT rota".into()]),
        (
            "updated<45m".into(),
            fx.expect(|card| card.updated_at.0 > now - 45 * MINUTE),
        ),
        (
            "updated>45m".into(),
            fx.expect(|card| card.updated_at.0 < now - 45 * MINUTE),
        ),
        ("stale:45m".into(), owned_before(now - 45 * MINUTE)),
        ("stale:2h".into(), owned_before(now - 120 * MINUTE)),
        (
            "owner-state:active".into(),
            fx.expect(|card| card.owner.is_some()),
        ),
        ("owner-state:disabled".into(), Vec::new()),
        (
            "owner-state:active,disabled".into(),
            fx.expect(|card| card.owner.is_some()),
        ),
        (
            "-owner-state:active".into(),
            fx.expect(|card| card.owner.is_none()),
        ),
        (
            "-owner-state:active,disabled".into(),
            fx.expect(|card| card.owner.is_none()),
        ),
        // Today is 2026-11-16. Overdue and soon skip completed items
        // ("Write docs" and "API cleanup" are done).
        ("due:overdue".into(), vec!["Signup flow".into()]),
        (
            "due:soon".into(),
            fx.expect(|card| {
                ["Fix login crash", "API login token v2", "Blocked migration"]
                    .contains(&card.title.as_str())
            }),
        ),
        (
            "due:overdue,soon".into(),
            fx.expect(|card| {
                [
                    "Fix login crash",
                    "API login token v2",
                    "Signup flow",
                    "Blocked migration",
                ]
                .contains(&card.title.as_str())
            }),
        ),
        ("-due:overdue".into(), everyone_but(&["Signup flow"])),
        (
            "-due:soon".into(),
            everyone_but(&["Fix login crash", "API login token v2", "Blocked migration"]),
        ),
        (
            "(due:overdue OR owner:@me)".into(),
            fx.expect(|card| {
                card.title.as_str() == "Signup flow"
                    || card
                        .owner
                        .as_ref()
                        .is_some_and(|o| Some(o.id) == fx.catalog.me)
            }),
        ),
        ("priority:none".into(), vec!["Write docs".into()]),
        ("-priority:none".into(), everyone_but(&["Write docs"])),
    ];
    for (text, expected) in &server_cases {
        note(text)?;
        assert_eq!(&fx.run(text, 200).await?, expected, "{text}");
        assert_eq!(&fx.run(text, 3).await?, expected, "{text}, pages of 3");
    }
    // The stale and relative cases split the owned tasks (they test a cutoff).
    assert_ne!(owned_before(now - 45 * MINUTE), Vec::<String>::new());
    assert_ne!(
        owned_before(now - 45 * MINUTE),
        fx.expect(|card| card.owner.is_some())
    );

    // Every field and every operator has a case.
    for field in FIELDS {
        assert!(
            used.iter().any(|(f, _)| *f == format!("{field:?}")),
            "no case for {field:?}"
        );
    }
    for op in OPS {
        assert!(
            used.iter().any(|(_, o)| *o == format!("{op:?}")),
            "no case for {op:?}"
        );
    }

    // `@me` is the caller the catalog names: another caller sees other tasks.
    let mut as_alice = fx.catalog.clone();
    as_alice.me = fx.catalog.agents.get("@qf-alice").copied();
    let alice_filter = resolve(&as_alice, "owner:@me")?;
    assert_eq!(
        titles(&read_all(&fx.store, &fx.query(alice_filter), 50).await?),
        fx.expect(|card| card.owner.as_ref().map(|o| o.id) == as_alice.me)
    );

    // The scope: a `board:` term inside a scope narrows it, and a board
    // outside the scope (resolved to nothing) matches nothing.
    let web = fx.boards[0].board.id;
    let mut scoped = fx.query(resolve(&fx.catalog, "priority>=low")?);
    scoped.boards = vec![web];
    assert_eq!(
        titles(&read_all(&fx.store, &scoped, 50).await?),
        fx.expect(|card| card.board_id == web && card.priority >= Priority::Low)
    );
    let mut narrow = fx.catalog.clone();
    narrow.boards.retain(|board| board.id == web);
    let mut outside = fx.query(resolve(&narrow, "board:zz-ops")?);
    outside.boards = vec![web];
    assert_eq!(
        titles(&read_all(&fx.store, &outside, 50).await?),
        Vec::<String>::new()
    );

    // Projects are their own kind.
    let mut projects = fx.query(ResolvedFilter::default());
    projects.kind = ItemKind::Project;
    assert_eq!(
        titles(&read_all(&fx.store, &projects, 50).await?),
        vec!["Project one".to_owned()]
    );
    Box::pin(favorite_queries(&fx, include_groups)).await?;
    Ok(())
}

async fn favorite_queries(fixture: &FilterFixture, include_groups: bool) -> CaseResult {
    use board_core::filter::Grouping;
    let store = &fixture.store;
    let filter = resolve(&fixture.catalog, "favorite:me")?;
    assert!(
        fixture
            .tasks
            .values()
            .all(|card| board_core::filter::eval(&filter, card).is_none())
    );
    let query = fixture.query(filter);
    let mut projects = query.clone();
    projects.kind = ItemKind::Project;
    assert_eq!(
        titles(&read_all(store, &projects, 1).await?),
        ["Project one"]
    );
    let mut other = fixture.catalog.clone();
    other.me = Some(other.agents["@qf-alice"]);
    let other_query = fixture.query(resolve(&other, "favorite:me")?);
    assert_eq!(
        titles(&read_all(store, &other_query, 1).await?),
        fixture.expect(|card| card.board_id == fixture.boards[2].board.id)
    );

    let selected = ["Signup flow", "Write docs", "API login token v2"];
    for order in [
        QueryOrder::Created(Direction::Asc),
        QueryOrder::Updated(Direction::Desc),
        QueryOrder::Title(Direction::Asc),
        QueryOrder::Completed(Direction::Desc),
        QueryOrder::Unified,
        QueryOrder::Rank,
    ] {
        let boards = if order == QueryOrder::Rank {
            vec![fixture.boards[0].board.id]
        } else {
            vec![]
        };
        let cards: Vec<_> = selected
            .iter()
            .map(|title| &fixture.tasks[*title])
            .filter(|card| boards.is_empty() || boards.contains(&card.board_id))
            .cloned()
            .collect();
        let expected = model_order(order, &fixture.boards, &cards)?;
        let page = FilterQuery {
            boards,
            order,
            ..query.clone()
        };
        let walk = FilterQuery {
            filter: without_small_set(&query.filter),
            ..page.clone()
        };
        let pages = pages_of(store, &[&page], 1).await?;
        let ids: Vec<_> = pages
            .iter()
            .flat_map(|(items, _)| items.iter().copied())
            .collect();
        assert_eq!(ids, expected, "{order}");
        assert_eq!(pages, pages_of(store, &[&walk], 1).await?);
        assert_eq!(pages, pages_of(store, &[&page, &walk], 1).await?);
        assert_eq!(pages, pages_of(store, &[&walk, &page], 1).await?);
    }
    if !include_groups {
        return Ok(());
    }

    let groups = store
        .query_groups(
            crate::GroupQuery {
                query: query.clone(),
                group_by: Grouping::Board,
                sub_group_by: None,
            },
            PageRequest::new(Some(1), None)?,
        )
        .await?;
    let web = groups
        .groups
        .iter()
        .find(|group| group.key == fixture.boards[0].board.id.to_string())
        .ok_or_else(|| internal("missing group"))?;
    assert_eq!(web.total, 2);
    assert_eq!(titles(&web.items), ["Signup flow"]);
    assert!(web.next.is_some());
    let mut narrowed = query;
    let group = Grouping::Board.key_condition(&web.key).map_err(internal)?;
    narrowed
        .filter
        .all
        .push(board_core::filter::ResolvedTerm::Condition(group));
    let continuation = store
        .query_items(narrowed, PageRequest::new(Some(1), web.next.clone())?)
        .await?;
    assert_eq!(titles(&continuation.items), ["Write docs"]);
    assert!(continuation.next.is_none());
    let high = fixture.query(resolve(&fixture.catalog, "favorite:me priority:high")?);
    let facets = store.facet_counts(high, Grouping::Priority).await?;
    assert_eq!(facets.total, 1);
    assert_eq!(facets.hidden_by_filters, 8);
    assert_eq!(
        facets.values.iter().map(|value| value.count).sum::<u64>(),
        3
    );
    Ok(())
}

/// A card's sort key in one order, built from the card and its board, as
/// strings and integers compared the documented way.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum KeyPart {
    Int(i64),
    RevInt(Reverse<i64>),
    Text(String),
    RevText(Reverse<String>),
}

fn model_key(
    order: QueryOrder,
    boards: &[BoardWithStatuses],
    card: &ItemCard,
) -> CaseResult<Vec<KeyPart>> {
    use KeyPart::{Int, RevInt, RevText, Text};
    let id = card.id.to_string();
    let board = boards
        .iter()
        .find(|board| board.board.id == card.board_id)
        .ok_or_else(|| internal("card of an unknown board"))?;
    let status = board
        .task_statuses
        .iter()
        .find(|status| status.id == card.status_id)
        .ok_or_else(|| internal("card in an unknown status"))?;
    let keyed = |value: i64, direction: Direction| match direction {
        Direction::Asc => vec![Int(value), Text(id.clone())],
        Direction::Desc => vec![RevInt(Reverse(value)), RevText(Reverse(id.clone()))],
    };
    Ok(match order {
        QueryOrder::Rank => vec![
            Int(i64::from(status.position)),
            Text(status.id.to_string()),
            Text(card.rank.as_str().to_owned()),
            Text(id),
        ],
        QueryOrder::Unified => vec![
            RevInt(Reverse(card.priority.level())),
            Text(board.board.slug.to_string()),
            Text(board.board.id.to_string()),
            Int(i64::from(status.position)),
            Text(status.id.to_string()),
            Text(card.rank.as_str().to_owned()),
            Text(id),
        ],
        QueryOrder::Priority(d) => keyed(card.priority.level(), d),
        QueryOrder::Created(d) => keyed(card.created_at.0, d),
        QueryOrder::Updated(d) => keyed(card.updated_at.0, d),
        QueryOrder::StatusChanged(d) => keyed(card.status_changed_at.0, d),
        // ASCII letters compare without case, then bytewise. Ties break by id.
        QueryOrder::Title(d) => {
            let folded = card.title.as_str().to_ascii_lowercase();
            match d {
                Direction::Asc => vec![Text(folded), Text(id)],
                Direction::Desc => vec![RevText(Reverse(folded)), RevText(Reverse(id))],
            }
        }
        // Not complete comes last in both directions.
        QueryOrder::Completed(d) => {
            let done = card.completed_at.map(|at| at.0);
            let mut key = vec![Int(i64::from(done.is_none()))];
            key.extend(keyed(done.unwrap_or(0), d));
            key
        }
        // Not estimated comes last in both directions.
        QueryOrder::Estimate(d) => {
            let points = card.estimate.map(|e| i64::from(e.points()));
            let mut key = vec![Int(i64::from(points.is_none()))];
            key.extend(keyed(points.unwrap_or(0), d));
            key
        }
        // No due date comes last in both directions.
        QueryOrder::Due(d) => {
            let days = card.due.map(board_core::DueDate::days);
            let mut key = vec![Int(i64::from(days.is_none()))];
            key.extend(keyed(days.unwrap_or(0), d));
            key
        }
        // Only cards with a wait.
        QueryOrder::Waiting(d) => keyed(
            card.waiting_since
                .ok_or_else(|| internal("a waiting order over a card with no wait"))?
                .0,
            d,
        ),
    })
}

/// A model predicate over a card.
type CardTest = fn(&ItemCard) -> bool;

/// The expected order of `cards` (already filtered).
fn model_order(
    order: QueryOrder,
    boards: &[BoardWithStatuses],
    cards: &[ItemCard],
) -> CaseResult<Vec<ItemId>> {
    let mut keyed = cards
        .iter()
        .map(|card| Ok((model_key(order, boards, card)?, card.id)))
        .collect::<CaseResult<Vec<_>>>()?;
    keyed.sort();
    Ok(keyed.into_iter().map(|(_, id)| id).collect())
}

/// Checks `query_items` orders across three boards:
///
/// - each keyed order in both directions, and the unified order
/// - rank on one board
/// - paging of every size, which walks the filtered set to the end in order
/// - the bounds: `rank` across boards, a token of another order, the page
///   size, the kind and an unknown board
pub async fn query_items_order_contract(store: Arc<dyn Store>) -> CaseResult {
    let statuses = || -> CaseResult<_> {
        Ok(Some(vec![
            status_input("Todo", StatusCategory::Queued)?,
            status_input("Doing", StatusCategory::Active)?,
            status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let mut boards = Vec::new();
    // Created out of slug order, so creation order is not the board order.
    for slug in ["qo-mid", "qo-alpha", "qo-zeta"] {
        boards.push(
            store
                .create_board(
                    &context(store.as_ref(), MINUTE).await?,
                    board_input(slug, statuses()?)?,
                )
                .await?
                .value,
        );
    }
    // Estimates on the first two boards (repeated values, so the id
    // tie-break shows); none on the third, so "not estimated" comes last.
    for board in &boards[..2] {
        store
            .update_board(
                &context(store.as_ref(), MINUTE).await?,
                board.board.id,
                board_core::BoardPatch {
                    estimate_scale: Some(board_core::EstimateScale::Linear),
                    ..board_core::BoardPatch::default()
                },
            )
            .await?;
    }
    let priorities = [
        Priority::None,
        Priority::Urgent,
        Priority::Low,
        Priority::High,
        Priority::Medium,
    ];
    // Titles tie without case ("beta", "Beta"), and some tasks share a
    // creation time, so the id tie-break shows.
    let names = [
        "alpha", "Beta", "beta", "Gamma", "delta", "Epsilon", "zeta", "Eta",
    ];
    let mut ids = Vec::new();
    for (b, board) in boards.iter().enumerate() {
        for n in 0..8 {
            let now = MINUTE * (2 + i64::try_from(n / 2).map_err(internal)?);
            let mut input = task(
                board,
                n % 3,
                &format!("{} {b}", names[(n + b) % names.len()]),
                priorities[(n + 2 * b) % priorities.len()],
            )?;
            input.position = Position::Bottom;
            if b < 2 && n % 4 != 0 {
                input.estimate = Some(board_core::Estimate::try_from(
                    u8::try_from(n % 4 + b).map_err(internal)?,
                )?);
            }
            // Repeated due dates on most items (the id tie-break
            // shows), none on every third, so "no due date" comes last.
            if n % 3 != 0 {
                let days = i64::try_from(n % 5 + b).map_err(internal)?;
                input.due = Some(board_core::DueDate::parse("2026-11-16")?.add_days(days)?);
            }
            let card = store
                .create_item(&context(store.as_ref(), now).await?, input, None)
                .await?
                .value
                .item;
            ids.push(card.id);
        }
    }
    // Updates and moves at distinct times, so updated, status changed and
    // completed differ from created.
    for (k, id) in ids.iter().enumerate().filter(|(k, _)| k % 3 == 1) {
        let now = 100 * MINUTE + i64::try_from(k).map_err(internal)? * MINUTE;
        let card = store.get_item(*id).await?.value.card;
        let board = boards
            .iter()
            .find(|board| board.board.id == card.board_id)
            .ok_or_else(|| internal("unknown board"))?;
        store
            .move_item(
                &context(store.as_ref(), now).await?,
                *id,
                MoveTo {
                    status: board.task_statuses[2].id,
                    position: Position::Top,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    for (k, id) in ids.iter().enumerate().filter(|(k, _)| k % 4 == 0) {
        let now = 200 * MINUTE - i64::try_from(k).map_err(internal)? * MINUTE;
        store
            .update_item(
                &context(store.as_ref(), now).await?,
                *id,
                ItemPatch {
                    description: Some(Description::parse("touched")?),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await?;
    }
    let mut cards = Vec::new();
    for id in &ids {
        cards.push(store.get_item(*id).await?.value.card);
    }
    let head = store.head().await?;

    let me = context(store.as_ref(), MINUTE)
        .await?
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)?;
    let mut catalog = Catalog::new(Some(me), Timestamp(300 * MINUTE));
    for board in &boards {
        catalog.boards.push(CatalogBoard {
            id: board.board.id,
            slug: board.board.slug.to_string(),
        });
        for status in &board.task_statuses {
            catalog.statuses.push(CatalogStatus {
                id: status.id,
                name: status.name.to_string(),
            });
        }
    }
    let filters: [(&str, CardTest); 5] = [
        ("", |_| true),
        ("priority>=low", |card| card.priority >= Priority::Low),
        ("estimate>=2", |card| {
            card.estimate.is_some_and(|e| e.points() >= 2)
        }),
        ("due>=2026-11-18", |card| {
            card.due
                .is_some_and(|d| d.to_string().as_str() >= "2026-11-18")
        }),
        ("(status:Todo OR priority:urgent)", |card| {
            card.priority == Priority::Urgent
                || card.status_category == Some(StatusCategory::Queued)
        }),
    ];
    let keyed = |d| {
        [
            QueryOrder::Priority(d),
            QueryOrder::Created(d),
            QueryOrder::Updated(d),
            QueryOrder::StatusChanged(d),
            QueryOrder::Title(d),
            QueryOrder::Completed(d),
            QueryOrder::Estimate(d),
            QueryOrder::Due(d),
        ]
    };
    let orders: Vec<QueryOrder> = keyed(Direction::Asc)
        .into_iter()
        .chain(keyed(Direction::Desc))
        .chain([QueryOrder::Unified])
        .collect();
    for (text, holds) in filters {
        let filter = resolve(&catalog, text)?;
        let matching: Vec<ItemCard> = {
            let mut all = Vec::new();
            for card in &cards {
                let mut card = card.clone();
                let board = boards
                    .iter()
                    .find(|board| board.board.id == card.board_id)
                    .ok_or_else(|| internal("unknown board"))?;
                card.status_category = board
                    .task_statuses
                    .iter()
                    .find(|status| status.id == card.status_id)
                    .map(|status| status.category);
                if holds(&card) {
                    all.push(card);
                }
            }
            all
        };
        assert!(
            matching.len() > 5,
            "{text}: a filtered set over several pages"
        );
        for order in &orders {
            let query = FilterQuery {
                boards: Vec::new(),
                kind: ItemKind::Task,
                filter: filter.clone(),
                order: *order,
                now: catalog.now,
            };
            let expected = model_order(*order, &boards, &matching)?;
            for limit in [1, 3, 7, 200] {
                let got: Vec<ItemId> = read_all(&store, &query, limit)
                    .await?
                    .iter()
                    .map(|card| card.id)
                    .collect();
                assert_eq!(got, expected, "{text}: {order}, pages of {limit}");
            }
        }
        // Rank: one board's columns, top to bottom.
        for board in &boards {
            let on_board: Vec<ItemCard> = matching
                .iter()
                .filter(|card| card.board_id == board.board.id)
                .cloned()
                .collect();
            let query = FilterQuery {
                boards: vec![board.board.id],
                kind: ItemKind::Task,
                filter: filter.clone(),
                order: QueryOrder::Rank,
                now: catalog.now,
            };
            let expected = model_order(QueryOrder::Rank, &boards, &on_board)?;
            for limit in [1, 2, 200] {
                let got: Vec<ItemId> = read_all(&store, &query, limit)
                    .await?
                    .iter()
                    .map(|card| card.id)
                    .collect();
                assert_eq!(got, expected, "{text}: rank on {}", board.board.slug);
            }
        }
    }

    // The page carries the cursor it is consistent with.
    let base = FilterQuery {
        boards: Vec::new(),
        kind: ItemKind::Task,
        filter: ResolvedFilter::default(),
        order: QueryOrder::Updated(Direction::Desc),
        now: catalog.now,
    };
    let first = store
        .query_items(
            base.clone(),
            PageRequest {
                limit: 4,
                after: None,
            },
        )
        .await?;
    assert_eq!(first.cursor, head);
    let token = first
        .next
        .clone()
        .ok_or_else(|| internal("a second page"))?;

    // Bounds.
    let refused = async |query: FilterQuery, page: PageRequest| {
        matches!(
            store.query_items(query, page).await,
            Err(StoreError::Invalid(_))
        )
    };
    let page = |limit, after| PageRequest { limit, after };
    let other_order = FilterQuery {
        order: QueryOrder::Created(Direction::Desc),
        ..base.clone()
    };
    assert!(
        refused(other_order, page(4, Some(token.clone()))).await,
        "token of another order"
    );
    let unified = FilterQuery {
        order: QueryOrder::Unified,
        ..base.clone()
    };
    assert!(
        refused(unified, page(4, Some(token))).await,
        "token of another order"
    );
    let across = FilterQuery {
        boards: vec![boards[0].board.id, boards[1].board.id],
        order: QueryOrder::Rank,
        ..base.clone()
    };
    assert!(refused(across, page(4, None)).await, "rank across boards");
    let every_board = FilterQuery {
        order: QueryOrder::Rank,
        ..base.clone()
    };
    assert!(
        refused(every_board, page(4, None)).await,
        "rank on every board"
    );
    assert!(refused(base.clone(), page(0, None)).await);
    assert!(
        refused(
            base.clone(),
            page(board_core::limits::MAX_BOARD_PER_STATUS + 1, None)
        )
        .await
    );
    let unknown_kind = FilterQuery {
        kind: ItemKind::Unknown,
        ..base.clone()
    };
    assert!(refused(unknown_kind, page(4, None)).await);
    let bad_token = board_core::PageToken("not a token".into());
    assert!(refused(base.clone(), page(4, Some(bad_token))).await);
    let missing = FilterQuery {
        boards: vec![BoardId::new()],
        ..base.clone()
    };
    assert!(matches!(
        store.query_items(missing, page(4, None)).await,
        Err(StoreError::NotFound { .. })
    ));
    // Duplicate boards name a board once.
    let twice = FilterQuery {
        boards: vec![boards[2].board.id, boards[2].board.id],
        order: QueryOrder::Rank,
        ..base
    };
    assert_eq!(
        read_all(&store, &twice, 200).await?.len(),
        cards
            .iter()
            .filter(|card| card.board_id == boards[2].board.id)
            .count()
    );
    Ok(())
}

/// The same filter, with each top-level condition in an OR group of two
/// copies of itself. It matches the same cards. A store can select rows
/// through an index only for a condition of the top-level AND (the small
/// set of the SQLite store). So this filter reads the usual way.
fn without_small_set(filter: &ResolvedFilter) -> ResolvedFilter {
    use board_core::filter::ResolvedTerm;
    ResolvedFilter {
        all: filter
            .all
            .iter()
            .map(|term| match term {
                ResolvedTerm::Condition(condition) => ResolvedTerm::Any {
                    any: vec![condition.clone(), condition.clone()],
                },
                other @ ResolvedTerm::Any { .. } => other.clone(),
            })
            .collect(),
    }
}

/// Each page of a query: its ids and its next token.
type Pages = Vec<(Vec<ItemId>, Option<board_core::PageToken>)>;

/// Reads every page. Page `n` uses `queries[n % queries.len()]`, with the
/// token of page `n - 1`.
async fn pages_of(
    store: &Arc<dyn Store>,
    queries: &[&FilterQuery],
    limit: u32,
) -> CaseResult<Pages> {
    let mut pages = Vec::new();
    let mut after = None;
    for n in 0..1_000 {
        let query = queries[n % queries.len()];
        let page = store
            .query_items(query.clone(), PageRequest { limit, after })
            .await?;
        let ids = page.items.iter().map(|card| card.id).collect();
        // The token goes into the result and into the next request.
        pages.push((ids, page.next.clone()));
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(pages),
        }
    }
    Err(internal("the query never ended: a token repeats a page"))
}

/// Checks `query_items` with selective filters: a rare
/// owner, a rare creator, a rare label, each also with other conditions,
/// and an OR group with a rare owner.
///
/// - The orders are `rank` on each board, `unified` and each keyed order in
///   both directions. Each order, in pages of 1, 2, 3 and 200, gives the ids
///   of the model. The model is the cards that `filter::eval` accepts,
///   sorted by the order's full key.
/// - The same filter with each condition in an OR group
///   ([`without_small_set`]) gives the same pages and the same tokens. In
///   the SQLite store, the first filter reads its small set and the second
///   reads the usual way.
/// - Pages that change between the two filters at each token give the same
///   ids: a token of one read continues in the other.
pub async fn query_items_small_set_contract(store: Arc<dyn Store>) -> CaseResult {
    let me_ctx = context(store.as_ref(), MINUTE).await?;
    let me = me_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let statuses = || -> CaseResult<_> {
        Ok(Some(vec![
            status_input("Todo", StatusCategory::Queued)?,
            status_input("Doing", StatusCategory::Active)?,
            status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let mut boards = Vec::new();
    // Created out of slug order, so creation order is not the board order.
    for slug in ["qs-mid", "qs-alpha", "qs-zeta"] {
        boards.push(
            store
                .create_board(&me_ctx, board_input(slug, statuses()?)?)
                .await?
                .value,
        );
    }
    let mut people = Vec::new();
    for name in ["qs-rare", "qs-maker"] {
        let ctx = context_as(store.as_ref(), name, MINUTE).await?;
        for board in &boards {
            store.join_board(&ctx, board.board.id).await?;
        }
        people.push(ctx);
    }
    let rare = people[0].actor.id().ok_or(StoreError::Unauthorized)?;
    let maker_ctx = people[1].clone();
    let mut catalog_labels = Vec::new();
    for board in &boards {
        for name in ["rare", "common"] {
            let made = store
                .create_label(
                    &me_ctx,
                    board.board.id,
                    NewLabel {
                        name: LabelName::parse(name)?,
                        color: None,
                        description: None,
                        group: None,
                        applies_to: LabelAppliesTo::Any,
                    },
                )
                .await?
                .value;
            catalog_labels.push(CatalogLabel {
                id: made.id,
                name: name.to_owned(),
                group: None,
            });
        }
    }
    let priorities = [
        Priority::None,
        Priority::Urgent,
        Priority::Low,
        Priority::High,
        Priority::Medium,
    ];
    // Titles tie without case, and tasks share creation times, so the id
    // tie-break shows.
    let names = ["alpha", "Beta", "beta", "Gamma", "delta", "Epsilon"];
    let mut ids = Vec::new();
    for (b, board) in boards.iter().enumerate() {
        for n in 0..12 {
            let now = MINUTE * (2 + i64::try_from(n / 3).map_err(internal)?);
            let mut input = task(
                board,
                n % 3,
                &format!("{} {b}", names[(n + b) % names.len()]),
                priorities[(n + 2 * b) % priorities.len()],
            )?;
            input.owner = match n % 4 {
                1 => Some(rare),
                0 | 2 => Some(me),
                _ => None,
            };
            let mut names = Vec::new();
            if n % 4 == 3 || n == 5 {
                names.push("rare");
            }
            // Task 5 has both labels: a read by label lists it one time.
            if n % 2 == 0 || n == 5 {
                names.push("common");
            }
            input.labels = labels(&names)?;
            let mut ctx = if n % 5 == 2 {
                maker_ctx.clone()
            } else {
                me_ctx.clone()
            };
            ctx.now = Timestamp(now);
            ids.push(store.create_item(&ctx, input, None).await?.value.item.id);
        }
    }
    // Moves and updates at distinct times, so the times differ and some
    // cards are complete.
    for (k, id) in ids.iter().enumerate().filter(|(k, _)| k % 3 == 1) {
        let card = store.get_item(*id).await?.value.card;
        let board = boards
            .iter()
            .find(|board| board.board.id == card.board_id)
            .ok_or_else(|| internal("unknown board"))?;
        store
            .move_item(
                &context(
                    store.as_ref(),
                    (100 + i64::try_from(k).map_err(internal)?) * MINUTE,
                )
                .await?,
                *id,
                MoveTo {
                    status: board.task_statuses[2].id,
                    position: Position::Top,
                },
                None,
                Precondition::default(),
            )
            .await?;
    }
    for (k, id) in ids.iter().enumerate().filter(|(k, _)| k % 4 == 0) {
        store
            .update_item(
                &context(
                    store.as_ref(),
                    (200 - i64::try_from(k).map_err(internal)?) * MINUTE,
                )
                .await?,
                *id,
                ItemPatch {
                    description: Some(Description::parse("touched")?),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await?;
    }
    // Waits: on the rare agent for every fifth task, two
    // at each time (the id tie-break shows), and on the maker for a few. One
    // wait moves from the rare agent to the maker, and one wait is cleared,
    // so the index follows each change.
    let maker = maker_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    let wait = async |id: ItemId, agent: AgentId, at: i64| -> CaseResult {
        store
            .set_waiting_single(
                &context(store.as_ref(), at * MINUTE).await?,
                id,
                board_core::SetWaiting {
                    agent,
                    question: WaitingQuestion::parse("ready?").map_err(internal)?,
                    questions: None,
                },
                agent == maker,
                Precondition::default(),
            )
            .await?;
        Ok(())
    };
    for (j, id) in ids.iter().step_by(5).enumerate() {
        wait(*id, rare, 250 + i64::try_from(j / 2).map_err(internal)?).await?;
    }
    for (j, id) in ids.iter().skip(3).step_by(11).enumerate() {
        wait(*id, maker, 260 + i64::try_from(j).map_err(internal)?).await?;
    }
    wait(ids[10], maker, 270).await?;
    store
        .clear_waiting(
            &context(store.as_ref(), 271 * MINUTE).await?,
            ids[15],
            None,
            Precondition::default(),
        )
        .await?;
    let mut cards = Vec::new();
    for id in &ids {
        let mut card = store.get_item(*id).await?.value.card;
        let board = boards
            .iter()
            .find(|board| board.board.id == card.board_id)
            .ok_or_else(|| internal("unknown board"))?;
        card.status_category = board
            .task_statuses
            .iter()
            .find(|status| status.id == card.status_id)
            .map(|status| status.category);
        cards.push(card);
    }

    let mut catalog = Catalog::new(Some(me), Timestamp(300 * MINUTE));
    for board in &boards {
        catalog.boards.push(CatalogBoard {
            id: board.board.id,
            slug: board.board.slug.to_string(),
        });
        for status in &board.task_statuses {
            catalog.statuses.push(CatalogStatus {
                id: status.id,
                name: status.name.to_string(),
            });
        }
    }
    catalog.labels = catalog_labels;
    catalog.agents.insert("@qs-rare".into(), rare);
    catalog.agents.insert("@qs-maker".into(), maker);

    let keyed = |d| {
        [
            QueryOrder::Priority(d),
            QueryOrder::Created(d),
            QueryOrder::Updated(d),
            QueryOrder::StatusChanged(d),
            QueryOrder::Title(d),
            QueryOrder::Completed(d),
            QueryOrder::Estimate(d),
            QueryOrder::Due(d),
        ]
    };
    let orders: Vec<QueryOrder> = keyed(Direction::Asc)
        .into_iter()
        .chain(keyed(Direction::Desc))
        .chain([QueryOrder::Unified])
        .collect();
    let filters = [
        "owner:@qs-rare",
        "creator:@qs-maker",
        "label:rare",
        "owner:@qs-rare priority>=low",
        "label:rare status:Todo,Doing",
        "label:rare,common owner:@qs-rare",
        "(owner:@qs-rare OR priority:urgent)",
        "board:qs-alpha owner:@qs-rare",
        "waiting:@qs-rare",
        "waiting:@qs-rare,@qs-maker -priority:urgent",
    ];
    for text in filters {
        let filter = resolve(&catalog, text)?;
        let twin = without_small_set(&filter);
        let matching: Vec<ItemCard> = cards
            .iter()
            .filter(|card| board_core::filter::eval(&filter, card) == Some(true))
            .cloned()
            .collect();
        assert!(
            matching.len() >= 3 && matching.len() < cards.len() / 2,
            "{text}: a selective filter over several pages ({} cards)",
            matching.len()
        );
        let mut scopes: Vec<(QueryOrder, Vec<BoardId>)> =
            orders.iter().map(|order| (*order, Vec::new())).collect();
        for board in &boards {
            scopes.push((QueryOrder::Rank, vec![board.board.id]));
        }
        // Some boards, and one board, as the scope.
        scopes.push((
            QueryOrder::Unified,
            vec![boards[0].board.id, boards[2].board.id],
        ));
        scopes.push((
            QueryOrder::Updated(Direction::Desc),
            vec![boards[1].board.id],
        ));
        scopes.push((
            QueryOrder::Completed(Direction::Asc),
            vec![boards[0].board.id],
        ));
        // The waiting order needs the `waiting:` condition. The twin's OR
        // group of two copies of it is also enough.
        if text.starts_with("waiting:") {
            for d in [Direction::Asc, Direction::Desc] {
                scopes.push((QueryOrder::Waiting(d), Vec::new()));
            }
            scopes.push((
                QueryOrder::Waiting(Direction::Desc),
                vec![boards[1].board.id],
            ));
        }
        for (order, scope) in scopes {
            let query = FilterQuery {
                boards: scope.clone(),
                kind: ItemKind::Task,
                filter: filter.clone(),
                order,
                now: catalog.now,
            };
            let twin = FilterQuery {
                filter: twin.clone(),
                ..query.clone()
            };
            let in_scope: Vec<ItemCard> = matching
                .iter()
                .filter(|card| scope.is_empty() || scope.contains(&card.board_id))
                .cloned()
                .collect();
            let expected = model_order(order, &boards, &in_scope)?;
            for limit in [1, 2, 3, 200] {
                let got = pages_of(&store, &[&query], limit).await?;
                let ids: Vec<ItemId> = got.iter().flat_map(|(ids, _)| ids.clone()).collect();
                assert_eq!(ids, expected, "{text}: {order} {scope:?}, pages of {limit}");
                let usual = pages_of(&store, &[&twin], limit).await?;
                assert_eq!(got, usual, "{text}: {order}, pages and tokens of {limit}");
                for mixed in [[&query, &twin], [&twin, &query]] {
                    let ids: Vec<ItemId> = pages_of(&store, &mixed, limit)
                        .await?
                        .into_iter()
                        .flat_map(|(ids, _)| ids)
                        .collect();
                    assert_eq!(ids, expected, "{text}: {order}, mixed pages of {limit}");
                }
            }
        }
    }

    // The waiting order's bounds.
    let refused = async |query: FilterQuery, after: Option<board_core::PageToken>| {
        matches!(
            store
                .query_items(query, PageRequest { limit: 2, after })
                .await,
            Err(StoreError::Invalid(_))
        )
    };
    let waiting = FilterQuery {
        boards: Vec::new(),
        kind: ItemKind::Task,
        filter: resolve(&catalog, "waiting:@qs-rare")?,
        order: QueryOrder::Waiting(Direction::Desc),
        now: catalog.now,
    };
    for text in [
        "",
        "priority>=low",
        "waiting:none",
        "-waiting:@qs-rare",
        "(waiting:@qs-rare OR priority:urgent)",
    ] {
        let query = FilterQuery {
            filter: resolve(&catalog, text)?,
            ..waiting.clone()
        };
        assert!(
            refused(query, None).await,
            "{text:?}: the waiting order needs a waiting: condition with agents"
        );
    }
    let first = store
        .query_items(
            waiting.clone(),
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?;
    let token = first
        .next
        .clone()
        .ok_or_else(|| internal("a second page"))?;
    let created = FilterQuery {
        order: QueryOrder::Created(Direction::Desc),
        ..waiting.clone()
    };
    assert!(
        refused(created.clone(), Some(token.clone())).await,
        "a waiting token in another order"
    );
    let created_token = store
        .query_items(
            created,
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?
        .next
        .ok_or_else(|| internal("a second page"))?;
    assert!(
        refused(waiting.clone(), Some(created_token)).await,
        "another order's token in the waiting order"
    );
    // A wait that moves after the first page: the card on that page waits
    // again, so it is now newest, before the token. The next pages continue
    // after the token, with no card two times.
    let all: Vec<ItemId> = pages_of(&store, &[&waiting], 200)
        .await?
        .into_iter()
        .flat_map(|(ids, _)| ids)
        .collect();
    let moved = *first
        .items
        .last()
        .map(|card| &card.id)
        .ok_or_else(|| internal("a first page"))?;
    wait(moved, rare, 280).await?;
    let mut rest = Vec::new();
    let mut after = Some(token);
    while let Some(next) = after {
        let page = store
            .query_items(
                waiting.clone(),
                PageRequest {
                    limit: 2,
                    after: Some(next),
                },
            )
            .await?;
        rest.extend(page.items.iter().map(|card| card.id));
        after = page.next;
    }
    assert_eq!(rest, all[2..], "pages after a wait moved before the token");
    let again: Vec<ItemId> = pages_of(&store, &[&waiting], 200)
        .await?
        .into_iter()
        .flat_map(|(ids, _)| ids)
        .collect();
    assert_eq!(again.first(), Some(&moved), "the new wait comes first");

    // The documented contract for every keyed order (ARCHITECTURE, "Query
    // items"): a card whose key changed between pages can be skipped or
    // listed again. Descending: a card AFTER the token (not yet listed)
    // waits again, so it moves before the token, and the next pages skip
    // it.
    let walk = |order: QueryOrder| FilterQuery {
        order,
        ..waiting.clone()
    };
    let all_of = async |query: &FilterQuery| -> CaseResult<Vec<ItemId>> {
        Ok(pages_of(&store, &[query], 200)
            .await?
            .into_iter()
            .flat_map(|(ids, _)| ids)
            .collect())
    };
    let rest_after =
        async |query: &FilterQuery, token: board_core::PageToken| -> CaseResult<Vec<ItemId>> {
            let mut rest = Vec::new();
            let mut after = Some(token);
            while let Some(next) = after {
                let page = store
                    .query_items(
                        query.clone(),
                        PageRequest {
                            limit: 2,
                            after: Some(next),
                        },
                    )
                    .await?;
                rest.extend(page.items.iter().map(|card| card.id));
                after = page.next;
            }
            Ok(rest)
        };
    let desc = walk(QueryOrder::Waiting(Direction::Desc));
    let all = all_of(&desc).await?;
    let first = store
        .query_items(
            desc.clone(),
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?;
    let token = first
        .next
        .clone()
        .ok_or_else(|| internal("a second page"))?;
    let unseen = all[3];
    wait(unseen, rare, 281).await?;
    let rest = rest_after(&desc, token).await?;
    let expected: Vec<ItemId> = all[2..]
        .iter()
        .copied()
        .filter(|id| *id != unseen)
        .collect();
    assert_eq!(rest, expected, "an unseen card that waits again is skipped");

    // Ascending: a card already listed waits again, so it moves after the
    // token, and the next pages list it again, last.
    let asc = walk(QueryOrder::Waiting(Direction::Asc));
    let all = all_of(&asc).await?;
    let first = store
        .query_items(
            asc.clone(),
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?;
    let token = first
        .next
        .clone()
        .ok_or_else(|| internal("a second page"))?;
    let seen = *first
        .items
        .last()
        .map(|card| &card.id)
        .ok_or_else(|| internal("a first page"))?;
    wait(seen, rare, 282).await?;
    let rest = rest_after(&asc, token).await?;
    let mut expected: Vec<ItemId> = all[2..].to_vec();
    expected.push(seen);
    assert_eq!(
        rest, expected,
        "a listed card that waits again is listed again"
    );
    Ok(())
}

/// Checks [`Store::filter_catalog`]: one read gives the
/// scope's boards, and their statuses and labels only when asked.
///
/// - Explicit references keep the request order. A board named two times
///   (by slug and by id) is one board.
/// - Without references, every board, in slug order.
/// - The statuses are each board's task statuses, then its project
///   statuses, in position order. The labels are each board's labels, in
///   name order.
/// - An unknown reference is `NotFound`. Too many references is `Invalid`.
pub async fn filter_catalog_contract(store: Arc<dyn Store>) -> CaseResult {
    filter_catalog_cases(store, true).await
}

/// Filter catalog reads without group-query assertions, for a store that
/// serves `filter_catalog` and `find_items` before group queries are ready.
#[doc(hidden)]
pub async fn filter_catalog_without_queries_contract(store: Arc<dyn Store>) -> CaseResult {
    filter_catalog_cases(store, false).await
}

async fn filter_catalog_cases(store: Arc<dyn Store>, include_scoped_queries: bool) -> CaseResult {
    use crate::{CatalogQuery, ScopeCatalog};
    use board_core::BoardRef;

    let ctx = context(store.as_ref(), 1).await?;
    let mut boards = Vec::new();
    for slug in ["cat-zulu", "cat-alpha", "cat-mike"] {
        boards.push(
            store
                .create_board(&ctx, board_input(slug, None)?)
                .await?
                .value,
        );
    }
    let label = |name: &str, group| -> CaseResult<NewLabel> {
        Ok(NewLabel {
            name: LabelName::parse(name)?,
            color: None,
            description: None,
            group,
            applies_to: LabelAppliesTo::Any,
        })
    };
    // Labels out of name order, and one in a group.
    let zulu = boards[0].board.id;
    let area = store
        .create_label(&ctx, zulu, label("zone", None)?)
        .await?
        .value;
    store
        .create_label(&ctx, zulu, label("api", Some(area.id))?)
        .await?;
    store
        .create_label(&ctx, boards[2].board.id, label("bug", None)?)
        .await?;

    // What the per-board reads give, in the contract's order.
    let expected = |picked: &[usize], statuses: bool, labels: bool| {
        let store = Arc::clone(&store);
        let picked: Vec<BoardId> = picked.iter().map(|&n| boards[n].board.id).collect();
        async move {
            let mut catalog = ScopeCatalog::default();
            for id in picked {
                let board = store.get_board(id).await?.value;
                catalog.boards.push(CatalogBoard {
                    id,
                    slug: board.board.slug.to_string(),
                });
                if statuses {
                    for status in board.task_statuses.iter().chain(&board.project_statuses) {
                        catalog.statuses.push(CatalogStatus {
                            id: status.id,
                            name: status.name.to_string(),
                        });
                    }
                }
                if labels {
                    let page = store
                        .list_labels(
                            id,
                            PageRequest {
                                limit: 200,
                                after: None,
                            },
                        )
                        .await?;
                    catalog
                        .labels
                        .extend(page.items.iter().map(|label| CatalogLabel {
                            id: label.id,
                            name: label.name.to_string(),
                            group: label.group,
                        }));
                }
            }
            CaseResult::Ok(catalog)
        }
    };
    let slug =
        |n: usize| -> CaseResult<BoardRef> { Ok(BoardRef::Slug(boards[n].board.slug.clone())) };

    // Explicit references: request order, and a board by slug and by id is one.
    let refs = vec![
        slug(2)?,
        BoardRef::Id(boards[0].board.id),
        slug(0)?,
        BoardRef::Id(boards[2].board.id),
    ];
    for (statuses, labels) in [(false, false), (true, false), (false, true), (true, true)] {
        let read = store
            .filter_catalog(CatalogQuery {
                boards: Some(refs.clone()),
                member: None,
                statuses,
                labels,
                item_names: BTreeSet::new(),
            })
            .await?;
        assert_eq!(
            read,
            expected(&[2, 0], statuses, labels).await?,
            "explicit boards, statuses {statuses}, labels {labels}"
        );
        if statuses {
            assert!(read.statuses.len() >= 2, "the statuses of both boards");
        }
        if labels {
            assert_eq!(read.labels.len(), 3, "the labels of both boards");
        }
    }

    // Every board, in slug order (the store can hold other boards).
    let all = store
        .filter_catalog(CatalogQuery {
            boards: None,
            member: None,
            statuses: true,
            labels: true,
            item_names: BTreeSet::new(),
        })
        .await?;
    let mut slugs: Vec<String> = all.boards.iter().map(|board| board.slug.clone()).collect();
    let listed = slugs.clone();
    slugs.sort();
    assert_eq!(listed, slugs, "every board, in slug order");
    let ours: Vec<usize> = listed
        .iter()
        .filter_map(|slug| boards.iter().position(|b| b.board.slug.as_str() == slug))
        .collect();
    assert_eq!(ours, [1, 2, 0]);
    let mine = expected(&ours, true, true).await?;
    assert!(
        mine.statuses
            .iter()
            .all(|status| all.statuses.contains(status))
            && mine.labels.iter().all(|label| all.labels.contains(label)),
        "every board's statuses and labels"
    );
    let bare = store
        .filter_catalog(CatalogQuery {
            boards: None,
            member: None,
            statuses: false,
            labels: false,
            item_names: BTreeSet::new(),
        })
        .await?;
    assert_eq!(bare.boards, all.boards);
    assert!(bare.statuses.is_empty() && bare.labels.is_empty());

    let reader = super::context_as(store.as_ref(), "catalog-reader", 2).await?;
    let member = reader.actor.id();
    let scoped = CatalogQuery {
        boards: None,
        member,
        statuses: true,
        labels: true,
        item_names: BTreeSet::new(),
    };
    assert_eq!(
        store.filter_catalog(scoped.clone()).await?,
        ScopeCatalog::default()
    );
    store.join_board(&reader, boards[1].board.id).await?;
    assert_eq!(
        store.filter_catalog(scoped.clone()).await?,
        expected(&[1], true, true).await?
    );
    // A board that the agent has not joined reads as a missing board: the
    // same `NotFound`, whether it is named by slug or by id, with no board id.
    let missing = store
        .filter_catalog(CatalogQuery {
            boards: Some(vec![
                slug(1)?,
                BoardRef::Slug(board_core::BoardSlug::parse("cat-none")?),
            ]),
            ..scoped.clone()
        })
        .await;
    assert!(
        matches!(missing, Err(StoreError::NotFound { what: "board" })),
        "{missing:?}"
    );
    for ungranted in [slug(0)?, BoardRef::Id(boards[0].board.id)] {
        let refused = store
            .filter_catalog(CatalogQuery {
                boards: Some(vec![slug(1)?, ungranted]),
                ..scoped.clone()
            })
            .await;
        assert!(
            matches!(refused, Err(StoreError::NotFound { what: "board" })),
            "{refused:?}"
        );
        assert_eq!(
            format!("{refused:?}"),
            format!("{missing:?}"),
            "an ungranted board and a missing board read alike"
        );
    }

    // An unknown reference.
    let unknown = store
        .filter_catalog(CatalogQuery {
            boards: Some(vec![
                slug(0)?,
                BoardRef::Slug(board_core::BoardSlug::parse("cat-none")?),
            ]),
            member: None,
            statuses: false,
            labels: false,
            item_names: BTreeSet::new(),
        })
        .await;
    assert!(
        matches!(unknown, Err(StoreError::NotFound { what: "board" })),
        "{unknown:?}"
    );
    let unknown_id = store
        .filter_catalog(CatalogQuery {
            boards: Some(vec![BoardRef::Id(BoardId::new())]),
            member: None,
            statuses: true,
            labels: true,
            item_names: BTreeSet::new(),
        })
        .await;
    assert!(
        matches!(unknown_id, Err(StoreError::NotFound { what: "board" })),
        "{unknown_id:?}"
    );
    // Too many references.
    let many = store
        .filter_catalog(CatalogQuery {
            boards: Some(vec![slug(0)?; board_core::limits::MAX_UNIFIED_BOARDS + 1]),
            member: None,
            statuses: false,
            labels: false,
            item_names: BTreeSet::new(),
        })
        .await;
    assert!(matches!(many, Err(StoreError::Invalid(_))), "{many:?}");

    // A former slug names the board (an alias, #101). The catalog holds the
    // current slug.
    store
        .update_board(
            &ctx,
            boards[1].board.id,
            board_core::BoardPatch {
                slug: Some("cat-bravo".parse()?),
                ..board_core::BoardPatch::default()
            },
        )
        .await?;
    let former = store
        .filter_catalog(CatalogQuery {
            boards: Some(vec![slug(1)?, BoardRef::Id(boards[1].board.id)]),
            member: None,
            statuses: true,
            labels: false,
            item_names: BTreeSet::new(),
        })
        .await?;
    let renamed = expected(&[1], true, false).await?;
    assert_eq!(renamed.boards[0].slug, "cat-bravo");
    assert_eq!(former, renamed, "a former slug and the id are one board");

    catalog_binary_order(store.as_ref(), &ctx).await?;
    catalog_default_board(store.as_ref(), &ctx).await?;
    catalog_grant_loss(store.as_ref(), &ctx).await?;

    member_scoped_queries(
        store.as_ref(),
        &ctx,
        zulu,
        boards[2].board.id,
        include_scoped_queries,
    )
    .await
}

fn new_label(name: &str) -> CaseResult<NewLabel> {
    Ok(NewLabel {
        name: LabelName::parse(name)?,
        color: None,
        description: None,
        group: None,
        applies_to: LabelAppliesTo::Any,
    })
}

/// Board slugs and label names come in bytewise order, whatever the
/// collation of the database. A hyphen sorts before a digit, and a
/// lowercase `z` sorts before an accented letter. A label sorts by its
/// lowercase name.
async fn catalog_binary_order(store: &dyn Store, admin: &crate::WriteCtx) -> CaseResult {
    use crate::CatalogQuery;
    use board_core::BoardRef;

    let mut created = Vec::new();
    for slug in ["ccat0", "ccat-x", "ccat-0"] {
        let board = store
            .create_board(admin, board_input(slug, None)?)
            .await?
            .value;
        created.push(board.board.id);
    }
    for name in ["x0", "x-1", "Zed", "alpha", "Éa"] {
        store
            .create_label(admin, created[0], new_label(name)?)
            .await?;
    }
    let reader = context_as(store, "catalog-binary", 5).await?;
    for board in &created {
        store.join_board(&reader, *board).await?;
    }
    let query =
        |boards: Option<Vec<BoardRef>>, member: Option<AgentId>, labels: bool| CatalogQuery {
            boards,
            member,
            statuses: false,
            labels,
            item_names: BTreeSet::new(),
        };
    for member in [None, reader.actor.id()] {
        let catalog = store.filter_catalog(query(None, member, false)).await?;
        let slugs: Vec<&str> = catalog
            .boards
            .iter()
            .map(|board| board.slug.as_str())
            .filter(|slug| slug.starts_with("ccat"))
            .collect();
        assert_eq!(slugs, ["ccat-0", "ccat-x", "ccat0"], "boards, {member:?}");
        let boards = Some(vec![BoardRef::Id(created[0])]);
        let catalog = store.filter_catalog(query(boards, member, true)).await?;
        let names: Vec<&str> = catalog
            .labels
            .iter()
            .map(|label| label.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["alpha", "x-1", "x0", "Zed", "Éa"],
            "labels, {member:?}"
        );
    }
    Ok(())
}

/// An unqualified `#n` item name uses the only board in scope: the one
/// board that a member has joined, or the one board that a request names.
/// With two boards in scope the name is dropped.
async fn catalog_default_board(store: &dyn Store, admin: &crate::WriteCtx) -> CaseResult {
    use crate::CatalogQuery;
    use board_core::BoardRef;

    let mut boards = Vec::new();
    let mut items = Vec::new();
    for slug in ["cdef-a", "cdef-b"] {
        let board = store
            .create_board(admin, board_input(slug, None)?)
            .await?
            .value
            .board
            .id;
        let input = item_input(
            board,
            None,
            "Default board task",
            Position::Bottom,
            None,
            None,
        )?;
        let item = store.create_item(admin, input, None).await?.value.item;
        assert_eq!(item.number, 1, "the first item of {slug}");
        boards.push(board);
        items.push(item.id);
    }
    let reader = context_as(store, "catalog-default", 6).await?;
    let query = |boards: Option<Vec<BoardRef>>| CatalogQuery {
        boards,
        member: reader.actor.id(),
        statuses: false,
        labels: false,
        item_names: BTreeSet::from(["#1".to_owned()]),
    };
    store.join_board(&reader, boards[0]).await?;
    let one = store.filter_catalog(query(None)).await?;
    assert_eq!(one.boards.len(), 1);
    assert_eq!(one.items.get("#1"), Some(&items[0]), "the only board");

    store.join_board(&reader, boards[1]).await?;
    let two = store.filter_catalog(query(None)).await?;
    assert_eq!(two.boards.len(), 2);
    assert_eq!(two.items, BTreeMap::new(), "two boards: #1 is ambiguous");

    let named = store
        .filter_catalog(query(Some(vec![BoardRef::Id(boards[1])])))
        .await?;
    assert_eq!(named.boards.len(), 1);
    assert_eq!(
        named.items.get("#1"),
        Some(&items[1]),
        "the board that the request names, though both are joined"
    );
    Ok(())
}

/// After a member loses a grant (by leaving, or by removal), the catalog
/// and `find_items_for_member` leave the board out, and a request that
/// names it reads as a missing board.
async fn catalog_grant_loss(store: &dyn Store, admin: &crate::WriteCtx) -> CaseResult {
    use crate::{CatalogQuery, FindItemsQuery, ItemSearch, ScopeCatalog};
    use board_core::{ActorRef, AgentLookup, BoardRef};

    let board = store
        .create_board(admin, board_input("cgrant-a", None)?)
        .await?
        .value
        .board
        .id;
    let input = item_input(board, None, "Grant loss task", Position::Bottom, None, None)?;
    let item = store.create_item(admin, input, None).await?.value.item;
    let find = FindItemsQuery::from_search(ItemSearch {
        title: Some(board_core::TitleQuery::parse("grant loss")?),
        ..ItemSearch::default()
    });
    let local = crate::WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(7),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    for (name, removed) in [
        ("catalog-grant-leave", false),
        ("catalog-grant-removed", true),
    ] {
        let reader = context_as(store, name, 7).await?;
        let member = reader
            .actor
            .id()
            .ok_or_else(|| internal("missing member"))?;
        let named = CatalogQuery {
            boards: Some(vec![BoardRef::Id(board)]),
            member: Some(member),
            statuses: false,
            labels: false,
            item_names: BTreeSet::from([item.id.to_string()]),
        };
        let all = CatalogQuery {
            boards: None,
            ..named.clone()
        };
        store.join_board(&reader, board).await?;
        for query in [&named, &all] {
            let catalog = store.filter_catalog(query.clone()).await?;
            assert_eq!(catalog.boards.len(), 1, "{name}: granted");
            assert_eq!(catalog.items.len(), 1, "{name}: granted");
        }
        let found = store
            .find_items_for_member(find.clone(), PageRequest::first(), member)
            .await?;
        assert_eq!(found.items.len(), 1, "{name}: granted");

        if removed {
            let lookup = AgentLookup::Id(member);
            store.remove_member(&local, board, lookup, false).await?;
        } else {
            store.leave_board(&reader, board).await?;
        }
        assert_eq!(
            store.filter_catalog(all).await?,
            ScopeCatalog::default(),
            "{name}: the all-board catalog after the grant is gone"
        );
        let refused = store.filter_catalog(named).await;
        assert!(
            matches!(refused, Err(StoreError::NotFound { what: "board" })),
            "{name}: {refused:?}"
        );
        let found = store
            .find_items_for_member(find.clone(), PageRequest::first(), member)
            .await?;
        assert_eq!(found.items, [], "{name}: no card after the grant is gone");
    }
    Ok(())
}

async fn member_scoped_queries(
    store: &dyn Store,
    admin: &crate::WriteCtx,
    visible_board: BoardId,
    hidden_board: BoardId,
    include_scoped_queries: bool,
) -> CaseResult {
    use crate::{CatalogQuery, FacetQuery, FindItemsQuery, GroupQuery, ItemSearch, ScopeCatalog};
    use board_core::filter::Grouping;

    let reader = context_as(store, "query-scope-reader", 3).await?;
    let member = reader
        .actor
        .id()
        .ok_or_else(|| internal("missing member"))?;
    let input = |board, title| item_input(board, None, title, Position::Bottom, None, None);
    let hidden = input(hidden_board, "Hidden task")?;
    let hidden = store.create_item(admin, hidden, None).await?.value.item;
    let mut visible = input(visible_board, "Visible task")?;
    visible.dependencies.push(task_id(hidden.id)?);
    let visible = store.create_item(admin, visible, None).await?.value.item;
    for item in [visible.id, hidden.id] {
        store.favorite(&reader, ItemRef::Id(item)).await?;
    }
    let duplicate = board_core::input::MarkDuplicate {
        repoint_deps: false,
        message: None,
        precondition: Precondition::default(),
    };
    store
        .mark_duplicate(admin, visible.id, hidden.id, duplicate)
        .await?;
    let full = store.get_item(visible.id).await?.value.card;
    assert!(full.duplicate_of.is_some());
    assert_eq!(full.dep_count, Some(1));
    assert_eq!(full.open_deps, Some(1));

    let names = [
        visible.id.to_string(),
        hidden.id.to_string(),
        "cat-mike#1".into(),
    ];
    let scope = CatalogQuery {
        boards: None,
        member: Some(member),
        statuses: false,
        labels: false,
        item_names: names.into_iter().collect(),
    };
    let first = PageRequest::first;
    let assert_card = |card: &ItemCard| {
        let links = (card.duplicate_of, card.dep_count, card.open_deps);
        assert_eq!(card.id, visible.id);
        assert_eq!(links, (None, None, None));
    };
    let search = ItemSearch {
        title: Some(board_core::TitleQuery::parse("task")?),
        ..ItemSearch::default()
    };
    for granted in [false, true] {
        if granted {
            store.join_board(&reader, visible_board).await?;
        }
        let find = FindItemsQuery::from_search(search.clone());
        let found = store.find_items_for_member(find, first(), member).await?;
        assert_eq!(found.items.len(), usize::from(granted));
        found.items.iter().for_each(assert_card);
        let visible_id = visible.id;
        let catalog = store.filter_catalog(scope.clone()).await?;
        assert_eq!(catalog.boards.len(), usize::from(granted));
        assert_eq!(catalog.items.len(), usize::from(granted));
        if granted {
            assert_eq!(catalog.boards[0].id, visible_board);
            assert_eq!(catalog.items[&visible_id.to_string()], visible_id);
        }
        let resolve_scope = move |catalog: ScopeCatalog, filter| {
            assert_eq!(catalog.boards.len(), usize::from(granted));
            assert_eq!(catalog.items.len(), usize::from(granted));
            if granted {
                assert_eq!(catalog.boards[0].id, visible_board);
                assert_eq!(catalog.items[&visible_id.to_string()], visible_id);
            }
            FilterQuery {
                boards: vec![],
                kind: ItemKind::Task,
                filter,
                order: QueryOrder::Unified,
                now: Timestamp(0),
            }
        };
        for (text, matches) in [
            ("", granted),
            ("is:blocked", false),
            ("-is:blocked", granted),
            ("favorite:me", granted),
            ("favorite:me is:blocked", false),
        ] {
            let filter = resolve(&Catalog::new(Some(member), Timestamp(0)), text)?;
            let resolver = |filter| move |catalog| resolve_scope(catalog, filter);
            let query = resolver(filter.clone());
            let group_query = resolver(filter.clone());
            let query_for_sub = resolver(filter.clone());
            let facet_query = resolver(filter);
            let flat = move |catalog| Ok(query(catalog));
            let flat = store
                .query_items_in_scope(scope.clone(), Box::new(flat), first())
                .await
                .map_err(internal)?;
            assert_eq!(flat.items.len(), usize::from(matches), "{text}");
            flat.items.iter().for_each(assert_card);
            if include_scoped_queries {
                let group = move |catalog| {
                    Ok(GroupQuery {
                        query: group_query(catalog),
                        group_by: Grouping::Board,
                        sub_group_by: None,
                    })
                };
                let grouped = store
                    .query_groups_in_scope(scope.clone(), Box::new(group), first())
                    .await
                    .map_err(internal)?;
                let facet = move |catalog| {
                    Ok(FacetQuery {
                        query: facet_query(catalog),
                        property: Grouping::Board,
                    })
                };
                let facets = store
                    .facet_counts_in_scope(scope.clone(), Box::new(facet))
                    .await
                    .map_err(internal)?;
                assert_eq!(grouped.groups.len(), usize::from(granted), "{text}");
                assert_eq!(facets.values.len(), usize::from(granted), "{text}");
                assert_eq!(facets.total, u64::from(matches), "{text}");
                let hidden = u64::from(granted && !matches);
                assert_eq!(facets.hidden_by_filters, hidden, "{text}");
                if granted {
                    assert_eq!(grouped.groups[0].total, u64::from(matches));
                    assert_eq!(grouped.groups[0].items, flat.items);
                    assert_eq!(facets.values[0].key, visible_board.to_string());
                    assert_eq!(facets.values[0].count, u64::from(matches));
                }
                let sub_grouped = store
                    .query_groups_in_scope(
                        scope.clone(),
                        Box::new(move |catalog| {
                            Ok(GroupQuery {
                                query: query_for_sub(catalog),
                                group_by: Grouping::Status,
                                sub_group_by: Some(Grouping::Priority),
                            })
                        }),
                        first(),
                    )
                    .await
                    .map_err(internal)?;
                let sub_total: u64 = sub_grouped.groups.iter().map(|g| g.total).sum();
                assert_eq!(sub_total, u64::from(matches), "{text}");
                if !granted {
                    assert!(sub_grouped.groups.is_empty(), "{text}");
                }
                if granted {
                    // No hidden-board status appears as a group key.
                    let hidden_statuses = store.list_statuses(hidden_board, ItemKind::Task).await?;
                    let hidden_ids: HashSet<String> = hidden_statuses
                        .value
                        .iter()
                        .map(|s| s.id.to_string())
                        .collect();
                    for g in &sub_grouped.groups {
                        assert!(
                            !hidden_ids.contains(&g.key),
                            "{text}: hidden-board status in group key {}",
                            g.key
                        );
                    }
                    // Items in sub_groups match the flat query result.
                    let sub_items: Vec<&ItemCard> = sub_grouped
                        .groups
                        .iter()
                        .flat_map(|g| g.sub_groups.iter())
                        .flat_map(|sg| sg.items.iter())
                        .collect();
                    let sub_group_total: u64 = sub_grouped
                        .groups
                        .iter()
                        .flat_map(|g| g.sub_groups.iter())
                        .map(|sg| sg.total)
                        .sum();
                    assert_eq!(sub_group_total, u64::from(matches), "{text}");
                    sub_items.iter().copied().for_each(assert_card);
                    assert_eq!(sub_items.len(), flat.items.len(), "{text}");
                    for card in &sub_items {
                        assert!(
                            flat.items.iter().any(|fi| fi.id == card.id),
                            "{text}: sub_group item not in flat"
                        );
                    }
                }
            }
        }
        if granted {
            let mut list = super::boards_items::scoped_item_list(visible_board);
            for blocked in [true, false] {
                list.blocked = Some(blocked);
                let local = store.list_items(list.clone(), first()).await?;
                let refs = crate::ItemListRefs::default();
                let scoped = store
                    .list_items_for_member(list.clone(), refs, first(), member)
                    .await?;
                assert_eq!(local.items.len(), usize::from(blocked));
                assert_eq!(scoped.items.len(), usize::from(!blocked));
            }
            // Positive: a blocker on a granted board counts as blocked for the member.
            let v_blocker = store
                .create_item(admin, input(visible_board, "v-blocker")?, None)
                .await?
                .value
                .item;
            let mut v_blocked_in = input(visible_board, "v-blocked")?;
            v_blocked_in.dependencies.push(task_id(v_blocker.id)?);
            let v_blocked = store
                .create_item(admin, v_blocked_in, None)
                .await?
                .value
                .item;
            list.blocked = Some(true);
            let refs = crate::ItemListRefs::default();
            let scoped = store
                .list_items_for_member(list.clone(), refs, first(), member)
                .await?;
            assert!(
                scoped.items.iter().any(|c| c.id == v_blocked.id),
                "granted-board blocker: blocked item appears in is:blocked",
            );
            list.blocked = Some(false);
            let refs = crate::ItemListRefs::default();
            let scoped_unblocked = store
                .list_items_for_member(list, refs, first(), member)
                .await?;
            assert!(
                !scoped_unblocked.items.iter().any(|c| c.id == v_blocked.id),
                "granted-board blocker: blocked item absent from -is:blocked",
            );
        }
    }
    Ok(())
}
