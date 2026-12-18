//! `boardd migrate`: where the database URL comes from, the options that are
//! not secret, the output and the exit codes.
//!
//! The URL is a secret. It is read from the environment only, never from an
//! argument: a URL variable holds the URL, or its `_FILE` variable holds the
//! path of a file that holds it. Every message here is fixed text. A message
//! names a variable, never a path, a value or the text of an `io::Error`.

use std::{ffi::OsString, fmt, path::PathBuf, process::ExitCode};

use board_store_postgres::{
    CURRENT_VERSION, Endpoint, LockError, MigrateError, MigrateOutcome, TlsFailure, TlsMode,
};

use crate::report;

/// The URL text is at most this many bytes.
const MAX_URL_BYTES: u64 = 4096;

/// A URL file is at most the URL and one line end.
const MAX_FILE_BYTES: u64 = MAX_URL_BYTES + 1;

/// The one warning line for TLS mode `disable`. It holds no value.
const TLS_OFF_WARNING: &str = "database TLS is off (loopback only)";

/// The usage line for every usage error that names no command.
pub(crate) const USAGE: &str = "boardd: usage: boardd [OPTIONS] [COMMAND]; run boardd --help for the options; database credentials come from the environment, never from arguments";

/// The usage line of `boardd migrate`, printed for every usage error.
pub(crate) const MIGRATE_USAGE: &str = "boardd: usage: boardd migrate --database-schema NAME [--database-sslmode MODE] [--database-ca-file PATH]; database credentials come from the environment, never from arguments";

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
#[expect(dead_code, reason = "the daemon start reads this pair")]
pub(crate) const RUNTIME_URL: UrlVars = UrlVars {
    value: "BOARD_DATABASE_URL",
    file: "BOARD_DATABASE_URL_FILE",
};

/// The options of a PostgreSQL command that are not secret.
#[derive(Debug, clap::Args)]
pub(crate) struct DatabaseArgs {
    /// The workspace schema: a plain lowercase identifier.
    #[arg(
        long = "database-schema",
        env = "BOARD_DATABASE_SCHEMA",
        hide_env_values = true,
        value_name = "NAME"
    )]
    schema: String,
    /// TLS mode: `verify-full` checks the certificate chain and the server
    /// name; `disable` is plain text and needs a loopback IP address or a
    /// Unix socket.
    #[arg(
        long = "database-sslmode",
        env = "BOARD_DATABASE_SSLMODE",
        hide_env_values = true,
        value_enum,
        default_value = "verify-full",
        value_name = "MODE"
    )]
    sslmode: SslModeArg,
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

/// The values of `--database-sslmode`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum SslModeArg {
    VerifyFull,
    Disable,
}

impl SslModeArg {
    fn tls_mode(self) -> TlsMode {
        match self {
            Self::VerifyFull => TlsMode::VerifyFull,
            Self::Disable => TlsMode::Disable,
        }
    }
}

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
        | MigrateError::Database { .. }
        | MigrateError::CommitOutcomeUnknown { .. } => 1,
    }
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
pub(crate) async fn run_migrate(args: DatabaseArgs) -> ExitCode {
    use std::io::Write as _;
    let url = match read_url(&OWNER_URL) {
        Ok(url) => url,
        Err(error) => return refuse(&error, 2),
    };
    let mode = args.sslmode.tls_mode();
    let endpoint = Endpoint::new(url.expose(), mode, args.ca_file.as_deref());
    drop(url);
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => return refuse(&error, 2),
    };
    if let Some(warning) = tls_off_warning(mode) {
        report(&format!("boardd: warning: {warning}"));
    }
    let schema = args.schema;
    let name = schema.clone();
    // The lock and `migrate` block, and the driver starts its
    // own runtime. The lock is freed when the closure ends,
    // after the migration.
    let done = tokio::task::spawn_blocking(move || {
        let result = match endpoint.lock_workspace(&schema) {
            Ok(_lock) => endpoint
                .migrate(&schema)
                .map_err(|error| Refused::new(migrate_exit_code(&error), error.to_string())),
            Err(LockError::Held) => Err(Refused::new(
                3,
                "a boardd is serving this workspace; stop it first",
            )),
            Err(error @ LockError::InvalidSchemaName) => Err(Refused::new(2, error.to_string())),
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
