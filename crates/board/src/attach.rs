//! CLI commands for file attachments and local-administrator backups.

use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

use anyhow::{Context as _, Result, anyhow, bail};
use board_client::{
    AttachmentDownload, AttachmentUploaded, Client, ClientError, Credential, UploadAttachment,
};
use board_core::{AttachmentId, AttachmentName, CommentBody, CommentId, IdempotencyKey, ItemRef};
use board_protocol::rpc::{
    AddCommentParams, BackupMethod, BackupParams, DeleteAttachmentMethod, DeleteAttachmentParams,
    DeliveryReportMethod, DeliveryReportParams, GetAttachmentMethod, GetAttachmentParams,
    ListAttachmentsMethod, ListAttachmentsParams,
};
use board_protocol::{ApiError, ErrorCode};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::{NamedTempFile, TempDir};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::args::{Admin, Attach, Command, Comment};
use crate::{App, OwnerGuard};

const UNKNOWN_UPLOAD_OUTCOME: &str = "The upload timed out. Its outcome is unknown. Read the current state first. If you retry a keyed upload, use the original key and arguments.";
const BACKUP_REQUEST_TIMEOUT: Duration = Duration::from_mins(5);

pub(crate) fn validate_command(command: &Command) -> Result<()> {
    match command {
        Command::Attach {
            command:
                Attach::Add {
                    files,
                    name,
                    content_type,
                    ..
                },
        } => {
            if (name.is_some() || content_type.is_some()) && files.len() != 1 {
                return Err(ApiError::invalid_request(
                    "--name and --type require exactly one file",
                )
                .into());
            }
            reject_multiple_stdin(files)?;
        }
        Command::Comment {
            command: Comment::Add {
                body, attachments, ..
            },
        } => {
            reject_multiple_stdin(attachments)?;
            if body == "-" && attachments.iter().any(|file| is_stdin(file)) {
                return Err(ApiError::invalid_request(
                    "--attach - cannot be used when the comment body also reads stdin",
                )
                .into());
            }
        }
        _ => {}
    }
    Ok(())
}

fn reject_multiple_stdin(files: &[PathBuf]) -> Result<()> {
    if files.iter().filter(|file| is_stdin(file)).count() > 1 {
        return Err(ApiError::invalid_request("only one '-' stdin file is allowed").into());
    }
    Ok(())
}

fn is_stdin(path: &Path) -> bool {
    path == Path::new("-")
}

pub(crate) fn child_key(parent: &IdempotencyKey, suffix: &str) -> Result<IdempotencyKey> {
    let derived = format!("{parent}/{suffix}");
    if derived.len() <= board_core::limits::MAX_IDEMPOTENCY_KEY_LEN {
        return Ok(IdempotencyKey::parse(&derived)?);
    }
    let digest = Sha256::digest(derived.as_bytes());
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        // Writing to a String cannot fail.
        let _ = write!(&mut encoded, "{byte:02x}");
    }
    Ok(IdempotencyKey::parse(&format!("h-{encoded}"))?)
}

fn ensure_feature(client: &Client) -> Result<()> {
    if !client.welcome().manifest.has_feature("attachments") {
        return Err(ApiError::unsupported(
            "the daemon does not support attachments; update and restart boardd to enable the attachments feature",
        )
        .into());
    }
    Ok(())
}

fn max_attachment_bytes(client: &Client) -> u64 {
    client.welcome().manifest.limits.map_or(
        board_core::limits::ATTACHMENT_MAX_BYTES_DEFAULT,
        |limits| {
            limits
                .attachment_max_bytes
                .unwrap_or(board_core::limits::ATTACHMENT_MAX_BYTES_DEFAULT)
        },
    )
}

fn too_large(limit: u64) -> ApiError {
    ApiError::with_details(
        ErrorCode::InvalidRequest,
        format!("attachment exceeds the maximum size of {limit} bytes"),
        Some(json!({"reason": "too_large", "limit": limit})),
        false,
    )
}

struct StdinSpool {
    _directory: TempDir,
    path: PathBuf,
    length: u64,
}

impl StdinSpool {
    async fn cleanup(self) -> Result<()> {
        tokio::task::spawn_blocking(move || drop(self))
            .await
            .context("remove stdin spool task")?;
        Ok(())
    }
}

async fn finish_with_spool<T>(result: Result<T>, spool: Option<StdinSpool>) -> Result<T> {
    let cleanup = match spool {
        Some(spool) => spool.cleanup().await,
        None => Ok(()),
    };
    match result {
        Ok(value) => {
            cleanup?;
            Ok(value)
        }
        Err(error) => match cleanup {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(error.context(format!(
                "failed to remove the private stdin spool: {cleanup_error:#}"
            ))),
        },
    }
}

async fn spool_stdin(limit: u64) -> Result<StdinSpool> {
    tokio::task::spawn_blocking(move || -> Result<StdinSpool> {
        let directory = tempfile::tempdir()?;
        #[cfg(unix)]
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        let path = directory.path().join("stdin");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path)?;
        let mut input = std::io::stdin().lock();
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut length = 0_u64;
        loop {
            let remaining = limit.saturating_sub(length).saturating_add(1);
            let requested =
                usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
            let count = input.read(&mut buffer[..requested])?;
            if count == 0 {
                break;
            }
            length = length.saturating_add(count as u64);
            if length > limit {
                return Err(too_large(limit).into());
            }
            file.write_all(&buffer[..count])?;
        }
        file.sync_all()?;
        Ok(StdinSpool {
            _directory: directory,
            path,
            length,
        })
    })
    .await
    .context("stdin spool task")?
}

enum UploadOutcome {
    Success {
        label: String,
        result: AttachmentUploaded,
    },
    Failure {
        file: String,
        label: String,
        error: ApiError,
        exit_code: u8,
    },
}

#[derive(Clone)]
enum OwnerCheck {
    Any,
    Unowned,
    Agent(String),
}

impl OwnerCheck {
    #[allow(
        clippy::option_option,
        reason = "The RPC wire type distinguishes no precondition from if-unowned."
    )]
    fn from_rpc(value: Option<Option<String>>) -> Self {
        match value {
            None => Self::Any,
            Some(None) => Self::Unowned,
            Some(Some(agent)) => Self::Agent(agent),
        }
    }

    #[allow(
        clippy::option_option,
        reason = "The RPC wire type distinguishes no precondition from if-unowned."
    )]
    fn to_rpc(&self) -> Option<Option<String>> {
        match self {
            Self::Any => None,
            Self::Unowned => Some(None),
            Self::Agent(agent) => Some(Some(agent.clone())),
        }
    }
}

struct UploadBatch<'a> {
    client: &'a Client,
    item: &'a ItemRef,
    comment: Option<CommentId>,
    owner: OwnerCheck,
    parent_key: Option<&'a IdempotencyKey>,
    limit: u64,
    spool: Option<&'a StdinSpool>,
}

impl UploadOutcome {
    fn label(&self) -> &str {
        match self {
            Self::Success { label, .. } | Self::Failure { label, .. } => label,
        }
    }
}

impl UploadBatch<'_> {
    async fn upload_files(
        &self,
        files: &[PathBuf],
        name: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<Vec<UploadOutcome>> {
        let mut outcomes = Vec::with_capacity(files.len());
        for (index, path) in files.iter().enumerate() {
            let file = path.to_string_lossy().into_owned();
            let label = if is_stdin(path) {
                "stdin".to_owned()
            } else {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| file.clone())
            };
            let key = self
                .parent_key
                .map(|parent| child_key(parent, &format!("a{}", index + 1)))
                .transpose()?;
            let name = name.unwrap_or_else(|| default_name(path));
            let content_type = content_type.or_else(|| type_for_name(name));
            let result = self.upload_one(path, name, content_type, key).await;
            outcomes.push(match result {
                Ok(result) => UploadOutcome::Success { label, result },
                Err(error) => {
                    let api = api_error(&error, "attach");
                    let code = crate::error_exit_code(&error, &api, "attach", false) as u8;
                    UploadOutcome::Failure {
                        file,
                        label,
                        error: api,
                        exit_code: code,
                    }
                }
            });
        }
        Ok(outcomes)
    }

    async fn upload_one(
        &self,
        path: &Path,
        name: &str,
        content_type: Option<&str>,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<AttachmentUploaded> {
        let (body, content_length) = if is_stdin(path) {
            let spool = self.spool.context("stdin attachment was not spooled")?;
            (
                tokio::fs::File::open(&spool.path)
                    .await
                    .context("open spooled stdin")?,
                spool.length,
            )
        } else {
            let file = tokio::fs::File::open(path)
                .await
                .with_context(|| format!("open attachment {}", path.display()))?;
            let metadata = file.metadata().await?;
            if !metadata.is_file() {
                return Err(ApiError::invalid_request(format!(
                    "attachment {} is not a regular file",
                    path.display()
                ))
                .into());
            }
            if metadata.len() > self.limit {
                return Err(too_large(self.limit).into());
            }
            (file, metadata.len())
        };
        if content_length > self.limit {
            return Err(too_large(self.limit).into());
        }
        let result = self
            .client
            .upload_attachment(
                UploadAttachment {
                    item: self.item.clone(),
                    comment: self.comment,
                    name: name.to_owned(),
                    content_type: content_type.map(str::to_owned),
                    content_length: Some(content_length),
                    idempotency_key,
                    if_owner: self.owner.to_rpc(),
                },
                body,
            )
            .await?;
        Ok(result)
    }
}

/// The Content-Type declared for a file given without `--type`: the usual
/// text types by the attachment name's extension, so markdown is stored as
/// markdown. Anything else is left to the daemon's sniffer,
/// which refuses a declaration the bytes contradict.
fn type_for_name(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    match extension.to_ascii_lowercase().as_str() {
        "md" | "markdown" => Some("text/markdown"),
        "txt" => Some("text/plain"),
        "log" => Some("text/x-log"),
        "csv" => Some("text/csv"),
        _ => None,
    }
}

fn default_name(path: &Path) -> &str {
    if is_stdin(path) {
        "attachment"
    } else {
        path.file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("attachment")
    }
}

fn api_error(error: &anyhow::Error, context: &str) -> ApiError {
    if let Some(api) = error.downcast_ref::<ApiError>() {
        return api.clone();
    }
    if let Some(client) = error.downcast_ref::<ClientError>() {
        return match client {
            ClientError::Api(api) => api.clone(),
            ClientError::Timeout { method, .. } => ApiError::with_details(
                ErrorCode::Timeout,
                UNKNOWN_UPLOAD_OUTCOME,
                Some(json!({"outcome": "unknown", "method": method})),
                crate::unconfirmed_retryable(client),
            ),
            ClientError::ResponseLost { method, .. } => ApiError::with_details(
                ErrorCode::Unavailable,
                crate::LOST_RESPONSE_MESSAGE,
                Some(json!({"outcome": "unknown", "method": method})),
                crate::unconfirmed_retryable(client),
            ),
            ClientError::Unauthorized => ApiError::unauthorized(client.to_string()),
            ClientError::Forbidden => ApiError::forbidden(client.to_string()),
            ClientError::Unsupported(message) => ApiError::unsupported(message.clone()),
            ClientError::NotRunning => ApiError::unavailable(client.to_string(), false),
            // Nothing went out, so a retry cannot apply the upload twice.
            ClientError::NotSent(_) => ApiError::unavailable(format!("{context}: {error:#}"), true),
            _ => ApiError::unavailable(format!("{context}: {error:#}"), false),
        };
    }
    if error.downcast_ref::<board_core::CoreError>().is_some() {
        ApiError::invalid_request(format!("{context}: {error:#}"))
    } else {
        ApiError::unavailable(format!("{context}: {error:#}"), false)
    }
}

fn attachment_result(client: &Client, mut value: Value) -> Value {
    if !client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ATTACHMENT_PATHS)
    {
        if let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) {
            for item in items.iter_mut().filter_map(Value::as_object_mut) {
                item.remove("path");
            }
        } else if let Some(file) = value.get_mut("attachment").and_then(Value::as_object_mut) {
            file.remove("path");
        }
    }
    value
}

fn display_name(file: &Value) -> &str {
    file["path"]
        .as_str()
        .or_else(|| file["name"].as_str())
        .unwrap_or("attachment")
}

fn upload_values(
    client: &Client,
    outcomes: &[UploadOutcome],
) -> Result<(Vec<Value>, Vec<Value>, Option<u8>)> {
    let mut successes = Vec::new();
    let mut failures = Vec::new();
    let mut first_error = None;
    for outcome in outcomes {
        match outcome {
            UploadOutcome::Success { result, .. } => {
                successes.push(attachment_result(client, serde_json::to_value(result)?));
            }
            UploadOutcome::Failure {
                file,
                error,
                exit_code,
                ..
            } => {
                if first_error.is_none() {
                    first_error = Some(*exit_code);
                }
                failures.push(json!({"file": file, "error": error}));
            }
        }
    }
    Ok((successes, failures, first_error))
}

fn print_upload_lines(outcomes: &[UploadOutcome]) {
    for outcome in outcomes {
        match outcome {
            UploadOutcome::Success { result, .. } => println!(
                "attached {} ({}, {}) as {}",
                outcome.label(),
                format_size(result.attachment.size),
                result.attachment.content_type,
                result.attachment.id
            ),
            UploadOutcome::Failure { error, .. } => {
                println!("failed {}: {}", outcome.label(), error.message);
            }
        }
    }
}

fn format_size(size: u64) -> String {
    if size < 1024 {
        format!("{size} B")
    } else if size < 1024 * 1024 {
        format_binary_size(size, 1024, "KiB")
    } else if size < 1024 * 1024 * 1024 {
        format_binary_size(size, 1024 * 1024, "MiB")
    } else {
        format_binary_size(size, 1024 * 1024 * 1024, "GiB")
    }
}

fn format_binary_size(size: u64, divisor: u64, unit: &str) -> String {
    let tenths = (u128::from(size) * 10 + u128::from(divisor) / 2) / u128::from(divisor);
    format!("{}.{:01} {unit}", tenths / 10, tenths % 10)
}

pub(crate) async fn run(app: &App, client: &Client, command: Attach) -> Result<u8> {
    ensure_feature(client)?;
    match command {
        Attach::Add {
            item,
            files,
            comment,
            name,
            content_type,
            owner_guard,
        } => {
            let item = app.item(&item)?;
            let owner = crate::owner_precondition(client, owner_guard)
                .await?
                .map(|owner| owner.map(|agent| agent.to_string()));
            let spool = if files.iter().any(|file| is_stdin(file)) {
                Some(spool_stdin(max_attachment_bytes(client)).await?)
            } else {
                None
            };
            let outcomes = {
                let batch = UploadBatch {
                    client,
                    item: &item,
                    comment,
                    owner: OwnerCheck::from_rpc(owner),
                    parent_key: app.parent_idempotency_key.as_ref(),
                    limit: max_attachment_bytes(client),
                    spool: spool.as_ref(),
                };
                batch
                    .upload_files(&files, name.as_deref(), content_type.as_deref())
                    .await
            };
            let outcomes = finish_with_spool(outcomes, spool).await?;
            let (successes, failures, code) = upload_values(client, &outcomes)?;
            if app.json {
                if files.len() == 1 && failures.is_empty() {
                    println!("{}", serde_json::to_string(&successes[0])?);
                } else {
                    println!(
                        "{}",
                        serde_json::to_string(&json!({
                            "attachments": successes,
                            "failed": failures,
                        }))?
                    );
                }
            } else {
                print_upload_lines(&outcomes);
            }
            Ok(code.unwrap_or(0))
        }
        Attach::List {
            item,
            comment,
            page,
        } => {
            let value = crate::value::<ListAttachmentsMethod>(
                client,
                ListAttachmentsParams {
                    item: app.item(&item)?,
                    comment,
                    limit: page.limit,
                    after: page.after.map(board_core::PageToken),
                },
            )
            .await?;
            let value = attachment_result(client, value);
            if app.json {
                println!("{}", serde_json::to_string(&value)?);
            } else {
                print_attachment_page(&value);
            }
            Ok(0)
        }
        Attach::Get { attachment, output } => get(app, client, attachment, output).await,
        Attach::Rm {
            attachment,
            if_owner,
        } => {
            let if_owner = crate::owner_precondition(
                client,
                OwnerGuard {
                    if_owner,
                    if_unowned: false,
                },
            )
            .await?;
            let value = crate::value::<DeleteAttachmentMethod>(
                client,
                DeleteAttachmentParams {
                    attachment,
                    if_owner,
                },
            )
            .await?;
            let value = attachment_result(client, value);
            if app.json {
                println!("{}", serde_json::to_string(&value)?);
            } else {
                println!(
                    "removed {} ({})",
                    display_name(&value["attachment"]),
                    value["attachment"]["id"].as_str().unwrap_or("")
                );
            }
            Ok(0)
        }
    }
}

fn print_attachment_page(value: &Value) {
    println!("ID\tNAME\tSIZE\tTYPE\tUPLOADER\tON\tTIME");
    if let Some(items) = value["items"].as_array() {
        for item in items {
            let location = item["comment_id"]
                .as_str()
                .map_or_else(|| "item".to_owned(), |id| format!("comment {id}"));
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                item["id"].as_str().unwrap_or(""),
                display_name(item),
                format_size(item["size"].as_u64().unwrap_or(0)),
                item["content_type"]
                    .as_str()
                    .unwrap_or("application/octet-stream"),
                item["uploader"]["name"].as_str().unwrap_or(""),
                location,
                item["created_at"].as_i64().map_or_else(
                    || item["created_at"].to_string(),
                    |millis| millis.to_string()
                )
            );
        }
    }
    if let Some(next) = value["next"].as_str() {
        println!("next: --after {}", crate::output::shell_quote(next));
    }
}

enum GetTarget {
    Stdout,
    File { path: PathBuf, automatic: bool },
}

fn get_target(output: Option<PathBuf>, attachment_name: &AttachmentName) -> GetTarget {
    match output {
        Some(path) if is_stdin(&path) => GetTarget::Stdout,
        Some(path) => GetTarget::File {
            path,
            automatic: false,
        },
        None if std::io::stdout().is_terminal() => {
            let name = attachment_name.download_name();
            let name = if let Some(rest) = name.as_str().strip_prefix('.') {
                format!("_{rest}")
            } else {
                name.into_string()
            };
            #[cfg(windows)]
            let name = name.replace(':', "_");
            GetTarget::File {
                path: PathBuf::from(".").join(name),
                automatic: true,
            }
        }
        None => GetTarget::Stdout,
    }
}

async fn get(
    app: &App,
    client: &Client,
    attachment: AttachmentId,
    output: Option<PathBuf>,
) -> Result<u8> {
    ensure_feature(client)?;
    // A metadata read is needed only for JSON output. The bytes still come
    // from the client's streaming API, which validates the response headers.
    let writes_to_file = output.as_deref().is_some_and(|path| !is_stdin(path))
        || (output.is_none() && std::io::stdout().is_terminal());
    let metadata = if app.json && writes_to_file {
        let value =
            crate::value::<GetAttachmentMethod>(client, GetAttachmentParams { attachment }).await?;
        Some(attachment_result(client, value))
    } else {
        None
    };
    let mut download = client
        .download_attachment(attachment)
        .await
        .map_err(|error| crate::read_reply_error("attach", error))?;
    let target = get_target(output, &download.attachment.name);
    if let GetTarget::File { path, .. } = &target
        && tokio::fs::try_exists(path).await?
    {
        return Err(ApiError::invalid_request(format!(
            "refusing to overwrite existing file {}",
            path.display()
        ))
        .into());
    }
    match target {
        GetTarget::Stdout => {
            let temporary = create_temp_file(None).await?;
            if let Err(error) = stage_download(&mut download, &temporary).await {
                return Err(error_after_temp_cleanup(error, temporary).await);
            }
            tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
                let mut input = temporary.reopen()?;
                input.seek(SeekFrom::Start(0))?;
                let mut stdout = std::io::stdout().lock();
                crate::check_stdout(std::io::copy(&mut input, &mut stdout))
            })
            .await
            .context("stdout download task")??;
        }
        GetTarget::File { path, automatic } => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let temporary = create_temp_file(Some(parent))
                .await
                .with_context(|| format!("create temporary download beside {}", path.display()))?;
            if let Err(error) = stage_download(&mut download, &temporary).await {
                return Err(error_after_temp_cleanup(error, temporary).await);
            }
            let publish_path = path.clone();
            tokio::task::spawn_blocking(move || {
                temporary
                    .persist_noclobber(&publish_path)
                    .map(|_| ())
                    .map_err(|error| {
                        anyhow!(
                            "cannot publish download to {} without overwriting: {}",
                            publish_path.display(),
                            error.error
                        )
                    })
            })
            .await
            .context("publish staged download task")??;
            if app.json {
                if let Some(metadata) = metadata {
                    println!("{}", serde_json::to_string(&metadata)?);
                }
            } else if automatic {
                println!("{}", path.display());
            } else {
                println!("saved {}", path.display());
            }
        }
    }
    Ok(0)
}

async fn create_temp_file(directory: Option<PathBuf>) -> Result<NamedTempFile> {
    tokio::task::spawn_blocking(move || match directory {
        Some(directory) => NamedTempFile::new_in(directory),
        None => NamedTempFile::new(),
    })
    .await
    .context("create temporary file task")?
    .context("create temporary file")
}

async fn remove_temp_file(temporary: NamedTempFile) -> Result<()> {
    tokio::task::spawn_blocking(move || temporary.close())
        .await
        .context("remove temporary file task")??;
    Ok(())
}

async fn error_after_temp_cleanup(error: anyhow::Error, temporary: NamedTempFile) -> anyhow::Error {
    match remove_temp_file(temporary).await {
        Ok(()) => error,
        Err(cleanup_error) => {
            let note = format!("also failed to remove the partial download: {cleanup_error:#}");
            // The CLI prints an API error's own message, not the context around it.
            match error.downcast::<ApiError>() {
                Ok(mut api) => {
                    api.message = format!("{}; {note}", api.message);
                    api.into()
                }
                Err(error) => error.context(note),
            }
        }
    }
}

async fn stage_download(
    download: &mut AttachmentDownload,
    temporary: &NamedTempFile,
) -> Result<u64> {
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(temporary.path())
        .await?;
    let mut bytes = 0_u64;
    let mut hasher = Sha256::new();
    // On the heap: a 64 KiB array would make every future awaiting this one large.
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = download.reader.read(&mut buffer).await.map_err(|error| {
            let error = anyhow::Error::new(error);
            ApiError::unavailable(format!("attach: {error:#}"), true)
        })?;
        if read == 0 {
            break;
        }
        bytes = bytes
            .checked_add(read as u64)
            .ok_or_else(|| anyhow!("download byte count exceeded the supported range"))?;
        output.write_all(&buffer[..read]).await?;
        hasher.update(&buffer[..read]);
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    let mut sha256 = String::with_capacity(64);
    for byte in hasher.finalize() {
        // Writing to a String cannot fail.
        let _ = write!(&mut sha256, "{byte:02x}");
    }
    let hash_matches = sha256 == download.attachment.sha256.as_str();
    if bytes != download.content_length || bytes != download.attachment.size {
        bail!(
            "download byte count mismatch: expected {} bytes, received {bytes}",
            download.content_length
        );
    }
    if !hash_matches {
        bail!(
            "download SHA-256 mismatch: expected {}, received {sha256}",
            download.attachment.sha256.as_str()
        );
    }
    Ok(bytes)
}

pub(crate) async fn comment_add(app: &App, client: &Client, command: Comment) -> Result<u8> {
    let Comment::Add {
        item,
        body,
        reply_to,
        if_version,
        mentions_members_only,
        progress,
        owner_guard,
        attachments,
    } = command
    else {
        bail!("comment attachment handler received a non-add command")
    };
    ensure_feature(client)?;
    let item_ref = app.item(&item)?;
    let comment_body = CommentBody::parse(&crate::body(body).await?)?;
    let if_owner = crate::owner_precondition(client, owner_guard).await?;
    let upload_owner = OwnerCheck::from_rpc(
        if_owner
            .as_ref()
            .map(|owner| owner.as_ref().map(ToString::to_string)),
    );
    let spool = if attachments.iter().any(|file| is_stdin(file)) {
        Some(spool_stdin(max_attachment_bytes(client)).await?)
    } else {
        None
    };
    let result = async {
        let params = AddCommentParams {
            item: item_ref.clone(),
            body: comment_body,
            kind: Some(if progress {
                board_core::CommentKind::Progress
            } else {
                board_core::CommentKind::Comment
            }),
            reply_to,
            if_version,
            if_owner,
            mentions_members_only,
            clear_wait: None,
        };
        let comment = crate::add_comment(client, params).await?;
        let batch = UploadBatch {
            client,
            item: &item_ref,
            comment: Some(comment.comment.id),
            owner: upload_owner,
            parent_key: app.parent_idempotency_key.as_ref(),
            limit: max_attachment_bytes(client),
            spool: spool.as_ref(),
        };
        let outcomes = batch.upload_files(&attachments, None, None).await?;
        Ok::<_, anyhow::Error>((comment, outcomes))
    }
    .await;
    let (comment, outcomes) = finish_with_spool(result, spool).await?;
    let (successes, failures, code) = upload_values(client, &outcomes)?;
    let mut value = serde_json::to_value(&comment)?;
    let result = value
        .as_object_mut()
        .context("comment result is not a JSON object")?;
    result.insert("attachments".to_owned(), json!(successes));
    result.insert("failed".to_owned(), json!(failures));
    if app.json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        let comment_value = serde_json::to_value(&comment)?;
        crate::output::render(client, &comment_value, "commented").await;
        print_upload_lines(&outcomes);
    }
    Ok(code.unwrap_or(0))
}

pub(crate) async fn admin(app: &App, command: Admin) -> Result<u8> {
    match command {
        Admin::Backup { dir } => {
            let dir = if dir.is_absolute() {
                dir
            } else {
                std::env::current_dir()?.join(dir)
            };
            let dir_text = dir.to_str().ok_or_else(|| {
                ApiError::invalid_request("backup directory path must be valid UTF-8")
            })?;
            let dir_text = dir_text.to_owned();
            let mut options = app.options(true, Credential::LocalAdmin);
            options.request_timeout = app.request_timeout.unwrap_or(BACKUP_REQUEST_TIMEOUT);
            let client = Client::connect(options).await?;
            let value = crate::value::<BackupMethod>(
                &client,
                BackupParams {
                    dir: dir_text.clone(),
                },
            )
            .await?;
            if app.json {
                println!("{}", serde_json::to_string(&value)?);
            } else {
                println!(
                    "backed up {} ({} attachments, {})",
                    value["dir"].as_str().unwrap_or(&dir_text),
                    value["attachments"].as_u64().unwrap_or(0),
                    format_size(value["bytes"].as_u64().unwrap_or(0))
                );
            }
            Ok(0)
        }
        Admin::DeliveryReport { board, since } => {
            let client = app.connect(true).await?;
            let report = crate::value::<DeliveryReportMethod>(
                &client,
                DeliveryReportParams { board, since },
            )
            .await?;
            if app.json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                let report: board_core::DeliveryReport = serde_json::from_value(report)?;
                println!(
                    "{:<26} {:<10} {:>8} {:>9} {:>8}",
                    "topic", "urgency", "notices", "with_item", "acted"
                );
                for row in &report.rows {
                    println!(
                        "{:<26} {:<10} {:>8} {:>9} {:>8}",
                        row.topic.map_or("direct", board_core::Topic::as_str),
                        row.urgency.map_or("-", board_core::Urgency::as_str),
                        row.notices,
                        row.with_item,
                        row.acted
                    );
                }
                println!(
                    "acted = a write by the recipient on the same item within {}s",
                    report.acted_window_secs
                );
            }
            Ok(0)
        }
    }
}
