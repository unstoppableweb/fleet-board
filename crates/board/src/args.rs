//! Command grammar. Parsing never connects to the daemon.

use board_core::filter::QueryOrder;
use board_core::{
    ActivityKind, ActivitySince, AgentKind, AgentLookup, AgentName, AgentState, AttachmentId,
    BoardRef, BoardRole, BoardSlug, Color, CommentId, Cursor, DueDate, Estimate, EstimateScale,
    FieldFilter, Harness, IdempotencyKey, ItemKey, ItemSort, ItemTitle, LabelAppliesTo, LabelName,
    LabelRef, Link, LinkFilter, MilestoneId, MilestoneName, MovePolicy, Priority, PullRequestRef,
    RepoRef, StatusCategory, StatusName, StatusRef, Timestamp, WaitId, id::WikiPageId,
};
use clap::parser::ValueSource;
use clap::{
    Arg, ArgAction, ArgGroup, Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand,
    ValueEnum,
};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "board", version, about = "Coordinate work with fleet-board")]
pub(crate) struct Cli {
    /// Print the complete RPC result as JSON (events as JSON lines).
    #[arg(long, global = true)]
    pub json: bool,
    /// Board data root (default: ~/.fleet-board).
    #[arg(long, env = "BOARD_HOME", hide_env_values = true, global = true)]
    pub home: Option<PathBuf>,
    /// Registered agent identity (otherwise use the only local credential).
    #[arg(
        long = "as",
        env = "BOARD_AGENT",
        hide_env_values = true,
        global = true
    )]
    pub identity: Option<AgentName>,
    /// Default board; repeat for watch or activity --all-boards.
    #[arg(
        short = 'b',
        long,
        env = "BOARD_SLUG",
        hide_env_values = true,
        global = true
    )]
    pub board: Vec<BoardRef>,
    /// Retry key for a mutation (retained seven days).
    ///
    /// An unconfirmed write without a key has retryable: false.
    /// For an unknown outcome, read the current state first. If you retry a
    /// keyed write, use the original key and arguments.
    #[arg(
        long,
        env = "BOARD_IDEMPOTENCY_KEY",
        hide_env_values = true,
        global = true
    )]
    pub idempotency_key: Option<IdempotencyKey>,
    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    pub(crate) fn parse_with_board_source() -> Result<(Self, bool), clap::Error> {
        let matches = Self::command()
            .mut_subcommand("project", |project| {
                project
                    .mut_subcommand("create", show_appearance)
                    .mut_subcommand("update", |update| {
                        show_appearance(update)
                            .mut_arg("clear_icon", |arg| arg.hide(false))
                            .mut_arg("clear_color", |arg| arg.hide(false))
                    })
            })
            .try_get_matches()?;
        let explicit = matches.value_source("board") == Some(ValueSource::CommandLine);
        if matches.subcommand_name() != Some("activity") || !explicit {
            return Self::from_arg_matches(&matches).map(|cli| (cli, explicit));
        }

        // Clap keeps only the last scope's values for a global argument.
        // Parse activity with a separate board option on each side.
        let matches = Self::command()
            .mut_arg("board", |arg| arg.global(false))
            .mut_subcommand("activity", |command| {
                command.arg(
                    Arg::new("board")
                        .short('b')
                        .long("board")
                        .action(ArgAction::Append)
                        .value_parser(clap::value_parser!(BoardRef)),
                )
            })
            .try_get_matches()?;
        let mut cli = Self::from_arg_matches(&matches)?;
        if let Some(boards) = matches
            .subcommand_matches("activity")
            .and_then(|activity| activity.get_many::<BoardRef>("board"))
        {
            if matches.value_source("board") == Some(ValueSource::EnvVariable) {
                cli.board.clear();
            }
            cli.board.extend(boards.cloned());
        }
        Ok((cli, explicit))
    }
}

/// Finds the command when Clap stops before it can record the subcommand.
pub(crate) fn wiki_invocation() -> bool {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_encoded_bytes() {
            // Root options that take a separate value.
            b"--home" | b"--as" | b"--board" | b"-b" | b"--idempotency-key" => {
                args.next();
            }
            b"wiki" => return true,
            b"help" => return args.next().is_some_and(|subcommand| subcommand == "wiki"),
            b"--" => return false,
            [b'-', _, ..] => {}
            _ => return false,
        }
    }
    false
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Control the board daemon.
    Daemon {
        #[command(subcommand)]
        command: Daemon,
    },
    /// Print the human web UI URL, including its token fragment.
    Web,
    /// Manage registered agents and credentials.
    Agent {
        #[command(subcommand)]
        command: Agent,
    },
    /// Read private messages and follow notifications.
    Inbox {
        #[command(flatten)]
        list: InboxList,
        #[command(subcommand)]
        command: Option<Inbox>,
    },
    /// List current mentions addressed to an agent.
    Mentions {
        #[arg(long)]
        agent: Option<AgentLookup>,
        #[command(flatten)]
        page: Page,
    },
    /// Read or change daemon-wide settings.
    Settings {
        #[command(subcommand)]
        command: Settings,
    },
    /// Show the authenticated agent.
    Whoami,
    /// Manage boards, membership and orchestration instructions.
    Board {
        #[command(subcommand)]
        command: Board,
    },
    /// Manage project items.
    Project {
        #[command(subcommand)]
        command: Item,
    },
    /// Manage project milestones.
    Milestone {
        #[command(subcommand)]
        command: Milestone,
    },
    /// Manage task items and atomically claim queued work.
    Task {
        #[command(subcommand)]
        command: Task,
    },
    /// Manage the board's ordered status sets.
    Status {
        /// Use project statuses instead of task statuses.
        #[arg(long, global = true)]
        projects: bool,
        #[command(subcommand)]
        command: Status,
    },
    /// Manage board labels.
    Label {
        #[command(subcommand)]
        command: Label,
    },
    /// Add and read immutable item comments.
    Comment {
        #[command(subcommand)]
        command: Comment,
    },
    /// Upload, list, download and remove item attachments.
    Attach {
        #[command(subcommand)]
        command: Attach,
    },
    /// List, read and edit pages in the board's wiki.
    Wiki {
        #[command(subcommand)]
        command: Wiki,
    },
    /// Run local-administrator operations.
    Admin {
        #[command(subcommand)]
        command: Admin,
    },
    /// Show columns and counts for tasks or projects.
    View {
        board_ref: Option<BoardRef>,
        #[arg(long)]
        projects: bool,
        #[arg(long)]
        per_status: Option<u32>,
    },
    /// Stream events until Ctrl-C; repeat --board for several boards.
    Watch {
        #[arg(long)]
        item: Option<String>,
        #[arg(long)]
        after: Option<board_core::Cursor>,
    },
    /// Check filters in the filter language.
    Filter {
        #[command(subcommand)]
        command: Filter,
    },
    /// Serve MCP over stdio as this agent (`board mcp config` prints a client config).
    Mcp {
        /// Toolsets to list: `core` (default), `items`, `board_admin`, `agents`, or `all`.
        #[arg(long, global = true, default_value = "core")]
        toolsets: String,
        #[command(subcommand)]
        command: Option<Mcp>,
    },
    /// Read task and project activity.
    Activity {
        /// Read activity across all readable boards. Repeat --board or --project to filter.
        #[arg(long)]
        all_boards: bool,
        /// Select one project, or repeat with --all-boards to filter by project.
        #[arg(long = "project", value_name = "PROJECT")]
        projects: Vec<String>,
        /// Select events from one agent by name or ID. Use me for the current agent.
        #[arg(long, value_name = "AGENT")]
        source: Option<String>,
        /// Filter by event group; repeat to include several groups.
        #[arg(long = "kind", value_parser = parse_activity_kind)]
        kinds: Vec<ActivityKind>,
        /// Start after a cursor or at a Unix timestamp in milliseconds.
        #[arg(long, value_parser = parse_activity_since)]
        since: Option<ActivitySince>,
        #[command(flatten)]
        page: Page,
    },
}
impl Command {
    pub(crate) fn context(&self) -> &'static str {
        match self {
            Self::Daemon { .. } => "daemon",
            Self::Web => "web",
            Self::Agent { .. } => "agent",
            Self::Whoami => "whoami",
            Self::Inbox { .. } => "inbox",
            Self::Mentions { .. } => "mentions",
            Self::Settings { .. } => "settings",
            Self::Board { .. } => "board",
            Self::Project { .. } => "project",
            Self::Milestone { .. } => "milestone",
            Self::Task { .. } => "task",
            Self::Status { .. } => "status",
            Self::Label { .. } => "label",
            Self::Comment { .. } => "comment",
            Self::Attach { .. } => "attach",
            Self::Wiki { .. } => "wiki",
            Self::Admin { .. } => "admin",
            Self::View { .. } => "view",
            Self::Watch { .. } => "watch",
            Self::Filter { .. } => "filter",
            Self::Activity { .. } => "activity",
            Self::Mcp { .. } => "mcp",
        }
    }
}
#[derive(Debug, Subcommand)]
pub(crate) enum Filter {
    /// Parse a filter and print its canonical text and conditions.
    ///
    /// Names are also resolved against the boards in scope (-b/--board, the
    /// default board, or --all-boards); with no board, only the syntax is
    /// checked.
    Parse {
        /// The filter text (`-` reads stdin); empty or omitted means no conditions.
        #[arg(allow_hyphen_values = true)]
        filter: Option<String>,
        /// Resolve names against every board you can read.
        #[arg(long)]
        all_boards: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Mcp {
    /// Print an MCP client configuration naming this identity (never its token).
    Config {
        /// The MCP client to configure.
        #[arg(long, value_enum)]
        client: McpClient,
    },
}

/// MCP clients `board mcp config` can configure.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum McpClient {
    /// Claude Code (`.mcp.json`).
    ClaudeCode,
    /// Codex CLI (`config.toml`).
    Codex,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Daemon {
    /// Start the daemon and wait for readiness.
    Start {
        #[arg(long)]
        foreground: bool,
    },
    /// Stop without starting a daemon.
    Stop,
    /// Report status without starting a daemon; exit 3 if down.
    Status,
    /// Stop, then start and wait for readiness.
    Restart,
}
#[derive(Debug, Args, Default)]
pub(crate) struct Page {
    /// Maximum page size (default 100, maximum 500).
    #[arg(long)]
    pub limit: Option<u32>,
    /// Opaque continuation token from the previous page.
    #[arg(long)]
    pub after: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Wiki {
    /// List wiki pages in path order.
    List {
        #[command(flatten)]
        page: Page,
    },
    /// Read the exact Markdown at a vault-relative path.
    Read { path: String },
    /// Create a page at an unused vault-relative path.
    Create {
        path: String,
        /// Read Markdown from a file or '-' for stdin.
        #[arg(long)]
        file: PathBuf,
    },
    /// Replace a page's Markdown by page ID.
    Update {
        page_id: WikiPageId,
        /// Current revision of the page.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        expected_revision: u64,
        /// Read Markdown from a file or '-' for stdin.
        #[arg(long)]
        file: PathBuf,
    },
    /// Add Markdown at the end of the page at a vault-relative path.
    Append {
        path: String,
        /// Current revision of the page.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        expected_revision: u64,
        /// Read Markdown from a file or '-' for stdin.
        #[arg(long)]
        file: PathBuf,
    },
}

/// `board task query` and `board project query`.
#[derive(Debug, Args)]
pub(crate) struct QueryArgs {
    /// The filter text (`-` reads stdin); empty or omitted means no conditions.
    #[arg(allow_hyphen_values = true)]
    pub filter: Option<String>,
    /// Query every board you can read (instead of -b/--board or the default board).
    #[arg(long)]
    pub all_boards: bool,
    /// The order: rank (one board only; the default for one board), unified
    /// (the default for several boards), priority, estimate, due, created,
    /// updated, status-changed, title, completed or waiting (needs a waiting:
    /// term that names agents); add -desc for descending. Every order is
    /// ascending: priority lists none and low first, so priority-desc puts
    /// urgent first.
    #[arg(long, value_parser = parse_query_order)]
    pub order: Option<QueryOrder>,
    /// Maximum page size (default 50, maximum 200).
    #[arg(long)]
    pub limit: Option<u32>,
    /// Opaque continuation token from the previous page of the same query.
    #[arg(long)]
    pub after: Option<String>,
    /// Print the parsed filter (as `board filter parse` does) and do not query.
    #[arg(long)]
    pub explain: bool,
}

/// A CLI order name: the wire name in kebab case (`status-changed-desc`).
fn parse_query_order(raw: &str) -> Result<QueryOrder, String> {
    // The wire spelling (`status_changed`) is not a CLI name.
    if !raw.contains('_')
        && let Ok(order) = raw.replace('-', "_").parse()
    {
        return Ok(order);
    }
    Err(
        "expected rank, unified, priority, estimate, due, created, updated, status-changed, \
         title, completed or waiting, with -desc for descending (rank and unified have one \
         direction)"
            .to_owned(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentLookupOrMe {
    Me,
    Agent(AgentLookup),
}

#[derive(Debug, Subcommand)]
pub(crate) enum Board {
    /// Create a board with default task and project statuses.
    Create {
        slug: BoardSlug,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Lucide icon name.
        #[arg(long)]
        icon: Option<String>,
        /// Hex color (#rgb or #rrggbb).
        #[arg(long)]
        color: Option<String>,
        /// Read orchestration instructions from a file or '-' for stdin.
        #[arg(long)]
        instructions: Option<String>,
        #[arg(long = "task-status", value_name = "NAME[:CAT]")]
        task_statuses: Vec<String>,
        #[arg(long = "project-status", value_name = "NAME[:CAT]")]
        project_statuses: Vec<String>,
    },
    /// List one page of boards.
    List {
        #[command(flatten)]
        page: Page,
    },
    /// List or release former board slugs.
    Alias {
        #[command(subcommand)]
        command: BoardAlias,
    },
    /// Show a board with both status sets and instructions.
    Show { board: BoardRef },
    /// Change board metadata or instructions.
    Update {
        board: BoardRef,
        #[arg(long)]
        slug: Option<BoardSlug>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// Lucide icon name or "none" to clear it.
        #[arg(long)]
        icon: Option<String>,
        /// Hex color (#rgb or #rrggbb) or "none" to clear it.
        #[arg(long)]
        color: Option<String>,
        /// Replace the instructions with a file's text, or '-' for stdin.
        #[arg(long, conflicts_with = "append_instructions")]
        instructions: Option<String>,
        /// Allow empty or whitespace-only input to --instructions.
        #[arg(long, requires = "instructions")]
        allow_empty: bool,
        /// Append a file's text, or '-' for stdin, to the current
        /// instructions as a new paragraph (the daemon appends atomically).
        #[arg(long, value_name = "FILE")]
        append_instructions: Option<String>,
        /// Policy for moving or releasing owned items.
        #[arg(long, value_enum)]
        move_policy: Option<MovePolicyArg>,
        /// The board's estimate scale; `off` hides estimates.
        /// Stored estimates do not change.
        #[arg(long, value_enum)]
        estimate_scale: Option<EstimateScaleArg>,
    },
    /// Delete a board and its items.
    ///
    /// The delete also removes the text of the board and of its items from
    /// the board's store, as a comment delete does: the board's name,
    /// description and instructions, and each item's title, description and
    /// its revisions, field keys and values, link titles, wait questions and
    /// answers, and comments. Events keep their seq, kind and order and get
    /// `redacted: true`. It cannot call back copies that already left the
    /// daemon (received events, sent deliveries, read messages) or backups.
    Delete {
        board: BoardRef,
        #[arg(long, required = true)]
        yes: bool,
    },
    /// Join a board and read its instructions before working.
    Join { board: BoardRef },
    /// Leave a board, retaining any ownership.
    Leave { board: BoardRef },
    /// Add a member or set an existing member's role.
    AddMember {
        board: BoardRef,
        agent: AgentLookup,
        /// Role to assign; a new member defaults to member, and an existing
        /// member keeps its role when this is omitted.
        #[arg(long, value_enum)]
        role: Option<BoardRoleArg>,
    },
    /// Remove a member from a board.
    RemoveMember {
        board: BoardRef,
        agent: AgentLookup,
        /// Release the member's open claims on this board as part of removal.
        #[arg(long)]
        release: bool,
    },
    /// Watch a board for newly created items.
    Watch {
        board: BoardRef,
        /// Notification level: new (default), all, or none.
        #[arg(long, value_enum)]
        level: Option<BoardWatchLevelArg>,
    },
    /// Stop watching a board.
    Unwatch { board: BoardRef },
    /// List the caller's board watches.
    Watches {
        #[command(flatten)]
        page: Page,
    },
    /// List board members.
    Members {
        board: BoardRef,
        #[command(flatten)]
        page: Page,
    },
    /// Change a member's role.
    Role {
        board: BoardRef,
        agent: AgentLookup,
        #[arg(value_enum)]
        role: BoardRoleArg,
    },
    /// Read current orchestration instructions.
    Instructions {
        board: BoardRef,
        /// Print only the stored text, without the version header, so it
        /// can be edited and passed back to `update --instructions`.
        #[arg(long)]
        raw: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum BoardAlias {
    /// List the former slugs that still resolve to a board.
    List {
        /// Board id or slug; defaults to -b/--board.
        board: Option<BoardRef>,
    },
    /// Release a former slug so another board can use it.
    Release {
        alias: BoardSlug,
        /// Acknowledge that the former slug will stop resolving to this board.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum PresenceStateArg {
    Active,
    Inactive,
    Disabled,
    Expired,
}

impl From<PresenceStateArg> for board_core::PresenceState {
    fn from(state: PresenceStateArg) -> Self {
        match state {
            PresenceStateArg::Active => Self::Active,
            PresenceStateArg::Inactive => Self::Inactive,
            PresenceStateArg::Disabled => Self::Disabled,
            PresenceStateArg::Expired => Self::Expired,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum BoardRoleArg {
    Admin,
    Member,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum BoardWatchLevelArg {
    New,
    All,
    None,
}

impl From<BoardWatchLevelArg> for board_core::BoardWatchLevel {
    fn from(level: BoardWatchLevelArg) -> Self {
        match level {
            BoardWatchLevelArg::New => Self::New,
            BoardWatchLevelArg::All => Self::All,
            BoardWatchLevelArg::None => Self::None,
        }
    }
}

impl From<BoardRoleArg> for BoardRole {
    fn from(role: BoardRoleArg) -> Self {
        match role {
            BoardRoleArg::Admin => Self::Admin,
            BoardRoleArg::Member => Self::Member,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum MovePolicyArg {
    Any,
    Owner,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum EstimateScaleArg {
    Off,
    Exponential,
    Fibonacci,
    Linear,
    Tshirt,
}

impl From<EstimateScaleArg> for EstimateScale {
    fn from(scale: EstimateScaleArg) -> Self {
        match scale {
            EstimateScaleArg::Off => Self::Off,
            EstimateScaleArg::Exponential => Self::Exponential,
            EstimateScaleArg::Fibonacci => Self::Fibonacci,
            EstimateScaleArg::Linear => Self::Linear,
            EstimateScaleArg::Tshirt => Self::Tshirt,
        }
    }
}

/// `--estimate` on an update: a number of points, or `none` to clear it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EstimatePatch(pub(crate) Option<Estimate>);

/// Positional milestone target for `task milestone`: an ID, or `none` to clear.
#[derive(Debug, Clone)]
pub(crate) struct MilestoneTarget(pub(crate) Option<MilestoneId>);

fn parse_milestone_target(raw: &str) -> Result<MilestoneTarget, board_core::CoreError> {
    if raw.trim().eq_ignore_ascii_case("none") {
        Ok(MilestoneTarget(None))
    } else {
        raw.trim()
            .parse::<MilestoneId>()
            .map(|id| MilestoneTarget(Some(id)))
    }
}

/// Comma-separated milestone IDs for `milestone reorder`.
#[derive(Debug, Clone)]
pub(crate) struct MilestoneOrder(pub(crate) Vec<MilestoneId>);

fn parse_milestone_order(raw: &str) -> Result<MilestoneOrder, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(MilestoneOrder(Vec::new()));
    }
    let mut ids = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("milestone order contains an empty ID".to_owned());
        }
        let id = part
            .parse::<MilestoneId>()
            .map_err(|error| error.to_string())?;
        if ids.len() >= board_core::limits::MAX_PROJECT_MILESTONES {
            return Err(format!(
                "milestone order has more than {} IDs",
                board_core::limits::MAX_PROJECT_MILESTONES
            ));
        }
        ids.push(id);
    }
    Ok(MilestoneOrder(ids))
}

fn parse_estimate_patch(raw: &str) -> Result<EstimatePatch, board_core::CoreError> {
    if raw.trim().eq_ignore_ascii_case("none") {
        Ok(EstimatePatch(None))
    } else {
        Estimate::parse(raw).map(|estimate| EstimatePatch(Some(estimate)))
    }
}

/// `--due` on an update: a date, or `none` to clear it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DuePatch(pub(crate) Option<DueDate>);

/// Today in this machine's time zone (`TZ` when set), for `--due` and the
/// overdue and due-soon marks.
/// It is read once per command, so every `--due` and every mark in one
/// command use the same day, even across local midnight.
pub(crate) fn local_today() -> Result<DueDate, board_core::CoreError> {
    static TODAY: std::sync::OnceLock<Result<DueDate, board_core::CoreError>> =
        std::sync::OnceLock::new();
    TODAY
        .get_or_init(|| {
            let today = jiff::Zoned::now().date();
            DueDate::from_ymd(
                u16::try_from(today.year()).unwrap_or(0),
                u8::try_from(today.month()).unwrap_or(0),
                u8::try_from(today.day()).unwrap_or(0),
            )
        })
        .clone()
}

fn parse_due(raw: &str) -> Result<DueDate, board_core::CoreError> {
    DueDate::parse_relative(raw, local_today()?)
}

fn parse_due_patch(raw: &str) -> Result<DuePatch, board_core::CoreError> {
    if raw.trim().eq_ignore_ascii_case("none") {
        Ok(DuePatch(None))
    } else {
        parse_due(raw).map(|due| DuePatch(Some(due)))
    }
}

impl From<MovePolicyArg> for MovePolicy {
    fn from(policy: MovePolicyArg) -> Self {
        match policy {
            MovePolicyArg::Any => Self::Any,
            MovePolicyArg::Owner => Self::Owner,
        }
    }
}
#[derive(Debug, Subcommand)]
pub(crate) enum Status {
    /// List statuses in column order.
    List,
    /// Create a status; default category is backlog.
    Create {
        name: StatusName,
        #[arg(long, value_parser = StatusCategory::parse)]
        category: Option<StatusCategory>,
        #[arg(long)]
        color: Option<Color>,
        #[arg(long)]
        after: Option<StatusRef>,
    },
    /// Rename, recolor or recategorize a status.
    Update {
        status: StatusRef,
        #[arg(long)]
        name: Option<StatusName>,
        #[arg(long, value_parser = StatusCategory::parse)]
        category: Option<StatusCategory>,
        #[arg(long)]
        color: Option<Color>,
        #[arg(long, conflicts_with = "color")]
        clear_color: bool,
    },
    /// Supply every status exactly once in the desired order.
    Reorder {
        #[arg(required = true, num_args = 1..)]
        statuses: Vec<StatusRef>,
    },
    /// Delete a status, optionally moving its items first.
    Delete {
        status: StatusRef,
        #[arg(long)]
        move_to: Option<StatusRef>,
    },
}
#[derive(Debug, Subcommand)]
pub(crate) enum Task {
    #[command(flatten)]
    Item(Item),
    /// Move a task to another board while preserving its task id.
    MoveBoard {
        item: String,
        /// Destination board id or slug.
        #[arg(long)]
        to: BoardRef,
        /// Explicit target task status; absent maps by category.
        #[arg(long)]
        status: Option<StatusRef>,
        /// Project on the destination board.
        #[arg(long)]
        project: Option<String>,
        /// Explain the move; '-' reads stdin.
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Exit 2 when a task reaches a status or category; exit 0 on timeout.
    #[command(group(ArgGroup::new("wait-condition").required(true).args(["status", "category"]))) ]
    Wait {
        item: String,
        /// Wait for this named task status.
        #[arg(long)]
        status: Option<String>,
        /// Wait for any task status in this category.
        #[arg(long, value_parser = StatusCategory::parse)]
        category: Option<StatusCategory>,
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<std::time::Duration>,
    },
    /// Submit one structured answer set as the recipient (refused in a session). A recipient clear,
    /// comment or reopened duplicate also permits a late answer.
    Answer {
        item: String,
        /// Default: your active wait, or (when none are active) the latest visible end if eligible.
        #[arg(long)]
        wait: Option<WaitId>,
        /// Read JSON answers from a file or '-' for stdin; omit for a TTY prompt.
        #[arg(long, value_name = "FILE|-")]
        answers: Option<String>,
    },
    /// Find items across every board by pull request, repository, field, link, owner, subscriber, waited-on agent, mention, status category, title text, staleness or owner state; criteria combine.
    #[command(group(ArgGroup::new("find-selector").required(true).multiple(true).args([
        "pull_request", "repo", "field", "link", "mine", "subscribed", "owner", "category",
        "waiting_on", "mentioned", "title", "stale", "owner_state"
    ])))]
    Find {
        #[arg(long = "pr", conflicts_with = "repo")]
        pull_request: Option<PullRequestRef>,
        #[arg(long)]
        repo: Option<RepoRef>,
        /// Match every exact item field; repeat to combine criteria.
        #[arg(long = "field")]
        field: Vec<FieldFilter>,
        /// Match an exact item link.
        #[arg(long)]
        link: Option<LinkFilter>,
        /// Match items owned by the current agent.
        #[arg(long, conflicts_with = "owner")]
        mine: bool,
        /// Match items subscribed to by the current agent.
        #[arg(long)]
        subscribed: bool,
        /// Match items waiting on this agent, or on the authenticated agent with `me`.
        #[arg(long, value_name = "AGENT|ME", value_parser = parse_agent_lookup_or_me)]
        waiting_on: Option<AgentLookupOrMe>,
        /// Match items owned by this agent.
        #[arg(long)]
        owner: Option<AgentLookup>,
        /// Match items whose status has this category.
        #[arg(long, value_parser = StatusCategory::parse)]
        category: Option<StatusCategory>,
        /// Match items with a current mention of this agent, or `me` for the caller.
        #[arg(long)]
        mentioned: Option<String>,
        /// Match items whose title contains this text, ignoring case (1 to 256
        /// characters); in rank order the `-b`/`BOARD_SLUG` board's matches come first.
        #[arg(long)]
        title: Option<String>,
        /// Include only items inactive for this duration (for example 90s or 2h).
        #[arg(long, value_parser = parse_stale_duration)]
        stale: Option<u64>,
        /// Filter by the owner's state.
        #[arg(long, value_parser = parse_owner_state)]
        owner_state: Option<AgentState>,
        /// Order by existing board/number order or owner activity.
        #[arg(long, value_parser = parse_item_sort)]
        sort: Option<ItemSort>,
        #[command(flatten)]
        page: Page,
    },
    /// Add, remove or list task dependencies.
    Dep {
        #[command(subcommand)]
        command: Dep,
    },
    /// Mark one task as a duplicate of another.
    Duplicate {
        #[arg(value_name = "DUP")]
        dup: String,
        /// Canonical task to keep.
        #[arg(long, required = true)]
        of: String,
        /// Move dependencies from the duplicate to the canonical task.
        #[arg(long)]
        repoint_deps: bool,
        /// Explain the status change; '-' reads stdin.
        #[arg(long)]
        message: Option<String>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Link two tasks as related.
    Relate { a: String, b: String },
    /// Remove a related link between two tasks.
    Unrelate { a: String, b: String },
    /// Atomically claim the next eligible task; exit 6 when empty.
    Next {
        /// Assign an unowned task to this agent (default: the caller).
        #[arg(long)]
        owner: Option<AgentLookup>,
        /// Move the next task you already own, without changing its claim age.
        #[arg(long, conflicts_with = "owner")]
        mine: bool,
        /// Source task status (repeatable). The default is all Queued-category
        /// task columns. If none exist, use the Backlog-category column named
        /// Backlog, with a case-insensitive match. If neither default exists,
        /// pass --from.
        #[arg(long)]
        from: Vec<StatusRef>,
        #[arg(long)]
        to: Option<StatusRef>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long = "label")]
        labels: Vec<LabelRef>,
        #[arg(long, value_parser = Priority::parse)]
        min_priority: Option<Priority>,
        #[arg(long)]
        message: Option<String>,
        /// Reopen a done task before claiming it.
        #[arg(long, help = "Allow claiming from a done status when --from names it")]
        reopen: bool,
    },
    /// Assign or clear a task's project milestone.
    Milestone {
        item: String,
        /// Milestone ID (`mil_...`), or `none` to clear.
        #[arg(value_name = "ID|none", value_parser = parse_milestone_target)]
        milestone: MilestoneTarget,
        /// Project the task and milestone belong to.
        #[arg(long, required = true)]
        project: String,
        #[arg(long)]
        if_version: Option<u64>,
    },
    /// Remove older saved description revisions from a task.
    PurgeRevisions {
        item: String,
        #[arg(long, required = true)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Dep {
    /// Make a task depend on one or more tasks.
    Add {
        task: String,
        #[arg(required = true, num_args = 1.., value_name = "DEP")]
        dependencies: Vec<String>,
    },
    /// Remove one or more task dependencies.
    Rm {
        task: String,
        #[arg(required = true, num_args = 1.., value_name = "DEP")]
        dependencies: Vec<String>,
    },
    /// List the tasks this task depends on.
    List { task: String },
}

#[derive(Debug, Args)]
pub(crate) struct AppearanceArgs {
    /// Lucide icon name for a project.
    #[arg(long, hide = true)]
    pub icon: Option<String>,
    /// Color for a project (#rgb or #rrggbb).
    #[arg(long, hide = true, value_parser = Color::parse)]
    pub color: Option<Color>,
}

fn show_appearance(command: clap::Command) -> clap::Command {
    command
        .mut_arg("icon", |arg| arg.hide(false))
        .mut_arg("color", |arg| arg.hide(false))
}

#[derive(Debug, Subcommand)]
pub(crate) enum Item {
    /// Create an item; --key makes identical retries safe.
    Create {
        title: ItemTitle,
        #[command(flatten)]
        appearance: AppearanceArgs,
        #[arg(long)]
        key: Option<ItemKey>,
        #[arg(long)]
        status: Option<StatusRef>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        owner: Option<AgentLookup>,
        #[arg(long = "subscriber")]
        subscribers: Vec<AgentLookup>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long, value_parser = Priority::parse)]
        priority: Option<Priority>,
        /// Estimate in points; the board's scale must accept it.
        #[arg(long, value_parser = Estimate::parse, value_name = "POINTS")]
        estimate: Option<Estimate>,
        /// Due date: YYYY-MM-DD, today, tomorrow, +3d, +2w or a weekday (the
        /// next one), in this machine's time zone.
        #[arg(long, value_parser = parse_due, value_name = "DATE")]
        due: Option<DueDate>,
        #[arg(long = "label")]
        labels: Vec<LabelRef>,
        #[arg(long)]
        create_labels: bool,
        #[arg(long = "link", value_parser = Link::parse_pair)]
        links: Vec<Link>,
        /// Free-form item field KEY=VALUE; repeat to set several.
        #[arg(long = "field")]
        fields: Vec<FieldFilter>,
        /// Task pull-request reference; repeat for several PRs.
        #[arg(long = "pr")]
        pull_requests: Vec<PullRequestRef>,
        /// Task this task depends on; repeat for several dependencies.
        #[arg(long = "depends-on")]
        dependencies: Vec<String>,
        /// How you are subscribed as the creator: all, status, or none (not
        /// subscribed). Default: the daemon's subscription.creator-level.
        #[arg(long, value_name = "LEVEL", value_parser = board_core::CreatorLevel::parse)]
        creator_level: Option<board_core::CreatorLevel>,
    },
    /// List item cards with server-side filters.
    List {
        #[arg(long)]
        status: Option<StatusRef>,
        #[arg(long, conflicts_with_all = ["unowned", "mine"])]
        owner: Option<AgentLookup>,
        #[arg(long, conflicts_with = "mine")]
        unowned: bool,
        #[arg(long)]
        mine: bool,
        #[arg(long)]
        subscribed: bool,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        label: Option<LabelRef>,
        #[arg(long)]
        parent: Option<String>,
        /// Show tasks with at least one open dependency.
        #[arg(long, conflicts_with = "unblocked")]
        blocked: bool,
        /// Show tasks with no open dependencies.
        #[arg(long, conflicts_with = "blocked")]
        unblocked: bool,
        #[arg(long = "pr")]
        pull_request: Option<PullRequestRef>,
        #[arg(long)]
        repo: Option<RepoRef>,
        /// Match every exact item field; repeat to combine criteria.
        #[arg(long = "field")]
        field: Vec<FieldFilter>,
        /// Include only items inactive for this duration (for example 90s or 2h).
        /// With --filter, only whole minutes (30m, 2h, 1d): the filter language
        /// has no seconds and the CLI does not round, so 90s exits 64.
        #[arg(long, value_parser = parse_stale_duration)]
        stale: Option<u64>,
        /// Filter by the owner's state.
        #[arg(long, value_parser = parse_owner_state)]
        owner_state: Option<AgentState>,
        /// Order by status/rank or owner activity.
        #[arg(long, value_parser = parse_item_sort)]
        sort: Option<ItemSort>,
        /// List one status category's tasks across every board, or the boards
        /// named with -b/--board, in the unified order: priority, board, status
        /// position, rank (pages of 50 by default, at most 200). Tasks only.
        #[arg(long, requires = "category", conflicts_with_all = [
            "status", "owner", "unowned", "mine", "subscribed", "project", "label", "parent",
            "blocked", "unblocked", "pull_request", "repo", "field", "stale", "owner_state", "sort",
            "filter"
        ])]
        all_boards: bool,
        /// The status category for --all-boards: backlog, queued, active, review, blocked or done.
        #[arg(long, value_parser = StatusCategory::parse, requires = "all_boards")]
        category: Option<StatusCategory>,
        /// Also match this filter (the filter language; `-` reads stdin), AND-ed
        /// with the other flags and run by `query_items` (pages of 50 by
        /// default, at most 200). A flag and a filter term on the same
        /// single-valued field (`--status` and `status:`) exit 64. With it,
        /// `--stale` takes whole minutes only, and `--label none`,
        /// `--field K=none` and `--owner me` exit 64 (keywords in the filter).
        #[arg(long, allow_hyphen_values = true)]
        filter: Option<String>,
        #[command(flatten)]
        page: Page,
    },
    /// Query cards with the filter language on one board, several boards or
    /// every board, in one order, one page at a time.
    Query(QueryArgs),
    /// Show complete item details.
    Show { item: String },
    /// Add a recipient, rewrite your question to that recipient, clear or restore a wait.
    // clap lists a required group before the positionals, which read as
    // `<--clear|AGENT> <ITEM>`; state the parser's order instead.
    #[command(
        group(ArgGroup::new("waiting-action").required(true).args(["clear", "reactivate", "question", "questions"])),
        override_usage = "board task ask [OPTIONS] <ITEM> <AGENT> <QUESTION|->\n       board task ask [OPTIONS] <ITEM> <AGENT> --questions <FILE|->\n       board task ask [OPTIONS] <ITEM> --clear [--wait WAIT_ID [--force]]\n       board task ask [OPTIONS] <ITEM> --reactivate [--wait WAIT_ID]"
    )]
    Ask {
        item: String,
        /// Redirect your sole wait on this item to a free recipient. Other askers keep their waits.
        #[arg(long, requires = "agent", conflicts_with_all = ["clear", "reactivate", "wait"])]
        replace: bool,
        /// Clear as the recipient without answering, or withdraw as the asker.
        /// Other members, including board administrators, must specify `--wait WAIT_ID --force`.
        /// A local administrator without an agent cannot clear, even with force.
        #[arg(long, conflicts_with_all = ["agent", "question", "questions", "reactivate"])]
        clear: bool,
        /// Deliberately clear another member's question. Requires `--clear --wait WAIT_ID`.
        #[arg(
            long,
            requires_all = ["clear", "wait"],
            conflicts_with_all = ["agent", "question", "questions", "reactivate"]
        )]
        force: bool,
        /// Reactivate a wait after a recipient clear, a comment or reopening
        /// a duplicate. In the CLI only the asker can undo a withdrawal. Only the asker
        /// or forcing member can undo a forced clear with `--wait ID`.
        /// A local administrator restores by ID through local RPC/HTTP only.
        #[arg(long, conflicts_with_all = ["agent", "question", "questions"])]
        reactivate: bool,
        /// Select the recipient by `agent.id` in `item.waits[]` and use its `wait_id`, not the oldest ID.
        /// Required for multiple active waits and for `--force`. The ID alone grants no permission.
        /// A missing active ID on clear gives `wait_cleared`. With `--reactivate`, use the ended ID.
        #[arg(
            long,
            value_name = "WAIT_ID",
            conflicts_with_all = ["agent", "question", "questions"]
        )]
        wait: Option<board_core::WaitId>,
        /// With `--clear`: clear only when the item still has this version. A
        /// stale version is `conflict/version_mismatch` and nothing changes.
        /// It works with or without `--wait`.
        #[arg(long, value_name = "VERSION", requires = "clear")]
        if_version: Option<u64>,
        /// Active agent expected to respond.
        #[arg(required_unless_present_any = ["clear", "reactivate", "questions"])]
        agent: Option<AgentLookup>,
        /// Question for the agent; '-' reads stdin.
        #[arg(requires = "agent", conflicts_with = "questions")]
        question: Option<String>,
        /// Read a JSON question array from a file or '-' for stdin.
        #[arg(
            long,
            value_name = "FILE|-",
            requires = "agent",
            conflicts_with = "question"
        )]
        questions: Option<String>,
    },
    /// Read item events in sequence order.
    History {
        item: String,
        /// Return events after this cursor or at a Unix timestamp in milliseconds.
        #[arg(long, value_parser = parse_activity_since)]
        since: Option<ActivitySince>,
        /// Read one saved description revision instead of an event page.
        #[arg(long, conflicts_with_all = ["since", "limit", "after"])]
        revision: Option<u64>,
        /// Collapse runs of events between comments into one summary row
        /// each (`--json` adds a `groups` array).
        #[arg(long, conflicts_with = "revision")]
        compact: bool,
        #[command(flatten)]
        page: Page,
    },
    /// Change fields, labels, pull requests or task associations.
    Update {
        item: String,
        #[command(flatten)]
        appearance: AppearanceArgs,
        /// Use the project's default icon.
        #[arg(long, hide = true, conflicts_with = "icon")]
        clear_icon: bool,
        /// Use the project's default color.
        #[arg(long, hide = true, conflicts_with = "color")]
        clear_color: bool,
        #[arg(long)]
        title: Option<ItemTitle>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, value_parser = Priority::parse)]
        priority: Option<Priority>,
        /// New estimate in points, or `none` to clear it.
        #[arg(long, value_parser = parse_estimate_patch, value_name = "POINTS|none")]
        estimate: Option<EstimatePatch>,
        /// New due date (as on create), or `none` to clear it.
        #[arg(long, value_parser = parse_due_patch, value_name = "DATE|none")]
        due: Option<DuePatch>,
        #[arg(long = "label")]
        labels: Vec<LabelRef>,
        #[arg(long = "unlabel")]
        unlabels: Vec<LabelRef>,
        #[arg(long = "add-pr")]
        add_pull_requests: Vec<PullRequestRef>,
        #[arg(long = "remove-pr")]
        remove_pull_requests: Vec<PullRequestRef>,
        #[arg(long)]
        create_labels: bool,
        #[arg(long = "link", value_parser = Link::parse_pair)]
        links: Vec<Link>,
        /// Set or overwrite a free-form item field KEY=VALUE; repeatable.
        #[arg(long = "set-field")]
        set_fields: Vec<FieldFilter>,
        /// Remove a free-form item field by KEY; repeatable.
        #[arg(long = "unset-field")]
        unset_fields: Vec<board_core::FieldKey>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, conflicts_with = "project")]
        no_project: bool,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long, conflicts_with = "parent")]
        no_parent: bool,
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Delete an item; detach project tasks or cascade child tasks explicitly.
    ///
    /// The delete also removes the text of the item (and of each child task
    /// that --cascade deletes) from the board's store, as a comment delete
    /// does: the title, description and its revisions, field keys and
    /// values, link titles, wait questions and answers, and comments. Events
    /// keep their seq, kind and order and get `redacted: true`. It cannot
    /// call back copies that already left the daemon (received events, sent
    /// deliveries, read messages) or backups.
    Delete {
        item: String,
        #[arg(long)]
        cascade: bool,
        #[arg(long)]
        detach: bool,
        #[arg(long, required = true)]
        yes: bool,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Move or reorder an item with atomic preconditions.
    Move {
        item: String,
        status: StatusRef,
        #[arg(long, conflicts_with_all = ["bottom", "before", "after"])]
        top: bool,
        #[arg(long, conflicts_with_all = ["before", "after"])]
        bottom: bool,
        #[arg(long, conflicts_with = "after")]
        before: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        if_version: Option<u64>,
        #[arg(long)]
        if_status: Option<StatusRef>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Become the owner and move to an active status.
    Claim {
        item: String,
        #[arg(long)]
        owner: Option<AgentLookup>,
        #[arg(long)]
        to: Option<StatusRef>,
        #[arg(long, help = "Replace another owner")]
        steal: bool,
        #[arg(long, help = "Allow claiming an item in a done status")]
        reopen: bool,
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        if_version: Option<u64>,
        #[arg(long)]
        if_status: Option<StatusRef>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Clear ownership and optionally move the item.
    Release {
        item: String,
        #[arg(long)]
        to: Option<StatusRef>,
        #[arg(long)]
        message: Option<String>,
        #[arg(long, help = "Release an item owned by another agent")]
        steal: bool,
        #[arg(long)]
        if_version: Option<u64>,
        #[arg(long)]
        if_status: Option<StatusRef>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Report activity on an item owned by the caller.
    Heartbeat { item: String },
    /// Set or clear ownership.
    Own {
        item: String,
        #[arg(required_unless_present = "none", conflicts_with = "none")]
        owner: Option<AgentLookup>,
        #[arg(long)]
        none: bool,
        /// Replace a different owner, or release someone else's item.
        #[arg(long)]
        steal: bool,
        /// Record why ownership changed.
        #[arg(long)]
        message: Option<String>,
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Subscribe to an item (default: the caller).
    Subscribe {
        item: String,
        #[arg(long = "agent")]
        agents: Vec<AgentLookup>,
        #[arg(long, value_parser = parse_subscription_level)]
        level: Option<board_core::SubscriptionLevel>,
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// Unsubscribe from an item (default: the caller).
    Unsubscribe {
        item: String,
        #[arg(long = "agent")]
        agents: Vec<AgentLookup>,
        #[arg(long)]
        if_version: Option<u64>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
}

/// Optional owner precondition shared by item mutation commands.
#[derive(Debug, Args, Default)]
pub(crate) struct OwnerGuard {
    /// Apply only if the item is owned by this agent.
    #[arg(long, conflicts_with = "if_unowned")]
    pub if_owner: Option<AgentLookup>,
    /// Apply only if the item has no owner.
    #[arg(long, conflicts_with = "if_owner")]
    pub if_unowned: bool,
}

/// Parses an activity kind through `ActivityKind` itself, so every kind the
/// core knows is accepted (a hard-coded list here once left out
/// `attachments`). Only the error message lists the kinds.
fn parse_activity_kind(raw: &str) -> Result<ActivityKind, String> {
    serde_json::from_value::<ActivityKind>(serde_json::Value::String(raw.to_owned())).map_err(
        |_| {
            "expected handoff, status, edits, comments, subscribers, attachments, deps, waiting, fields or mentions"
                .to_owned()
        },
    )
}

fn parse_subscription_level(raw: &str) -> Result<board_core::SubscriptionLevel, String> {
    board_core::SubscriptionLevel::parse(raw).map_err(|error| error.to_string())
}

fn parse_activity_since(raw: &str) -> Result<ActivitySince, String> {
    if let Ok(cursor) = raw.parse::<Cursor>() {
        return Ok(ActivitySince::Cursor(cursor));
    }
    raw.parse::<i64>()
        .map(|millis| ActivitySince::Timestamp(Timestamp(millis)))
        .map_err(|_| "expected an event cursor or Unix timestamp in milliseconds".to_owned())
}

fn parse_stale_duration(raw: &str) -> Result<u64, String> {
    let boundary = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (number, unit) = raw.split_at(boundary);
    let number = number
        .parse::<u64>()
        .map_err(|_| "expected a duration such as 90s, 30m, 2h or 1d".to_owned())?;
    let seconds_per_unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err("duration unit must be s, m, h or d".to_owned()),
    };
    number
        .checked_mul(seconds_per_unit)
        .ok_or_else(|| "duration is too large".to_owned())
}

fn parse_owner_state(raw: &str) -> Result<AgentState, String> {
    match raw {
        "active" => Ok(AgentState::Active),
        "disabled" => Ok(AgentState::Disabled),
        _ => Err("expected active or disabled".to_owned()),
    }
}

fn parse_agent_lookup_or_me(raw: &str) -> Result<AgentLookupOrMe, String> {
    if raw.trim() == "me" {
        Ok(AgentLookupOrMe::Me)
    } else {
        raw.parse::<AgentLookup>()
            .map(AgentLookupOrMe::Agent)
            .map_err(|error| error.to_string())
    }
}

fn parse_item_sort(raw: &str) -> Result<ItemSort, String> {
    match raw {
        "rank" => Ok(ItemSort::Rank),
        "activity" => Ok(ItemSort::Activity),
        _ => Err("expected rank or activity".to_owned()),
    }
}
#[derive(Debug, Subcommand)]
pub(crate) enum Milestone {
    /// List a project's milestones and live task counts.
    List { project: String },
    /// Create a milestone in a project.
    Create {
        project: String,
        #[arg(long)]
        name: MilestoneName,
    },
    /// Rename a milestone in a project.
    Rename {
        project: String,
        milestone: MilestoneId,
        #[arg(long)]
        name: MilestoneName,
    },
    /// Set the display order of a project's milestones.
    Reorder {
        project: String,
        /// Comma-separated milestone IDs in display order.
        #[arg(long, value_name = "IDS", value_parser = parse_milestone_order)]
        order: MilestoneOrder,
        /// Require the current milestone order to match these comma-separated IDs.
        #[arg(long, value_name = "IDS", value_parser = parse_milestone_order)]
        if_order: Option<MilestoneOrder>,
    },
    /// Delete a milestone from a project.
    Delete {
        project: String,
        milestone: MilestoneId,
        /// Detach tasks assigned to this milestone instead of refusing when tasks remain.
        #[arg(long)]
        detach: bool,
        #[arg(long, required = true)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Label {
    /// Create a reusable board label.
    Create {
        name: LabelName,
        #[arg(long)]
        color: Option<Color>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        group: Option<LabelRef>,
        #[arg(long, value_parser = parse_applies_to)]
        applies_to: Option<LabelAppliesTo>,
    },
    /// List the board label catalog.
    List {
        #[command(flatten)]
        page: Page,
    },
    /// Change a label; clearing its group makes it independent.
    Update {
        label: LabelRef,
        #[arg(long)]
        name: Option<LabelName>,
        #[arg(long)]
        color: Option<Color>,
        #[arg(long, conflicts_with = "color")]
        clear_color: bool,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, conflicts_with = "description")]
        clear_description: bool,
        #[arg(long)]
        group: Option<LabelRef>,
        #[arg(long, conflicts_with = "group")]
        no_group: bool,
        #[arg(long, value_parser = parse_applies_to)]
        applies_to: Option<LabelAppliesTo>,
    },
    /// Remove a label from the catalog and every item.
    Delete {
        label: LabelRef,
        #[arg(long, required = true)]
        yes: bool,
    },
}
#[derive(Debug, Subcommand)]
pub(crate) enum Comment {
    /// Add a comment; '-' reads stdin.
    Add {
        item: String,
        body: String,
        /// Root comment id when this comment replies to a thread.
        #[arg(long)]
        reply_to: Option<CommentId>,
        /// Add the comment only if the item is still at this version.
        #[arg(long)]
        if_version: Option<u64>,
        /// Allow mention notices and automatic subscriptions only for board members.
        #[arg(long)]
        mentions_members_only: bool,
        /// Accepted for compatibility with existing scripts and hidden from
        /// help: it still sends `kind: progress`, which nothing shows.
        #[arg(long, hide = true)]
        progress: bool,
        #[command(flatten)]
        owner_guard: OwnerGuard,
        /// Attach one or more files to the new comment.
        #[arg(long = "attach", value_name = "FILE", num_args = 1.., action = clap::ArgAction::Append)]
        attachments: Vec<PathBuf>,
    },
    /// Read a page of comments in creation order.
    List {
        item: String,
        #[command(flatten)]
        page: Page,
        /// Read the newest N comments (1 to 500), in creation order. Keep this flag to page to older comments.
        #[arg(
            long,
            value_name = "N",
            conflicts_with = "limit",
            value_parser = clap::value_parser!(u32).range(1..=i64::from(board_core::limits::MAX_PAGE_LIMIT))
        )]
        last: Option<u32>,
    },
    /// Show one comment by its exact ID.
    Show { comment: CommentId },
    /// Resolve one comment thread.
    Resolve {
        root: CommentId,
        /// Reply that answers the thread.
        #[arg(long)]
        answer: Option<CommentId>,
    },
    /// Reopen one comment thread.
    Reopen { root: CommentId },
    /// Edit your own comment; '-' reads stdin. The old text stays as a
    /// revision (`board comment revisions`).
    Edit {
        comment: CommentId,
        body: String,
        /// Apply only when the comment is at this revision (its number of
        /// edits); a stale edit exits 4 (`revision_mismatch`).
        #[arg(long)]
        if_revision: Option<u64>,
    },
    /// List a comment's saved earlier texts, oldest first (at most 20).
    Revisions { comment: CommentId },
    /// Delete a comment and remove its text from the board's store.
    #[command(long_about = COMMENT_DELETE_HELP)]
    Delete {
        comment: CommentId,
        /// Use the local-administrator socket outside a session, for example to remove a
        /// secret from another agent's comment.
        #[arg(long)]
        admin: bool,
    },
    /// Remove a comment's saved earlier texts and keep its current text.
    #[command(long_about = COMMENT_PURGE_HELP)]
    PurgeRevisions {
        comment: CommentId,
        /// Use the local-administrator socket outside an agent session.
        #[arg(long)]
        admin: bool,
    },
    /// React to a comment (`--comment`) or to the item's description.
    /// NAME is one of +1, -1, eyes, check, heart, tada, rocket, thinking.
    React {
        item: String,
        #[arg(allow_hyphen_values = true)]
        name: board_core::ReactionName,
        /// Comment on ITEM to react to; without it, the item's description.
        #[arg(long)]
        comment: Option<CommentId>,
    },
    /// Remove your reaction from a comment (`--comment`) or a description.
    Unreact {
        item: String,
        #[arg(allow_hyphen_values = true)]
        name: board_core::ReactionName,
        /// Comment on ITEM; without it, the item's description.
        #[arg(long)]
        comment: Option<CommentId>,
    },
    /// List the reactions on a comment (`--comment`) or a description.
    Reactions {
        item: String,
        /// Comment on ITEM; without it, the item's description.
        #[arg(long)]
        comment: Option<CommentId>,
    },
}

/// The long help of `board comment delete`: what a delete removes, and what
/// it cannot remove.
const COMMENT_DELETE_HELP: &str = "Delete a comment and remove its text from the board's store.

The comment's author, a board admin or the local administrator (`--admin`) can delete a comment. The comment stays as a tombstone (who deleted it, and when), so a thread keeps its replies. In one write, the delete removes the text from the comment, its saved revisions, its mentions and reactions, the stored events, the stored results of idempotency keys and the inbox notices, and it removes the comment's attachments.

A delete cannot remove copies that already left boardd: events that clients already received, webhook, exec and fleet deliveries already sent, and message text already shown to an agent. An item or board delete clears its comments in the same way. A delete cannot remove the subject and body of a direct message that an agent sent, also when the message is about a deleted item: boardd has no message delete, so treat a secret in a direct message as leaked. It cannot remove a reply's quote of the comment, a file that another comment also uses, older backups (the board.db.pre-<version>.bak that an upgrade wrote, board backup output), the 7-day fingerprint of a keyed request or a keyed attachment upload (which can confirm a guess of the text, the file name or the file), or bytes that the file system keeps. A pasted secret is leaked once read: rotate it (board agent rotate-token for an agent token) even after the delete. If details.outcome is unknown, read the current state first. If you retry a keyed delete, use the original --idempotency-key and arguments.";

/// The long help of `board comment purge-revisions`.
const COMMENT_PURGE_HELP: &str = "Remove a comment's saved earlier texts and keep its current text.

Use it when an earlier text held a secret and the current text is correct. The rule is the same as for `board comment delete`: the author, a board admin or the local administrator. It removes the saved revisions and every earlier text in the stored events, idempotency results and inbox notices. It cannot remove copies that already left the board or older backups (see `board comment delete --help`).";

#[derive(Debug, Subcommand)]
pub(crate) enum Attach {
    /// Upload one or more files to an item or comment.
    Add {
        item: String,
        #[arg(required = true, value_name = "FILE", num_args = 1..)]
        files: Vec<PathBuf>,
        #[arg(long)]
        comment: Option<CommentId>,
        /// Override the base name for one file, e.g. docs/report.pdf.
        /// The daemon rewrites the name on upload. With attachment.paths,
        /// the result includes the folder path alongside the flat name.
        #[arg(long)]
        name: Option<String>,
        /// Declare the Content-Type (only valid with one file).
        #[arg(long = "type")]
        content_type: Option<String>,
        #[command(flatten)]
        owner_guard: OwnerGuard,
    },
    /// List attachments on an item or one comment.
    List {
        item: String,
        #[arg(long)]
        comment: Option<CommentId>,
        #[command(flatten)]
        page: Page,
    },
    /// Download one attachment.
    ///
    /// Without -o, a terminal saves only the safe file name in the
    /// current directory. A leading dot becomes an underscore. Existing
    /// files are not overwritten. A pipe receives the bytes on stdout.
    Get {
        attachment: AttachmentId,
        #[arg(short = 'o', value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Remove one attachment.
    ///
    /// Without --idempotency-key, it sends the fixed key `attach-rm:<attachment>`.
    Rm {
        attachment: AttachmentId,
        #[arg(long)]
        if_owner: Option<AgentLookup>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Admin {
    /// Create a consistent database and attachment backup.
    Backup { dir: PathBuf },
    /// Count notices by topic and urgency, and how many their recipient
    /// acted on within 10 minutes (read-only, no message text).
    DeliveryReport {
        /// Count only the notices about this board.
        #[arg(long)]
        board: Option<BoardRef>,
        /// Count only the notices since this Unix time in milliseconds.
        #[arg(long, value_parser = parse_report_since)]
        since: Option<Timestamp>,
    },
}

fn parse_report_since(raw: &str) -> Result<Timestamp, String> {
    raw.parse::<i64>()
        .map(Timestamp)
        .map_err(|_| "expected a Unix timestamp in milliseconds".to_owned())
}
fn parse_applies_to(raw: &str) -> Result<LabelAppliesTo, String> {
    match raw {
        "task" => Ok(LabelAppliesTo::Task),
        "project" => Ok(LabelAppliesTo::Project),
        "any" => Ok(LabelAppliesTo::Any),
        _ => Err("expected task, project or any".into()),
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Agent {
    /// Register an identity and save its credential.
    Register {
        name: AgentName,
        /// Parent agent that owns this delegate identity.
        #[arg(long)]
        parent: Option<AgentLookup>,
        /// Optional lifetime such as 8h (60 seconds through 30 days).
        #[arg(long = "ttl", value_name = "DURATION", value_parser = parse_agent_ttl)]
        ttl_secs: Option<u64>,
        /// Use the local-administrator socket (required with a selected identity or in an agent session).
        #[arg(long)]
        admin: bool,
        #[arg(long, value_parser = parse_kind, default_value = "agent")]
        kind: AgentKind,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long, value_parser = parse_harness)]
        harness: Option<Harness>,
        #[arg(long)]
        harness_ref: Option<String>,
        /// Delivery destination: exec JSON argv, webhook URL, or fleet session; webhook and fleet accept escalate=<agent>.
        #[arg(long, value_name = "SPEC", value_parser = crate::delivery::parse)]
        deliver: Vec<board_core::DeliveryChannelRegistration>,
        /// Approve the exact delivery configuration without an interactive prompt.
        #[arg(long)]
        yes: bool,
        /// Print the secret token explicitly for use in another environment.
        #[arg(long)]
        print_token: bool,
        /// Do not write a credential file; print the token once.
        #[arg(long)]
        no_save: bool,
    },
    /// List a page of registered agents.
    List {
        #[command(flatten)]
        page: Page,
        /// Filter by daemon-derived presence; repeat to combine states.
        #[arg(long = "state", value_enum)]
        states: Vec<PresenceStateArg>,
        /// List only the selected agent's direct delegates.
        #[arg(long)]
        parent: Option<AgentLookup>,
    },
    /// Show an agent by name, @name or id.
    Show { agent: AgentLookup },
    /// Update a profile; harness changes require local administration.
    Update {
        agent: Option<AgentLookup>,
        /// Use local administration for privileged profile or channel changes.
        #[arg(long)]
        admin: bool,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long, value_parser = parse_harness)]
        harness: Option<Harness>,
        #[arg(long)]
        harness_ref: Option<String>,
        /// Delivery destination: exec JSON argv, webhook URL, or fleet session; webhook and fleet accept escalate=<agent>.
        #[arg(long, value_name = "SPEC", value_parser = crate::delivery::parse_spec)]
        deliver: Vec<crate::delivery::DeliverSpec>,
        /// Fleet channel to repoint when the agent has more than one.
        #[arg(long, requires = "deliver")]
        channel: Option<String>,
        /// Approve the exact delivery configuration without an interactive prompt.
        #[arg(long)]
        yes: bool,
        /// Remove all delivery channels (requires confirmation or --yes).
        #[arg(long, conflicts_with = "deliver")]
        clear_delivery: bool,
        /// Digest period for routine notices, such as 30m (60s through 24h), or off.
        #[arg(long, value_name = "DURATION|off", value_parser = parse_digest)]
        digest: Option<u32>,
        /// Topics delivered at once, comma-separated; an empty value clears the list.
        #[arg(long, value_name = "TOPIC,...", value_parser = parse_topics)]
        immediate: Option<Topics>,
        /// Topics that may wait for the digest, comma-separated; an empty value clears the list.
        #[arg(long, value_name = "TOPIC,...", value_parser = parse_topics)]
        digest_topics: Option<Topics>,
    },
    /// Probe one or all of an agent's configured delivery channels.
    TestDelivery {
        agent: Option<AgentLookup>,
        /// Use the local-administrator socket to probe another agent.
        #[arg(long)]
        admin: bool,
        #[arg(long)]
        channel: Option<String>,
    },
    /// Rotate a token, replacing a local credential file when present.
    RotateToken {
        agent: Option<AgentLookup>,
        /// Use local administration to rotate another agent's token (outside an agent session).
        #[arg(long)]
        admin: bool,
        /// Print the new secret token; required when no local credential exists.
        #[arg(long)]
        print_token: bool,
        /// Print the new token once and remove any saved copy of the replaced token.
        #[arg(long)]
        no_save: bool,
    },
    /// Disable an agent as local administrator, preserving its history.
    Disable {
        agent: AgentLookup,
        /// Use the local-administrator socket (required with a selected identity or in an agent session).
        #[arg(long)]
        admin: bool,
        #[arg(long, required = true)]
        yes: bool,
    },
}

fn parse_kind(raw: &str) -> Result<AgentKind, String> {
    match raw {
        "agent" => Ok(AgentKind::Agent),
        "human" => Ok(AgentKind::Human),
        _ => Err("expected agent or human".into()),
    }
}

fn parse_harness(raw: &str) -> Result<Harness, String> {
    match raw {
        "claude_code" | "claude-code" | "claude" => Ok(Harness::ClaudeCode),
        "codex" => Ok(Harness::Codex),
        "cursor" => Ok(Harness::Cursor),
        "opencode" => Ok(Harness::Opencode),
        "fleet" => Ok(Harness::Fleet),
        "other" => Ok(Harness::Other),
        _ => Err("expected claude_code, codex, cursor, opencode, fleet or other".into()),
    }
}

#[derive(Debug, Args, Default)]
pub(crate) struct InboxList {
    /// List unread messages (the default).
    #[arg(long, conflicts_with = "all")]
    pub unread: bool,
    /// Include messages already read.
    #[arg(long)]
    pub all: bool,
    /// Filter by notification topic.
    #[arg(long, value_parser = parse_topic)]
    pub topic: Option<board_core::Topic>,
    /// Filter by sending agent.
    #[arg(long = "from")]
    pub sender: Option<AgentLookup>,
    #[command(flatten)]
    pub page: Page,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Inbox {
    /// Inject unread messages into a harness hook; always fail open.
    Hook {
        #[arg(long, value_enum)]
        harness: crate::hook::Harness,
        #[arg(long)]
        event: String,
    },
    /// List unread messages, or include read messages with --all.
    List {
        #[command(flatten)]
        list: InboxList,
    },
    /// Read full messages and mark them read.
    Read {
        #[arg(required_unless_present = "unread", conflicts_with = "unread", num_args = 1..)]
        ids: Vec<board_core::MessageId>,
        #[arg(long)]
        unread: bool,
    },
    /// Mark messages read without displaying their bodies.
    MarkRead {
        #[arg(required_unless_present = "all", conflicts_with = "all", num_args = 1..)]
        ids: Vec<board_core::MessageId>,
        #[arg(long)]
        all: bool,
    },
    /// Send a direct message (body '-' reads stdin).
    Send {
        #[arg(required = true, num_args = 1..)]
        agents: Vec<AgentLookup>,
        body: String,
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        about: Option<String>,
        /// Mark the message urgent (only agents in delivery.urgent-senders).
        #[arg(long)]
        urgent: bool,
    },
    /// Show unread total and notification counts by topic.
    Count,
    /// Follow the private inbox stream until Ctrl-C.
    Watch {
        #[arg(long)]
        after: Option<board_core::Cursor>,
        /// One framed, untrusted-input summary per new message only.
        #[arg(long)]
        lines: bool,
    },
    /// Exit 2 when a message is unread; exit 0 on timeout.
    Wait {
        /// Filter by notification topic.
        #[arg(long, value_parser = parse_topic)]
        topic: Option<board_core::Topic>,
        /// Filter by sending agent.
        #[arg(long = "from")]
        sender: Option<AgentLookup>,
        /// Filter by referenced item.
        #[arg(long)]
        about: Option<String>,
        /// Resume from an inbox cursor instead of checking existing unread messages.
        #[arg(long)]
        after: Option<board_core::Cursor>,
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<std::time::Duration>,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum Settings {
    /// Show daemon-wide settings.
    Show,
    /// Change inbox or delivery settings (human/admin only).
    Set { key: String, value: String },
}

/// Parses a notification topic through `board_core::Topic` itself, so every
/// topic the core knows is accepted (a hard-coded list here once left out
/// `waiting_on` and the repoint topics). The error lists the topics the
/// protocol announces.
fn parse_topic(raw: &str) -> Result<board_core::Topic, String> {
    match serde_json::from_value::<board_core::Topic>(serde_json::Value::String(raw.to_owned())) {
        Ok(board_core::Topic::Unknown | board_core::Topic::WaitRequested) | Err(_) => Err(format!(
            "expected {}",
            board_protocol::handshake::TOPICS.join(", ")
        )),
        Ok(topic) => Ok(topic),
    }
}

/// A comma-separated topic list (`board agent update --immediate`).
#[derive(Debug, Clone)]
pub(crate) struct Topics(pub(crate) Vec<board_core::Topic>);

/// An empty value is an empty list (it clears the preference).
fn parse_topics(raw: &str) -> Result<Topics, String> {
    raw.split(',')
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(parse_topic)
        .collect::<Result<_, _>>()
        .map(Topics)
}

/// A digest period: `off` (0), or a whole-second duration from 60s through 24h.
fn parse_digest(raw: &str) -> Result<u32, String> {
    if raw == "off" {
        return Ok(0);
    }
    let duration = parse_duration(raw)?;
    u32::try_from(duration.as_secs())
        .ok()
        .filter(|secs| {
            duration.subsec_nanos() == 0
                && (board_core::urgency::DIGEST_SECS_MIN..=board_core::urgency::DIGEST_SECS_MAX)
                    .contains(secs)
        })
        .ok_or_else(|| {
            "digest must be off or a whole-second duration from 60s through 24h".to_owned()
        })
}

pub(crate) fn parse_duration(raw: &str) -> Result<std::time::Duration, String> {
    let boundary = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (number, unit) = raw.split_at(boundary);
    let number: u64 = number
        .parse()
        .map_err(|_| "expected a duration such as 500ms, 30s, 12h or 7d".to_owned())?;
    let millis = match unit {
        "ms" => 1,
        "s" | "" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err("duration unit must be ms, s, m, h or d".to_owned()),
    };
    number
        .checked_mul(millis)
        .map(std::time::Duration::from_millis)
        .ok_or_else(|| "duration is too large".to_owned())
}

/// `BOARD_REQUEST_TIMEOUT`: at most 24 h, so a keyed retry after a stalled
/// reply stays inside the idempotency key retention
/// ([`board_core::limits::MAX_REQUEST_TIMEOUT_MS`]).
pub(crate) fn parse_request_timeout(raw: &str) -> Result<std::time::Duration, String> {
    let timeout = parse_duration(raw)?;
    if timeout > std::time::Duration::from_millis(board_core::limits::MAX_REQUEST_TIMEOUT_MS) {
        return Err(
            "must be at most 24h, so a retry with the same idempotency key stays inside the 7-day key retention"
                .to_owned(),
        );
    }
    Ok(timeout)
}

fn parse_agent_ttl(raw: &str) -> Result<u64, String> {
    let duration = parse_duration(raw)?;
    let seconds = duration.as_secs();
    if duration.subsec_nanos() != 0 || !(60..=2_592_000).contains(&seconds) {
        return Err("agent TTL must be a whole-second duration from 60s through 30d".to_owned());
    }
    Ok(seconds)
}

#[cfg(test)]
mod inbox_tests {
    use super::*;

    #[test]
    fn durations_are_checked_and_units_are_explicit() {
        for (raw, millis) in [
            ("500ms", 500),
            ("3s", 3000),
            ("2m", 120_000),
            ("12h", 43_200_000),
            ("7d", 604_800_000),
        ] {
            assert_eq!(parse_duration(raw).unwrap().as_millis(), millis);
        }
        for raw in ["", "-1s", "1.5h", "1w", "18446744073709551615d"] {
            assert!(parse_duration(raw).is_err(), "accepted {raw}");
        }
    }

    #[test]
    fn inbox_selectors_and_multi_recipient_send_parse_without_connecting() {
        let parsed = Cli::try_parse_from([
            "board",
            "inbox",
            "send",
            "alice",
            "bob",
            "hello there",
            "--about",
            "web#1",
        ])
        .unwrap();
        let Command::Inbox {
            command: Some(Inbox::Send { agents, body, .. }),
            ..
        } = parsed.command
        else {
            panic!("expected inbox send")
        };
        assert_eq!(agents.len(), 2);
        assert_eq!(body, "hello there");
        for args in [
            vec!["board", "inbox", "read"],
            vec!["board", "inbox", "mark-read"],
            vec!["board", "inbox", "--all", "--unread"],
            vec!["board", "inbox", "read", "--unread", "msg_bad"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        assert!(Cli::try_parse_from(["board", "inbox", "read", "--unread"]).is_ok());
        assert!(Cli::try_parse_from(["board", "inbox", "mark-read", "--all"]).is_ok());
    }

    #[test]
    fn ask_wait_flag_conflicts_with_setting_a_new_wait() {
        let wait = board_core::WaitId::new().to_string();
        for args in [
            vec![
                "board", "task", "ask", "web#1", "alice", "q?", "--wait", &wait,
            ],
            vec![
                "board",
                "task",
                "ask",
                "web#1",
                "alice",
                "--questions",
                "q.json",
                "--wait",
                &wait,
            ],
            vec!["board", "task", "ask", "web#1", "--wait", &wait],
            vec!["board", "task", "ask", "web#1", "--clear", "--force"],
            vec!["board", "task", "ask", "web#1", "alice", "q?", "--force"],
            vec![
                "board",
                "task",
                "ask",
                "web#1",
                "--reactivate",
                "--wait",
                &wait,
                "--force",
            ],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
        for args in [
            vec!["board", "task", "ask", "web#1", "--clear", "--wait", &wait],
            vec![
                "board", "task", "ask", "web#1", "--clear", "--wait", &wait, "--force",
            ],
            vec![
                "board",
                "task",
                "ask",
                "web#1",
                "--reactivate",
                "--wait",
                &wait,
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_ok());
        }
    }
}
