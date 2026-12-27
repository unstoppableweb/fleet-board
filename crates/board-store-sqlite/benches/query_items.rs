//! The `query_items` benchmark: first pages and
//! later pages of each order, on one board and across all boards, grouped
//! first pages and facet counts, over a fixture of `--boards` boards with
//! `--tasks` tasks each (default 10 × 10,000).
//! `docs/perf/query-items-bench.md` gives the method and the command.
//!
//! The benchmark builds the fixture one time, in a temporary directory,
//! through the `Store` API. Then it runs each shape `--warmup` times without
//! a measurement and `--runs` times with one, and prints p50, p95, p99 and
//! the maximum in milliseconds. It measures the store (SQL and card decode),
//! not the RPC. A grouped page and the facet counts have the same budget as
//! a page. A page that the time budget stops
//! (`board_core::limits::QUERY_PAGE_BUDGET_MS`) counts in the `stops` column
//! and its time counts in the samples. A later-page shape whose walk to its
//! token stops is in the output as stopped, with no samples.
//!
//! The concurrent shape sends pages at the same time: the six first pages
//! of a unified view that opens, and some keyed agent pages across all
//! boards. It shares the two query permits, so it measures the waits for a
//! permit too. It prints the latency of each kind of page. It also prints
//! the rate of budget stops, with `query_budget` (a stop during the work)
//! and `query_busy` (a stop in the wait for a permit) apart.
//!
//! `--write-latency` measures item writes instead (creates, moves and
//! claims) on the same fixture: with the `0031` indexes, without them, then
//! with them again.

#![allow(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a benchmark prints its results and computes percentiles"
)]

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, Instant};

use board_core::{
    ActorRef, AgentId, AgentKind, AgentName, AgentRef, BoardId, BoardSlug, Description, ItemKind,
    ItemTitle, LabelAppliesTo, LabelName, LabelRef, NewAgent, PageRequest, PageToken, Priority,
    Timestamp, TokenDigest,
    filter::{
        Catalog, CatalogBoard, CatalogLabel, Direction, GroupedPage, Grouping, QueryOrder,
        ResolvedFilter,
    },
    input::{NewBoard, NewItem, Position},
};
use board_store::{
    BoardWithStatuses, FilterQuery, GroupQuery, Store, StoreError, UnifiedColumnQuery, WriteCtx,
};
use board_store_sqlite::SqliteStore;

type BoxError = Box<dyn Error + Send + Sync>;
type BenchResult<T = ()> = Result<T, BoxError>;

/// The command-line settings.
#[derive(Debug, Clone, Copy)]
struct Settings {
    boards: usize,
    tasks: usize,
    runs: usize,
    warmup: usize,
    limit: u32,
    /// The later-page shapes start after this many pages.
    depth: usize,
    /// Measure item writes instead of pages.
    write_latency: bool,
    /// The page budget in milliseconds (default: the production budget).
    budget_ms: u64,
}

impl Settings {
    fn parse() -> BenchResult<Self> {
        let mut settings = Self {
            boards: 10,
            tasks: 10_000,
            runs: 200,
            warmup: 20,
            limit: 50,
            depth: 20,
            write_latency: false,
            budget_ms: board_core::limits::QUERY_PAGE_BUDGET_MS,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut value = || -> BenchResult<usize> {
                Ok(args
                    .next()
                    .ok_or_else(|| format!("{arg} needs a value"))?
                    .parse()?)
            };
            match arg.as_str() {
                "--boards" => settings.boards = value()?,
                "--tasks" => settings.tasks = value()?,
                "--runs" => settings.runs = value()?,
                "--warmup" => settings.warmup = value()?,
                "--limit" => settings.limit = u32::try_from(value()?)?,
                "--depth" => settings.depth = value()?,
                "--write-latency" => settings.write_latency = true,
                "--budget-ms" => settings.budget_ms = u64::try_from(value()?)?,
                // `cargo bench` passes `--bench` to a harness-less target.
                "--bench" => {}
                other => {
                    return Err(format!(
                        "unknown argument {other}: use --boards N --tasks N --runs N --warmup N --limit N --depth N --budget-ms N --write-latency"
                    )
                    .into());
                }
            }
        }
        if settings.boards == 0 || settings.tasks == 0 || settings.runs == 0 {
            return Err("--boards, --tasks and --runs must be at least 1".into());
        }
        Ok(settings)
    }
}

/// The number of agents that own tasks. Every eleventh task has no owner.
const OWNERS: usize = 10;
/// The member labels of the `area` group on each board.
const AREAS: [&str; 4] = ["web", "api", "db", "ops"];
/// The bench's "today" for the due shapes: a fixed date, so the
/// fixture's due dates and the `due:overdue` and `due:soon` shapes do not
/// change with the clock.
fn bench_today() -> BenchResult<board_core::DueDate> {
    Ok(board_core::DueDate::from_ymd(2026, 6, 1)?)
}

/// The due date of task `n`: none for every fourth task, else a day from 30
/// days before the bench's today to 30 days after it.
fn bench_due(n: usize) -> BenchResult<Option<board_core::DueDate>> {
    if n.is_multiple_of(4) {
        return Ok(None);
    }
    let offset = i64::try_from(n % 61)? - 30;
    Ok(Some(bench_today()?.add_days(offset)?))
}

/// The rare owner (`bench-rare`) owns every task whose number is a multiple
/// of this, for the selective-filter shapes. The rare label (`rare`) is on
/// each task whose number is one more than such a multiple.
const RARE_EVERY: usize = 997;
/// The busy waiter (`bench-agent-01`) waits on about this many tasks, spread
/// over all boards, for the waiting order.
const BUSY_WAITS: usize = 10_000;

fn agent_ctx(agent: &board_core::Agent, now: i64, digest: TokenDigest) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: agent.id,
                name: agent.name.clone(),
                presence: None,
            },
            token_digest: digest,
        },
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

/// The fixture: the boards, the agents with their token digests, the
/// agent that the selective filter names, the busy waiter and the rare
/// label of each board.
struct Fixture {
    boards: Vec<BoardWithStatuses>,
    agents: Vec<(board_core::Agent, TokenDigest)>,
    rare: AgentId,
    busy: AgentId,
    rare_labels: Vec<CatalogLabel>,
}

/// Builds the fixture: agents, boards with the default statuses and a label
/// group, then the tasks.
///
/// - Status: 20 % backlog, 15 % queued, 10 % in progress, 5 % in review,
///   5 % blocked, 45 % done.
/// - Priority: the five levels in turn.
/// - Owner: ten agents in turn, and no owner for every eleventh task. The
///   rare owner has every 997th task.
/// - Labels: every second task has one member of `area`, every seventh `bug`.
///   The rare label is on every 997th task (task 1, task 998 and so on).
/// - Waits: the busy waiter (`bench-agent-01`) waits on
///   [`BUSY_WAITS`] tasks at most: one task in each block of `step` tasks,
///   at a place that moves from block to block, so its waits spread over
///   every priority. The rare agent waits on every 997th task (task 2, task
///   999 and so on), a few on each board, and takes a task that both pick.
///   So the busy waiter has 9,987 waits at 10 × 3,000 and 9,990 at
///   10 × 10,000; the rare agent has 40 and 110. Each wait has its own
///   time.
async fn build(store: &Arc<dyn Store>, settings: Settings) -> BenchResult<Fixture> {
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut agents = Vec::new();
    for n in 0..=OWNERS {
        let digest = TokenDigest::new([u8::try_from(n)? + 1; 32]);
        let name = if n == OWNERS {
            "bench-rare".to_owned()
        } else {
            format!("bench-agent-{n:02}")
        };
        let agent = store
            .register_agent(
                &admin,
                NewAgent {
                    name: AgentName::parse(&name)?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                digest,
            )
            .await?
            .value;
        agents.push((agent, digest));
    }
    let rare = agents[OWNERS].0.id;
    let (creator, digest) = &agents[0];
    let mut boards = Vec::new();
    let mut rare_labels = Vec::new();
    for b in 0..settings.boards {
        let ctx = agent_ctx(creator, 2, *digest);
        let board = store
            .create_board(
                &ctx,
                NewBoard {
                    slug: BoardSlug::parse(&format!("bench-{b:02}"))?,
                    name: format!("bench {b}"),
                    description: String::new(),
                    icon: None,
                    color: None,
                    task_statuses: None,
                    project_statuses: None,
                    instructions: board_core::Instructions::empty(),
                },
            )
            .await?
            .value;
        for (agent, digest) in &agents[1..] {
            store
                .join_board(&agent_ctx(agent, 3, *digest), board.board.id)
                .await?;
        }
        let label = |name: &str, group| -> BenchResult<board_core::NewLabel> {
            Ok(board_core::NewLabel {
                name: LabelName::parse(name)?,
                color: None,
                description: None,
                group,
                applies_to: LabelAppliesTo::Any,
            })
        };
        let area = store
            .create_label(&ctx, board.board.id, label("area", None)?)
            .await?
            .value;
        for name in AREAS {
            store
                .create_label(&ctx, board.board.id, label(name, Some(area.id))?)
                .await?;
        }
        store
            .create_label(&ctx, board.board.id, label("bug", None)?)
            .await?;
        let rare = store
            .create_label(&ctx, board.board.id, label("rare", None)?)
            .await?
            .value;
        rare_labels.push(CatalogLabel {
            id: rare.id,
            name: "rare".to_owned(),
            group: None,
        });
        boards.push(board);
    }
    let started = Instant::now();
    let mut now = 10;
    let mut ids = Vec::with_capacity(settings.boards * settings.tasks);
    for board in &boards {
        for n in 0..settings.tasks {
            now += 1;
            let status = match n % 20 {
                0..=3 => 0,
                4..=6 => 1,
                7..=8 => 2,
                9 => 3,
                10 => 4,
                _ => 5,
            };
            let mut labels = Vec::new();
            if n % 2 == 0 {
                labels.push(LabelRef::parse(AREAS[(n / 2) % AREAS.len()])?);
            }
            if n % 7 == 0 {
                labels.push(LabelRef::parse("bug")?);
            }
            if n % RARE_EVERY == 1 {
                labels.push(LabelRef::parse("rare")?);
            }
            let owner = if n % RARE_EVERY == 0 {
                Some(rare)
            } else {
                (n % (OWNERS + 1) < OWNERS).then(|| agents[n % (OWNERS + 1)].0.id)
            };
            let input = NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: bench_due(n)?,
                creator_level: Some(board_core::CreatorLevel::None),
                pull_requests: Vec::new(),
                board: board.board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse(&format!("bench task {n}"))?,
                description: Description::empty(),
                status: Some(board.task_statuses[status % board.task_statuses.len()].id),
                position: Position::Bottom,
                owner,
                priority: Priority::ALL[n % Priority::ALL.len()],
                labels,
                links: Vec::new(),
                fields: std::collections::BTreeMap::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            };
            let id = store
                .create_item(&agent_ctx(creator, now, *digest), input, None)
                .await?
                .value
                .item
                .id;
            ids.push((n, id));
        }
    }
    let busy = agents[1].0.id;
    let step = (ids.len() / BUSY_WAITS).max(1);
    let (mut waits, mut busy_waits) = (0, 0);
    for (k, (n, id)) in ids.iter().enumerate() {
        let agent = if n % RARE_EVERY == 2 {
            rare
        } else if k % step == (k / step) % step && busy_waits < BUSY_WAITS {
            busy_waits += 1;
            busy
        } else {
            continue;
        };
        now += 1;
        store
            .set_waiting(
                &agent_ctx(creator, now, *digest),
                *id,
                board_core::SetWaiting {
                    agent,
                    question: board_core::WaitingQuestion::parse("bench wait")?,
                    questions: None,
                },
                board_core::input::Precondition::default(),
            )
            .await?;
        waits += 1;
    }
    println!(
        "fixture: {} boards x {} tasks, {waits} waits, built in {:.1} s",
        settings.boards,
        settings.tasks,
        started.elapsed().as_secs_f64()
    );
    Ok(Fixture {
        boards,
        agents,
        rare,
        busy,
        rare_labels,
    })
}

/// The nearest-rank percentile of sorted samples, in milliseconds.
fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let rank = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1].as_secs_f64() * 1_000.0
}

/// The store call that a shape measures.
enum Work {
    /// One page of `query_items`.
    Page {
        query: FilterQuery,
        page: PageRequest,
    },
    /// The first pages of a grouped `query_items`.
    Groups {
        request: GroupQuery,
        page: PageRequest,
    },
    /// The facet counts of one property.
    Facets {
        query: FilterQuery,
        property: Grouping,
    },
    /// One `stats` read.
    Stats(board_store::StatsQuery),
}

/// One measured shape: its name and its store call.
struct Shape {
    name: String,
    work: Work,
}

/// The groups, sub-groups and cards of a grouped page (a check that it is
/// not empty).
fn grouped_size(page: &GroupedPage) -> usize {
    page.groups
        .iter()
        .map(|group| {
            1 + group.items.len()
                + group
                    .sub_groups
                    .iter()
                    .map(|sub| 1 + sub.items.len())
                    .sum::<usize>()
        })
        .sum()
}

/// Runs one store call and gives its size: the cards of a page, the groups
/// and cards of a grouped page, or the values of the facet counts. A budget
/// stop is not an error: it returns `None`.
async fn run(store: &Arc<dyn Store>, shape: &Shape) -> BenchResult<Option<usize>> {
    let size = match &shape.work {
        Work::Page { query, page } => store
            .query_items(query.clone(), page.clone())
            .await
            .map(|page| page.items.len()),
        Work::Groups { request, page } => store
            .query_groups(request.clone(), page.clone())
            .await
            .map(|page| grouped_size(&page)),
        Work::Facets { query, property } => store
            .facet_counts(query.clone(), property.clone())
            .await
            .map(|counts| counts.values.len()),
        Work::Stats(query) => store
            .stats(query.clone())
            .await
            .map(|stats| stats.days.len()),
    };
    match size {
        Ok(size) => Ok(Some(size)),
        Err(StoreError::QueryBudget(_) | StoreError::QueryBusy(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// The agent pages of the concurrent shape: keyed orders across all boards.
const AGENT_ORDERS: [QueryOrder; 4] = [
    QueryOrder::Updated(Direction::Desc),
    QueryOrder::Created(Direction::Desc),
    QueryOrder::Priority(Direction::Desc),
    QueryOrder::Title(Direction::Asc),
];

/// How a page of the concurrent shape ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Page,
    /// `query_budget`: the budget stopped the page during its work.
    Budget,
    /// `query_busy`: the page waited for a permit until its deadline.
    Busy,
}

/// The samples of one kind of page in the concurrent shape.
#[derive(Default)]
struct Samples {
    times: Vec<Duration>,
    budget: usize,
    busy: usize,
}

impl Samples {
    fn add(&mut self, time: Duration, outcome: Outcome) {
        self.times.push(time);
        match outcome {
            Outcome::Page => {}
            Outcome::Budget => self.budget += 1,
            Outcome::Busy => self.busy += 1,
        }
    }

    fn print(&mut self, name: &str) {
        if self.times.is_empty() {
            return;
        }
        self.times.sort_unstable();
        let count = self.times.len();
        let rate = |stops: usize| stops as f64 * 100.0 / count as f64;
        println!(
            "{name:<34} {count:>6} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>6} {:>6} {:>8.2} {:>8.2}",
            percentile(&self.times, 0.50),
            percentile(&self.times, 0.95),
            percentile(&self.times, 0.99),
            percentile(&self.times, 1.0),
            self.budget,
            self.busy,
            rate(self.budget),
            rate(self.busy),
        );
    }
}

/// Runs one page of the concurrent shape and times it from the start of the
/// round.
async fn timed(
    page: impl std::future::Future<Output = Result<board_core::Page<board_core::ItemCard>, StoreError>>,
) -> BenchResult<(Duration, Outcome)> {
    let started = Instant::now();
    let outcome = match page.await {
        Ok(_) => Outcome::Page,
        Err(StoreError::QueryBudget(_)) => Outcome::Budget,
        Err(StoreError::QueryBusy(_)) => Outcome::Busy,
        Err(error) => return Err(error.into()),
    };
    Ok((started.elapsed(), outcome))
}

/// The concurrent shape: each round sends the six unified first pages and
/// the agent pages at the same time, and waits for all of them. It runs
/// `--warmup` rounds without a measurement, then `--runs` rounds with one.
async fn concurrent(store: &Arc<dyn Store>, settings: Settings, now: Timestamp) -> BenchResult {
    let first = PageRequest {
        limit: settings.limit,
        after: None,
    };
    let (mut unified, mut agents) = (Samples::default(), Samples::default());
    for round in 0..settings.warmup + settings.runs {
        let mut pages = tokio::task::JoinSet::new();
        for category in [
            board_core::StatusCategory::Backlog,
            board_core::StatusCategory::Queued,
            board_core::StatusCategory::Active,
            board_core::StatusCategory::Review,
            board_core::StatusCategory::Blocked,
            board_core::StatusCategory::Done,
        ] {
            let (store, page) = (Arc::clone(store), first.clone());
            pages.spawn(async move {
                let query = UnifiedColumnQuery {
                    category,
                    boards: Vec::new(),
                };
                (true, timed(store.unified_column(query, page)).await)
            });
        }
        for order in AGENT_ORDERS {
            let (store, page) = (Arc::clone(store), first.clone());
            pages.spawn(async move {
                let query = FilterQuery {
                    boards: Vec::new(),
                    kind: ItemKind::Task,
                    filter: ResolvedFilter::default(),
                    order,
                    now,
                };
                (false, timed(store.query_items(query, page)).await)
            });
        }
        while let Some(joined) = pages.join_next().await {
            let (is_unified, result) = joined?;
            let (time, outcome) = result?;
            if round < settings.warmup {
                continue;
            }
            if is_unified {
                unified.add(time, outcome);
            } else {
                agents.add(time, outcome);
            }
        }
    }
    println!();
    println!(
        "concurrent: 6 unified first pages and {} agent pages at one time, {} rounds",
        AGENT_ORDERS.len(),
        settings.runs
    );
    println!(
        "{:<34} {:>6} {:>8} {:>8} {:>8} {:>8} {:>6} {:>6} {:>8} {:>8}",
        "pages",
        "count",
        "p50 ms",
        "p95 ms",
        "p99 ms",
        "max ms",
        "budget",
        "busy",
        "budget %",
        "busy %"
    );
    unified.print("unified first page, all boards");
    agents.print("agent keyed page, all boards");
    let mut all = Samples {
        times: [unified.times, agents.times].concat(),
        budget: unified.budget + agents.budget,
        busy: unified.busy + agents.busy,
    };
    all.print("all pages");
    Ok(())
}

async fn measure(store: &Arc<dyn Store>, settings: Settings, shape: &Shape) -> BenchResult {
    let mut size = 0;
    for _ in 0..settings.warmup {
        size = run(store, shape).await?.unwrap_or(0);
    }
    let mut samples = Vec::with_capacity(settings.runs);
    let mut stops = 0;
    for _ in 0..settings.runs {
        let started = Instant::now();
        match run(store, shape).await? {
            Some(cards) => size = cards,
            None => stops += 1,
        }
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    println!(
        "{:<52} {:>5} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {stops:>5} {size:>5}",
        shape.name,
        settings.runs,
        percentile(&samples, 0.50),
        percentile(&samples, 0.95),
        percentile(&samples, 0.99),
        percentile(&samples, 1.0),
    );
    Ok(())
}

/// Where the walk to a later page ends.
enum Walk {
    /// The token after `depth` pages.
    Token(PageToken),
    /// The walk ends before `depth` pages.
    Ended,
    /// The time budget stopped a page of the walk.
    Stopped,
}

/// Walks `depth` pages of `query`. A budget stop is not an error: the shape
/// counts as stopped.
async fn token_after(
    store: &Arc<dyn Store>,
    query: &FilterQuery,
    limit: u32,
    depth: usize,
) -> BenchResult<Walk> {
    let mut after = None;
    for _ in 0..depth {
        let page = match store
            .query_items(query.clone(), PageRequest { limit, after })
            .await
        {
            Ok(page) => page,
            Err(StoreError::QueryBudget(_) | StoreError::QueryBusy(_)) => {
                return Ok(Walk::Stopped);
            }
            Err(error) => return Err(error.into()),
        };
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(Walk::Ended),
        }
    }
    Ok(after.map_or(Walk::Ended, Walk::Token))
}

/// The names of the six `0031` indexes.
const INDEXES_0031: [&str; 6] = [
    "items_kind_title",
    "items_board_kind_title",
    "items_kind_status_changed",
    "items_board_kind_status_changed",
    "items_kind_completed",
    "items_board_kind_completed",
];

/// Drops the `0031` indexes, or creates them again with the migration's own
/// SQL, when they are not already so. The store keeps running: SQLite
/// prepares its statements again after the schema change.
fn set_0031(path: &std::path::Path, present: bool) -> BenchResult {
    let connection = rusqlite::Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(60))?;
    let count = |connection: &rusqlite::Connection| -> BenchResult<i64> {
        Ok(connection.query_row(
            &format!(
                "SELECT count(*) FROM sqlite_schema WHERE type='index' AND name IN ({})",
                INDEXES_0031.map(|name| format!("'{name}'")).join(",")
            ),
            [],
            |row| row.get(0),
        )?)
    };
    let want = if present { 6 } else { 0 };
    match (count(&connection)?, present) {
        (found, _) if found == want => {}
        (0, true) => {
            connection.execute_batch(include_str!("../migrations/0031_query_items_orders.sql"))?;
        }
        (6, false) => {
            for index in INDEXES_0031 {
                connection.execute_batch(&format!("DROP INDEX {index}"))?;
            }
        }
        (found, _) => return Err(format!("found {found} of the 6 0031 indexes").into()),
    }
    let found = count(&connection)?;
    if found != want {
        return Err(format!("expected {want} of the 0031 indexes, found {found}").into());
    }
    Ok(())
}

/// Prints one row of write latency.
fn print_writes(name: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    println!(
        "{name:<52} {:>5} {:>8.2} {:>8.2} {:>8.2} {:>8.2}",
        samples.len(),
        percentile(&samples, 0.50),
        percentile(&samples, 0.95),
        percentile(&samples, 0.99),
        percentile(&samples, 1.0),
    );
}

/// Times a build of the `0040` index on the fixture: it
/// drops the index, then runs the migration's own SQL again. The live
/// install's pre-flight measures it on a copy of the live store.
fn index_build(path: &std::path::Path) -> BenchResult {
    let connection = rusqlite::Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(60))?;
    let items: i64 = connection.query_row("SELECT count(*) FROM items", [], |row| row.get(0))?;
    connection.execute_batch("DROP INDEX items_status_priority_owner_rank")?;
    let started = Instant::now();
    connection.execute_batch(include_str!(
        "../migrations/0040_query_owner_rank_index.sql"
    ))?;
    println!(
        "index build: 0040 items_status_priority_owner_rank over {items} items in {:.1} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

/// The write-latency mode: `--runs` creates, then a move and a claim of each
/// new task, after `--warmup` writes of each kind without a measurement. It
/// runs three rounds on one fixture: with the `0031` indexes, without them,
/// and with them again (so a drift in time shows).
async fn write_latency(
    store: &Arc<dyn Store>,
    path: &std::path::Path,
    settings: Settings,
    fixture: &Fixture,
) -> BenchResult {
    use board_core::input::{ClaimItem, MoveTo, Precondition};
    println!(
        "machine: {} {}, {} threads; {} warm-up writes of each kind",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        settings.warmup,
    );
    println!(
        "{:<52} {:>5} {:>8} {:>8} {:>8} {:>8}",
        "write", "runs", "p50 ms", "p95 ms", "p99 ms", "max ms"
    );
    index_build(path)?;
    let (creator, digest) = &fixture.agents[0];
    let mut now = 1_000_000_000_i64;
    for (round, present) in [
        ("with 0031", true),
        ("without 0031", false),
        ("with 0031 again", true),
    ] {
        set_0031(path, present)?;
        let total = settings.warmup + settings.runs;
        let (mut creates, mut moves, mut claims) = (Vec::new(), Vec::new(), Vec::new());
        let mut created = Vec::with_capacity(total);
        for n in 0..total {
            now += 1;
            let board = &fixture.boards[n % fixture.boards.len()];
            let input = NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(board_core::CreatorLevel::None),
                pull_requests: Vec::new(),
                board: board.board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse(&format!("write task {round} {n}"))?,
                description: Description::empty(),
                status: Some(board.task_statuses[0].id),
                position: Position::Bottom,
                owner: None,
                priority: Priority::ALL[n % Priority::ALL.len()],
                labels: Vec::new(),
                links: Vec::new(),
                fields: std::collections::BTreeMap::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            };
            let started = Instant::now();
            let card = store
                .create_item(&agent_ctx(creator, now, *digest), input, None)
                .await?
                .value
                .item;
            if n >= settings.warmup {
                creates.push(started.elapsed());
            }
            created.push((card.id, board));
        }
        for (n, (item, board)) in created.iter().enumerate() {
            now += 1;
            let to = MoveTo {
                status: board.task_statuses[1 % board.task_statuses.len()].id,
                position: Position::Bottom,
            };
            let started = Instant::now();
            store
                .move_item(
                    &agent_ctx(creator, now, *digest),
                    *item,
                    to,
                    None,
                    Precondition::default(),
                )
                .await?;
            if n >= settings.warmup {
                moves.push(started.elapsed());
            }
        }
        for (n, (item, _)) in created.iter().enumerate() {
            now += 1;
            let (owner, owner_digest) = &fixture.agents[1 + n % OWNERS];
            let claim = ClaimItem {
                owner: owner.id,
                to_status: None,
                message: None,
                steal: false,
                reopen: false,
            };
            let started = Instant::now();
            store
                .claim_item(
                    &agent_ctx(owner, now, *owner_digest),
                    *item,
                    claim,
                    Precondition::default(),
                )
                .await?;
            if n >= settings.warmup {
                claims.push(started.elapsed());
            }
        }
        print_writes(&format!("create, {round}"), creates);
        print_writes(&format!("move, {round}"), moves);
        print_writes(&format!("claim, {round}"), claims);
    }
    Ok(())
}

fn main() -> BenchResult {
    let settings = Settings::parse()?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("bench.db");
    let sqlite = SqliteStore::open(&path)?;
    board_store_sqlite::test_support::set_query_budget(
        &sqlite,
        Duration::from_millis(settings.budget_ms),
    );
    let store: Arc<dyn Store> = Arc::new(sqlite);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let fixture = build(&store, settings).await?;
        if settings.write_latency {
            return write_latency(&store, &path, settings, &fixture).await;
        }
        let mut catalog = Catalog::new(None, Timestamp(i64::MAX / 2));
        catalog.today = bench_today()?;
        for board in &fixture.boards {
            catalog.boards.push(CatalogBoard {
                id: board.board.id,
                slug: board.board.slug.to_string(),
            });
        }
        catalog
            .agents
            .insert("@bench-rare".to_owned(), fixture.rare);
        catalog
            .agents
            .insert("@bench-agent-00".to_owned(), fixture.agents[0].0.id);
        catalog
            .agents
            .insert("@bench-agent-01".to_owned(), fixture.busy);
        catalog
            .agents
            .insert("@bench-agent-02".to_owned(), fixture.agents[2].0.id);
        catalog.labels.clone_from(&fixture.rare_labels);
        let rare = board_core::filter::resolve(
            &board_core::filter::parse("owner:@bench-rare")?,
            &catalog,
        )?;
        let rare_label =
            board_core::filter::resolve(&board_core::filter::parse("label:rare")?, &catalog)?;
        let one: Vec<BoardId> = vec![fixture.boards[0].board.id];
        let query = |boards: &[BoardId], filter: &ResolvedFilter, order| FilterQuery {
            boards: boards.to_vec(),
            kind: ItemKind::Task,
            filter: filter.clone(),
            order,
            now: catalog.now,
        };
        let first = PageRequest {
            limit: settings.limit,
            after: None,
        };
        let none = ResolvedFilter::default();
        let orders = [
            QueryOrder::Unified,
            QueryOrder::Updated(Direction::Desc),
            QueryOrder::Created(Direction::Desc),
            QueryOrder::Priority(Direction::Desc),
            QueryOrder::Title(Direction::Asc),
            QueryOrder::StatusChanged(Direction::Desc),
            QueryOrder::Completed(Direction::Desc),
            QueryOrder::Due(Direction::Asc),
        ];
        let page = |query: FilterQuery, page: PageRequest| Work::Page { query, page };
        let mut shapes = vec![Shape {
            name: "rank, one board".into(),
            work: page(query(&one, &none, QueryOrder::Rank), first.clone()),
        }];
        for order in orders {
            for (scope, boards) in [("one board", one.as_slice()), ("all boards", &[])] {
                shapes.push(Shape {
                    name: format!("{order}, {scope}"),
                    work: page(query(boards, &none, order), first.clone()),
                });
            }
        }
        // A later page of each order, across all boards: the page seeks to
        // its token and reads no more than the first page.
        let mut stopped_walks = Vec::new();
        for order in std::iter::once(QueryOrder::Rank).chain(orders) {
            let boards: &[BoardId] = if order == QueryOrder::Rank { &one } else { &[] };
            let scoped = query(boards, &none, order);
            let name = format!(
                "{order}, {}, page {}",
                if boards.is_empty() {
                    "all boards"
                } else {
                    "one board"
                },
                settings.depth + 1
            );
            match token_after(&store, &scoped, settings.limit, settings.depth).await? {
                Walk::Token(after) => shapes.push(Shape {
                    name,
                    work: page(
                        scoped,
                        PageRequest {
                            limit: settings.limit,
                            after: Some(after),
                        },
                    ),
                }),
                Walk::Stopped => stopped_walks.push(name),
                Walk::Ended => {}
            }
        }
        // A selective filter: very few cards match. The store reads them
        // through an index (the small set).
        for (text, filter) in [("owner:@bench-rare", &rare), ("label:rare", &rare_label)] {
            for order in [
                QueryOrder::Updated(Direction::Desc),
                QueryOrder::Title(Direction::Asc),
                QueryOrder::Unified,
            ] {
                shapes.push(Shape {
                    name: format!("{text}, {order}, all boards"),
                    work: page(query(&[], filter, order), first.clone()),
                });
            }
        }
        // The waiting order: the busy waiter's waits (the first page and a
        // later page; above the small-set cap a page for one agent seeks in
        // `items_waiting_since`), the rare agent's few waits (the small set),
        // a priority condition with one agent, and the shapes that read
        // `items_waiting_on` and sort: several agents and an OR group of three
        // agents (the widest shape; `bench-agent-02` has no waits).
        for text in [
            "waiting:@bench-agent-01",
            "waiting:@bench-rare",
            "waiting:@bench-agent-01,@bench-rare",
            "waiting:@bench-agent-01 priority>=high",
            "(waiting:@bench-agent-01 OR waiting:@bench-rare OR waiting:@bench-agent-02)",
        ] {
            let filter = board_core::filter::resolve(&board_core::filter::parse(text)?, &catalog)?;
            let waiting = query(&[], &filter, QueryOrder::Waiting(Direction::Desc));
            shapes.push(Shape {
                name: format!("{text}, waiting_desc, all boards"),
                work: page(waiting.clone(), first.clone()),
            });
            let name = format!("{text}, waiting_desc, page {}", settings.depth + 1);
            match token_after(&store, &waiting, settings.limit, settings.depth).await? {
                Walk::Token(after) => shapes.push(Shape {
                    name,
                    work: page(
                        waiting,
                        PageRequest {
                            limit: settings.limit,
                            after: Some(after),
                        },
                    ),
                }),
                Walk::Stopped => stopped_walks.push(name),
                Walk::Ended => {}
            }
        }
        // The due filters against the bench's today: overdue (before
        // today and not done) and due soon (today to 7 days after it).
        for (text, order) in [
            ("due:overdue", QueryOrder::Unified),
            ("due:soon", QueryOrder::Due(Direction::Asc)),
        ] {
            let filter = board_core::filter::resolve(&board_core::filter::parse(text)?, &catalog)?;
            shapes.push(Shape {
                name: format!("{text}, {order}, all boards"),
                work: page(query(&[], &filter, order), first.clone()),
            });
        }
        // Grouped first pages (`limit` cards in each group) and facet counts.
        let high =
            board_core::filter::resolve(&board_core::filter::parse("priority>=high")?, &catalog)?;
        let mine_high = board_core::filter::resolve(
            &board_core::filter::parse("owner:@bench-agent-00 priority>=high")?,
            &catalog,
        )?;
        let groups = |query: FilterQuery, group_by: Grouping| Work::Groups {
            request: GroupQuery {
                query,
                group_by,
                sub_group_by: None,
            },
            page: first.clone(),
        };
        shapes.extend([
            Shape {
                name: "group status, one board, rank".into(),
                work: groups(query(&one, &none, QueryOrder::Rank), Grouping::Status),
            },
            Shape {
                name: "group status_category, all boards, unified".into(),
                work: groups(
                    query(&[], &none, QueryOrder::Unified),
                    Grouping::StatusCategory,
                ),
            },
            Shape {
                name: "group owner, all boards, priority>=high, unified".into(),
                work: groups(query(&[], &high, QueryOrder::Unified), Grouping::Owner),
            },
            // The two parts of the grouped owner shape: one
            // group's first page (an owner with a tenth of the tasks), and the
            // count by owner.
            Shape {
                name: "owner:@bench-agent-00 priority>=high, unified".into(),
                work: page(query(&[], &mine_high, QueryOrder::Unified), first.clone()),
            },
            Shape {
                name: "facet_counts owner, all boards, priority>=high".into(),
                work: Work::Facets {
                    query: query(&[], &high, QueryOrder::Unified),
                    property: Grouping::Owner,
                },
            },
            Shape {
                name: "facet_counts status, all boards, priority>=high".into(),
                work: Work::Facets {
                    query: query(&[], &high, QueryOrder::Unified),
                    property: Grouping::Status,
                },
            },
            // Every fixture event is on the first day, so the walk reads
            // the event cap (or all events, when there are fewer).
            Shape {
                name: "stats all boards, 180 days".into(),
                work: Work::Stats(board_store::StatsQuery {
                    boards: None,
                    projects: Vec::new(),
                    owners: Vec::new(),
                    kind: ItemKind::Task,
                    from: board_core::DueDate::from_days(0)?,
                    days: board_core::limits::STATS_MAX_DAYS,
                    tz_offset_min: 0,
                    max_events: board_core::limits::STATS_MAX_EVENTS,
                    member: None,
                }),
            },
        ]);
        println!(
            "machine: {} {}, {} threads; limit {}; {} warm-up runs; budget {} ms",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
            settings.limit,
            settings.warmup,
            settings.budget_ms,
        );
        println!(
            "{:<52} {:>5} {:>8} {:>8} {:>8} {:>8} {:>5} {:>5}",
            "shape", "runs", "p50 ms", "p95 ms", "p99 ms", "max ms", "stops", "size"
        );
        for shape in &shapes {
            measure(&store, settings, shape).await?;
        }
        // The budget stopped a page of the walk to the token: no samples.
        for name in stopped_walks {
            println!(
                "{name:<52} {:>5} {:>8} {:>8} {:>8} {:>8} {:>5} {:>5}",
                0, "-", "-", "-", "-", "walk", "-"
            );
        }
        concurrent(&store, settings, catalog.now).await
    })?;
    Ok(())
}
