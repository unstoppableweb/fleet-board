//! Grouped `query_items` and `facet_counts` cases:
//!
//! - each grouping key, and two sub-grouping pairs, give the groups, totals,
//!   order and pages of a brute-force model
//! - facet counts agree with a brute-force count over every card
//! - a group's pages stay exact while its members change between pages

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use board_core::{
    AgentId, BoardId, ItemCard, ItemId, ItemKind, LabelAppliesTo, LabelId, LabelName, LabelRef,
    NewLabel, PageRequest, PageToken, Priority, ProjectId, SetOwner, StatusCategory, TaskId,
    Timestamp,
    filter::{
        Catalog, CatalogBoard, CatalogLabel, CatalogStatus, Direction, FilterField, GroupedPage,
        Grouping, ItemGroup, NONE_KEY, QueryOrder, ResolvedFilter, ResolvedTerm, eval,
        other_filters,
    },
    input::{MoveTo, NewItem, Position, Precondition},
};

use super::query::read_all;
use super::{CaseResult, board_input, context, context_as, item_input, status_input, task_id};
use crate::{BoardWithStatuses, FilterQuery, GroupQuery, Store, StoreError};

const MINUTE: i64 = 60_000;

fn internal(error: impl std::fmt::Display) -> StoreError {
    StoreError::Internal(error.to_string())
}

fn resolve(catalog: &Catalog, text: &str) -> CaseResult<ResolvedFilter> {
    let expr = board_core::filter::parse(text).map_err(|e| internal(format!("{text}: {e}")))?;
    board_core::filter::resolve(&expr, catalog).map_err(|e| internal(format!("{text}: {e}")))
}

fn group_by(catalog: &Catalog, text: &str) -> CaseResult<Grouping> {
    let group_by: board_core::filter::GroupBy = text.parse().map_err(internal)?;
    board_core::filter::resolve_group_by(&group_by, catalog).map_err(internal)
}

/// Two boards, three people, two projects, parents, and a label group on
/// each board.
struct GroupFixture {
    store: Arc<dyn Store>,
    catalog: Catalog,
    /// In slug order.
    boards: Vec<BoardWithStatuses>,
    /// Label names by id.
    labels: BTreeMap<LabelId, String>,
    /// Items by id: `(board slug, board id, number, title)`, projects too.
    items: BTreeMap<ItemId, (String, BoardId, u64, String)>,
    /// Every task, in the `created` order.
    cards: Vec<ItemCard>,
}

async fn group_fixture(store: Arc<dyn Store>) -> CaseResult<GroupFixture> {
    let me_ctx = context(store.as_ref(), MINUTE).await?;
    let me = me_ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    // Created out of slug order.
    let beta = store
        .create_board(
            &me_ctx,
            board_input(
                "qg-beta",
                Some(vec![
                    status_input("Backlog", StatusCategory::Backlog)?,
                    status_input("Doing", StatusCategory::Active)?,
                    status_input("Done", StatusCategory::Done)?,
                ]),
            )?,
        )
        .await?
        .value;
    let alpha = store
        .create_board(
            &me_ctx,
            board_input(
                "qg-alpha",
                Some(vec![
                    status_input("Todo", StatusCategory::Queued)?,
                    status_input("Doing", StatusCategory::Active)?,
                    status_input("Review", StatusCategory::Review)?,
                    status_input("Done", StatusCategory::Done)?,
                ]),
            )?,
        )
        .await?
        .value;
    let mut people = Vec::new();
    for name in ["qg-zed", "qg-amy"] {
        let ctx = context_as(store.as_ref(), name, MINUTE).await?;
        for board in [&alpha, &beta] {
            store.join_board(&ctx, board.board.id).await?;
        }
        people.push(ctx.actor.id().ok_or(StoreError::Unauthorized)?);
    }
    let (zed, amy) = (people[0], people[1]);

    // Labels: `area` is a group on both boards, with `UI` and `api` on alpha
    // and `docs` on beta.
    let label = |name: &str, group| -> CaseResult<NewLabel> {
        Ok(NewLabel {
            name: LabelName::parse(name)?,
            color: None,
            description: None,
            group,
            applies_to: LabelAppliesTo::Any,
        })
    };
    let mut labels = BTreeMap::new();
    let mut catalog_labels = Vec::new();
    let mut make = async |board: BoardId, name: &str, group: Option<LabelId>| {
        let made = store
            .create_label(&me_ctx, board, label(name, group)?)
            .await?
            .value;
        labels.insert(made.id, name.to_owned());
        catalog_labels.push(CatalogLabel {
            id: made.id,
            name: name.to_owned(),
            group,
        });
        CaseResult::Ok(made.id)
    };
    let alpha_area = make(alpha.board.id, "area", None).await?;
    make(alpha.board.id, "UI", Some(alpha_area)).await?;
    make(alpha.board.id, "api", Some(alpha_area)).await?;
    make(alpha.board.id, "bug", None).await?;
    let beta_area = make(beta.board.id, "area", None).await?;
    make(beta.board.id, "docs", Some(beta_area)).await?;

    let new_project = |board: &BoardWithStatuses, title: &str| -> CaseResult<NewItem> {
        let mut input = item_input(board.board.id, None, title, Position::Bottom, None, None)?;
        input.kind = ItemKind::Project;
        Ok(input)
    };
    let project_of = |card: &ItemCard| -> CaseResult<ProjectId> {
        match card.id {
            ItemId::Project(id) => Ok(id),
            ItemId::Task(_) => Err(internal("a project fixture expected")),
        }
    };
    let mut clock = 2 * MINUTE;
    let mut tick = || {
        clock += MINUTE;
        clock
    };
    let mut items: BTreeMap<ItemId, (String, BoardId, u64, String)> = BTreeMap::new();
    let mut remember = |card: &ItemCard, board: &BoardWithStatuses| {
        items.insert(
            card.id,
            (
                board.board.slug.to_string(),
                board.board.id,
                card.number,
                card.title.to_string(),
            ),
        );
    };
    // Beta's project first, so number order differs from creation order across boards.
    let beta_project = store
        .create_item(
            &context(store.as_ref(), tick()).await?,
            new_project(&beta, "Beta project")?,
            None,
        )
        .await?
        .value
        .item;
    remember(&beta_project, &beta);
    let alpha_project = store
        .create_item(
            &context(store.as_ref(), tick()).await?,
            new_project(&alpha, "Alpha project")?,
            None,
        )
        .await?
        .value
        .item;
    remember(&alpha_project, &alpha);

    let priorities = [
        Priority::Urgent,
        Priority::None,
        Priority::High,
        Priority::Low,
        Priority::Medium,
        Priority::None,
    ];
    let owners = [Some(me), None, Some(zed), Some(amy), None];
    let mut parents: Vec<TaskId> = Vec::new();
    for (board, count, statuses) in [(&alpha, 18usize, [0, 1, 3]), (&beta, 10, [0, 1, 2])] {
        for n in 0..count {
            let mut input = item_input(
                board.board.id,
                Some(board.task_statuses[statuses[n % 3]].id),
                &format!("{} {n:02}", board.board.slug),
                Position::Bottom,
                None,
                None,
            )?;
            input.priority = priorities[n % priorities.len()];
            input.owner = owners[n % owners.len()];
            let names: &[&str] = match (board.board.id == alpha.board.id, n % 6) {
                (true, 0 | 3) => &["UI"],
                (true, 1) => &["bug"],
                (true, 2) => &["api"],
                (true, 4) => &["api", "bug"],
                (false, 0 | 2) => &["docs"],
                _ => &[],
            };
            input.labels = names
                .iter()
                .map(|name| LabelRef::parse(name))
                .collect::<Result<_, _>>()?;
            let project = if board.board.id == alpha.board.id {
                &alpha_project
            } else {
                &beta_project
            };
            if n % 4 == 0 {
                input.project = Some(project_of(project)?);
            }
            if n >= 5 && n % 5 != 0 {
                input.parent = parents.last().copied();
            }
            let card = store
                .create_item(&context(store.as_ref(), tick()).await?, input, None)
                .await?
                .value
                .item;
            remember(&card, board);
            if n % 5 == 0 {
                parents.push(task_id(card.id)?);
            }
        }
    }
    let mut boards = vec![alpha, beta];
    boards.sort_by(|a, b| a.board.slug.as_str().cmp(b.board.slug.as_str()));
    let mut catalog = Catalog::new(Some(me), Timestamp(clock + MINUTE));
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
    catalog.agents.insert("@qg-zed".into(), zed);
    catalog.agents.insert("@qg-amy".into(), amy);
    let mut fixture = GroupFixture {
        store,
        catalog,
        boards,
        labels,
        items,
        cards: Vec::new(),
    };
    fixture.cards = read_all(
        &fixture.store,
        &fixture.query(
            ResolvedFilter::default(),
            QueryOrder::Created(Direction::Asc),
        ),
        200,
    )
    .await?;
    Ok(fixture)
}

/// Every condition of the term reads only the status (status, category, board).
fn on_status(term: &ResolvedTerm) -> bool {
    let reads = |field: FilterField| {
        matches!(
            field,
            FilterField::Status | FilterField::StatusCategory | FilterField::Board
        )
    };
    match term {
        ResolvedTerm::Condition(condition) => reads(condition.field),
        ResolvedTerm::Any { any } => any.iter().all(|c| reads(c.field)),
    }
}

/// A status of the scope, in the status order.
struct ScopeStatus {
    board: BoardId,
    slug: String,
    status: board_core::StatusId,
    name: String,
    category: StatusCategory,
}

impl GroupFixture {
    fn query(&self, filter: ResolvedFilter, order: QueryOrder) -> FilterQuery {
        FilterQuery {
            boards: Vec::new(),
            kind: ItemKind::Task,
            filter,
            order,
            now: self.catalog.now,
        }
    }

    /// The statuses the filter's status conditions allow, in the status order.
    fn statuses(&self, filter: &ResolvedFilter) -> CaseResult<Vec<ScopeStatus>> {
        let status_terms = ResolvedFilter {
            all: filter
                .all
                .iter()
                .filter(|t| on_status(t))
                .cloned()
                .collect(),
        };
        let mut probe = self
            .cards
            .first()
            .cloned()
            .ok_or_else(|| internal("no cards"))?;
        let mut allowed = Vec::new();
        for board in &self.boards {
            for status in &board.task_statuses {
                probe.board_id = board.board.id;
                probe.status_id = status.id;
                probe.status_category = Some(status.category);
                if eval(&status_terms, &probe) == Some(true) {
                    allowed.push(ScopeStatus {
                        board: board.board.id,
                        slug: board.board.slug.to_string(),
                        status: status.id,
                        name: status.name.to_string(),
                        category: status.category,
                    });
                }
            }
        }
        Ok(allowed)
    }

    /// The status key of a status for a grouping on the status.
    fn status_key(grouping: &Grouping, status: &ScopeStatus) -> Option<String> {
        match grouping {
            Grouping::Status => Some(status.status.to_string()),
            Grouping::StatusCategory => Some(board_core::filter::category_key(status.category)),
            Grouping::Board => Some(status.board.to_string()),
            _ => None,
        }
    }

    /// The model of the group order: `(key, name)` for each listed value.
    /// A grouping on the status lists the values of `statuses`. Another
    /// grouping lists the keys of `members`, with `none` last.
    fn values(
        &self,
        grouping: &Grouping,
        statuses: &[ScopeStatus],
        members: &[&ItemCard],
    ) -> Vec<(String, Option<String>)> {
        let mut seen = HashSet::new();
        match grouping {
            Grouping::Status => {
                return statuses
                    .iter()
                    .map(|s| (s.status.to_string(), Some(s.name.clone())))
                    .collect();
            }
            Grouping::Board => {
                return statuses
                    .iter()
                    .filter(|s| seen.insert(s.board))
                    .map(|s| (s.board.to_string(), Some(s.slug.clone())))
                    .collect();
            }
            Grouping::StatusCategory => {
                let order = [
                    StatusCategory::Backlog,
                    StatusCategory::Queued,
                    StatusCategory::Active,
                    StatusCategory::Review,
                    StatusCategory::Blocked,
                    StatusCategory::Done,
                ];
                return order
                    .into_iter()
                    .filter(|c| statuses.iter().any(|s| s.category == *c))
                    .map(|c| (board_core::filter::category_key(c), None))
                    .collect();
            }
            _ => {}
        }
        let mut keys: BTreeMap<String, Option<String>> = BTreeMap::new();
        for card in members {
            for key in grouping.keys_of(card) {
                let name = match grouping {
                    Grouping::Owner => card.owner.as_ref().map(|o| o.name.to_string()),
                    Grouping::LabelGroup { .. } => key
                        .parse::<LabelId>()
                        .ok()
                        .and_then(|id| self.labels.get(&id).cloned()),
                    Grouping::Project | Grouping::Parent => key
                        .parse::<ItemId>()
                        .ok()
                        .and_then(|id| self.items.get(&id).map(|item| item.3.clone())),
                    _ => None,
                };
                let name = if key_is_none(grouping, &key) {
                    None
                } else {
                    name
                };
                keys.insert(key, name);
            }
        }
        let none = keys.remove_entry(NONE_KEY);
        let mut values: Vec<(String, Option<String>)> = keys.into_iter().collect();
        match grouping {
            Grouping::Priority => {
                let place = |key: &str| {
                    ["urgent", "high", "medium", "low", "unknown", "none"]
                        .iter()
                        .position(|p| *p == key)
                };
                if let Some(none) = none {
                    values.push(none);
                }
                values.sort_by_key(|(key, _)| place(key));
                return values;
            }
            Grouping::Owner | Grouping::LabelGroup { .. } => values.sort_by_key(|(key, name)| {
                (name.clone().unwrap_or_default().to_lowercase(), key.clone())
            }),
            Grouping::Project | Grouping::Parent => values.sort_by_key(|(key, _)| {
                let item = key
                    .parse::<ItemId>()
                    .ok()
                    .and_then(|id| self.items.get(&id));
                (
                    item.map(|(slug, board, number, _)| (slug.clone(), *board, *number)),
                    key.clone(),
                )
            }),
            _ => {}
        }
        values.extend(none);
        values
    }
}

/// Whether `key` is the group without a value (not the `none` priority).
fn key_is_none(grouping: &Grouping, key: &str) -> bool {
    key == NONE_KEY && grouping.has_none()
}

fn ids(cards: &[ItemCard]) -> Vec<ItemId> {
    cards.iter().map(|card| card.id).collect()
}

/// Checks one level of groups (and their pages) against the model.
#[expect(
    clippy::too_many_arguments,
    reason = "one level of groups and its context"
)]
async fn check_groups(
    fx: &GroupFixture,
    query: &FilterQuery,
    statuses: &[ScopeStatus],
    members: &[&ItemCard],
    grouping: &Grouping,
    parent: Option<(&Grouping, &str)>,
    groups: &[ItemGroup],
    limit: u32,
    what: &str,
) -> CaseResult {
    let expected = fx.values(grouping, statuses, members);
    let got: Vec<(String, Option<String>)> = groups
        .iter()
        .map(|group| (group.key.clone(), group.name.clone()))
        .collect();
    assert_eq!(got, expected, "{what}: the groups, in order");
    for group in groups {
        let in_group: Vec<ItemId> = members
            .iter()
            .filter(|card| grouping.keys_of(card).contains(&group.key))
            .map(|card| card.id)
            .collect();
        let what = format!("{what} / {}", group.key);
        assert_eq!(group.total, in_group.len() as u64, "{what}: the total");
        assert_eq!(group.sub_groups.len(), 0);
        let first = ids(&group.items);
        let size = usize::try_from(limit).map_err(internal)?;
        assert_eq!(
            first,
            in_group.iter().take(size).copied().collect::<Vec<_>>(),
            "{what}: the first page"
        );
        assert_eq!(group.next.is_some(), in_group.len() > size, "{what}: next");
        let mut keys = Vec::new();
        if let Some(parent) = parent {
            keys.push(parent);
        }
        keys.push((grouping, group.key.as_str()));
        let listed = Box::pin(walk(
            &fx.store,
            query,
            &keys,
            first,
            group.next.clone(),
            limit,
        ))
        .await?;
        assert_eq!(listed, in_group, "{what}: every page of the group");
    }
    Ok(())
}

/// Checks `query_items` grouping:
///
/// - Each `group_by` key gives the model's groups in the documented order,
///   with the model's totals and first pages.
/// - Each group's later pages give the rest of the group.
/// - `status` lists every allowed status, also when it is empty.
/// - Two `sub_group_by` pairs: `board` then `status` (only each board's own
///   statuses), and `owner` then `label_group`.
/// - `rank` with a status grouping on one board.
/// - The bounds: `rank` with another grouping, two equal levels, a token.
pub async fn query_groups_contract(store: Arc<dyn Store>) -> CaseResult {
    let fx = Box::pin(group_fixture(store)).await?;
    let head = fx.store.head().await?;
    let limit = 2;
    let groupings = [
        "status",
        "status_category",
        "owner",
        "priority",
        "label_group:area",
        "project",
        "parent",
        "board",
    ];
    for text in [
        "",
        "priority>=low -label:bug",
        "status-category:queued,active (owner:@me OR label:area)",
    ] {
        let filter = resolve(&fx.catalog, text)?;
        let query = fx.query(filter.clone(), QueryOrder::Created(Direction::Asc));
        let members: Vec<&ItemCard> = fx
            .cards
            .iter()
            .filter(|card| eval(&filter, card) == Some(true))
            .collect();
        assert!(members.len() > 4, "{text}: a filtered set");
        let statuses = fx.statuses(&filter)?;
        for name in groupings {
            let grouping = group_by(&fx.catalog, name)?;
            let page: GroupedPage = fx
                .store
                .query_groups(
                    GroupQuery {
                        query: query.clone(),
                        group_by: grouping.clone(),
                        sub_group_by: None,
                    },
                    PageRequest { limit, after: None },
                )
                .await?;
            assert!(!page.truncated);
            assert_eq!(page.cursor, head);
            let what = format!("{text:?} by {name}");
            check_groups(
                &fx,
                &query,
                &statuses,
                &members,
                &grouping,
                None,
                &page.groups,
                limit,
                &what,
            )
            .await?;
        }
        if text.is_empty() {
            // Review on alpha is empty and still a group.
            let by_status = fx.values(&Grouping::Status, &statuses, &members);
            assert_eq!(by_status.len(), 7, "every status of both boards");
        }

        // Two levels.
        for (first, second) in [("board", "status"), ("owner", "label_group:area")] {
            let (by, sub) = (
                group_by(&fx.catalog, first)?,
                group_by(&fx.catalog, second)?,
            );
            let page = fx
                .store
                .query_groups(
                    GroupQuery {
                        query: query.clone(),
                        group_by: by.clone(),
                        sub_group_by: Some(sub.clone()),
                    },
                    PageRequest { limit, after: None },
                )
                .await?;
            assert!(!page.truncated);
            let expected = fx.values(&by, &statuses, &members);
            let keys: Vec<(String, Option<String>)> = page
                .groups
                .iter()
                .map(|g| (g.key.clone(), g.name.clone()))
                .collect();
            assert_eq!(keys, expected, "{text:?} by {first}, {second}");
            for group in &page.groups {
                let in_group: Vec<&ItemCard> = members
                    .iter()
                    .copied()
                    .filter(|card| by.keys_of(card).contains(&group.key))
                    .collect();
                let what = format!("{text:?} by {first} {} then {second}", group.key);
                assert_eq!(group.total, in_group.len() as u64, "{what}: total");
                assert!(group.items.is_empty() && group.next.is_none());
                // A sub-grouping on the status lists only the group's statuses.
                let sub_statuses: Vec<ScopeStatus> = fx
                    .statuses(&filter)?
                    .into_iter()
                    .filter(|status| {
                        GroupFixture::status_key(&by, status).is_none_or(|key| key == group.key)
                    })
                    .collect();
                Box::pin(check_groups(
                    &fx,
                    &query,
                    &sub_statuses,
                    &in_group,
                    &sub,
                    Some((&by, group.key.as_str())),
                    &group.sub_groups,
                    limit,
                    &what,
                ))
                .await?;
            }
        }
    }

    // Rank: one board's columns.
    let alpha = &fx.boards[0];
    let filter = resolve(&fx.catalog, "-owner:none")?;
    let mut rank = fx.query(filter.clone(), QueryOrder::Rank);
    rank.boards = vec![alpha.board.id];
    let in_rank = read_all(&fx.store, &rank, 200).await?;
    let members: Vec<&ItemCard> = in_rank.iter().collect();
    let statuses: Vec<ScopeStatus> = fx
        .statuses(&filter)?
        .into_iter()
        .filter(|status| status.board == alpha.board.id)
        .collect();
    let page = fx
        .store
        .query_groups(
            GroupQuery {
                query: rank.clone(),
                group_by: Grouping::Status,
                sub_group_by: None,
            },
            PageRequest { limit, after: None },
        )
        .await?;
    check_groups(
        &fx,
        &rank,
        &statuses,
        &members,
        &Grouping::Status,
        None,
        &page.groups,
        limit,
        "rank by status",
    )
    .await?;

    // Bounds.
    let refused = async |request: GroupQuery, after: Option<PageToken>| {
        matches!(
            fx.store
                .query_groups(request, PageRequest { limit, after })
                .await,
            Err(StoreError::Invalid(_))
        )
    };
    let request = |query: &FilterQuery, by: Grouping, sub: Option<Grouping>| GroupQuery {
        query: query.clone(),
        group_by: by,
        sub_group_by: sub,
    };
    assert!(
        refused(request(&rank, Grouping::Owner, None), None).await,
        "rank by owner"
    );
    assert!(
        refused(
            request(&rank, Grouping::Status, Some(Grouping::Owner)),
            None
        )
        .await,
        "rank with a sub-grouping"
    );
    let created = fx.query(
        ResolvedFilter::default(),
        QueryOrder::Created(Direction::Asc),
    );
    assert!(
        refused(
            request(&created, Grouping::Owner, Some(Grouping::Owner)),
            None
        )
        .await,
        "two equal levels"
    );
    assert!(
        refused(
            request(&created, Grouping::Owner, None),
            Some(PageToken("[]".into()))
        )
        .await,
        "a token on a grouped request"
    );
    Ok(())
}

/// The filter text that `facet_counts` must count under, for each filter
/// text and property of [`facet_counts_contract`], written by hand: the
/// conditions on the property are gone, and so is each OR group that has
/// one. For `label_group:area`, `label:area` and `label:UI` (a member) are
/// conditions on the property.
fn facet_others(text: &'static str, property: &str) -> &'static str {
    match (text, property) {
        ("status:Doing priority>=medium", "status") => "priority>=medium",
        ("status:Doing priority>=medium", "priority") => "status:Doing",
        ("(owner:@me OR label:UI) -priority:none", "owner" | "label_group:area") => {
            "-priority:none"
        }
        ("(owner:@me OR label:UI) -priority:none", "priority") => "(owner:@me OR label:UI)",
        ("status-category:active,done label:area -owner:@qg-zed", "status_category") => {
            "label:area -owner:@qg-zed"
        }
        ("status-category:active,done label:area -owner:@qg-zed", "label_group:area") => {
            "status-category:active,done -owner:@qg-zed"
        }
        ("status-category:active,done label:area -owner:@qg-zed", "owner") => {
            "status-category:active,done label:area"
        }
        ("board:qg-beta", "board") => "",
        // No condition on the property: every condition stays.
        (text, _) => text,
    }
}

/// Checks `facet_counts` against a brute-force count, for each property and
/// filter:
///
/// 1. Read every card with no filter.
/// 2. Keep the cards that the filter without its conditions on the property
///    accepts (`filter::eval`, with card-evaluable filters only).
/// 3. Count each card under each of its keys.
///
/// The values follow the group order. The total is what the full filter
/// accepts, and `hidden_by_filters` is the rest of the scope.
pub async fn facet_counts_contract(store: Arc<dyn Store>) -> CaseResult {
    let fx = Box::pin(group_fixture(store)).await?;
    let head = fx.store.head().await?;
    let properties = [
        "status",
        "status_category",
        "owner",
        "priority",
        "label_group:area",
        "project",
        "parent",
        "board",
    ];
    for text in [
        "",
        "status:Doing priority>=medium",
        "(owner:@me OR label:UI) -priority:none",
        "status-category:active,done label:area -owner:@qg-zed",
        "board:qg-beta",
    ] {
        let filter = resolve(&fx.catalog, text)?;
        let matched = fx
            .cards
            .iter()
            .filter(|card| eval(&filter, card) == Some(true))
            .count() as u64;
        for name in properties {
            let property = group_by(&fx.catalog, name)?;
            // The expected "other filters", written by hand, so the case does
            // not trust `other_filters` (the code under test).
            let others = resolve(&fx.catalog, facet_others(text, name))?;
            let members: Vec<&ItemCard> = fx
                .cards
                .iter()
                .filter(|card| eval(&others, card) == Some(true))
                .collect();
            let mut brute: BTreeMap<String, u64> = BTreeMap::new();
            for card in &members {
                for key in property.keys_of(card) {
                    *brute.entry(key).or_default() += 1;
                }
            }
            let expected: Vec<(String, Option<String>, u64)> = fx
                .values(&property, &fx.statuses(&others)?, &members)
                .into_iter()
                .map(|(key, name)| {
                    let count = brute.get(&key).copied().unwrap_or(0);
                    (key, name, count)
                })
                .collect();
            let what = format!("{text:?}, facet {name}");
            for (key, count) in &brute {
                assert!(
                    expected.iter().any(|(k, _, c)| k == key && c == count),
                    "{what}: {key} is listed"
                );
            }
            let counts = fx
                .store
                .facet_counts(
                    fx.query(filter.clone(), QueryOrder::Unified),
                    property.clone(),
                )
                .await?;
            let got: Vec<(String, Option<String>, u64)> = counts
                .values
                .iter()
                .map(|value| (value.key.clone(), value.name.clone(), value.count))
                .collect();
            assert_eq!(got, expected, "{what}: the counts, in order");
            assert_eq!(counts.total, matched, "{what}: the total");
            assert_eq!(
                counts.hidden_by_filters,
                fx.cards.len() as u64 - matched,
                "{what}: hidden by filters"
            );
            assert!(!counts.truncated);
            assert_eq!(counts.cursor, head);
        }
    }
    // The other filters of `status` keep the priority condition only.
    let filter = resolve(&fx.catalog, "status:Doing priority>=medium")?;
    let others = other_filters(&filter, &Grouping::Status);
    assert_eq!(others.all.len(), 1);
    Ok(())
}

/// Checks that a group's pages stay exact while its members change between
/// pages:
///
/// - Status groups on one board in `rank` order. Between pages, cards move
///   out of the group (seen and not yet seen), into it and to its top. One
///   card changes its title only.
/// - Owner groups across boards in `created` order. Between pages, owners
///   change.
///
/// The pages list each card that stayed in the group with the same sort key
/// exactly once, in order. They list no card twice.
pub async fn grouped_paging_change_contract(store: Arc<dyn Store>) -> CaseResult {
    let me_ctx = context(store.as_ref(), MINUTE).await?;
    let mut boards = Vec::new();
    for slug in ["qgp-one", "qgp-two"] {
        boards.push(
            store
                .create_board(
                    &me_ctx,
                    board_input(
                        slug,
                        Some(vec![
                            status_input("Todo", StatusCategory::Queued)?,
                            status_input("Doing", StatusCategory::Active)?,
                            status_input("Done", StatusCategory::Done)?,
                        ]),
                    )?,
                )
                .await?
                .value,
        );
    }
    let mut people: Vec<AgentId> = Vec::new();
    for name in ["qgp-zed", "qgp-amy"] {
        let ctx = context_as(store.as_ref(), name, MINUTE).await?;
        for board in &boards {
            store.join_board(&ctx, board.board.id).await?;
        }
        people.push(ctx.actor.id().ok_or(StoreError::Unauthorized)?);
    }
    let one = &boards[0];
    let (todo, doing, done) = (
        one.task_statuses[0].id,
        one.task_statuses[1].id,
        one.task_statuses[2].id,
    );
    let mut now = 2 * MINUTE;
    let mut created = Vec::new();
    for n in 0..20 {
        let board = &boards[n % 2];
        let status = if n < 16 || n % 2 == 1 {
            board.task_statuses[0].id
        } else {
            board.task_statuses[1].id
        };
        let mut input = item_input(
            board.board.id,
            Some(status),
            &format!("paged {n:02}"),
            Position::Bottom,
            None,
            None,
        )?;
        input.owner = Some(people[(n / 2) % 2]);
        now += MINUTE;
        created.push(
            store
                .create_item(&context(store.as_ref(), now).await?, input, None)
                .await?
                .value
                .item,
        );
    }
    let limit = 3;
    let page_of = async |query: &FilterQuery, grouping: Grouping| {
        fx_first(&store, query, grouping, limit).await
    };

    // Status groups, rank order, one board.
    let rank = FilterQuery {
        boards: vec![one.board.id],
        kind: ItemKind::Task,
        filter: ResolvedFilter::default(),
        order: QueryOrder::Rank,
        now: Timestamp(now),
    };
    let before = read_all(&store, &rank, 200).await?;
    let todo_before: Vec<ItemId> = before
        .iter()
        .filter(|card| card.status_id == todo)
        .map(|card| card.id)
        .collect();
    assert!(todo_before.len() > 2 * limit as usize);
    let group = page_of(&rank, Grouping::Status).await?;
    let first = group
        .iter()
        .find(|g| g.key == todo.to_string())
        .ok_or_else(|| internal("the Todo group"))?;
    let seen = ids(&first.items);
    let left = seen[0];
    let token = first
        .next
        .clone()
        .ok_or_else(|| internal("a second page"))?;
    // Between pages: a seen card leaves, an unseen card leaves, a card
    // joins at the bottom, a new card joins at the top, and one card
    // changes its title only.
    let mv = async |item: ItemId, status, position, at: i64| {
        store
            .move_item(
                &context(store.as_ref(), at).await?,
                item,
                MoveTo { status, position },
                None,
                Precondition::default(),
            )
            .await
            .map(|_| ())
    };
    now += MINUTE;
    mv(left, doing, Position::Top, now).await?;
    let unseen = todo_before[seen.len() + 1];
    now += MINUTE;
    mv(unseen, done, Position::Bottom, now).await?;
    let joiner = before
        .iter()
        .find(|card| card.status_id == doing)
        .map(|card| card.id)
        .ok_or_else(|| internal("a Doing card"))?;
    now += MINUTE;
    mv(joiner, todo, Position::Bottom, now).await?;
    now += MINUTE;
    store
        .create_item(
            &context(store.as_ref(), now).await?,
            item_input(
                one.board.id,
                Some(todo),
                "paged new top",
                Position::Top,
                None,
                None,
            )?,
            None,
        )
        .await?;
    let retitled = todo_before[seen.len() + 2];
    now += MINUTE;
    store
        .update_item(
            &context(store.as_ref(), now).await?,
            retitled,
            board_core::input::ItemPatch {
                title: Some(board_core::ItemTitle::parse("paged retitled")?),
                ..board_core::input::ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let listed = Box::pin(walk(
        &store,
        &rank,
        &[(&Grouping::Status, todo.to_string().as_str())],
        seen,
        Some(token),
        limit,
    ))
    .await?;
    let unmoved: Vec<ItemId> = todo_before
        .iter()
        .copied()
        .filter(|id| *id != unseen && *id != left)
        .collect();
    assert_once_in_order(&listed, &unmoved, "Todo by rank");
    assert!(listed.contains(&joiner), "a card that joined at the bottom");
    assert!(
        !listed.contains(&unseen),
        "a card that left before its page"
    );

    // Owner groups, created order, both boards.
    let by_created = FilterQuery {
        boards: Vec::new(),
        order: QueryOrder::Created(Direction::Asc),
        ..rank
    };
    let zed = people[0];
    let zed_before: Vec<ItemId> = read_all(&store, &by_created, 200)
        .await?
        .iter()
        .filter(|card| card.owner.as_ref().map(|o| o.id) == Some(zed))
        .map(|card| card.id)
        .collect();
    let groups = page_of(&by_created, Grouping::Owner).await?;
    let first = groups
        .iter()
        .find(|g| g.key == zed.to_string())
        .ok_or_else(|| internal("zed's group"))?;
    let seen = ids(&first.items);
    let token = first
        .next
        .clone()
        .ok_or_else(|| internal("a second page"))?;
    let set_owner = async |item: ItemId, owner: AgentId, at: i64| {
        store
            .set_owner(
                &context(store.as_ref(), at).await?,
                item,
                SetOwner {
                    owner: Some(owner),
                    steal: true,
                    message: None,
                },
                Precondition::default(),
            )
            .await
            .map(|_| ())
    };
    let gone = zed_before[seen.len() + 1];
    now += MINUTE;
    set_owner(seen[1], people[1], now).await?;
    now += MINUTE;
    set_owner(gone, people[1], now).await?;
    let joiner = created
        .iter()
        .find(|card| card.owner.as_ref().map(|o| o.id) == Some(people[1]))
        .map(|card| card.id)
        .ok_or_else(|| internal("amy's card"))?;
    now += MINUTE;
    set_owner(joiner, zed, now).await?;
    let listed = Box::pin(walk(
        &store,
        &by_created,
        &[(&Grouping::Owner, zed.to_string().as_str())],
        seen.clone(),
        Some(token),
        limit,
    ))
    .await?;
    let unmoved: Vec<ItemId> = zed_before
        .iter()
        .copied()
        .filter(|id| *id != gone && *id != seen[1])
        .collect();
    assert_once_in_order(&listed, &unmoved, "zed by created");
    assert!(!listed.contains(&gone), "a card that left before its page");

    // The totals follow the changes.
    let groups = page_of(&by_created, Grouping::Owner).await?;
    let zed_now = read_all(&store, &by_created, 200)
        .await?
        .iter()
        .filter(|card| card.owner.as_ref().map(|o| o.id) == Some(zed))
        .count() as u64;
    assert_eq!(
        groups
            .iter()
            .find(|g| g.key == zed.to_string())
            .map(|g| g.total),
        Some(zed_now)
    );
    Ok(())
}

/// The groups of a first-pages request with no sub-grouping.
async fn fx_first(
    store: &Arc<dyn Store>,
    query: &FilterQuery,
    grouping: Grouping,
    limit: u32,
) -> CaseResult<Vec<ItemGroup>> {
    Ok(store
        .query_groups(
            GroupQuery {
                query: query.clone(),
                group_by: grouping,
                sub_group_by: None,
            },
            PageRequest { limit, after: None },
        )
        .await?
        .groups)
}

/// Pages one group to the end from `next`, after its first page `seen`.
async fn walk(
    store: &Arc<dyn Store>,
    query: &FilterQuery,
    keys: &[(&Grouping, &str)],
    seen: Vec<ItemId>,
    mut next: Option<PageToken>,
    limit: u32,
) -> CaseResult<Vec<ItemId>> {
    let mut narrowed = query.clone();
    for (grouping, key) in keys {
        narrowed.filter.all.push(ResolvedTerm::Condition(
            grouping.key_condition(key).map_err(internal)?,
        ));
    }
    let mut listed = seen;
    for _ in 0..1_000 {
        let Some(after) = next.take() else {
            return Ok(listed);
        };
        let page = store
            .query_items(
                narrowed.clone(),
                PageRequest {
                    limit,
                    after: Some(after),
                },
            )
            .await?;
        listed.extend(ids(&page.items));
        next = page.next;
    }
    Err(internal("a group's pages never ended"))
}

/// Every card of `unmoved` is in `listed` exactly once and in the same
/// order, and no card of `listed` repeats.
fn assert_once_in_order(listed: &[ItemId], unmoved: &[ItemId], what: &str) {
    let mut seen = HashSet::new();
    for id in listed {
        assert!(seen.insert(*id), "{what}: {id} listed twice");
    }
    let kept: Vec<ItemId> = listed
        .iter()
        .copied()
        .filter(|id| unmoved.contains(id))
        .collect();
    assert_eq!(kept, unmoved, "{what}: every unmoved card once, in order");
}

/// A resolver that runs `change` (store writes) between the catalog read
/// and the work, then makes its request with `make` from the catalog that
/// it got. So the change always comes after the catalog read and before the
/// work, in that order, not by a race.
fn changing<T: Send + 'static>(
    change: impl std::future::Future<Output = CaseResult> + Send + 'static,
    make: impl FnOnce(Catalog) -> CaseResult<T> + Send + 'static,
) -> Box<dyn FnOnce(crate::ScopeCatalog) -> Result<T, crate::ScopedQueryError> + Send> {
    let (go, start) = tokio::sync::oneshot::channel::<()>();
    let (finished, done) = std::sync::mpsc::channel::<CaseResult>();
    tokio::spawn(async move {
        if start.await.is_ok() {
            let _ = finished.send(change.await);
        }
    });
    Box::new(move |scope| {
        let _ = go.send(());
        done.recv().map_err(internal)??;
        let mut catalog = Catalog::new(None, Timestamp(1_000));
        catalog.boards = scope.boards;
        catalog.statuses = scope.statuses;
        catalog.labels = scope.labels;
        Ok(make(catalog)?)
    })
}

/// The scoped error as a store error, for `?` in a case.
fn scoped(error: crate::ScopedQueryError) -> StoreError {
    match error {
        crate::ScopedQueryError::Store(error) => error,
        other => StoreError::Invalid(other.to_string()),
    }
}

/// A new board `slug` with the default statuses and one card in its active
/// status: a catalog change that also adds a card to the counts.
async fn new_board_with_card(store: Arc<dyn Store>, slug: &'static str) -> CaseResult {
    let ctx = context(store.as_ref(), 100 * MINUTE).await?;
    let board = store
        .create_board(&ctx, board_input(slug, None)?)
        .await?
        .value;
    let active = board
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Active)
        .ok_or_else(|| internal("the default statuses have an active status"))?
        .id;
    store
        .create_item(
            &ctx,
            item_input(
                board.board.id,
                Some(active),
                "scoped new",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?;
    Ok(())
}

/// [`Store::query_groups_in_scope`] and [`Store::facet_counts_in_scope`]:
/// the catalog, the resolution and the work read one
/// snapshot, as [`Store::query_items_in_scope`] does. The resolver makes its
/// catalog changes between the catalog read and the work, in a forced order:
///
/// - A grouped read on every board, by status category: a new board with a
///   card in an active status.
/// - The facet counts on every board, by board: another new board with a
///   card.
/// - A grouped read on one board, `status:Review`, by status: `Review` gets
///   a new name, then `Todo` takes the name `Review`.
///
/// Each result must equal the result of the same request just before the
/// change: the same groups, totals, names, pages and cursor. The events
/// after the cursor name the change.
pub async fn grouped_scope_snapshot_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::{CatalogQuery, FacetQuery};
    use board_core::{BoardRef, BoardSlug, EventKind, StatusName, input::StatusPatch};

    let ctx = context(store.as_ref(), MINUTE).await?;
    let board = store
        .create_board(
            &ctx,
            board_input(
                "gs-one",
                Some(vec![
                    status_input("Todo", StatusCategory::Queued)?,
                    status_input("Review", StatusCategory::Active)?,
                    status_input("Done", StatusCategory::Done)?,
                ]),
            )?,
        )
        .await?
        .value;
    let (todo, review) = (board.task_statuses[0].id, board.task_statuses[1].id);
    for n in 0..6 {
        store
            .create_item(
                &context(store.as_ref(), 2 * MINUTE + n).await?,
                item_input(
                    board.board.id,
                    Some(if n % 2 == 0 { review } else { todo }),
                    &format!("scoped {n}"),
                    Position::Bottom,
                    None,
                    None,
                )?,
                None,
            )
            .await?;
    }
    let page = PageRequest {
        limit: 50,
        after: None,
    };
    let every_board = CatalogQuery {
        boards: None,
        member: None,
        statuses: false,
        labels: false,
        item_names: std::collections::BTreeSet::new(),
    };
    let query = |boards: Vec<BoardId>, filter: ResolvedFilter, order| FilterQuery {
        boards,
        kind: ItemKind::Task,
        filter,
        order,
        now: Timestamp(1_000),
    };

    // Every board, by status category: a new board and its card.
    let categories = GroupQuery {
        query: query(Vec::new(), ResolvedFilter::default(), QueryOrder::Unified),
        group_by: Grouping::StatusCategory,
        sub_group_by: None,
    };
    let before = store.query_groups(categories.clone(), page.clone()).await?;
    let request = categories.clone();
    let grouped = store
        .query_groups_in_scope(
            every_board.clone(),
            changing(
                new_board_with_card(Arc::clone(&store), "gs-two"),
                move |_| Ok(request),
            ),
            page.clone(),
        )
        .await
        .map_err(scoped)?;
    assert_eq!(
        grouped, before,
        "grouped, every board: the new board and its card come after the snapshot"
    );
    let events = store
        .events_after(&grouped.cursor, &crate::EventFilter::default(), 100)
        .await?;
    assert!(
        events
            .iter()
            .any(|event| event.body.kind() == EventKind::BoardCreated),
        "the events after the grouped cursor name the new board"
    );

    // Every board, the facet counts by board: one more new board and card.
    let boards = query(Vec::new(), ResolvedFilter::default(), QueryOrder::Unified);
    let before = store.facet_counts(boards.clone(), Grouping::Board).await?;
    let request = boards.clone();
    let facets = store
        .facet_counts_in_scope(
            every_board,
            changing(
                new_board_with_card(Arc::clone(&store), "gs-three"),
                move |_| {
                    Ok(FacetQuery {
                        query: request,
                        property: Grouping::Board,
                    })
                },
            ),
        )
        .await
        .map_err(scoped)?;
    assert_eq!(
        facets, before,
        "facet counts, every board: the new board and its card come after the snapshot"
    );

    // One board, `status:Review`, by status: two renames.
    let one = CatalogQuery {
        boards: Some(vec![BoardRef::Slug(
            BoardSlug::parse("gs-one").map_err(internal)?,
        )]),
        member: None,
        statuses: true,
        labels: false,
        item_names: std::collections::BTreeSet::new(),
    };
    let make = move |catalog: Catalog| -> CaseResult<GroupQuery> {
        Ok(GroupQuery {
            query: query(
                vec![board.board.id],
                resolve(&catalog, "status:Review")?,
                QueryOrder::Updated(Direction::Desc),
            ),
            group_by: Grouping::Status,
            sub_group_by: None,
        })
    };
    let mut catalog = Catalog::new(None, Timestamp(1_000));
    catalog.boards.push(CatalogBoard {
        id: board.board.id,
        slug: "gs-one".into(),
    });
    for status in &board.task_statuses {
        catalog.statuses.push(CatalogStatus {
            id: status.id,
            name: status.name.to_string(),
        });
    }
    let before = store.query_groups(make(catalog)?, page.clone()).await?;
    assert_eq!(
        before
            .groups
            .iter()
            .map(|group| (group.name.as_deref(), group.total))
            .collect::<Vec<_>>(),
        [(Some("Review"), 3)],
        "one board: the group of the status that the filter names"
    );
    let writer = Arc::clone(&store);
    let renames = async move {
        let ctx = context(writer.as_ref(), 200 * MINUTE).await?;
        let rename = |name: &str| -> CaseResult<StatusPatch> {
            Ok(StatusPatch {
                name: Some(StatusName::parse(name).map_err(internal)?),
                ..StatusPatch::default()
            })
        };
        writer
            .update_status(&ctx, review, rename("Checked")?)
            .await?;
        writer.update_status(&ctx, todo, rename("Review")?).await?;
        Ok(())
    };
    let renamed = store
        .query_groups_in_scope(one, changing(renames, make), page)
        .await
        .map_err(scoped)?;
    assert_eq!(
        renamed, before,
        "one board: the names, the totals and the cursor are those before the renames"
    );
    let updates = store
        .events_after(&renamed.cursor, &crate::EventFilter::default(), 100)
        .await?
        .iter()
        .filter(|event| event.body.kind() == EventKind::StatusUpdated)
        .count();
    assert_eq!(updates, 2, "the events after the cursor name both renames");
    Ok(())
}
