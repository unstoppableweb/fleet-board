//! `board mcp` end to end (AGENTS.md test policy: an e2e smoke, and the
//! claim race guard). A real daemon in a temporary `$BOARD_HOME`; the MCP
//! client is plain JSON-RPC lines over the server's stdin and stdout.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};

const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const RACE_ROUNDS: usize = 12;

struct Home {
    dir: tempfile::TempDir,
    daemon: PathBuf,
    /// The autostarted daemon serves MCP Events (`BOARD_MCP_EVENTS`).
    events: bool,
}

impl Home {
    fn new() -> Result<Self> {
        let board = PathBuf::from(env!("CARGO_BIN_EXE_board"));
        let daemon = std::env::var_os("BOARDD_BIN")
            .map(PathBuf::from)
            .into_iter()
            .chain(
                std::env::var_os("CARGO_TARGET_DIR")
                    .map(|dir| PathBuf::from(dir).join("debug/boardd")),
            )
            .chain(board.parent().map(|dir| dir.join("boardd")))
            .find(|path| path.is_file())
            .context("boardd is missing; build it first: cargo build -p boardd")?;
        Ok(Self {
            dir: tempfile::tempdir()?,
            daemon,
            events: false,
        })
    }

    /// A home whose daemon serves MCP Events.
    fn with_events() -> Result<Self> {
        let mut home = Self::new()?;
        home.events = true;
        Ok(home)
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn command(&self, agent: Option<&str>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_board"));
        command
            .env("BOARD_HOME", self.path())
            // The autostarted daemon exits with this test process.
            .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
            .env("BOARDD_BIN", &self.daemon)
            .env("BOARD_HTTP_ADDR", "127.0.0.1:0")
            .env("TOKIO_WORKER_THREADS", "2")
            .env_remove("BOARD_AGENT")
            .env_remove("BOARD_AGENT_TOKEN")
            .env_remove("BOARD_REQUIRE_TOKEN_ENV")
            .env_remove("FLEET_SESSION_ID")
            .env_remove("BOARD_SLUG")
            .env_remove("BOARD_IDEMPOTENCY_KEY")
            .env_remove("BOARD_NOTICE");
        if self.events {
            command.env("BOARD_MCP_EVENTS", "1");
        } else {
            command.env_remove("BOARD_MCP_EVENTS");
        }
        if let Some(agent) = agent {
            command.env("BOARD_AGENT", agent);
        }
        command
    }

    fn run(&self, agent: Option<&str>, args: &[&str]) -> Result<Output> {
        Ok(self
            .command(agent)
            .args(args)
            .stdin(Stdio::null())
            .output()?)
    }

    fn ok(&self, agent: Option<&str>, args: &[&str]) -> Result<Value> {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.run(agent, &full)?;
        ensure!(
            out.status.success(),
            "board {args:?} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    /// `board mcp` as `agent`, or as the sole local credential for `None`.
    fn mcp(&self, agent: Option<&str>) -> Result<Mcp> {
        self.mcp_env(agent, &[], &[])
    }

    /// [`Home::mcp`] with more environment variables and `board mcp` arguments.
    fn mcp_env(&self, agent: Option<&str>, env: &[(&str, &str)], args: &[&str]) -> Result<Mcp> {
        let mut child = self
            .command(agent)
            .envs(env.iter().copied())
            .arg("mcp")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("stdin")?;
        let stdout = child.stdout.take().context("stdout")?;
        let (lines, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let mut mcp = Mcp {
            child,
            stdin,
            replies,
            next_id: 1,
            seen: Vec::new(),
        };
        let init = mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "board-it", "version": "1" }
            }),
        )?;
        ensure!(
            init["result"]["serverInfo"]["name"] == "fleet-board",
            "{init}"
        );
        mcp.notify("notifications/initialized")?;
        Ok(mcp)
    }

    fn stop(&self) {
        let _ = self.run(None, &["daemon", "stop"]);
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<std::io::Result<String>>,
    next_id: u64,
    /// Every stdout line read so far.
    seen: Vec<String>,
}

impl Mcp {
    fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::Map::new();
        line.insert("jsonrpc".to_owned(), json!("2.0"));
        line.insert("id".to_owned(), json!(id));
        line.insert("method".to_owned(), json!(method));
        line.insert("params".to_owned(), params);
        let line = Value::Object(line);
        writeln!(self.stdin, "{line}")?;
        self.stdin.flush()?;
        Ok(id)
    }

    fn notify(&mut self, method: &str) -> Result<()> {
        writeln!(
            self.stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "method": method })
        )?;
        Ok(self.stdin.flush()?)
    }

    /// Reads frames until the reply to `id`. Every stdout line must be a
    /// JSON-RPC frame: the server writes nothing else there.
    fn reply(&mut self, id: u64) -> Result<Value> {
        loop {
            let line = self
                .replies
                .recv_timeout(REPLY_TIMEOUT)
                .context("no reply from board mcp")??;
            self.seen.push(line.clone());
            let frame: Value = serde_json::from_str(&line)
                .with_context(|| format!("stdout carried a non-JSON line: {line}"))?;
            ensure!(frame["jsonrpc"] == "2.0", "not a JSON-RPC frame: {frame}");
            if frame["id"] == json!(id) {
                return Ok(frame);
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params)?;
        self.reply(id)
    }

    /// Calls a tool; returns the `CallToolResult`.
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let mut params = serde_json::Map::new();
        params.insert("name".to_owned(), json!(name));
        params.insert("arguments".to_owned(), arguments);
        let frame = self.request("tools/call", Value::Object(params))?;
        match frame.get("result") {
            Some(result) => Ok(result.clone()),
            None => bail!("{name} failed: {frame}"),
        }
    }

    /// Calls a tool that must succeed; returns its structured content.
    fn ok(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self.call(name, arguments)?;
        ensure!(result["isError"] != true, "{name}: {result}");
        Ok(result["structuredContent"].clone())
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn setup() -> Result<Home> {
    let home = Home::new()?;
    home.ok(None, &["agent", "register", "alice"])?;
    home.ok(None, &["agent", "register", "--admin", "bob"])?;
    home.ok(Some("alice"), &["board", "create", "web", "--name", "Web"])?;
    home.ok(Some("bob"), &["board", "join", "web"])?;
    Ok(home)
}

#[test]
fn mcp_refuses_to_start_without_an_identity() -> Result<()> {
    let home = Home::new()?;
    let out = home.run(None, &["mcp"])?;
    assert_eq!(
        out.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "stdout must carry MCP frames only");
    Ok(())
}

#[test]
fn favorites_mcp_round_trip() -> Result<()> {
    let home = setup()?;
    let created = home.ok(Some("alice"), &["-b", "web", "task", "create", "Pinned"])?;
    let item = &created["item"]["id"];
    let mut mcp = home.mcp_env(Some("alice"), &[], &["--toolsets", "items"])?;
    let args = json!({ "item": item, "idempotency_key": "pin" });
    let added = mcp.ok("board_item_favorite", args.clone())?;
    assert_eq!(added["replayed"], false);
    assert_eq!(mcp.ok("board_item_favorite", args)?["replayed"], true);
    let page = mcp.ok("board_favorites_list", json!({ "item": item }))?;
    assert_eq!(page["items"], json!([item]));
    assert_eq!(page["inbox_cursor"], added["inbox_cursor"]);
    mcp.ok("board_item_unfavorite", json!({ "item": item }))?;
    assert_eq!(
        mcp.ok("board_favorites_list", json!({}))?["items"],
        json!([])
    );
    Ok(())
}

#[test]
fn favorites_writes_check_the_connection_that_sends_them() -> Result<()> {
    let home = setup()?;
    home.ok(Some("alice"), &["-b", "web", "task", "create", "Pinned"])?;
    let older = OlderDaemon::replace(home.path())?;
    older.pass_next(1);
    let mut mcp = home.mcp_env(Some("alice"), &[], &["--toolsets", "items"])?;
    for (verb, method) in [("add", "favorite"), ("remove", "unfavorite")] {
        older.pass_next(1);
        let out = home.run(Some("alice"), &["--json", "favorite", verb, "web#1"])?;
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let error: Value = serde_json::from_slice(&out.stderr)?;
        assert_eq!(error["error"]["code"], "unsupported");
        let reply = mcp.request(
            "tools/call",
            json!({ "name": format!("board_item_{method}"), "arguments": { "item": "web#1" } }),
        )?;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("favorites.v1")),
            "{reply}"
        );
        assert!(
            !older
                .requests()
                .iter()
                .any(|request| request.contains(&format!("\"method\":\"{method}\"")))
        );
    }
    Ok(())
}

#[test]
fn favorites_writes_follow_a_supported_hello_on_the_same_connection() -> Result<()> {
    let home = setup()?;
    home.ok(Some("alice"), &["-b", "web", "task", "create", "Pinned"])?;
    let relay = OlderDaemon::replace(home.path())?;
    relay.pass_next(usize::MAX);
    let mut mcp = home.mcp_env(Some("alice"), &[], &["--toolsets", "items"])?;
    for (verb, method) in [("add", "favorite"), ("remove", "unfavorite")] {
        home.ok(Some("alice"), &["favorite", verb, "web#1"])?;
        mcp.ok(&format!("board_item_{method}"), json!({ "item": "web#1" }))?;
    }

    let frames = relay
        .shared
        .favorite_frames
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut welcomes = HashMap::new();
    let mut writes = Vec::new();
    for &(connection, frame) in frames.iter() {
        match frame {
            FavoriteFrame::Hello(supported) => {
                welcomes.insert(connection, supported);
            }
            FavoriteFrame::Write(method) => {
                writes.push((method, welcomes.get(&connection) == Some(&true)));
            }
        }
    }
    assert_eq!(
        writes,
        [
            ("favorite", true),
            ("favorite", true),
            ("unfavorite", true),
            ("unfavorite", true)
        ],
        "{frames:?}"
    );
    Ok(())
}

#[test]
fn mcp_stdio_smoke() -> Result<()> {
    let home = setup()?;
    let mut mcp = home.mcp(Some("alice"))?;

    let tools = mcp.request("tools/list", json!({}))?;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .context("tools")?
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"board_task_claim_next"), "{names:?}");
    assert!(
        !names.contains(&"board_status_create"),
        "core is the default toolset"
    );
    assert!(
        !names
            .iter()
            .any(|name| name.contains("rotate") || name.contains("register"))
    );

    // Create (keyed, so a retry replays), claim and move with a guard.
    let args = json!({ "board": "web", "kind": "task", "title": "Ship it", "idempotency_key": "create-1" });
    let created = mcp.ok("board_item_create", args.clone())?;
    let replay = mcp.ok("board_item_create", args)?;
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["item"]["id"], created["item"]["id"]);
    let item = created["item"]["id"]
        .as_str()
        .context("item id")?
        .to_owned();
    let claimed = mcp.ok("board_item_claim", json!({ "item": item }))?;
    let version = claimed["item"]["version"].as_u64().context("version")?;
    // The MCP server names itself (`Board-Client: mcp`): its writes record `mcp`.
    let history = mcp.ok("board_item_history", json!({ "item": item }))?;
    let events = history["items"].as_array().context("history")?;
    assert_ne!(events.len(), 0, "{history}");
    assert!(
        events.iter().all(|event| event["surface"] == "mcp"),
        "{history}"
    );
    let read = mcp.ok("board_item_get", json!({ "item": item }))?;
    let shown_owner = read["item"]["owner"].clone();
    assert!(
        shown_owner["presence"].is_object(),
        "a read shows presence: {read}"
    );

    // A rejected argument gets a fixed text: no part of the input (built at
    // run time) comes back, only the schema field.
    let marker = format!("decode-marker-{}", std::process::id());
    let rejected = mcp.request(
        "tools/call",
        json!({ "name": "board_item_create", "arguments": {
            "board": "web", "kind": "task", "title": "t", "fields": marker,
        }}),
    )?;
    assert!(!rejected.to_string().contains(&marker), "the reply text");
    let error = &rejected["result"]["structuredContent"]["error"];
    assert!(
        rejected["result"]["isError"] == true,
        "isError matches: false"
    );
    assert!(error["code"] == "invalid_request", "code matches: false");
    assert!(
        error["details"]["reason"] == "malformed_request",
        "details.reason matches: false"
    );
    assert!(
        error["details"]["field"] == "fields",
        "details.field matches: false"
    );

    let stale = mcp.call(
        "board_item_move",
        json!({ "item": item, "to": { "status": "done" }, "if_version": version - 1 }),
    )?;
    assert_eq!(stale["isError"], true, "{stale}");
    assert_eq!(stale["structuredContent"]["error"]["code"], "conflict");
    assert_eq!(
        stale["structuredContent"]["error"]["details"]["reason"],
        "version_mismatch"
    );
    mcp.ok(
        "board_item_move",
        // The owner exactly as the item shows it (presence included) is a
        // valid `if_owner` guard.
        json!({
            "item": item,
            "to": { "status": "done" },
            "if_version": version,
            "if_owner": shown_owner,
        }),
    )?;
    mcp.ok(
        "board_comment_add",
        json!({ "item": item, "body": "done via MCP" }),
    )?;
    let shown = home.ok(Some("bob"), &["task", "show", &item])?;
    assert_eq!(shown["item"]["owner"]["name"], "alice");

    // An inline wait matches a message sent while it waits, and the next
    // result carries the unread notice without marking anything read.
    let wait = mcp.send(
        "tools/call",
        json!({ "name": "board_inbox_wait", "arguments": { "from": "bob", "timeout_secs": 30 } }),
    )?;
    thread::sleep(Duration::from_millis(300));
    home.ok(Some("bob"), &["inbox", "send", "alice", "ready for review"])?;
    let waited = mcp.reply(wait)?;
    let waited = &waited["result"];
    assert_eq!(waited["structuredContent"]["matched"], true, "{waited}");
    assert_eq!(waited["_meta"]["dev.fleet-board/unread"], 1, "{waited}");

    let timed_out = mcp.ok(
        "board_inbox_wait",
        json!({ "from": "alice", "after": waited["structuredContent"]["cursor"], "timeout_secs": 1 }),
    )?;
    assert_eq!(timed_out, json!({ "matched": false, "reason": "timeout" }));

    // Arguments are checked against the schema: an unknown field is refused
    // (the wire params would ignore it) and a bad value names its field. The
    // unknown name is caller text: the field is the object that holds it.
    let fixed_message =
        "the request does not match the method's schema; compare it with the schema";
    for (label, arguments, tool, field) in [
        (
            "unknown field",
            json!({ "surprise": 1 }),
            "board_whoami",
            None,
        ),
        (
            "unknown nested field",
            json!({ "item": item, "to": { "status": "done", "bogus": true } }),
            "board_item_move",
            Some("to"),
        ),
        (
            "wrong field type",
            json!({ "item": item, "to": { "status": "done" }, "if_version": "two" }),
            "board_item_move",
            Some("if_version"),
        ),
        (
            "position variant type",
            json!({ "item": item, "to": { "status": "done", "position": { "before": [marker] } } }),
            "board_item_move",
            Some("to.position.before"),
        ),
        (
            "missing required argument",
            json!({ "all_boards": true, marker.as_str(): 1 }),
            "board_item_query",
            Some("filter"),
        ),
        (
            "missing title",
            json!({ "board": "web", "kind": "task" }),
            "board_item_create",
            Some("title"),
        ),
        (
            "missing link target",
            json!({ "board": "web", "kind": "task", "title": "t", "links": [{"kind": "url"}] }),
            "board_item_create",
            Some("links[0].target"),
        ),
        (
            "null required argument",
            json!({ "all_boards": true, "filter": null, marker.as_str(): 1 }),
            "board_item_query",
            Some("filter"),
        ),
    ] {
        let refused = mcp.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )?;
        let result = &refused["result"];
        let error = &result["structuredContent"]["error"];
        assert!(result["isError"] == true, "{label}: isError matches: false");
        assert!(
            error["code"] == "invalid_request",
            "{label}: code matches: false"
        );
        assert!(
            error["message"] == fixed_message,
            "{label}: message matches: false"
        );
        assert!(
            error["details"]["reason"] == "malformed_request",
            "{label}: details.reason matches: false"
        );
        assert!(
            match field {
                Some(name) => error["details"].get("field") == Some(&json!(name)),
                None => error["details"].get("field").is_none(),
            },
            "{label}: details.field matches: false"
        );
        let text = refused.to_string();
        assert!(
            !["surprise", "bogus", "two", marker.as_str()]
                .iter()
                .any(|value| text.contains(*value)),
            "{label}: the reply text"
        );
    }

    let unknown = mcp.request(
        "tools/call",
        json!({ "name": "board_shutdown", "arguments": {} }),
    )?;
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    assert!(
        !unknown.to_string().contains("board_shutdown"),
        "the unknown tool error repeats the name: {unknown}"
    );
    // A toolset that does not exist is refused (exit 64) without its name.
    let toolsets = home.run(Some("alice"), &["mcp", "--toolsets", "toolset-marker-text"])?;
    let shown = String::from_utf8_lossy(&toolsets.stderr);
    assert_eq!(toolsets.status.code(), Some(64), "{shown}");
    assert!(
        shown.contains("unknown toolset") && !shown.contains("toolset-marker-text"),
        "the toolsets error repeats the value: {shown}"
    );

    // No token ever reaches stdout: not in a frame, not in a client
    // configuration (AGENTS.md: token handling).
    let token = std::fs::read_to_string(home.path().join("agents/alice.token"))?;
    let token = token.trim();
    ensure!(token.len() > 8, "alice has a token file");
    for line in &mcp.seen {
        assert!(!line.contains(token), "a stdout frame carried the token");
    }
    for client in ["claude-code", "codex"] {
        let config = home.run(Some("alice"), &["mcp", "config", "--client", client])?;
        ensure!(config.status.success(), "mcp config --client {client}");
        let text = String::from_utf8(config.stdout)?;
        assert!(
            !text.contains(token),
            "the {client} configuration carried the token"
        );
        assert!(text.contains("BOARD_AGENT"), "{text}");
    }
    Ok(())
}

/// A credential file that comes to hold another agent's token is refused,
/// after `unauthorized` and on a reconnect: the server never changes the
/// agent it acts as (AGENTS.md: token handling).
#[test]
fn mcp_refuses_a_credential_file_that_names_another_agent() -> Result<()> {
    let home = Home::new()?;
    home.ok(None, &["agent", "register", "alice"])?;
    home.ok(None, &["agent", "register", "carol"])?;
    let mut mcp = home.mcp(Some("alice"))?;
    assert_eq!(mcp.ok("board_whoami", json!({}))?["agent"]["name"], "alice");

    // Alice's token rotates, then her file gets carol's valid token.
    home.ok(Some("alice"), &["agent", "rotate-token"])?;
    let agents = home.path().join("agents");
    std::fs::copy(agents.join("carol.token"), agents.join("alice.token"))?;
    let refused = |result: &Value| {
        assert_eq!(result["isError"], true, "{result}");
        let error = &result["structuredContent"]["error"];
        assert_eq!(error["code"], "unauthorized", "{result}");
        assert_eq!(error["details"]["reason"], "identity_changed", "{result}");
    };
    // After `unauthorized`: the re-read token is carol's.
    refused(&mcp.call("board_whoami", json!({}))?);
    let carol = &home.ok(None, &["agent", "list"])?["items"][1];
    assert_eq!(carol["last_seen_at"], Value::Null);
    assert_eq!(carol["presence"]["state"], "inactive");
    // On a reconnect after the daemon stopped (the call starts it again).
    home.stop();
    refused(&mcp.call("board_whoami", json!({}))?);
    refused(&mcp.call("board_comment_list", json!({ "item": "web#1" }))?);
    Ok(())
}

/// `board_task_wait` reports a deleted task and follows a live task across boards.
#[test]
fn mcp_task_wait_reports_deletion_and_follows_a_move() -> Result<()> {
    let home = setup()?;
    let ops = home.ok(Some("alice"), &["board", "create", "ops", "--name", "Ops"])?;
    let destination = ops["board"]["id"].as_str().context("destination board")?;
    let (arrived, rebound) = mpsc::channel();
    relay_event_streams(
        home.path(),
        StreamAction::Observe(destination.to_owned(), arrived),
    )?;
    let mut mcp = home.mcp(Some("alice"))?;
    let task_id = |created: &Value| -> Result<String> {
        Ok(created["item"]["id"]
            .as_str()
            .context("item id")?
            .to_owned())
    };
    let subscribers = |expected: u64| -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while home.ok(None, &["daemon", "status"])?["subscribers"] != expected {
            ensure!(
                std::time::Instant::now() < deadline,
                "expected {expected} event streams"
            );
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    };
    let wait = |mcp: &mut Mcp, item: &str| -> Result<u64> {
        subscribers(0)?;
        let pending = mcp.send(
            "tools/call",
            json!({ "name": "board_task_wait",
                "arguments": { "item": item, "status": "done", "timeout_secs": 60 } }),
        )?;
        subscribers(1)?;
        Ok(pending)
    };

    let doomed = task_id(&home.ok(Some("alice"), &["-b", "web", "task", "create", "Doomed"])?)?;
    // A status the board does not have is refused without repeating it.
    let unknown_status = mcp.request(
        "tools/call",
        json!({ "name": "board_task_wait",
            "arguments": { "item": doomed, "status": "status-marker-text" } }),
    )?;
    assert_eq!(
        unknown_status["result"]["structuredContent"]["error"]["code"], "invalid_request",
        "{unknown_status}"
    );
    assert!(
        !unknown_status.to_string().contains("status-marker-text"),
        "the unknown status error repeats the status: {unknown_status}"
    );
    let pending = wait(&mut mcp, &doomed)?;
    home.ok(Some("bob"), &["task", "delete", "--yes", &doomed])?;
    let deleted = mcp.reply(pending)?;
    assert_eq!(
        deleted["result"]["structuredContent"],
        json!({ "matched": false, "reason": "item_deleted" }),
        "{deleted}"
    );

    let mover = task_id(&home.ok(Some("alice"), &["-b", "web", "task", "create", "Mover"])?)?;
    let pending = wait(&mut mcp, &mover)?;
    home.ok(
        Some("alice"),
        &["task", "move-board", &mover, "--to", "ops"],
    )?;
    rebound
        .recv_timeout(Duration::from_secs(10))
        .context("destination event stream")?;
    home.ok(Some("alice"), &["board", "delete", "--yes", "web"])?;
    home.ok(Some("alice"), &["task", "move", &mover, "done"])?;
    let matched = mcp.reply(pending)?;
    let result = &matched["result"]["structuredContent"];
    assert_eq!(result["matched"], true, "{matched}");
    assert_ne!(result["reason"], "item_deleted", "{matched}");
    assert_eq!(result["item"]["item"]["id"], mover.as_str(), "{matched}");
    assert_eq!(result["item"]["item"]["board_id"], destination);
    Ok(())
}

/// The server exits when its client stops reading stdout, although stdin
/// stays open: a reply that cannot be written ends the session.
#[test]
fn mcp_exits_when_its_stdout_closes() -> Result<()> {
    let home = setup()?;
    let mut child = home
        .command(Some("alice"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let stdout = child.stdout.take().context("stdout")?;
    // Read one reply (to `initialize`), then close the read end.
    let (first, got_first) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = first.send(line);
    });
    let frames = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "board-it", "version": "1" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "board_whoami", "arguments": {} } }),
    ];
    writeln!(stdin, "{}", frames[0])?;
    stdin.flush()?;
    let reply = got_first.recv_timeout(REPLY_TIMEOUT)?;
    ensure!(reply.contains("fleet-board"), "{reply}");
    thread::sleep(Duration::from_millis(100));
    for frame in &frames[1..] {
        writeln!(stdin, "{frame}")?;
        stdin.flush()?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let exited = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    if exited.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        exited.is_some(),
        "board mcp kept running after stdout closed"
    );
    drop(stdin);
    Ok(())
}

/// A self-rotated token is read again after `unauthorized` (ADR 0002), for
/// the identity startup resolved, also when it was the sole credential and
/// a second identity was registered later (AGENTS.md: token handling).
#[test]
fn mcp_reads_a_self_rotated_token_of_the_identity_it_started_as() -> Result<()> {
    let home = Home::new()?;
    home.ok(None, &["agent", "register", "alice"])?;
    let requests = count_daemon_requests(home.path())?;
    let mut mcp = home.mcp(None)?;
    let before = mcp.ok("board_whoami", json!({}))?;
    assert_eq!(before["agent"]["name"], "alice", "{before}");

    home.ok(None, &["agent", "register", "carol"])?;
    home.ok(Some("alice"), &["agent", "rotate-token"])?;

    let after = mcp.ok("board_whoami", json!({}))?;
    assert_eq!(after["agent"]["name"], "alice", "{after}");

    // When the file stays unchanged, the bounded re-read sends no extra request
    // with the old token and returns unauthorized with the retry hint.
    home.ok(None, &["agent", "disable", "alice", "--yes"])?;
    requests.store(0, Ordering::SeqCst);
    let denied = mcp.call("board_whoami", json!({}))?;
    assert_eq!(denied["isError"], true, "{denied}");
    let error = &denied["structuredContent"]["error"];
    assert_eq!(error["code"], "unauthorized", "{denied}");
    assert!(
        error["message"]
            .as_str()
            .unwrap_or("")
            .contains("Run the command again when the token was just changed."),
        "{denied}"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "re-read loop must not send requests with the old token"
    );
    Ok(())
}

/// A stdio task wait whose credential is rotated while it waits re-reads
/// the token and starts a new watch round, which skips the events in
/// between; when it then times out, the result says so with
/// `may_have_missed: true` (#217 review run 5, R5-D02).
#[test]
fn mcp_task_wait_timeout_after_a_credential_retry_says_so() -> Result<()> {
    let home = setup()?;
    let created = home.ok(
        Some("alice"),
        &["-b", "web", "task", "create", "Rotate while waiting"],
    )?;
    let item = created["item"]["id"]
        .as_str()
        .context("item id")?
        .to_owned();
    // Hold post-revocation stream reconnects until `rotate-token` finishes
    // saving the new token file, so the test exercises the credential retry
    // without racing the 80 ms reread window against disk fsync (ADR 0002).
    let seen = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Release(Arc::clone(&gate));
    relay_event_streams(
        home.path(),
        StreamAction::HoldAfter(2, Arc::clone(&seen), gate),
    )?;
    let mut mcp = home.mcp(Some("alice"))?;
    let pending1 = mcp.send(
        "tools/call",
        json!({ "name": "board_task_wait",
                "arguments": { "item": item, "status": "Done", "timeout_secs": 4 } }),
    )?;
    let pending2 = mcp.send(
        "tools/call",
        json!({ "name": "board_task_wait",
                "arguments": { "item": item, "status": "Done", "timeout_secs": 4 } }),
    )?;
    let following = std::time::Instant::now() + Duration::from_secs(5);
    while home.ok(None, &["daemon", "status"])?["subscribers"].as_u64() != Some(2) {
        ensure!(
            std::time::Instant::now() < following,
            "the waits do not follow the event stream"
        );
        thread::sleep(Duration::from_millis(20));
    }
    home.ok(Some("alice"), &["agent", "rotate-token"])?;
    drop(release);
    let mut pending = vec![pending1, pending2];
    while !pending.is_empty() {
        let line = mcp
            .replies
            .recv_timeout(REPLY_TIMEOUT)
            .context("no reply from board mcp")??;
        let frame: Value = serde_json::from_str(&line)?;
        if let Some(pos) = pending.iter().position(|id| frame["id"] == json!(id)) {
            pending.remove(pos);
            let result = &frame["result"];
            assert_eq!(
                result["structuredContent"]["reason"], "timeout",
                "the wait did not time out: {result}"
            );
            assert_eq!(
                result["structuredContent"]["may_have_missed"], true,
                "a timeout after a credential retry does not say so: {result}"
            );
        }
    }
    assert!(
        seen.load(Ordering::SeqCst) >= 6,
        "both waits must reconnect after revocation and re-subscribe with the rotated token"
    );
    Ok(())
}

struct Release(Arc<(Mutex<bool>, Condvar)>);

impl Drop for Release {
    fn drop(&mut self) {
        let mut open = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        *open = true;
        self.0.1.notify_all();
    }
}

enum StreamAction {
    Observe(String, mpsc::Sender<()>),
    HoldAfter(usize, Arc<AtomicUsize>, Arc<(Mutex<bool>, Condvar)>),
}

fn relay_event_streams(home: &Path, action: StreamAction) -> Result<()> {
    let info: Value = serde_json::from_slice(&std::fs::read(home.join("run/daemon.json"))?)?;
    let socket = PathBuf::from(info["socket"].as_str().context("daemon socket")?);
    let upstream = socket.with_file_name("up.sock");
    std::fs::rename(&socket, &upstream)?;
    let listener = UnixListener::bind(&socket)?;
    let action = Arc::new(Mutex::new(Some(action)));
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let (upstream, action) = (upstream.clone(), Arc::clone(&action));
            thread::spawn(move || relay_until_close(client, &upstream, &action));
        }
    });
    Ok(())
}

fn relay_until_close(
    mut client: UnixStream,
    upstream: &Path,
    action: &Mutex<Option<StreamAction>>,
) -> Result<()> {
    let Some((mut head, body)) = read_http(&mut BufReader::new(&client))? else {
        return Ok(());
    };
    let mut arrived = None;
    let mut hold = None;
    if let Some(line) = head
        .lines()
        .next()
        .filter(|line| line.starts_with("GET ") && line.contains(board_protocol::PATH_EVENTS))
    {
        let mut guard = action.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            Some(StreamAction::Observe(board, _)) if line.contains(&format!("?board={board}&")) => {
                if let Some(StreamAction::Observe(_, tx)) = guard.take() {
                    arrived = Some(tx);
                }
            }
            Some(StreamAction::HoldAfter(pass, seen, gate))
                if seen.fetch_add(1, Ordering::SeqCst) >= *pass =>
            {
                hold = Some(Arc::clone(gate));
            }
            _ => {}
        }
    }
    if let Some(gate) = hold {
        let mut open = gate.0.lock().unwrap_or_else(PoisonError::into_inner);
        while !*open {
            open = gate.1.wait(open).unwrap_or_else(PoisonError::into_inner);
        }
    }
    head.insert_str(head.len() - 2, "connection: close\r\n");
    let mut daemon = UnixStream::connect(upstream)?;
    daemon.write_all(head.as_bytes())?;
    daemon.write_all(&body)?;
    if let Some(arrived) = arrived {
        arrived.send(())?;
    }
    std::io::copy(&mut daemon, &mut client)?;
    Ok(())
}

fn count_daemon_requests(home: &Path) -> Result<Arc<AtomicUsize>> {
    let info: Value = serde_json::from_slice(&std::fs::read(home.join("run/daemon.json"))?)?;
    let socket = PathBuf::from(info["socket"].as_str().context("daemon socket")?);
    let upstream = socket.with_file_name("up-count.sock");
    std::fs::rename(&socket, &upstream)?;
    let listener = UnixListener::bind(&socket)?;
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&count);
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let (upstream, count) = (upstream.clone(), Arc::clone(&count));
            thread::spawn(move || {
                let mut client = client;
                let Ok(Some((mut head, body))) = read_http(&mut BufReader::new(&client)) else {
                    return;
                };
                count.fetch_add(1, Ordering::SeqCst);
                head.insert_str(head.len() - 2, "connection: close\r\n");
                let Ok(mut daemon) = UnixStream::connect(&upstream) else {
                    return;
                };
                if daemon.write_all(head.as_bytes()).is_ok() && daemon.write_all(&body).is_ok() {
                    let _ = std::io::copy(&mut daemon, &mut client);
                }
            });
        }
    });
    Ok(observed)
}

/// An MCP claim racing a CLI claim of the same task: exactly one owner each
/// time, and the loser is told `already_owned` (AGENTS.md: race guard).
#[test]
fn mcp_claim_races_cli_claim_with_exactly_one_owner() -> Result<()> {
    let home = setup()?;
    let mut mcp = home.mcp(Some("alice"))?;
    for round in 0..RACE_ROUNDS {
        let title = format!("race {round}");
        let created = home.ok(Some("alice"), &["-b", "web", "task", "create", &title])?;
        let item = created["item"]["id"]
            .as_str()
            .context("item id")?
            .to_owned();

        let pending = mcp.send(
            "tools/call",
            json!({ "name": "board_item_claim", "arguments": { "item": item } }),
        )?;
        let cli = home
            .command(Some("bob"))
            .args(["--json", "task", "claim", &item])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mcp_result = mcp.reply(pending)?["result"].clone();
        let cli_out = cli.wait_with_output()?;

        let mcp_won = mcp_result["isError"] != true;
        let cli_won = cli_out.status.success();
        assert!(
            mcp_won ^ cli_won,
            "round {round}: exactly one claim must win; mcp={mcp_result} cli={:?} {}",
            cli_out.status.code(),
            String::from_utf8_lossy(&cli_out.stderr)
        );
        if mcp_won {
            assert_eq!(
                cli_out.status.code(),
                Some(4),
                "the CLI loser exits 4 (conflict)"
            );
        } else {
            assert_eq!(
                mcp_result["structuredContent"]["error"]["details"]["reason"], "already_owned",
                "{mcp_result}"
            );
        }
        let shown = home.ok(Some("alice"), &["task", "show", &item])?;
        let owner = &shown["item"]["owner"]["name"];
        assert_eq!(
            owner,
            if mcp_won { "alice" } else { "bob" },
            "round {round}"
        );
    }
    Ok(())
}

/// `board mcp` whose stdout the test reads only when it asks: a page that
/// the server sends waits in the pipe and in rmcp's queue. A reader thread
/// reads one line for each ask, and each read has a deadline, so a
/// regression fails the test and never hangs it.
struct HeldMcp {
    child: Child,
    stdin: ChildStdin,
    ask: mpsc::Sender<()>,
    lines: mpsc::Receiver<std::io::Result<String>>,
}

/// The longest one frame read waits.
const FRAME_DEADLINE: Duration = Duration::from_secs(30);

impl HeldMcp {
    fn start(home: &Home, agent: &str) -> Result<Self> {
        let mut child = home
            .command(Some(agent))
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().context("stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("stdout")?);
        let (ask, asked) = mpsc::channel::<()>();
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            while asked.recv().is_ok() {
                let mut line = String::new();
                let read = match stdout.read_line(&mut line) {
                    Ok(0) => Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "board mcp closed stdout",
                    )),
                    Ok(_) => Ok(line),
                    Err(error) => Err(error),
                };
                if send.send(read).is_err() {
                    break;
                }
            }
        });
        let mut held = Self {
            child,
            stdin,
            ask,
            lines,
        };
        held.send(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "board-it", "version": "1" } } }),
        )?;
        held.until(|frame| frame["id"] == 1)?;
        held.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))?;
        Ok(held)
    }

    fn send(&mut self, frame: &Value) -> Result<()> {
        writeln!(self.stdin, "{frame}")?;
        Ok(self.stdin.flush()?)
    }

    /// One frame, within [`FRAME_DEADLINE`].
    fn next(&mut self) -> Result<Value> {
        self.ask.send(()).context("the reader thread stopped")?;
        let line = self
            .lines
            .recv_timeout(FRAME_DEADLINE)
            .context("no frame from board mcp within the deadline")??;
        Ok(serde_json::from_str(&line)?)
    }

    fn until(&mut self, done: impl Fn(&Value) -> bool) -> Result<Value> {
        loop {
            let frame = self.next()?;
            if done(&frame) {
                return Ok(frame);
            }
        }
    }
}

impl Drop for HeldMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// #174 gate, item 3: a token rotation by another process ends an open
/// stdio stream while it sends a page, through `StdioBackend::revoked`
/// (the agent's inbox stream). `terminated` (-32024) comes before the end
/// of the page. Without the watch the stream would send the whole page and
/// find the revocation only at its next read.
#[test]
fn mcp_stdio_stream_ends_on_a_revocation_while_it_sends_a_page() -> Result<()> {
    const PAGE: usize = 200;
    let home = Home::with_events()?;
    home.ok(None, &["agent", "register", "alice"])?;
    home.ok(Some("alice"), &["board", "create", "web", "--name", "Web"])?;
    let created = home.ok(Some("alice"), &["-b", "web", "task", "create", "Busy"])?;
    let item = created["item"]["id"]
        .as_str()
        .context("item id")?
        .to_owned();
    let mut writer = home.mcp(Some("alice"))?;
    let start = writer.request(
        "events/poll",
        json!({ "name": "fleet_board.board_event", "cursor": null }),
    )?;
    let cursor = start["result"]["cursor"].clone();
    ensure!(cursor.is_string(), "no cursor: {start}");
    // Large events, so the page waits for the reader.
    let body = "x".repeat(15 * 1024);
    for _ in 0..PAGE {
        writer.ok("board_comment_add", json!({ "item": item, "body": body }))?;
    }
    let mut held = HeldMcp::start(&home, "alice")?;
    held.send(
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "events/stream", "params": {
        "name": "fleet_board.board_event", "cursor": cursor, "maxEvents": PAGE } }),
    )?;
    held.until(|frame| frame["method"] == "notifications/events/active")?;
    // The page is read and its sends have begun.
    let mut events = 0;
    while events < 3 {
        if held.next()?["method"] == "notifications/events/event" {
            events += 1;
        }
    }
    home.ok(Some("alice"), &["agent", "rotate-token"])?;
    // A slow reader: the rest of the page goes out only as fast as it reads.
    let mut terminated = None;
    loop {
        thread::sleep(Duration::from_millis(100));
        let frame = held.next()?;
        match frame["method"].as_str() {
            Some("notifications/events/event") => events += 1,
            Some("notifications/events/terminated") => terminated = Some(frame),
            _ if frame["id"] == 2 => {
                ensure!(
                    terminated.is_some(),
                    "the final response came before terminated: {frame}"
                );
                break;
            }
            _ => {}
        }
    }
    let terminated = terminated.context("no terminated after the rotation")?;
    assert_eq!(
        terminated["params"]["error"]["code"], -32024,
        "{terminated}"
    );
    assert!(
        events < PAGE,
        "the stream sent the whole page ({events} events) after the revocation"
    );
    Ok(())
}

/// #174 Table S, S5: `board mcp` reads its credential's expiry once, and
/// ends an open stream with `terminated` (-32024) at that time, without
/// waiting for the expiry sweep or the next heartbeat (15 s).
#[test]
fn mcp_stdio_stream_ends_when_its_credential_expires() -> Result<()> {
    let home = Home::with_events()?;
    home.ok(None, &["agent", "register", "alice"])?;
    home.ok(Some("alice"), &["board", "create", "web", "--name", "Web"])?;
    // A short-lived credential: alice expires a few seconds from now (the
    // store's column and its JSON copy).
    let expires_at = board_core::Timestamp::now().millis() + 4_000;
    let connection =
        board_store_sqlite::test_support::Connection::open(home.path().join("board.db"))?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let changed = connection.execute(
        "UPDATE agents SET expires_at=?1, data=json_set(data,'$.expires_at',?1) WHERE name='alice'",
        [expires_at],
    )?;
    ensure!(changed == 1, "the alice row");
    let mut held = HeldMcp::start(&home, "alice")?;
    held.send(
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "events/stream", "params": {
        "name": "fleet_board.board_event", "cursor": null } }),
    )?;
    held.until(|frame| frame["method"] == "notifications/events/active")?;
    let end = held
        .until(|frame| frame["method"] == "notifications/events/terminated" || frame["id"] == 2)?;
    let late = board_core::Timestamp::now().millis() - expires_at;
    assert_eq!(
        end["method"], "notifications/events/terminated",
        "the stream ended without terminated: {end}"
    );
    assert_eq!(end["params"]["error"]["code"], -32024, "{end}");
    assert!(
        late < 5_000,
        "the stream ended {late} ms after its credential expired"
    );
    Ok(())
}

/// #174 r4, R4-D01: `board mcp`'s revocation watch follows its inbox stream
/// on ONE connection. When that connection ends without a revocation (here
/// a relay in front of the daemon cuts it), the event stream ends with a
/// retryable error. It never reconnects in the background while the
/// stream goes on sending. The relay holds the watch's `whoami` read (the
/// read that tells a revocation from a lost connection), and a task is
/// created while that read is outstanding; its event must not go out.
///
/// This is an integration smoke test of that path. It does NOT prove the
/// send guard on its own: the release has a 1.6 s fallback, and the relay
/// sees bytes reach `board mcp`'s socket, not the stream's send decision,
/// so a run can pass without the guard when the stream is slow. The
/// deterministic proof at the send decision is the `board-mcp` unit test
/// `a_watch_that_closes_in_the_poll_of_a_send_stops_that_send`.
#[test]
fn mcp_stdio_stream_ends_when_its_watch_connection_is_cut() -> Result<()> {
    let home = Home::with_events()?;
    home.ok(None, &["agent", "register", "alice"])?;
    home.ok(Some("alice"), &["board", "create", "web", "--name", "Web"])?;
    let cutter = WatchCutter::replace(home.path())?;
    let mut held = HeldMcp::start(&home, "alice")?;
    held.send(
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "events/stream", "params": {
        "name": "fleet_board.board_event", "cursor": null } }),
    )?;
    held.until(|frame| frame["method"] == "notifications/events/active")?;
    // Precondition: the watch's inbox stream runs through the relay.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while cutter.watching() == 0 {
        ensure!(
            std::time::Instant::now() < deadline,
            "precondition: no inbox stream through the relay"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let cut = std::time::Instant::now();
    cutter.hold_next_whoami();
    cutter.cut();
    // Barrier: the relay holds the watch's whoami read.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !cutter.held_whoami() {
        ensure!(
            std::time::Instant::now() < deadline,
            "precondition: the relay did not hold the watch's whoami read"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let held_at = std::time::Instant::now();
    // An event that is ready (committed) while that read is outstanding.
    let marker = "watch-cut-event-7f3c";
    cutter.watch_for(marker);
    home.ok(Some("alice"), &["-b", "web", "task", "create", marker])?;
    ensure!(
        cutter.whoami_outstanding(),
        "precondition: the watch's whoami read was not outstanding when the event was committed"
    );
    // Keep the read outstanding while the stream could send the event. A
    // stream that still runs reads the event's page, and the relay records
    // that it wrote the page to board mcp's socket (bytes on the socket,
    // not the stream's send decision). Stay under board mcp's 2 s deadline
    // for the read.
    let mut delivered_at = None;
    while held_at.elapsed() < Duration::from_millis(1600) {
        if delivered_at.is_none() && cutter.delivered() {
            delivered_at = Some(std::time::Instant::now());
        }
        if delivered_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(300)) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    ensure!(
        cutter.whoami_outstanding(),
        "precondition: the watch's whoami read ended before the release"
    );
    cutter.release_whoami();
    let end = loop {
        let frame = held.next()?;
        ensure!(
            frame["method"] != "notifications/events/event",
            "an event left after the watch connection was cut: {frame}"
        );
        ensure!(
            cut.elapsed() < Duration::from_secs(10),
            "the stream went on after its watch connection was cut: {frame}"
        );
        if frame["id"] == 2 {
            break frame;
        }
    };
    assert!(
        end.get("error").is_some(),
        "the stream ended with a normal result after its watch was cut: {end}"
    );
    assert_eq!(end["error"]["data"]["retryable"], true, "{end}");
    Ok(())
}

/// A relay on the daemon's socket path to the real daemon, moved to another
/// path. It relays bytes as they come (also a chunked SSE body), and keeps
/// each connection that carries an inbox event stream, so that
/// [`WatchCutter::cut`] can end them.
struct WatchCutter {
    watches: Arc<Mutex<Vec<UnixStream>>>,
    hold: Arc<WhoamiHold>,
}

/// The next `whoami` request that the relay holds until the test releases
/// it (at most [`WHOAMI_HOLD`]) before it relays it.
#[derive(Default)]
struct WhoamiHold {
    armed: AtomicBool,
    /// The relay holds a `whoami` request now (or held one).
    held: AtomicBool,
    /// The client closed the held request's connection (it gave up).
    abandoned: AtomicBool,
    released: AtomicBool,
    /// The `events_after` requests relayed (the stream's page reads).
    reads: AtomicUsize,
    /// The text that marks the test's event in a page.
    marker: Mutex<Option<Vec<u8>>>,
    /// The relay wrote a reply to an `events_after` request that carries
    /// the marked event to `board mcp`'s socket (bytes on the socket, not
    /// the stream's send decision).
    delivered: AtomicBool,
}

/// The longest the relay holds a `whoami` request.
const WHOAMI_HOLD: Duration = Duration::from_secs(4);

impl WatchCutter {
    fn replace(home: &Path) -> Result<Self> {
        let info: Value = serde_json::from_slice(&std::fs::read(home.join("run/daemon.json"))?)?;
        let socket = PathBuf::from(info["socket"].as_str().context("daemon socket")?);
        let upstream = socket.with_file_name("watch-up.sock");
        std::fs::rename(&socket, &upstream)?;
        let listener = UnixListener::bind(&socket)?;
        let watches = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::new(WhoamiHold::default());
        let (shared, held) = (Arc::clone(&watches), Arc::clone(&hold));
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (upstream, shared, held) =
                    (upstream.clone(), Arc::clone(&shared), Arc::clone(&held));
                thread::spawn(move || relay_bytes(client, &upstream, &shared, &held));
            }
        });
        Ok(Self { watches, hold })
    }

    /// The next `whoami` request waits [`WHOAMI_HOLD`] in the relay.
    fn hold_next_whoami(&self) {
        self.hold.armed.store(true, Ordering::SeqCst);
    }

    /// Whether the relay held a `whoami` request.
    fn held_whoami(&self) -> bool {
        self.hold.held.load(Ordering::SeqCst)
    }

    /// The held `whoami` request is still outstanding: not released, and
    /// its client did not give up on it.
    fn whoami_outstanding(&self) -> bool {
        self.held_whoami()
            && !self.hold.released.load(Ordering::SeqCst)
            && !self.hold.abandoned.load(Ordering::SeqCst)
    }

    /// Watches the `events_after` replies for `marker`.
    fn watch_for(&self, marker: &str) {
        *self
            .hold
            .marker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(marker.as_bytes().to_vec());
    }

    /// Whether the relay wrote a page with the marked event to `board mcp`.
    fn delivered(&self) -> bool {
        self.hold.delivered.load(Ordering::SeqCst)
    }

    /// Lets the held `whoami` request go on to the daemon.
    fn release_whoami(&self) {
        self.hold.released.store(true, Ordering::SeqCst);
    }

    /// The inbox event streams that run through the relay now.
    fn watching(&self) -> usize {
        self.watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Ends every inbox event stream, as a lost connection does.
    fn cut(&self) {
        for stream in self
            .watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Relays one client connection to the daemon, byte for byte.
fn relay_bytes(
    client: UnixStream,
    upstream: &Path,
    watches: &Mutex<Vec<UnixStream>>,
    hold: &Arc<WhoamiHold>,
) -> Result<()> {
    use std::io::Read as _;
    let daemon = UnixStream::connect(upstream)?;
    let (mut from_daemon, mut to_client) = (daemon.try_clone()?, client.try_clone()?);
    // This connection carries page reads (`events_after`).
    let page_reads = Arc::new(AtomicBool::new(false));
    let (replies, reads_here) = (Arc::clone(hold), Arc::clone(&page_reads));
    thread::spawn(move || {
        let mut buffer = [0_u8; 16384];
        loop {
            let read = match from_daemon.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            let chunk = &buffer[..read];
            if to_client.write_all(chunk).is_err() {
                break;
            }
            let marked = replies
                .marker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|marker| chunk.windows(marker.len()).any(|window| window == marker));
            if marked && reads_here.load(Ordering::SeqCst) {
                replies.delivered.store(true, Ordering::SeqCst);
            }
        }
        let _ = to_client.shutdown(std::net::Shutdown::Both);
    });
    let (mut from_client, mut to_daemon) = (client, daemon);
    let mut buffer = [0_u8; 8192];
    let mut kept = false;
    let mut extra = Vec::new();
    loop {
        let read = from_client.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        if !kept
            && chunk
                .windows(board_protocol::PATH_INBOX_EVENTS.len())
                .any(|window| window == board_protocol::PATH_INBOX_EVENTS.as_bytes())
        {
            kept = true;
            watches
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(from_client.try_clone()?);
        }
        if chunk
            .windows(14)
            .any(|window| window == b"\"events_after\"")
        {
            hold.reads.fetch_add(1, Ordering::SeqCst);
            page_reads.store(true, Ordering::SeqCst);
        }
        if chunk.windows(8).any(|window| window == b"\"whoami\"")
            && hold.armed.swap(false, Ordering::SeqCst)
        {
            hold.held.store(true, Ordering::SeqCst);
            // Hold until released; notice a client that gives up (it closes
            // the connection: a read of 0 bytes). Bytes that come meanwhile
            // are kept and relayed after the held request.
            from_client.set_nonblocking(true)?;
            let until = std::time::Instant::now() + WHOAMI_HOLD;
            while !hold.released.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                let mut probe = [0_u8; 1024];
                match from_client.read(&mut probe) {
                    Ok(0) => hold.abandoned.store(true, Ordering::SeqCst),
                    Ok(read) => extra.extend_from_slice(&probe[..read]),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => hold.abandoned.store(true, Ordering::SeqCst),
                }
                thread::sleep(Duration::from_millis(5));
            }
            from_client.set_nonblocking(false)?;
        }
        to_daemon.write_all(chunk)?;
        to_daemon.write_all(&std::mem::take(&mut extra))?;
    }
    let _ = to_daemon.shutdown(std::net::Shutdown::Write);
    Ok(())
}

/// Whether `tools/list` offers `if_version` on `board_comment_add`.
fn lists_if_version(mcp: &mut Mcp) -> Result<bool> {
    let tools = mcp.request("tools/list", json!({}))?;
    let tool = tools["result"]["tools"]
        .as_array()
        .context("tools")?
        .iter()
        .find(|tool| tool["name"] == "board_comment_add")
        .context("board_comment_add is listed")?;
    Ok(tool["inputSchema"]["properties"]
        .get("if_version")
        .is_some())
}

/// Loses the reply of a read once: the server reconnects, so the connection
/// it holds is the one of the daemon behind the proxy now.
fn reconnect(mcp: &mut Mcp, older: &OlderDaemon) -> Result<()> {
    older.cut_reply("get_item", Cut::Close);
    mcp.ok("board_item_get", json!({ "item": "web#1" }))?;
    Ok(())
}

/// `tools/list` follows the connection that a reconnect installed, and never
/// offers more than the startup gates allow. After a downgrade the list drops
/// `if_version` and a call that sends it is still refused; after an upgrade
/// the list does not offer it, because the startup gate would refuse the
/// call; between reconnects the list does not change, and a list request
/// sends nothing to the daemon.
#[test]
fn mcp_tools_list_follows_the_connection_after_a_reconnect() -> Result<()> {
    // Downgrade: started on the current daemon, then an older one replaces it.
    let home = setup()?;
    home.ok(Some("alice"), &["-b", "web", "task", "create", "Listed"])?;
    let mut mcp = home.mcp(Some("alice"))?;
    assert!(lists_if_version(&mut mcp)?, "the current daemon offers it");
    let older = OlderDaemon::replace(home.path())?;
    // No reconnect yet: the list is the one of the connection that is held.
    assert!(lists_if_version(&mut mcp)?);
    // A reconnect that fails installs nothing: the list stays as it was.
    older.deny(false)?;
    let refused = mcp.request(
        "tools/call",
        json!({ "name": "board_item_get", "arguments": { "item": "web#1" } }),
    )?;
    assert!(
        refused["error"].is_object() || refused["result"]["isError"] == true,
        "the read failed: {refused}"
    );
    assert!(
        lists_if_version(&mut mcp)?,
        "a failed reconnect leaves the list as it was"
    );
    older.allow()?;
    // The server holds a failed connection and the daemon is reachable again:
    // a list request still does not reconnect.
    let requests = older.requests().len();
    assert!(lists_if_version(&mut mcp)?);
    assert_eq!(
        older.requests().len(),
        requests,
        "a list request must not reconnect"
    );
    reconnect(&mut mcp, &older)?;
    assert!(
        !lists_if_version(&mut mcp)?,
        "the older daemon's connection does not offer it"
    );
    // Between reconnects the list is the same, and asking sends nothing.
    let requests = older.requests().len();
    assert!(!lists_if_version(&mut mcp)?);
    assert_eq!(
        older.requests().len(),
        requests,
        "a list request reaches no daemon"
    );
    let guarded = mcp.request(
        "tools/call",
        json!({
            "name": "board_comment_add",
            "arguments": { "item": "web#1", "body": "Guarded reply", "if_version": 1 }
        }),
    )?;
    assert_eq!(guarded["error"]["code"], -32602, "{guarded}");
    assert!(
        guarded["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("comment.if_version")),
        "{guarded}"
    );
    assert!(
        !older
            .requests()
            .iter()
            .any(|request| request.contains("add_comment")),
        "the older daemon got the guarded comment"
    );

    // Upgrade: started on the older daemon, then the current one comes back.
    let home = setup()?;
    home.ok(Some("alice"), &["-b", "web", "task", "create", "Listed"])?;
    let older = OlderDaemon::replace(home.path())?;
    let mut mcp = home.mcp(Some("alice"))?;
    assert!(!lists_if_version(&mut mcp)?, "started on the older daemon");
    older.pass_next(usize::MAX);
    reconnect(&mut mcp, &older)?;
    assert!(
        !lists_if_version(&mut mcp)?,
        "the startup gate would refuse the call, so the list does not offer it"
    );
    let guarded = mcp.request(
        "tools/call",
        json!({
            "name": "board_comment_add",
            "arguments": { "item": "web#1", "body": "Guarded reply", "if_version": 1 }
        }),
    )?;
    assert_eq!(guarded["error"]["code"], -32602, "{guarded}");
    Ok(())
}

#[test]
fn project_appearance_cli_checks_the_daemon_that_runs_the_write() -> Result<()> {
    let home = setup()?;
    home.ok(
        Some("alice"),
        &["-b", "web", "project", "create", "Release"],
    )?;
    let older = OlderDaemon::replace(home.path())?;
    for (method, args) in [
        (
            "create_item",
            &[
                "-b", "web", "project", "create", "Design", "--icon", "folder",
            ][..],
        ),
        (
            "update_item",
            &["project", "update", "web#1", "--clear-color"],
        ),
    ] {
        older.pass_next(1);
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = home.run(Some("alice"), &full)?;
        assert!(
            !older
                .requests()
                .iter()
                .any(|request| request.contains(method))
        );
        assert_eq!(out.status.code(), Some(1));
        let error: Value = serde_json::from_slice(&out.stderr)?;
        assert_eq!(error["error"]["code"], "unsupported");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("project.appearance"))
        );
    }
    Ok(())
}

#[test]
fn project_appearance_mcp_checks_the_daemon_that_runs_the_write() -> Result<()> {
    let home = setup()?;
    home.ok(
        Some("alice"),
        &["-b", "web", "project", "create", "Release"],
    )?;
    let mut mcp = home.mcp_env(Some("alice"), &[], &[])?;
    let older = OlderDaemon::replace(home.path())?;
    for (tool, method, arguments) in [
        (
            "board_item_create",
            "create_item",
            json!({"board":"web","kind":"project","title":"Design","color":"#abc"}),
        ),
        (
            "board_item_update",
            "update_item",
            json!({"item":"web#1","icon":null}),
        ),
    ] {
        let reply = mcp.request("tools/call", json!({"name":tool,"arguments":arguments}))?;
        assert!(
            !older
                .requests()
                .iter()
                .any(|request| request.contains(method))
        );
        assert_eq!(reply["error"]["code"], -32602);
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("project.appearance"))
        );
    }
    Ok(())
}

#[test]
fn board_appearance_cli_checks_the_daemon_that_runs_the_write() -> Result<()> {
    let home = setup()?;
    let older = OlderDaemon::replace(home.path())?;
    for (method, args) in [
        (
            "create_board",
            &["board", "create", "design", "--icon", "folder"][..],
        ),
        (
            "update_board",
            &[
                "board", "update", "web", "--color", "none", "--name", "Changed",
            ],
        ),
    ] {
        older.pass_next(1);
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = home.run(Some("alice"), &full)?;
        assert!(
            !older
                .requests()
                .iter()
                .any(|request| request.contains(method)),
            "the older daemon received {method}"
        );
        assert_eq!(out.status.code(), Some(1));
        let error: Value = serde_json::from_slice(&out.stderr)?;
        assert_eq!(error["error"]["code"], "unsupported");
    }
    Ok(())
}

#[test]
fn board_appearance_mcp_checks_the_daemon_that_runs_the_write() -> Result<()> {
    let home = setup()?;
    let mut mcp = home.mcp_env(Some("alice"), &[], &["--toolsets", "core,board_admin"])?;
    let older = OlderDaemon::replace(home.path())?;
    for (tool, method, arguments) in [
        (
            "board_create",
            "create_board",
            json!({"slug":"design","color":"#abc"}),
        ),
        (
            "board_update",
            "update_board",
            json!({"board":"web","icon":null,"name":"Changed"}),
        ),
    ] {
        let reply = mcp.request("tools/call", json!({"name":tool,"arguments":arguments}))?;
        assert!(
            !older
                .requests()
                .iter()
                .any(|request| request.contains(method)),
            "the older daemon received {method}"
        );
        assert_eq!(reply["error"]["code"], -32602);
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("board.appearance"))
        );
    }
    Ok(())
}

/// An older daemon that replaces the
/// running one while `board mcp` is idle gets no urgent send. The server
/// checks `delivery.urgency` on the connection that carries the send, not
/// in the manifest it read at startup, so the send is `unsupported` and no
/// message is stored. Other requests get no extra hello.
#[test]
fn mcp_urgent_send_checks_the_daemon_that_runs_it() -> Result<()> {
    let home = setup()?;
    home.ok(
        None,
        &["settings", "set", "delivery.urgent-senders", "alice"],
    )?;
    // A deadline under the proxy's stall, for the stalled reconnect below.
    let mut mcp = home.mcp_env(
        Some("alice"),
        &[("BOARD_REQUEST_TIMEOUT", "2s")],
        &["--toolsets", "core,agents"],
    )?;
    let older = OlderDaemon::replace(home.path())?;

    // `unsupported` reaches the client as JSON-RPC `invalid_params`.
    let urgent = mcp.request(
        "tools/call",
        json!({
            "name": "board_inbox_send",
            "arguments": { "recipients": ["bob"], "body": "gate failed", "urgent": true }
        }),
    )?;
    assert_eq!(urgent["error"]["code"], -32602, "{urgent}");
    assert!(
        urgent["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("delivery.urgency")),
        "{urgent}"
    );
    let requests = older.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.contains("send_message")),
        "the older daemon got the urgent send: {requests:?}"
    );
    // The same check for `delivery_prefs` (feature `delivery.lanes`) on
    // board_agent_update: `unsupported`, and nothing changes.
    let update = mcp.request(
        "tools/call",
        json!({
            "name": "board_agent_update",
            "arguments": { "display_name": "Older", "delivery_prefs": { "digest_secs": 60 } }
        }),
    )?;
    assert_eq!(update["error"]["code"], -32602, "{update}");
    assert!(
        update["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("delivery.lanes")),
        "{update}"
    );
    let requests = older.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.contains("update_agent")),
        "the older daemon got the update: {requests:?}"
    );

    // A guarded comment (`if_version`) checks `comment.if_version` on the
    // connection that carries it in the same way: the older daemon would
    // ignore the field and add the comment unguarded.
    home.ok(Some("alice"), &["-b", "web", "task", "create", "Guarded"])?;
    let guarded = mcp.request(
        "tools/call",
        json!({
            "name": "board_comment_add",
            "arguments": { "item": "web#1", "body": "Guarded reply", "if_version": 1 }
        }),
    )?;
    assert_eq!(guarded["error"]["code"], -32602, "{guarded}");
    assert!(
        guarded["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("comment.if_version")),
        "{guarded}"
    );
    let requests = older.requests();
    assert!(
        !requests
            .iter()
            .any(|request| request.contains("add_comment")),
        "the older daemon got the guarded comment: {requests:?}"
    );

    // A guarded clear (`wait`) checks `wait.identity` on the connection that
    // carries it: the older daemon would ignore `wait` and clear any wait.
    older.pass_next(usize::MAX);
    home.ok(
        Some("alice"),
        &["-b", "web", "task", "create", "Guarded wait"],
    )?;
    home.ok(Some("alice"), &["task", "ask", "web#2", "bob", "ready?"])?;
    let shown = home.ok(Some("alice"), &["task", "show", "web#2"])?;
    let text = shown.to_string();
    let wait_id = text
        .split("\"wait_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .context("a wait_id on the plain wait")?
        .to_owned();
    older.pass_next(0);
    let replace = mcp.request(
        "tools/call",
        json!({"name":"board_item_set_waiting", "arguments":{
            "item":"web#2", "agent":"bob", "question":"Ready?", "replace":true}}),
    )?;
    assert_eq!(replace["error"]["code"], -32602, "{replace}");
    let message = replace["error"]["message"].to_string();
    assert!(message.contains("wait.guard") && message.contains("board daemon status"));
    let guarded_clear = mcp.request(
        "tools/call",
        json!({
            "name": "board_item_clear_waiting",
            "arguments": { "item": "web#2", "wait": wait_id }
        }),
    )?;
    assert_eq!(guarded_clear["error"]["code"], -32602, "{guarded_clear}");
    assert!(
        guarded_clear["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("wait.identity")),
        "{guarded_clear}"
    );
    let requests = older.requests();
    assert!(
        !requests.iter().any(
            |request| request.contains("clear_waiting") || request.contains("\"replace\":true")
        ),
        "the older daemon got the guarded clear: {requests:?}"
    );

    let hellos = older.hellos();
    assert!(hellos > 0, "the check read the older daemon's welcome");
    for plain in [json!({}), json!({ "urgent": false })] {
        let mut arguments = json!({ "recipients": ["bob"], "body": "fyi" });
        arguments
            .as_object_mut()
            .context("arguments")?
            .extend(plain.as_object().context("plain")?.clone());
        mcp.ok("board_inbox_send", arguments)?;
    }
    assert_eq!(older.hellos(), hellos, "a plain send reads no welcome");
    let inbox = home.ok(Some("bob"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(2), "{inbox}");

    // Review R4-D01: a connection lost during the welcome sent nothing, so
    // the server reconnects and sends the urgent message once, and never
    // reports an unknown outcome.
    older.pass_next(usize::MAX);
    let named = json!({"item":"web#2", "wait":wait_id, "force":true});
    mcp.ok("board_item_clear_waiting", named)?;
    assert!(older.requests().iter().any(|request| {
        request.contains("clear_waiting") && request.contains("\"force\":true")
    }));
    older.cut_hello(0, Cut::Close);
    mcp.ok(
        "board_inbox_send",
        json!({ "recipients": ["bob"], "body": "gate failed", "urgent": true }),
    )?;
    assert_eq!(sends(&older), 3, "{:?}", older.requests());
    let inbox = home.ok(Some("bob"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(3), "{inbox}");

    // The gate: the response is lost after the daemon
    // stored the message. A keyed send retries with the same key and gets
    // the replay, so bob has one message from it.
    older.cut_reply("send_message", Cut::Close);
    mcp.ok(
        "board_inbox_send",
        json!({
            "recipients": ["bob"], "body": "keyed", "urgent": true,
            "idempotency_key": "gate-lost-keyed"
        }),
    )?;
    let keyed = older
        .requests()
        .iter()
        .filter(|request| request.contains("send_message"))
        .skip(3)
        .map(|request| request.contains("gate-lost-keyed"))
        .collect::<Vec<_>>();
    assert_eq!(keyed, [true, true], "{:?}", older.requests());
    let inbox = home.ok(Some("bob"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(4), "{inbox}");

    // An unkeyed send is not sent again: the outcome is unknown.
    older.cut_reply("send_message", Cut::Close);
    let lost = mcp.call(
        "board_inbox_send",
        json!({ "recipients": ["bob"], "body": "unkeyed", "urgent": true }),
    )?;
    assert_eq!(lost["isError"], true, "{lost}");
    let error = &lost["structuredContent"]["error"];
    assert_eq!(error["code"], "unavailable", "{lost}");
    assert_eq!(error["details"]["outcome"], "unknown", "{lost}");
    assert_eq!(error["retryable"], false, "{lost}");
    assert_eq!(sends(&older), 6, "{:?}", older.requests());
    let inbox = home.ok(Some("bob"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(5), "{inbox}");

    // That lost connection makes the server reconnect first. A reconnect
    // whose welcome stalls past the deadline sent nothing: retryable
    // `unavailable`, never an unknown outcome.
    older.cut_hello(0, Cut::Stall);
    let stalled = mcp.call(
        "board_inbox_send",
        json!({ "recipients": ["bob"], "body": "stalled", "urgent": true }),
    )?;
    assert_eq!(stalled["isError"], true, "{stalled}");
    let error = &stalled["structuredContent"]["error"];
    assert_eq!(error["code"], "unavailable", "{stalled}");
    assert_eq!(error["retryable"], true, "{stalled}");
    assert!(error["details"]["outcome"].is_null(), "{stalled}");
    assert_eq!(sends(&older), 6, "{:?}", older.requests());

    // New recipients: the daemon admits 10 sends a minute to one recipient.
    home.ok(None, &["agent", "register", "carol"])?;
    home.ok(None, &["agent", "register", "dave"])?;

    // Gate re-check item 1: a connect that the socket refuses (permission
    // denied) sent nothing, for an ordinary and an urgent send. The server
    // reconnects (that starts a daemon, which finds this one) and sends once.
    mcp.ok("board_whoami", json!({}))?;
    for urgent in [false, true] {
        older.deny(false)?;
        let pending = mcp.send(
            "tools/call",
            json!({ "name": "board_inbox_send", "arguments": {
                "recipients": ["carol"], "body": "denied", "urgent": urgent } }),
        )?;
        thread::sleep(Duration::from_millis(1500));
        older.allow()?;
        let sent = mcp.reply(pending)?;
        assert_ne!(sent["result"]["isError"], true, "urgent {urgent}: {sent}");
    }
    assert_eq!(sends(&older), 8, "{:?}", older.requests());

    // Gate re-check item 3: a stalled reply to a keyed send is retried with
    // the same key and replayed, for an ordinary and an urgent send.
    for (urgent, key) in [(false, "gate-stall-plain"), (true, "gate-stall-urgent")] {
        older.cut_reply("send_message", Cut::Stall);
        mcp.ok(
            "board_inbox_send",
            json!({
                "recipients": ["carol"], "body": "stalled keyed", "urgent": urgent,
                "idempotency_key": key
            }),
        )?;
        assert_eq!(keyed_sends(&older, key), 2, "{:?}", older.requests());
    }
    // An unkeyed ordinary send is not sent again after its request went
    // out: a lost and a stalled reply are an unknown outcome.
    for cut in [Cut::Close, Cut::Stall] {
        older.cut_reply("send_message", cut);
        let lost = mcp.call(
            "board_inbox_send",
            json!({ "recipients": ["carol"], "body": "plain unkeyed" }),
        )?;
        assert_eq!(lost["isError"], true, "{lost}");
        let error = &lost["structuredContent"]["error"];
        assert_eq!(error["code"], "unavailable", "{lost}");
        assert_eq!(error["details"]["outcome"], "unknown", "{lost}");
        assert_eq!(error["retryable"], false, "{lost}");
    }
    assert_eq!(sends(&older), 14, "{:?}", older.requests());
    let inbox = home.ok(
        Some("carol"),
        &["inbox", "list", "--all", "--from", "alice"],
    )?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(6), "{inbox}");

    // Gate re-check item 2: a keyed send loses its reply, then the retry
    // fails before it goes out: the reconnect's welcome or `whoami` stalls,
    // or the urgent retry's own welcome does. The first send may have
    // applied, so the outcome stays unknown (a retry with the key is safe).
    // Re-check 3, item 2: so does a 401 to the reconnect's or the urgent
    // retry's welcome, and a retry's welcome without `delivery.urgency`.
    for (key, urgent, fails) in [
        ("gate-lost-hello", false, RetryFails::Hello(0, Cut::Stall)),
        // An urgent send reads its own welcome first.
        (
            "gate-lost-hello-urgent",
            true,
            RetryFails::Hello(1, Cut::Stall),
        ),
        ("gate-lost-identity-check", false, RetryFails::Whoami),
        // The send's welcome, the reconnect's, then the retry's.
        (
            "gate-lost-retry-urgent",
            true,
            RetryFails::Hello(2, Cut::Stall),
        ),
        (
            "gate-lost-reconnect-401",
            true,
            RetryFails::Hello(1, Cut::Refuse(401, "unauthorized", false)),
        ),
        (
            "gate-lost-retry-401",
            true,
            RetryFails::Hello(2, Cut::Refuse(401, "unauthorized", false)),
        ),
        ("gate-lost-retry-feature", true, RetryFails::Feature),
    ] {
        // Reconnect first, so the hellos to skip are the send's own.
        mcp.ok("board_whoami", json!({}))?;
        older.cut_reply("send_message", Cut::Close);
        match fails {
            RetryFails::Hello(skip, cut) => older.cut_hello(skip, cut),
            RetryFails::Whoami => older.cut_reply("whoami", Cut::Stall),
            // The send's welcome and the reconnect's keep the feature.
            RetryFails::Feature => older.pass_next(2),
        }
        let lost = mcp.call(
            "board_inbox_send",
            json!({
                "recipients": ["dave"], "body": "keyed lost", "urgent": urgent,
                "idempotency_key": key
            }),
        )?;
        assert_eq!(lost["isError"], true, "{key}: {lost}");
        let error = &lost["structuredContent"]["error"];
        assert_eq!(error["code"], "unavailable", "{key}: {lost}");
        assert_eq!(error["details"]["outcome"], "unknown", "{key}: {lost}");
        assert_eq!(error["details"]["method"], "send_message", "{key}: {lost}");
        assert_eq!(error["retryable"], true, "{key}: {lost}");
        assert_eq!(keyed_sends(&older, key), 1, "{key}: {:?}", older.requests());
        older.pass_next(usize::MAX);
    }
    let inbox = home.ok(Some("dave"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(7), "{inbox}");

    // Gate re-check 4: a keyed send loses its reply, and the retry's own
    // request gets an error reply. An error code does not tell whether the
    // daemon refused the retry before it ran or after a replay (a 401 after
    // a replayed change, a 409 for a reused key or a failed precondition):
    // every error keeps the outcome unknown, with its own `retryable` class.
    // Only a success or a replay of the same key resolves the outcome.
    home.ok(None, &["agent", "register", "erin"])?;
    let mut wrong = Vec::new();
    for (key, urgent, status, code, retryable) in [
        ("gate-refused-401", true, 401, "unauthorized", false),
        ("gate-refused-403", false, 403, "forbidden", false),
        ("gate-refused-400", false, 400, "invalid_request", false),
        ("gate-refused-409", false, 409, "conflict", false),
        ("gate-refused-429", false, 429, "rate_limited", true),
    ] {
        mcp.ok("board_whoami", json!({}))?;
        older.cut_reply("send_message", Cut::Close);
        older.cut_reply("send_message", Cut::Refuse(status, code, retryable));
        let lost = mcp.call(
            "board_inbox_send",
            json!({
                "recipients": ["erin"], "body": "keyed refused", "urgent": urgent,
                "idempotency_key": key
            }),
        )?;
        let error = &lost["structuredContent"]["error"];
        let seen = (
            &lost["isError"],
            &error["code"],
            &error["retryable"],
            &error["details"]["outcome"],
            &error["details"]["method"],
            keyed_sends(&older, key),
        );
        let want = (
            &json!(true),
            &json!(code),
            &json!(retryable),
            &json!("unknown"),
            &json!("send_message"),
            2,
        );
        if seen != want {
            wrong.push(format!("{key}: {lost}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // A success resolves it: the retry of a send that never reached the
    // daemon sends it, and the retry of one it stored is replayed.
    for (key, cut) in [
        ("gate-sent-on-retry", Cut::Discard),
        ("gate-replayed", Cut::Close),
    ] {
        mcp.ok("board_whoami", json!({}))?;
        older.cut_reply("send_message", cut);
        let sent = mcp.ok(
            "board_inbox_send",
            json!({ "recipients": ["erin"], "body": "keyed sent", "idempotency_key": key }),
        )?;
        assert!(sent["thread"].is_string(), "{key}: {sent}");
        assert_eq!(keyed_sends(&older, key), 2, "{key}: {:?}", older.requests());
    }
    let inbox = home.ok(Some("erin"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(7), "{inbox}");
    Ok(())
}

/// The relayed `send_message` requests that carry `key`.
fn keyed_sends(older: &OlderDaemon, key: &str) -> usize {
    older
        .requests()
        .iter()
        .filter(|request| request.contains("send_message") && request.contains(key))
        .count()
}

/// The `send_message` requests that the proxy relayed.
fn sends(older: &OlderDaemon) -> usize {
    older
        .requests()
        .iter()
        .filter(|request| request.contains("send_message"))
        .count()
}

#[test]
fn cli_unconfirmed_replies_report_retry_by_key_and_method() -> Result<()> {
    check_cli_unconfirmed_requests(Cut::Close, "unavailable")
}

#[test]
fn cli_unconfirmed_timeouts_report_retry_by_key_and_method() -> Result<()> {
    check_cli_unconfirmed_requests(Cut::Stall, "timeout")
}

fn check_cli_unconfirmed_requests(cut: Cut, code: &str) -> Result<()> {
    let home = setup()?;
    let proxy = OlderDaemon::replace(home.path())?;
    for (method, args, key, retryable) in [
        ("list_inbox", &["inbox", "list"][..], None, true),
        (
            "send_message",
            &["inbox", "send", "bob", "test"][..],
            Some(code),
            true,
        ),
        (
            "send_message",
            &["inbox", "send", "bob", "test"][..],
            None,
            false,
        ),
    ] {
        let sends_before = sends(&proxy);
        proxy.cut_reply(method, cut);
        let mut command = home.command(Some("alice"));
        if let Some(key) = key {
            command.args(["--idempotency-key", key]);
        }
        let out = command
            .env("BOARD_REQUEST_TIMEOUT", "1s")
            .arg("--json")
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        assert_eq!(out.status.code(), Some(9), "{method}");
        let reply: Value = serde_json::from_slice(&out.stderr)?;
        let error = &reply["error"];
        assert_eq!(error["code"], code);
        assert_eq!(error["details"]["outcome"], "unknown");
        assert_eq!(error["details"]["method"], method);
        assert_eq!(error["retryable"], retryable, "{method}: {code}");
        assert_eq!(
            sends(&proxy) - sends_before,
            usize::from(method == "send_message")
        );
    }
    Ok(())
}

#[test]
fn cli_unconfirmed_wiki_writes_report_retry_by_key() -> Result<()> {
    let home = setup()?;
    let input = home.path().join("note.md");
    let marker = "wiki test content";
    std::fs::write(&input, marker)?;
    let proxy = OlderDaemon::replace(home.path())?;
    for (cut, code, page, key) in [
        (Cut::Close, "unavailable", "A.md", Some("wiki-a")),
        (Cut::Stall, "timeout", "B.md", Some("wiki-b")),
        (Cut::Close, "unavailable", "C.md", None),
        (Cut::Stall, "timeout", "D.md", None),
    ] {
        proxy.cut_reply(marker, cut);
        let mut command = home.command(Some("alice"));
        if let Some(key) = key {
            command.args(["--idempotency-key", key]);
        }
        let out = command
            .env("BOARD_REQUEST_TIMEOUT", "1s")
            .args(["--json", "-b", "web", "wiki", "create", page, "--file"])
            .arg(&input)
            .stdin(Stdio::null())
            .output()?;
        assert_eq!(out.status.code(), Some(9), "wiki.create");
        let reply: Value = serde_json::from_slice(&out.stderr)?;
        let error = &reply["error"];
        assert_eq!(error["code"], code);
        assert_eq!(error["details"]["outcome"], "unknown");
        assert_eq!(error["details"]["method"], "wiki.create");
        assert_eq!(error["retryable"], key.is_some(), "wiki.create: {code}");
    }
    Ok(())
}

/// The same check on the CLI (review R3-D01): `inbox send --urgent` and
/// `settings set delivery.urgent-senders` read `delivery.urgency`, and
/// `agent update` with delivery preferences reads `delivery.lanes`
/// (self-service, local administrator and the profile update before a
/// fleet repoint), in the welcome of the connection that sends
/// them. The daemon is replaced by an older one after each command's
/// connect: the command exits 1 with `unsupported`, and nothing changes.
/// Plain commands read one welcome only.
#[test]
fn cli_urgent_requests_check_the_daemon_that_runs_them() -> Result<()> {
    let home = setup()?;
    home.ok(
        None,
        &["settings", "set", "delivery.urgent-senders", "alice"],
    )?;
    home.ok(
        None,
        &[
            "agent",
            "register",
            "carol",
            "--deliver",
            "fleet:ses_original",
            "--yes",
        ],
    )?;
    let older = OlderDaemon::replace(home.path())?;
    let refused = |agent: Option<&str>, args: &[&str], feature: &str| -> Result<()> {
        older.pass_next(1);
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = home.run(agent, &full)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        let error: Value = serde_json::from_str(stderr.trim())?;
        assert_eq!(error["error"]["code"], "unsupported", "{stderr}");
        assert!(stderr.contains(feature), "{stderr}");
        Ok(())
    };

    refused(
        Some("alice"),
        &["inbox", "send", "bob", "gate failed", "--urgent"],
        "delivery.urgency",
    )?;
    refused(
        None,
        &["settings", "set", "delivery.urgent-senders", "alice,bob"],
        "delivery.urgency",
    )?;
    refused(
        Some("alice"),
        &["agent", "update", "--digest", "1h"],
        "delivery.lanes",
    )?;
    refused(
        None,
        &["agent", "update", "alice", "--digest", "1h"],
        "delivery.lanes",
    )?;
    refused(
        Some("carol"),
        &[
            "agent",
            "update",
            "--deliver",
            "fleet:ses_repointed",
            "--digest",
            "1h",
        ],
        "delivery.lanes",
    )?;
    // A guarded comment (`comment add --if-version`) reads
    // `comment.if_version` in the welcome of the connection that sends it,
    // with and without an attachment: an older daemon would ignore the
    // field and add the comment unguarded.
    home.ok(Some("alice"), &["-b", "web", "task", "create", "Guarded"])?;
    let note = home.path().join("guarded-note.txt");
    std::fs::write(&note, "note")?;
    let note = note.to_str().context("note path")?;
    refused(
        Some("alice"),
        &["comment", "add", "web#1", "Guarded", "--if-version", "1"],
        "comment.if_version",
    )?;
    refused(
        Some("alice"),
        &[
            "comment",
            "add",
            "web#1",
            "Guarded",
            "--if-version",
            "1",
            "--attach",
            note,
        ],
        "comment.if_version",
    )?;
    // A guarded clear (`task ask --clear --wait`) reads `wait.identity` the
    // same way: an older daemon would ignore `wait` and clear any wait.
    older.pass_next(usize::MAX);
    home.ok(
        Some("alice"),
        &["-b", "web", "task", "create", "Guarded wait"],
    )?;
    home.ok(Some("alice"), &["task", "ask", "web#2", "bob", "ready?"])?;
    let shown = home.ok(Some("alice"), &["task", "show", "web#2"])?;
    let text = shown.to_string();
    let wait_id = text
        .split("\"wait_id\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .context("a wait_id on the plain wait")?
        .to_owned();
    refused(
        Some("alice"),
        &["task", "ask", "web#2", "bob", "ready?", "--replace"],
        "wait.guard",
    )?;
    refused(
        Some("alice"),
        &["task", "ask", "web#2", "--clear", "--wait", &wait_id],
        "wait.identity",
    )?;
    let requests = older.requests();
    assert!(
        !requests.iter().any(|request| {
            request.contains("send_message")
                || request.contains("set_settings")
                || request.contains("add_comment")
                || request.contains("clear_waiting")
                || request.contains("\"replace\":true")
                || request.contains("update_agent")
                || request.contains("repoint_fleet_channel")
        }),
        "the older daemon got a request: {requests:?}"
    );

    older.pass_next(usize::MAX);
    let settings = home.ok(None, &["settings", "show"])?;
    assert_eq!(
        settings["settings"]["delivery"]["urgent_senders"],
        json!(["alice"]),
        "{settings}"
    );
    for agent in ["alice", "carol"] {
        let shown = home.ok(None, &["agent", "show", agent])?;
        assert!(shown["agent"]["delivery_prefs"].is_null(), "{shown}");
    }
    let hellos = older.hellos();
    home.ok(Some("alice"), &["inbox", "send", "bob", "fyi"])?;
    home.ok(None, &["settings", "set", "inbox.notify-self", "true"])?;
    assert_eq!(
        older.hellos(),
        hellos + 2,
        "a plain command reads one welcome"
    );
    let inbox = home.ok(Some("bob"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(1), "{inbox}");

    // Review R4-D01: no welcome before the deadline means nothing was sent:
    // `unavailable` (exit 1), not an unknown outcome (exit 9).
    older.cut_hello(1, Cut::Stall);
    let out = home
        .command(Some("alice"))
        .env("BOARD_REQUEST_TIMEOUT", "1s")
        .args(["--json", "inbox", "send", "bob", "gate failed", "--urgent"])
        .stdin(Stdio::null())
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let error: Value = serde_json::from_str(stderr.trim())?;
    assert_eq!(error["error"]["code"], "unavailable", "{stderr}");
    assert!(stderr.contains("not sent"), "{stderr}");
    assert_eq!(error["error"]["retryable"], true, "{stderr}");
    assert_eq!(sends(&older), 1, "{:?}", older.requests());

    // Gate re-check item 1: the socket refuses the connection that would
    // carry the send (permission denied, after the connect's welcome):
    // nothing went out, so `unavailable`, retryable, exit 1.
    let send = |urgent: bool| {
        let mut args = vec!["--json", "inbox", "send", "bob", "gate failed"];
        if urgent {
            args.push("--urgent");
        }
        home.command(Some("alice"))
            .env("BOARD_REQUEST_TIMEOUT", "1s")
            .args(args)
            .stdin(Stdio::null())
            .output()
    };
    for urgent in [false, true] {
        older.deny(true)?;
        let out = send(urgent);
        older.allow()?;
        let out = out?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "urgent {urgent}: {stderr}");
        let error: Value = serde_json::from_str(stderr.trim())?;
        assert_eq!(error["error"]["code"], "unavailable", "{stderr}");
        assert_eq!(error["error"]["retryable"], true, "{stderr}");
        assert!(error["error"]["details"].is_null(), "{stderr}");
        assert!(stderr.contains("not sent"), "{stderr}");
    }
    assert_eq!(sends(&older), 1, "{:?}", older.requests());

    // The gate and its re-check (item 1, ordinary sends):
    // after the daemon stored the message, a lost or a stalled response is
    // an unknown outcome (exit 9), with its warning.
    for (urgent, cut, code) in [
        (true, Cut::Close, "unavailable"),
        (true, Cut::Stall, "timeout"),
        (false, Cut::Close, "unavailable"),
        (false, Cut::Stall, "timeout"),
    ] {
        older.cut_reply("send_message", cut);
        let out = send(urgent)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(9), "{stderr}");
        let error: Value = serde_json::from_str(stderr.trim())?;
        assert_eq!(error["error"]["code"], code, "{stderr}");
        assert_eq!(error["error"]["details"]["outcome"], "unknown", "{stderr}");
        assert_eq!(
            error["error"]["details"]["method"], "send_message",
            "{stderr}"
        );
        assert!(stderr.contains("outcome is unknown"), "{stderr}");
    }
    assert_eq!(sends(&older), 5, "{:?}", older.requests());
    let inbox = home.ok(Some("bob"), &["inbox", "list", "--all", "--from", "alice"])?;
    assert_eq!(inbox["items"].as_array().map(Vec::len), Some(5), "{inbox}");
    Ok(())
}

/// A daemon without `delivery.urgency` and `delivery.lanes` on the running
/// daemon's socket path: a proxy to the real daemon, moved to another path,
/// that drops the features from each hello ([`OlderDaemon::pass_next`]
/// lets hellos through unchanged). It logs the request line and body of
/// each request it relays.
struct OlderDaemon {
    shared: Arc<Relayed>,
}

struct Relayed {
    log: Mutex<Vec<String>>,
    favorite_frames: Mutex<Vec<(usize, FavoriteFrame)>>,
    next_connection: AtomicUsize,
    /// Hellos still to relay unchanged.
    pass: AtomicUsize,
    /// The hello to cut: how many hellos to let through first, and how.
    cut: Mutex<Option<(usize, Cut)>>,
    /// Replies to fail after the daemon got the request: the next request
    /// whose body names the method loses its reply, as the cut says.
    reply_cuts: Mutex<Vec<(&'static str, Cut)>>,
    /// Refuse connections after the next hello reply ([`OlderDaemon::deny`]).
    deny_after_hello: AtomicBool,
    /// The proxy's socket, and its mode to restore after a deny.
    socket: PathBuf,
    mode: std::fs::Permissions,
}

#[derive(Debug, Clone, Copy)]
enum FavoriteFrame {
    Hello(bool),
    Write(&'static str),
}

/// How [`OlderDaemon::cut_hello`] fails a hello (the daemon gets nothing),
/// or [`OlderDaemon::cut_reply`] a reply.
#[derive(Clone, Copy)]
enum Cut {
    /// Close the connection without a reply.
    Close,
    /// Send no reply for [`STALL`], then close the connection.
    Stall,
    /// Answer with this status and error code (and `retryable`), and relay
    /// nothing to the daemon.
    Refuse(u16, &'static str, bool),
    /// Close the connection without relaying the request: the client sent
    /// it, but the daemon never got it.
    Discard,
}

/// How the retry of a lost keyed send fails before its request goes out.
enum RetryFails {
    /// Cut the hello after `n` hellos, as the cut says.
    Hello(usize, Cut),
    /// Stall the reconnect's `whoami`.
    Whoami,
    /// The retry's welcome lacks `delivery.urgency`.
    Feature,
}

/// Longer than the `BOARD_REQUEST_TIMEOUT` of a stalled command.
const STALL: Duration = Duration::from_secs(3);

impl OlderDaemon {
    fn replace(home: &Path) -> Result<Self> {
        let info: Value = serde_json::from_slice(&std::fs::read(home.join("run/daemon.json"))?)?;
        let socket = PathBuf::from(info["socket"].as_str().context("daemon socket")?);
        let upstream = socket.with_file_name("up.sock");
        std::fs::rename(&socket, &upstream)?;
        let listener = UnixListener::bind(&socket)?;
        let shared = Arc::new(Relayed {
            log: Mutex::default(),
            favorite_frames: Mutex::default(),
            next_connection: AtomicUsize::default(),
            pass: AtomicUsize::default(),
            cut: Mutex::default(),
            reply_cuts: Mutex::default(),
            deny_after_hello: AtomicBool::default(),
            mode: std::fs::metadata(&socket)?.permissions(),
            socket,
        });
        let relayed = Arc::clone(&shared);
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (upstream, relayed) = (upstream.clone(), Arc::clone(&relayed));
                thread::spawn(move || relay(client, &upstream, &relayed));
            }
        });
        Ok(Self { shared })
    }

    /// The next `count` hellos keep the feature: a CLI command's connect
    /// sees the newer daemon, its later requests the older one.
    fn pass_next(&self, count: usize) {
        self.shared.pass.store(count, Ordering::SeqCst);
    }

    /// Fails the hello after the next `skip` hellos, as `cut` says.
    fn cut_hello(&self, skip: usize, cut: Cut) {
        *self
            .shared
            .cut
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((skip, cut));
    }

    /// Relays the next request for `method` to the daemon, then fails its
    /// reply, as `cut` says. [`Cut::Refuse`] and [`Cut::Discard`] do not relay it.
    fn cut_reply(&self, method: &'static str, cut: Cut) {
        self.shared
            .reply_cuts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((method, cut));
    }

    /// The socket refuses every connection (permission denied) until
    /// [`OlderDaemon::allow`]: a connect fails before any request goes out.
    /// With `after_hello`, only after the next hello reply.
    fn deny(&self, after_hello: bool) -> Result<()> {
        if after_hello {
            self.shared.deny_after_hello.store(true, Ordering::SeqCst);
            return Ok(());
        }
        self.shared.deny_now()
    }

    fn allow(&self) -> Result<()> {
        self.shared.deny_after_hello.store(false, Ordering::SeqCst);
        Ok(std::fs::set_permissions(
            &self.shared.socket,
            self.shared.mode.clone(),
        )?)
    }

    fn requests(&self) -> Vec<String> {
        self.shared
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn hellos(&self) -> usize {
        self.requests()
            .iter()
            .filter(|request| is_hello(request))
            .count()
    }
}

/// Relays the requests of one client connection on one daemon connection.
fn relay(client: UnixStream, upstream: &Path, relayed: &Relayed) -> Result<()> {
    let connection = relayed.next_connection.fetch_add(1, Ordering::Relaxed);
    let mut from_client = BufReader::new(client.try_clone()?);
    let mut to_client = client;
    let mut to_daemon = UnixStream::connect(upstream)?;
    let mut from_daemon = BufReader::new(to_daemon.try_clone()?);
    while let Some((head, body)) = read_http(&mut from_client)? {
        let line = head.lines().next().unwrap_or_default().to_owned();
        let request = format!("{line} {}", String::from_utf8_lossy(&body));
        if let Some(method) = ["favorite", "unfavorite"]
            .into_iter()
            .find(|method| request.contains(&format!("\"method\":\"{method}\"")))
        {
            relayed.record_favorite(connection, FavoriteFrame::Write(method));
        }
        relayed
            .log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        if is_hello(&line)
            && let Some(cut) = relayed.next_cut()
        {
            match cut {
                Cut::Close | Cut::Discard => {}
                Cut::Stall => thread::sleep(STALL),
                Cut::Refuse(status, code, retryable) => {
                    refuse(&mut to_client, status, code, retryable)?;
                }
            }
            return Ok(());
        }
        let reply_cut = relayed.reply_cut(&body);
        match reply_cut {
            Some(Cut::Refuse(status, code, retryable)) => {
                return refuse(&mut to_client, status, code, retryable);
            }
            Some(Cut::Discard) => return Ok(()),
            _ => {}
        }
        to_daemon.write_all(head.as_bytes())?;
        to_daemon.write_all(&body)?;
        let (mut reply_head, mut reply) = read_http(&mut from_daemon)?.context("no reply")?;
        if let Some(cut) = reply_cut {
            if matches!(cut, Cut::Stall) {
                thread::sleep(STALL);
            }
            return Ok(());
        }
        let passed = || {
            relayed
                .pass
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
        };
        if is_hello(&line) && !passed() {
            let mut welcome: Value = serde_json::from_slice(&reply)?;
            welcome["manifest"]["features"]
                .as_array_mut()
                .context("manifest features")?
                .retain(|feature| {
                    ![
                        "delivery.urgency",
                        "comment.if_version",
                        "wait.identity",
                        "wait.guard",
                        "wait.multi",
                        "delivery.lanes",
                        "board.appearance",
                        "project.appearance",
                        "favorites.v1",
                    ]
                    .contains(&feature.as_str().unwrap_or_default())
                });
            reply = serde_json::to_vec(&welcome)?;
            reply_head = reply_head
                .split_inclusive("\r\n")
                .map(|header| match header.split_once(':') {
                    Some((name, _)) if name.eq_ignore_ascii_case("content-length") => {
                        format!("{name}: {}\r\n", reply.len())
                    }
                    _ => header.to_owned(),
                })
                .collect();
        }
        if is_hello(&line) && relayed.deny_after_hello.swap(false, Ordering::SeqCst) {
            relayed.deny_now()?;
        }
        if is_hello(&line) {
            let supported =
                serde_json::from_slice::<board_protocol::Welcome>(&reply).is_ok_and(|welcome| {
                    welcome
                        .manifest
                        .has_feature(board_protocol::feature::FAVORITES)
                        && welcome.manifest.has_method("favorite")
                        && welcome.manifest.has_method("unfavorite")
                });
            relayed.record_favorite(connection, FavoriteFrame::Hello(supported));
        }
        to_client.write_all(reply_head.as_bytes())?;
        to_client.write_all(&reply)?;
    }
    Ok(())
}

/// Writes an error reply with `status`, as the daemon refuses a request.
fn refuse(to: &mut UnixStream, status: u16, code: &str, retryable: bool) -> Result<()> {
    let body = json!({
        "ok": false,
        "error": { "code": code, "message": "refused by the test proxy", "retryable": retryable }
    })
    .to_string();
    write!(
        to,
        "HTTP/1.1 {status} Refused\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

impl Relayed {
    fn record_favorite(&self, connection: usize, frame: FavoriteFrame) {
        self.favorite_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((connection, frame));
    }

    /// The cut for the reply to `body`, if one names its method.
    fn reply_cut(&self, body: &[u8]) -> Option<Cut> {
        let body = String::from_utf8_lossy(body);
        let mut cuts = self
            .reply_cuts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let index = cuts.iter().position(|(method, _)| body.contains(method))?;
        Some(cuts.remove(index).1)
    }

    fn deny_now(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        Ok(std::fs::set_permissions(
            &self.socket,
            std::fs::Permissions::from_mode(0o000),
        )?)
    }

    /// The cut for this hello, if it is the one to cut.
    fn next_cut(&self) -> Option<Cut> {
        let mut cut = self.cut.lock().unwrap_or_else(PoisonError::into_inner);
        match cut.as_mut()? {
            (0, _) => cut.take().map(|(_, how)| how),
            (skip, _) => {
                *skip -= 1;
                None
            }
        }
    }
}

/// A hello request line. The client sends the absolute form
/// (`GET http://localhost/api/v1/hello HTTP/1.1`).
fn is_hello(line: &str) -> bool {
    line.starts_with("GET ") && line.contains("/api/v1/hello ")
}

/// One HTTP/1 message whose body has a `content-length` (or no body), or
/// `None` when the peer closed the connection.
pub(super) fn read_http(reader: &mut impl BufRead) -> Result<Option<(String, Vec<u8>)>> {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head)? == 0 {
            return Ok(None);
        }
    }
    let header = |wanted: &str| {
        head.lines().find_map(|header| {
            let (name, value) = header.split_once(':')?;
            name.eq_ignore_ascii_case(wanted).then(|| value.trim())
        })
    };
    ensure!(header("transfer-encoding").is_none(), "chunked: {head}");
    let length = header("content-length").map_or(Ok(0), str::parse::<usize>)?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some((head, body)))
}

#[test]
fn mcp_session_guard_refuses_unselected_human_and_wait_answer_writes() -> Result<()> {
    let home = Home::new()?;
    let session = &[("FLEET_SESSION_ID", "ses_mcp_guard_1")];
    home.ok(None, &["agent", "register", "human-mcp", "--kind", "human"])?;
    home.ok(Some("human-mcp"), &["board", "create", "mcpguard"])?;
    let task = home.ok(
        Some("human-mcp"),
        &["task", "create", "-b", "mcpguard", "mcp guarded task"],
    )?;
    let task_id = task["item"]["id"].as_str().context("task id")?.to_owned();

    // Rule 1 & Rule 2 in MCP: no identity selected (sole human credential) allows reads
    // and stops writes before send with the exact Rule 1 message.
    {
        let mut mcp = home.mcp_env(None, session, &[])?;
        assert_eq!(
            mcp.ok("board_whoami", json!({}))?["agent"]["name"],
            "human-mcp"
        );
        let denied = mcp.call(
            "board_comment_add",
            json!({ "item": task_id, "body": "must not post" }),
        )?;
        assert_eq!(denied["isError"], true, "{denied}");
        assert_eq!(denied["structuredContent"]["error"]["code"], "unauthorized");
        assert_eq!(
            denied["structuredContent"]["error"]["message"],
            "This is an agent session. Set BOARD_AGENT, or ask your lead to post."
        );
    }

    // Rule 5 in MCP: explicit human identity allows reads and refuses writes.
    {
        let mut mcp = home.mcp_env(Some("human-mcp"), session, &[])?;
        assert_eq!(
            mcp.ok("board_whoami", json!({}))?["agent"]["name"],
            "human-mcp"
        );
        let denied = mcp.call(
            "board_comment_add",
            json!({ "item": task_id, "body": "must not post" }),
        )?;
        assert_eq!(denied["isError"], true, "{denied}");
        assert_eq!(
            denied["structuredContent"]["error"]["details"]["reason"],
            "session_write_refused"
        );
    }

    // Rule 4 in MCP: agent identity allows normal writes but refuses `board_item_answer_wait`.
    home.ok(None, &["agent", "register", "worker-mcp"])?;
    home.ok(Some("worker-mcp"), &["board", "join", "mcpguard"])?;
    {
        let mut mcp = home.mcp_env(Some("worker-mcp"), session, &[])?;
        let wait_out = mcp.ok(
            "board_item_set_waiting",
            json!({
                "item": task_id,
                "agent": "human-mcp",
                "question": "Proceed?",
                "questions": [{
                    "id": "q1",
                    "header": "Check",
                    "question": "Proceed?",
                    "options": [
                        {"label": "Yes", "description": "Go"},
                        {"label": "No", "description": "Stop"}
                    ]
                }]
            }),
        )?;
        let wait_id = wait_out["item"]["wait_id"]
            .as_str()
            .context("wait id")?
            .to_owned();
        let denied = mcp.call(
            "board_item_answer_wait",
            json!({
                "item": task_id,
                "wait": wait_id,
                "answers": [{"question_id": "q1", "selected": [0]}]
            }),
        )?;
        assert_eq!(denied["isError"], true, "{denied}");
        assert_eq!(
            denied["structuredContent"]["error"]["details"]["reason"],
            "session_write_refused"
        );

        // Unauthorized in a session must not suggest selecting another identity.
        home.ok(None, &["agent", "disable", "worker-mcp", "--yes"])?;
        let unauth = mcp.call("board_whoami", json!({}))?;
        assert_eq!(unauth["isError"], true, "{unauth}");
        assert_eq!(unauth["structuredContent"]["error"]["code"], "unauthorized");
        let msg = unauth["structuredContent"]["error"]["message"]
            .as_str()
            .unwrap_or("");
        assert!(msg.contains("ask your lead"), "{msg}");
        assert!(!msg.contains("restart board mcp"), "{msg}");
    }

    let comments = home.ok(Some("human-mcp"), &["comment", "list", &task_id])?;
    assert_eq!(comments["items"].as_array().map(Vec::len), Some(0));
    Ok(())
}
