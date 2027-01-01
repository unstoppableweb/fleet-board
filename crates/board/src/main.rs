//! `board`: the fleet-board CLI for agents and scripts (ARCHITECTURE §8.1).
macro_rules! print {
    ($($a:tt)*) => { crate::write_stdio(false, format_args!($($a)*)) };
}
macro_rules! println {
    ($($a:tt)*) => { crate::write_stdio(false, format_args!("{}\n", format_args!($($a)*))) };
}
macro_rules! eprintln {
    ($($a:tt)*) => { crate::write_stdio(true, format_args!("{}\n", format_args!($($a)*))) };
}

mod answer;
mod args;
mod attach;
mod compact;
mod delivery;
mod filter;
mod hook;
mod identity;
mod inbox;
mod mcp;
mod output;
mod query;
mod wait;
mod wiki;

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use board_client::{Client, ClientError, ClientEvent, ConnectOptions, Credential};
use board_core::{
    AgentKind, AgentLookup, AgentName, AgentRef, BoardRef, BoardWatchLevel, CommentBody,
    CommentKind, ConflictReason, CoreError, Description, FieldFilter, Instructions, ItemKind,
    ItemRef, MilestoneId, MilestoneName, StatusCategory, StatusMessage, StatusName, WaitAnswer,
    WaitQuestion, WaitingQuestion,
};
use board_protocol::rpc;
use board_protocol::rpc::{
    ActivityMethod, ActivityParams, AddCommentMethod, AddCommentParams, AddMemberMethod,
    AddMemberParams, AddSubscribersMethod, AddSubscribersParams, AnswerWaitMethod,
    AnswerWaitParams, ClaimItemMethod, ClaimItemParams, ClaimNextTaskMethod, ClaimNextTaskParams,
    ClearWaitingMethod, ClearWaitingParams, CreateBoardMethod, CreateBoardParams, CreateItemMethod,
    CreateItemParams, CreateLabelMethod, CreateLabelParams, CreateProjectMilestoneMethod,
    CreateProjectMilestoneParams, CreateStatusMethod, CreateStatusParams, DaemonStatusMethod,
    DaemonStatusParams, DeleteBoardMethod, DeleteBoardParams, DeleteItemMethod, DeleteItemParams,
    DeleteLabelMethod, DeleteLabelParams, DeleteProjectMilestoneMethod,
    DeleteProjectMilestoneParams, DeleteStatusMethod, DeleteStatusParams, DisableAgentMethod,
    DisableAgentParams, FindItemsMethod, FindItemsParams, GetAgentMethod, GetAgentParams,
    GetBoardMethod, GetBoardParams, GetBoardViewMethod, GetBoardViewParams,
    GetDescriptionRevisionMethod, GetDescriptionRevisionParams, GetItemMethod, GetItemParams,
    GetUnifiedColumnMethod, GetUnifiedColumnParams, HeartbeatItemMethod, HeartbeatItemParams,
    ItemHistoryMethod, ItemHistoryParams, JoinBoardMethod, JoinBoardParams, LeaveBoardMethod,
    LeaveBoardParams, ListAgentsMethod, ListAgentsParams, ListBoardWatchesMethod,
    ListBoardWatchesParams, ListBoardsMethod, ListBoardsParams, ListCommentsMethod,
    ListCommentsParams, ListItemsMethod, ListItemsParams, ListLabelsMethod, ListLabelsParams,
    ListMembersMethod, ListMembersParams, ListProjectMilestonesMethod, ListProjectMilestonesParams,
    ListStatusesMethod, ListStatusesParams, MarkDuplicateMethod, MarkDuplicateParams,
    MentionsOfMethod, MentionsOfParams, Method, MoveItemBoardMethod, MoveItemBoardParams,
    MoveItemMethod, MoveItemParams, MoveToParam, NewStatusParam, PositionParam,
    PurgeDescriptionRevisionsMethod, PurgeDescriptionRevisionsParams, ReactivateWaitMethod,
    ReactivateWaitParams, RegisterAgentMethod, RegisterAgentParams, RelateItemsMethod,
    RelateItemsParams, ReleaseBoardAliasMethod, ReleaseBoardAliasParams, ReleaseItemMethod,
    ReleaseItemParams, RemoveMemberMethod, RemoveMemberParams, RemoveSubscribersMethod,
    RemoveSubscribersParams, RenameProjectMilestoneMethod, RenameProjectMilestoneParams,
    ReopenThreadMethod, ReopenThreadParams, ReorderProjectMilestonesMethod,
    ReorderProjectMilestonesParams, ReorderStatusesMethod, ReorderStatusesParams,
    RepointFleetChannelMethod, RepointFleetChannelParams, ResolveThreadMethod, ResolveThreadParams,
    RotateAgentTokenMethod, RotateAgentTokenParams, SetMemberRoleMethod, SetMemberRoleParams,
    SetOwnerMethod, SetOwnerParams, SetTaskMilestoneMethod, SetTaskMilestoneParams,
    SetWaitingMethod, SetWaitingParams, ShutdownMethod, ShutdownParams, UnrelateItemsMethod,
    UnwatchBoardMethod, UnwatchBoardParams, UpdateAgentMethod, UpdateAgentParams,
    UpdateBoardMethod, UpdateBoardParams, UpdateItemMethod, UpdateItemParams, UpdateLabelMethod,
    UpdateLabelParams, UpdateStatusMethod, UpdateStatusParams, WatchBoardMethod, WatchBoardParams,
    WhoamiMethod, WhoamiParams,
};
use board_protocol::{ApiError, ErrorCode};
use clap::CommandFactory as _;
use futures::StreamExt as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use args::{
    Agent, AgentLookupOrMe, Board, BoardAlias, Cli, Command, Comment, Daemon, Dep, Item, Label,
    Milestone, OwnerGuard, Status, Task,
};

const UNKNOWN_OUTCOME_MESSAGE: &str = "The request timed out. Its outcome is unknown. Read the current state first. If you retry a keyed write, use the original key and arguments.";
const LOST_RESPONSE_MESSAGE: &str = "The connection closed after the request was sent. Its outcome is unknown. Read the current state first. If you retry a keyed write, use the original key and arguments.";

static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);

fn check_stdout<T>(result: std::io::Result<T>) -> std::io::Result<bool> {
    if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe) {
        STDOUT_CLOSED.store(true, Ordering::Relaxed);
        return Ok(true);
    }
    result.map(|_| STDOUT_CLOSED.load(Ordering::Relaxed))
}

fn write_stdio(stderr: bool, args: std::fmt::Arguments<'_>) {
    if stderr {
        if let Err(e) = std::io::stderr().lock().write_fmt(args)
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            panic!("failed printing to stderr: {e}");
        }
    } else if !STDOUT_CLOSED.load(Ordering::Relaxed) {
        let _ = check_stdout(std::io::stdout().lock().write_fmt(args))
            .unwrap_or_else(|e| panic!("failed printing to stdout: {e}"));
    }
}

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
enum ErrorExitCode {
    Other = 1,
    DaemonNotRunning = 3,
    Conflict = 4,
    NotFound = 5,
    Identity = 7,
    BoardPrerequisite = 8,
    UnknownOutcome = 9,
    Usage = 64,
}

impl ErrorExitCode {
    fn process_code(self) -> ExitCode {
        ExitCode::from(self as u8)
    }
}

#[derive(Debug)]
struct App {
    json: bool,
    home: PathBuf,
    agent: Option<AgentName>,
    boards: Vec<BoardRef>,
    /// `boards` were given with `-b`/`--board`, not only through `BOARD_SLUG`.
    board_explicit: bool,
    idempotency_key: Option<board_core::IdempotencyKey>,
    parent_idempotency_key: Option<board_core::IdempotencyKey>,
    request_timeout: Option<Duration>,
    unread: board_client::UnreadCount,
}

impl App {
    fn board(&self) -> Result<BoardRef> {
        self.boards
            .last()
            .cloned()
            .ok_or_else(|| ApiError::invalid_request("provide -b/--board or BOARD_SLUG").into())
    }

    fn item(&self, raw: &str) -> Result<ItemRef> {
        Ok(ItemRef::parse_with_default(raw, self.boards.last())?)
    }

    fn optional_item(&self, raw: Option<&str>) -> Result<Option<ItemRef>> {
        raw.map(|s| self.item(s)).transpose()
    }

    fn options(&self, autostart: bool, credential: Credential) -> ConnectOptions {
        let mut options = ConnectOptions {
            autostart,
            credential,
            idempotency_key: self.idempotency_key.clone(),
            unread: self.unread.clone(),
            surface: Some(board_core::Surface::Cli),
            client_session: identity::env_client_session(),
            in_session: identity::in_agent_session(),
            identity_selected: identity_supplied(self),
            ..ConnectOptions::new(self.home.clone())
        };
        if let Some(request_timeout) = self.request_timeout {
            options.request_timeout = request_timeout;
        }
        options
    }

    fn options_with_idempotency_key(
        &self,
        autostart: bool,
        credential: Credential,
        idempotency_key: Option<board_core::IdempotencyKey>,
    ) -> ConnectOptions {
        let mut options = self.options(autostart, credential);
        options.idempotency_key = idempotency_key;
        options
    }

    async fn connect(&self, autostart: bool) -> Result<Client> {
        Ok(Client::connect(self.options(autostart, Credential::LocalAdmin)).await?)
    }

    async fn authenticated(&self) -> Result<Client> {
        let credential = identity::resolve(&self.home, self.agent.as_ref()).await?;
        let client = Client::connect(self.options(true, credential)).await?;
        identity::verify_selected_identity(&client, self.agent.as_ref())?;
        Ok(client)
    }

    async fn board_membership_client(&self) -> Result<Client> {
        if identity_supplied(self) {
            return self.authenticated().await;
        }
        match identity::resolve_if_present(&self.home).await? {
            Some(credential) => Ok(Client::connect(self.options(true, credential)).await?),
            None => self.connect(true).await,
        }
    }

    async fn authenticated_with_idempotency_key(
        &self,
        idempotency_key: Option<board_core::IdempotencyKey>,
    ) -> Result<Client> {
        let credential = identity::resolve(&self.home, self.agent.as_ref()).await?;
        let client =
            Client::connect(self.options_with_idempotency_key(true, credential, idempotency_key))
                .await?;
        identity::verify_selected_identity(&client, self.agent.as_ref())?;
        Ok(client)
    }
}

// Each CLI has one foreground operation; network driver tasks share this thread.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Whether -b/--board came from the command line rather than BOARD_SLUG:
    // the inbox filters by board only when asked to, since a default board
    // would hide direct messages and other boards' notifications.
    let (cli, board_explicit) = match Cli::parse_with_board_source() {
        Ok(parsed) => parsed,
        Err(error)
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            error.exit()
        }
        Err(error) => {
            let message = if std::env::args_os().skip(1).any(|arg| arg == "milestone") {
                "invalid arguments; values are not shown when `milestone` is one of them. See `board --help`."
                    .to_owned()
            } else {
                let wiki_args = args::wiki_invocation()
                    || Cli::command()
                        .ignore_errors(true)
                        .try_get_matches()
                        .is_ok_and(|matches| matches.subcommand_name() == Some("wiki"));
                if wiki_args {
                    "invalid wiki arguments. See `board wiki --help`.".to_owned()
                } else {
                    error.to_string()
                }
            };
            // Escape terminal controls in both modes (the same JSON value).
            eprintln!(
                "{}",
                output::safe_json(
                    &json!({"error": ApiError::invalid_request(message)}).to_string()
                )
            );
            return ErrorExitCode::Usage.process_code();
        }
    };

    let is_hook = matches!(
        &cli.command,
        Command::Inbox {
            command: Some(args::Inbox::Hook { .. }),
            ..
        }
    );
    let context = cli.command.context();
    let json_mode = cli.json;
    let daemon_status = matches!(
        &cli.command,
        Command::Daemon {
            command: Daemon::Status
        }
    );
    let suppress_notice = matches!(&cli.command, Command::Inbox { .. } | Command::Mcp { .. });
    let unread = board_client::UnreadCount::default();
    // Boxed: one future holds every command's state (over 16 KiB after the
    // comment edit commands and the grouped query joined), which clippy
    // refuses on the stack.
    let result = Box::pin(run(cli, board_explicit, unread.clone())).await;
    if is_hook {
        return ExitCode::SUCCESS;
    }
    if !suppress_notice
        && !result
            .as_ref()
            .is_err_and(|e| e.downcast_ref::<identity::IdentityMismatch>().is_some())
        && notice_enabled(
            std::env::var("BOARD_NOTICE").ok().as_deref(),
            std::io::stderr().is_terminal(),
        )
        && let Some(count) = unread.latest().filter(|count| *count > 0)
    {
        let noun = if count == 1 { "message" } else { "messages" };
        eprintln!("board: {count} unread {noun}; run board inbox");
    }
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            let api = error.downcast_ref::<ApiError>().or_else(|| {
                error.downcast_ref::<ClientError>().and_then(|e| match e {
                    ClientError::Api(api) => Some(api),
                    _ => None,
                })
            });
            let client_error = error.downcast_ref::<ClientError>();
            let timeout_method = client_error.and_then(|client| match client {
                ClientError::Timeout { method, .. } => Some(*method),
                _ => None,
            });
            let lost_method = client_error.and_then(|client| match client {
                ClientError::ResponseLost { method, .. } => Some(*method),
                _ => None,
            });
            let local_auth_error = error.downcast_ref::<identity::MissingIdentity>().is_some()
                || error
                    .downcast_ref::<identity::TokenFileDisabled>()
                    .is_some()
                || error.downcast_ref::<identity::IdentityMismatch>().is_some();
            let unauthenticated = local_auth_error
                || error
                    .downcast_ref::<ClientError>()
                    .is_some_and(|e| matches!(e, ClientError::Unauthorized));
            let admin_required = api.is_some_and(|api| {
                api.code == ErrorCode::Forbidden
                    && api
                        .details
                        .as_ref()
                        .and_then(|details| details.get("reason"))
                        == Some(&Value::String("admin_required".to_owned()))
            });
            let message = if unauthenticated && !local_auth_error {
                if identity::in_agent_session() {
                    "only a registered agent with a valid token may act; ask your lead. \
                     A local administrator can rotate the token of an active agent"
                        .to_owned()
                } else {
                    format!(
                        "{error:#}. Ask the local administrator to rotate the token of an active agent. \
                         A rotation does not help a disabled or expired agent. For a new agent, run \
                         `board agent register <name>` with a new name. Then run `export BOARD_AGENT=<name>`."
                    )
                }
            } else if context == "settings"
                && error
                    .downcast_ref::<ClientError>()
                    .is_some_and(|e| matches!(e, ClientError::Forbidden))
            {
                "settings changes require a human agent or the local administrator".to_owned()
            } else if admin_required {
                if api.is_some_and(|api| {
                    api.details
                        .as_ref()
                        .and_then(|details| details.get("board"))
                        .is_some()
                }) {
                    "this operation requires a board admin; ask an admin listed by `board board members` or the local administrator".to_owned()
                } else if identity::in_agent_session() && context != "agent" {
                    "this operation requires the local administrator; ask your lead".to_owned()
                } else {
                    "this operation requires the local administrator; use `--admin` for agent administration".to_owned()
                }
            } else {
                format!("{error:#}")
            };
            let mut value = if let Some(method) = timeout_method {
                ApiError::with_details(
                    ErrorCode::Timeout,
                    UNKNOWN_OUTCOME_MESSAGE,
                    Some(json!({"outcome": "unknown", "method": method})),
                    true,
                )
            } else if let Some(method) = lost_method {
                ApiError::with_details(
                    ErrorCode::Unavailable,
                    LOST_RESPONSE_MESSAGE,
                    Some(json!({"outcome": "unknown", "method": method})),
                    true,
                )
            } else if let Some(ClientError::NotSent(_)) = client_error {
                // Nothing went out, so a retry cannot apply the request twice.
                ApiError::unavailable(format!("{context}: {message}"), true)
            } else {
                api.cloned().unwrap_or_else(|| {
                    let code = if unauthenticated {
                        ErrorCode::Unauthorized
                    } else if error
                        .downcast_ref::<ClientError>()
                        .is_some_and(|e| matches!(e, ClientError::Forbidden))
                    {
                        ErrorCode::Forbidden
                    } else if error
                        .downcast_ref::<ClientError>()
                        .is_some_and(|e| matches!(e, ClientError::Unsupported(_)))
                    {
                        ErrorCode::Unsupported
                    } else if error.downcast_ref::<board_core::CoreError>().is_some() {
                        ErrorCode::InvalidRequest
                    } else {
                        ErrorCode::Unavailable
                    };
                    let text = if error.downcast_ref::<identity::MissingIdentity>().is_some()
                        && identity::in_agent_session()
                    {
                        message.clone()
                    } else {
                        format!("{context}: {message}")
                    };
                    ApiError::new(code, text)
                })
            };
            if timeout_method.or(lost_method).is_some() {
                value.retryable = client_error.is_some_and(unconfirmed_retryable);
            }
            if admin_required {
                value.message = message;
            }
            let code = error_exit_code(&error, &value, context, daemon_status);
            normalize_owner_conflict(&mut value);
            add_membership_hint(&mut value);
            let line = json!({"error": value}).to_string();
            if json_mode {
                eprintln!("{line}");
            } else {
                eprintln!("{}", output::safe_json(&line));
            }
            code.process_code()
        }
    }
}

fn error_exit_code(
    error: &anyhow::Error,
    api: &ApiError,
    context: &str,
    daemon_status: bool,
) -> ErrorExitCode {
    let membership = api
        .conflict_reason()
        .is_some_and(|reason| matches!(reason, ConflictReason::NotAMember { .. }));
    let alias_limit = api
        .conflict_reason()
        .is_some_and(|reason| matches!(reason, ConflictReason::TooManyAliases { .. }));
    let unauthenticated = error.downcast_ref::<identity::MissingIdentity>().is_some()
        || error
            .downcast_ref::<identity::TokenFileDisabled>()
            .is_some()
        || error.downcast_ref::<identity::IdentityMismatch>().is_some()
        || error
            .downcast_ref::<ClientError>()
            .is_some_and(|client| matches!(client, ClientError::Unauthorized));
    let settings_forbidden = context == "settings"
        && error
            .downcast_ref::<ClientError>()
            .is_some_and(|client| matches!(client, ClientError::Forbidden));
    // A board-role refusal: an admin-only command, a move the caller cannot
    // make from its source board, an attachment removal without standing, or
    // a comment edit or delete by someone the comment rules refuse,
    // or an urgent message from an agent outside delivery.urgent_senders.
    let permission_refusal = api.code == ErrorCode::Forbidden
        && api
            .details
            .as_ref()
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
            .is_some_and(|reason| {
                matches!(
                    reason,
                    "admin_required"
                        | "proposed_owner_not_member"
                        | "attachment_removal"
                        | "move_board_source"
                        | "author_required"
                        | "structured_answer"
                        | "comment_delete_required"
                        | "wait_clear_requires_force"
                        | "urgent_sender_required"
                        | "session_write_refused"
                )
            });

    if membership || alias_limit {
        ErrorExitCode::BoardPrerequisite
    } else if permission_refusal || unauthenticated || settings_forbidden {
        ErrorExitCode::Identity
    } else {
        match api.code {
            ErrorCode::InvalidRequest => ErrorExitCode::Usage,
            ErrorCode::Forbidden if context == "settings" => ErrorExitCode::Identity,
            ErrorCode::Unauthorized => ErrorExitCode::Identity,
            ErrorCode::Conflict => ErrorExitCode::Conflict,
            ErrorCode::NotFound => ErrorExitCode::NotFound,
            ErrorCode::Timeout => ErrorExitCode::UnknownOutcome,
            ErrorCode::Unavailable if api.outcome_is_unknown() => ErrorExitCode::UnknownOutcome,
            _ if error
                .downcast_ref::<ClientError>()
                .is_some_and(|client| matches!(client, ClientError::ResponseLost { .. })) =>
            {
                ErrorExitCode::UnknownOutcome
            }
            _ if daemon_status
                && error
                    .downcast_ref::<ClientError>()
                    .is_some_and(|client| matches!(client, ClientError::NotRunning)) =>
            {
                ErrorExitCode::DaemonNotRunning
            }
            _ => ErrorExitCode::Other,
        }
    }
}

fn read_reply_error(context: &str, error: ClientError) -> ClientError {
    match error {
        ClientError::Io(_) => {
            let error = anyhow::Error::new(error);
            ApiError::unavailable(format!("{context}: {error:#}"), true).into()
        }
        error => error,
    }
}

fn unconfirmed_retryable(error: &ClientError) -> bool {
    match error {
        ClientError::Timeout { retryable, .. } | ClientError::ResponseLost { retryable, .. } => {
            *retryable
        }
        _ => false,
    }
}

fn delivery_probe_error(error: &ClientError) -> ApiError {
    let (code, message, unknown) = match error {
        ClientError::Api(error) => return error.clone(),
        ClientError::Unauthorized => (
            ErrorCode::Unauthorized,
            "the probe requires a valid credential",
            None,
        ),
        ClientError::Forbidden => (
            ErrorCode::Forbidden,
            "the credential cannot probe this channel",
            None,
        ),
        ClientError::NotRunning => (ErrorCode::Unavailable, "boardd is not running", None),
        ClientError::Timeout { method, .. } => (
            ErrorCode::Timeout,
            "the probe timed out; outcome is unknown",
            Some(*method),
        ),
        ClientError::ResponseLost { method, .. } => (
            ErrorCode::Unavailable,
            "the probe response was lost; outcome is unknown",
            Some(*method),
        ),
        ClientError::NotSent(_) => (ErrorCode::Internal, "the probe request was not sent", None),
        ClientError::Spawn(_)
        | ClientError::Io(_)
        | ClientError::Protocol(_)
        | ClientError::Unsupported(_) => (ErrorCode::Internal, "the channel probe failed", None),
    };
    ApiError::with_details(
        code,
        output::safe_text(message),
        unknown.map(|method| json!({"outcome":"unknown","method":method})),
        unconfirmed_retryable(error),
    )
}

#[test]
fn delivery_probe_errors_have_fixed_codes_and_exit_codes() {
    for (failure, code, exit) in [
        (ClientError::NotRunning, ErrorCode::Unavailable, 1),
        (
            ClientError::Timeout {
                method: "test_delivery",
                retryable: false,
                timeout: Duration::from_secs(1),
                log: PathBuf::new(),
            },
            ErrorCode::Timeout,
            9,
        ),
    ] {
        let error = delivery_probe_error(&failure);
        assert_eq!(error.code, code);
        assert_eq!(
            error_exit_code(&failure.into(), &error, "agent", false) as u8,
            exit
        );
    }
}

fn add_membership_hint(error: &mut ApiError) {
    if let Some(ConflictReason::NotAMember { board }) = error.conflict_reason()
        && error
            .details
            .as_ref()
            .and_then(|details| details.get("self_join_allowed"))
            .and_then(Value::as_bool)
            != Some(false)
    {
        error.message = format!("{}; run `board board join {board}`", error.message);
    }
}

#[test]
fn membership_hint_respects_hosted_grants_without_changing_the_exit_code() {
    let board = board_core::BoardId::new();
    let mut local = ApiError::conflict(ConflictReason::NotAMember { board });
    let mut hosted = local.clone();
    hosted.details = Some(json!({"reason":"not_a_member","board":board,"self_join_allowed":false}));
    hosted.message = "ask a board administrator for access".into();

    add_membership_hint(&mut local);
    add_membership_hint(&mut hosted);
    assert!(
        local
            .message
            .ends_with(&format!("run `board board join {board}`"))
    );
    assert_eq!(hosted.message, "ask a board administrator for access");
    for error in [local, hosted] {
        assert_eq!(
            error_exit_code(&error.clone().into(), &error, "comment", false) as u8,
            8
        );
    }
    let refused = ApiError::with_details(
        ErrorCode::Forbidden,
        "the proposed owner is not a board member",
        Some(json!({"reason":"proposed_owner_not_member","board":board})),
        false,
    );
    assert_eq!(
        error_exit_code(&refused.clone().into(), &refused, "task", false) as u8,
        7
    );
}

fn normalize_owner_conflict(error: &mut ApiError) {
    if error.code != ErrorCode::Conflict {
        return;
    }
    let Some(details) = error.details.as_ref() else {
        return;
    };
    let Some(reason) = details.get("reason").and_then(Value::as_str) else {
        return;
    };
    let owner = details.get("owner");
    let owner_name = owner
        .filter(|owner| !owner.is_null())
        .and_then(|owner| owner.get("name"))
        .and_then(Value::as_str)
        .map(|name| format!("@{name}"));
    let dependency = details.get("dependency").and_then(Value::as_str);
    let canonical = details.get("canonical").and_then(Value::as_str);
    let status = details.get("status").and_then(Value::as_str);
    let message = match (reason, owner_name, dependency) {
        ("dependency_cycle", _, Some(dependency)) => Some(format!(
            "dependency {dependency} would create a dependency cycle"
        )),
        ("owner_only", Some(owner), _) => Some(format!(
            "only the owner {owner} or a board admin can move it"
        )),
        ("owner_only", None, _) => {
            Some("only a board admin can move an unowned item on this board".to_owned())
        }
        ("last_admin", _, _) => Some(
            "the last admin of this board cannot leave or be demoted; make another member an admin first with `board board role`".to_owned(),
        ),
        ("already_owned", Some(owner), _) => Some(format!("already owned by {owner}")),
        ("already_owned", None, _) => Some("already owned by another agent".to_owned()),
        ("owner_mismatch", Some(owner), _) => {
            Some(format!("owner mismatch: currently owned by {owner}"))
        }
        ("owner_mismatch", None, _) => Some("owner mismatch: item is unowned".to_owned()),
        ("duplicate_chain", _, _) => canonical.map(|canonical| {
            format!(
                "canonical is already a duplicate of {canonical}; retry with `--of {canonical}`"
            )
        }),
        ("mark_duplicate_required", _, _) => Some(status.map_or_else(
            || "use `board task duplicate` to enter a Duplicate status".to_owned(),
            |status| {
                format!("status {status} is reserved for duplicates; use `board task duplicate`")
            },
        )),
        _ => None,
    };
    if let Some(message) = message {
        error.message = message;
    }
}

fn notice_enabled(value: Option<&str>, terminal: bool) -> bool {
    match value {
        Some("1") => true,
        Some("0") => false,
        _ => terminal,
    }
}

async fn run(mut cli: Cli, board_explicit: bool, unread: board_client::UnreadCount) -> Result<u8> {
    attach::validate_command(&cli.command)?;
    validate_milestone_command(&cli.command)?;
    if let Command::Task {
        command: Task::Item(item),
    } = &cli.command
    {
        let uses_appearance = match item {
            Item::Create { appearance, .. } | Item::Update { appearance, .. } => {
                appearance.icon.is_some() || appearance.color.is_some()
            }
            _ => false,
        } || matches!(
            item,
            Item::Update {
                clear_icon: true,
                ..
            } | Item::Update {
                clear_color: true,
                ..
            }
        );
        if uses_appearance {
            return Err(ApiError::invalid_request("icon and color are project-only").into());
        }
    }
    if let Command::Activity {
        all_boards: false,
        projects,
        ..
    } = &cli.command
    {
        if (board_explicit && !projects.is_empty()) || cli.board.len() > 1 || projects.len() > 1 {
            return Err(ApiError::invalid_request(
                "Select one --board or one --project. Use --all-boards to combine filters.",
            )
            .into());
        }
        if cli.board.is_empty() && projects.is_empty() {
            return Err(ApiError::invalid_request(
                "Select a scope with --board, --project or --all-boards.",
            )
            .into());
        }
    }
    if matches!(
        &cli.command,
        Command::Project {
            command: Item::Ask {
                questions: Some(_),
                ..
            }
        }
    ) {
        return Err(ApiError::invalid_request(
            "structured questions are only supported on tasks; use `board task ask`",
        )
        .into());
    }
    let hook_command = matches!(
        &cli.command,
        Command::Inbox {
            command: Some(args::Inbox::Hook { .. }),
            ..
        }
    );
    let request_timeout = if hook_command {
        None
    } else {
        match std::env::var("BOARD_REQUEST_TIMEOUT") {
            Ok(raw) => Some(args::parse_request_timeout(&raw).map_err(|message| {
                ApiError::invalid_request(format!("invalid BOARD_REQUEST_TIMEOUT: {message}"))
            })?),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(ApiError::invalid_request(
                    "BOARD_REQUEST_TIMEOUT must be a valid duration such as 500ms or 30s",
                )
                .into());
            }
        }
    };
    let home_given = cli.home.is_some();
    let home = cli
        .home
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".fleet-board")))
        .ok_or_else(|| ApiError::invalid_request("set --home or BOARD_HOME (HOME is not set)"))?;
    let parent_idempotency_key = cli.idempotency_key.clone();
    let idempotency_key = if matches!(
        &cli.command,
        Command::Comment {
            command: Comment::Add { attachments, .. }
        } if !attachments.is_empty()
    ) {
        parent_idempotency_key
            .as_ref()
            .map(|key| attach::child_key(key, "c"))
            .transpose()?
    } else if let Command::Attach {
        command: args::Attach::Rm { attachment, .. },
    } = &cli.command
        && parent_idempotency_key.is_none()
    {
        // A fixed key: the same command replays the remove and finishes a
        // file erase that failed.
        Some(board_core::IdempotencyKey::parse(&format!(
            "attach-rm:{attachment}"
        ))?)
    } else {
        parent_idempotency_key.clone()
    };
    let app = App {
        json: cli.json,
        home,
        agent: cli.identity,
        boards: cli.board,
        board_explicit,
        idempotency_key,
        parent_idempotency_key,
        request_timeout,
        unread,
    };
    if identity::in_agent_session()
        && matches!(
            cli.command,
            Command::Task {
                command: Task::Answer { .. }
            }
        )
    {
        return Err(ApiError::session_write_refused(
            "only the wait recipient outside an agent session may answer a wait; ask your lead",
        )
        .into());
    }
    if let Command::Daemon { command } = cli.command {
        return daemon(&app, command).await;
    }
    if let Command::Agent { command } = cli.command {
        return agent_command(&app, command).await;
    }
    if let Command::Admin { command } = cli.command {
        return attach::admin(&app, command).await;
    }
    if matches!(cli.command, Command::Web) {
        return web(&app).await;
    }
    if let Command::Settings { command } = cli.command {
        return inbox::settings(&app, command).await;
    }
    if let Command::Mcp { toolsets, command } = cli.command {
        let toolsets = toolsets.parse::<board_mcp::Toolsets>().map_err(|_| {
            ApiError::invalid_request(
                "unknown toolset; expected core, items, board_admin, agents or all",
            )
        })?;
        return match command {
            Some(args::Mcp::Config { client }) => {
                mcp::config(&app.home, home_given, app.agent.as_ref(), toolsets, client)
            }
            None => mcp::serve(app.home, app.agent, toolsets, app.request_timeout).await,
        };
    }
    if let Command::Inbox {
        command: Some(args::Inbox::Hook { harness, ref event }),
        ..
    } = cli.command
    {
        return Ok(hook::run(&app, harness, event).await);
    }
    // Local query checks exit 64 before credentials, the connection or an
    // autostart.
    query::preflight(&app, &mut cli.command).await?;
    if let Command::Wiki { command } = cli.command {
        return wiki::run(&app, command).await;
    }
    let replacement = match &mut cli.command {
        Command::Board {
            command:
                Board::Update {
                    instructions: source,
                    allow_empty,
                    ..
                },
        } => instructions(source.take(), *allow_empty).await?,
        _ => None,
    };
    let board_membership_command = matches!(
        &cli.command,
        Command::Board {
            command: Board::Role { .. } | Board::AddMember { .. } | Board::RemoveMember { .. }
        }
    );
    let comment_admin = matches!(
        &cli.command,
        Command::Comment {
            command: Comment::Delete { admin: true, .. }
                | Comment::PurgeRevisions { admin: true, .. }
        }
    );
    let client = if board_membership_command {
        app.board_membership_client().await.context("connect")?
    } else if comment_admin {
        admin_client(&app, true).await.context("connect")?
    } else {
        app.authenticated().await.context("connect")?
    };
    if let Command::Attach { command } = cli.command {
        return attach::run(&app, &client, command).await;
    }
    if let Command::Filter { command } = cli.command {
        return filter::run(&app, &client, command).await;
    }
    if matches!(
        &cli.command,
        Command::Comment {
            command: Comment::Resolve { .. }
                | Comment::Reopen { .. }
                | Comment::Add {
                    reply_to: Some(_),
                    ..
                }
        }
    ) {
        require_comment_threads(&client)?;
    }
    if let Command::Comment {
        command:
            Comment::Add {
                if_version,
                mentions_members_only,
                ..
            },
    } = &cli.command
    {
        check_comment_features(
            &client.welcome().manifest,
            if_version.is_some(),
            *mentions_members_only,
        )?;
    }
    if let Command::Comment { command } = &cli.command {
        let needs = match command {
            Comment::Edit { .. } | Comment::Revisions { .. } => {
                Some(board_protocol::feature::COMMENT_EDIT)
            }
            Comment::Delete { .. } | Comment::PurgeRevisions { .. } => {
                Some(board_protocol::feature::COMMENT_DELETE)
            }
            Comment::React { .. } | Comment::Unreact { .. } | Comment::Reactions { .. } => {
                Some(board_protocol::feature::COMMENT_REACTIONS)
            }
            _ => None,
        };
        if let Some(feature) = needs
            && !client.welcome().manifest.has_feature(feature)
        {
            return Err(
                ClientError::Unsupported(format!("daemon does not support {feature}")).into(),
            );
        }
    }
    if matches!(
        &cli.command,
        Command::Comment {
            command: Comment::Add { attachments, .. }
        } if !attachments.is_empty()
    ) && let Command::Comment { command } = cli.command
    {
        return attach::comment_add(&app, &client, command).await;
    }
    if let Command::Inbox { list, command } = cli.command {
        return inbox::run(&app, &client, list, command).await;
    }
    if let Command::Task {
        command: Task::Item(Item::Query(args)),
    } = cli.command
    {
        return query::run(&app, &client, ItemKind::Task, args).await;
    }
    if let Command::Project {
        command: Item::Query(args),
    } = cli.command
    {
        return query::run(&app, &client, ItemKind::Project, args).await;
    }
    if let Command::Task {
        command:
            Task::Wait {
                item,
                status,
                category,
                timeout,
            },
    } = cli.command
    {
        return wait::run(&app, &client, item, status, category, timeout).await;
    }
    if let Command::Task {
        command: Task::Answer {
            item,
            wait,
            answers,
        },
    } = cli.command
    {
        let result = task_answer(&app, &client, item, wait, answers).await?;
        if app.json {
            println!("{}", serde_json::to_string(&result)?);
        } else {
            output::render(&client, &result, "answered").await;
        }
        return Ok(0);
    }
    if matches!(cli.command, Command::Whoami) {
        let result = client.call::<WhoamiMethod>(WhoamiParams {}).await?;
        if app.json {
            println!("{}", serde_json::to_string(&result)?);
        } else {
            print_agent(&app, &result.agent)?;
        }
        return Ok(0);
    }
    if let Command::Watch { item, after } = cli.command {
        let item = app.optional_item(item.as_deref())?;
        let report = |status| eprintln!("board: watch: connection {status}");
        let stream = client.events_with_presence(app.boards.clone(), item, after, false, report);
        futures::pin_mut!(stream);
        loop {
            tokio::select! {
                signal = tokio::signal::ctrl_c() => { signal?; return Ok(0); }
                item = stream.next() => match item {
                    Some(Ok(ClientEvent::Event(event))) => {
                        if app.json { println!("{}", serde_json::to_string(&event)?); }
                        else if !output::duplicate_subscriber_update(&event) { println!("{}", output::event_line(&event)); }
                        if check_stdout(std::io::stdout().flush())? { return Ok(0); }
                    }
                    Some(Ok(ClientEvent::Reset { cursor })) => eprintln!("board: watch: reset at {cursor}; refresh snapshots"),
                    Some(Ok(ClientEvent::Presence(_) | ClientEvent::PresenceResync)) => {},
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(0),
                }
            }
        }
    }
    let (value, verb) = dispatch(&app, &client, cli.command, replacement).await?;
    let empty_claim = verb == "next" && value.get("task").is_none_or(Value::is_null);
    if app.json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        output::render(&client, &value, verb).await;
    }
    Ok(if empty_claim { 6 } else { 0 })
}

async fn value<M: Method>(client: &Client, params: M::Params) -> Result<Value> {
    Ok(serde_json::to_value(client.call::<M>(params).await?)?)
}

async fn favorite_call<M: Method>(client: &Client, params: M::Params) -> Result<Value> {
    let result = client
        .call_checked::<M>(params, |manifest| {
            if manifest.has_feature(board_protocol::feature::FAVORITES) {
                Ok(())
            } else {
                Err(ClientError::Unsupported(
                    "daemon does not support favorites.v1".into(),
                ))
            }
        })
        .await?;
    Ok(serde_json::to_value(result)?)
}

async fn task_answer(
    app: &App,
    client: &Client,
    raw_item: String,
    expected_wait: Option<board_core::WaitId>,
    answers_source: Option<String>,
) -> Result<Value> {
    require_item_waiting(client)?;
    require_wait_questions(client)?;
    if app.idempotency_key.is_some() && expected_wait.is_none() {
        return Err(ApiError::invalid_request(
            "--wait is required with --idempotency-key for task answer",
        )
        .into());
    }
    if app.idempotency_key.is_some() && answers_source.is_none() {
        return Err(ApiError::invalid_request(
            "--answers is required with --idempotency-key for task answer",
        )
        .into());
    }
    let item = kind_item(app, &raw_item, ItemKind::Task)?;
    if app.idempotency_key.is_some() {
        let answers = answer::read_json::<Vec<WaitAnswer>>(
            answers_source
                .as_deref()
                .context("--answers is required with --idempotency-key for task answer")?,
        )
        .await?;
        return value::<AnswerWaitMethod>(
            client,
            AnswerWaitParams {
                item,
                kind: Some(ItemKind::Task),
                wait: expected_wait,
                answers,
                if_version: None,
            },
        )
        .await;
    }
    let item = checked_item(app, client, &raw_item, ItemKind::Task).await?;
    let snapshot = client.call::<GetItemMethod>(GetItemParams { item }).await?;
    let card = snapshot.item.card;
    let card_id = card.id;
    let caller = client
        .welcome()
        .agent
        .as_ref()
        .ok_or_else(|| ApiError::forbidden("answer as the recipient"))?
        .id;
    let (wait_id, questions) = if expected_wait.is_some()
        && client
            .welcome()
            .manifest
            .has_feature(board_protocol::feature::WAIT_MULTI)
    {
        let (id, group) = latest_wait(client, card_id, expected_wait, caller).await?;
        (Some(id), group)
    } else if !snapshot.item.active_waits.is_empty() && expected_wait.is_none() {
        let mine = snapshot
            .item
            .active_waits
            .into_iter()
            .find(|entry| entry.agent.id == caller)
            .ok_or_else(|| ApiError::forbidden("no active wait addressed to you"))?;
        (Some(mine.wait_id), mine.questions)
    } else if let Some(recipient) = card.waiting_on {
        if expected_wait.is_some() && expected_wait != card.wait_id {
            return Err(ApiError::conflict(ConflictReason::WaitCleared).into());
        }
        if recipient.id != caller {
            return Err(ApiError::forbidden("wait addressed to another recipient").into());
        }
        (card.wait_id, card.waiting_questions)
    } else {
        let (wait_id, questions) = latest_wait(client, card_id, expected_wait, caller).await?;
        (Some(wait_id), questions)
    };
    let Some(questions) = questions else {
        return Err(ApiError::invalid_request(
            "item is not waiting on a structured question group",
        )
        .into());
    };
    let answers = match answers_source {
        Some(source) => answer::read_json::<Vec<WaitAnswer>>(&source).await?,
        None if std::io::stdin().is_terminal() => {
            let prompt_questions = questions.clone();
            tokio::task::spawn_blocking(move || answer::prompt(&prompt_questions))
                .await
                .context("answer prompt task")??
        }
        None => {
            return Err(ApiError::invalid_request(
                "--answers is required when stdin is not a terminal",
            )
            .into());
        }
    };
    let resolved = board_core::resolve_wait_answers(&questions, answers.clone())?;
    board_core::render_wait_answers(&questions, &resolved)?;
    value::<AnswerWaitMethod>(
        client,
        AnswerWaitParams {
            item: ItemRef::Id(card_id),
            kind: Some(ItemKind::Task),
            wait: expected_wait.or(wait_id),
            answers,
            if_version: None,
        },
    )
    .await
}

async fn latest_wait(
    client: &Client,
    item_id: board_core::ItemId,
    expected_wait: Option<board_core::WaitId>,
    caller: board_core::AgentId,
) -> Result<(board_core::WaitId, Option<Vec<WaitQuestion>>)> {
    if !client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::WAIT_REACTIVATE)
    {
        return Err(ApiError::conflict(ConflictReason::WaitCleared).into());
    }
    let latest = client
        .call::<rpc::GetWaitMethod>(rpc::GetWaitParams {
            item: ItemRef::Id(item_id),
            kind: Some(ItemKind::Task),
            wait: expected_wait.filter(|_| {
                client
                    .welcome()
                    .manifest
                    .has_feature(board_protocol::feature::WAIT_MULTI)
            }),
            agent: None,
            asker: None,
        })
        .await?;
    let Some(wait) = latest.wait else {
        return Err(ApiError::conflict(ConflictReason::WaitCleared).into());
    };
    if wait.state == board_core::WaitState::Answered
        || wait
            .clear_kind
            .is_some_and(|kind| !kind.allows_late_answer())
    {
        return Err(ApiError::conflict(ConflictReason::WaitCleared).into());
    }
    if expected_wait.is_some_and(|expected| expected != wait.wait_id) {
        return Err(ApiError::conflict(ConflictReason::WaitCleared).into());
    }
    if wait.agent.id != caller {
        return Err(ApiError::forbidden("wait addressed to another recipient").into());
    }
    Ok((wait.wait_id, wait.questions))
}

async fn description(raw: Option<String>) -> Result<Option<Description>> {
    match raw {
        Some(raw) => Ok(Some(Description::parse(&body(raw).await?)?)),
        None => Ok(None),
    }
}

async fn body(raw: String) -> Result<String> {
    if raw != "-" {
        return Ok(raw);
    }
    tokio::task::spawn_blocking(|| {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok::<_, std::io::Error>(text)
    })
    .await
    .context("read stdin task")?
    .context("read stdin")
}

async fn instructions(source: Option<String>, allow_empty: bool) -> Result<Option<Instructions>> {
    let Some(source) = source else {
        return Ok(None);
    };
    let text = instruction_text(source).await?;
    if !allow_empty && trimmed_instructions(&text).is_empty() {
        return Err(ApiError::invalid_request(
            "instructions are empty or whitespace-only. Pass --allow-empty to clear them intentionally.",
        )
        .into());
    }
    Ok(Some(Instructions::parse(&text)?))
}

fn trimmed_instructions(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text).trim()
}

fn warn_instruction_replacement(message: std::fmt::Arguments<'_>) {
    // A failed warning write must not hide the result of a committed update.
    let _ = writeln!(
        std::io::stderr().lock(),
        "board: warning: {message}. Revisions linked from inbox notifications can be used for rollback."
    );
}

/// Reads instruction text from a file, or stdin for `-`.
async fn instruction_text(source: String) -> Result<String> {
    if source == "-" {
        body(source).await
    } else {
        tokio::fs::read_to_string(&source)
            .await
            .with_context(|| format!("read instructions from {source}"))
    }
}

/// Estimates need a daemon that announces `item.estimate`; an older
/// one would not store them.
fn require_item_estimate(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_ESTIMATE)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support item.estimate".into()).into())
    }
}

/// Check appearance on the connection that sends the board write.
async fn call_board_write<M: Method>(
    client: &Client,
    params: M::Params,
    appearance: bool,
) -> Result<M::Result, ClientError> {
    if appearance {
        client
            .call_checked::<M>(params, |manifest| {
                if manifest.has_feature(board_protocol::feature::BOARD_APPEARANCE) {
                    Ok(())
                } else {
                    Err(ClientError::Unsupported(
                        "daemon does not support board.appearance".into(),
                    ))
                }
            })
            .await
    } else {
        client.call::<M>(params).await
    }
}

/// Due dates need a daemon that announces `item.due`; an older one
/// would not store them.
fn require_item_due(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_DUE)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support item.due".into()).into())
    }
}

/// An append needs a daemon that knows `append_instructions`; an older one
/// would ignore the field and report a no-op update as success.
fn require_instructions_edit(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::BOARD_INSTRUCTIONS_EDIT)
    {
        Ok(())
    } else {
        Err(
            ClientError::Unsupported("daemon does not support board.instructions_edit".into())
                .into(),
        )
    }
}

async fn message(raw: Option<String>) -> Result<Option<StatusMessage>> {
    match raw {
        Some(raw) => Ok(Some(StatusMessage::parse(&body(raw).await?)?)),
        None => Ok(None),
    }
}

async fn owner_precondition(
    client: &Client,
    guard: OwnerGuard,
) -> Result<Option<Option<AgentRef>>> {
    match (guard.if_owner, guard.if_unowned) {
        (Some(agent), _) => {
            let resolved = client
                .call::<GetAgentMethod>(GetAgentParams { agent })
                .await?;
            Ok(Some(Some(AgentRef::from(&resolved.agent))))
        }
        (None, true) => Ok(Some(None)),
        (None, false) => Ok(None),
    }
}

fn new_statuses(raw: Vec<String>) -> Result<Option<Vec<NewStatusParam>>> {
    if raw.is_empty() {
        return Ok(None);
    }
    raw.into_iter()
        .map(|s| {
            let (name, category) = s.rsplit_once(':').unwrap_or((&s, "backlog"));
            Ok(NewStatusParam {
                name: StatusName::parse(name)?,
                category: StatusCategory::parse(category)?,
                color: None,
            })
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

const fn kind(projects: bool) -> ItemKind {
    if projects {
        ItemKind::Project
    } else {
        ItemKind::Task
    }
}

fn caller(client: &Client) -> Result<AgentLookup> {
    Ok(AgentLookup::Id(
        client
            .welcome()
            .agent
            .as_ref()
            .context("authenticated agent missing")?
            .id,
    ))
}

fn field_map(fields: Vec<FieldFilter>) -> board_core::ItemFields {
    fields
        .into_iter()
        .map(|field| (field.key, field.value))
        .collect()
}

async fn dispatch(
    app: &App,
    client: &Client,
    command: Command,
    replacement: Option<Instructions>,
) -> Result<(Value, &'static str)> {
    Ok(match command {
        Command::Mentions { agent, page } => {
            require_mentions(client)?;
            (
                value::<MentionsOfMethod>(
                    client,
                    MentionsOfParams {
                        agent,
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                    },
                )
                .await?,
                "mentions",
            )
        }
        Command::Board { command } => match command {
            Board::Create {
                slug,
                name,
                description,
                icon,
                color,
                instructions: source,
                task_statuses,
                project_statuses,
            } => {
                let appearance = icon.is_some() || color.is_some();
                let params = CreateBoardParams {
                    slug,
                    name,
                    description,
                    icon,
                    color: color.as_deref().map(board_core::Color::parse).transpose()?,
                    instructions: instructions(source, true).await?,
                    task_statuses: new_statuses(task_statuses)?,
                    project_statuses: new_statuses(project_statuses)?,
                };
                let created =
                    call_board_write::<CreateBoardMethod>(client, params, appearance).await?;
                (serde_json::to_value(created)?, "created")
            }
            Board::List { page } => (
                value::<ListBoardsMethod>(
                    client,
                    ListBoardsParams {
                        member: None,
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                    },
                )
                .await?,
                "boards",
            ),
            Board::Alias { command } => match command {
                BoardAlias::List { board } => {
                    require_board_alias_release(client)?;
                    let board = board.map_or_else(|| app.board(), Ok)?;
                    (
                        value::<GetBoardMethod>(client, GetBoardParams { board }).await?,
                        "board-aliases",
                    )
                }
                BoardAlias::Release { alias, yes: _ } => {
                    require_board_alias_release(client)?;
                    (
                        value::<ReleaseBoardAliasMethod>(
                            client,
                            ReleaseBoardAliasParams {
                                board: app.board()?,
                                alias,
                            },
                        )
                        .await?,
                        "board-aliases",
                    )
                }
            },
            Board::Show { board } => (
                value::<GetBoardMethod>(client, GetBoardParams { board }).await?,
                "board",
            ),
            Board::Update {
                board,
                slug,
                name,
                description,
                append_instructions,
                move_policy,
                estimate_scale,
                icon,
                color,
                ..
            } => {
                let appearance = icon.is_some() || color.is_some();
                let icon = icon.map(|name| (name != "none").then_some(name));
                let color = color
                    .as_deref()
                    .map(|hex| {
                        if hex == "none" {
                            Ok(None)
                        } else {
                            board_core::Color::parse(hex).map(Some)
                        }
                    })
                    .transpose()?;
                // The daemon appends in its write transaction, so the request
                // doesn't depend on what this client read, and a keyed retry
                // replays the same request.
                let append_instructions = match append_instructions {
                    Some(source) => {
                        require_instructions_edit(client)?;
                        Some(instruction_text(source).await?)
                    }
                    None => None,
                };
                if estimate_scale.is_some() {
                    require_item_estimate(client)?;
                }
                let current = if replacement.is_some() {
                    // A keyed retry can replay even after its board ref stops resolving.
                    match client
                        .call::<GetBoardMethod>(GetBoardParams {
                            board: board.clone(),
                        })
                        .await
                    {
                        Ok(info) => Some(info),
                        Err(_) if app.idempotency_key.is_some() => None,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    None
                };
                // Keyed retries need the same fingerprint. Older daemons ignore this precondition.
                let guarded_snapshot = current.as_ref().filter(|_| {
                    app.idempotency_key.is_none()
                        && client
                            .welcome()
                            .manifest
                            .has_feature(board_protocol::feature::BOARD_INSTRUCTIONS_EDIT)
                });
                let mut params = UpdateBoardParams {
                    estimate_scale: estimate_scale.map(Into::into),
                    icon,
                    color,
                    board: current
                        .as_ref()
                        .filter(|_| app.idempotency_key.is_none())
                        .map_or(board, |snapshot| BoardRef::Id(snapshot.board.id)),
                    slug,
                    name,
                    description,
                    instructions: replacement,
                    move_policy: move_policy.map(Into::into),
                    append_instructions,
                    if_appearance: None,
                    if_instructions_version: guarded_snapshot
                        .map(|snapshot| snapshot.board.instructions_version),
                };
                let (updated, retry_baseline) = if guarded_snapshot.is_some() {
                    match call_board_write::<UpdateBoardMethod>(client, params.clone(), appearance)
                        .await
                    {
                        Err(ClientError::Api(error))
                            if error.code == ErrorCode::Conflict
                                && error.details.as_ref().and_then(|details| {
                                    details.get("reason").and_then(Value::as_str)
                                }) == Some("instructions_version_mismatch") =>
                        {
                            let baseline = match error
                                .details
                                .as_ref()
                                .and_then(|details| details.get("current_version"))
                                .and_then(Value::as_u64)
                            {
                                Some(version) => version,
                                None => {
                                    client
                                        .call::<GetBoardMethod>(GetBoardParams {
                                            board: params.board.clone(),
                                        })
                                        .await?
                                        .board
                                        .instructions_version
                                }
                            };
                            params.if_instructions_version = Some(baseline);
                            (
                                call_board_write::<UpdateBoardMethod>(client, params, appearance)
                                    .await?,
                                Some(baseline),
                            )
                        }
                        result => (result?, None),
                    }
                } else {
                    (
                        call_board_write::<UpdateBoardMethod>(client, params, appearance).await?,
                        None,
                    )
                };
                if let Some(current) = guarded_snapshot
                    && updated.board.id == current.board.id
                    && !updated.replayed
                {
                    let old_version = current.board.instructions_version;
                    let new_version = updated.board.instructions_version;
                    if let Some(baseline) = retry_baseline {
                        if new_version > baseline {
                            warn_instruction_replacement(format_args!(
                                "instructions changed concurrently before this replacement"
                            ));
                        }
                    } else if new_version > old_version {
                        let old_len = trimmed_instructions(current.board.instructions.as_str())
                            .chars()
                            .count();
                        let new_len = trimmed_instructions(updated.board.instructions.as_str())
                            .chars()
                            .count();
                        if old_len >= 100 && new_len * 4 < old_len {
                            warn_instruction_replacement(format_args!(
                                "instructions shrank from {old_len} to {new_len} characters"
                            ));
                        }
                    }
                }
                (serde_json::to_value(updated)?, "updated")
            }
            Board::Delete { board, yes: _ } => (
                value::<DeleteBoardMethod>(client, DeleteBoardParams { board }).await?,
                "deleted",
            ),
            Board::Join { board } => (
                value::<JoinBoardMethod>(client, JoinBoardParams { board }).await?,
                "joined",
            ),
            Board::Leave { board } => (
                value::<LeaveBoardMethod>(client, LeaveBoardParams { board }).await?,
                "left",
            ),
            Board::AddMember { board, agent, role } => (
                value::<AddMemberMethod>(
                    client,
                    AddMemberParams {
                        board,
                        agent,
                        role: role.map(Into::into),
                    },
                )
                .await?,
                "added",
            ),
            Board::RemoveMember {
                board,
                agent,
                release,
            } => (
                {
                    if release {
                        require_member_removal_release(client)?;
                    }
                    value::<RemoveMemberMethod>(
                        client,
                        RemoveMemberParams {
                            board,
                            agent,
                            release: release.then_some(true),
                        },
                    )
                    .await?
                },
                "removed",
            ),
            Board::Watch { board, level } => {
                require_board_watch(client)?;
                (
                    value::<WatchBoardMethod>(
                        client,
                        WatchBoardParams {
                            board,
                            level: level.map(Into::<BoardWatchLevel>::into),
                        },
                    )
                    .await?,
                    "watch",
                )
            }
            Board::Unwatch { board } => {
                require_board_watch(client)?;
                (
                    value::<UnwatchBoardMethod>(client, UnwatchBoardParams { board }).await?,
                    "unwatched",
                )
            }
            Board::Watches { page } => {
                require_board_watch(client)?;
                (
                    value::<ListBoardWatchesMethod>(
                        client,
                        ListBoardWatchesParams {
                            limit: page.limit,
                            after: page.after.map(board_core::PageToken),
                        },
                    )
                    .await?,
                    "watches",
                )
            }
            Board::Members { board, page } => (
                value::<ListMembersMethod>(
                    client,
                    ListMembersParams {
                        board,
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                    },
                )
                .await?,
                "members",
            ),
            Board::Role { board, agent, role } => (
                value::<SetMemberRoleMethod>(
                    client,
                    SetMemberRoleParams {
                        board,
                        agent,
                        role: role.into(),
                    },
                )
                .await?,
                "role",
            ),
            Board::Instructions { board, raw } => (
                value::<GetBoardMethod>(client, GetBoardParams { board }).await?,
                if raw {
                    "instructions-raw"
                } else {
                    "instructions"
                },
            ),
        },
        Command::Status { projects, command } => {
            let board = app.board()?;
            let kind = kind(projects);
            match command {
                Status::List => (
                    value::<ListStatusesMethod>(client, ListStatusesParams { board, kind }).await?,
                    "statuses",
                ),
                Status::Create {
                    name,
                    category,
                    color,
                    after,
                } => (
                    value::<CreateStatusMethod>(
                        client,
                        CreateStatusParams {
                            board,
                            kind,
                            name,
                            category: category.unwrap_or(StatusCategory::Backlog),
                            color,
                            after,
                        },
                    )
                    .await?,
                    "created",
                ),
                Status::Update {
                    status,
                    name,
                    category,
                    color,
                    clear_color,
                } => (
                    value::<UpdateStatusMethod>(
                        client,
                        UpdateStatusParams {
                            board,
                            kind,
                            status,
                            name,
                            category,
                            color: if clear_color {
                                Some(None)
                            } else {
                                color.map(Some)
                            },
                        },
                    )
                    .await?,
                    "updated",
                ),
                Status::Reorder { statuses } => (
                    value::<ReorderStatusesMethod>(
                        client,
                        ReorderStatusesParams {
                            board,
                            kind,
                            order: statuses,
                        },
                    )
                    .await?,
                    "reordered",
                ),
                Status::Delete { status, move_to } => (
                    value::<DeleteStatusMethod>(
                        client,
                        DeleteStatusParams {
                            board,
                            kind,
                            status,
                            move_to,
                        },
                    )
                    .await?,
                    "deleted",
                ),
            }
        }
        Command::Label { command } => {
            let board = app.board()?;
            match command {
                Label::Create {
                    name,
                    color,
                    description,
                    group,
                    applies_to,
                } => (
                    value::<CreateLabelMethod>(
                        client,
                        CreateLabelParams {
                            board,
                            name,
                            color,
                            description,
                            group,
                            applies_to,
                        },
                    )
                    .await?,
                    "created",
                ),
                Label::List { page } => (
                    value::<ListLabelsMethod>(
                        client,
                        ListLabelsParams {
                            board,
                            limit: page.limit,
                            after: page.after.map(board_core::PageToken),
                        },
                    )
                    .await?,
                    "labels",
                ),
                Label::Update {
                    label,
                    name,
                    color,
                    clear_color,
                    description,
                    clear_description,
                    group,
                    no_group,
                    applies_to,
                } => (
                    value::<UpdateLabelMethod>(
                        client,
                        UpdateLabelParams {
                            board,
                            label,
                            name,
                            color: if clear_color {
                                Some(None)
                            } else {
                                color.map(Some)
                            },
                            description: if clear_description {
                                Some(None)
                            } else {
                                description.map(Some)
                            },
                            group: if no_group {
                                Some(None)
                            } else {
                                group.map(Some)
                            },
                            applies_to,
                        },
                    )
                    .await?,
                    "updated",
                ),
                Label::Delete { label, yes: _ } => (
                    value::<DeleteLabelMethod>(client, DeleteLabelParams { board, label }).await?,
                    "deleted",
                ),
            }
        }
        Command::Milestone { command } => {
            require_project_milestones(client)?;
            match command {
                Milestone::List { project } => (
                    value::<ListProjectMilestonesMethod>(
                        client,
                        ListProjectMilestonesParams {
                            project: kind_item(app, &project, ItemKind::Project)?,
                        },
                    )
                    .await?,
                    "milestones",
                ),
                Milestone::Create { project, name } => (
                    value::<CreateProjectMilestoneMethod>(
                        client,
                        CreateProjectMilestoneParams {
                            project: kind_item(app, &project, ItemKind::Project)?,
                            name: MilestoneName::parse(&name)?,
                        },
                    )
                    .await?,
                    "milestone",
                ),
                Milestone::Rename {
                    project,
                    milestone,
                    name,
                } => (
                    value::<RenameProjectMilestoneMethod>(
                        client,
                        RenameProjectMilestoneParams {
                            project: kind_item(app, &project, ItemKind::Project)?,
                            milestone: parse_milestone_id(&milestone)?,
                            name: MilestoneName::parse(&name)?,
                        },
                    )
                    .await?,
                    "milestone",
                ),
                Milestone::Reorder {
                    project,
                    order,
                    if_order,
                } => (
                    value::<ReorderProjectMilestonesMethod>(
                        client,
                        ReorderProjectMilestonesParams {
                            project: kind_item(app, &project, ItemKind::Project)?,
                            order: parse_milestone_order("order", &order)?,
                            if_order: if_order
                                .as_deref()
                                .map(|raw| parse_milestone_order("if_order", raw))
                                .transpose()?,
                        },
                    )
                    .await?,
                    "milestones-reordered",
                ),
                Milestone::Delete {
                    project,
                    milestone,
                    detach,
                    yes: _,
                } => (
                    value::<DeleteProjectMilestoneMethod>(
                        client,
                        DeleteProjectMilestoneParams {
                            project: kind_item(app, &project, ItemKind::Project)?,
                            milestone: parse_milestone_id(&milestone)?,
                            detach,
                        },
                    )
                    .await?,
                    "milestone-deleted",
                ),
            }
        }
        Command::Task {
            command: Task::Item(command),
        } => item_command(app, client, ItemKind::Task, command).await?,
        Command::Task {
            command:
                Task::Milestone {
                    item,
                    milestone,
                    project,
                    if_version,
                },
        } => {
            require_project_milestones(client)?;
            (
                value::<SetTaskMilestoneMethod>(
                    client,
                    SetTaskMilestoneParams {
                        task: kind_item(app, &item, ItemKind::Task)?,
                        project: kind_item(app, &project, ItemKind::Project)?,
                        milestone: parse_milestone_target(&milestone)?,
                        if_version,
                        if_status: None,
                        if_owner: None,
                    },
                )
                .await?,
                "task-milestone",
            )
        }
        Command::Task {
            command:
                Task::MoveBoard {
                    item,
                    to,
                    status,
                    project,
                    message: raw,
                    if_version,
                    owner_guard,
                },
        } => {
            require_item_move_board(client)?;
            (
                value::<MoveItemBoardMethod>(
                    client,
                    MoveItemBoardParams {
                        item: kind_item(app, &item, ItemKind::Task)?,
                        to_board: to,
                        status,
                        project: app.optional_item(project.as_deref())?,
                        message: message(raw).await?,
                        if_version,
                        if_owner: owner_precondition(client, owner_guard).await?,
                    },
                )
                .await?,
                "moved-board",
            )
        }
        Command::Task {
            command:
                Task::Duplicate {
                    dup,
                    of,
                    repoint_deps,
                    message: raw,
                    owner_guard,
                },
        } => {
            require_item_relations(client)?;
            (
                value::<MarkDuplicateMethod>(
                    client,
                    MarkDuplicateParams {
                        item: app.item(&dup)?,
                        of: app.item(&of)?,
                        repoint_deps,
                        message: message(raw).await?,
                        if_version: None,
                        if_status: None,
                        if_owner: owner_precondition(client, owner_guard).await?,
                    },
                )
                .await?,
                "duplicate",
            )
        }
        Command::Task {
            command: Task::Relate { a, b },
        } => {
            require_item_relations(client)?;
            (
                value::<RelateItemsMethod>(
                    client,
                    RelateItemsParams {
                        a: app.item(&a)?,
                        b: app.item(&b)?,
                    },
                )
                .await?,
                "related",
            )
        }
        Command::Task {
            command: Task::Unrelate { a, b },
        } => {
            require_item_relations(client)?;
            (
                value::<UnrelateItemsMethod>(
                    client,
                    RelateItemsParams {
                        a: app.item(&a)?,
                        b: app.item(&b)?,
                    },
                )
                .await?,
                "unrelated",
            )
        }
        Command::Task {
            command: Task::Dep { command },
        } => dependency_command(app, client, command).await?,
        Command::Task {
            command:
                Task::Find {
                    pull_request,
                    repo,
                    field,
                    link,
                    mine,
                    subscribed,
                    waiting_on,
                    owner,
                    category,
                    mentioned,
                    title,
                    stale,
                    owner_state,
                    sort,
                    page,
                },
        } => {
            if waiting_on.is_some() {
                require_item_waiting(client)?;
            }
            if title.is_some() {
                require_title_search(client)?;
            }
            require_owner_activity_filters(client, stale, owner_state, sort)?;
            if mentioned.is_some() {
                require_mentions(client)?;
            }
            let mentioned = mentioned
                .map(|agent| {
                    if agent.eq_ignore_ascii_case("me") {
                        caller(client)
                    } else {
                        Ok(agent.parse::<AgentLookup>()?)
                    }
                })
                .transpose()?;
            let waiting_on = match waiting_on {
                Some(AgentLookupOrMe::Me) => Some(caller(client)?),
                Some(AgentLookupOrMe::Agent(agent)) => Some(agent),
                None => None,
            };
            (
                value::<FindItemsMethod>(
                    client,
                    FindItemsParams {
                        pull_request: pull_request.map(|reference| reference.to_string()),
                        repo: repo.map(|reference| reference.to_string()),
                        field,
                        link,
                        owner: if mine { Some(caller(client)?) } else { owner },
                        subscriber: if subscribed {
                            Some(caller(client)?)
                        } else {
                            None
                        },
                        waiting_on,
                        category,
                        mentioned,
                        stale_for_secs: stale,
                        owner_state,
                        // The current board (-b or BOARD_SLUG) first, as a picker lists it.
                        prefer_board: if title.is_some()
                            && sort.unwrap_or_default() == board_core::ItemSort::Rank
                        {
                            app.boards.last().cloned()
                        } else {
                            None
                        },
                        title,
                        kind: None,
                        sort: sort.unwrap_or_default(),
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                    },
                )
                .await?,
                "items",
            )
        }
        Command::Project { command } => {
            item_command(app, client, ItemKind::Project, command).await?
        }
        Command::Task {
            command:
                Task::Next {
                    owner,
                    mine,
                    from,
                    to,
                    project,
                    labels,
                    min_priority,
                    message: raw,
                    reopen,
                },
        } => {
            let params = rpc::ClaimNextOwnedTaskParams {
                board: app.board()?,
                from,
                to_status: to,
                project: app.optional_item(project.as_deref())?,
                labels,
                min_priority,
                message: message(raw).await?,
                reopen,
            };
            let claimed = if mine {
                value::<rpc::ClaimNextOwnedTaskMethod>(client, params).await?
            } else {
                value::<ClaimNextTaskMethod>(
                    client,
                    ClaimNextTaskParams {
                        owner,
                        ..params.into()
                    },
                )
                .await?
            };
            (claimed, "next")
        }
        Command::Task {
            command: Task::PurgeRevisions { item, yes: _ },
        } => (
            value::<PurgeDescriptionRevisionsMethod>(
                client,
                PurgeDescriptionRevisionsParams {
                    item: checked_item(app, client, &item, ItemKind::Task).await?,
                },
            )
            .await?,
            "purge-revisions",
        ),
        Command::Comment { command } => match command {
            Comment::Add {
                item,
                body: raw,
                reply_to,
                if_version,
                mentions_members_only,
                progress,
                owner_guard,
                attachments: _,
            } => {
                let params = AddCommentParams {
                    item: app.item(&item)?,
                    body: CommentBody::parse(&body(raw).await?)?,
                    kind: Some(if progress {
                        CommentKind::Progress
                    } else {
                        CommentKind::Comment
                    }),
                    reply_to,
                    if_version,
                    if_owner: owner_precondition(client, owner_guard).await?,
                    mentions_members_only,
                    clear_wait: None,
                };
                (
                    serde_json::to_value(add_comment(client, params).await?)?,
                    "commented",
                )
            }
            Comment::List { item, page, last } => {
                let params = ListCommentsParams {
                    item: app.item(&item)?,
                    limit: last.or(page.limit),
                    after: page.after.map(board_core::PageToken),
                    newest_first: last.is_some(),
                };
                if params.newest_first {
                    let mut comments = client
                        .call_checked::<ListCommentsMethod>(params, |manifest| {
                            let feature = board_protocol::feature::LIST_NEWEST_FIRST;
                            if manifest.has_feature(feature) {
                                Ok(())
                            } else {
                                Err(ClientError::Unsupported(format!(
                                    "daemon does not support {feature}"
                                )))
                            }
                        })
                        .await?;
                    comments.items.reverse();
                    (serde_json::to_value(comments)?, "comments-last")
                } else {
                    (
                        value::<ListCommentsMethod>(client, params).await?,
                        "comments",
                    )
                }
            }
            Comment::Show { comment } => (
                value::<rpc::GetCommentMethod>(client, rpc::GetCommentParams { comment }).await?,
                "comment-shown",
            ),
            Comment::Resolve { root, answer } => (
                value::<ResolveThreadMethod>(client, ResolveThreadParams { root, answer }).await?,
                "thread-resolved",
            ),
            Comment::Reopen { root } => (
                value::<ReopenThreadMethod>(client, ReopenThreadParams { root }).await?,
                "thread-reopened",
            ),
            Comment::Edit {
                comment,
                body: raw,
                if_revision,
            } => (
                value::<rpc::EditCommentMethod>(
                    client,
                    rpc::EditCommentParams {
                        comment,
                        body: CommentBody::parse(&body(raw).await?)?,
                        if_revision,
                    },
                )
                .await?,
                "comment-edited",
            ),
            Comment::Revisions { comment } => (
                value::<rpc::ListCommentRevisionsMethod>(
                    client,
                    rpc::ListCommentRevisionsParams { comment },
                )
                .await?,
                "comment-revisions",
            ),
            Comment::Delete { comment, .. } => (
                value::<rpc::DeleteCommentMethod>(client, rpc::DeleteCommentParams { comment })
                    .await?,
                "comment-deleted",
            ),
            Comment::PurgeRevisions { comment, .. } => (
                value::<rpc::PurgeCommentRevisionsMethod>(
                    client,
                    rpc::DeleteCommentParams { comment },
                )
                .await?,
                "revisions-purged",
            ),
            Comment::React {
                item,
                name,
                comment,
            } => (
                value::<rpc::ReactMethod>(
                    client,
                    rpc::ReactParams {
                        item: app.item(&item)?,
                        comment,
                        name,
                    },
                )
                .await?,
                "reactions",
            ),
            Comment::Unreact {
                item,
                name,
                comment,
            } => (
                value::<rpc::UnreactMethod>(
                    client,
                    rpc::ReactParams {
                        item: app.item(&item)?,
                        comment,
                        name,
                    },
                )
                .await?,
                "reactions",
            ),
            Comment::Reactions { item, comment } => (
                value::<rpc::ListReactionsMethod>(
                    client,
                    rpc::ListReactionsParams {
                        item: app.item(&item)?,
                        comment,
                    },
                )
                .await?,
                "reactions",
            ),
        },
        Command::Attach { .. } | Command::Admin { .. } => {
            bail!("attachment command escaped its command handler")
        }
        Command::Favorite { command } => match command {
            args::Favorite::Add { item } => (
                favorite_call::<rpc::FavoriteMethod>(
                    client,
                    rpc::FavoriteParams {
                        item: app.item(&item)?,
                    },
                )
                .await?,
                "favorited",
            ),
            args::Favorite::Remove { item } => (
                favorite_call::<rpc::UnfavoriteMethod>(
                    client,
                    rpc::FavoriteParams {
                        item: app.item(&item)?,
                    },
                )
                .await?,
                "unfavorited",
            ),
            args::Favorite::List { item, limit, after } => (
                favorite_call::<rpc::ListFavoritesMethod>(
                    client,
                    rpc::ListFavoritesParams {
                        item,
                        limit,
                        after: after.map(board_core::PageToken),
                    },
                )
                .await?,
                "favorites",
            ),
        },
        Command::Wiki { .. } => bail!("wiki command escaped its command handler"),
        Command::View {
            board_ref,
            projects,
            per_status,
        } => (
            value::<GetBoardViewMethod>(
                client,
                GetBoardViewParams {
                    board: board_ref.map_or_else(|| app.board(), Ok)?,
                    kind: kind(projects),
                    per_status,
                },
            )
            .await?,
            "view",
        ),
        Command::Activity {
            all_boards,
            projects,
            source,
            kinds,
            since,
            page,
        } => {
            let (board, project) = if all_boards {
                (None, None)
            } else if let Some(project) = projects.first() {
                (None, Some(app.item(project)?))
            } else {
                (Some(app.board()?), None)
            };
            let project_filters = if all_boards && !projects.is_empty() {
                Some(
                    projects
                        .iter()
                        .map(|project| project.parse())
                        .collect::<Result<Vec<ItemRef>, _>>()?,
                )
            } else {
                None
            };
            let params = ActivityParams {
                all_boards: all_boards.then_some(true),
                source,
                boards: (all_boards && app.board_explicit).then(|| app.boards.clone()),
                projects: project_filters,
                board,
                project,
                item: None,
                kinds: (!kinds.is_empty()).then_some(kinds),
                since,
                limit: page.limit,
                after: page.after.map(board_core::PageToken),
            };
            let uses_filters = params.all_boards.is_some()
                || params.source.is_some()
                || params.boards.is_some()
                || params.projects.is_some();
            let activity = if uses_filters {
                let unsupported = || ApiError::unsupported("activity filters are unavailable");
                let mut hosted_without_filters = false;
                let reply = client
                    .call_checked::<ActivityMethod>(params, |manifest| {
                        let supports_filters =
                            manifest.has_feature(board_protocol::feature::ACTIVITY_FILTERS);
                        hosted_without_filters = !supports_filters
                            && manifest
                                .has_feature(board_protocol::feature::BOARD_JOIN_REQUIRES_GRANT);
                        // Hosted daemons can return their own refusal.
                        if supports_filters || hosted_without_filters {
                            Ok(())
                        } else {
                            Err(unsupported().into())
                        }
                    })
                    .await;
                match (hosted_without_filters, reply) {
                    (true, Ok(_)) => return Err(unsupported().into()),
                    // Older hosted daemons ignore all_boards and require a single scope.
                    (true, Err(ClientError::Api(error)))
                        if all_boards
                            && error
                                == ApiError::invalid_request(
                                    "exactly one of board, project or item is required",
                                ) =>
                    {
                        return Err(unsupported().into());
                    }
                    (_, reply) => reply?,
                }
            } else {
                client.call::<ActivityMethod>(params).await?
            };
            (serde_json::to_value(activity)?, "activity")
        }
        Command::Daemon { .. }
        | Command::Watch { .. }
        | Command::Web
        | Command::Agent { .. }
        | Command::Whoami
        | Command::Filter { .. }
        | Command::Inbox { .. }
        | Command::Settings { .. }
        | Command::Mcp { .. } => bail!("command was not dispatched"),
        Command::Task {
            command: Task::Wait { .. },
        } => bail!("task wait was handled before dispatch"),
        Command::Task {
            command: Task::Answer { .. },
        } => bail!("task answer was handled before dispatch"),
    })
}

fn wrong_kind(kind: ItemKind) -> anyhow::Error {
    ApiError::invalid_request(format!("expected a {} item", kind.as_str())).into()
}

/// Stale, owner-state and activity-sort filters need a daemon that knows
/// them: an older one would ignore the fields and return an unfiltered list.
fn require_presence(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::PRESENCE)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support presence".into()).into())
    }
}

fn require_owner_activity(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_OWNER_ACTIVITY)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support item.owner_activity".into()).into())
    }
}

fn require_owner_activity_filters(
    client: &Client,
    stale: Option<u64>,
    owner_state: Option<board_core::AgentState>,
    sort: Option<board_core::ItemSort>,
) -> Result<()> {
    if stale.is_some()
        || owner_state.is_some()
        || sort.is_some_and(|sort| sort != board_core::ItemSort::Rank)
    {
        require_owner_activity(client)
    } else {
        Ok(())
    }
}

fn require_task_dependencies(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::TASK_DEPENDENCIES)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support task.dependencies".into()).into())
    }
}

async fn require_cross_board_dependencies(
    client: &Client,
    dependent_board: board_core::BoardId,
    dependencies: &[ItemRef],
) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::TASK_CROSS_BOARD_DEPENDENCIES)
    {
        return Ok(());
    }
    for dependency in dependencies {
        let item = client
            .call::<GetItemMethod>(GetItemParams {
                item: dependency.clone(),
            })
            .await?;
        if item.item.card.board_id != dependent_board {
            return Err(ClientError::Unsupported(
                "daemon does not support task.cross_board_dependencies".into(),
            )
            .into());
        }
    }
    Ok(())
}

fn require_mentions(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::MENTIONS)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support mentions".into()).into())
    }
}

fn require_delivery_urgency(client: &Client) -> Result<()> {
    Ok(delivery_urgency(&client.welcome().manifest)?)
}

/// The check of [`require_delivery_urgency`] on any manifest. An urgent send
/// and a `delivery.urgent-senders` write also run it on the welcome of the
/// connection that sends them (`Client::call_checked`): an older daemon that
/// replaced the one this client connected to would ignore the field.
fn delivery_urgency(manifest: &board_protocol::Manifest) -> Result<(), ClientError> {
    if manifest.has_feature(board_protocol::feature::DELIVERY_URGENCY) {
        Ok(())
    } else {
        Err(ClientError::Unsupported(
            "daemon does not support delivery.urgency".into(),
        ))
    }
}

/// An older daemon would ignore `delivery_prefs` (feature `delivery.lanes`).
fn require_delivery_lanes(client: &Client) -> Result<()> {
    Ok(delivery_lanes(&client.welcome().manifest)?)
}

/// The check of [`require_delivery_lanes`] on any manifest. An update with
/// `delivery_prefs` also runs it on the welcome of the connection that sends
/// it ([`update_agent`]), as an urgent send does.
fn delivery_lanes(manifest: &board_protocol::Manifest) -> Result<(), ClientError> {
    if manifest.has_feature(board_protocol::feature::DELIVERY_LANES) {
        Ok(())
    } else {
        Err(ClientError::Unsupported(
            "daemon does not support delivery.lanes".into(),
        ))
    }
}

/// Sends `update_agent`. With `delivery_prefs` it reads `delivery.lanes` in
/// the welcome of the connection that carries the request: an older daemon
/// that replaced the one this client connected to would ignore the field.
async fn update_agent(
    client: &Client,
    params: UpdateAgentParams,
) -> Result<<UpdateAgentMethod as Method>::Result, ClientError> {
    if params.delivery_prefs.is_some() {
        client
            .call_checked::<UpdateAgentMethod>(params, delivery_lanes)
            .await
    } else {
        client.call::<UpdateAgentMethod>(params).await
    }
}

fn check_comment_features(
    manifest: &board_protocol::Manifest,
    if_version: bool,
    mentions_members_only: bool,
) -> Result<(), ClientError> {
    for (required, feature) in [
        (if_version, board_protocol::feature::COMMENT_IF_VERSION),
        (
            mentions_members_only,
            board_protocol::feature::COMMENT_MENTIONS_MEMBERS_ONLY,
        ),
    ] {
        if required && !manifest.has_feature(feature) {
            return Err(ClientError::Unsupported(format!(
                "daemon does not support {feature}"
            )));
        }
    }
    Ok(())
}

/// Check the manifest on the connection that sends the comment. A daemon
/// that replaced the startup daemon might ignore the requested guard.
pub(crate) async fn add_comment(
    client: &Client,
    params: AddCommentParams,
) -> Result<rpc::CommentWritten> {
    let if_version = params.if_version.is_some();
    let mentions_members_only = params.mentions_members_only;
    let added = if if_version || mentions_members_only {
        client
            .call_checked::<AddCommentMethod>(params, |manifest| {
                check_comment_features(manifest, if_version, mentions_members_only)
            })
            .await?
    } else {
        client.call::<AddCommentMethod>(params).await?
    };
    Ok(added)
}

/// The check of `task ask --clear --wait` on any manifest (`wait.identity`).
fn wait_identity(manifest: &board_protocol::Manifest) -> Result<(), ClientError> {
    if manifest.has_feature(board_protocol::feature::WAIT_IDENTITY) {
        Ok(())
    } else {
        Err(ClientError::Unsupported(
            "daemon does not support wait.identity".into(),
        ))
    }
}

fn require_board_watch(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::BOARD_WATCH)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support board.watch".into()).into())
    }
}

fn require_member_removal_release(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::BOARD_MEMBER_REMOVAL_RELEASE)
    {
        Ok(())
    } else {
        Err(
            ClientError::Unsupported("daemon does not support board.member_removal_release".into())
                .into(),
        )
    }
}

fn require_item_waiting(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_WAITING)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support item.waiting".into()).into())
    }
}

fn require_wait_questions(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::WAIT_QUESTIONS)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support wait.questions".into()).into())
    }
}

fn require_creator_subscription(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_CREATOR_SUBSCRIPTION)
    {
        Ok(())
    } else {
        Err(
            ClientError::Unsupported("daemon does not support item.creator_subscription".into())
                .into(),
        )
    }
}

fn require_title_search(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_TITLE_SEARCH)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported(
            "daemon does not support item.title_search (task find --title); upgrade boardd".into(),
        )
        .into())
    }
}

fn require_unified_column(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::BOARD_UNIFIED_COLUMN)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported(
            "daemon does not support board.unified_column (task list --all-boards); upgrade boardd"
                .into(),
        )
        .into())
    }
}

fn require_item_relations(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_RELATIONS)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support item.relations".into()).into())
    }
}

fn require_item_move_board(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::ITEM_MOVE_BOARD)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support item.move_board".into()).into())
    }
}

fn require_board_alias_release(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::BOARD_ALIAS_RELEASE)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support board.alias_release".into()).into())
    }
}

fn require_comment_threads(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::COMMENT_THREADS)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support comment.threads".into()).into())
    }
}

fn require_project_milestones(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::PROJECT_MILESTONES)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support project.milestones".into()).into())
    }
}

fn parse_milestone_id(raw: &str) -> Result<MilestoneId, CoreError> {
    raw.parse::<MilestoneId>()
}

fn parse_milestone_target(raw: &str) -> Result<Option<MilestoneId>, CoreError> {
    if raw.trim().eq_ignore_ascii_case("none") {
        Ok(None)
    } else {
        raw.parse::<MilestoneId>().map(Some)
    }
}

fn parse_milestone_order(field: &'static str, raw: &str) -> Result<Vec<MilestoneId>, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(CoreError::invalid(field, "contains an empty id"));
        }
        let id = part.parse::<MilestoneId>()?;
        if ids.len() >= board_core::limits::MAX_PROJECT_MILESTONES {
            return Err(CoreError::invalid(
                field,
                format!(
                    "must have at most {} ids",
                    board_core::limits::MAX_PROJECT_MILESTONES
                ),
            ));
        }
        ids.push(id);
    }
    Ok(ids)
}

fn validate_milestone_command(command: &Command) -> Result<()> {
    match command {
        Command::Milestone { command } => match command {
            Milestone::List { .. } => {}
            Milestone::Create { name, .. } => {
                MilestoneName::parse(name)?;
            }
            Milestone::Rename {
                milestone, name, ..
            } => {
                parse_milestone_id(milestone)?;
                MilestoneName::parse(name)?;
            }
            Milestone::Reorder {
                order, if_order, ..
            } => {
                parse_milestone_order("order", order)?;
                if let Some(raw) = if_order {
                    parse_milestone_order("if_order", raw)?;
                }
            }
            Milestone::Delete { milestone, .. } => {
                parse_milestone_id(milestone)?;
            }
        },
        Command::Task {
            command: Task::Milestone { milestone, .. },
        } => {
            parse_milestone_target(milestone)?;
        }
        _ => {}
    }
    Ok(())
}

async fn update_task_dependencies(
    app: &App,
    client: &Client,
    task: &str,
    add: Vec<String>,
    remove: Vec<String>,
) -> Result<Value> {
    let item = kind_item(app, task, ItemKind::Task)?;
    let add_dependencies = add
        .iter()
        .map(|reference| app.item(reference))
        .collect::<Result<Vec<_>>>()?;
    let remove_dependencies = remove
        .iter()
        .map(|reference| app.item(reference))
        .collect::<Result<Vec<_>>>()?;
    let dependent = client
        .call::<GetItemMethod>(GetItemParams { item: item.clone() })
        .await?;
    let dependencies = add_dependencies
        .iter()
        .chain(&remove_dependencies)
        .cloned()
        .collect::<Vec<_>>();
    require_cross_board_dependencies(client, dependent.item.card.board_id, &dependencies).await?;
    value::<UpdateItemMethod>(
        client,
        UpdateItemParams {
            appearance: board_core::appearance::ProjectAppearancePatch::default(),
            estimate: None,
            due: None,
            item,
            kind: Some(ItemKind::Task),
            title: None,
            description: None,
            priority: None,
            add_labels: Vec::new(),
            remove_labels: Vec::new(),
            add_pull_requests: Vec::new(),
            remove_pull_requests: Vec::new(),
            add_dependencies,
            remove_dependencies,
            create_missing: false,
            add_links: Vec::new(),
            remove_links: Vec::new(),
            set_fields: board_core::ItemFields::new(),
            unset_fields: std::collections::BTreeSet::new(),
            project: None,
            parent: None,
            if_version: None,
            if_owner: None,
        },
    )
    .await
}

async fn dependency_command(
    app: &App,
    client: &Client,
    command: Dep,
) -> Result<(Value, &'static str)> {
    require_task_dependencies(client)?;
    Ok(match command {
        Dep::Add { task, dependencies } => (
            update_task_dependencies(app, client, &task, dependencies, Vec::new()).await?,
            "updated",
        ),
        Dep::Rm { task, dependencies } => (
            update_task_dependencies(app, client, &task, Vec::new(), dependencies).await?,
            "updated",
        ),
        Dep::List { task } => {
            let item = checked_item(app, client, &task, ItemKind::Task).await?;
            let detail = client.call::<GetItemMethod>(GetItemParams { item }).await?;
            if app.json {
                (
                    serde_json::to_value(detail.item.dependencies)?,
                    "dependencies",
                )
            } else {
                (
                    json!({
                        "dependencies": detail.item.dependencies,
                        "dependents": detail.item.dependents,
                    }),
                    "dependencies",
                )
            }
        }
    })
}

/// Parses an item reference for a mutation. An id's kind is checked here;
/// any other reference is checked by the daemon through the request's `kind`,
/// after its idempotency ledger, so a keyed retry replays even when the key
/// now names an item of the other kind.
fn kind_item(app: &App, raw: &str, kind: ItemKind) -> Result<ItemRef> {
    let item = app.item(raw)?;
    match &item {
        ItemRef::Id(id) if id.kind() != kind => Err(wrong_kind(kind)),
        _ => Ok(item),
    }
}

/// Resolves an item reference for a read, checks its kind and returns the
/// item's immutable id, so the read that follows cannot reach another item
/// that took the key or number in between.
async fn checked_item(app: &App, client: &Client, raw: &str, kind: ItemKind) -> Result<ItemRef> {
    let item = kind_item(app, raw, kind)?;
    if matches!(item, ItemRef::Id(_)) {
        return Ok(item);
    }
    let info = client.call::<GetItemMethod>(GetItemParams { item }).await?;
    if info.item.card.kind == kind {
        Ok(ItemRef::Id(info.item.card.id))
    } else {
        Err(wrong_kind(kind))
    }
}

async fn project_write<M: Method>(
    client: &Client,
    params: M::Params,
    appearance: bool,
) -> Result<Value> {
    if !appearance {
        return value::<M>(client, params).await;
    }
    let result = client
        .call_checked::<M>(params, |manifest| {
            if manifest.has_feature(board_protocol::feature::PROJECT_APPEARANCE) {
                Ok(())
            } else {
                Err(ClientError::Unsupported(
                    "daemon does not support project.appearance".into(),
                ))
            }
        })
        .await?;
    Ok(serde_json::to_value(result)?)
}

async fn project_update(client: &Client, params: UpdateItemParams) -> Result<Value> {
    let use_appearance = !params.appearance.is_empty();
    project_write::<UpdateItemMethod>(client, params, use_appearance).await
}

async fn item_command(
    app: &App,
    client: &Client,
    kind: ItemKind,
    command: Item,
) -> Result<(Value, &'static str)> {
    let uses_history_since = matches!(&command, Item::History { since: Some(_), .. });
    if matches!(&command, Item::Ask { .. }) {
        require_item_waiting(client)?;
    }
    let uses_dependencies = match &command {
        Item::Create { dependencies, .. } => !dependencies.is_empty(),
        Item::List {
            blocked, unblocked, ..
        } => *blocked || *unblocked,
        _ => false,
    };
    if uses_dependencies && kind == ItemKind::Project {
        return Err(
            ApiError::invalid_request("dependencies and blocked filters are task-only").into(),
        );
    }
    if uses_dependencies {
        require_task_dependencies(client)?;
    }
    let uses_pull_requests = match &command {
        Item::Create { pull_requests, .. } => !pull_requests.is_empty(),
        Item::Update {
            add_pull_requests,
            remove_pull_requests,
            ..
        } => !add_pull_requests.is_empty() || !remove_pull_requests.is_empty(),
        Item::List {
            pull_request, repo, ..
        } => pull_request.is_some() || repo.is_some(),
        _ => false,
    };
    let uses_subscription_levels = matches!(&command, Item::Subscribe { level: Some(_), .. });
    let uses_estimates = matches!(
        &command,
        Item::Create {
            estimate: Some(_),
            ..
        } | Item::Update {
            estimate: Some(_),
            ..
        }
    );
    if uses_estimates {
        require_item_estimate(client)?;
    }
    let uses_due = matches!(
        &command,
        Item::Create { due: Some(_), .. } | Item::Update { due: Some(_), .. }
    );
    if uses_due {
        require_item_due(client)?;
    }
    if uses_history_since
        && !client
            .welcome()
            .manifest
            .has_feature(board_protocol::feature::ACTIVITY)
    {
        return Err(ClientError::Unsupported("daemon does not support activity".into()).into());
    }
    if uses_pull_requests
        && !client
            .welcome()
            .manifest
            .has_feature(board_protocol::feature::TASK_PULL_REQUESTS)
    {
        return Err(
            ClientError::Unsupported("daemon does not support task.pull_requests".into()).into(),
        );
    }
    if uses_subscription_levels
        && !client
            .welcome()
            .manifest
            .has_feature(board_protocol::feature::ITEM_SUBSCRIPTION_LEVELS)
    {
        return Err(ClientError::Unsupported(
            "daemon does not support item.subscription_levels".into(),
        )
        .into());
    }
    Ok(match command {
        Item::Create {
            title,
            appearance,
            key,
            status,
            description: raw,
            owner,
            subscribers,
            project,
            parent,
            priority,
            estimate,
            due,
            labels,
            create_labels,
            links,
            fields,
            pull_requests,
            dependencies,
            creator_level,
        } => (
            {
                let board = app.board()?;
                let dependencies = dependencies
                    .iter()
                    .map(|reference| app.item(reference))
                    .collect::<Result<Vec<_>>>()?;
                if !client
                    .welcome()
                    .manifest
                    .has_feature(board_protocol::feature::TASK_CROSS_BOARD_DEPENDENCIES)
                {
                    let board_info = client
                        .call::<GetBoardMethod>(GetBoardParams {
                            board: board.clone(),
                        })
                        .await?;
                    require_cross_board_dependencies(client, board_info.board.id, &dependencies)
                        .await?;
                }
                let use_appearance = appearance.icon.is_some() || appearance.color.is_some();
                project_write::<CreateItemMethod>(
                    client,
                    CreateItemParams {
                        appearance: board_core::appearance::ProjectAppearance {
                            icon: appearance.icon,
                            color: appearance.color,
                        },
                        estimate,
                        due,
                        board,
                        kind,
                        title,
                        key,
                        status,
                        description: description(raw).await?,
                        owner,
                        subscribers,
                        project: app.optional_item(project.as_deref())?,
                        parent: app.optional_item(parent.as_deref())?,
                        priority,
                        labels,
                        create_missing: create_labels,
                        links,
                        fields: field_map(fields),
                        position: None,
                        pull_requests: pull_requests
                            .into_iter()
                            .map(|reference| reference.to_string())
                            .collect(),
                        dependencies,
                        creator_level: match creator_level {
                            Some(level) => {
                                require_creator_subscription(client)?;
                                Some(level)
                            }
                            None => None,
                        },
                    },
                    use_appearance,
                )
                .await?
            },
            "created",
        ),
        // clap rejects every other filter next to --all-boards.
        Item::List {
            all_boards: true,
            category,
            page,
            ..
        } => {
            if kind == ItemKind::Project {
                return Err(ApiError::invalid_request("--all-boards lists tasks only").into());
            }
            require_unified_column(client)?;
            let category = category
                .ok_or_else(|| ApiError::invalid_request("--all-boards requires --category"))?;
            // Only boards named with -b/--board narrow it; BOARD_SLUG alone does not.
            let boards = if app.board_explicit {
                app.boards.clone()
            } else {
                Vec::new()
            };
            (
                value::<GetUnifiedColumnMethod>(
                    client,
                    GetUnifiedColumnParams {
                        category,
                        boards,
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                    },
                )
                .await?,
                "unified",
            )
        }
        item @ Item::List {
            filter: Some(_), ..
        } => (query::list(app, client, kind, &item).await?, "query"),
        Item::List {
            status,
            owner,
            unowned,
            mine,
            subscribed,
            project,
            label,
            parent,
            blocked,
            unblocked,
            pull_request,
            repo,
            field,
            stale,
            owner_state,
            sort,
            page,
            ..
        } => {
            require_owner_activity_filters(client, stale, owner_state, sort)?;
            (
                value::<ListItemsMethod>(
                    client,
                    ListItemsParams {
                        board: app.board()?,
                        kind,
                        status,
                        owner: if mine { Some(caller(client)?) } else { owner },
                        unowned,
                        subscriber: if subscribed {
                            Some(caller(client)?)
                        } else {
                            None
                        },
                        project: app.optional_item(project.as_deref())?,
                        label,
                        pull_request: pull_request.map(|reference| reference.to_string()),
                        repo: repo.map(|reference| reference.to_string()),
                        parent: app.optional_item(parent.as_deref())?,
                        stale_for_secs: stale,
                        owner_state,
                        sort: sort.unwrap_or_default(),
                        field,
                        blocked: if blocked {
                            Some(true)
                        } else if unblocked {
                            Some(false)
                        } else {
                            None
                        },
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                    },
                )
                .await?,
                "items",
            )
        }
        Item::Query(_) => bail!("query was handled before dispatch"),
        Item::Show { item } => {
            let item = checked_item(app, client, &item, kind).await?;
            (
                value::<GetItemMethod>(client, GetItemParams { item }).await?,
                "show",
            )
        }
        Item::Ask {
            item,
            replace,
            clear,
            force,
            reactivate,
            wait,
            if_version,
            agent,
            question,
            questions,
        } => {
            let item = kind_item(app, &item, kind)?;
            if reactivate {
                // An older daemon has no `reactivate_wait`.
                if !client
                    .welcome()
                    .manifest
                    .has_feature(board_protocol::feature::WAIT_REACTIVATE)
                {
                    return Err(ClientError::Unsupported(
                        "daemon does not support wait.reactivate".into(),
                    )
                    .into());
                }
                let mut reactivated = client
                    .call::<ReactivateWaitMethod>(ReactivateWaitParams {
                        item,
                        kind: Some(kind),
                        wait,
                        if_version: None,
                        if_owner: None,
                    })
                    .await?;
                let card = &mut reactivated.item;
                if let Some(id) = wait.filter(|_| !app.json) {
                    card.waits.retain(|entry| entry.wait_id == id);
                    if card.wait_id != wait {
                        card.waiting_questions = None;
                        let count = card.waits.first().and_then(|row| row.question_count);
                        if count.is_some() {
                            let params = rpc::GetWaitParams {
                                item: ItemRef::Id(card.id),
                                kind: Some(kind),
                                wait,
                                agent: None,
                                asker: None,
                            };
                            let read = client.call::<rpc::GetWaitMethod>(params).await;
                            if let Some(group) = read.ok().and_then(|result| result.wait)
                                && group.wait_id == id
                            {
                                card.waiting_questions = group.questions;
                            }
                        }
                    }
                }
                (serde_json::to_value(reactivated)?, "restored")
            } else if clear {
                let manifest = &client.welcome().manifest;
                let params = ClearWaitingParams {
                    item,
                    kind: Some(kind),
                    wait,
                    agent: None,
                    asker: None,
                    force,
                    reason: None,
                    if_version,
                    if_owner: None,
                };
                // An older daemon ignores `wait`, so the clear would not be
                // guarded: check `wait.identity` first and again on the
                // connection that sends it.
                let cleared = if wait.is_some() {
                    wait_identity(manifest)?;
                    client
                        .call_checked::<ClearWaitingMethod>(params, wait_identity)
                        .await?
                } else {
                    client.call::<ClearWaitingMethod>(params).await?
                };
                (serde_json::to_value(cleared)?, "waiting")
            } else {
                let agent = agent.context("ask requires an agent")?;
                let (question, questions) = if let Some(source) = questions {
                    require_wait_questions(client)?;
                    let questions = answer::read_json::<Vec<WaitQuestion>>(&source).await?;
                    let (questions, rendered) = board_core::render_wait_questions(questions)?;
                    (rendered, Some(questions))
                } else {
                    let question = question.context("ask requires a question")?;
                    (WaitingQuestion::parse(&body(question).await?)?, None)
                };
                let mut written = client
                    .call::<SetWaitingMethod>(SetWaitingParams {
                        item,
                        kind: Some(kind),
                        agent: agent.clone(),
                        question,
                        questions: questions.clone(),
                        replace,
                        replace_wait: None,
                        if_version: None,
                        if_owner: None,
                    })
                    .await?;
                if !app.json && !written.item.deleted {
                    written.item.waits.retain(|entry| match &agent {
                        AgentLookup::Id(id) => entry.agent.id == *id,
                        AgentLookup::Name(name) => entry.agent.name == *name,
                    });
                    if !written.item.waits.is_empty() {
                        written.item.waiting_questions = questions;
                    }
                }
                (serde_json::to_value(written)?, "asked")
            }
        }
        Item::History {
            item,
            since,
            revision,
            compact,
            page,
        } => {
            let item = checked_item(app, client, &item, kind).await?;
            if let Some(revision) = revision {
                (
                    value::<GetDescriptionRevisionMethod>(
                        client,
                        GetDescriptionRevisionParams { item, revision },
                    )
                    .await?,
                    "revision",
                )
            } else {
                let mut history = value::<ItemHistoryMethod>(
                    client,
                    ItemHistoryParams {
                        item,
                        since,
                        limit: page.limit,
                        after: page.after.map(board_core::PageToken),
                        newest_first: false,
                    },
                )
                .await?;
                if compact {
                    let groups = compact::history_groups(&history);
                    history["groups"] = serde_json::to_value(groups)?;
                }
                (history, "history")
            }
        }
        Item::Update {
            item,
            appearance,
            clear_icon,
            clear_color,
            title,
            description: raw,
            priority,
            estimate,
            due,
            labels,
            unlabels,
            add_pull_requests,
            remove_pull_requests,
            create_labels,
            links,
            set_fields,
            unset_fields,
            project,
            no_project,
            parent,
            no_parent,
            if_version,
            owner_guard,
        } => (
            project_update(
                client,
                UpdateItemParams {
                    appearance: board_core::appearance::ProjectAppearancePatch {
                        icon: if clear_icon {
                            Some(None)
                        } else {
                            appearance.icon.map(Some)
                        },
                        color: if clear_color {
                            Some(None)
                        } else {
                            appearance.color.map(Some)
                        },
                    },
                    estimate: estimate.map(|patch| patch.0),
                    due: due.map(|patch| patch.0),
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    title,
                    description: description(raw).await?,
                    priority,
                    add_labels: labels,
                    remove_labels: unlabels,
                    add_pull_requests: add_pull_requests
                        .into_iter()
                        .map(|reference| reference.to_string())
                        .collect(),
                    remove_pull_requests: remove_pull_requests
                        .into_iter()
                        .map(|reference| reference.to_string())
                        .collect(),
                    add_dependencies: Vec::new(),
                    remove_dependencies: Vec::new(),
                    create_missing: create_labels,
                    add_links: links,
                    remove_links: Vec::new(),
                    set_fields: field_map(set_fields),
                    unset_fields: unset_fields.into_iter().collect(),
                    project: if no_project {
                        Some(None)
                    } else {
                        app.optional_item(project.as_deref())?.map(Some)
                    },
                    parent: if no_parent {
                        Some(None)
                    } else {
                        app.optional_item(parent.as_deref())?.map(Some)
                    },
                    if_version,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "updated",
        ),
        Item::Move {
            item,
            status,
            top,
            bottom,
            before,
            after,
            message: raw,
            if_version,
            if_status,
            owner_guard,
        } => {
            let position = if top {
                Some(PositionParam::Top)
            } else if bottom {
                Some(PositionParam::Bottom)
            } else if let Some(raw) = before {
                Some(PositionParam::Before(app.item(&raw)?))
            } else if let Some(raw) = after {
                Some(PositionParam::After(app.item(&raw)?))
            } else {
                None
            };
            (
                value::<MoveItemMethod>(
                    client,
                    MoveItemParams {
                        item: kind_item(app, &item, kind)?,
                        kind: Some(kind),
                        to: MoveToParam { status, position },
                        message: message(raw).await?,
                        if_version,
                        if_status,
                        if_owner: owner_precondition(client, owner_guard).await?,
                    },
                )
                .await?,
                "moved",
            )
        }
        Item::Claim {
            item,
            owner,
            to,
            steal,
            reopen,
            message: raw,
            if_version,
            if_status,
            owner_guard,
        } => (
            value::<ClaimItemMethod>(
                client,
                ClaimItemParams {
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    owner,
                    to_status: to,
                    steal,
                    reopen,
                    message: message(raw).await?,
                    if_version,
                    if_status,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "claimed",
        ),
        Item::Release {
            item,
            to,
            message: raw,
            steal,
            if_version,
            if_status,
            owner_guard,
        } => (
            value::<ReleaseItemMethod>(
                client,
                ReleaseItemParams {
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    to_status: to,
                    message: message(raw).await?,
                    steal,
                    if_version,
                    if_status,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "released",
        ),
        Item::Heartbeat { item } => {
            require_owner_activity(client)?;
            (
                value::<HeartbeatItemMethod>(
                    client,
                    HeartbeatItemParams {
                        item: kind_item(app, &item, kind)?,
                        kind: Some(kind),
                    },
                )
                .await?,
                "heartbeat",
            )
        }
        Item::Delete {
            item,
            cascade,
            detach,
            yes: _,
            owner_guard,
        } => (
            value::<DeleteItemMethod>(
                client,
                DeleteItemParams {
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    cascade,
                    detach,
                    if_version: None,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "deleted",
        ),
        Item::Own {
            item,
            owner,
            none: _,
            steal,
            message: raw,
            if_version,
            owner_guard,
        } => (
            value::<SetOwnerMethod>(
                client,
                SetOwnerParams {
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    owner,
                    message: message(raw).await?,
                    steal,
                    if_version,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "owned",
        ),
        Item::Subscribe {
            item,
            agents,
            level,
            if_version,
            owner_guard,
        } => (
            value::<AddSubscribersMethod>(
                client,
                AddSubscribersParams {
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    agents: if agents.is_empty() {
                        vec![caller(client)?]
                    } else {
                        agents
                    },
                    level,
                    if_version,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "subscribed",
        ),
        Item::Unsubscribe {
            item,
            agents,
            if_version,
            owner_guard,
        } => (
            value::<RemoveSubscribersMethod>(
                client,
                RemoveSubscribersParams {
                    item: kind_item(app, &item, kind)?,
                    kind: Some(kind),
                    agents: if agents.is_empty() {
                        vec![caller(client)?]
                    } else {
                        agents
                    },
                    if_version,
                    if_owner: owner_precondition(client, owner_guard).await?,
                },
            )
            .await?,
            "unsubscribed",
        ),
    })
}

async fn stopped(app: &App) -> Result<()> {
    let until = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let home = app.home.clone();
        let released = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
            if home.join("run/daemon.json").try_exists()? {
                return Ok(false);
            }
            let lock = match std::fs::File::open(home.join("run/boardd.lock")) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(error) => return Err(error),
            };
            // Dropping the temporary guard releases our probe immediately.
            match lock.try_lock() {
                Ok(()) => Ok(true),
                Err(std::fs::TryLockError::WouldBlock) => Ok(false),
                Err(std::fs::TryLockError::Error(error)) => Err(error),
            }
        })
        .await??;
        if released {
            return Ok(());
        }
        if tokio::time::Instant::now() >= until {
            bail!("daemon did not stop within 10 seconds");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn daemon(app: &App, command: Daemon) -> Result<u8> {
    // A restart stops the daemon first: refuse it under launchd before that, so
    // it cannot leave the agent stopped. `start` reports a running daemon as
    // before, and its spawn path refuses on its own when none is running.
    if matches!(command, Daemon::Restart) {
        board_client::check_daemon_start(&app.home).await?;
    }
    let result = match command {
        Daemon::Stop => {
            let client = app.connect(false).await?;
            let result = value::<ShutdownMethod>(&client, ShutdownParams {}).await?;
            stopped(app).await?;
            if app.json {
                println!("{result}");
            } else {
                println!("stopped");
            }
            return Ok(0);
        }
        Daemon::Status => {
            value::<DaemonStatusMethod>(&app.connect(false).await?, DaemonStatusParams {}).await?
        }
        Daemon::Restart => {
            match app.connect(false).await {
                Ok(client) => {
                    client.call::<ShutdownMethod>(ShutdownParams {}).await?;
                    stopped(app).await?;
                }
                Err(error)
                    if error
                        .downcast_ref::<ClientError>()
                        .is_some_and(|e| matches!(e, ClientError::NotRunning)) => {}
                Err(error) => return Err(error),
            }
            value::<DaemonStatusMethod>(&app.connect(true).await?, DaemonStatusParams {}).await?
        }
        Daemon::Start { foreground: false } => {
            value::<DaemonStatusMethod>(&app.connect(true).await?, DaemonStatusParams {}).await?
        }
        Daemon::Start { foreground: true } => return foreground(app).await,
    };
    if app.json {
        println!("{result}");
    } else {
        let delivery = match (
            result["delivery_held"].as_u64(),
            result["delivery_unresolved"].as_u64(),
        ) {
            (Some(held), Some(unresolved)) => {
                format!(" delivery-held={held} delivery-unresolved={unresolved}")
            }
            _ => String::new(),
        };
        let skipped = result["delivery_skipped"]
            .as_u64()
            .map_or_else(String::new, |count| format!(" delivery-skipped={count}"));
        println!(
            "running pid={} {} fleet-bin={}{delivery}{skipped}",
            result["pid"],
            result["http_url"].as_str().unwrap_or(""),
            result["fleet_bin"].as_str().unwrap_or("not found")
        );
    }
    Ok(0)
}

async fn foreground(app: &App) -> Result<u8> {
    board_client::prepare_daemon_start(&app.home).await?;
    // Resolving and testing executable files uses filesystem/process operations.
    let binary = board_client::resolve_boardd(None).await?;
    let mut command = tokio::process::Command::new(&binary);
    for name in board_client::scrubbed_env_names() {
        command.env_remove(name);
    }
    let mut child = command
        .arg("--home")
        .arg(&app.home)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .context("start attached boardd")?;
    // The same progress-aware wait as an auto-start, not a
    // fixed 10 s: a slow but progressing boardd is waited for, a stalled one
    // fails with its last phase. boardd's own exit code (3: already running)
    // is the answer when it exits first.
    let options = app.options(false, Credential::LocalAdmin);
    let client = match Client::wait_for_spawned(
        options,
        &mut child,
        &binary,
        board_client::SpawnWait::FOREGROUND,
    )
    .await
    {
        Ok(client) => client,
        Err(error) => {
            if let Some(status) = child.try_wait()? {
                return Ok(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1));
            }
            child.kill().await?;
            return Err(error.into());
        }
    };
    let result = value::<DaemonStatusMethod>(&client, DaemonStatusParams {}).await?;
    if app.json {
        println!("{result}");
    } else {
        println!("running pid={}", result["pid"]);
    }
    Ok(u8::try_from(child.wait().await?.code().unwrap_or(1)).unwrap_or(1))
}

fn identity_supplied(app: &App) -> bool {
    app.agent.is_some() || std::env::var_os("BOARD_AGENT_TOKEN").is_some()
}

async fn identity_available(app: &App) -> Result<bool> {
    if identity_supplied(app) {
        return Ok(true);
    }
    match identity::resolve(&app.home, app.agent.as_ref()).await {
        Ok(_) => Ok(true),
        Err(error) if error.downcast_ref::<identity::MissingIdentity>().is_some() => Ok(false),
        Err(error) => Err(error),
    }
}

fn repoint_idempotency_key(app: &App) -> Result<Option<board_core::IdempotencyKey>> {
    let Some(key) = app.idempotency_key.as_ref() else {
        return Ok(None);
    };
    let suffix = ":repoint";
    let raw = if key.as_str().len() + suffix.len() <= board_core::limits::MAX_IDEMPOTENCY_KEY_LEN {
        format!("{}{suffix}", key.as_str())
    } else {
        let digest = Sha256::digest(key.as_str().as_bytes());
        let mut compact = String::with_capacity("repoint:".len() + digest.len() * 2);
        compact.push_str("repoint:");
        for byte in digest {
            use std::fmt::Write as _;
            write!(&mut compact, "{byte:02x}")?;
        }
        compact
    };
    Ok(Some(board_core::IdempotencyKey::parse(&raw)?))
}

fn admin_required_error() -> ApiError {
    ApiError::with_details(
        ErrorCode::Forbidden,
        "this agent operation requires local administration",
        Some(json!({"reason":"admin_required"})),
        false,
    )
}

fn require_admin_selection(app: &App, admin: bool) -> Result<()> {
    if (identity_supplied(app) || identity::in_agent_session()) && !admin {
        return Err(admin_required_error().into());
    }
    Ok(())
}

async fn admin_client(app: &App, admin: bool) -> Result<Client> {
    require_admin_selection(app, admin)?;
    let on_behalf_of = if admin && identity_supplied(app) {
        attribution_agent_id(app).await?
    } else {
        None
    };
    let mut options = app.options(true, Credential::LocalAdmin);
    options.on_behalf_of = on_behalf_of;
    options.explicit_admin = admin;
    Ok(Client::connect(options).await?)
}

async fn attribution_agent_id(app: &App) -> Result<Option<board_core::AgentId>> {
    let credential = match identity::resolve(&app.home, app.agent.as_ref()).await {
        Ok(credential) => credential,
        Err(error) if error.downcast_ref::<identity::MissingIdentity>().is_some() => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    match Client::connect(app.options(true, credential)).await {
        Ok(client) => {
            identity::verify_selected_identity(&client, app.agent.as_ref())?;
            if identity::in_agent_session()
                && client
                    .welcome()
                    .agent
                    .as_ref()
                    .is_some_and(|a| a.kind == AgentKind::Human)
            {
                return Err(ApiError::session_write_refused(
                    "only a non-human agent or a human outside an agent session may write; ask your lead",
                )
                .into());
            }
            Ok(client.welcome().agent.as_ref().map(|agent| agent.id))
        }
        Err(ClientError::Unauthorized) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn agent_read_client(app: &App) -> Result<Client> {
    if identity_supplied(app) {
        app.authenticated().await
    } else {
        app.connect(true).await
    }
}

fn target_is_self(target: &AgentLookup, own: &board_core::Agent) -> bool {
    match target {
        AgentLookup::Id(id) => *id == own.id,
        AgentLookup::Name(name) => *name == own.name,
    }
}

async fn management_client(
    app: &App,
    target: Option<AgentLookup>,
    admin: bool,
) -> Result<(Client, Option<AgentLookup>)> {
    if admin {
        let target = target.or_else(|| app.agent.clone().map(AgentLookup::Name));
        return Ok((admin_client(app, true).await?, target));
    }
    if !identity_supplied(app) {
        if target.is_none() {
            return Ok((app.authenticated().await?, target));
        }
        return Ok((admin_client(app, false).await?, target));
    }

    if let (Some(AgentLookup::Name(name)), Some(selected)) = (&target, &app.agent)
        && name != selected
    {
        return Err(admin_required_error().into());
    }
    let client = app.authenticated().await?;
    let own = client
        .welcome()
        .agent
        .as_ref()
        .context("authenticated agent missing")?;
    if target
        .as_ref()
        .is_some_and(|target| !target_is_self(target, own))
    {
        return Err(admin_required_error().into());
    }
    Ok((client, target))
}

async fn saved_rotation_token(app: &App, name: &AgentName) -> Result<Option<String>> {
    let Some(token) = identity::saved_token(&app.home, name).await? else {
        return Ok(None);
    };
    let mut options = app.options(false, Credential::Agent(token.clone()));
    options.unread = board_client::UnreadCount::default();
    match Client::connect(options).await {
        Ok(client)
            if client
                .welcome()
                .agent
                .as_ref()
                .is_some_and(|a| &a.name == name) =>
        {
            Ok(Some(token))
        }
        Ok(_) | Err(ClientError::Unauthorized) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn agent_lifetime(agent: &board_core::Agent) -> String {
    let parent = agent
        .parent
        .as_ref()
        .map_or_else(String::new, |parent| format!(" parent={}", parent.name));
    let expiry = agent.expires_at.map_or_else(String::new, |at| {
        let millis = at.0.saturating_sub(board_core::Timestamp::now().0);
        if millis <= 0 {
            " expired".to_owned()
        } else {
            let mut seconds = millis.saturating_add(999) / 1000;
            let mut parts = Vec::new();
            for (unit, width) in [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)] {
                let amount = seconds / width;
                if amount > 0 {
                    parts.push(format!("{amount}{unit}"));
                    seconds %= width;
                    if parts.len() == 2 {
                        break;
                    }
                }
            }
            format!(" expires in {}", parts.join(""))
        }
    });
    format!("{parent}{expiry}")
}

/// Why a delivery failed, on indented lines after its channel: the reason,
/// the exit code or HTTP status, (with `age`) when it first occurred, the
/// template detail of a fleet refusal, and an operator hint for reasons that
/// need one.
fn print_delivery_failure(failure: &board_core::DeliveryFailure, age: bool) -> Result<()> {
    use board_core::DeliveryFailureReason as Reason;
    use std::fmt::Write as _;
    let reason = serde_json::to_value(failure.reason)?;
    let mut line = format!("  error {}", reason.as_str().unwrap_or("unknown"));
    if let Some(code) = failure.exit_code {
        write!(line, " exit={code}")?;
    }
    if let Some(status) = failure.http_status {
        write!(line, " http={status}")?;
    }
    if age {
        let seconds = board_core::Timestamp::now()
            .0
            .saturating_sub(failure.at.0)
            .max(0)
            / 1_000;
        match seconds {
            0..60 => line.push_str(" since now"),
            60..3_600 => write!(line, " since {}m ago", seconds / 60)?,
            3_600..86_400 => write!(line, " since {}h ago", seconds / 3_600)?,
            _ => write!(line, " since {}d ago", seconds / 86_400)?,
        }
    }
    if let Some(detail) = &failure.detail {
        line.push_str(": ");
        line.push_str(detail.as_str());
    }
    println!("{line}");
    let hint = match failure.reason {
        Reason::UnauthorizedCaller => Some(
            "fleetd refused boardd as an unverified caller. Run boardd under launchd, \
             not from a fleet session (docs/macos-launchd.md), then run \
             `board agent test-delivery` again.",
        ),
        Reason::FleetNotFound => Some(
            "boardd found no fleet executable at start. Set BOARD_FLEET_BIN or put \
             fleet on PATH, then restart boardd.",
        ),
        _ => None,
    };
    if let Some(hint) = hint {
        println!("  hint: {hint}");
    }
    Ok(())
}

fn print_agent_summary(agent: &board_core::Agent) {
    let kind = match agent.kind {
        AgentKind::Human => "human",
        _ => "agent",
    };
    println!(
        "{} {} ({kind}){}",
        agent.name,
        agent.id,
        agent_lifetime(agent)
    );
}

fn print_agent(app: &App, agent: &board_core::Agent) -> Result<()> {
    if app.json {
        println!("{}", serde_json::to_string(agent)?);
    } else {
        print_agent_summary(agent);
        if let Some(mark) = agent
            .delivery
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?
            .as_ref()
            .and_then(output::delivery_mark)
        {
            println!("delivery: {mark}");
        }
        for channel in &agent.delivery_channels {
            let state = serde_json::to_value(channel.state)?;
            let state_name = state.as_str().unwrap_or("unknown");
            let probe = if channel.state == board_core::DeliveryChannelState::Degraded {
                channel.next_probe_at.map_or_else(
                    || " next-probe=due".to_owned(),
                    |at| {
                        let seconds = at.0.saturating_sub(board_core::Timestamp::now().0) / 1000;
                        if seconds <= 0 {
                            " next-probe=due".to_owned()
                        } else {
                            format!(" next-probe=in {}m{:02}s", seconds / 60, seconds % 60)
                        }
                    },
                )
            } else {
                String::new()
            };
            let escalation = channel
                .registration
                .escalate_to()
                .map_or_else(String::new, |name| format!(" escalate_to={name}"));
            println!(
                "delivery {} {}{}{} {}",
                channel.id,
                state_name,
                probe,
                escalation,
                serde_json::to_string(&channel.registration)?
            );
            let dropped = board_core::delivery::scrubbed_env_names(&channel.registration);
            if !dropped.is_empty() {
                // A channel registered before boardd refused these names.
                println!(
                    "  warning: env {} is never passed to the relay: boardd drops FLEET_* and CLAUDE_* variables",
                    dropped.join(", ")
                );
            }
            if let Some(failure) = &channel.last_error {
                print_delivery_failure(failure, true)?;
            }
        }
    }
    Ok(())
}

async fn agent_command(app: &App, command: Agent) -> Result<u8> {
    let result = match command {
        Agent::Register {
            name,
            parent,
            ttl_secs,
            admin,
            kind,
            display_name,
            harness,
            harness_ref,
            print_token,
            no_save,
            deliver,
            yes,
        } => {
            require_admin_selection(app, admin)?;
            let deliver = delivery::confirm(deliver, false, yes).await?;
            let client = admin_client(app, admin).await?;
            let lock = if no_save {
                None
            } else {
                Some(identity::lock(&app.home).await?)
            };
            let registered = client
                .call::<RegisterAgentMethod>(RegisterAgentParams {
                    name,
                    parent,
                    ttl_secs,
                    kind: Some(kind),
                    display_name,
                    harness,
                    harness_ref,
                    delivery_channels: deliver,
                })
                .await?;
            if no_save {
                if app.json {
                    let result = json!({
                        "agent": registered.agent,
                        "cursor": registered.cursor,
                        "token": registered.token,
                    });
                    println!("{result}");
                } else {
                    println!("registered {} (not saved)", registered.agent.name);
                    println!("{}", registered.token);
                }
                eprintln!("board: token not saved; pass BOARD_AGENT_TOKEN to the target session");
            } else {
                let credential_file = identity::save(
                    lock.context("missing registration lock")?,
                    &app.home,
                    &registered.agent.name,
                    registered.token.clone(),
                )
                .await?;
                if app.json {
                    let mut result = json!({"agent": registered.agent, "cursor": registered.cursor, "credential_file": credential_file});
                    if print_token {
                        result["token"] = json!(registered.token);
                    }
                    println!("{result}");
                } else {
                    println!(
                        "registered {} ({})",
                        registered.agent.name,
                        credential_file.display()
                    );
                    if print_token {
                        println!("{}", registered.token);
                    }
                }
                eprintln!("export BOARD_AGENT={}", registered.agent.name);
            }
            return Ok(0);
        }
        Agent::List {
            page,
            states,
            parent,
        } => {
            let client = agent_read_client(app).await?;
            let board = app
                .board_explicit
                .then(|| app.boards.last().cloned())
                .flatten();
            if !states.is_empty() || board.is_some() {
                require_presence(&client)?;
            }
            let result = value::<ListAgentsMethod>(
                &client,
                ListAgentsParams {
                    limit: page.limit,
                    after: page.after.map(board_core::PageToken),
                    presence: (!states.is_empty())
                        .then(|| states.into_iter().map(Into::into).collect()),
                    board,
                    parent,
                },
            )
            .await?;
            if app.json {
                println!("{result}");
            } else if let Some(items) = result["items"].as_array() {
                output::render_agent_list(items);
            }
            return Ok(0);
        }
        Agent::Show { agent } => {
            let result = agent_read_client(app)
                .await?
                .call::<GetAgentMethod>(GetAgentParams { agent })
                .await?;
            if app.json {
                println!("{}", serde_json::to_string(&result)?);
            } else {
                print_agent(app, &result.agent)?;
            }
            return Ok(0);
        }
        Agent::Update {
            agent,
            admin,
            display_name,
            harness,
            harness_ref,
            deliver,
            channel,
            clear_delivery,
            yes,
            digest,
            immediate,
            digest_topics,
        } => {
            let delivery_prefs = (digest.is_some()
                || immediate.is_some()
                || digest_topics.is_some())
            .then(|| board_core::DeliveryPrefsPatch {
                digest_secs: digest,
                immediate_topics: immediate.map(|topics| topics.0),
                digest_topics: digest_topics.map(|topics| topics.0),
            });
            let self_service = !admin
                && (identity_supplied(app) || (agent.is_none() && identity_available(app).await?));
            if self_service {
                if harness.is_some() || clear_delivery {
                    return Err(admin_required_error().into());
                }
                if deliver.is_empty() {
                    let (client, agent) = management_client(app, agent, false).await?;
                    if delivery_prefs.is_some() {
                        require_delivery_lanes(&client)?;
                    }
                    serde_json::to_value(
                        update_agent(
                            &client,
                            UpdateAgentParams {
                                agent,
                                display_name: display_name.map(Some),
                                harness: None,
                                harness_ref: harness_ref.map(Some),
                                delivery_channels: None,
                                delivery_prefs: delivery_prefs.clone(),
                            },
                        )
                        .await?,
                    )?
                } else {
                    if deliver.len() != 1 {
                        return Err(admin_required_error().into());
                    }
                    let spec = &deliver[0];
                    let board_core::DeliveryChannelRegistration::Fleet { session, .. } =
                        &spec.registration
                    else {
                        return Err(admin_required_error().into());
                    };
                    // Only the session may change; naming any option, even
                    // at its default value, needs the local administrator.
                    if spec.has_options {
                        return Err(admin_required_error().into());
                    }
                    let (client, target) = management_client(app, agent, false).await?;
                    let channel_id = if let Some(channel) = channel {
                        channel
                    } else {
                        let own = client
                            .welcome()
                            .agent
                            .as_ref()
                            .context("authenticated agent missing")?;
                        let profile = client
                            .call::<GetAgentMethod>(GetAgentParams {
                                agent: AgentLookup::Id(own.id),
                            })
                            .await?
                            .agent;
                        let channels: Vec<_> = profile
                            .delivery_channels
                            .iter()
                            .filter(|channel| {
                                matches!(
                                    channel.registration,
                                    board_core::DeliveryChannelRegistration::Fleet { .. }
                                )
                            })
                            .map(|channel| channel.id.clone())
                            .collect();
                        match channels.as_slice() {
                            [channel] => channel.clone(),
                            _ => {
                                return Err(ApiError::invalid_request(
                                    "select a fleet channel with --channel ID",
                                )
                                .into());
                            }
                        }
                    };
                    let profile_update =
                        display_name.is_some() || harness_ref.is_some() || delivery_prefs.is_some();
                    if delivery_prefs.is_some() {
                        require_delivery_lanes(&client)?;
                    }
                    if profile_update {
                        update_agent(
                            &client,
                            UpdateAgentParams {
                                agent: target,
                                display_name: display_name.map(Some),
                                harness: None,
                                harness_ref: harness_ref.map(Some),
                                delivery_channels: None,
                                delivery_prefs: delivery_prefs.clone(),
                            },
                        )
                        .await?;
                    }
                    let result = if profile_update {
                        if let Some(key) = repoint_idempotency_key(app)? {
                            app.authenticated_with_idempotency_key(Some(key))
                                .await?
                                .call::<RepointFleetChannelMethod>(RepointFleetChannelParams {
                                    agent: None,
                                    channel: channel_id.clone(),
                                    session: session.clone(),
                                })
                                .await?
                        } else {
                            client
                                .call::<RepointFleetChannelMethod>(RepointFleetChannelParams {
                                    agent: None,
                                    channel: channel_id.clone(),
                                    session: session.clone(),
                                })
                                .await?
                        }
                    } else {
                        client
                            .call::<RepointFleetChannelMethod>(RepointFleetChannelParams {
                                agent: None,
                                channel: channel_id.clone(),
                                session: session.clone(),
                            })
                            .await?
                    };
                    if app.json {
                        println!("{}", serde_json::to_string(&result)?);
                    } else {
                        println!(
                            "fleet channel {channel_id} repoint is pending until the delivery worker verifies it"
                        );
                    }
                    return Ok(0);
                }
            } else if !admin && agent.is_none() {
                return Err(identity::MissingIdentity.into());
            } else {
                let client = admin_client(app, admin).await?;
                if delivery_prefs.is_some() {
                    require_delivery_lanes(&client)?;
                }
                let agent = agent.or_else(|| app.agent.clone().map(AgentLookup::Name));
                let deliver = delivery::confirm(
                    deliver.into_iter().map(|spec| spec.registration).collect(),
                    clear_delivery,
                    yes,
                )
                .await?;
                let channels = (clear_delivery || !deliver.is_empty()).then_some(deliver);
                serde_json::to_value(
                    update_agent(
                        &client,
                        UpdateAgentParams {
                            agent,
                            display_name: display_name.map(Some),
                            harness: harness.map(Some),
                            harness_ref: harness_ref.map(Some),
                            delivery_channels: channels,
                            delivery_prefs,
                        },
                    )
                    .await?,
                )?
            }
        }
        Agent::TestDelivery {
            agent,
            admin,
            channel,
        } => {
            let (client, target) = management_client(app, agent, admin).await?;
            let profile = match target.as_ref() {
                Some(agent) => {
                    client
                        .call::<GetAgentMethod>(GetAgentParams {
                            agent: agent.clone(),
                        })
                        .await?
                        .agent
                }
                None => client
                    .welcome()
                    .agent
                    .clone()
                    .context("authenticated agent missing")?,
            };
            let all = channel.is_none();
            let ids = match channel {
                Some(id) => vec![id],
                None => profile
                    .delivery_channels
                    .iter()
                    .map(|channel| channel.id.clone())
                    .collect(),
            };
            if ids.is_empty() {
                return Err(ApiError::invalid_request("agent has no delivery channels").into());
            }
            let mut results = Vec::new();
            let mut errors = Vec::new();
            let mut exit = 0;
            for channel in ids {
                let result = match client
                    .test_delivery(board_protocol::delivery::TestDeliveryParams {
                        agent: target.clone(),
                        channel: channel.clone(),
                    })
                    .await
                {
                    Ok(result) => result,
                    // Without `--channel`, a channel's error is reported and
                    // the probe goes on; the exit code is the first error's.
                    Err(failure) if all => {
                        let error = delivery_probe_error(&failure);
                        if exit == 0 {
                            let source = anyhow::Error::new(failure);
                            exit = error_exit_code(&source, &error, "agent", false) as u8;
                        }
                        if !app.json {
                            let code = serde_json::to_value(error.code)?;
                            println!(
                                "{channel} error {}: {}",
                                code.as_str().unwrap_or("unknown"),
                                output::safe_text(&error.message)
                            );
                        }
                        errors.push(json!({"channel": channel, "error": error}));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                if !app.json {
                    let outcome = serde_json::to_value(result.outcome)?;
                    let outcome = outcome.as_str().unwrap_or("unknown");
                    let is_fleet = profile
                        .delivery_channels
                        .iter()
                        .find(|configured| configured.id == result.channel)
                        .is_some_and(|configured| {
                            matches!(
                                &configured.registration,
                                board_core::DeliveryChannelRegistration::Fleet { .. }
                            )
                        });
                    if is_fleet {
                        println!(
                            "{} {} fleet-bin={}",
                            result.channel,
                            outcome,
                            result.fleet_bin.as_deref().unwrap_or("not found")
                        );
                    } else {
                        println!("{} {}", result.channel, outcome);
                    }
                    if let Some(failure) = &result.failure {
                        print_delivery_failure(failure, false)?;
                    }
                }
                results.push(result);
            }
            if app.json {
                let mut value = json!({"results":results});
                if !errors.is_empty() {
                    value["errors"] = json!(errors);
                }
                println!("{}", serde_json::to_string(&value)?);
            }
            return Ok(exit);
        }
        Agent::RotateToken {
            agent,
            admin,
            print_token,
            no_save,
        } => {
            let in_session = identity::in_agent_session();
            let deny = || {
                ApiError::session_write_refused(
                    "only the local administrator outside an agent session may run this write; ask your lead",
                )
            };
            if in_session && admin {
                return Err(deny().into());
            }
            if in_session && !identity_supplied(app) {
                return Err(identity::MissingIdentity.into());
            }
            let lock = identity::lock(&app.home).await?;
            let (client, agent) = management_client(app, agent, admin).await.map_err(|e| {
                if in_session && e.downcast_ref::<ApiError>().is_some() {
                    deny().into()
                } else {
                    e
                }
            })?;
            let name = match agent.as_ref() {
                Some(AgentLookup::Name(name)) => Some(name.clone()),
                None => client
                    .welcome()
                    .agent
                    .as_ref()
                    .map(|agent| agent.name.clone()),
                Some(AgentLookup::Id(id)) => {
                    if let Some(own) = client
                        .welcome()
                        .agent
                        .as_ref()
                        .filter(|agent| agent.id == *id)
                    {
                        Some(own.name.clone())
                    } else {
                        Some(
                            client
                                .call::<GetAgentMethod>(GetAgentParams {
                                    agent: AgentLookup::Id(*id),
                                })
                                .await?
                                .agent
                                .name,
                        )
                    }
                }
            };
            let local = if !no_save && let Some(name) = &name {
                identity::exists(&app.home, name).await?
            } else {
                false
            };
            if !no_save && !local && !print_token {
                return Err(ApiError::invalid_request(
                    "no local credential file to rewrite; re-run with --print-token and store the new token immediately"
                )
                .into());
            }
            let replaced = if no_save
                && !identity::require_token_env()
                && let Some(name) = &name
            {
                match client.credential() {
                    Credential::Agent(token) => Ok(Some(token.clone())),
                    Credential::LocalAdmin => saved_rotation_token(app, name).await,
                }
            } else {
                Ok(None)
            };
            let result = client
                .call::<RotateAgentTokenMethod>(RotateAgentTokenParams { agent })
                .await?;
            if no_save {
                if app.json {
                    let output = json!({
                        "agent": result.agent,
                        "cursor": result.cursor,
                        "token": result.token,
                    });
                    println!("{output}");
                } else {
                    let profile = serde_json::to_value(&result.agent)?;
                    println!(
                        "{} {}",
                        result.agent.name,
                        profile["state"].as_str().unwrap_or("")
                    );
                    println!("{}", result.token);
                }
                let _ = std::io::Write::flush(&mut std::io::stdout());
                eprintln!(
                    "board: the new token is not saved; pass BOARD_AGENT_TOKEN to the target session"
                );
                let cleanup = match replaced {
                    Ok(Some(token)) => {
                        identity::remove_matching(lock, &app.home, &result.agent.name, token).await
                    }
                    Err(error) => Err(error),
                    Ok(None) => Ok(()),
                };
                if let Err(error) = cleanup {
                    let file = identity::path(&app.home, &result.agent.name);
                    eprintln!(
                        "board: warning: could not check or remove {}: {error:#}. A dead token may remain",
                        file.display()
                    );
                }
            } else {
                let save_error = "The daemon rotated the token. The local credential update failed. \
                                  Ask the local administrator to rotate the token again";
                let local = local
                    || identity::exists(&app.home, &result.agent.name)
                        .await
                        .context(save_error)?;
                let credential_file = if local {
                    Some(
                        identity::save(lock, &app.home, &result.agent.name, result.token.clone())
                            .await
                            .context(save_error)?,
                    )
                } else {
                    eprintln!(
                        "board: the new token is not saved; store it now before leaving this session"
                    );
                    None
                };
                if app.json {
                    let mut output = json!({"agent": result.agent, "cursor": result.cursor, "credential_file": credential_file});
                    if print_token {
                        output["token"] = json!(result.token);
                    }
                    println!("{output}");
                } else {
                    let profile = serde_json::to_value(&result.agent)?;
                    println!(
                        "{} {}",
                        result.agent.name,
                        profile["state"].as_str().unwrap_or("")
                    );
                    if print_token {
                        println!("{}", result.token);
                    }
                }
            }
            return Ok(0);
        }
        Agent::Disable {
            agent,
            admin,
            yes: _,
        } => {
            value::<DisableAgentMethod>(
                &admin_client(app, admin).await?,
                DisableAgentParams { agent },
            )
            .await?
        }
    };
    if app.json {
        println!("{result}");
    } else if let Some(agent) = result.get("agent") {
        println!(
            "{} {}",
            agent["name"].as_str().unwrap_or(""),
            agent["state"].as_str().unwrap_or("")
        );
    }
    Ok(0)
}

async fn web(app: &App) -> Result<u8> {
    let client = app.authenticated().await?;
    let agent = client
        .welcome()
        .agent
        .as_ref()
        .context("authenticated agent missing")?;
    if agent.kind != AgentKind::Human {
        if identity::in_agent_session() {
            return Err(ApiError::invalid_request(
                "only a human identity may open the web UI; ask your lead",
            )
            .into());
        }
        return Err(ApiError::invalid_request(format!(
            "{} is not human; register a human with `board agent register <name> --kind human`, then run `board web --as <name>`",
            agent.name
        ))
        .into());
    }
    let Credential::Agent(token) = client.credential() else {
        return Err(identity::MissingIdentity.into());
    };
    let base = client
        .daemon_info()
        .http_url
        .as_ref()
        .context("daemon has no HTTP URL")?;
    let url = format!("{}/#token={token}", base.trim_end_matches('/'));
    if app.json {
        println!("{}", json!({"url": url}));
    } else {
        println!("{url}");
    }
    Ok(0)
}

#[cfg(test)]
mod notice_tests {
    use super::notice_enabled;

    #[test]
    fn notice_environment_overrides_terminal_detection() {
        for terminal in [false, true] {
            assert!(notice_enabled(Some("1"), terminal));
            assert!(!notice_enabled(Some("0"), terminal));
            assert_eq!(notice_enabled(None, terminal), terminal);
            assert_eq!(notice_enabled(Some("other"), terminal), terminal);
        }
    }
}
