//! `PgStore` on a disposable workspace: the backend-neutral conformance
//! cases that this backend implements so far, slug conflicts from the slug
//! guard, idempotent replay, workspace isolation and the event order of two
//! handles that write at the same time.

use std::{error::Error, future::Future, sync::Arc};

use board_core::{
    ActorRef, AgentKind, AgentName, BoardRef, BoardSlug, ConflictReason, Fingerprint,
    IdempotencyKey, NewAgent, PageRequest, Seq, Timestamp, TokenDigest,
    input::{BoardPatch, NewBoard},
};
use board_store::{EventFilter, Idempotency, Store, StoreError, WriteCtx, conformance};
use board_store_postgres::{PgStore, RuntimeOpenError, migrate};
use postgres::NoTls;

use crate::{fixture::Workspace, harness::TestResult};

/// A migrated workspace and a store on it, opened as the runtime role.
fn workspace() -> Result<(Workspace, PgStore), Box<dyn Error>> {
    let workspace = Workspace::new()?;
    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    workspace.grant_store_access()?;
    let store = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
    Ok((workspace, store))
}

/// Runs `case` on a Tokio runtime. The sync clients connect and close on
/// this thread, outside the runtime.
fn run<F: Future<Output = TestResult>>(case: F) -> TestResult {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(case)
}

fn conformance_case<F, Fut>(case: F) -> TestResult
where
    F: FnOnce(Arc<dyn Store>) -> Fut,
    Fut: Future<Output = Result<(), StoreError>>,
{
    let (_workspace, store) = workspace()?;
    run(async move { Ok(case(Arc::new(store)).await?) })
}

#[test]
fn board_status_contract() -> TestResult {
    conformance_case(conformance::board_status_contract)
}

#[test]
fn estimate_scale_contract() -> TestResult {
    conformance_case(conformance::estimate_scale_contract)
}

#[test]
fn list_boards_member_filter_contract() -> TestResult {
    conformance_case(conformance::list_boards_member_filter_contract)
}

fn admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
    }
}

/// Registers `name` and returns its write context.
async fn agent(store: &dyn Store, name: &str) -> Result<WriteCtx, Box<dyn Error>> {
    let digest = TokenDigest::new([name.len().try_into()?; 32]);
    let new = NewAgent {
        name: AgentName::parse(name)?,
        parent: None,
        ttl_secs: None,
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    };
    let agent = store.register_agent(&admin(1), new, digest).await?.value;
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent: (&agent).into(),
            token_digest: digest,
        },
        now: Timestamp(2),
        idempotency: None,
        surface: None,
    })
}

fn board(slug: &str) -> Result<NewBoard, StoreError> {
    Ok(NewBoard {
        slug: BoardSlug::parse(slug)?,
        name: slug.into(),
        description: String::new(),
        instructions: board_core::Instructions::empty(),
        task_statuses: None,
        project_statuses: None,
    })
}

#[test]
fn slug_guard_conflicts_and_idempotent_replay() -> TestResult {
    let (_workspace, store) = workspace()?;
    run(async move {
        let ctx = agent(&store, "slug-owner").await?;
        let first = store.create_board(&ctx, board("alpha")?).await?.value;
        let rename = BoardPatch {
            slug: Some(BoardSlug::parse("beta")?),
            ..BoardPatch::default()
        };
        store.update_board(&ctx, first.board.id, rename).await?;
        // `alpha` is now an alias of the first board: the slug guard refuses
        // it as another board's slug.
        let reserved = store.create_board(&ctx, board("alpha")?).await;
        assert!(
            matches!(&reserved, Err(StoreError::Conflict(ConflictReason::SlugReserved { board })) if *board == first.board.id),
            "{reserved:?}"
        );
        let taken = store.create_board(&ctx, board("beta")?).await;
        assert!(
            matches!(taken, Err(StoreError::Conflict(ConflictReason::SlugTaken))),
            "{taken:?}"
        );
        let slug = BoardRef::Slug(BoardSlug::parse("alpha")?);
        assert_eq!(store.resolve_board(&slug).await?, first.board.id);

        let mut keyed = ctx.clone();
        keyed.idempotency = Some(Idempotency {
            key: IdempotencyKey::parse("create-gamma")?,
            method: "board.create".into(),
            fingerprint: Fingerprint::from_bytes([7; 32]),
        });
        let created = store.create_board(&keyed, board("gamma")?).await?;
        let replayed = store.create_board(&keyed, board("gamma")?).await?;
        assert!(!created.replayed && replayed.replayed);
        assert_eq!(replayed.events, Vec::new());
        assert_eq!(replayed.value, created.value);
        assert_eq!(replayed.cursor, created.cursor);
        if let Some(idempotency) = &mut keyed.idempotency {
            idempotency.fingerprint = Fingerprint::from_bytes([8; 32]);
        }
        let reused = store.create_board(&keyed, board("gamma")?).await;
        assert!(
            matches!(
                reused,
                Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
            ),
            "{reused:?}"
        );
        let missing = store.delete_board(&ctx, first.board.id).await;
        assert!(
            matches!(&missing, Err(StoreError::Internal(text)) if text.contains("not yet implemented")),
            "{missing:?}"
        );
        Ok(())
    })
}

#[test]
fn workspaces_are_isolated() -> TestResult {
    let (first_workspace, first) = workspace()?;
    let (second_workspace, second) = workspace()?;
    let first_id = first.store_id();
    let mismatch = PgStore::open(
        &second_workspace.runtime_config(),
        NoTls,
        &second_workspace.schema,
        Some(first_id),
    );
    assert!(matches!(mismatch, Err(RuntimeOpenError::StoreIdMismatch)));
    // The second runtime role cannot use the first workspace at all.
    let other = PgStore::open(
        &second_workspace.runtime_config(),
        NoTls,
        &first_workspace.schema,
        None,
    );
    assert!(matches!(other, Err(RuntimeOpenError::PermissionDenied)));
    run(async move {
        let ctx = agent(&first, "isolated").await?;
        let created = store_board(&first, &ctx, "shared-slug").await?;
        let slug = BoardRef::Slug(BoardSlug::parse("shared-slug")?);
        assert_eq!(first.resolve_board(&slug).await?, created);
        assert!(matches!(
            second.resolve_board(&slug).await,
            Err(StoreError::NotFound { .. })
        ));
        assert_eq!(
            second.list_agents(PageRequest::first()).await?.items,
            Vec::new()
        );
        assert_eq!(second.head().await?.seq, Seq::ZERO);
        Ok(())
    })
}

async fn store_board(
    store: &dyn Store,
    ctx: &WriteCtx,
    slug: &str,
) -> Result<board_core::BoardId, Box<dyn Error>> {
    Ok(store.create_board(ctx, board(slug)?).await?.value.board.id)
}

/// Two handles on one workspace stand for two processes. Their writes
/// interleave, and the log still has one event per number, in commit order.
#[test]
fn two_writers_keep_one_event_order() -> TestResult {
    let (workspace, first) = workspace()?;
    let second = PgStore::open(&workspace.runtime_config(), NoTls, &workspace.schema, None)?;
    run(async move {
        let first: Arc<dyn Store> = Arc::new(first);
        let second: Arc<dyn Store> = Arc::new(second);
        let ctx = agent(first.as_ref(), "writer").await?;
        let mut tasks = Vec::new();
        for n in 0..16 {
            let store = Arc::clone(if n % 2 == 0 { &first } else { &second });
            let ctx = ctx.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .create_board(&ctx, board(&format!("race-{n}"))?)
                    .await?;
                Ok::<_, Box<dyn Error + Send + Sync>>(())
            }));
        }
        for task in tasks {
            task.await?.map_err(|e| e.to_string())?;
        }
        let start = board_core::Cursor::start(first.store_id());
        let events = first
            .events_after(&start, &EventFilter::default(), 500)
            .await?;
        let seqs: Vec<u64> = events.iter().map(|event| event.seq.0).collect();
        assert_eq!(seqs, (1..=u64::try_from(seqs.len())?).collect::<Vec<_>>());
        assert_eq!(
            Some(second.head().await?.seq),
            events.last().map(|event| event.seq)
        );
        Ok(())
    })
}
