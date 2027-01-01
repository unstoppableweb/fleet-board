//! Foreground entrypoint for the fleet-board daemon.

use std::{
    net::SocketAddr, os::unix::fs::PermissionsExt, path::PathBuf, process::ExitCode, sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use board_blob::BlobLock;
use board_core::{Timestamp, WikiLimits, limits};
use board_daemon::{
    AttachmentLimits, Board, DaemonMeta,
    run::{RunDir, RunError},
    startup_handoff::{StartupHandoff, StartupSignal},
};
use board_http::Listeners;
use board_protocol::{DaemonInfo, PROTOCOL_MAX, PROTOCOL_MIN, ProtocolRange, feature};
use board_store::Store;
use board_store_postgres::PgStore;
use board_store_sqlite::SqliteStore;
use clap::Parser;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::{FilterExt as _, filter_fn};
use tracing_subscriber::layer::SubscriberExt as _;

mod blob;
mod database;
mod liveness;
mod log_queue;
mod startup;

/// How long an exit waits for queued log lines to reach stderr.
const LOG_FLUSH_WAIT: Duration = Duration::from_secs(1);

/// How long a forced exit waits for its watchdog thread to end the
/// process, whatever the main thread does.
const EXIT_WATCHDOG: Duration = Duration::from_secs(2);

/// Who ends the start: the startup signal watcher or `run_owned`, and the
/// signal the watcher kept.
static STARTUP: StartupHandoff = StartupHandoff::new();

/// The fleet-board daemon. Always runs in the foreground.
#[derive(Debug, Parser)]
#[command(name = "boardd", version, about)]
#[command(
    after_help = "Database credentials are read only from BOARD_DATABASE_URL or \
    BOARD_DATABASE_URL_FILE (daemon) and BOARD_DATABASE_OWNER_URL or \
    BOARD_DATABASE_OWNER_URL_FILE (`boardd migrate`). They are never accepted as arguments. \
    Attachment storage takes no credential: `--blob-store gcs` signs requests with the GCP \
    metadata server, and `--gcs-auth none` is for a loopback emulator only."
)]
struct Cli {
    /// Data root (defaults to ~/.fleet-board). With `--store
    /// postgres` it keeps the run directory, the socket and the
    /// logs.
    #[arg(long, hide_env_values = true, env = "BOARD_HOME")]
    home: Option<PathBuf>,
    /// The store backend. `postgres` is for internal use only and needs
    /// --database-schema and a runtime URL (docs/postgres.md).
    #[arg(
        long,
        env = "BOARD_STORE",
        hide_env_values = true,
        value_enum,
        default_value = "sqlite",
        value_name = "BACKEND"
    )]
    store: database::StoreArg,
    #[command(flatten)]
    database: database::DatabaseArgs,
    /// Pin the `store_id` that the workspace schema must have (`--store
    /// postgres` only).
    #[arg(
        long = "database-store-id",
        env = "BOARD_DATABASE_STORE_ID",
        hide_env_values = true,
        value_name = "ID",
        value_parser = clap::value_parser!(std::ffi::OsString)
    )]
    database_store_id: Option<std::ffi::OsString>,
    /// Where attachment bytes live. `local` (the default) keeps files under
    /// the data root. `gcs` keeps one workspace in a Google Cloud Storage
    /// bucket and needs --gcs-bucket and --gcs-workspace. It is for internal
    /// use only.
    #[arg(
        long = "blob-store",
        env = "BOARD_BLOB_STORE",
        hide_env_values = true,
        value_enum,
        default_value = "local",
        value_name = "BACKEND"
    )]
    blob_store: blob::BlobStoreArg,
    #[command(flatten)]
    blob: blob::BlobArgs,
    /// Loopback HTTP address; port zero selects an available port.
    #[arg(
        long,
        hide_env_values = true,
        env = "BOARD_HTTP_ADDR",
        default_value = "127.0.0.1:4740"
    )]
    http_addr: SocketAddr,
    /// Active agent presence window (1m–24h).
    #[arg(long, hide_env_values = true, env = "BOARD_PRESENCE_WINDOW", default_value = "5m", value_parser = parse_presence_window)]
    presence_window: std::time::Duration,
    /// Serve MCP over Streamable HTTP at `/mcp` on both listeners; every
    /// request needs an agent token (default: off; ADR 0002).
    #[arg(
        long,
        env = "BOARD_MCP_HTTP",
        hide_env_values = true,
        action = clap::ArgAction::SetTrue,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    mcp_http: bool,
    /// Serve experimental MCP Events (`events/list`, `events/poll`) to
    /// `board mcp` and `/mcp` clients (default: off; ADR 0002, M2).
    #[arg(
        long,
        env = "BOARD_MCP_EVENTS",
        hide_env_values = true,
        action = clap::ArgAction::SetTrue,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    mcp_events: bool,
    /// Allow non-loopback webhook targets over HTTPS (default: loopback only).
    #[arg(
        long,
        hide_env_values = true,
        env = "BOARD_ALLOW_REMOTE_HTTPS",
        default_value_t = false
    )]
    allow_remote_https: bool,
    /// Maximum bytes in one file attachment.
    #[arg(
        long,
        env = "BOARD_ATTACHMENT_MAX_BYTES",
        hide_env_values = true,
        value_parser = parse_byte_count,
        default_value_t = limits::ATTACHMENT_MAX_BYTES_DEFAULT
    )]
    attachment_max_bytes: u64,
    /// Maximum attachment bytes per board.
    #[arg(
        long,
        env = "BOARD_ATTACHMENT_QUOTA_BYTES",
        hide_env_values = true,
        value_parser = parse_byte_count,
        default_value_t = limits::ATTACHMENT_QUOTA_BYTES_DEFAULT
    )]
    attachment_quota_bytes: u64,
    /// Maximum attachment bytes across all boards.
    #[arg(
        long,
        env = "BOARD_ATTACHMENT_TOTAL_BYTES",
        hide_env_values = true,
        value_parser = parse_byte_count,
        default_value_t = limits::ATTACHMENT_TOTAL_BYTES_DEFAULT
    )]
    attachment_total_bytes: u64,
    /// Maximum UTF-8 Markdown bytes per wiki page or write request.
    #[arg(long, hide_env_values = true, env = "BOARD_WIKI_MAX_PAGE_BYTES", value_parser = parse_byte_count, default_value_t = limits::DEFAULT_WIKI_PAGE_BYTES)]
    wiki_max_page_bytes: u64,
    /// Maximum prior revisions per wiki page, excluding the current version.
    #[arg(long, hide_env_values = true, env = "BOARD_WIKI_MAX_PRIOR_REVISIONS", default_value_t = limits::DEFAULT_WIKI_PRIOR_REVISIONS)]
    wiki_max_prior_revisions: u32,
    /// Maximum Markdown bytes in current pages and prior revisions per vault.
    #[arg(long, hide_env_values = true, env = "BOARD_WIKI_MAX_VAULT_BYTES", value_parser = parse_byte_count, default_value_t = limits::DEFAULT_WIKI_VAULT_BYTES)]
    wiki_max_vault_bytes: u64,
    /// Maximum pages in one wiki import when import is available.
    #[arg(long, hide_env_values = true, env = "BOARD_WIKI_MAX_IMPORT_PAGES", default_value_t = limits::DEFAULT_WIKI_IMPORT_PAGES)]
    wiki_max_import_pages: u32,
    /// Fleet executable for fleet delivery (defaults to resolving `fleet` on PATH).
    #[arg(long, hide_env_values = true, env = "BOARD_FLEET_BIN")]
    fleet_bin: Option<PathBuf>,
    /// Tracing filter, using `RUST_LOG` syntax.
    #[arg(long, default_value = "info")]
    log: String,
    /// Shut down cleanly once this process has exited. Test harnesses pass
    /// their own pid, so a killed test run can't leave its daemon behind.
    #[arg(
        long,
        hide_env_values = true,
        env = "BOARD_EXIT_WITH_PID",
        value_name = "PID",
        hide = true
    )]
    exit_with_pid: Option<std::num::NonZeroU32>,
    #[command(subcommand)]
    command: Option<Command>,
}

/// One-shot operator commands: each runs and exits, and never starts the
/// daemon or the delivery worker.
#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Counts the agent tokens in the stored text of a database COPY and
    /// prints numbers only (never text, an id or a token). Opens the copy
    /// read-only and refuses a path inside the data root.
    RedactTokens {
        /// The database copy to count.
        #[arg(long, value_name = "DB")]
        count: PathBuf,
    },
    /// Brings a PostgreSQL workspace schema to the current version (creates
    /// it on the first run) and prints its store id. Uses the owner role.
    /// Starts no daemon. Takes the workspace lock: exits 3 while a
    /// boardd serves the schema. Stop boardd first.
    #[command(after_help = "The owner database URL is read only from \
        BOARD_DATABASE_OWNER_URL or BOARD_DATABASE_OWNER_URL_FILE (a file \
        with no group or other permission bit). The URL is not an \
        argument.")]
    Migrate(database::MigrateArgs),
    /// Update-script use only: finishes pending SQLite compaction while boardd
    /// is stopped (60 s budget). No agent runs this by hand on a live store.
    Compact,
}

/// Names of the `FLEET_*` and `CLAUDE_*` variables that a re-executed boardd
/// was started with (names only, never values).
const SCRUBBED_ENV_MARKER: &str = "BOARDD_SCRUBBED_ENV";

fn main() -> ExitCode {
    // Before the restart below reads the environment, which can hold a
    // database URL. `backend` and `migrate` set the flag again.
    #[cfg(target_os = "linux")]
    if names_postgres()
        && let Err(error) = database::set_not_dumpable()
    {
        report(&format!("boardd: {error}"));
        return ExitCode::from(error.code);
    }
    // Before the runtime (or any other thread) starts: boardd must never hold
    // a fleet session credential, whoever starts it.
    if let Some(code) = restart_without_session_env() {
        return code;
    }
    serve()
}

/// Whether the arguments or `BOARD_STORE` name PostgreSQL, the command is
/// `migrate`, or a database URL variable is set. A wrong yes only makes this
/// process non-dumpable.
#[cfg(target_os = "linux")]
fn names_postgres() -> bool {
    std::env::args_os()
        .any(|arg| arg == "postgres" || arg == "--store=postgres" || arg == "migrate")
        || std::env::var_os("BOARD_STORE").is_some_and(|value| value == "postgres")
        || std::env::var_os("BOARD_DATABASE_URL").is_some()
        || std::env::var_os("BOARD_DATABASE_OWNER_URL").is_some()
}

/// Starts the runtime without client credentials. Only fleet and Claude
/// names go in [`SCRUBBED_ENV_MARKER`].
fn restart_without_session_env() -> Option<ExitCode> {
    use std::os::unix::process::CommandExt;
    let names: Vec<std::ffi::OsString> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            let bytes = name.as_encoded_bytes();
            bytes.starts_with(b"FLEET_") || bytes.starts_with(b"CLAUDE_")
        })
        .collect();
    if names.is_empty() && std::env::var_os("BOARD_AGENT_TOKEN").is_none() {
        return None;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            report(&format!(
                "boardd: cannot find its own executable to remove session variables: {error}"
            ));
            return Some(ExitCode::FAILURE);
        }
    };
    let mut args = std::env::args_os();
    let mut command = std::process::Command::new(exe);
    if let Some(arg0) = args.next() {
        command.arg0(arg0);
    }
    command.args(args).env_remove("BOARD_AGENT_TOKEN");
    for name in &names {
        command.env_remove(name);
    }
    let listed = names
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(",");
    command.env(SCRUBBED_ENV_MARKER, listed);
    // `exec` returns only on failure.
    let error = command.exec();
    report(&format!(
        "boardd: cannot restart without session variables: {error}"
    ));
    Some(ExitCode::FAILURE)
}

#[tokio::main]
async fn serve() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // A usage error of the count names no argument: an argument can be
        // a token or a private path. Help and version print as usual.
        Err(error)
            if error.use_stderr() && std::env::args_os().any(|arg| arg == "redact-tokens") =>
        {
            report("boardd: usage: boardd [--home DIR] redact-tokens --count DB");
            return ExitCode::from(2);
        }
        // A usage error of the migration names no argument: a mistaken
        // `--database-url` argument may carry the URL.
        Err(error) if error.use_stderr() && std::env::args_os().any(|arg| arg == "migrate") => {
            report(database::MIGRATE_USAGE);
            return ExitCode::from(2);
        }
        // Any other usage error prints the general usage line. The text
        // of a clap usage error repeats an argument or an environment
        // value.
        Err(error) if error.use_stderr() => {
            report(database::USAGE);
            return ExitCode::from(2);
        }
        Err(error) => error.exit(),
    };
    if let Some(Command::Migrate(args)) = cli.command {
        return database::run_migrate(args).await;
    }
    if let Some(Command::RedactTokens { count }) = &cli.command {
        return match count_tokens(cli.home.as_deref(), count) {
            Ok(()) => ExitCode::SUCCESS,
            // Each error is a fixed text: no path, table or column name.
            Err(error) => {
                report(&format!("boardd: {error}"));
                ExitCode::FAILURE
            }
        };
    }
    let result = if matches!(cli.command, Some(Command::Compact)) {
        run_compact(cli.home, cli.store)
    } else {
        run(cli).await.map(|()| ExitCode::SUCCESS)
    };
    log_queue::flush(LOG_FLUSH_WAIT);
    match result {
        Ok(code) => code,
        Err(error)
            if error
                .downcast_ref::<RunError>()
                .is_some_and(|error| matches!(error, RunError::AlreadyRunning)) =>
        {
            report("already running");
            ExitCode::from(3)
        }
        Err(error) if error.is::<database::Refused>() => {
            let code = error
                .downcast_ref::<database::Refused>()
                .map_or(1, |refused| refused.code);
            report(&format!("boardd: {error}"));
            ExitCode::from(code)
        }
        Err(error) => {
            report(&format!("boardd: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

/// Whether `marker` is what [`restart_without_session_env`] writes: 1 to 64
/// comma-separated names, each `FLEET_` or `CLAUDE_` and then uppercase
/// letters, digits or `_` (at most 128 bytes each).
fn scrubbed_names_marker(marker: &str) -> bool {
    let names: Vec<&str> = marker.split(',').collect();
    (1..=64).contains(&names.len())
        && names.iter().all(|name| {
            name.len() <= 128
                && (name.starts_with("FLEET_") || name.starts_with("CLAUDE_"))
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Logs, after a restart without them, which `FLEET_*` and `CLAUDE_*`
/// variables boardd was started with: names only, never values. boardd
/// started from a fleet session may be refused by fleetd as an unverified
/// caller.
fn warn_fleet_session_env() {
    // The marker can be inherited or forged: log it only when it is a list of
    // `FLEET_*` and `CLAUDE_*` names, and never its text otherwise.
    if let Some(names) = std::env::var_os(SCRUBBED_ENV_MARKER)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .filter(|names| scrubbed_names_marker(names))
    {
        tracing::warn!(
            variables = names,
            "daemon.fleet_env_removed: boardd was started with these variables and \
             restarted itself without them; fleetd may refuse deliveries from a boardd \
             started in a fleet session. Run boardd under launchd (docs/macos-launchd.md)"
        );
    }
}

/// Whether `target` is a PostgreSQL driver or TLS log target: its name
/// starts with `rustls`, `tokio_rustls`, `tokio_postgres` or
/// `postgres`.
fn database_target(target: &str) -> bool {
    ["rustls", "tokio_rustls", "tokio_postgres", "postgres"]
        .iter()
        .any(|prefix| target.starts_with(prefix))
}

async fn run(cli: Cli) -> Result<()> {
    // Logging comes first, so even startup and its signals leave a line.
    // Colour only on a terminal: an autostarted daemon's stderr is its log
    // file, which escape codes make hard to read and grep. Lines go through a
    // bounded queue to one writer thread: a full queue drops lines (counted),
    // and a closed stderr never stops the daemon.
    // `log_allowed` runs next to the `--log` filter, so no directive can
    // turn on rmcp's request and result payloads (message text).
    // The driver and TLS targets log nothing: their lines can name the
    // database host or bind values. Keep the `log` facade disconnected.
    let filter = EnvFilter::try_new(&cli.log)
        .context("invalid --log filter")?
        .and(filter_fn(board_http::log_allowed))
        .and(filter_fn(|metadata| !database_target(metadata.target())));
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
            .with_writer(|| log_queue::QuietStderr)
            .with_filter(filter),
    );
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|error| anyhow::anyhow!("initialize tracing: {error}"))?;
    log_queue::start().context("start the log writer")?;
    warn_fleet_session_env();
    let attachment_limits = AttachmentLimits::with_total_bytes(
        cli.attachment_max_bytes,
        cli.attachment_quota_bytes,
        cli.attachment_total_bytes,
    )
    .map_err(anyhow::Error::msg)
    .context("invalid attachment limits")?;
    let wiki_limits = WikiLimits::new(
        cli.wiki_max_page_bytes,
        cli.wiki_max_prior_revisions,
        cli.wiki_max_vault_bytes,
        cli.wiki_max_import_pages,
    )
    .context("invalid wiki limits")?;
    // A PostgreSQL start reads and checks its settings before the run
    // directory is locked: a refusal leaves no file and no lock.
    let backend = database::backend(cli.store, &cli.database, cli.database_store_id)?;
    // The same holds for the hosted blob backend options.
    let blobs = blob::backend(cli.blob_store, &cli.blob)?;
    let settings = Settings {
        backend,
        blobs,
        address: cli.http_addr,
        allow_remote_https: cli.allow_remote_https,
        attachment_limits,
        wiki_limits,
        fleet_bin: resolve_fleet_bin(cli.fleet_bin)?,
        exit_with_pid: cli.exit_with_pid,
        presence_window: cli.presence_window,
        mcp_http: cli.mcp_http,
        mcp_events: cli.mcp_events,
    };
    let home = match cli.home {
        Some(home) => home,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is unset; pass --home DIR")?)
            .join(".fleet-board"),
    };
    // Until the daemon is ready, a SIGINT or SIGTERM ends it at once (logged)
    // and a SIGHUP is logged and ignored; run_owned hands over to the normal
    // handler just before discovery is published.
    let startup = startup::Startup::begin(&home);
    let startup_signals = spawn_startup_signals(home.join("run").join(liveness::FILE))?;
    let owner = Arc::new(tokio::task::spawn_blocking(move || RunDir::acquire(&home)).await??);
    startup.phase("locked");
    // All paths below, including error cleanup, keep the lock alive until the
    // store is drained and discovery has been removed on a blocking thread.
    let postgres = matches!(settings.backend, database::Backend::Postgres(_));
    let result = run_owned(&owner, settings, startup_signals, &startup).await;
    if postgres && result.is_err() {
        // A refused PostgreSQL start leaves no `run/starting` record.
        // The record names this process, which holds the run lock. A
        // SQLite start keeps its last phase for the spawner.
        // This path keeps the lock to the end of the process. A
        // blocking read that does not return must not delay that end,
        // and the cleanup below is not the first step.
        arm_exit_failsafe();
        startup.failed();
    }
    tokio::task::spawn_blocking(move || drop(owner)).await?;
    result
}

/// The daemon's settings, resolved from the command line before the run
/// directory is locked.
struct Settings {
    backend: database::Backend,
    blobs: blob::Blobs,
    address: SocketAddr,
    allow_remote_https: bool,
    attachment_limits: AttachmentLimits,
    wiki_limits: WikiLimits,
    fleet_bin: Option<PathBuf>,
    exit_with_pid: Option<std::num::NonZeroU32>,
    presence_window: std::time::Duration,
    mcp_http: bool,
    mcp_events: bool,
}

/// The open store of either backend. `close` needs the concrete type.
enum Opened {
    Sqlite(Arc<SqliteStore>),
    Postgres(Arc<PgStore>),
}

impl Opened {
    /// A clone of the same allocation, as the trait object.
    fn store(&self) -> Arc<dyn Store> {
        match self {
            Self::Sqlite(store) => store.clone(),
            Self::Postgres(store) => store.clone(),
        }
    }

    /// The number of owners of the store.
    fn refs(&self) -> usize {
        match self {
            Self::Sqlite(store) => Arc::strong_count(store),
            Self::Postgres(store) => Arc::strong_count(store),
        }
    }

    /// Ends the store: the writer runs its queued writes, then stops.
    async fn close(self) -> Result<()> {
        let in_use = || anyhow::anyhow!("store still in use after HTTP shutdown");
        match self {
            Self::Sqlite(store) => {
                Arc::try_unwrap(store)
                    .map_err(|_| in_use())?
                    .close()
                    .await?;
            }
            Self::Postgres(store) => {
                Arc::try_unwrap(store)
                    .map_err(|_| in_use())?
                    .close()
                    .await?;
            }
        }
        Ok(())
    }
}

/// The workspace lock of a PostgreSQL start, and its monitor. Only
/// [`KeptLock::release`] frees it. A drop (an error or a panic) keeps
/// the session open to the end of the process: the system closes it
/// then. No other boardd takes the schema while this process can touch
/// the store. The monitor starts with the lock and ends with its
/// release: it covers the start and the stop. When the lock ends, the
/// lock thread trips the fence and arms the watchdog, and the monitor
/// sets `stop` (and trips the fence if the lock thread panicked).
struct KeptLock {
    lock: Option<board_store_postgres::WorkspaceLock>,
    fence: board_store_postgres::WriteFence,
    discovery_guard: Arc<std::sync::Mutex<()>>,
    stop: tokio::sync::watch::Receiver<bool>,
    monitor: tokio::task::JoinHandle<()>,
}

impl KeptLock {
    /// Starts the monitor. Call it inside the runtime.
    fn start(lock: board_store_postgres::WorkspaceLock) -> Self {
        let fence = lock.fence().clone();
        let discovery_guard = lock.discovery_guard();
        let (stopped, stop) = tokio::sync::watch::channel(false);
        let mut watch = lock.lost();
        let monitor_fence = fence.clone();
        let monitor = tokio::spawn(async move {
            // Also covers a lock-thread panic (sender closed).
            if watch.wait_for(|ended| *ended).await.is_err() {
                monitor_fence.trip();
            }
            arm_exit_failsafe();
            if monitor_fence.write_check_failed() {
                tracing::error!(
                    "daemon.workspace_lock_check_failed: the writer failed to verify the workspace lock"
                );
            } else {
                tracing::error!(
                    "daemon.workspace_lock_lost: the workspace lock was lost; stopping"
                );
            }
            let _ = stopped.send(true);
        });
        Self {
            lock: Some(lock),
            fence,
            discovery_guard,
            stop,
            monitor,
        }
    }

    /// Whether the lock is gone.
    fn gone(&self) -> bool {
        self.fence.is_tripped()
    }

    /// Frees the lock and waits for its session to close. The monitor
    /// ends first: the end of the session is not a loss. Returns
    /// whether the lock was gone: the monitor saw it before it ended,
    /// or the session reports it when it closes.
    async fn release(mut self) -> bool {
        let gone = self.gone();
        self.monitor.abort();
        let ended = match self.lock.take() {
            Some(lock) => lock.release().await,
            None => false,
        };
        gone || ended
    }
}

impl Drop for KeptLock {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            // A drop of `lock` ends its session.
            std::mem::forget(lock);
        }
    }
}

/// The error of a start or a stop for a lock that is gone: exit 1. A
/// supervisor starts boardd again.
fn lock_gone_error() -> anyhow::Error {
    database::Refused {
        code: 1,
        text: "the workspace lock was lost; stopped".into(),
    }
    .into()
}

/// Ends when the monitor of the lock set `stop`. Never ends for a start
/// with no lock.
async fn lock_stopped(stop: Option<tokio::sync::watch::Receiver<bool>>) {
    if let Some(mut stop) = stop
        && stop.wait_for(|stopped| *stopped).await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// The sender of the exit watchdog thread, set by
/// [`start_exit_watchdog`].
static WATCHDOG: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();

/// Starts the exit watchdog thread. It waits for
/// [`arm_exit_failsafe`]. Call it before the workspace lock is taken: a
/// start that fails to start the thread takes no lock.
///
/// Armed, the thread logs a fixed line and flushes the log queue for at
/// most [`LOG_FLUSH_WAIT`]. Then it sleeps to the end of
/// [`board_store_postgres::FAILSAFE`], counted from the arm, and calls
/// [`hard_exit`]. The deadline path does not wait for a log line, a
/// store or any other thread.
fn start_exit_watchdog() -> Result<(), database::Refused> {
    let (arm, armed) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("boardd-failsafe".into())
        .spawn(move || {
            if armed.recv().is_err() {
                return;
            }
            let deadline = std::time::Instant::now() + board_store_postgres::FAILSAFE;
            tracing::error!(
                seconds = board_store_postgres::FAILSAFE.as_secs(),
                "daemon.failsafe_armed: the process exits with code 1 if it does not stop in time"
            );
            log_queue::flush(LOG_FLUSH_WAIT);
            std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
            hard_exit(1)
        })
        .map_err(|_| database::Refused {
            code: 1,
            text: "the exit watchdog did not start".into(),
        })?;
    let _ = WATCHDOG.set(arm);
    Ok(())
}

/// Arms the exit watchdog. A call with no watchdog (a SQLite start)
/// does nothing. A call after the first does nothing too.
fn arm_exit_failsafe() {
    if let Some(arm) = WATCHDOG.get() {
        let _ = arm.send(());
    }
}

/// Ends the process with no exit handler, no flush and no destructor.
/// This is the one `unsafe` block of the workspace.
#[expect(
    unsafe_code,
    reason = "the hard exit: a deadline exit that no handler, lock or log can delay"
)]
fn hard_exit(code: i32) -> ! {
    // SAFETY: `_exit` takes one integer, reads no memory of this
    // process and does not return. It runs no `atexit` handler and no
    // destructor: a blocked logger, lock or thread does not delay it.
    // That is why it is the exit here: the exit of a deadline must not
    // wait on anything.
    unsafe { nix::libc::_exit(code) }
}

/// Ends the process after a store that did not close in time. A session
/// can run: the lock stays. The system closes every session and the
/// lock together at the exit. Nothing here writes to stderr directly: a
/// watchdog thread ends the process after [`EXIT_WATCHDOG`] whatever
/// the main thread does, and the diagnostic goes through the log queue,
/// which a flush bounds. Both exits are [`hard_exit`].
fn exit_with_sessions_open() -> ! {
    let _ = std::thread::Builder::new()
        .name("boardd-exit".into())
        .spawn(|| {
            std::thread::sleep(EXIT_WATCHDOG);
            hard_exit(1)
        });
    tracing::error!(
        "daemon.close_failed: the store did not close in time; exiting with the workspace lock kept"
    );
    log_queue::flush(LOG_FLUSH_WAIT);
    hard_exit(1)
}

/// Opens the store of `backend`. A PostgreSQL start takes the
/// workspace lock first. The caller frees the lock after it closes
/// the store: no new boardd takes the schema while this one drains
/// its writes. The lock is kept on every error path.
async fn open_backend(
    backend: database::Backend,
    home: &std::path::Path,
    startup: &startup::Startup,
) -> Result<(Opened, Option<KeptLock>)> {
    match backend {
        database::Backend::Sqlite => {
            let path = home.join("board.db");
            startup.phase("store_open");
            let store = tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??;
            Ok((Opened::Sqlite(Arc::new(store)), None))
        }
        database::Backend::Postgres(start) => {
            startup.phase("workspace_lock");
            let lock = KeptLock::start(start.lock().await?);
            if let (Some(arm), Some(wl)) = (WATCHDOG.get(), lock.lock.as_ref()) {
                wl.attach_arm(arm.clone());
            }
            startup.phase("store_open");
            let fence = lock.fence.clone();
            let store = match start.open_with_fence(fence).await {
                // A start that ends with the lock names the lock.
                Err(_) if lock.gone() => return Err(lock_gone_error()),
                opened => Arc::new(opened?),
            };
            tracing::info!(
                backend = "postgres",
                schema = start.schema(),
                store_id = %store.store_id(),
                "daemon.store"
            );
            Ok((Opened::Postgres(store), Some(lock)))
        }
    }
}

async fn run_owned(
    owner: &Arc<RunDir>,
    settings: Settings,
    startup_signals: tokio::task::JoinHandle<()>,
    startup: &startup::Startup,
) -> Result<()> {
    let Settings {
        backend,
        blobs,
        address,
        allow_remote_https,
        attachment_limits,
        wiki_limits,
        fleet_bin,
        exit_with_pid,
        presence_window,
        mcp_http,
        mcp_events,
    } = settings;
    let started_at = Timestamp::now();
    let liveness = Arc::new(liveness::Liveness::new(
        &owner.home().join("run"),
        std::process::id(),
        started_at,
    ));
    liveness.report_previous();
    // The watchdog thread exists before the lock: a start that fails to
    // start it takes no lock.
    if matches!(backend, database::Backend::Postgres(_)) {
        start_exit_watchdog()?;
    }
    let (opened, lock) = open_backend(backend, owner.home(), startup).await?;
    // No clone of the store is kept here: the shutdown waits for
    // the owners.
    let (store_id, has_blobs) = {
        let store = opened.store();
        (
            store.store_id(),
            !store.gaps().features.contains(&feature::ATTACHMENTS),
        )
    };
    startup.phase("store_ready");
    // Before the listeners bind and before discovery is published: a bucket
    // that the backend refuses ends the start with no listener. A store with
    // the attachments gap has no blob store: no directory, no attachment
    // collector.
    let blobs = blob::open(blobs, owner.home(), has_blobs, store_id).await?;
    let listeners = Listeners::bind(&owner.socket(), address).await?;
    startup.phase("listening");
    let meta = DaemonMeta {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        build: option_env!("BOARDD_BUILD")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_owned(),
        pid: std::process::id(),
        started_at,
        http_url: Some(listeners.http_url()),
        fleet_bin: fleet_bin
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
    };
    let info = DaemonInfo {
        pid: meta.pid,
        started_at: meta.started_at,
        version: meta.version.clone(),
        build: meta.build.clone(),
        protocol: ProtocolRange {
            min: PROTOCOL_MIN,
            max: PROTOCOL_MAX,
        },
        store_id,
        socket: owner.socket(),
        http_url: meta.http_url.clone(),
    };
    let mut board = Board::with_presence_window(opened.store(), meta, presence_window);
    if let Some(blobs) = blobs {
        board = board.with_attachments(blobs, BlobLock::default(), attachment_limits);
    }
    let board = Arc::new(
        board
            .with_wiki_limits(wiki_limits)
            .with_mcp_http(mcp_http)
            .with_mcp_events(mcp_events),
    );
    board.initialize_presence().await?;
    let presence_sweeper = board.start_presence_sweeper();
    let delivery = board.start_delivery(board_daemon::delivery::DeliveryConfig {
        home: owner.home().to_path_buf(),
        allow_remote_https,
        fleet_bin,
    })?;
    let interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    // The first heartbeat lands before readiness, so a running daemon always
    // has a record.
    let first_beat = Arc::clone(&liveness);
    if let Err(error) = tokio::task::spawn_blocking(move || first_beat.beat()).await? {
        tracing::warn!(error = %error, "daemon.heartbeat_failed");
    }
    // The normal handler's streams exist (above), so a signal from here on is
    // queued for it; the startup watcher can go, unless it already took a
    // signal: then it ends the process, and discovery is never published.
    let mut late_signal = None;
    if STARTUP.run_takes() {
        startup_signals.abort();
        // Once the watcher is finished, a signal it kept is stored.
        let _ = startup_signals.await;
        late_signal = STARTUP.take_kept();
    } else {
        let _ = startup_signals.await;
    }
    // A lock that ended during the start stops the start: no discovery.
    if lock.as_ref().is_some_and(KeptLock::gone) {
        return Err(lock_gone_error());
    }
    let publish_owner = Arc::clone(owner);
    let info_for_publish = info.clone();
    let publish_lock = lock
        .as_ref()
        .map(|l| (Arc::clone(&l.discovery_guard), l.fence.clone()));
    let startup_ready = startup.clone();
    let gone = tokio::task::spawn_blocking(move || {
        let staged = publish_owner.stage_publish(&info_for_publish)?;
        publish_unless_lost(&publish_owner, staged, publish_lock.as_ref(), || {
            startup_ready.ready();
        })
    })
    .await??;
    if gone {
        return Err(lock_gone_error());
    }
    tracing::info!(pid = info.pid, socket = %info.socket.display(), http_url = ?info.http_url, "daemon.ready");
    let collector = board.start_attachment_collector();
    let heartbeat = spawn_heartbeat(&board, Arc::clone(&liveness));
    let signal_board = Arc::clone(&board);
    let watched_home = owner.home().to_path_buf();
    // Set before a signal or parent exit requests shutdown, so a shutdown
    // without it came from the shutdown request (`board daemon stop`).
    let signalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer_stop = board.store().writer_stop();
    let watched_stop = writer_stop.clone();
    let writer_board = Arc::downgrade(&board);
    let writer_signalled = Arc::clone(&signalled);
    tokio::spawn(async move {
        lock_stopped(watched_stop).await;
        if let Some(board) = writer_board.upgrade() {
            writer_signalled.store(true, std::sync::atomic::Ordering::Release);
            board.request_shutdown();
        }
        tokio::time::sleep(EXIT_WATCHDOG).await;
        log_queue::flush(LOG_FLUSH_WAIT);
        hard_exit(1);
    });
    let signal_flag = Arc::clone(&signalled);
    let lock_stop = lock.as_ref().map(|lock| lock.stop.clone());
    let signals = tokio::spawn(async move {
        let cause = tokio::select! {
            signal = shutdown_signal(interrupt, terminate, hangup) => signal,
            () = process_exited(exit_with_pid) => {
                tracing::info!("daemon.parent_exited");
                "parent_exited"
            }
            () = home_removed(watched_home) => {
                tracing::info!("daemon.home_removed");
                "home_removed"
            }
            // The monitor fenced the store and logged the loss.
            () = lock_stopped(lock_stop) => "workspace_lock_lost",
        };
        signal_flag.store(true, std::sync::atomic::Ordering::Release);
        signal_board.request_shutdown();
        tracing::info!(cause, "daemon.shutdown_requested");
    });
    if let Some(signal) = late_signal {
        signalled.store(true, std::sync::atomic::Ordering::Release);
        board.request_shutdown();
        tracing::info!(cause = signal.name(), "daemon.shutdown_requested");
    }
    let result = board_http::serve(Arc::clone(&board), listeners, board.shutdown_receiver()).await;
    if result.is_ok() && !signalled.load(std::sync::atomic::Ordering::Acquire) {
        tracing::info!(cause = "shutdown_request", "daemon.shutdown_requested");
    }
    board.request_shutdown();
    let presence_result = presence_sweeper.await;
    let collector_result = collector.await.context("attachment collector task failed");
    let delivery_result = delivery.await;
    let heartbeat_result = heartbeat.await;
    signals.abort();
    let _ = signals.await;
    // Wait for any detached backup, guarded unlink or erasure update before
    // checking store ownership or releasing the daemon home lock (`RunDir`).
    if let Some(attachments) = board.attachments() {
        attachments.drain().await;
    }
    drop(board);
    presence_result?;
    collector_result?;
    delivery_result?;
    heartbeat_result?;
    // SSE producers cancel when shutdown is signalled. Give their Drop paths a
    // chance to release store handles before explicitly joining the writer.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while opened.refs() > 1 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    if let Err(error) = opened.close().await
        && !writer_stop.as_ref().is_some_and(|stop| *stop.borrow())
    {
        if lock.is_some() {
            exit_with_sessions_open();
        }
        return Err(error);
    }
    if writer_stop.is_some_and(|stop| *stop.borrow()) {
        log_queue::flush(LOG_FLUSH_WAIT);
        hard_exit(1);
    }
    // An error keeps the lock to the end of the process.
    if let Err(error) = result {
        tracing::error!(error = %error, "daemon.failed");
        return Err(error.into());
    }
    // After the store is closed: no new boardd takes the schema
    // while this one drains its writes. A stop for a lock that is gone
    // is an error: exit 1 makes a supervisor start boardd again, and
    // the record stays.
    if let Some(lock) = lock
        && lock.release().await
    {
        return Err(lock_gone_error());
    }
    // Only a clean stop clears the heartbeat record; any error path above
    // leaves it, so the next start reports an unclean end.
    liveness.clear();
    tracing::info!("daemon.stopped");
    Ok(())
}

/// Writes the heartbeat record every minute and logs `daemon.alive` every
/// ten, so an unlogged death can be placed in time. Stops on shutdown.
fn spawn_heartbeat(
    board: &Arc<Board>,
    liveness: Arc<liveness::Liveness>,
) -> tokio::task::JoinHandle<()> {
    let mut shutdown = board.shutdown_receiver();
    tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        let mut interval =
            tokio::time::interval_at(started + Duration::from_mins(1), Duration::from_mins(1));
        let mut beats: u64 = 1;
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let record = Arc::clone(&liveness);
                    match tokio::task::spawn_blocking(move || record.beat()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::warn!(error = %error, "daemon.heartbeat_failed"),
                        Err(error) => tracing::warn!(error = %error, "daemon.heartbeat_failed"),
                    }
                    if beats.is_multiple_of(10) {
                        tracing::info!(
                            uptime_secs = started.elapsed().as_secs(),
                            "daemon.alive"
                        );
                    }
                    beats += 1;
                }
            }
        }
    })
}

fn run_compact(home: Option<PathBuf>, store: database::StoreArg) -> Result<ExitCode> {
    use std::io::Write as _;
    let home = home
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".fleet-board")))
        .context("HOME is unset; pass --home DIR")?;
    let owner = RunDir::acquire(&home)?;
    let line = if matches!(store, database::StoreArg::Postgres) {
        "nothing to do: PostgreSQL store"
    } else {
        match board_store_sqlite::compact_pending(
            &owner.home().join("board.db"),
            Duration::from_secs(60),
        ) {
            Ok(true) => "done",
            Ok(false) => "stopped at 60 seconds",
            Err(reason) => {
                report(&format!("not done: {reason}"));
                return Ok(ExitCode::FAILURE);
            }
        }
    };
    let _ = writeln!(std::io::stdout(), "{line}");
    Ok(ExitCode::SUCCESS)
}

/// `boardd redact-tokens --count DB`: counts the agent tokens in a database
/// copy read-only and prints counts only. Refuses a path inside the data
/// root (`--home`, and the default `~/.fleet-board`), where the live
/// database is, and the live database itself by another name (a hard link).
fn count_tokens(home: Option<&std::path::Path>, db: &std::path::Path) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::MetadataExt as _;
    let started = std::time::Instant::now();
    let (Ok(db), Ok(copy)) = (std::fs::canonicalize(db), std::fs::metadata(db)) else {
        bail!("the database copy cannot be found");
    };
    let default_home =
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".fleet-board"));
    for root in home
        .map(std::path::Path::to_path_buf)
        .into_iter()
        .chain(default_home)
    {
        // A data root that does not exist holds no live database.
        if let Ok(root) = std::fs::canonicalize(&root)
            && db.starts_with(&root)
        {
            bail!("refused: the database copy is inside the data root; count a copy outside it");
        }
        // A hard link to the live database has no -wal next to it, so an
        // immutable read would skip the live database's -wal.
        if let Ok(live) = std::fs::metadata(root.join("board.db"))
            && (live.dev(), live.ino()) == (copy.dev(), copy.ino())
        {
            bail!(
                "refused: the database copy is the live database; count a copy taken with the \
                 SQLite online backup (.backup)"
            );
        }
    }
    let count = board_store_sqlite::token_pass::count(&db, &copy)?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "schema version {}", count.schema_version)?;
    writeln!(
        out,
        "{:<6} {:<36} {:>10} {:>9} {:>12}",
        "place", "column", "rows", "matching", "bytes"
    )?;
    for column in &count.columns {
        let place = column
            .handling
            .place()
            .map_or_else(String::new, |place| place.to_string());
        let special = if matches!(
            column.handling,
            board_store_sqlite::token_pass::Handling::Special(_)
                | board_store_sqlite::token_pass::Handling::SpecialJson(_)
        ) {
            "*"
        } else {
            ""
        };
        writeln!(
            out,
            "{:<6} {:<36} {:>10} {:>9} {:>12}",
            format!("{place}{special}"),
            format!("{}.{}", column.table, column.column),
            column.scanned,
            column.matching,
            column.bytes
        )?;
    }
    writeln!(out, "(* = special handling)")?;
    if !count.absent.is_empty() {
        writeln!(
            out,
            "columns not in this schema: {}",
            count.absent.join(", ")
        )?;
    }
    writeln!(
        out,
        "file scan (database file): {} runs hold a token",
        count.file_runs
    )?;
    writeln!(out, "time {:.3} s", started.elapsed().as_secs_f64())?;
    Ok(())
}

/// Writes one line to stderr, ignoring a closed or broken stderr.
fn report(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Handles signals until the daemon is ready: SIGINT and SIGTERM log their
/// cause and end the process (nothing is published yet, and the run-dir lock
/// is released by the OS); SIGHUP is logged and ignored. Removes this run's
/// heartbeat record first, since the end is deliberate, but never another
/// daemon's: this runs before the run-dir lock is taken.
fn spawn_startup_signals(alive: PathBuf) -> Result<tokio::task::JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(tokio::spawn(async move {
        loop {
            let (signal, code) = tokio::select! {
                _ = interrupt.recv() => (StartupSignal::Interrupt, 130),
                _ = terminate.recv() => (StartupSignal::Terminate, 143),
                _ = hangup.recv() => {
                    tracing::warn!(signal = "SIGHUP", phase = "startup", "daemon.signal_ignored");
                    continue;
                }
            };
            if !STARTUP.watcher_takes(signal) {
                // run_owned owns the start and keeps this signal.
                continue;
            }
            tracing::info!(
                cause = signal.name(),
                phase = "startup",
                "daemon.shutdown_requested"
            );
            let _ = tokio::task::spawn_blocking(|| log_queue::flush(LOG_FLUSH_WAIT)).await;
            liveness::remove_if_owned(&alive, std::process::id());
            std::process::exit(code);
        }
    }))
}

fn parse_presence_window(raw: &str) -> Result<std::time::Duration, String> {
    let split = raw
        .find(|character: char| !character.is_ascii_digit())
        .ok_or_else(|| "expected a duration such as 5m".to_owned())?;
    let (number, unit) = raw.split_at(split);
    let number = number
        .parse::<u64>()
        .map_err(|_| "duration is too large".to_owned())?;
    let seconds_per_unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        _ => return Err("duration unit must be s, m or h".to_owned()),
    };
    let seconds = number
        .checked_mul(seconds_per_unit)
        .ok_or_else(|| "duration is too large".to_owned())?;
    if !(60..=86_400).contains(&seconds) {
        return Err("must be between 1m and 24h".to_owned());
    }
    Ok(std::time::Duration::from_secs(seconds))
}

fn parse_byte_count(value: &str) -> Result<u64, String> {
    let value = value.trim();
    let (digits, multiplier) = match value.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1024_u64),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1024_u64.pow(2)),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1024_u64.pow(3)),
        _ => (value, 1),
    };
    let number = digits
        .parse::<u64>()
        .map_err(|_| format!("{value:?} is not a byte count"))?;
    number
        .checked_mul(multiplier)
        .ok_or_else(|| format!("{value:?} byte count overflows u64"))
}

/// The `fleet` executable fleet delivery runs: `--fleet-bin` (an existing
/// executable file) or `fleet` found on an absolute `PATH` entry, resolved
/// once at start. Symlinks are kept as found, since a multi-call binary can
/// dispatch on its own name.
///
/// A refused `--fleet-bin` value (also `BOARD_FLEET_BIN`) prints one
/// fixed text per failure. The text has no part of the value and no
/// path.
fn resolve_fleet_bin(configured: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let executable = |path: &std::path::Path| {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if let Some(path) = configured {
        match std::fs::metadata(&path) {
            Err(_) => bail!("--fleet-bin: the path names no readable file"),
            Ok(metadata) if !metadata.is_file() => {
                bail!("--fleet-bin: the path is not a regular file")
            }
            Ok(metadata) if metadata.permissions().mode() & 0o111 == 0 => {
                bail!("--fleet-bin: the file is not executable")
            }
            Ok(_) => {}
        }
        return std::path::absolute(&path)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("--fleet-bin: the path has no absolute form"));
    }
    let Some(search_path) = std::env::var_os("PATH") else {
        return Ok(None);
    };
    Ok(std::env::split_paths(&search_path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("fleet"))
        .find(|candidate| executable(candidate)))
}

/// Resolves once the data root is gone (checked every two seconds). A test
/// that is killed before its drop guard runs still removes its temporary
/// home eventually (or the system does), and a daemon serving a deleted home
/// has nothing left to serve, so it shuts down like on a signal. Only
/// `NotFound` counts: any other error (a permission change, a slow mount)
/// keeps the daemon running.
async fn home_removed(home: PathBuf) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Err(error) = tokio::fs::metadata(&home).await
            && error.kind() == std::io::ErrorKind::NotFound
        {
            return;
        }
    }
}

/// Resolves once `pid` no longer exists (never, without a pid). Polled every
/// two seconds: `kill(pid, 0)` only checks that the process exists; `EPERM`
/// means it does, under another user.
async fn process_exited(pid: Option<std::num::NonZeroU32>) {
    // A pid of 1 (or one that does not fit `pid_t`) is never probed:
    // wait forever, as with no pid.
    let Some(pid) = pid.and_then(|pid| board_core::SignalPid::from_u32(pid.get())) else {
        return std::future::pending().await;
    };
    loop {
        if !board_daemon::signal::exists(pid) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

/// Resolves with the name of the first interrupt or terminate signal. A
/// hangup is logged and ignored: the daemon is detached, and by default
/// SIGHUP would end it without a log line.
async fn shutdown_signal(
    mut interrupt: tokio::signal::unix::Signal,
    mut terminate: tokio::signal::unix::Signal,
    mut hangup: tokio::signal::unix::Signal,
) -> &'static str {
    loop {
        tokio::select! {
            _ = interrupt.recv() => return "SIGINT",
            _ = terminate.recv() => return "SIGTERM",
            _ = hangup.recv() => tracing::warn!(signal = "SIGHUP", "daemon.signal_ignored"),
        }
    }
}

/// Commits staged discovery and marks readiness under `guard` if
/// `fence` is not tripped. Drops `staged` (removing the temp file)
/// and returns `Ok(true)` when tripped.
fn publish_unless_lost(
    owner: &RunDir,
    staged: board_daemon::run::Staged,
    lock: Option<&(Arc<std::sync::Mutex<()>>, board_store_postgres::WriteFence)>,
    on_commit: impl FnOnce(),
) -> Result<bool, board_daemon::run::RunError> {
    let Some((guard, fence)) = lock else {
        owner.commit_publish(staged)?;
        on_commit();
        return Ok(false);
    };
    let _g = guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if fence.is_tripped() {
        drop(staged);
        return Ok(true);
    }
    owner.commit_publish(staged)?;
    on_commit();
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::publish_unless_lost;
    use board_daemon::run::RunDir;
    use board_protocol::DaemonInfo;
    use board_store_postgres::WriteFence;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    fn sample_info(owner: &RunDir) -> DaemonInfo {
        DaemonInfo {
            pid: std::process::id(),
            started_at: board_core::Timestamp(1),
            version: "0.1.0".into(),
            build: String::new(),
            protocol: board_protocol::ProtocolRange {
                min: board_protocol::PROTOCOL_MIN,
                max: board_protocol::PROTOCOL_MAX,
            },
            store_id: board_core::StoreId::new(),
            socket: owner.socket(),
            http_url: None,
        }
    }

    #[test]
    fn publish_unless_lost_aborts_on_concurrent_trip_under_guard()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let owner = Arc::new(RunDir::acquire(dir.path())?);
        let info = sample_info(&owner);
        let staged = owner.stage_publish(&info)?;
        let guard = Arc::new(Mutex::new(()));
        let fence = WriteFence::new();
        let ready = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::channel();
        let g = guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owner_t = Arc::clone(&owner);
        let pair = (Arc::clone(&guard), fence.clone());
        let ready_t = Arc::clone(&ready);
        let handle = std::thread::spawn(move || {
            let _ = entered_tx.send(());
            publish_unless_lost(&owner_t, staged, Some(&pair), || {
                ready_t.store(true, Ordering::SeqCst);
            })
        });
        entered_rx.recv()?;
        fence.trip();
        drop(g);
        let lost = handle.join().map_err(|_| "publish thread panicked")??;
        assert!(lost, "tripped fence must abort publish");
        assert!(!ready.load(Ordering::SeqCst), "ready must not fire");
        assert!(!owner.home().join("run/daemon.json").exists());
        assert!(!owner.home().join("run/daemon.json.tmp").exists());

        // Untripped fence commits discovery and runs on_commit under guard.
        let staged2 = owner.stage_publish(&info)?;
        let pair2 = (Arc::new(Mutex::new(())), WriteFence::new());
        let guard2 = Arc::clone(&pair2.0);
        let owner_check = Arc::clone(&owner);
        let lost2 = publish_unless_lost(&owner, staged2, Some(&pair2), || {
            assert!(
                matches!(guard2.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
                "discovery guard must stay locked through commit and ready"
            );
            assert!(
                owner_check.home().join("run/daemon.json").exists(),
                "daemon.json must exist before readiness callback"
            );
            ready.store(true, Ordering::SeqCst);
        })?;
        assert!(!lost2);
        assert!(ready.load(Ordering::SeqCst));
        assert!(owner.home().join("run/daemon.json").exists());
        Ok(())
    }
}
