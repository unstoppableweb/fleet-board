//! PostgreSQL in `boardd`: `boardd migrate`, the daemon start on a
//! PostgreSQL workspace, where the database URL comes from, the options
//! that are not secret, the output and the exit codes.
//!
//! The URL is a secret. It is read from the environment only, never from an
//! argument: a URL variable holds the URL, or its `_FILE` variable holds the
//! path of a file that holds it. Every message here is fixed text. A message
//! names a variable, never a path, a value or the text of an `io::Error`.

use std::{ffi::OsString, fmt, path::PathBuf, process::ExitCode, sync::Arc};

use board_core::StoreId;
use board_store_postgres::{
    CURRENT_VERSION, Endpoint, GrantsError, LockError, MigrateError, MigrateOutcome, PgStore,
    RuntimeOpenError, TlsFailure, TlsMode, WorkspaceLock, WriteFence, runtime_grants_sql,
};

use crate::report;

/// The text of a missing schema name.
pub(crate) const SCHEMA_UNSET: &str =
    "the workspace schema is not set; pass --database-schema NAME or set BOARD_DATABASE_SCHEMA";

/// The text of a schema name that is not UTF-8.
const SCHEMA_NOT_UTF8: &str = "the workspace schema name is not valid";

/// The text of a TLS mode that is neither of the two. It names the
/// variable and never the value.
const SSLMODE_BAD: &str =
    "--database-sslmode (BOARD_DATABASE_SSLMODE) must be verify-full or disable";

/// The text of a store id that does not parse. It names the variable
/// and never the value.
const STORE_ID_BAD: &str = "--database-store-id (BOARD_DATABASE_STORE_ID) is not a valid store id";

/// The text of a URL with more than one host.
const MULTI_HOST: &str =
    "the database URL names more than one host; name one server (docs/postgres.md)";

/// The URL text is at most this many bytes.
const MAX_URL_BYTES: u64 = 4096;

/// A URL file is at most the URL and one line end.
const MAX_FILE_BYTES: u64 = MAX_URL_BYTES + 1;

/// The one warning line for TLS mode `disable`. It holds no value.
const TLS_OFF_WARNING: &str = "database TLS is off (loopback only)";

/// The usage line for every usage error that names no command.
pub(crate) const USAGE: &str = "boardd: usage: boardd [OPTIONS] [COMMAND]; run boardd --help for the options; database credentials come from the environment, never from arguments";

/// The usage line of `boardd migrate`, printed for every usage error.
pub(crate) const MIGRATE_USAGE: &str = "boardd: usage: boardd migrate --database-schema NAME [--database-sslmode MODE] [--database-ca-file PATH] [--print-grants ROLE]; database credentials come from the environment, never from arguments";

/// The two environment variables of one database role: the URL itself and
/// the path of a file that holds it.
pub(crate) struct UrlVars {
    value: &'static str,
    file: &'static str,
}

/// The owner role, which `boardd migrate` uses.
pub(crate) const OWNER_URL: UrlVars = UrlVars {
    value: "BOARD_DATABASE_OWNER_URL",
    file: "BOARD_DATABASE_OWNER_URL_FILE",
};

/// The runtime role, which the daemon start reads.
pub(crate) const RUNTIME_URL: UrlVars = UrlVars {
    value: "BOARD_DATABASE_URL",
    file: "BOARD_DATABASE_URL_FILE",
};

/// The values of `--store`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum StoreArg {
    Sqlite,
    Postgres,
}

/// The options of a PostgreSQL command that are not secret. They are
/// raw text. Only a PostgreSQL command reads and checks them: a bad
/// value does not stop a start on SQLite.
#[derive(Debug, clap::Args)]
pub(crate) struct DatabaseArgs {
    /// The workspace schema: a plain lowercase identifier.
    #[arg(
        long = "database-schema",
        env = "BOARD_DATABASE_SCHEMA",
        hide_env_values = true,
        value_name = "NAME",
        value_parser = clap::value_parser!(OsString)
    )]
    schema: Option<OsString>,
    /// TLS mode: `verify-full` (the default) checks the certificate
    /// chain and the server name; `disable` is plain text and needs a
    /// loopback IP address or a Unix socket.
    #[arg(
        long = "database-sslmode",
        env = "BOARD_DATABASE_SSLMODE",
        hide_env_values = true,
        value_name = "MODE",
        value_parser = clap::value_parser!(OsString)
    )]
    sslmode: Option<OsString>,
    /// PEM file of the certificates to trust, in place of the system roots
    /// (`verify-full` only).
    #[arg(
        long = "database-ca-file",
        env = "BOARD_DATABASE_CA_FILE",
        hide_env_values = true,
        value_name = "PATH"
    )]
    ca_file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub(crate) struct MigrateArgs {
    #[command(flatten)]
    database: DatabaseArgs,
    /// Print the runtime role grants for a migrated schema without a database connection.
    #[arg(long, value_name = "ROLE", value_parser = clap::value_parser!(OsString))]
    print_grants: Option<OsString>,
}

impl DatabaseArgs {
    /// The schema name, or the exit 2 refusal of its absence.
    fn schema(&self) -> Result<&str, Refused> {
        self.schema
            .as_deref()
            .ok_or_else(|| Refused::new(2, SCHEMA_UNSET))?
            .to_str()
            .ok_or_else(|| Refused::new(2, SCHEMA_NOT_UTF8))
    }

    /// The TLS mode (`verify-full` when none is set), or the exit 2
    /// refusal of a value that names neither mode.
    fn tls_mode(&self) -> Result<TlsMode, Refused> {
        match self.sslmode.as_deref().map(std::ffi::OsStr::to_str) {
            None | Some(Some("verify-full")) => Ok(TlsMode::VerifyFull),
            Some(Some("disable")) => Ok(TlsMode::Disable),
            Some(_) => Err(Refused::new(2, SSLMODE_BAD)),
        }
    }
}

/// A refused start: the exit code and the fixed text that `boardd`
/// prints.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) code: u8,
    pub(crate) text: String,
}

impl Refused {
    fn new(code: u8, text: impl Into<String>) -> Self {
        Self {
            code,
            text: text.into(),
        }
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Refused {}

/// The database URL text. `Debug` prints `<redacted>`.
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Why a file was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileFault {
    NotFound,
    PermissionDenied,
    Unreadable,
    NotRegular,
    /// A group or other permission bit is set.
    Accessible,
    TooLong,
    NotUtf8,
    /// The platform has no file permission check.
    #[cfg(not(unix))]
    Unsupported,
}

/// A refused URL source. The text names a variable and never a value or a
/// path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceError {
    /// Both the URL variable and its `_FILE` variable are set.
    BothSet {
        value: &'static str,
        file: &'static str,
    },
    /// Neither variable is set.
    NotSet {
        value: &'static str,
        file: &'static str,
    },
    /// The URL variable is not UTF-8.
    ValueNotUtf8 { var: &'static str },
    /// The file named by the `_FILE` variable is refused.
    File { var: &'static str, fault: FileFault },
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BothSet { value, file } => {
                write!(f, "{value} and {file} are both set; set only one")
            }
            Self::NotSet { value, file } => {
                write!(f, "the database URL is not set; set {file} or {value}")
            }
            Self::ValueNotUtf8 { var } => write!(f, "{var}: the value is not valid UTF-8"),
            Self::File { var, fault } => {
                let text = match fault {
                    FileFault::NotFound => "the file was not found",
                    FileFault::PermissionDenied => {
                        "the file could not be opened (permission denied)"
                    }
                    FileFault::Unreadable => "the file could not be read",
                    FileFault::NotRegular => "the path is not a regular file",
                    FileFault::Accessible => {
                        "the file must not be accessible by group or others (chmod 600)"
                    }
                    FileFault::TooLong => "the file is longer than 4097 bytes",
                    FileFault::NotUtf8 => "the file is not valid UTF-8",
                    #[cfg(not(unix))]
                    FileFault::Unsupported => "a URL file is not supported on this platform",
                };
                write!(f, "{var}: {text}")
            }
        }
    }
}

impl FileFault {
    fn from_kind(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::NotFound => Self::NotFound,
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            _ => Self::Unreadable,
        }
    }
}

/// The URL of `vars` from the process environment.
pub(crate) fn read_url(vars: &UrlVars) -> Result<Secret, SourceError> {
    url_from(
        vars,
        std::env::var_os(vars.value),
        std::env::var_os(vars.file),
    )
}

/// The URL from the two variable values: exactly one must be set.
fn url_from(
    vars: &UrlVars,
    value: Option<OsString>,
    file: Option<OsString>,
) -> Result<Secret, SourceError> {
    match (value, file) {
        (Some(_), Some(_)) => Err(SourceError::BothSet {
            value: vars.value,
            file: vars.file,
        }),
        (None, None) => Err(SourceError::NotSet {
            value: vars.value,
            file: vars.file,
        }),
        (Some(value), None) => value
            .into_string()
            .map(Secret)
            .map_err(|_| SourceError::ValueNotUtf8 { var: vars.value }),
        (None, Some(path)) => read_url_file(vars.file, &PathBuf::from(path)).map(Secret),
    }
}

/// The text of the URL file at `path`. The file is opened first,
/// without blocking and without a controlling terminal: a named pipe
/// with no writer fails with no wait. Then the opened handle is
/// checked: it must be a regular file with no group or other permission
/// bit (mode 0400 and 0600 pass). A symbolic link is followed. A file
/// of more than 4,097 bytes is refused.
#[cfg(unix)]
fn read_url_file(var: &'static str, path: &std::path::Path) -> Result<String, SourceError> {
    use nix::fcntl::OFlag;
    use std::io::Read as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let fault = |fault| SourceError::File { var, fault };
    let io_fault = |error: std::io::Error| fault(FileFault::from_kind(error.kind()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits())
        .open(path)
        .map_err(io_fault)?;
    let metadata = file.metadata().map_err(io_fault)?;
    if !metadata.is_file() {
        return Err(fault(FileFault::NotRegular));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(fault(FileFault::Accessible));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_fault)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(fault(FileFault::TooLong));
    }
    String::from_utf8(bytes).map_err(|_| fault(FileFault::NotUtf8))
}

#[cfg(not(unix))]
fn read_url_file(var: &'static str, _path: &std::path::Path) -> Result<String, SourceError> {
    Err(SourceError::File {
        var,
        fault: FileFault::Unsupported,
    })
}

/// The warning line for `mode`, when the mode is `disable`. The daemon logs
/// it as a `warn` event; `boardd migrate` prints it to stderr.
pub(crate) fn tls_off_warning(mode: TlsMode) -> Option<&'static str> {
    match mode {
        TlsMode::Disable => Some(TLS_OFF_WARNING),
        TlsMode::VerifyFull => None,
    }
}

/// The exit code of a failed migration: 2 for a schema name that is not
/// valid, 4 when the workspace refuses migration, 1 for every other failure.
/// The match names every variant: a new variant breaks the build.
pub(crate) fn migrate_exit_code(error: &MigrateError) -> u8 {
    match error {
        MigrateError::InvalidSchemaName => 2,
        MigrateError::SchemaMissing
        | MigrateError::SchemaNotEmpty
        | MigrateError::SchemaCorrupt
        | MigrateError::SchemaNotCurrent
        | MigrateError::Newer { .. }
        | MigrateError::VersionUnreadable => 4,
        MigrateError::UnsupportedServerVersion
        | MigrateError::UnsupportedEncoding
        | MigrateError::ParameterLogging
        | MigrateError::LockTimeout
        | MigrateError::LockEnded
        | MigrateError::Database { .. }
        | MigrateError::CommitOutcomeUnknown { .. } => 1,
    }
}

/// The store a start opens.
pub(crate) enum Backend {
    Sqlite,
    Postgres(PgStart),
}

/// The settings of a start on PostgreSQL.
pub(crate) struct PgStart {
    endpoint: Arc<Endpoint>,
    schema: String,
    expected: Option<StoreId>,
}

/// The backend of this start. A PostgreSQL start reads and checks
/// its settings here, before the run directory is locked: a refusal
/// leaves no file and no lock. The PostgreSQL options are raw text
/// before this call: a SQLite start never reads them.
pub(crate) fn backend(
    store: StoreArg,
    args: &DatabaseArgs,
    expected: Option<OsString>,
) -> Result<Backend, Refused> {
    match store {
        StoreArg::Sqlite => {
            // Presence only: the value is never read.
            if [RUNTIME_URL.value, RUNTIME_URL.file]
                .iter()
                .any(|name| std::env::var_os(name).is_some())
            {
                tracing::warn!("daemon.database_url_ignored: --store is sqlite");
            }
            Ok(Backend::Sqlite)
        }
        StoreArg::Postgres => {
            let schema = args.schema()?.to_owned();
            let mode = args.tls_mode()?;
            let expected = expected
                .map(|raw| {
                    raw.to_str()
                        .and_then(|text| text.parse::<StoreId>().ok())
                        .ok_or_else(|| Refused::new(2, STORE_ID_BAD))
                })
                .transpose()?;
            // Before the URL is read: the secret is
            // never in the memory of a process that a
            // same-user process can read.
            set_not_dumpable()?;
            let refuse = |text: &dyn fmt::Display| Refused::new(2, text.to_string());
            let url = read_url(&RUNTIME_URL).map_err(|error| refuse(&error))?;
            let endpoint = Endpoint::new(url.expose(), mode, args.ca_file.as_deref());
            drop(url);
            let endpoint = Arc::new(endpoint.map_err(|error| refuse(&error))?);
            // The lock and the store each choose a host: more than one
            // host can send them to different servers.
            if endpoint.host_count() > 1 {
                return Err(Refused::new(2, MULTI_HOST));
            }
            if let Some(warning) = tls_off_warning(mode) {
                tracing::warn!("daemon.database_tls_off: {warning}");
            }
            Ok(Backend::Postgres(PgStart {
                endpoint,
                schema,
                expected,
            }))
        }
    }
}

/// Linux: the process writes no core file and a same-user process
/// can not read its `/proc` files. Other systems have no such
/// switch.
#[cfg(target_os = "linux")]
pub(crate) fn set_not_dumpable() -> Result<(), Refused> {
    nix::sys::prctl::set_dumpable(false)
        .map_err(|_| Refused::new(1, "could not make the process non-dumpable"))
}

#[cfg(not(target_os = "linux"))]
#[expect(clippy::unnecessary_wraps, reason = "same signature as on Linux")]
fn set_not_dumpable() -> Result<(), Refused> {
    Ok(())
}

impl PgStart {
    pub(crate) fn schema(&self) -> &str {
        &self.schema
    }

    /// Takes the workspace lock, or refuses with exit 5 when another
    /// boardd has it. (`boardd migrate` uses exit 3 for the same case.
    /// For the daemon, exit 3 means that another boardd owns the data
    /// root.)
    pub(crate) async fn lock(&self) -> Result<WorkspaceLock, Refused> {
        let (endpoint, schema) = (Arc::clone(&self.endpoint), self.schema.clone());
        let (result, failure) = tokio::task::spawn_blocking(move || {
            (endpoint.lock_workspace(&schema), endpoint.last_failure())
        })
        .await
        .map_err(|_| Refused::new(1, "the lock task failed"))?;
        result.map_err(|error| match error {
            LockError::Held => Refused::new(
                5,
                format!(
                    "another boardd is serving workspace schema \"{}\" in this database \
                     (advisory lock held); stop it first; if it stopped without a clean \
                     exit, wait for the server to end its session (docs/postgres.md)",
                    self.schema
                ),
            ),
            LockError::InvalidSchemaName => Refused::new(2, error.to_string()),
            LockError::Connect(error) => refusal(&error, failure),
            LockError::Database => refusal(&RuntimeOpenError::Database, failure),
        })
    }

    /// Opens with the fence from the workspace lock.
    pub(crate) async fn open_with_fence(&self, fence: WriteFence) -> Result<PgStore, Refused> {
        let (endpoint, schema, expected) = (
            Arc::clone(&self.endpoint),
            self.schema.clone(),
            self.expected,
        );
        let (result, failure) = tokio::task::spawn_blocking(move || {
            (
                endpoint.open_store_with_fence(&schema, expected, fence),
                endpoint.last_failure(),
            )
        })
        .await
        .map_err(|_| Refused::new(1, "the open task failed"))?;
        result.map_err(|error| refusal(&error, failure))
    }
}

/// The refusal of a database fault, with the TLS class line when
/// the last handshake failed.
fn database_fault(error: &RuntimeOpenError, failure: Option<TlsFailure>) -> Refused {
    const DATABASE_FAULT: &str = "could not open the database: connection, authentication or server error; check the runtime URL, the role and the network";
    let tls = failure.map_or_else(String::new, |failure| {
        format!("\nboardd: TLS: {}", tls_line(failure))
    });
    if matches!(error, RuntimeOpenError::Database) {
        return Refused::new(1, format!("{DATABASE_FAULT}{tls}"));
    }
    Refused::new(1, format!("{error}{tls}"))
}

/// The exit code and text of a start that the open refuses. The match
/// names every variant: a new variant breaks the build.
fn refusal(error: &RuntimeOpenError, failure: Option<TlsFailure>) -> Refused {
    let (code, text) = match error {
        RuntimeOpenError::Older { found: 0 } => (
            4,
            "the workspace has no metadata: the schema name is wrong, or `boardd migrate` has not run for it".to_owned(),
        ),
        RuntimeOpenError::Older { found } => (
            4,
            format!(
                "the workspace schema is at version {found}; this boardd needs {CURRENT_VERSION}; \
                 run `boardd migrate` with the owner role, then start boardd again"
            ),
        ),
        RuntimeOpenError::Newer { found } => (
            4,
            format!(
                "the workspace schema is at version {found}, newer than this boardd supports \
                 ({CURRENT_VERSION}); upgrade boardd; never migrate down"
            ),
        ),
        RuntimeOpenError::StoreIdMismatch => (
            4,
            "the workspace store_id is not the one in --database-store-id; check the schema name and the pin".to_owned(),
        ),
        RuntimeOpenError::SchemaMissing => (
            4,
            "the workspace schema does not exist; check --database-schema, or create it as in docs/postgres.md".to_owned(),
        ),
        RuntimeOpenError::SchemaCorrupt => (
            4,
            "the workspace schema is incomplete or changed; do not run `boardd migrate`; recover it from a backup".to_owned(),
        ),
        RuntimeOpenError::VersionUnreadable => (
            4,
            "the workspace schema version is unreadable; do not run `boardd migrate`; recover it from a backup".to_owned(),
        ),
        RuntimeOpenError::PermissionDenied => (
            4,
            "the runtime role has no access to the workspace; see the grants in docs/postgres.md".to_owned(),
        ),
        RuntimeOpenError::ParameterLogging => (
            4,
            "the server can log bind values; set log_parameter_max_length and log_parameter_max_length_on_error to 0 for the runtime role (docs/postgres.md)".to_owned(),
        ),
        RuntimeOpenError::InvalidSchemaName => (2, error.to_string()),
        RuntimeOpenError::LockTimeout => (
            1,
            "a lock wait timed out (a migration may be running); start boardd again".to_owned(),
        ),
        RuntimeOpenError::UnsupportedServerVersion
        | RuntimeOpenError::UnsupportedEncoding
        | RuntimeOpenError::WorkspaceLockMismatch
        | RuntimeOpenError::AuthenticationFailed => (1, error.to_string()),
        RuntimeOpenError::Database | RuntimeOpenError::Unreachable => {
            return database_fault(error, failure);
        }
    };
    Refused::new(code, text)
}

/// The three output lines of a committed migration.
fn summary(schema: &str, outcome: &MigrateOutcome) -> String {
    let how = match outcome.from_version {
        0 => "created",
        from if from == CURRENT_VERSION => "already current",
        _ => "upgraded",
    };
    format!(
        "schema: {schema}\nstore_id: {}\nversion: {} -> {CURRENT_VERSION} ({how})\n",
        outcome.store_id, outcome.from_version
    )
}

/// Prints `boardd: <text>` to stderr and returns the exit code.
fn refuse(text: &dyn fmt::Display, code: u8) -> ExitCode {
    report(&format!("boardd: {text}"));
    ExitCode::from(code)
}

/// `boardd migrate`: reads the owner URL, takes the workspace lock,
/// migrates the workspace schema and prints the result. Starts no
/// daemon. A running boardd has the lock: exit 3.
pub(crate) async fn run_migrate(args: MigrateArgs) -> ExitCode {
    use std::io::Write as _;
    let MigrateArgs {
        database: args,
        print_grants,
    } = args;
    if let Some(role) = print_grants {
        let schema = match args.schema() {
            Ok(schema) => schema,
            Err(error) => return refuse(&error, error.code),
        };
        let sql = match role
            .to_str()
            .ok_or(GrantsError::RuntimeRole)
            .and_then(|role| runtime_grants_sql(schema, role))
        {
            Ok(sql) => sql,
            Err(error) => return refuse(&error, 2),
        };
        return match std::io::stdout().write_all(sql.as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => refuse(&"could not print runtime grants", 1),
        };
    }
    // Before the owner URL is read: the secret is never in the memory
    // of a process that a same-user process can read.
    if let Err(error) = set_not_dumpable() {
        return refuse(&error, error.code);
    }
    let schema = match args.schema() {
        Ok(schema) => schema.to_owned(),
        Err(error) => return refuse(&error, error.code),
    };
    let mode = match args.tls_mode() {
        Ok(mode) => mode,
        Err(error) => return refuse(&error, error.code),
    };
    let url = match read_url(&OWNER_URL) {
        Ok(url) => url,
        Err(error) => return refuse(&error, 2),
    };
    let endpoint = Endpoint::new(url.expose(), mode, args.ca_file.as_deref());
    drop(url);
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => return refuse(&error, 2),
    };
    if endpoint.host_count() > 1 {
        return refuse(&MULTI_HOST, 2);
    }
    if let Some(warning) = tls_off_warning(mode) {
        report(&format!("boardd: warning: {warning}"));
    }
    let name = schema.clone();
    // The lock and `migrate` block, and the driver starts its
    // own runtime. The lock is freed when the closure ends,
    // after the migration.
    let done = tokio::task::spawn_blocking(move || {
        let result = match endpoint.lock_workspace(&schema) {
            Ok(lock) => {
                report(
                    "boardd: warning: writers built before the per-write schema check \
                     (first release 0.1.0; pre-change unreleased 0.1.0 builds are not \
                     fenced) must stop before migrating",
                );
                endpoint
                    .migrate_watched(&schema, &lock)
                    .map_err(|error| Refused::new(migrate_exit_code(&error), error.to_string()))
            }
            Err(LockError::Held) => Err(Refused::new(
                3,
                "a boardd is serving this workspace; stop it first",
            )),
            Err(error @ LockError::InvalidSchemaName) => Err(Refused::new(2, error.to_string())),
            Err(LockError::Connect(error)) => Err(Refused::new(1, error.to_string())),
            Err(LockError::Database) => Err(Refused::new(1, "database error")),
        };
        (result, endpoint.last_failure())
    })
    .await;
    let Ok((result, failure)) = done else {
        return refuse(&"the migration task failed", 1);
    };
    match result {
        Ok(outcome) => {
            let _ = write!(std::io::stdout(), "{}", summary(&name, &outcome));
            ExitCode::SUCCESS
        }
        Err(error) => {
            let code = refuse(&error, error.code);
            if let Some(failure) = failure {
                report(&format!("boardd: TLS: {}", tls_line(failure)));
            }
            code
        }
    }
}

/// The TLS class line: the class text and what to check.
fn tls_line(failure: TlsFailure) -> String {
    let check = match failure {
        TlsFailure::Untrusted => "; check --database-ca-file",
        TlsFailure::NameMismatch => "; check the host in the database URL",
        TlsFailure::Expired | TlsFailure::Other => "",
    };
    format!("{failure}{check}")
}
