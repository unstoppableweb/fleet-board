//! Frozen daemon invocation, readiness, lock, and shutdown contract.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use board_protocol::{DaemonInfo, PROTOCOL_MAX, PROTOCOL_MIN, Welcome};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::{
    net::UnixStream,
    process::{Child, Command},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Writes an executable stub script. The test process never holds the stub
/// open for write: a child writes it to a temporary name in the same directory
/// and the test renames it, so no forked child of a test can keep it busy.
async fn write_script(path: &Path, source: &str) -> TestResult {
    use tokio::io::AsyncWriteExt as _;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".writing");
    let mut writer = Command::new("/bin/sh")
        .args(["-c", r#"umask 077; cat > "$1" && chmod 700 "$1""#, "sh"])
        .arg(&temp)
        .stdin(Stdio::piped())
        .spawn()?;
    let mut stdin = writer.stdin.take().ok_or("the writer has no stdin")?;
    stdin.write_all(source.as_bytes()).await?;
    drop(stdin);
    let status = writer.wait().await?;
    if !status.success() {
        return Err(format!("the stub writer failed: {status}").into());
    }
    tokio::fs::rename(&temp, path).await?;
    Ok(())
}

/// The retained child's pid as a `kill` argument: the test
/// signals the process it spawned, never a pid read from `daemon.json`, and
/// first checks that discovery names that same process. Only a pid over 1:
/// `kill -TERM 0` or `-1` would signal a whole group or every process.
fn signal_target(child: &Child, info: &DaemonInfo) -> TestResult<String> {
    let pid = child
        .id()
        .ok_or("the retained child has already been reaped")?;
    assert_eq!(info.pid, pid, "discovery names the retained child");
    Ok(board_core::SignalPid::from_u32(pid)
        .ok_or("the retained child's pid is not over 1")?
        .to_string())
}

fn start(home: &Path) -> std::io::Result<Child> {
    daemon_command(home).spawn()
}

fn daemon_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boardd"));
    command
        .arg("--home")
        .arg(home)
        .args(["--http-addr", "127.0.0.1:0"])
        .env("BOARD_HOME", home)
        .env("BOARD_HTTP_ADDR", "127.0.0.1:0")
        .env("BOARD_STORE", "sqlite")
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .env_remove("FLEET_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn call(socket: &Path, value: Option<Value>) -> TestResult<Response<Incoming>> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(UnixStream::connect(socket).await?))
            .await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = match value {
        Some(value) => Request::builder()
            .method("POST")
            .uri("/api/v1/rpc")
            .header("Host", "localhost")
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&value)?)))?,
        None => Request::builder()
            .uri("/api/v1/hello")
            .header("Host", "localhost")
            .body(Full::new(Bytes::new()))?,
    };
    Ok(sender.send_request(request).await?)
}

async fn ready(home: &Path, child: &mut Child) -> TestResult<DaemonInfo> {
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(format!("daemon exited before readiness: {status}").into());
            }
            if let Ok(bytes) = tokio::fs::read(home.join("run/daemon.json")).await
                && let Ok(info) = serde_json::from_slice::<DaemonInfo>(&bytes)
                && let Ok(response) = call(&info.socket, None).await
                && response.status().is_success()
            {
                return Ok(info);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => Err(format!(
            "readiness deadline: pid={:?}, discovery={}, socket={}, exit={:?}",
            child.id(),
            home.join("run/daemon.json").exists(),
            home.join("run/boardd.sock").exists(),
            child.try_wait()?
        )
        .into()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readiness_lock_shutdown_and_discovery_cleanup() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::Builder::new()
        .prefix("fb-life-")
        .tempdir_in("/tmp")?;
    // A stale socket path from a crash is replaced only after owning the lock.
    tokio::fs::create_dir_all(temp.path().join("run")).await?;
    tokio::fs::write(temp.path().join("run/boardd.sock"), b"stale").await?;
    let mut child = start(temp.path())?;
    let info = ready(temp.path(), &mut child).await?;
    assert_eq!(Some(info.pid), child.id());
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert_ne!(info.build, "");
    assert!(info.started_at.0 > 0);
    assert_eq!(info.protocol.min, PROTOCOL_MIN);
    assert_eq!(info.protocol.max, PROTOCOL_MAX);
    assert_eq!(
        info.socket,
        tokio::fs::canonicalize(temp.path())
            .await?
            .join("run/boardd.sock")
    );
    let address = info.http_url.as_deref().ok_or("missing TCP URL")?;
    assert!(address.starts_with("http://127.0.0.1:"));
    assert!(!address.ends_with(":0"));
    let hello = call(&info.socket, None).await?;
    let welcome: Welcome = serde_json::from_slice(&hello.into_body().collect().await?.to_bytes())?;
    assert_eq!(welcome.store_id, info.store_id);
    assert_eq!(welcome.version, info.version);
    assert!(!temp.path().join("run/token").exists());
    for (path, mode) in [
        (temp.path().to_path_buf(), 0o700),
        (temp.path().join("run"), 0o700),
        (info.socket.clone(), 0o600),
    ] {
        assert_eq!(
            tokio::fs::metadata(path).await?.permissions().mode() & 0o777,
            mode
        );
    }
    let registered = call(
        &info.socket,
        Some(json!({"method":"register_agent","params":{"name":"persistent","kind":"human"}})),
    )
    .await?;
    let registered: Value =
        serde_json::from_slice(&registered.into_body().collect().await?.to_bytes())?;
    let agent_token = registered["result"]["token"]
        .as_str()
        .ok_or("registration token missing")?
        .to_owned();
    let second = start(temp.path())?.wait_with_output().await?;
    assert_eq!(second.status.code(), Some(3));
    assert!(String::from_utf8(second.stderr)?.contains("already running"));
    assert!(!temp.path().join("run/token").exists());
    let response = call(&info.socket, Some(json!({"method":"shutdown","params":{}}))).await?;
    assert!(response.status().is_success());
    let ack: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(ack, json!({"ok":true,"result":{}}));
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "initial shutdown deadline")??;
    assert_eq!(status.code(), Some(0));
    assert!(!temp.path().join("run/daemon.json").exists());
    assert!(!info.socket.exists());
    // A subsequent start obtains the released lock, preserves board identity,
    // and publishes a fresh selected port.
    let mut child = start(temp.path())?;
    let restarted = ready(temp.path(), &mut child).await?;
    assert_eq!(restarted.store_id, info.store_id);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(
        UnixStream::connect(&restarted.socket).await?,
    ))
    .await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let authenticated = sender
        .send_request(
            Request::builder()
                .uri("/api/v1/hello")
                .header("Host", "localhost")
                .header("Authorization", format!("Bearer {agent_token}"))
                .body(Full::new(Bytes::new()))?,
        )
        .await?;
    assert!(authenticated.status().is_success());
    let authenticated: Welcome =
        serde_json::from_slice(&authenticated.into_body().collect().await?.to_bytes())?;
    assert_eq!(
        authenticated.agent.as_ref().map(|a| a.name.as_str()),
        Some("persistent")
    );

    assert!(!temp.path().join("run/token").exists());
    let response = call(
        &restarted.socket,
        Some(json!({"method":"shutdown","params":{}})),
    )
    .await?;
    response.into_body().collect().await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .map_err(|_| "restart shutdown deadline")??
            .success()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_uses_graceful_cleanup() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-term-")
        .tempdir_in("/tmp")?;
    let mut child = start(temp.path())?;
    let info = ready(temp.path(), &mut child).await?;
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(signal_target(&child, &info)?)
        .status()
        .await?;
    assert!(status.success());
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .map_err(|_| "SIGTERM shutdown deadline")??
            .success()
    );
    assert!(!temp.path().join("run/daemon.json").exists());
    assert!(!info.socket.exists());
    Ok(())
}

/// Reads the daemon's stderr until a line contains `needle`, or the deadline,
/// then keeps draining it in the background: a closed pipe would fail the
/// daemon's next log write.
async fn stderr_line_with(child: &mut Child, needle: &str) -> TestResult<String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let stderr = child.stderr.take().ok_or("stderr is not piped")?;
    let mut lines = BufReader::new(stderr).lines();
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await? {
            if line.contains(needle) {
                return Ok(line);
            }
        }
        Err(format!("stderr closed without {needle}").into())
    })
    .await
    .map_err(|_| format!("no {needle} line before the deadline"))?;
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unclean_end_is_reported_by_the_next_start() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-unclean-")
        .tempdir_in("/tmp")?;
    let alive = temp.path().join("run/alive");

    // A run killed without warning leaves its heartbeat record behind.
    let mut first = start(temp.path())?;
    let first_info = ready(temp.path(), &mut first).await?;
    assert!(alive.exists(), "a running daemon keeps a heartbeat record");
    first.kill().await?;
    exited(&mut first).await?;
    assert!(alive.exists(), "SIGKILL can't remove the record");

    // The next start reports it, naming the previous pid.
    let mut second = start(temp.path())?;
    let line = stderr_line_with(&mut second, "daemon.previous_run_unclean").await?;
    assert!(
        line.contains(&format!("previous_pid=Some({})", first_info.pid)),
        "{line}"
    );
    let second_info = ready(temp.path(), &mut second).await?;

    // A clean stop removes the record, so the start after it reports nothing.
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(signal_target(&second, &second_info)?)
        .status()
        .await?;
    assert!(status.success());
    assert!(
        tokio::time::timeout(Duration::from_secs(10), second.wait())
            .await
            .map_err(|_| "SIGTERM shutdown deadline")??
            .success()
    );
    assert!(!alive.exists(), "a clean stop removes the heartbeat record");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_stderr_never_blocks_a_clean_stop() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-stderr-")
        .tempdir_in("/tmp")?;
    let mut child = start(temp.path())?;
    let info = ready(temp.path(), &mut child).await?;
    // Close the reading end: every later log write fails with EPIPE.
    drop(child.stderr.take());
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(signal_target(&child, &info)?)
        .status()
        .await?;
    assert!(status.success());
    let exit = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "SIGTERM with a closed stderr did not stop the daemon")??;
    assert!(exit.success(), "exit {exit}");
    assert!(!temp.path().join("run/alive").exists());
    assert!(!temp.path().join("run/daemon.json").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exits_cleanly_once_the_exit_with_pid_process_is_gone() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-parent-")
        .tempdir_in("/tmp")?;
    let mut parent = Command::new("sleep").arg("3").kill_on_drop(true).spawn()?;
    let parent_pid = parent.id().ok_or("parent pid")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_boardd"))
        .arg("--home")
        .arg(temp.path())
        .args(["--http-addr", "127.0.0.1:0"])
        .args(["--exit-with-pid", &parent_pid.to_string()])
        .env("BOARD_HOME", temp.path())
        .env_remove("BOARD_EXIT_WITH_PID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let info = ready(temp.path(), &mut child).await?;
    exited(&mut parent).await?;
    // Polled every two seconds; the deadline leaves room for a loaded host.
    assert!(
        tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .map_err(|_| "the daemon outlived its exit-with-pid process")??
            .success()
    );
    assert!(!temp.path().join("run/daemon.json").exists());
    assert!(!info.socket.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exits_cleanly_once_its_home_is_removed() -> TestResult {
    // The safety net for a test binary killed before its drop guard runs:
    // its temporary home goes away and the daemon must not outlive it.
    let temp = tempfile::Builder::new()
        .prefix("fb-home-gone-")
        .tempdir_in("/tmp")?;
    let home = temp.path().to_path_buf();
    let mut child = Command::new(env!("CARGO_BIN_EXE_boardd"))
        .arg("--home")
        .arg(&home)
        .args(["--http-addr", "127.0.0.1:0"])
        .env("BOARD_HOME", &home)
        .env_remove("BOARD_EXIT_WITH_PID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    ready(&home, &mut child).await?;
    temp.close()?;
    // Polled every two seconds; the deadline leaves room for a loaded host.
    assert!(
        tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .map_err(|_| "the daemon outlived its removed home")??
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn unsupported_bind_address_never_publishes_ready() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-nonlocal-")
        .tempdir_in("/tmp")?;
    for address in ["0.0.0.0:0", "127.0.0.2:0"] {
        let output = Command::new(env!("CARGO_BIN_EXE_boardd"))
            .arg("--home")
            .arg(temp.path())
            .args(["--http-addr", address])
            .env("BOARD_HOME", temp.path())
            .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
            .env_remove("FLEET_SESSION_ID")
            .output()
            .await?;
        assert!(!output.status.success(), "{address}");
        let message = String::from_utf8(output.stderr)?;
        assert!(message.contains("127.0.0.1"), "{address}: {message}");
        assert!(message.contains("::1"), "{address}: {message}");
        assert!(!PathBuf::from(temp.path()).join("run/daemon.json").exists());
        assert!(!temp.path().join("run/boardd.sock").exists());
        // A failed SQLite start keeps its last phase for the spawner.
        let phase = std::fs::read_to_string(temp.path().join("run/starting"))?;
        assert!(phase.ends_with(" store_ready\n"), "{address}: last phase");
    }
    Ok(())
}

/// Security boundary: a refused `--fleet-bin` or `BOARD_FLEET_BIN`
/// value (missing, a directory, not executable, a URL) exits 1 with a
/// fixed text. No part of the value, and no path, is in stdout or
/// stderr.
#[tokio::test]
async fn a_refused_fleet_bin_prints_no_part_of_the_value() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let temp = tempfile::Builder::new()
        .prefix("fb-fleet-bin-")
        .tempdir_in("/tmp")?;
    let directory = temp.path().join(SENTINEL_DATABASE);
    std::fs::create_dir(&directory)?;
    let plain = temp.path().join(SENTINEL_USER);
    std::fs::write(&plain, b"#!/bin/sh\n")?;
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o600))?;
    let url = sentinel_url(closed_port()?);
    let values = [
        (PathBuf::from(&url), "the path names no readable file"),
        (directory, "the path is not a regular file"),
        (plain, "the file is not executable"),
    ];
    for (value, expected) in values {
        for by_flag in [true, false] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_boardd"));
            command
                .arg("--home")
                .arg(temp.path())
                .args(["--http-addr", "127.0.0.1:0"])
                .env("BOARD_HOME", temp.path())
                .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
                .env_remove("FLEET_SESSION_ID")
                .env_remove("BOARD_FLEET_BIN");
            if by_flag {
                command.arg("--fleet-bin").arg(&value);
            } else {
                command.env("BOARD_FLEET_BIN", &value);
            }
            let (code, stdout, stderr) = finished(command).await?;
            let label = format!("{expected} (flag: {by_flag})");
            assert_eq!(code, Some(1), "{label}: exit code");
            let temp_name = temp.path().to_string_lossy();
            for part in [
                SENTINEL_USER,
                SENTINEL_PASSWORD,
                SENTINEL_HOST,
                SENTINEL_DATABASE,
                "127.0.0.1:",
                "hostaddr",
                "/tmp/",
                temp_name.as_ref(),
            ] {
                assert!(
                    !stdout.contains(part) && !stderr.contains(part),
                    "{label}: output has part of the value"
                );
            }
            assert!(stderr.contains(expected), "{label}: fixed text");
        }
    }
    Ok(())
}

/// The environment of process `pid`: NUL-delimited `/proc/<pid>/environ` on
/// Linux, else space-delimited `ps eww` (macOS).
async fn process_environment(pid: u32) -> TestResult<String> {
    if let Ok(bytes) = tokio::fs::read(format!("/proc/{pid}/environ")).await {
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    let output = Command::new("ps")
        .args(["eww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .await?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether `environment` has an entry starting with `name=`.
/// On Linux entries are NUL-delimited; on macOS `ps eww` separates entries
/// with ASCII whitespace.
fn has_env_entry(environment: &str, name: &str) -> bool {
    let needle = format!("{name}=");
    if environment.contains('\0') {
        return environment
            .split('\0')
            .any(|entry| entry.starts_with(&needle));
    }
    environment.match_indices(&needle).any(|(offset, _)| {
        offset == 0
            || environment[..offset]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
    })
}

async fn rpc(socket: &Path, value: Value) -> TestResult<Value> {
    let response = call(socket, Some(value)).await?;
    Ok(serde_json::from_slice(
        &response.into_body().collect().await?.to_bytes(),
    )?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_stop_exits_and_the_next_start_serves_the_store() -> TestResult {
    check_writer_exit("open", true, 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_stop_exits_during_key_pruning() -> TestResult {
    check_writer_exit("key-prune", false, 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_stop_exits_during_inbox_pruning() -> TestResult {
    check_writer_exit("inbox-prune", false, 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_stop_exits_during_savepoint_cleanup() -> TestResult {
    check_writer_exit("savepoint", false, 0).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writer_stop_exits_and_keeps_a_committed_item() -> TestResult {
    check_writer_exit("panic", true, 1).await
}

async fn check_writer_exit(mode: &str, unknown: bool, stored: usize) -> TestResult {
    for keyed in [false, true] {
        let temp = tempfile::Builder::new().prefix("fb-writer-").tempdir()?;
        let home = temp.path();
        let mut child = start(home)?;
        let info = ready(home, &mut child).await?;
        let registration = rpc(
            &info.socket,
            json!({"method":"register_agent","params":{"name":"writer"}}),
        )
        .await?;
        let token = registration["result"]["token"]
            .as_str()
            .ok_or("registration token missing")?;
        assert!(
            agent_rpc(
                &info.socket,
                token,
                json!({"method":"create_board","params":{"slug":"work"}})
            )
            .await?["ok"]
                == true,
            "create the board"
        );
        rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
        assert!(
            tokio::time::timeout(Duration::from_secs(8), child.wait())
                .await??
                .success()
        );

        let mut child = daemon_command(home)
            .env("BOARD_TEST_SQLITE_COMMIT_MODE", mode)
            .spawn()?;
        let active = ready(home, &mut child).await?;
        let mut write = json!({"method":"create_item","params":{"board":"work","kind":"task","title":"Review"}});
        if keyed {
            write["meta"] = json!({"idempotency_key":"review-request"});
        }
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            agent_rpc(&active.socket, token, write.clone()),
        )
        .await??;
        let output = tokio::time::timeout(Duration::from_secs(4), child.wait_with_output())
            .await
            .map_err(|_| "daemon exit deadline")??;
        assert_eq!(output.status.code(), Some(1));
        let log = String::from_utf8_lossy(&output.stderr);
        for value in [token, "Review", "review-request", "not authorized"] {
            assert!(!log.contains(value), "writer log contains a private value");
        }
        let errors: Vec<_> = log.lines().filter(|line| line.contains("ERROR")).collect();
        assert_eq!(log.matches("sqlite.writer.stopped").count(), 1);
        assert_eq!(
            errors.len(),
            1,
            "mode={mode} keyed={keyed}\n{}",
            errors.join("\n")
        );
        let stop = log
            .lines()
            .find(|line| line.contains("sqlite.writer.stopped"))
            .ok_or("writer stop log missing")?;
        let (step, class) = match mode {
            "open" => ("commit", "Some(DatabaseBusy)"),
            "panic" => ("panic", "None"),
            _ => {
                let step = match mode {
                    "key-prune" => "key_prune_rollback",
                    "inbox-prune" => "inbox_prune_rollback",
                    "savepoint" => "savepoint_rollback",
                    _ => return Err("unknown writer stop mode".into()),
                };
                (step, "Some(AuthorizationForStatementDenied)")
            }
        };
        assert!(stop.contains(&format!("step=\"{step}\"")), "writer step");
        assert!(
            stop.contains(&format!("sqlite_error_class={class}")),
            "SQLite error class"
        );
        let unavailable = reply["error"]["code"] == "unavailable";
        assert!(unavailable, "the write reports unavailable");
        let outcome_unknown = reply["error"]["details"]["outcome"] == "unknown";
        assert_eq!(outcome_unknown, unknown, "the write reports its outcome");
        let reports_restart =
            reply["error"]["message"] == "the board store stopped, the board restarts";
        assert!(reports_restart, "the write reports a restart");
        assert_eq!(reply["error"]["retryable"].as_bool(), Some(keyed));

        let mut child = start(home)?;
        let restarted = ready(home, &mut child).await?;
        assert_eq!(Some(restarted.pid), child.id());
        let same_store = restarted.store_id == info.store_id;
        assert!(same_store, "the next start serves the same store");
        let list = json!({"method":"list_items","params":{"board":"work","kind":"task"}});
        let result = agent_rpc(&restarted.socket, token, list.clone()).await?;
        let count = result["result"]["items"]
            .as_array()
            .ok_or("item list missing")?
            .len();
        assert_eq!(count, stored);
        if keyed {
            for _ in 0..2 {
                let response = agent_rpc(&restarted.socket, token, write.clone()).await?;
                assert_eq!(response["ok"].as_bool(), Some(true));
            }
            let result = agent_rpc(&restarted.socket, token, list).await?;
            let count = result["result"]["items"]
                .as_array()
                .ok_or("item list missing")?
                .len();
            assert_eq!(count, 1);
        }
        rpc(&restarted.socket, json!({"method":"shutdown","params":{}})).await?;
        assert!(
            tokio::time::timeout(Duration::from_secs(8), child.wait())
                .await??
                .success()
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_unopened_store_exits_at_start() -> TestResult {
    let temp = tempfile::Builder::new().prefix("fb-open-").tempdir()?;
    tokio::fs::create_dir(temp.path().join("board.db")).await?;
    let output = tokio::time::timeout(
        Duration::from_secs(8),
        start(temp.path())?.wait_with_output(),
    )
    .await??;
    assert_eq!(output.status.code(), Some(1));
    assert!(!temp.path().join("run/daemon.json").exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sqlite.writer.stopped"));
    Ok(())
}

/// Where a relay of the probe test stopped, from its three marker files.
fn probe_phase(markers: &[PathBuf; 3]) -> &'static str {
    match markers.each_ref().map(|marker| marker.exists()) {
        [false, ..] => "BEFORE THE SCRIPT (the relay never started)",
        [true, false, _] => "STDIN NEVER CLOSED (the relay started and did not pass cat)",
        [true, true, false] => {
            "INSIDE THE PROGRAMS (stdin closed, the env and grep steps did not finish)"
        }
        [true, true, true] => "AFTER THE SCRIPT (the relay finished and no reply came)",
    }
}

/// Security boundary: boardd started directly (not by the
/// CLI) with a fleet session credential restarts itself without `FLEET_*`
/// and `CLAUDE_*` before its runtime starts, logs the names and never the
/// values, and no delivery process gets them, even one that names them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_start_drops_fleet_and_claude_variables() -> TestResult {
    const SECRET: &str = "gate-secret-value";
    let temp = tempfile::Builder::new()
        .prefix("fb-env-")
        .tempdir_in("/tmp")?;
    let home = temp.path().join("home");
    let count = temp.path().join("relay-count");
    let relay = temp.path().join("relay");
    // The relay marks its three steps with a shell builtin (no new program),
    // so a probe that is not delivered says where it stopped.
    let markers =
        ["relay-started", "relay-stdin-closed", "relay-done"].map(|name| temp.path().join(name));
    write_script(
        &relay,
        &format!(
            "#!/bin/sh\n: > '{1}'\ncat >/dev/null\n: > '{2}'\nprintf '%s' \"${{FLEET_SESSION_CREDENTIAL+x}}${{FLEET_SESSION_ID+x}}${{CLAUDE_CODE_TOKEN+x}}${{BOARD_AGENT_TOKEN+x}}\" > '{0}'\n: > '{3}'\nexit 0\n",
            count.display(),
            markers[0].display(),
            markers[1].display(),
            markers[2].display(),
        ),
    )
    .await?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_boardd"));
    // Drop unrelated inherited variables whose values quote the scrubbed names
    // (for example harness prompt metadata): macOS `ps eww` joins argv and
    // envp with unescaped spaces, so a quoted `" FLEET_SESSION_ID="` inside
    // another variable's value looks like an entry boundary.
    for (name, value) in std::env::vars_os() {
        let key = name.as_encoded_bytes();
        if key.starts_with(b"FLEET_") || key.starts_with(b"CLAUDE_") {
            continue;
        }
        let text = value.to_string_lossy();
        if [
            "FLEET_SESSION_CREDENTIAL=",
            "FLEET_SESSION_ID=",
            "CLAUDE_CODE_TOKEN=",
            "BOARD_AGENT_TOKEN=",
            SECRET,
        ]
        .iter()
        .any(|marker| text.contains(marker))
        {
            command.env_remove(name);
        }
    }
    let mut child = command
        .arg("--home")
        .arg(&home)
        .args(["--http-addr", "127.0.0.1:0"])
        .env("BOARD_HOME", &home)
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .env_remove("FLEET_SESSION_ID")
        .env("FLEET_SESSION_CREDENTIAL", SECRET)
        .env("BOARD_AGENT_TOKEN", "relay-check")
        .env("FLEET_SESSION_ID", "ses_00000000000000000000000000")
        .env("CLAUDE_CODE_TOKEN", SECRET)
        .env("ACP_FLEET_SESSION_ID", "look-alike")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let warning = stderr_line_with(&mut child, "daemon.fleet_env_removed").await?;
    for name in [
        "FLEET_SESSION_CREDENTIAL",
        "FLEET_SESSION_ID",
        "CLAUDE_CODE_TOKEN",
    ] {
        assert!(warning.contains(name), "{warning}");
    }
    assert!(!warning.contains(SECRET), "the warning holds a value");
    let info = ready(&home, &mut child).await?;
    assert_eq!(Some(info.pid), child.id(), "the restart keeps the pid");

    let environment = process_environment(info.pid).await?;
    assert!(!environment.is_empty(), "the environment was not readable");
    assert!(
        has_env_entry(&environment, "BOARD_HOME")
            && has_env_entry(&environment, "ACP_FLEET_SESSION_ID"),
        "expected inherited entries were not found in process environment"
    );
    // `BOARDD_SCRUBBED_ENV` lists the names (no values); no variable is set.
    for name in [
        "FLEET_SESSION_CREDENTIAL",
        "FLEET_SESSION_ID",
        "CLAUDE_CODE_TOKEN",
    ] {
        assert!(!has_env_entry(&environment, name), "boardd kept {name}");
    }
    assert!(!environment.contains(SECRET), "boardd kept the credential");

    // An exec channel that names the variables is refused;
    // a delivery child of an accepted channel sees none of them.
    let refused = rpc(
        &info.socket,
        json!({"method":"register_agent","params":{
            "name":"relay",
            "delivery_channels":[{
                "kind":"exec",
                "argv":[&relay],
                "env":["FLEET_SESSION_CREDENTIAL","CLAUDE_CODE_TOKEN"]
            }]
        }}),
    )
    .await?;
    assert_eq!(refused["error"]["code"], "invalid_request", "{refused}");
    let registered = rpc(
        &info.socket,
        json!({"method":"register_agent","params":{
            "name":"relay",
            "delivery_channels":[{"kind":"exec","argv":[relay],"env":["BOARD_AGENT_TOKEN"]}]
        }}),
    )
    .await?;
    let channel = registered["result"]["agent"]["delivery_channels"][0]["id"]
        .as_str()
        .ok_or_else(|| format!("no channel in {registered}"))?
        .to_owned();
    let probe = rpc(
        &info.socket,
        json!({"method":"test_delivery","params":{"agent":"relay","channel":channel}}),
    )
    .await?;
    if probe["result"]["outcome"] != "delivered" {
        let agent = rpc(
            &info.socket,
            json!({"method":"get_agent","params":{"agent":"relay"}}),
        )
        .await?;
        panic!(
            "the probe was not delivered: {}; outcome {}; last_error {}; reply {probe}",
            probe_phase(&markers),
            probe["result"]["outcome"],
            agent["result"]["agent"]["delivery_channels"][0]["last_error"],
        );
    }
    assert!(
        tokio::fs::read_to_string(&count).await?.is_empty(),
        "the relay received a session variable"
    );
    assert!(!has_env_entry(&environment, "BOARD_AGENT_TOKEN"));

    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "shutdown deadline")??;
    Ok(())
}

/// `BOARDD_SCRUBBED_ENV` can be inherited or forged. boardd
/// logs it only when it is a list of `FLEET_*` and `CLAUDE_*` names, so text
/// in a forged marker never reaches the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_scrub_marker_never_reaches_the_log() -> TestResult {
    const FORGED: &str = "FLEET_OK,forged-marker-secret";
    let temp = tempfile::Builder::new()
        .prefix("fb-marker-")
        .tempdir_in("/tmp")?;
    let home = temp.path().join("home");
    let log_path = temp.path().join("stderr.log");
    let log = std::fs::File::create(&log_path)?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_boardd"));
    // Only the forged marker: no inherited FLEET_* or CLAUDE_* variable (a
    // test run inside a fleet session has them) makes boardd restart.
    for (name, _) in std::env::vars_os() {
        let bytes = name.as_encoded_bytes();
        if bytes.starts_with(b"FLEET_") || bytes.starts_with(b"CLAUDE_") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .arg("--home")
        .arg(&home)
        .args(["--http-addr", "127.0.0.1:0"])
        .env("BOARD_HOME", &home)
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .env_remove("FLEET_SESSION_ID")
        .env("BOARDD_SCRUBBED_ENV", FORGED)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()?;
    let info = ready(&home, &mut child).await?;
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "shutdown deadline")??;
    let logged = tokio::fs::read_to_string(&log_path).await?;
    assert!(logged.contains("daemon.ready"), "{logged}");
    assert!(!logged.contains("forged-marker-secret"), "{logged}");
    assert!(!logged.contains("daemon.fleet_env_removed"), "{logged}");
    Ok(())
}

/// Sends an agent request on the Unix socket and returns the RPC envelope.
async fn as_agent(
    socket: &Path,
    token: &str,
    request: hyper::http::request::Builder,
    body: Vec<u8>,
) -> TestResult<Value> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(UnixStream::connect(socket).await?))
            .await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = request
        .header("Host", "localhost")
        .header("Authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::from(body)))?;
    let response = sender.send_request(request).await?;
    Ok(serde_json::from_slice(
        &response.into_body().collect().await?.to_bytes(),
    )?)
}

/// Reads pending blob erasures after the daemon stops.
async fn pending_erasures(home: &Path) -> TestResult<Vec<String>> {
    use board_store::Store as _;
    let database = home.join("board.db");
    let store =
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&database))
            .await??;
    let pending = store.pending_blob_erasures().await?;
    store.close().await?;
    Ok(pending)
}

/// A failed erase keeps its pending record after a normal stop.
/// The next start erases the file and the record.
/// A regular file replaces the blob shard to make the erase fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_start_erases_a_file_whose_erase_failed() -> TestResult {
    const FILE: &[u8] = b"attachment bytes for the restart test";
    let temp = tempfile::Builder::new()
        .prefix("fb-erase-")
        .tempdir_in("/tmp")?;
    let home = temp.path();
    let mut child = start(home)?;
    let info = ready(home, &mut child).await?;
    let registered = rpc(
        &info.socket,
        json!({"method":"register_agent","params":{"name":"eraser"}}),
    )
    .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("registration token missing")?
        .to_owned();
    let call_rpc = |value: Value| {
        let (socket, token) = (info.socket.clone(), token.clone());
        async move {
            as_agent(
                &socket,
                &token,
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/rpc")
                    .header("Content-Type", "application/json"),
                serde_json::to_vec(&value)?,
            )
            .await
        }
    };
    call_rpc(json!({"method":"create_board","params":{"slug":"erase"}})).await?;
    let created = call_rpc(
        json!({"method":"create_item","params":{"board":"erase","kind":"task","title":"Erase"}}),
    )
    .await?;
    let item = created["result"]["item"]["id"]
        .as_str()
        .ok_or("item id missing")?
        .to_owned();
    let uploaded = as_agent(
        &info.socket,
        &token,
        Request::builder()
            .method("PUT")
            .uri(board_protocol::PATH_ATTACHMENTS)
            .header(board_protocol::HEADER_X_BOARD_ITEM, item.as_str())
            .header(board_protocol::HEADER_X_BOARD_ATTACHMENT_NAME, "erase.bin")
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", FILE.len().to_string()),
        FILE.to_vec(),
    )
    .await?;
    let attachment = uploaded["result"]["attachment"]["id"]
        .as_str()
        .ok_or_else(|| format!("upload failed: {uploaded}"))?
        .to_owned();
    let digest = uploaded["result"]["attachment"]["sha256"]
        .as_str()
        .ok_or("sha256 missing")?
        .to_owned();
    let shard = home.join("attachments/sha256").join(&digest[..2]);
    let file = shard.join(&digest);
    assert!(file.is_file(), "the upload published the file");

    // The delete commits. The erase fails and the request returns `unavailable`.
    let saved_shard = shard.with_extension("saved");
    std::fs::rename(&shard, &saved_shard)?;
    std::fs::write(&shard, b"")?;
    let deleted =
        call_rpc(json!({"method":"delete_attachment","params":{"attachment":attachment}})).await?;
    assert_eq!(deleted["error"]["code"], "unavailable", "{deleted}");
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "shutdown deadline")??;
    assert_eq!(status.code(), Some(0));
    std::fs::remove_file(&shard)?;
    std::fs::rename(&saved_shard, &shard)?;
    assert!(file.is_file(), "the failed erase kept the file");
    assert_eq!(
        pending_erasures(home).await?.len(),
        1,
        "the pending record stays"
    );

    // The next normal start erases the file and its record.
    let mut child = start(home)?;
    let info = ready(home, &mut child).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while file.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the next start did not erase the file"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "restart shutdown deadline")??;
    assert_eq!(status.code(), Some(0));
    assert_eq!(pending_erasures(home).await?, Vec::<String>::new());
    Ok(())
}

/// Security boundary: a failed `redact-tokens --count` prints a fixed text
/// with no path, and nothing on stdout.
#[tokio::test]
async fn a_refused_token_count_prints_no_path() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-count-home-")
        .tempdir_in("/tmp")?;
    let copy = home.path().join("private-copy-name.db");
    std::fs::write(&copy, b"")?;
    let missing = home.path().join("missing-copy-name.db");
    for (path, fixed) in [
        (&missing, "boardd: the database copy cannot be found\n"),
        (
            &copy,
            "boardd: refused: the database copy is inside the data root; count a copy outside it\n",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_boardd"))
            .arg("--home")
            .arg(home.path())
            .arg("redact-tokens")
            .arg("--count")
            .arg(path)
            .env("BOARD_HOME", home.path())
            .output()
            .await?;
        assert!(!output.status.success());
        assert_eq!(String::from_utf8(output.stdout)?, "");
        assert_eq!(String::from_utf8(output.stderr)?, fixed);
    }
    Ok(())
}

/// A token as `board` issues it, built at run time (no token in the source).
fn issued_token(seed: usize) -> String {
    let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
    let body: String = (0..52)
        .map(|k| char::from(alphabet[(k * 7 + seed) % alphabet.len()]))
        .collect();
    format!("bat_{body}")
}

/// Security boundary: a usage error of `redact-tokens` prints a fixed text
/// that holds no argument (one can be a token or a private path).
#[tokio::test]
async fn a_token_count_usage_error_prints_no_argument() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-count-usage-")
        .tempdir_in("/tmp")?;
    let token = issued_token(9);
    let flag = format!("--{token}");
    for extra in [
        ["--count", "copy.db", token.as_str()],
        ["--count", "copy.db", flag.as_str()],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_boardd"))
            .arg("redact-tokens")
            .args(extra)
            .env("BOARD_HOME", home.path())
            .env("HOME", home.path())
            .output()
            .await?;
        let (stdout, stderr) = (
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(!output.status.success(), "a usage error succeeds");
        assert!(
            !stdout.contains(&token) && !stderr.contains(&token),
            "a usage error prints an argument"
        );
        assert!(
            stdout.is_empty()
                && stderr == "boardd: usage: boardd [--home DIR] redact-tokens --count DB\n",
            "a usage error is not the fixed usage text"
        );
    }
    Ok(())
}

/// Security boundary: a hard link to the live database from outside the
/// data root is refused: its count would skip the live database's -wal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_count_refuses_a_hard_link_to_the_live_database() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-count-live-")
        .tempdir_in("/tmp")?;
    let outside = tempfile::Builder::new()
        .prefix("fb-count-link-")
        .tempdir_in("/tmp")?;
    let mut child = start(home.path())?;
    ready(home.path(), &mut child).await?;
    let link = outside.path().join("board.db");
    std::fs::hard_link(home.path().join("board.db"), &link)?;
    let output = Command::new(env!("CARGO_BIN_EXE_boardd"))
        .arg("--home")
        .arg(home.path())
        .arg("redact-tokens")
        .arg("--count")
        .arg(&link)
        .env("BOARD_HOME", home.path())
        .env("HOME", outside.path())
        .output()
        .await?;
    assert!(
        !output.status.success(),
        "a hard link to the live database is counted"
    );
    assert_eq!(String::from_utf8(output.stdout)?, "");
    assert_eq!(
        String::from_utf8(output.stderr)?,
        "boardd: refused: the database copy is the live database; count a copy taken with \
         the SQLite online backup (.backup)\n"
    );
    Ok(())
}

/// Fake database URL parts. A URL built from them names a closed loopback
/// port; a command that uses it fails to connect.
const SENTINEL_USER: &str = "sentinel_user_8a1c";
const SENTINEL_PASSWORD: &str = "sentinel_pw_5d2f";
const SENTINEL_HOST: &str = "sentinel-host-3e9b.invalid";
const SENTINEL_DATABASE: &str = "sentinel_db_7c4a";

/// A URL with every sentinel part, for a port that nothing listens on. The
/// `hostaddr` sends the connection to the loopback address.
fn sentinel_url(port: u16) -> String {
    format!(
        "postgresql://{SENTINEL_USER}:{SENTINEL_PASSWORD}@{SENTINEL_HOST}:{port}/{SENTINEL_DATABASE}?hostaddr=127.0.0.1"
    )
}

/// Creates `path` with mode 0600 at open and writes `bytes`.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

fn closed_port() -> TestResult<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

/// `boardd` with a private home and none of the database variables.
fn migrate_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boardd"));
    command.env("BOARD_HOME", home).env("HOME", home);
    // A command that hangs is killed when its future is dropped.
    command.kill_on_drop(true);
    for name in [
        "BOARD_DATABASE_OWNER_URL",
        "BOARD_DATABASE_OWNER_URL_FILE",
        "BOARD_DATABASE_URL",
        "BOARD_DATABASE_URL_FILE",
        "BOARD_DATABASE_SCHEMA",
        "BOARD_DATABASE_SSLMODE",
        "BOARD_DATABASE_CA_FILE",
        "BOARD_DATABASE_STORE_ID",
        "BOARD_STORE",
    ] {
        command.env_remove(name);
    }
    command
}

/// Waits 30 s at most for `child` to exit; kills it and fails then.
async fn exited(child: &mut Child) -> TestResult<std::process::ExitStatus> {
    if let Ok(status) = tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
        return Ok(status?);
    }
    let _ = child.kill().await;
    Err("the child did not exit in 30 s".into())
}

/// Whether `line` is one full line of `text`. A refused start also logs
/// the arm of its exit watchdog, and the log queue writes that line
/// when it runs: the refusal text is not always the last line.
fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|candidate| candidate == line)
}

/// The exit code, stdout and stderr of a finished command.
async fn finished(mut command: Command) -> TestResult<(Option<i32>, String, String)> {
    // The child is killed when the timeout drops its future.
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .map_err(|_| "the command did not finish in 60 s")??;
    Ok((
        output.status.code(),
        String::from_utf8(output.stdout)?,
        String::from_utf8(output.stderr)?,
    ))
}

#[cfg(all(target_os = "linux", not(target_feature = "crt-static")))]
#[tokio::test]
async fn postgres_is_non_dumpable_at_the_restart() -> TestResult {
    let home = tempfile::tempdir()?;
    let source = home.path().join("exec-probe.c");
    let library = home.path().join("exec-probe.so");
    // CommandExt::exec calls execvp. Report the current flag at that call
    // through the exit code, before Linux resets it for the new image.
    std::fs::write(
        &source,
        "
#include <sys/prctl.h>
#include <unistd.h>

int execvp(const char *file, char *const argv[]) {
    (void)file;
    (void)argv;
    _exit(40 + prctl(PR_GET_DUMPABLE, 0L, 0L, 0L, 0L));
}
",
    )?;
    let mut compiler = Command::new("cc");
    compiler
        .args(["-shared", "-fPIC", "-o"])
        .arg(&library)
        .arg(&source)
        .kill_on_drop(true);
    assert_eq!(finished(compiler).await?.0, Some(0), "build the exec probe");
    for (row, (args, store, code)) in [
        (&["--store", "postgres"][..], "sqlite", 40),
        (&["--store=postgres"][..], "sqlite", 40),
        (&[][..], "postgres", 40),
        (&["migrate"][..], "sqlite", 40),
        (&["--store=sqlite"][..], "sqlite", 40),
        (&["--store=sqlite"][..], "no-url", 41),
    ]
    .into_iter()
    .enumerate()
    {
        let mut command = migrate_command(home.path());
        command
            .args(args)
            .args(["--database-schema", "workspace"])
            .env("BOARD_STORE", store)
            .env("BOARD_DATABASE_URL", "sentinel-url")
            .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
            .env("FLEET_RESTART_TEST", "sentinel-session")
            .env("LD_PRELOAD", &library);
        // The last row has no database URL: the flag stays unset.
        if store == "no-url" {
            command
                .env("BOARD_STORE", "sqlite")
                .env_remove("BOARD_DATABASE_URL");
        }
        // `migrate` has no HTTP option.
        if args != ["migrate"] {
            command.args(["--http-addr", "127.0.0.1:0"]);
        }
        assert_eq!(finished(command).await?.0, Some(code), "case {row}");
    }
    Ok(())
}

#[tokio::test]
async fn migrate_prints_grants_without_database_settings() -> TestResult {
    let home = tempfile::tempdir()?;
    let mut command = migrate_command(home.path());
    command.args([
        "migrate",
        "--database-schema",
        "workspace",
        "--print-grants",
        "runtime",
    ]);
    let (code, stdout, stderr) = finished(command).await?;
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.starts_with("GRANT "));
    Ok(())
}

#[tokio::test]
async fn migrate_prints_the_store_grants_with_invalid_database_settings() -> TestResult {
    let home = tempfile::tempdir()?;
    let mut command = migrate_command(home.path());
    command
        .args(["migrate", "--print-grants", "select"])
        .env("BOARD_DATABASE_SCHEMA", "workspace")
        .env("BOARD_DATABASE_SSLMODE", "invalid")
        .env("BOARD_DATABASE_OWNER_URL", "invalid")
        .env("BOARD_DATABASE_OWNER_URL_FILE", home.path().join("missing"));
    let (code, stdout, stderr) = finished(command).await?;
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert_eq!(
        stdout,
        board_store_postgres::runtime_grants_sql("workspace", "select")?
    );
    assert!(stdout.contains(r#""workspace".meta,"#));
    assert!(stdout.contains(r#" TO "select";"#));
    Ok(())
}

#[tokio::test]
async fn migrate_refuses_invalid_grant_names_with_fixed_text() -> TestResult {
    let home = tempfile::tempdir()?;
    let long = "a".repeat(64);
    for (schema, role, message) in [
        (
            "bad.schema",
            "runtime",
            "the workspace schema name is not valid",
        ),
        (
            "workspace",
            "bad;role",
            "the runtime role name is not valid",
        ),
        ("workspace", "public", "the runtime role name is not valid"),
        (
            "workspace",
            long.as_str(),
            "the runtime role name is not valid",
        ),
    ] {
        let mut command = migrate_command(home.path());
        command.args([
            "migrate",
            "--database-schema",
            schema,
            "--print-grants",
            role,
        ]);
        let (code, stdout, stderr) = finished(command).await?;
        assert_eq!((code, stdout.as_str()), (Some(2), ""));
        assert_eq!(stderr, format!("boardd: {message}\n"));
    }
    Ok(())
}

/// Security boundary: a failed `migrate` prints a fixed text that holds no
/// part of the URL (user, password, host, database) and no port, with and
/// without `--log trace`; mode `disable` adds the one fixed warning line.
#[tokio::test]
async fn a_failed_migrate_prints_no_part_of_the_url() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-migrate-fail-")
        .tempdir_in("/tmp")?;
    let port = closed_port()?;
    let plain = format!(
        "postgresql://{SENTINEL_USER}:{SENTINEL_PASSWORD}@127.0.0.1:{port}/{SENTINEL_DATABASE}"
    );
    for (url, mode, expected) in [
        (
            sentinel_url(port),
            "verify-full",
            "boardd: PostgreSQL server is unreachable\n",
        ),
        (
            plain,
            "disable",
            "boardd: warning: database TLS is off (loopback only)\nboardd: PostgreSQL server is unreachable\n",
        ),
    ] {
        for log in [&[][..], &["--log", "trace"][..]] {
            let mut command = migrate_command(home.path());
            command
                .args(log)
                .args(["migrate", "--database-schema", "workspace"])
                .args(["--database-sslmode", mode])
                .env("BOARD_DATABASE_OWNER_URL", &url);
            let (code, stdout, stderr) = finished(command).await?;
            assert_eq!(code, Some(1), "{mode}: exit code");
            assert_eq!(stdout, "", "{mode}: stdout");
            assert_eq!(stderr, expected, "{mode}: stderr");
            for part in [
                SENTINEL_USER,
                SENTINEL_PASSWORD,
                SENTINEL_HOST,
                SENTINEL_DATABASE,
                "127.0.0.1",
                port.to_string().as_str(),
            ] {
                assert!(
                    !stdout.contains(part) && !stderr.contains(part),
                    "{mode}: output has a URL part"
                );
            }
        }
    }
    Ok(())
}

/// Security boundary: every usage error of `boardd` prints a fixed text
/// with no argument and no environment value. A URL given as an
/// argument, after an unknown flag, as a bare word, as the value of
/// another option or in another option's variable is never printed.
#[tokio::test]
async fn a_migrate_usage_error_prints_no_argument() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-migrate-usage-")
        .tempdir_in("/tmp")?;
    let url = sentinel_url(closed_port()?);
    let joined = format!("--database-url={url}");
    let bogus = format!("--bogus={url}");
    let migrate_usage = "boardd: usage: boardd migrate --database-schema NAME [--database-sslmode MODE] [--database-ca-file PATH] [--print-grants ROLE]; database credentials come from the environment, never from arguments\n";
    let general_usage = "boardd: usage: boardd [OPTIONS] [COMMAND]; run boardd --help for the options; database credentials come from the environment, never from arguments\n";
    // (arguments, variable that holds the URL, expected stderr)
    let cases: Vec<(Vec<&str>, Option<&str>, &str)> = vec![
        (
            vec![
                "migrate",
                "--database-schema",
                "workspace",
                "--database-url",
                &url,
            ],
            None,
            migrate_usage,
        ),
        (
            vec!["migrate", "--database-schema", "workspace", &joined],
            None,
            migrate_usage,
        ),
        (
            vec!["migrate", "--database-schema", "workspace", &url],
            None,
            migrate_usage,
        ),
        (vec![&url], None, general_usage),
        (vec!["--bogus", &url], None, general_usage),
        (vec![&bogus], None, general_usage),
        (vec!["--database-url", &url], None, general_usage),
        (vec!["--http-addr", &url], None, general_usage),
        (
            vec!["--unknown-flag", &url, "--log", "trace"],
            None,
            general_usage,
        ),
        (vec![], Some("BOARD_HTTP_ADDR"), general_usage),
        // The options of a PostgreSQL start take the same guard.
        (vec!["--store", &url], None, general_usage),
        (vec![], Some("BOARD_STORE"), general_usage),
    ];
    for (args, variable, expected) in cases {
        let mut command = migrate_command(home.path());
        command.args(args);
        if let Some(variable) = variable {
            command.env(variable, &url);
        }
        let (code, stdout, stderr) = finished(command).await?;
        assert_eq!(code, Some(2), "{expected}");
        assert_eq!(stdout, "");
        assert_eq!(stderr, expected);
    }
    Ok(())
}

/// Security boundary: the help of `migrate` shows no value of a
/// database variable (the schema, the TLS mode and the CA file path are
/// not secret, but help is printed for any caller), also through `help
/// migrate`.
#[tokio::test]
async fn the_migrate_help_shows_no_environment_value() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-migrate-help-")
        .tempdir_in("/tmp")?;
    let url = sentinel_url(closed_port()?);
    for args in [["migrate", "--help"], ["help", "migrate"]] {
        let mut command = migrate_command(home.path());
        command
            .args(args)
            .env("BOARD_DATABASE_SCHEMA", "sentinel_schema_9f1e")
            .env("BOARD_DATABASE_SSLMODE", "disable")
            .env("BOARD_DATABASE_CA_FILE", "/sentinel/ca-path-4d2a.pem")
            .env("BOARD_DATABASE_OWNER_URL", &url)
            .env("BOARD_DATABASE_OWNER_URL_FILE", "/sentinel/url-path-6b3c");
        let (code, stdout, stderr) = finished(command).await?;
        assert_eq!((code, stderr.as_str()), (Some(0), ""));
        for name in [
            "--database-schema",
            "--database-sslmode",
            "--database-ca-file",
            "BOARD_DATABASE_SCHEMA",
        ] {
            assert!(stdout.contains(name), "{args:?}: help lacks {name}");
        }
        for value in [
            "sentinel_schema_9f1e",
            "/sentinel/ca-path-4d2a.pem",
            "/sentinel/url-path-6b3c",
            "BOARD_DATABASE_SSLMODE=",
            SENTINEL_USER,
            SENTINEL_PASSWORD,
            SENTINEL_DATABASE,
        ] {
            assert!(!stdout.contains(value), "{args:?}: help shows a value");
        }
    }
    Ok(())
}

/// Both forms of root help show variable names without values.
#[tokio::test]
async fn the_root_help_shows_no_environment_value() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-root-help-")
        .tempdir_in("/tmp")?;
    let url = sentinel_url(closed_port()?);
    for args in [["--help"], ["help"]] {
        let mut command = migrate_command(home.path());
        command
            .args(args)
            .env("BOARD_FLEET_BIN", "help-marker")
            .env("BOARD_STORE", &url)
            .env("BOARD_DATABASE_STORE_ID", &url);
        let (code, stdout, stderr) = finished(command).await?;
        assert_eq!((code, stderr.as_str()), (Some(0), ""));
        for field in stdout.split("[env: ").skip(1) {
            let (name, _) = field
                .split_once(']')
                .ok_or("incomplete environment field")?;
            assert!(!name.contains('='), "help shows an environment value");
        }
        for name in [
            "--store",
            "BOARD_STORE",
            "BOARD_DATABASE_STORE_ID",
            "BOARD_FLEET_BIN",
        ] {
            assert!(stdout.contains(name), "{args:?}: help lacks {name}");
        }
        for value in [
            "help-marker",
            SENTINEL_USER,
            SENTINEL_PASSWORD,
            SENTINEL_HOST,
            "BOARD_STORE=",
        ] {
            assert!(!stdout.contains(value), "{args:?}: help shows a value");
        }
    }
    Ok(())
}

/// A SQLite start reads no PostgreSQL option: a bad TLS mode and a bad
/// store id in the environment do not stop it, and a URL in the store
/// id variable shows in no output.
#[tokio::test]
async fn a_sqlite_start_ignores_the_postgres_variables() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-sqlite-vars-")
        .tempdir_in("/tmp")?;
    let log = home.path().join("daemon.log");
    let mut command = migrate_command(home.path());
    command
        .args(["--http-addr", "127.0.0.1:0", "--log", "trace"])
        .env("BOARD_DATABASE_SSLMODE", "bogus")
        .env("BOARD_DATABASE_STORE_ID", sentinel_url(closed_port()?))
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .env_remove("FLEET_SESSION_ID")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log)?);
    let mut child = command.spawn()?;
    ready(home.path(), &mut child).await?;
    child.kill().await?;
    let output = std::fs::read_to_string(&log)?;
    for part in [
        SENTINEL_USER,
        SENTINEL_PASSWORD,
        SENTINEL_HOST,
        SENTINEL_DATABASE,
    ] {
        assert!(!output.contains(part), "the log has a URL part");
    }
    Ok(())
}

/// Security boundary: a PostgreSQL start that its checks refuse exits 2
/// with a fixed text that names a variable and never a value, reads no
/// part of the data root and leaves no run directory file.
#[tokio::test]
async fn a_refused_postgres_preflight_prints_a_fixed_text() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-preflight-")
        .tempdir_in("/tmp")?;
    let url = sentinel_url(closed_port()?);
    let two_hosts = format!(
        "postgresql://{SENTINEL_USER}:{SENTINEL_PASSWORD}@{SENTINEL_HOST},b-{SENTINEL_HOST}/{SENTINEL_DATABASE}"
    );
    let schema = ["--database-schema", "workspace"];
    let (no_schema, mode, id, multi) = (
        "boardd: the workspace schema is not set; pass --database-schema NAME or set BOARD_DATABASE_SCHEMA",
        "boardd: --database-sslmode (BOARD_DATABASE_SSLMODE) must be verify-full or disable",
        "boardd: --database-store-id (BOARD_DATABASE_STORE_ID) is not a valid store id",
        "boardd: the database URL names more than one host; name one server (docs/postgres.md)",
    );
    // (arguments, variable, expected stderr line)
    let cases: Vec<(Vec<&str>, (&str, &str), &str)> = vec![
        (vec![], ("X", "x"), no_schema),
        (
            schema.to_vec(),
            ("BOARD_DATABASE_SSLMODE", "sentinel-mode-4f2a"),
            mode,
        ),
        (schema.to_vec(), ("BOARD_DATABASE_STORE_ID", &url), id),
        (
            [&schema[..], &["--database-store-id", &url]].concat(),
            ("X", "x"),
            id,
        ),
        (schema.to_vec(), ("BOARD_DATABASE_URL", &two_hosts), multi),
    ];
    for (row, (args, (name, value), expected)) in cases.into_iter().enumerate() {
        let mut command = migrate_command(home.path());
        command
            .args(["--store", "postgres"])
            .args(args)
            .env(name, value);
        let (code, stdout, stderr) = finished(command).await?;
        assert!(code == Some(2) && stdout.is_empty(), "row {row}: exit");
        // A fleet session adds a `daemon.fleet_env_removed` log line.
        assert!(stderr.lines().last() == Some(expected), "row {row}: text");
        for part in [
            SENTINEL_USER,
            SENTINEL_PASSWORD,
            SENTINEL_HOST,
            "sentinel-mode-4f2a",
        ] {
            assert!(!stderr.contains(part), "row {row}: the text has a value");
        }
        assert!(!home.path().join("run").exists(), "row {row}: run dir");
    }
    // `migrate` takes the same refusal.
    let mut command = migrate_command(home.path());
    command
        .args(["migrate", "--database-schema", "workspace"])
        .env("BOARD_DATABASE_OWNER_URL", &two_hosts);
    let (code, stdout, stderr) = finished(command).await?;
    assert!(code == Some(2) && stdout.is_empty(), "migrate: exit");
    assert!(stderr == format!("{multi}\n"), "migrate: text");
    Ok(())
}

/// A failed PostgreSQL start prints a fixed text and no connection details.
#[tokio::test]
async fn connection_failures_have_fixed_text() -> TestResult {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    const UNREACHABLE: &str = "boardd: PostgreSQL server is unreachable";
    const AUTHENTICATION: &str = "boardd: PostgreSQL authentication failed";
    const DATABASE: &str = "boardd: could not open the database: connection, authentication or server error; check the runtime URL, the role and the network";
    const SCHEMA: &str = "sentinel_schema";
    let home = tempfile::Builder::new().prefix("fb-pg-log-").tempdir()?;
    let mut missing = Vec::new();
    for (response, expected) in [
        (Some("tls_off"), DATABASE),
        (Some("password"), DATABASE),
        (None, UNREACHABLE),
        (Some(""), UNREACHABLE),
        (Some("tls_close"), UNREACHABLE),
        (Some("tls"), UNREACHABLE),
        (Some("28P01"), AUTHENTICATION),
        (Some("migrate:28P01"), AUTHENTICATION),
        (Some("28000"), AUTHENTICATION),
        (Some("3D000"), DATABASE),
        (Some("57P03"), DATABASE),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (url, mode) = if matches!(response, Some("tls" | "tls_off" | "tls_close")) {
            (
                format!("{}&connect_timeout=1", sentinel_url(port)),
                "verify-full",
            )
        } else if response == Some("password") {
            (
                format!(
                    "postgresql://{SENTINEL_USER}@127.0.0.1:{port}/{SENTINEL_DATABASE}?connect_timeout=1"
                ),
                "disable",
            )
        } else {
            (
                format!(
                    "postgresql://{SENTINEL_USER}:{SENTINEL_PASSWORD}@127.0.0.1:{port}/{SENTINEL_DATABASE}?connect_timeout=1"
                ),
                "disable",
            )
        };
        let listener = response.map(|response| (listener, response));
        let server = async move {
            let Some((listener, response)) = listener else {
                return Ok(());
            };
            let (mut socket, _) = listener.accept().await?;
            let size = socket.read_u32().await?.saturating_sub(4);
            tokio::io::copy(
                &mut (&mut socket).take(u64::from(size)),
                &mut tokio::io::sink(),
            )
            .await?;
            match response {
                "" => {
                    tokio::io::copy(&mut socket, &mut tokio::io::sink()).await?;
                }
                "tls" => {
                    socket.write_all(b"S").await?;
                    socket.read_u8().await?;
                }
                "tls_off" => socket.write_all(b"N").await?,
                "tls_close" => (),
                "password" => socket.write_all(b"R\0\0\0\x08\0\0\0\x03").await?,
                code => {
                    let code = code.strip_prefix("migrate:").unwrap_or(code);
                    let payload = format!("SFATAL\0C{code}\0M{SENTINEL_USER} {SCHEMA}\0\0");
                    socket.write_u8(b'E').await?;
                    socket.write_u32(u32::try_from(payload.len())? + 4).await?;
                    socket.write_all(payload.as_bytes()).await?;
                }
            }
            socket.shutdown().await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let mut command = migrate_command(home.path());
        command.args(["--log", "trace"]);
        if response == Some("migrate:28P01") {
            command.arg("migrate").env("BOARD_DATABASE_OWNER_URL", &url);
        } else {
            command
                .args(["--store", "postgres"])
                .env("BOARD_DATABASE_URL", &url);
        }
        command
            .args(["--database-schema", SCHEMA, "--database-sslmode", mode])
            .env("BOARD_EXIT_WITH_PID", std::process::id().to_string());
        let (reply, result) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(10), server),
            finished(command)
        );
        reply??;
        let (code, stdout, stderr) = result?;
        assert!(code == Some(1) && stdout.is_empty(), "{response:?}: exit");
        if response == Some("tls") {
            assert!(has_line(&stderr, "boardd: TLS: the TLS handshake failed"));
        }
        for part in [
            SENTINEL_USER,
            SENTINEL_PASSWORD,
            SENTINEL_HOST,
            SENTINEL_DATABASE,
            SCHEMA,
            "127.0.0.1",
        ]
        .into_iter()
        .chain([format!(":{port}").as_str()])
        {
            assert!(!stderr.contains(part), "{response:?}: connection details");
        }
        if !has_line(&stderr, expected) {
            missing.push((response, expected));
        }
    }
    assert!(missing.is_empty(), "missing refusal lines: {missing:?}");
    Ok(())
}

#[tokio::test]
#[ignore = "needs the PostgreSQL TLS server and its other CA file"]
async fn start_reports_an_untrusted_postgres_certificate() -> TestResult {
    let url = std::env::var("BOARD_TEST_POSTGRES_TLS_URL")?;
    checked_destination(&url)?;
    let ca = std::env::var_os("BOARD_TEST_POSTGRES_WRONG_CA_FILE")
        .ok_or("BOARD_TEST_POSTGRES_WRONG_CA_FILE is not set")?;
    let home = tempfile::tempdir()?;
    let mut command = migrate_command(home.path());
    command
        .args(["--store", "postgres", "--database-schema", "workspace"])
        .arg("--database-ca-file")
        .arg(ca)
        .env("BOARD_DATABASE_URL", url)
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string());
    let (code, stdout, stderr) = finished(command).await?;
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    assert!(has_line(
        &stderr,
        "boardd: could not open the database: connection, authentication or server error; check the runtime URL, the role and the network"
    ));
    assert!(has_line(
        &stderr,
        "boardd: TLS: the server certificate is not trusted; check --database-ca-file"
    ));
    Ok(())
}

/// Security boundary: the URL file of `migrate` is opened and then checked.
/// A group or other permission bit, a missing path, a directory, a file over
/// 4,097 bytes, both variables and neither variable are refused with a fixed
/// text that names the variable and never the path. A 0400 or 0600 file, also
/// through a symbolic link, passes the check (the run then fails to connect).
#[tokio::test]
async fn a_migrate_url_file_must_be_private_and_small() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::Builder::new()
        .prefix("fb-migrate-file-")
        .tempdir_in("/tmp")?;
    let links = tempfile::Builder::new()
        .prefix("fb-migrate-link-")
        .tempdir_in("/tmp")?;
    let url = format!("{}\n", sentinel_url(closed_port()?));
    let write = |name: &str, bytes: &[u8], mode: u32| -> TestResult<PathBuf> {
        let path = home.path().join(name);
        write_private(&path, bytes)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        Ok(path)
    };
    let run = |file: Option<&Path>, value: Option<&str>| {
        let mut command = migrate_command(home.path());
        command.args(["migrate", "--database-schema", "workspace"]);
        if let Some(file) = file {
            command.env("BOARD_DATABASE_OWNER_URL_FILE", file);
        }
        if let Some(value) = value {
            command.env("BOARD_DATABASE_OWNER_URL", value);
        }
        finished(command)
    };
    let name = "BOARD_DATABASE_OWNER_URL_FILE";
    let big = vec![b'x'; 5000];
    let refused = [
        (
            write("open.url", url.as_bytes(), 0o644)?,
            "the file must not be accessible by group or others (chmod 600)",
        ),
        (
            write("group.url", url.as_bytes(), 0o640)?,
            "the file must not be accessible by group or others (chmod 600)",
        ),
        (
            write("other.url", url.as_bytes(), 0o604)?,
            "the file must not be accessible by group or others (chmod 600)",
        ),
        (
            write("big.url", &big, 0o600)?,
            "the file is longer than 4097 bytes",
        ),
        (home.path().join("missing.url"), "the file was not found"),
        (home.path().to_path_buf(), "the path is not a regular file"),
    ];
    for (path, text) in refused {
        let (code, stdout, stderr) = run(Some(&path), None).await?;
        assert_eq!((code, stdout.as_str()), (Some(2), ""));
        assert_eq!(stderr, format!("boardd: {name}: {text}\n"));
    }
    // A named pipe with no writer, and a link to one, fail with no
    // wait.
    let fifo = home.path().join("pipe.url");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600))?;
    let fifo_link = links.path().join("pipe-link.url");
    std::os::unix::fs::symlink(&fifo, &fifo_link)?;
    for path in [&fifo, &fifo_link] {
        let (code, stdout, stderr) =
            tokio::time::timeout(Duration::from_secs(15), run(Some(path), None))
                .await
                .map_err(|_| "a named pipe as the URL file hangs the command")??;
        assert_eq!((code, stdout.as_str()), (Some(2), ""));
        assert_eq!(
            stderr,
            format!("boardd: {name}: the path is not a regular file\n")
        );
    }
    // The same for the CA file.
    for path in [&fifo, &fifo_link] {
        let mut command = migrate_command(home.path());
        command
            .args(["migrate", "--database-schema", "workspace"])
            .arg("--database-ca-file")
            .arg(path)
            .env("BOARD_DATABASE_OWNER_URL", url.trim_end());
        let (code, stdout, stderr) =
            tokio::time::timeout(Duration::from_secs(15), finished(command))
                .await
                .map_err(|_| "a named pipe as the CA file hangs the command")??;
        assert_eq!((code, stdout.as_str()), (Some(2), ""));
        assert_eq!(stderr, "boardd: the CA file is not readable\n");
    }
    let (code, _, stderr) =
        run(Some(&write("both.url", url.as_bytes(), 0o600)?), Some("x")).await?;
    assert_eq!(code, Some(2));
    assert_eq!(
        stderr,
        "boardd: BOARD_DATABASE_OWNER_URL and BOARD_DATABASE_OWNER_URL_FILE are both set; set only one\n"
    );
    let (code, _, stderr) = run(None, None).await?;
    assert_eq!(code, Some(2));
    assert_eq!(
        stderr,
        "boardd: the database URL is not set; set BOARD_DATABASE_OWNER_URL_FILE or BOARD_DATABASE_OWNER_URL\n"
    );
    for mode in [0o400, 0o600] {
        let file = write(&format!("ok{mode:o}.url"), url.as_bytes(), mode)?;
        let link = links.path().join(format!("link{mode:o}.url"));
        std::os::unix::fs::symlink(&file, &link)?;
        for path in [&file, &link] {
            let (code, stdout, stderr) = run(Some(path), None).await?;
            assert_eq!(code, Some(1), "mode {mode:o}: the file passes the check");
            assert_eq!(
                (stdout.as_str(), stderr.as_str()),
                ("", "boardd: PostgreSQL server is unreachable\n")
            );
        }
    }
    Ok(())
}

/// Parses `server` and accepts it only when every host is a loopback IP
/// address or a Unix socket path, and every `hostaddr` is a loopback
/// address. No socket is opened. Errors are fixed text with no part of
/// the URL.
fn checked_destination(server: &str) -> TestResult<postgres::Config> {
    use postgres::config::Host;
    let config: postgres::Config = server
        .parse()
        .map_err(|_| "the test server URL is not valid")?;
    let local = |host: &Host| match host {
        Host::Tcp(name) => name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        Host::Unix(_) => true,
    };
    if config.get_hosts().is_empty()
        || !config.get_hosts().iter().all(local)
        || !config
            .get_hostaddrs()
            .iter()
            .all(std::net::IpAddr::is_loopback)
    {
        return Err("the test server must be a loopback IP address or a Unix socket".into());
    }
    Ok(config)
}

/// Percent-encodes every byte that is not unreserved. The unreserved
/// bytes are `A-Z a-z 0-9 - . _ ~`.
fn percent_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            text.push(char::from(*byte));
        } else {
            let _ = write!(text, "%{byte:02X}");
        }
        text
    })
}

/// The operator runbook. Its first SQL block makes the roles and schema.
const RUNBOOK: &str = include_str!("../../../docs/postgres.md");

fn runbook_setup_sql(schema: &str, owner: &str, runtime: &str) -> TestResult<String> {
    let block = RUNBOOK
        .split("```sql\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .ok_or("the runbook has no such SQL block")?;
    Ok(block
        .replace("SCHEMA SCHEMA", &format!("SCHEMA {schema}"))
        .replace("SCHEMA.", &format!("{schema}."))
        .replace("OWNER", owner)
        .replace("RUNTIME", runtime))
}

/// A disposable workspace on the server of `BOARD_TEST_POSTGRES_URL`: the
/// schema, its empty lock table, the owner role and the runtime role
/// come from the runbook SQL. Dropped with the guard.
struct LiveWorkspace {
    admin: postgres::Client,
    schema: String,
    owner: String,
    runtime: String,
    /// The owner URL.
    url: String,
    /// The runtime URL.
    runtime_url: String,
}

impl LiveWorkspace {
    /// Makes the workspace on `server`. The server must be a loopback
    /// IP address or a Unix socket: the check runs before any connect.
    /// Every error is fixed text, with no part of the URL and no driver
    /// text.
    fn new(server: &str) -> TestResult<Self> {
        use postgres::config::Host;
        let config = checked_destination(server)?;
        let (Some(host), Some(port)) = (config.get_hosts().first(), config.get_ports().first())
        else {
            return Err("the test server URL needs a host and a port".into());
        };
        let host = match host {
            Host::Tcp(name) => name.clone(),
            Host::Unix(path) => {
                use std::os::unix::ffi::OsStrExt as _;
                percent_encode(path.as_os_str().as_bytes())
            }
        };
        let setup = "could not set up the test workspace";
        let mut admin = postgres::Client::connect(server, postgres::NoTls)
            .map_err(|_| "could not connect to the test server")?;
        let database: String = admin
            .query_one("SELECT pg_catalog.current_database()::text", &[])
            .and_then(|row| row.try_get(0))
            .map_err(|_| setup)?;
        let schema = format!("fbt_boardd_{}_{}", std::process::id(), unique_nanos());
        let (owner, runtime) = (format!("{schema}_own"), format!("{schema}_rt"));
        admin
            .batch_execute(&runbook_setup_sql(&schema, &owner, &runtime)?)
            .map_err(|_| setup)?;
        let url = |role: &str| format!("postgresql://{role}@{host}:{port}/{database}");
        Ok(Self {
            admin,
            url: url(&owner),
            runtime_url: url(&runtime),
            schema,
            owner,
            runtime,
        })
    }

    /// Prints the grants with the runbook command and applies them as the owner.
    fn grant_runtime(&mut self) -> TestResult {
        let home = tempfile::tempdir()?;
        let mut command = migrate_command(home.path());
        command.args([
            "migrate",
            "--database-schema",
            &self.schema,
            "--print-grants",
            &self.runtime,
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (code, grants, stderr) = runtime.block_on(finished(command))?;
        assert_eq!((code, stderr.as_str()), (Some(0), ""));
        self.admin
            .batch_execute(&format!("SET ROLE {}; {grants} RESET ROLE;", self.owner))
            .map_err(|_| "could not grant the runtime role its privileges")?;
        Ok(())
    }
}

impl Drop for LiveWorkspace {
    fn drop(&mut self) {
        let _ = self.admin.batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {} CASCADE; DROP OWNED BY {}, {}; \
             DROP ROLE IF EXISTS {}; DROP ROLE IF EXISTS {}",
            self.schema, self.owner, self.runtime, self.owner, self.runtime
        ));
    }
}

/// Whether the `meta` table of `schema` exists, read as the
/// administrator.
fn meta_exists(admin: &mut postgres::Client, schema: &str) -> TestResult<bool> {
    let row = admin.query_one(
        &format!("SELECT pg_catalog.to_regclass('{schema}.meta') IS NOT NULL"),
        &[],
    )?;
    Ok(row.try_get(0)?)
}

/// The live fixture connects only to a loopback IP address or a Unix
/// socket: a host name (`localhost` too) or another address is refused
/// before any connect. Its errors are fixed text with no part of the
/// URL and no port.
#[test]
fn the_live_fixture_checks_the_server_before_connecting() -> TestResult {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let closed = closed_port()?;
    let refused = "the test server must be a loopback IP address or a Unix socket";
    let parts = [
        SENTINEL_USER,
        SENTINEL_PASSWORD,
        SENTINEL_DATABASE,
        SENTINEL_HOST,
        "192.0.2.1",
    ];
    let cases = [
        ("localhost", port, refused),
        (SENTINEL_HOST, port, refused),
        ("192.0.2.1", port, refused),
        ("127.0.0.1", closed, "could not connect to the test server"),
    ];
    for (host, port, expected) in cases {
        let url = format!(
            "postgresql://{SENTINEL_USER}:{SENTINEL_PASSWORD}@{host}:{port}/{SENTINEL_DATABASE}?connect_timeout=1"
        );
        let Err(error) = LiveWorkspace::new(&url) else {
            return Err("the fixture opened a server it must refuse".into());
        };
        let text = format!("{error} {error:?}");
        assert_eq!(error.to_string(), expected, "{host}");
        for part in parts {
            assert!(!text.contains(part), "{host}: the error holds a URL part");
        }
        assert!(
            !text.contains(&port.to_string()),
            "{host}: the error holds the port"
        );
    }
    let Err(error) = LiveWorkspace::new("not a database url") else {
        return Err("the fixture opened a text that is no URL".into());
    };
    assert_eq!(error.to_string(), "the test server URL is not valid");
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the fixture connected to a host it must refuse"
    );
    Ok(())
}

/// The destination check, with no listener and no socket. Loopback
/// IPv4, loopback IPv6 and a Unix socket path pass. A host name,
/// another IP address, a `hostaddr` that is not loopback (the host is)
/// and a text that is no URL are refused with fixed text.
#[test]
fn the_destination_check_accepts_only_loopback_and_unix_sockets() -> TestResult {
    let refused = "the test server must be a loopback IP address or a Unix socket";
    let cases = [
        ("postgresql://u@127.0.0.1:5432/db", None),
        ("postgresql://u@[::1]:5432/db", None),
        ("postgresql://u@%2Ftmp%2Fa:5432/db", None),
        ("postgresql://u@localhost:5432/db", Some(refused)),
        ("postgresql://u@192.0.2.1:5432/db", Some(refused)),
        (
            "postgresql://u@127.0.0.1:5432/db?hostaddr=192.0.2.1",
            Some(refused),
        ),
        (
            "not a database url",
            Some("the test server URL is not valid"),
        ),
    ];
    for (url, expected) in cases {
        match (checked_destination(url), expected) {
            (Ok(_), None) => {}
            (Err(error), Some(text)) => assert_eq!(error.to_string(), text, "{url}"),
            _ => return Err(format!("wrong answer for {url}").into()),
        }
    }
    Ok(())
}

/// The socket path in the fixture URL: every byte that is not
/// unreserved is percent-encoded (a space and a percent sign too). The
/// encoded path parses back to the same Unix socket path.
#[test]
fn a_socket_path_is_percent_encoded_in_the_fixture_url() -> TestResult {
    use postgres::config::Host;
    let path = "/tmp/a b%c";
    assert_eq!(percent_encode(path.as_bytes()), "%2Ftmp%2Fa%20b%25c");
    let url = format!("postgresql://u@{}:5432/db", percent_encode(path.as_bytes()));
    let config = checked_destination(&url)?;
    assert!(
        matches!(config.get_hosts(), [Host::Unix(found)] if found == Path::new(path)),
        "the encoded path does not parse back"
    );
    Ok(())
}

fn unique_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos())
}

/// A live `boardd migrate` against a disposable PostgreSQL server (the
/// `postgres` CI job runs it with `--ignored`; the `rust` job has no server).
/// The owner URL comes from a 0600 file behind a symbolic link, with a line
/// end. A workspace lock that a session has taken exits 3 before the
/// first run, and the schema has no `meta` table. Then the first run
/// creates the schema, the second finds it current with the same store
/// id, a lock that a session has taken exits 3 again, and a schema that
/// does not exist exits 4.
#[test]
#[ignore = "needs BOARD_TEST_POSTGRES_URL; the postgres CI job runs it"]
fn boardd_migrate_creates_then_finds_the_schema_current() -> TestResult {
    let server = std::env::var("BOARD_TEST_POSTGRES_URL")
        .map_err(|_| "BOARD_TEST_POSTGRES_URL is not set")?;
    let mut workspace = LiveWorkspace::new(&server)?;
    let home = tempfile::Builder::new()
        .prefix("fb-migrate-live-")
        .tempdir_in("/tmp")?;
    let file = home.path().join("owner.url");
    write_private(&file, format!("{}\n", workspace.url).as_bytes())?;
    let link = home.path().join("owner-link.url");
    std::os::unix::fs::symlink(&file, &link)?;
    // The synchronous PostgreSQL client above needs no runtime around it.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let run = |schema: &str| {
        let mut command = migrate_command(home.path());
        command
            .args(["migrate", "--database-schema", schema])
            .args(["--database-sslmode", "disable"])
            .env("BOARD_DATABASE_OWNER_URL_FILE", &link);
        runtime.block_on(finished(command))
    };
    let version = board_store_postgres::CURRENT_VERSION;
    let warning = "boardd: warning: database TLS is off (loopback only)\n";
    let busy = format!("{warning}boardd: a boardd is serving this workspace; stop it first\n");
    // A holder of the workspace lock stops the first migration before
    // any step: the schema has no `meta` table. The migration runs when
    // the holder releases the lock.
    let holder = board_store_postgres::Endpoint::new(
        &workspace.url,
        board_store_postgres::TlsMode::Disable,
        None,
    )?;
    let lock = holder.lock_workspace(&workspace.schema)?;
    let (code, stdout, stderr) = run(&workspace.schema)?;
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (Some(3), "", busy.as_str())
    );
    assert!(!meta_exists(&mut workspace.admin, &workspace.schema)?);
    runtime.block_on(lock.release());
    let (code, first, stderr) = run(&workspace.schema)?;
    assert_eq!(code, Some(0));
    assert!(
        stderr.contains("database TLS is off"),
        "TLS warning: {stderr}"
    );
    let fence_warn = "writers built before the per-write schema check";
    assert!(stderr.contains(fence_warn), "fence warning: {stderr}");
    let mut lines = first.lines();
    assert_eq!(
        lines.next(),
        Some(format!("schema: {}", workspace.schema).as_str())
    );
    let store_id = lines
        .next()
        .and_then(|line| line.strip_prefix("store_id: dbs_"));
    assert!(store_id.is_some_and(|id| !id.is_empty()), "store_id line");
    assert_eq!(
        lines.next(),
        Some(format!("version: 0 -> {version} (created)").as_str())
    );
    assert_eq!(lines.next(), None);
    assert!(meta_exists(&mut workspace.admin, &workspace.schema)?);
    let (code, second, stderr) = run(&workspace.schema)?;
    assert_eq!(code, Some(0));
    assert!(
        stderr.contains("database TLS is off"),
        "TLS warning: {stderr}"
    );
    assert!(stderr.contains(fence_warn), "fence warning: {stderr}");
    assert_eq!(
        second,
        first.replace(
            &format!("version: 0 -> {version} (created)"),
            &format!("version: {version} -> {version} (already current)")
        )
    );
    // A holder of the workspace lock stops a migration of a current
    // schema with exit 3 too.
    let lock = holder.lock_workspace(&workspace.schema)?;
    let (code, stdout, stderr) = run(&workspace.schema)?;
    assert_eq!(
        (code, stdout.as_str(), stderr.as_str()),
        (Some(3), "", busy.as_str())
    );
    runtime.block_on(lock.release());
    let (code, _, _) = run(&workspace.schema)?;
    assert_eq!(code, Some(0));
    let (code, stdout, stderr) = run("fbt_boardd_no_such_schema")?;
    assert_eq!((code, stdout.as_str()), (Some(4), ""));
    assert!(stderr.contains(fence_warn), "fence warning: {stderr}");
    assert_eq!(
        stderr,
        format!(
            "{warning}\
             boardd: warning: writers built before the per-write schema check \
             (first release 0.1.0; pre-change unreleased 0.1.0 builds are not \
             fenced) must stop before migrating\n\
             boardd: the workspace schema does not exist\n"
        )
    );
    Ok(())
}

/// `boardd --store postgres` for the live workspace of `schema`,
/// with the runtime URL in `url_file`. The caller sets the output
/// streams.
fn postgres_command(home: &Path, schema: &str, url_file: &Path) -> Command {
    let mut command = migrate_command(home);
    command
        .args(["--http-addr", "127.0.0.1:0", "--store", "postgres"])
        .args(["--database-schema", schema, "--database-sslmode", "disable"])
        .env("BOARD_DATABASE_URL_FILE", url_file)
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .env_remove("FLEET_SESSION_ID");
    command
}

fn migrate_live_workspace(
    workspace: &mut LiveWorkspace,
    home: &Path,
    runtime: &tokio::runtime::Runtime,
) -> TestResult<PathBuf> {
    let owner_file = home.join("owner.url");
    let runtime_file = home.join("runtime.url");
    write_private(&owner_file, workspace.url.as_bytes())?;
    write_private(&runtime_file, workspace.runtime_url.as_bytes())?;
    let mut command = migrate_command(home);
    command
        .args(["migrate", "--database-schema", &workspace.schema])
        .args(["--database-sslmode", "disable"])
        .env("BOARD_DATABASE_OWNER_URL_FILE", &owner_file);
    assert_eq!(runtime.block_on(finished(command))?.0, Some(0));
    workspace.grant_runtime()?;
    Ok(runtime_file)
}

/// Waits until the server has no session of the runtime role: the workspace
/// lock of the last start is then free.
fn wait_for_no_session(workspace: &mut LiveWorkspace) -> TestResult {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let query = "SELECT count(*) FROM pg_stat_activity WHERE usename = $1";
    while workspace
        .admin
        .query_one(query, &[&workspace.runtime])?
        .try_get::<_, i64>(0)?
        != 0
    {
        assert!(
            std::time::Instant::now() < deadline,
            "a runtime session stays"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
#[ignore = "needs BOARD_TEST_POSTGRES_URL; the postgres CI job runs it"]
fn boardd_reports_postgres_start_refusals() -> TestResult {
    let server = std::env::var("BOARD_TEST_POSTGRES_URL")
        .map_err(|_| "BOARD_TEST_POSTGRES_URL is not set")?;
    let mut workspace = LiveWorkspace::new(&server)?;
    let home = tempfile::tempdir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let runtime_file = migrate_live_workspace(&mut workspace, home.path(), &runtime)?;
    let name = workspace.schema.clone();
    let schema = name.as_str();
    let start = |schema: &str, file: &Path| {
        let mut command = postgres_command(home.path(), schema, file);
        command.args(["--log", "info"]);
        runtime.block_on(finished(command))
    };
    let check = |case, (code, stdout, stderr): (Option<i32>, String, String), expected, line| {
        assert_eq!(code, Some(expected), "{case}: exit code");
        assert!(stdout.is_empty(), "{case}: standard output");
        assert!(has_line(&stderr, line), "{case}: refusal text");
        assert!(
            stderr
                .lines()
                .any(|line| line.contains("phase=\"store_open\"")),
            "{case}: no store open phase"
        );
        assert!(
            !home.path().join("run/starting").exists(),
            "{case}: startup record"
        );
        assert!(
            !home.path().join("run/daemon.json").exists(),
            "{case}: discovery record"
        );
    };

    check(
        "missing schema",
        start(&format!("{schema}_missing"), &runtime_file)?,
        4,
        "boardd: the workspace schema does not exist; check --database-schema, or create it as in docs/postgres.md",
    );

    wait_for_no_session(&mut workspace)?;

    // The encoding check runs when the store opens. The lock session
    // accepts this database.
    let latin_file = home.path().join("latin.url");
    let (server_url, _) = workspace
        .runtime_url
        .rsplit_once('/')
        .ok_or("no database in URL")?;
    write_private(&latin_file, format!("{server_url}/{schema}").as_bytes())?;
    workspace.admin.batch_execute(&format!(
        "CREATE DATABASE {schema} TEMPLATE template0 ENCODING 'LATIN1' \
         LC_COLLATE 'C' LC_CTYPE 'C' LOCALE_PROVIDER libc"
    ))?;
    let result = start(schema, &latin_file);
    workspace
        .admin
        .batch_execute(&format!("DROP DATABASE {schema}"))?;
    check(
        "database encoding",
        result?,
        1,
        "boardd: the database encoding must be UTF8",
    );

    wait_for_no_session(&mut workspace)?;
    let mut blocker = workspace.admin.transaction()?;
    blocker.batch_execute(&format!(
        "LOCK TABLE {schema}.meta IN ACCESS EXCLUSIVE MODE"
    ))?;
    let result = start(schema, &runtime_file);
    blocker.rollback()?;
    check(
        "lock timeout",
        result?,
        1,
        "boardd: a lock wait timed out (a migration may be running); start boardd again",
    );

    wait_for_no_session(&mut workspace)?;
    workspace.admin.batch_execute(&format!(
        "REVOKE SELECT ON {schema}.meta FROM {}",
        workspace.runtime
    ))?;
    check(
        "missing table privilege",
        start(schema, &runtime_file)?,
        4,
        "boardd: the runtime role has no access to the workspace; see the grants in docs/postgres.md",
    );
    Ok(())
}

#[test]
#[ignore = "needs BOARD_TEST_POSTGRES_URL; the postgres CI job runs it"]
fn boardd_exits_1_at_the_postgres_close_deadline() -> TestResult {
    use std::io::Write as _;
    use tokio::io::AsyncBufReadExt as _;

    let server = std::env::var("BOARD_TEST_POSTGRES_URL")
        .map_err(|_| "BOARD_TEST_POSTGRES_URL is not set")?;
    let mut workspace = LiveWorkspace::new(&server)?;
    let home = tempfile::tempdir()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let runtime_file = migrate_live_workspace(&mut workspace, home.path(), &runtime)?;
    let (mut child, mut logs, info, token) = runtime.block_on(async {
        let mut command = postgres_command(home.path(), &workspace.schema, &runtime_file);
        command.args(["--log", "info"]).stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let stderr = child.stderr.take().ok_or("no daemon log")?;
        let mut logs = tokio::io::BufReader::new(stderr).lines();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(line) = logs.next_line().await? {
                if line.contains("daemon.ready") {
                    return Ok(());
                }
            }
            Err(std::io::Error::other("no readiness line"))
        })
        .await??;
        let info: DaemonInfo =
            serde_json::from_slice(&std::fs::read(home.path().join("run/daemon.json"))?)?;
        let agent = rpc(
            &info.socket,
            json!({"method":"register_agent","params":{"name":"reader","kind":"human"}}),
        )
        .await?;
        let token = agent["result"]["token"].as_str().ok_or("no agent token")?;
        TestResult::Ok((child, logs, info, token.to_owned()))
    })?;

    // The table lock blocks the read after authentication.
    let mut blocker = checked_destination(&server)?.connect(postgres::NoTls)?;
    let mut lock = blocker.transaction()?;
    lock.batch_execute(&format!(
        "LOCK TABLE {}.boards IN ACCESS EXCLUSIVE MODE",
        workspace.schema
    ))?;
    let blocker_pid: i32 = lock.query_one("SELECT pg_backend_pid()", &[])?.try_get(0)?;
    let mut stream = std::os::unix::net::UnixStream::connect(&info.socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let body = r#"{"method":"list_boards","params":{}}"#;
    write!(
        stream,
        "POST /api/v1/rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut sessions = |closed: bool| -> TestResult {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let row = workspace.admin.query_one(
                "SELECT count(*) FILTER (WHERE blocked), count(*) FILTER (WHERE NOT blocked)
                 FROM (SELECT $1 = ANY(pg_blocking_pids(pid)) AS blocked
                       FROM pg_stat_activity WHERE usename = $2) AS sessions",
                &[&blocker_pid, &workspace.runtime],
            )?;
            let waiting: i64 = row.try_get(0)?;
            let other: i64 = row.try_get(1)?;
            if waiting == 1 && (!closed || other == 1) {
                return Ok(());
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sessions: {waiting} blocked, {other} other"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    sessions(false)?;

    // The disconnected request leaves a read in PostgreSQL. On SIGTERM,
    // close ends the other store sessions and waits for that read.
    drop(stream);
    let signalled = std::time::Instant::now();
    runtime.block_on(async {
        assert!(
            Command::new("kill")
                .arg("-TERM")
                .arg(signal_target(&child, &info)?)
                .status()
                .await?
                .success()
        );
        TestResult::Ok(())
    })?;
    sessions(true)?;
    runtime.block_on(async {
        assert_eq!(exited(&mut child).await?.code(), Some(1));
        // The store gives its close 15 seconds.
        assert!(
            signalled.elapsed() >= Duration::from_secs(14),
            "the exit came before the close deadline"
        );
        let mut close_failed = false;
        while let Some(line) = logs.next_line().await? {
            close_failed |= line.ends_with(
                "daemon.close_failed: the store did not close in time; exiting with the workspace lock kept",
            );
        }
        assert!(close_failed, "no close deadline line");
        TestResult::Ok(())
    })?;
    lock.rollback()?;
    Ok(())
}

/// A live `boardd --store postgres` against a disposable PostgreSQL
/// server (the `postgres` CI job runs it with `--ignored`). The
/// runtime and owner roles and their grants come from the SQL of
/// `docs/postgres.md`. It proves the start, the first agent, the
/// gap manifest, a gap method that writes no row, no SQLite file,
/// one boardd for each schema (a second boardd exits 5, also with a
/// wrong pin, and `migrate` exits 3), a refused schema that is not
/// migrated (exit 4), no URL part in the output and a clean stop on
/// SIGTERM.
#[test]
#[ignore = "needs BOARD_TEST_POSTGRES_URL; the postgres CI job runs it"]
fn boardd_starts_on_postgres_and_one_boardd_serves_a_schema() -> TestResult {
    const INBOX_TEXT: &str = "daemon-inbox-marker-1fd3";
    let server = std::env::var("BOARD_TEST_POSTGRES_URL")
        .map_err(|_| "BOARD_TEST_POSTGRES_URL is not set")?;
    let mut workspace = LiveWorkspace::new(&server)?;
    let stale = LiveWorkspace::new(&server)?;
    let home = tempfile::Builder::new()
        .prefix("fb-pg-live-")
        .tempdir_in("/tmp")?;
    let other = tempfile::Builder::new()
        .prefix("fb-pg-other-")
        .tempdir_in("/tmp")?;
    let (owner_file, runtime_file, stale_file) = (
        home.path().join("owner.url"),
        home.path().join("runtime.url"),
        home.path().join("stale.url"),
    );
    write_private(&owner_file, workspace.url.as_bytes())?;
    write_private(&runtime_file, workspace.runtime_url.as_bytes())?;
    write_private(&stale_file, stale.runtime_url.as_bytes())?;
    // The synchronous PostgreSQL client needs no runtime around it.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let schema = workspace.schema.clone();
    let migrate = || {
        let mut command = migrate_command(home.path());
        command
            .args(["migrate", "--database-schema", &schema])
            .args(["--database-sslmode", "disable"])
            .env("BOARD_DATABASE_OWNER_URL_FILE", &owner_file);
        runtime.block_on(finished(command))
    };
    // 1. Migrate, then grant the runtime role as the runbook says.
    let (code, stdout, _) = migrate()?;
    assert_eq!(code, Some(0));
    let store_id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("store_id: "))
        .ok_or("migrate printed no store_id")?
        .to_owned();
    workspace.grant_runtime()?;
    let log = home.path().join("daemon.log");
    let held = format!(
        "boardd: another boardd is serving workspace schema \"{}\" in this database (advisory lock held); stop it first; if it stopped without a clean exit, wait for the server to end its session (docs/postgres.md)",
        workspace.schema
    );
    let mut daemon_output = String::new();
    runtime.block_on(async {
        // 2. The daemon starts on the schema.
        let mut command = postgres_command(home.path(), &schema, &runtime_file);
        command
            .args(["--log", "trace"])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log)?);
        let mut child = command.spawn()?;
        let info = ready(home.path(), &mut child).await?;
        let hello = call(&info.socket, None).await?;
        let welcome: Welcome =
            serde_json::from_slice(&hello.into_body().collect().await?.to_bytes())?;
        assert_eq!(welcome.store_id.to_string(), store_id);
        let manifest = &welcome.manifest;
        assert!(manifest.methods.iter().any(|name| name == "register_agent"));
        assert!(manifest.methods.iter().any(|name| name == "send_message"));
        assert!(manifest.methods.iter().any(|name| name == "list_attachments"));
        for name in ["query_items", "stats", "get_unified_column", "parse_filter", "facet_counts"] {
            assert!(manifest.methods.iter().any(|m| m == name), "{name}");
        }
        for name in ["stats", "board.unified_column", "query", "query.due", "query.waiting_order"] {
            assert!(manifest.has_feature(name), "{name}");
        }
        for name in ["delete_board", "delete_item", "favorite", "unfavorite", "list_favorites"] {
            assert!(manifest.has_method(name), "{name}");
        }
        assert!(!manifest.has_method("backup"));
        assert!(manifest.has_feature("wait.target_expired"));
        for name in ["inbox", "inbox.stream", "inbox.more", "inbox.hook", "inbox.delivery"] {
            assert!(manifest.has_feature(name), "{name}");
        }
        for name in ["attachments", "attachment.paths"] {
            assert!(manifest.has_feature(name), "{name}");
        }
        for name in [
            "list_thread",
            "resolve_thread",
            "reopen_thread",
            "edit_comment",
            "delete_comment",
            "list_comment_revisions",
            "purge_comment_revisions",
            "react",
            "unreact",
            "list_reactions",
        ] {
            assert!(manifest.methods.iter().any(|m| m == name), "{name}");
        }
        for name in [
            "comment.threads",
            "comment.edit",
            "comment.delete",
            "comment.reactions",
        ] {
            assert!(manifest.features.iter().any(|f| f == name), "{name}");
        }
        let reaction_names: Vec<&str> = manifest.reactions.iter().map(String::as_str).collect();
        for name in ["+1", "-1", "eyes", "check", "heart", "tada", "rocket", "thinking"] {
            assert!(reaction_names.contains(&name), "reaction {name}");
        }
        assert_eq!(reaction_names.len(), 8, "reaction count");
        assert!(manifest.has_feature("favorites.v1"));
        assert!(manifest.events.iter().any(|kind| kind == "favorites_changed"));
        assert!(!home.path().join("board.db").exists());
        // The daemon opens the local blob directory for attachments.
        assert!(home.path().join("attachments").exists());
        // 3. The first agent registers over the socket as the local
        // administrator, and the list has it.
        let registered = rpc(
            &info.socket,
            json!({"method":"register_agent","params":{"name":"first","kind":"human"}}),
        )
        .await?;
        assert_eq!(registered["ok"], json!(true), "{registered}");
        let listed = rpc(&info.socket, json!({"method":"list_agents","params":{}})).await?;
        assert!(listed.to_string().contains("\"first\""), "{listed}");
        let token = registered["result"]["token"]
            .as_str()
            .ok_or("registration token missing")?;
        let send = async |method: &str, params: Value| -> TestResult<Value> {
            as_agent(
                &info.socket,
                token,
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/rpc")
                    .header("Content-Type", "application/json"),
                serde_json::to_vec(&json!({"method":method,"params":params}))?,
            )
            .await
        };
        let parsed = send("parse_filter", json!({"text":"priority:high"})).await?;
        assert_eq!(parsed["ok"], true, "{parsed}");
        let bad_filter = send("parse_filter", json!({"text":"priority:bogus"})).await?;
        assert_eq!(bad_filter["error"]["code"], "invalid_request", "{bad_filter}");
        let board = send("create_board", json!({"slug":"stars"})).await?;
        assert_eq!(board["ok"], true);
        let task = json!({"board":"stars","kind":"task","title":"Star"});
        let created = send("create_item", task).await?;
        let item = created["result"]["item"]["id"]
            .as_str()
            .ok_or("item id missing")?;
        let facets = send(
            "facet_counts",
            json!({"boards":["stars"],"kind":"task","filter":"","property":"status"}),
        )
        .await?;
        assert_eq!(facets["ok"], true, "{facets}");
        assert_eq!(facets["result"]["total"], json!(1), "{facets}");
        for method in ["favorite", "list_favorites", "unfavorite"] {
            let reply = send(method, json!({"item":item})).await?;
            assert_eq!(reply["ok"], true, "{method}: {reply}");
            if method == "list_favorites" {
                assert_eq!(reply["result"]["items"], json!([item]));
            }
        }
        let fav_parse = send("parse_filter", json!({"text": "favorite:me"})).await?;
        assert_eq!(fav_parse["ok"], true, "parse_filter(favorite:me): {fav_parse}");
        let fav_facets = send(
            "facet_counts",
            json!({"boards":["stars"],"kind":"task","filter":"favorite:me","property":"status"}),
        )
        .await?;
        assert_eq!(fav_facets["ok"], true, "facet_counts(favorite:me): {fav_facets}");
        assert_eq!(
            fav_facets["result"]["total"],
            json!(0),
            "facet_counts(favorite:me) total: {fav_facets}"
        );
        // Direct inbox sends succeed over PostgreSQL.
        let sent = send(
            "send_message",
            json!({"recipients":["first"],"body":INBOX_TEXT}),
        )
        .await?;
        assert_eq!(sent["ok"].as_bool(), Some(true));
        // Attachment listings succeed over PostgreSQL.
        let listed = send("list_attachments", json!({"item":item})).await?;
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["result"]["items"], json!([]), "{listed}");
        // Reaction listings and comment deletes succeed over PostgreSQL
        // using the runbook's column-level redaction UPDATE grants.
        let reactions = send("list_reactions", json!({"item":item})).await?;
        assert_eq!(reactions["ok"], json!(true), "{reactions}");
        let added = send("add_comment", json!({"item":item,"body":"ephemeral"})).await?;
        assert_eq!(added["ok"], json!(true), "{added}");
        let comment_id = added["result"]["comment"]["id"]
            .as_str()
            .ok_or("comment id missing")?;
        let deleted = send("delete_comment", json!({"comment":comment_id})).await?;
        assert_eq!(deleted["ok"], json!(true), "{deleted}");
        let deleted = send("delete_item", json!({"item":item})).await?;
        assert_eq!(deleted["ok"], true, "{deleted}");
        let deleted = send("delete_board", json!({"board":"stars"})).await?;
        assert_eq!(deleted["ok"], true, "{deleted}");
        let refused = rpc(
            &info.socket,
            json!({"method":"backup","params":{"dir":home.path().join("backup")}}),
        ).await?;
        assert_eq!(refused["error"]["code"], json!("unsupported"), "{refused}");
        assert_eq!(refused["error"]["details"]["reason"], "store_unsupported");
        // 4. A second boardd, with another home, finds the lock taken.
        let command = postgres_command(other.path(), &schema, &runtime_file);
        let (code, _, stderr) = finished(command).await?;
        assert_eq!(code, Some(5));
        assert!(has_line(&stderr, held.as_str()), "the lock refusal text");
        assert!(!other.path().join("run/starting").exists());
        // A wrong pin gets the same refusal: the open refuses a pin
        // with exit 4, and the lock comes before the open.
        let mut command = postgres_command(other.path(), &schema, &runtime_file);
        command.args(["--database-store-id", &board_core::StoreId::new().to_string()]);
        let (code, _, stderr) = finished(command).await?;
        assert_eq!(code, Some(5));
        assert!(has_line(&stderr, held.as_str()), "the lock refusal text");
        assert!(!other.path().join("run/starting").exists());
        // 5. `migrate` finds the lock taken too.
        let mut command = migrate_command(other.path());
        command
            .args(["migrate", "--database-schema", &workspace.schema])
            .args(["--database-sslmode", "disable"])
            .env("BOARD_DATABASE_OWNER_URL_FILE", &owner_file);
        let (code, stdout, stderr) = finished(command).await?;
        assert_eq!((code, stdout.as_str()), (Some(3), ""));
        assert_eq!(
            stderr.lines().last(),
            Some("boardd: a boardd is serving this workspace; stop it first")
        );
        // 6. A schema that `migrate` never ran for is
        //    refused with exit 4.
        let command = postgres_command(other.path(), &stale.schema, &stale_file);
        let (code, _, stderr) = finished(command).await?;
        assert_eq!(code, Some(4));
        assert!(
            has_line(
                &stderr,
                "boardd: the workspace has no metadata: the schema name is wrong, or `boardd migrate` has not run for it"
            ),
            "the stale schema refusal text"
        );
        // 8. SIGTERM ends the daemon with exit 0 after a
        //    clean store close.
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(signal_target(&child, &info)?)
            .status()
            .await?;
        assert!(status.success());
        let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .map_err(|_| "SIGTERM shutdown deadline")??;
        assert_eq!(status.code(), Some(0));
        assert!(!home.path().join("run/daemon.json").exists());
        daemon_output = tokio::fs::read_to_string(&log).await?;
        for marker in [token, INBOX_TEXT, "executing statement", "with parameters"] {
            assert!(!daemon_output.contains(marker), "daemon log contains private data or driver output");
        }
        TestResult::Ok(())
    })?;
    // 7. No URL part is in the output of the daemon, also at
    //    `--log trace`.
    for part in [
        workspace.runtime.as_str(),
        workspace.owner.as_str(),
        "postgresql://",
    ] {
        assert!(!daemon_output.contains(part), "the log has a URL part");
    }
    for (table, expected) in [
        ("messages", 1),
        ("inbox_events", 3),
        ("favorites", 0),
        ("attachments", 0),
    ] {
        let sql = format!("SELECT count(*) FROM {}.{table}", workspace.schema);
        let rows: i64 = workspace.admin.query_one(&sql, &[])?.get(0);
        assert_eq!(rows, expected, "{table}");
    }
    let (code, _, _) = migrate()?;
    assert_eq!(code, Some(0), "migrate runs after the daemon is down");
    check_postgres_skip_log(&runtime, home.path(), &runtime_file, &mut workspace)?;
    let pg_config = checked_destination(&workspace.runtime_url)?;
    let pg_store = std::sync::Arc::new(board_store_postgres::PgStore::open(
        &pg_config,
        postgres::NoTls,
        &workspace.schema,
        None,
    )?);
    runtime.block_on(check_hosted_milestone_hidden_answers(pg_store.clone()))?;
    drop(pg_store);
    Ok(())
}

fn check_postgres_skip_log(
    runtime: &tokio::runtime::Runtime,
    home: &Path,
    runtime_file: &Path,
    workspace: &mut LiveWorkspace,
) -> TestResult {
    use board_core::{ActorRef, AgentRef, MessageBody, Timestamp, TokenDigest};
    use board_store::{SendMessage, Store, WriteCtx};

    const MESSAGE: &str = "private-message-marker-a019";
    const RECORD: &str = "private-record-marker-f74b";
    let config = checked_destination(&workspace.runtime_url)?;
    let store =
        board_store_postgres::PgStore::open(&config, postgres::NoTls, &workspace.schema, None)?;
    let (message, channel) = runtime.block_on(async {
        let ctx = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp::now(),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let new = serde_json::from_value(json!({
            "name": "skip-recipient", "kind": "agent",
            "delivery_channels": [{"kind": "exec", "argv": ["true"]}]
        }))?;
        let token_digest = TokenDigest::new([87; 32]);
        let agent = store.register_agent(&ctx, new, token_digest).await?.value;
        let sender = WriteCtx {
            actor: ActorRef::Agent {
                agent: AgentRef::from(&agent),
                token_digest,
            },
            ..ctx
        };
        let sent = store
            .send_message(
                &sender,
                SendMessage {
                    recipients: vec![agent.id],
                    subject: None,
                    body: MessageBody::parse(MESSAGE)?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        let message = sent
            .value
            .ids
            .first()
            .ok_or("message required")?
            .to_string();
        let channel = agent
            .delivery_channels
            .first()
            .ok_or("channel required")?
            .id
            .clone();
        store.close().await?;
        TestResult::Ok((message, channel))
    })?;
    let sql = format!(
        "UPDATE {}.messages SET data=$1 WHERE id=$2",
        workspace.schema
    );
    let changed = workspace
        .admin
        .execute(&sql, &[&RECORD, &message])
        .map_err(|_| "set fixture data")?;
    assert_eq!(changed, 1);
    let sql = format!(
        "SELECT seq FROM {}.deliveries WHERE message_id=$1",
        workspace.schema
    );
    let seq: i64 = workspace
        .admin
        .query_one(&sql, &[&message])
        .and_then(|row| row.try_get(0))
        .map_err(|_| "read delivery sequence")?;

    runtime.block_on(async {
        let log = home.join("skip.log");
        let mut child = postgres_command(home, &workspace.schema, runtime_file)
            .args(["--log", "trace"])
            .env("BOARD_HTTP_ADDR", "127.0.0.1:0")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log)?)
            .spawn()?;
        let info = ready(home, &mut child).await?;
        let warning = |line: &str| line.contains("delivery.claim.head_skipped");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if tokio::fs::read_to_string(&log).await?.lines().any(warning) {
                    return TestResult::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| "store warning missing from daemon log")??;
        // The worker checks the due head again on its next scheduler pass.
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let status = rpc(
            &info.socket,
            json!({"method": "daemon_status", "params": {}}),
        )
        .await?;
        assert_eq!(status["result"]["delivery_skipped"].as_u64(), Some(1));
        let signal = Command::new("kill")
            .arg("-TERM")
            .arg(signal_target(&child, &info)?)
            .status()
            .await?;
        assert!(signal.success());
        assert!(exited(&mut child).await?.success());
        let text = tokio::fs::read_to_string(&log).await?;
        assert_eq!(text.lines().filter(|line| warning(line)).count(), 1);
        assert!(
            text.lines().filter(|line| warning(line)).any(|line| {
                line.contains(&format!("delivery_seq={seq}")) && line.contains(&channel)
            }),
            "warning identifies the delivery and channel"
        );
        for marker in [
            MESSAGE,
            RECORD,
            "executing statement",
            "with parameters",
            "postgresql://",
        ] {
            assert!(
                !text.contains(marker),
                "daemon log contains private data or driver output"
            );
        }
        TestResult::Ok(())
    })?;
    let retained: bool = workspace
        .admin
        .query_one(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {}.deliveries WHERE seq=$1 AND state='pending')",
                workspace.schema
            ),
            &[&seq],
        )
        .and_then(|row| row.try_get(0))
        .map_err(|_| "check retained delivery")?;
    assert!(retained, "the skipped delivery stays pending");
    Ok(())
}

#[test]
fn sqlite_hosted_milestone_hidden_answers() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let store = std::sync::Arc::new(board_store_sqlite::SqliteStore::open(&path)?);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(check_hosted_milestone_hidden_answers(store))
}

async fn check_hosted_milestone_hidden_answers(
    store: std::sync::Arc<dyn board_store::Store>,
) -> TestResult {
    use board_core::{ActorRef, Timestamp};
    use board_daemon::{Board, DaemonMeta};
    use board_protocol::{ErrorCode, Request};

    let req = |v: Value| -> TestResult<Request> { Ok(serde_json::from_value(v)?) };
    let keyed = |method: &str, params: Value, key: &str| -> TestResult<Request> {
        req(json!({"method": method, "params": params, "meta": {"idempotency_key": key}}))
    };
    let meta = DaemonMeta {
        version: "test".into(),
        build: "test".into(),
        pid: 1,
        started_at: Timestamp(1),
        http_url: None,
        fleet_bin: None,
    };
    let setup = Board::new(store, meta);
    let register = async |name: &str| -> TestResult<ActorRef> {
        let reply = setup
            .dispatch(
                req(json!({"method": "register_agent", "params": {"name": name}}))?,
                &ActorRef::LocalAdmin,
            )
            .await?;
        let token = reply["token"].as_str().ok_or("missing token")?;
        Ok(setup.authenticate(token).await?.actor())
    };
    let owner = register("ms-hidden-owner").await?;
    let member = register("ms-hidden-member").await?;
    let outsider = register("ms-hidden-outsider").await?;

    for (slug, actor) in [
        ("ms-hid-a", &owner),
        ("ms-hid-m", &owner),
        ("ms-hid-s", &outsider),
    ] {
        setup
            .dispatch(
                req(json!({"method": "create_board", "params": {"slug": slug}}))?,
                actor,
            )
            .await?;
    }
    setup
        .dispatch(
            req(json!({
                "method": "add_member",
                "params": {"board": "ms-hid-a", "agent": "ms-hidden-member", "role": "member"}
            }))?,
            &owner,
        )
        .await?;

    let board = setup.with_hosted_read_scope(true);
    let proj_a = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "ms-hid-a", "kind": "project", "title": "Project A", "key": "proj-a"}
            }))?,
            &owner,
        )
        .await?["item"]
        .clone();
    let proj_a_id = proj_a["id"].as_str().ok_or("proj_a id")?.to_owned();
    let proj_a_num = format!("ms-hid-a#{}", proj_a["number"].as_u64().ok_or("num")?);
    let proj_a_key = "ms-hid-a/proj-a".to_owned();

    let task_a = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "ms-hid-a", "kind": "task", "title": "Task A", "project": proj_a_id, "key": "task-a"}
            }))?,
            &owner,
        )
        .await?["item"]
        .clone();
    let task_a_id = task_a["id"].as_str().ok_or("task_a id")?.to_owned();
    let task_a_num = format!("ms-hid-a#{}", task_a["number"].as_u64().ok_or("num")?);
    let task_a_key = "ms-hid-a/task-a".to_owned();

    let task_move = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "ms-hid-a", "kind": "task", "title": "Task Move", "project": proj_a_id, "key": "task-m"}
            }))?,
            &owner,
        )
        .await?["item"]
        .clone();
    let task_m_id = task_move["id"].as_str().ok_or("task_m id")?.to_owned();
    let task_m_num = format!("ms-hid-a#{}", task_move["number"].as_u64().ok_or("num")?);
    let task_m_key = "ms-hid-a/task-m".to_owned();

    let proj_s = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "ms-hid-s", "kind": "project", "title": "Project S"}
            }))?,
            &outsider,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("proj_s id")?
        .to_owned();
    let task_s = board
        .dispatch(
            req(json!({
                "method": "create_item",
                "params": {"board": "ms-hid-s", "kind": "task", "title": "Task S", "project": proj_s}
            }))?,
            &outsider,
        )
        .await?["item"]["id"]
        .as_str()
        .ok_or("task_s id")?
        .to_owned();

    let mut ms_ids = Vec::new();
    for name in ["M1", "M2", "M3", "M4"] {
        let id = board
            .dispatch(
                req(json!({
                    "method": "create_project_milestone",
                    "params": {"project": proj_a_id, "name": name}
                }))?,
                &owner,
            )
            .await?["milestone"]["id"]
            .as_str()
            .ok_or("milestone id")?
            .to_owned();
        ms_ids.push(id);
    }

    let proj_refs = [proj_a_id.as_str(), proj_a_num.as_str(), proj_a_key.as_str()];
    for target in proj_refs {
        for call in [
            json!({"method": "list_project_milestones", "params": {"project": target}}),
            json!({"method": "create_project_milestone", "params": {"project": target, "name": "Probe"}}),
            json!({"method": "rename_project_milestone", "params": {"project": target, "milestone": ms_ids[0], "name": "Probe"}}),
            json!({"method": "reorder_project_milestones", "params": {"project": target, "order": ms_ids}}),
            json!({"method": "delete_project_milestone", "params": {"project": target, "milestone": ms_ids[0]}}),
            json!({"method": "set_task_milestone", "params": {"task": task_s, "project": target, "milestone": null}}),
        ] {
            let Err(err) = board.dispatch(req(call.clone())?, &outsider).await else {
                return Err(format!("expected refusal for {call}").into());
            };
            assert_eq!(err.code, ErrorCode::NotFound, "{call}: {}", err.message);
            assert_eq!(err.message, "item not found", "{call}: {}", err.message);
        }
    }

    for hidden_task in [task_a_id.as_str(), task_a_num.as_str(), task_a_key.as_str()] {
        let call = json!({
            "method": "set_task_milestone",
            "params": {"task": hidden_task, "project": proj_s, "milestone": null}
        });
        let Err(err) = board.dispatch(req(call.clone())?, &outsider).await else {
            return Err(format!("expected refusal for {call}").into());
        };
        assert_eq!(err.code, ErrorCode::NotFound, "{call}: {}", err.message);
        assert_eq!(err.message, "item not found", "{call}: {}", err.message);
    }

    let mut moved_task_replays = Vec::new();
    for (idx, task_ref) in [task_m_id.as_str(), task_m_num.as_str(), task_m_key.as_str()]
        .into_iter()
        .enumerate()
    {
        let r = keyed(
            "set_task_milestone",
            json!({"task": task_ref, "project": proj_a_id, "milestone": ms_ids[0]}),
            &format!("k-mv-{idx}"),
        )?;
        board.dispatch(r.clone(), &member).await?;
        moved_task_replays.push(r);
    }
    board
        .dispatch(
            req(json!({
                "method": "move_item_board",
                "params": {"item": task_m_id, "to_board": "ms-hid-m"}
            }))?,
            &owner,
        )
        .await?;
    for r in moved_task_replays {
        let Err(err) = board.dispatch(r, &member).await else {
            return Err("expected refusal for replay on moved task".into());
        };
        assert_eq!(err.code, ErrorCode::NotFound, "{}", err.message);
        assert_eq!(err.message, "item not found", "{}", err.message);
    }

    let mut replays = Vec::new();
    for (idx, target) in proj_refs.into_iter().enumerate() {
        let c = keyed(
            "create_project_milestone",
            json!({"project": target, "name": format!("Created {idx}")}),
            &format!("k-cr-{idx}"),
        )?;
        let created_id = board.dispatch(c.clone(), &member).await?["milestone"]["id"]
            .as_str()
            .ok_or("created milestone id")?
            .to_owned();
        replays.push(c);

        let rn = keyed(
            "rename_project_milestone",
            json!({"project": target, "milestone": created_id, "name": format!("Renamed {idx}")}),
            &format!("k-rn-{idx}"),
        )?;
        board.dispatch(rn.clone(), &member).await?;
        replays.push(rn);

        let current: Vec<String> = board
            .dispatch(
                req(
                    json!({"method": "list_project_milestones", "params": {"project": proj_a_id}}),
                )?,
                &member,
            )
            .await?["milestones"]
            .as_array()
            .ok_or("milestones array")?
            .iter()
            .map(|row| {
                row["milestone"]["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        let ro = keyed(
            "reorder_project_milestones",
            json!({"project": target, "order": current}),
            &format!("k-ro-{idx}"),
        )?;
        board.dispatch(ro.clone(), &member).await?;
        replays.push(ro);

        let st = keyed(
            "set_task_milestone",
            json!({"task": task_a_id, "project": target, "milestone": ms_ids[0]}),
            &format!("k-st-{idx}"),
        )?;
        board.dispatch(st.clone(), &member).await?;
        replays.push(st);

        let del = keyed(
            "delete_project_milestone",
            json!({"project": target, "milestone": ms_ids[idx + 1]}),
            &format!("k-dl-{idx}"),
        )?;
        board.dispatch(del.clone(), &member).await?;
        replays.push(del);
    }

    board
        .dispatch(
            req(json!({
                "method": "remove_member",
                "params": {"board": "ms-hid-a", "agent": "ms-hidden-member"}
            }))?,
            &owner,
        )
        .await?;
    for r in replays {
        let Err(err) = board.dispatch(r, &member).await else {
            return Err("expected refusal for keyed replay after removal".into());
        };
        assert_eq!(err.code, ErrorCode::NotFound, "{}", err.message);
        assert_eq!(err.message, "item not found", "{}", err.message);
    }

    Ok(())
}

/// The server ends the session of the workspace lock of a live
/// `boardd --store postgres`: the daemon logs the fixed line, arms the
/// exit watchdog, closes the store with no drain, prints the fixed text
/// and exits with code 1 within a bound, before the watchdog ends it.
/// No URL part is in the output.
#[test]
#[ignore = "needs BOARD_TEST_POSTGRES_URL; the postgres CI job runs it"]
fn boardd_exits_1_when_the_server_ends_its_lock_session() -> TestResult {
    let server = std::env::var("BOARD_TEST_POSTGRES_URL")
        .map_err(|_| "BOARD_TEST_POSTGRES_URL is not set")?;
    let mut workspace = LiveWorkspace::new(&server)?;
    let home = tempfile::Builder::new()
        .prefix("fb-pg-gone-")
        .tempdir_in("/tmp")?;
    let (owner_file, runtime_file) = (
        home.path().join("owner.url"),
        home.path().join("runtime.url"),
    );
    write_private(&owner_file, workspace.url.as_bytes())?;
    write_private(&runtime_file, workspace.runtime_url.as_bytes())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut migrate = migrate_command(home.path());
    migrate
        .args(["migrate", "--database-schema", &workspace.schema])
        .args(["--database-sslmode", "disable"])
        .env("BOARD_DATABASE_OWNER_URL_FILE", &owner_file);
    assert_eq!(runtime.block_on(finished(migrate))?.0, Some(0));
    workspace.grant_runtime()?;
    let log = home.path().join("daemon.log");
    let (mut child, info) = runtime.block_on(async {
        let mut command = postgres_command(home.path(), &workspace.schema, &runtime_file);
        command
            .args(["--log", "trace"])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log)?);
        let mut child = command.spawn()?;
        let info = ready(home.path(), &mut child).await?;
        TestResult::Ok((child, info))
    })?;
    let register =
        |name: &str| json!({"method":"register_agent","params":{"name":name,"kind":"human"}});
    let agents = format!("SELECT count(*) FROM {}.agents", workspace.schema);
    // A write lands. Then a lock on `meta` stalls the writes of the
    // daemon: two more are in flight when the server ends the lock
    // session.
    let first = runtime.block_on(rpc(&info.socket, register("first")))?;
    assert_eq!(first["ok"], json!(true), "{first}");
    let mut blocker = postgres::Client::connect(&server, postgres::NoTls)
        .map_err(|_| "could not connect to the test server")?;
    blocker.batch_execute(&format!(
        "BEGIN; LOCK TABLE ONLY {}.meta IN ACCESS EXCLUSIVE MODE",
        workspace.schema
    ))?;
    let blocker_pid: i32 = blocker.query_one("SELECT pg_backend_pid()", &[])?.get(0);
    let late = runtime.block_on(async {
        let sends = ["late-1", "late-2"].map(|name| {
            let (socket, body) = (info.socket.clone(), register(name));
            tokio::spawn(async move { rpc(&socket, body).await.map_err(|error| error.to_string()) })
        });
        // The writer is blocked on `meta` when the server shows a
        // backend that waits for the lock of the test. The queue entry
        // of the second write is not visible from here.
        let (seen, wait) = std::sync::mpsc::channel();
        let url = server.clone();
        std::thread::spawn(move || {
            let found = (|| -> Result<bool, postgres::Error> {
                let mut client = postgres::Client::connect(&url, postgres::NoTls)?;
                let probe = "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                             WHERE $1 = ANY(pg_blocking_pids(pid)))";
                for _ in 0..160 {
                    if client.query_one(probe, &[&blocker_pid])?.get::<_, bool>(0) {
                        return Ok(true);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(false)
            })();
            let _ = seen.send(found.unwrap_or(false));
        });
        let blocked = loop {
            if let Ok(found) = wait.try_recv() {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(blocked, "the writer did not wait on the table lock");
        assert!(sends.iter().all(|send| !send.is_finished()), "a write ran");
        TestResult::Ok(sends)
    })?;
    // The synchronous client runs outside the runtime.
    let ended: bool = workspace
        .admin
        .query_one(
            "SELECT pg_catalog.pg_terminate_backend(pid) FROM pg_catalog.pg_locks \
             WHERE locktype = 'advisory' AND objsubid = 1 \
             AND ((classid::bigint << 32) | objid::bigint) = $1",
            &[&board_store_postgres::lock_key(&workspace.schema)],
        )?
        .try_get(0)?;
    assert!(ended);
    // After the daemon sees the loss and fences the store, the lock on
    // `meta` goes: each write in flight gets the fixed text, and no row
    // lands.
    let fixed = "daemon.workspace_lock_lost: the workspace lock was lost; stopping";
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while !std::fs::read_to_string(&log)?
        .lines()
        .any(|line| line.ends_with(fixed))
    {
        assert!(std::time::Instant::now() < deadline, "no loss line");
        std::thread::sleep(Duration::from_millis(50));
    }
    blocker.batch_execute("ROLLBACK")?;
    let answers = runtime.block_on(async {
        let mut answers = Vec::new();
        for send in late {
            let answer = tokio::time::timeout(Duration::from_secs(8), send)
                .await
                .map_err(|_| "a write in flight got no answer")??;
            answers.push(answer?);
        }
        TestResult::Ok(answers)
    })?;
    for answer in &answers {
        assert_ne!(answer["ok"], json!(true), "{answer}");
        let text = "the workspace lock ended; the store runs no more writes";
        assert!(answer.to_string().contains(text), "{answer}");
    }
    let rows: i64 = workspace.admin.query_one(&agents, &[])?.get(0);
    assert_eq!(rows, 1, "a write landed after the fence");
    let output = runtime.block_on(async {
        let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .map_err(|_| "the daemon did not stop")??;
        assert_eq!(status.code(), Some(1));
        TestResult::Ok(tokio::fs::read_to_string(&log).await?)
    })?;
    assert!(output.lines().any(|line| line.ends_with(fixed)), "{output}");
    assert!(output.contains("daemon.shutdown_requested"));
    // The watchdog was armed, and the normal stop came first: only the
    // normal stop prints the last line.
    assert!(output.contains("daemon.failsafe_armed"));
    assert_eq!(
        output.lines().last(),
        Some("boardd: the workspace lock was lost; stopped")
    );
    for part in [
        workspace.runtime.as_str(),
        workspace.owner.as_str(),
        "postgresql://",
    ] {
        assert!(!output.contains(part), "the log has a URL part");
    }
    Ok(())
}

// Hosted blob backend (`--blob-store gcs`).

/// The bucket name that the fake service answers to.
const GCS_BUCKET: &str = "test-bucket";
/// The creation time of the fake bucket and the `updated` time of its objects.
const GCS_CREATED: &str = "2026-01-01T00:00:00Z";
/// The service time of the fake bucket reply; the creation time is before it.
const GCS_DATE: &str = "Mon, 01 Jun 2026 00:00:00 GMT";
/// The reply of a bucket without a soft delete policy to a `softDeleted`
/// listing.
const GCS_SOFT_DELETE_REQUIRED: &str = r#"{"error":{"code":400,"message":"Soft delete policy is required.","errors":[{"message":"Soft delete policy is required.","domain":"global","reason":"SoftDeletePolicyRequired"}]}}"#;

/// What the fake bucket reports about its own settings.
#[derive(Clone, Copy)]
enum GcsPosture {
    /// Private, with soft delete off.
    Private,
    /// Soft delete keeps deleted objects for seven days.
    SoftDelete,
    /// Public access prevention is not enforced.
    PublicAccess,
}

/// The objects and the request log of the fake service.
#[derive(Default)]
struct GcsState {
    /// Object name to bytes and generation.
    objects: std::collections::BTreeMap<String, (Vec<u8>, u64)>,
    uploads: u64,
    /// `METHOD /path` of each request, without the query.
    requests: Vec<String>,
    /// Requests that carried an `Authorization` header.
    authorized: usize,
    /// Whether the first marker creation included `ifGenerationMatch=0`.
    marker_create_had_precondition: bool,
    /// When set, the listing handler returns at most this many items per
    /// page and adds a `nextPageToken` when more remain.
    max_page_size: Option<usize>,
}

/// A loopback fake of the Cloud Storage JSON calls that `GcsBlobStore` makes:
/// the bucket settings, a create-only upload, the object metadata and media,
/// a fenced delete and the listings. It checks no checksum and runs one
/// bucket.
struct FakeGcs {
    port: u16,
    state: std::sync::Arc<std::sync::Mutex<GcsState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeGcs {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeGcs {
    async fn start(posture: GcsPosture) -> TestResult<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let state = std::sync::Arc::new(std::sync::Mutex::new(GcsState::default()));
        let shared = std::sync::Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = std::sync::Arc::clone(&shared);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let shared = std::sync::Arc::clone(&shared);
                        async move { fake_gcs_reply(&shared, posture, request).await }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Ok(Self { port, state, task })
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, GcsState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn object(&self, name: &str) -> Option<Vec<u8>> {
        self.state()
            .objects
            .get(name)
            .map(|(bytes, _)| bytes.clone())
    }

    fn requested(&self, line: &str) -> bool {
        self.state().requests.iter().any(|request| request == line)
    }

    fn set_max_page_size(&self, size: usize) {
        self.state().max_page_size = Some(size);
    }
}

type GcsReply = Response<Full<Bytes>>;

fn gcs_reply(status: u16, headers: &[(&str, &str)], body: Vec<u8>) -> GcsReply {
    let mut reply = Response::builder().status(status);
    for (name, value) in headers {
        reply = reply.header(*name, *value);
    }
    reply.body(Full::new(Bytes::from(body))).unwrap_or_default()
}

fn gcs_json(value: &Value) -> GcsReply {
    gcs_reply(
        200,
        &[("content-type", "application/json")],
        value.to_string().into_bytes(),
    )
}

/// Decodes `%XX` escapes. Object names hold only letters, digits, `-`, `_`
/// and `/`, so no other form is needed.
fn gcs_decode(text: &str) -> String {
    let mut bytes = text.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut digit = || bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            if let (Some(high), Some(low)) = (digit(), digit())
                && let Ok(value) = u8::try_from(high * 16 + low)
            {
                decoded.push(value);
            }
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

async fn fake_gcs_reply(
    state: &std::sync::Mutex<GcsState>,
    posture: GcsPosture,
    request: Request<Incoming>,
) -> Result<GcsReply, std::convert::Infallible> {
    let (parts, body) = request.into_parts();
    let body = body
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .unwrap_or_default();
    let path = parts.uri.path().to_owned();
    let query: std::collections::BTreeMap<String, String> = parts
        .uri
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (gcs_decode(name), gcs_decode(value)))
        .collect();
    let segments: Vec<String> = path
        .trim_start_matches('/')
        .split('/')
        .map(gcs_decode)
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.requests.push(format!("{} {path}", parts.method));
    if parts.headers.contains_key("authorization") {
        state.authorized += 1;
    }
    let query_is = |name: &str, value: &str| query.get(name).is_some_and(|found| found == value);
    let reply = match (parts.method.as_str(), segments.as_slice()) {
        ("GET", ["storage", "v1", "b", _]) => {
            let (retention, prevention) = match posture {
                GcsPosture::Private => ("0", "enforced"),
                GcsPosture::SoftDelete => ("604800", "enforced"),
                GcsPosture::PublicAccess => ("0", "inherited"),
            };
            let settings = json!({
                "timeCreated": GCS_CREATED,
                "softDeletePolicy": {
                    "retentionDurationSeconds": retention,
                    "effectiveTime": GCS_CREATED,
                },
                "defaultEventBasedHold": false,
                "iamConfiguration": {
                    "publicAccessPrevention": prevention,
                    "uniformBucketLevelAccess": { "enabled": true },
                },
            });
            gcs_reply(
                200,
                &[("content-type", "application/json"), ("date", GCS_DATE)],
                settings.to_string().into_bytes(),
            )
        }
        ("POST", ["upload", "storage", "v1", "b", _, "o"]) => {
            let Some(name) = query.get("name") else {
                return Ok(gcs_reply(400, &[], Vec::new()));
            };
            // Track whether the marker creation used ifGenerationMatch=0.
            if name.ends_with("/store_id") && query_is("ifGenerationMatch", "0") {
                state.marker_create_had_precondition = true;
            }
            if query_is("ifGenerationMatch", "0") && state.objects.contains_key(name) {
                gcs_reply(412, &[], Vec::new())
            } else {
                state.uploads += 1;
                let generation = 1_700_000_000_000_000 + state.uploads;
                // The client sends the CRC32C of the staged bytes: the fake
                // gives it back, as the service does for a correct upload.
                let crc32c = parts
                    .headers
                    .get("x-goog-hash")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.strip_prefix("crc32c="))
                    .unwrap_or_default()
                    .to_owned();
                state
                    .objects
                    .insert(name.clone(), (body.to_vec(), generation));
                gcs_json(&json!({
                    "name": name,
                    "generation": generation.to_string(),
                    "size": body.len().to_string(),
                    "crc32c": crc32c,
                }))
            }
        }
        ("GET", ["storage", "v1", "b", _, "o"]) => {
            if query_is("softDeleted", "true") {
                gcs_reply(
                    400,
                    &[("content-type", "application/json")],
                    GCS_SOFT_DELETE_REQUIRED.as_bytes().to_vec(),
                )
            } else {
                let prefix = query.get("prefix").map_or("", String::as_str);
                // pageToken is an exclusive cursor (the name of the last item
                // on the previous page); startOffset is inclusive.
                let (exclusive, start) = if let Some(token) = query.get("pageToken") {
                    (true, token.as_str())
                } else {
                    (false, query.get("startOffset").map_or("", String::as_str))
                };
                let versions = query_is("versions", "true");
                let all_items: Vec<Value> = state
                    .objects
                    .iter()
                    .filter(|(name, _)| {
                        name.starts_with(prefix)
                            && if exclusive {
                                name.as_str() > start
                            } else {
                                name.as_str() >= start
                            }
                    })
                    .map(|(name, (_, generation))| {
                        if versions {
                            json!({ "name": name, "generation": generation.to_string() })
                        } else {
                            json!({ "name": name, "updated": GCS_CREATED })
                        }
                    })
                    .collect();
                let (items, next_page_token) = if let Some(size) = state.max_page_size {
                    let (page, rest) = if all_items.len() > size {
                        (&all_items[..size], &all_items[size..])
                    } else {
                        (all_items.as_slice(), &[][..])
                    };
                    // Use the last item name as a continuation token.
                    let token = if rest.is_empty() {
                        None
                    } else {
                        page.last()
                            .and_then(|v| v["name"].as_str())
                            .map(str::to_owned)
                    };
                    (page.to_vec(), token)
                } else {
                    (all_items, None)
                };
                // The service leaves `items` out of an empty page.
                gcs_json(&if items.is_empty() {
                    if let Some(token) = next_page_token {
                        json!({ "nextPageToken": token })
                    } else {
                        json!({})
                    }
                } else if let Some(token) = next_page_token {
                    json!({ "items": items, "nextPageToken": token })
                } else {
                    json!({ "items": items })
                })
            }
        }
        ("GET", ["storage", "v1", "b", _, "o", name]) => match state.objects.get(*name) {
            None => gcs_reply(404, &[], Vec::new()),
            Some((bytes, generation)) if query_is("alt", "media") => gcs_reply(
                200,
                &[("x-goog-generation", &generation.to_string())],
                bytes.clone(),
            ),
            Some((bytes, generation)) => gcs_json(&json!({
                "name": name,
                "generation": generation.to_string(),
                "size": bytes.len().to_string(),
                "updated": GCS_CREATED,
            })),
        },
        ("DELETE", ["storage", "v1", "b", _, "o", name]) => {
            let current = state.objects.get(*name).map(|(_, generation)| *generation);
            let stale = |generation: u64| {
                query
                    .get("ifGenerationMatch")
                    .is_some_and(|expected| *expected != generation.to_string())
            };
            match current {
                None => gcs_reply(404, &[], Vec::new()),
                Some(generation) if stale(generation) => gcs_reply(412, &[], Vec::new()),
                Some(_) => {
                    state.objects.remove(*name);
                    gcs_reply(204, &[], Vec::new())
                }
            }
        }
        _ => gcs_reply(404, &[], Vec::new()),
    };
    Ok(reply)
}

/// The variables of the hosted blob backend, which a test sets itself.
const GCS_VARIABLES: [&str; 6] = [
    "BOARD_BLOB_STORE",
    "BOARD_GCS_BUCKET",
    "BOARD_GCS_WORKSPACE",
    "BOARD_GCS_ENDPOINT",
    "BOARD_GCS_AUTH",
    "BOARD_GCS_STAGING_DIR",
];

/// `boardd` with a private home, no database variable and no blob backend
/// variable.
fn blob_command(home: &Path) -> Command {
    let mut command = migrate_command(home);
    for name in GCS_VARIABLES {
        command.env_remove(name);
    }
    command
        .args(["--http-addr", "127.0.0.1:0"])
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .env_remove("FLEET_SESSION_ID");
    command
}

/// The arguments of a start with the fake service as the unsigned backend.
fn gcs_arguments(endpoint: &str) -> Vec<String> {
    [
        "--blob-store",
        "gcs",
        "--gcs-bucket",
        GCS_BUCKET,
        "--gcs-workspace",
        "ws_test",
        "--gcs-endpoint",
        endpoint,
        "--gcs-auth",
        "none",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// An agent RPC on the Unix socket.
async fn agent_rpc(socket: &Path, token: &str, value: Value) -> TestResult<Value> {
    as_agent(
        socket,
        token,
        Request::builder()
            .method("POST")
            .uri("/api/v1/rpc")
            .header("Content-Type", "application/json"),
        serde_json::to_vec(&value)?,
    )
    .await
}

/// The content of an attachment on the Unix socket.
async fn download(socket: &Path, token: &str, attachment: &str) -> TestResult<Vec<u8>> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(UnixStream::connect(socket).await?))
            .await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = Request::builder()
        .uri(format!("/api/v1/attachments/{attachment}/content"))
        .header("Host", "localhost")
        .header("Authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::new()))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes();
    assert!(status.is_success(), "download status {status}");
    Ok(body.to_vec())
}

/// Security boundary: a start with `--blob-store gcs` that its checks refuse
/// exits 2 with a fixed text that names a flag and never a value, before the
/// run directory exists. A request with no signature goes only to loopback
/// HTTP: `--gcs-auth none` with the Cloud Storage endpoint, or with an HTTPS
/// one, is refused.
#[tokio::test]
async fn a_refused_gcs_setting_prints_a_fixed_text() -> TestResult {
    type GcsRefusalCase<'a> = (Vec<&'a str>, Option<(&'a str, &'a str)>, &'a str);
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-refuse-")
        .tempdir_in("/tmp")?;
    let gcs = ["--blob-store", "gcs"];
    let named = ["--blob-store", "gcs", "--gcs-bucket", GCS_BUCKET];
    let invalid_bucket_args = ["--blob-store", "gcs", "--gcs-bucket", "INVALID-BUCKET-bb29"];
    let ready_to_open = [&named[..], &["--gcs-workspace", "ws_test"]].concat();
    let unsigned = [&ready_to_open[..], &["--gcs-auth", "none"]].concat();
    let absent_staging = home.path().join("absent-staging-dir");
    let absent_staging_str = absent_staging
        .to_str()
        .expect("tempdir path is valid UTF-8");
    let staged = [
        &ready_to_open[..],
        &["--gcs-staging-dir", absent_staging_str],
    ]
    .concat();
    let (bucket, bucket_bad, workspace, endpoint, auth, remote, meta_http, staging) = (
        "boardd: --gcs-bucket (BOARD_GCS_BUCKET) is required with --blob-store gcs",
        "boardd: --gcs-bucket (BOARD_GCS_BUCKET) is not a valid bucket name",
        "boardd: --gcs-workspace (BOARD_GCS_WORKSPACE) is required with --blob-store gcs",
        "boardd: --gcs-endpoint (BOARD_GCS_ENDPOINT) must be an HTTPS service root or a loopback HTTP URL",
        "boardd: --gcs-auth (BOARD_GCS_AUTH) must be metadata or none",
        "boardd: --gcs-auth none needs a loopback HTTP --gcs-endpoint; use --gcs-auth metadata for Cloud Storage",
        "boardd: --gcs-auth metadata requires HTTPS; use --gcs-auth none for a loopback emulator",
        "boardd: --gcs-staging-dir (BOARD_GCS_STAGING_DIR) must name an existing directory",
    );
    let bad_workspace = (
        "boardd: --gcs-workspace (BOARD_GCS_WORKSPACE) must be 1 to 64 ASCII letters, digits, - or _",
        ("BOARD_GCS_WORKSPACE", "sentinel/ws-7c1d"),
    );
    // (arguments, variable, expected stderr line)
    let cases: Vec<GcsRefusalCase<'_>> = vec![
        (gcs.to_vec(), None, bucket),
        // Invalid bucket name: exits 2 before locking the run directory.
        (invalid_bucket_args.to_vec(), None, bucket_bad),
        (named.to_vec(), None, workspace),
        (named.to_vec(), Some(bad_workspace.1), bad_workspace.0),
        (
            ready_to_open.clone(),
            Some(("BOARD_GCS_AUTH", "sentinel-auth-91ab")),
            auth,
        ),
        (
            ready_to_open.clone(),
            Some(("BOARD_GCS_ENDPOINT", "http://sentinel-host-5e2b.example")),
            endpoint,
        ),
        (
            ready_to_open.clone(),
            Some(("BOARD_GCS_ENDPOINT", "sentinel-not-a-url-8d40")),
            endpoint,
        ),
        // DNS names are refused; literal loopback IP only.
        (
            unsigned.clone(),
            Some(("BOARD_GCS_ENDPOINT", "http://localhost:9000")),
            endpoint,
        ),
        // Userinfo in an endpoint is refused.
        (
            ready_to_open.clone(),
            Some((
                "BOARD_GCS_ENDPOINT",
                "https://user:sentinel-cred-77f2@example.test",
            )),
            endpoint,
        ),
        // IPv4-mapped loopback is not a loopback IP.
        (
            ready_to_open.clone(),
            Some(("BOARD_GCS_ENDPOINT", "http://[::ffff:127.0.0.1]:9000")),
            endpoint,
        ),
        (unsigned.clone(), None, remote),
        (
            unsigned,
            Some(("BOARD_GCS_ENDPOINT", "https://sentinel-host-5e2b.example")),
            remote,
        ),
        // A bearer token must not travel in cleartext; metadata + loopback is refused.
        (
            ready_to_open.clone(),
            Some(("BOARD_GCS_ENDPOINT", "http://127.0.0.1:9000")),
            meta_http,
        ),
        (staged, None, staging),
    ];
    for (row, (args, variable, expected)) in cases.into_iter().enumerate() {
        let mut command = blob_command(home.path());
        command.args(args);
        if let Some((name, value)) = variable {
            command.env(name, value);
        }
        let (code, stdout, stderr) = finished(command).await?;
        assert!(code == Some(2) && stdout.is_empty(), "row {row}: exit");
        // A fleet session adds a `daemon.fleet_env_removed` log line.
        assert!(stderr.lines().last() == Some(expected), "row {row}: text");
        for part in [
            "sentinel-host-5e2b",
            "sentinel/ws-7c1d",
            "sentinel-auth-91ab",
            "sentinel-not-a-url-8d40",
            "INVALID-BUCKET-bb29",
            "sentinel-cred-77f2",
        ] {
            assert!(!stderr.contains(part), "row {row}: the text has a value");
        }
        assert!(!home.path().join("run").exists(), "row {row}: run dir");
        assert!(
            !home.path().join("attachments").exists(),
            "row {row}: attachments"
        );
    }
    Ok(())
}

/// A start with local attachments reads no hosted backend option: a bad
/// value in the environment does not stop it, no part of it reaches the log,
/// and the attachments stay in the data root. The ignored options leave one
/// fixed warning.
#[tokio::test]
async fn a_local_start_ignores_the_gcs_variables() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-ignored-")
        .tempdir_in("/tmp")?;
    let log = home.path().join("daemon.log");
    let mut command = blob_command(home.path());
    command
        .env("BOARD_GCS_BUCKET", "sentinel-bucket-2d8c")
        .env("BOARD_GCS_WORKSPACE", "sentinel/ws-7c1d")
        .env("BOARD_GCS_ENDPOINT", "sentinel-not-a-url-8d40")
        .env("BOARD_GCS_AUTH", "sentinel-auth-91ab")
        .env("BOARD_GCS_STAGING_DIR", "/tmp/sentinel-missing-3f9e")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log)?);
    let mut child = command.spawn()?;
    let info = ready(home.path(), &mut child).await?;
    assert!(home.path().join("attachments").is_dir());
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(exited(&mut child).await?.code(), Some(0));
    let output = std::fs::read_to_string(&log)?;
    assert!(
        output.contains("daemon.gcs_options_ignored: --blob-store is local"),
        "{output}"
    );
    for part in [
        "sentinel-bucket-2d8c",
        "sentinel/ws-7c1d",
        "sentinel-not-a-url-8d40",
        "sentinel-auth-91ab",
        "sentinel-missing-3f9e",
    ] {
        assert!(!output.contains(part), "the log has a value");
    }
    Ok(())
}

/// The root help names the blob flags and variables and shows no value.
#[tokio::test]
async fn the_help_shows_no_blob_environment_value() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-blob-help-")
        .tempdir_in("/tmp")?;
    let mut command = blob_command(home.path());
    command
        .arg("--help")
        .env("BOARD_BLOB_STORE", "sentinel-store-6a13")
        .env("BOARD_GCS_BUCKET", "sentinel-bucket-2d8c")
        .env("BOARD_GCS_ENDPOINT", "https://sentinel-host-5e2b.example");
    let (code, stdout, stderr) = finished(command).await?;
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    for name in [
        "--blob-store",
        "--gcs-bucket",
        "--gcs-workspace",
        "--gcs-endpoint",
        "--gcs-auth",
        "--gcs-staging-dir",
        "BOARD_GCS_BUCKET",
    ] {
        assert!(stdout.contains(name), "help lacks {name}");
    }
    for value in [
        "sentinel-store-6a13",
        "sentinel-bucket-2d8c",
        "sentinel-host-5e2b",
    ] {
        assert!(!stdout.contains(value), "help shows a value");
    }
    Ok(())
}

/// A start with `--blob-store gcs` keeps attachment bytes in the bucket and
/// never makes `$BOARD_HOME/attachments`: an upload creates one object under
/// the workspace prefix, the download reads it back, a delete removes it,
/// and a loopback emulator gets no `Authorization` header with `--gcs-auth
/// none`. The log holds no part of the endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gcs_start_keeps_attachments_in_the_bucket() -> TestResult {
    const FILE: &[u8] = b"attachment bytes for the bucket test";
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-")
        .tempdir_in("/tmp")?;
    let staging = tempfile::Builder::new()
        .prefix("fb-gcs-stage-")
        .tempdir_in("/tmp")?;
    let gcs = FakeGcs::start(GcsPosture::Private).await?;
    gcs.set_max_page_size(1);
    let endpoint = gcs.endpoint();
    let log = home.path().join("daemon.log");
    let mut command = blob_command(home.path());
    command
        .args(gcs_arguments(&endpoint))
        .arg("--gcs-staging-dir")
        .arg(staging.path())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log)?);
    let mut child = command.spawn()?;
    let info = ready(home.path(), &mut child).await?;
    assert!(gcs.requested(&format!("GET /storage/v1/b/{GCS_BUCKET}")));
    assert!(!home.path().join("attachments").exists());

    let registered = rpc(
        &info.socket,
        json!({"method":"register_agent","params":{"name":"bucket"}}),
    )
    .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("registration token missing")?
        .to_owned();
    let call = |value: Value| agent_rpc(&info.socket, &token, value);
    call(json!({"method":"create_board","params":{"slug":"bucket"}})).await?;
    let created = call(
        json!({"method":"create_item","params":{"board":"bucket","kind":"task","title":"Bucket"}}),
    )
    .await?;
    let item = created["result"]["item"]["id"]
        .as_str()
        .ok_or("item id missing")?
        .to_owned();
    let uploaded = as_agent(
        &info.socket,
        &token,
        Request::builder()
            .method("PUT")
            .uri(board_protocol::PATH_ATTACHMENTS)
            .header(board_protocol::HEADER_X_BOARD_ITEM, item.as_str())
            .header(board_protocol::HEADER_X_BOARD_ATTACHMENT_NAME, "bucket.bin")
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", FILE.len().to_string()),
        FILE.to_vec(),
    )
    .await?;
    let attachment = uploaded["result"]["attachment"]["id"]
        .as_str()
        .ok_or_else(|| format!("upload failed: {uploaded}"))?
        .to_owned();
    let digest = uploaded["result"]["attachment"]["sha256"]
        .as_str()
        .ok_or("sha256 missing")?
        .to_owned();
    let name = format!("ws_test/sha256/{digest}");
    assert_eq!(
        gcs.object("ws_test/store_id").as_deref(),
        Some(info.store_id.to_string().as_bytes()),
        "the workspace store_id marker"
    );
    assert_eq!(
        gcs.object(&name).as_deref(),
        Some(FILE),
        "the bucket object"
    );
    assert!(gcs.requested(&format!("POST /upload/storage/v1/b/{GCS_BUCKET}/o")));
    assert_eq!(download(&info.socket, &token, &attachment).await?, FILE);
    assert!(!home.path().join("attachments").exists());

    let deleted =
        call(json!({"method":"delete_attachment","params":{"attachment":attachment}})).await?;
    assert_eq!(deleted["ok"], json!(true), "{deleted}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while gcs.object(&name).is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the delete left the object"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(gcs.state().authorized, 0, "an unsigned request");
    // The marker creation used the create-only precondition.
    assert!(
        gcs.state().marker_create_had_precondition,
        "marker creation did not use ifGenerationMatch=0"
    );
    // After the upload the staging directory is empty (staging files cleaned).
    let count = std::fs::read_dir(staging.path())?
        .filter_map(Result::ok)
        .count();
    assert_eq!(count, 0, "staging directory was not cleaned after upload");

    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(exited(&mut child).await?.code(), Some(0));
    assert!(!home.path().join("attachments").exists());
    let output = std::fs::read_to_string(&log)?;
    assert!(!output.contains(&endpoint), "the log has the endpoint");
    Ok(())
}

/// Security boundary: a bucket that keeps deleted objects or does not enforce
/// public access prevention ends the start with exit 1 and a fixed text. No
/// listener binds, no discovery is published, no attachments directory is
/// made and no part of the endpoint is printed.
#[tokio::test]
async fn a_gcs_start_refuses_a_bucket_that_is_not_private_and_erasing() -> TestResult {
    for (row, (posture, text)) in [
        (GcsPosture::SoftDelete, "keeps deleted objects"),
        (
            GcsPosture::PublicAccess,
            "must enforce public access prevention",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let home = tempfile::Builder::new()
            .prefix("fb-gcs-posture-")
            .tempdir_in("/tmp")?;
        let gcs = FakeGcs::start(posture).await?;
        let mut command = blob_command(home.path());
        command.args(gcs_arguments(&gcs.endpoint()));
        let (code, stdout, stderr) = finished(command).await?;
        assert!(code == Some(1) && stdout.is_empty(), "row {row}: exit");
        assert!(
            stderr.lines().any(|line| {
                line.starts_with("boardd: could not open blob storage: ") && line.contains(text)
            }),
            "row {row}: text: {stderr}"
        );
        assert!(
            !stderr.contains(&format!("127.0.0.1:{}", gcs.port)),
            "row {row}: the text has the endpoint"
        );
        assert!(gcs.requested(&format!("GET /storage/v1/b/{GCS_BUCKET}")));
        let run = home.path().join("run");
        assert!(!run.join("daemon.json").exists(), "row {row}: discovery");
        assert!(!run.join("boardd.sock").exists(), "row {row}: socket");
        assert!(!home.path().join("attachments").exists(), "row {row}");
        // The refusal comes after the store opens and before it listens.
        let phase = std::fs::read_to_string(run.join("starting"))?;
        assert!(phase.ends_with(" store_ready\n"), "row {row}: last phase");
    }
    Ok(())
}

/// Security boundary: a workspace marker that belongs to a different store
/// ends the start with exit 1 and a fixed diagnostic before the listeners
/// bind. No socket and no discovery are published. The diagnostic names no
/// bucket, workspace, endpoint or store id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gcs_start_refuses_a_foreign_workspace() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-foreign-")
        .tempdir_in("/tmp")?;
    let gcs = FakeGcs::start(GcsPosture::Private).await?;
    // Pre-seed a marker that belongs to another store.
    let other_id = board_core::StoreId::new();
    gcs.state().objects.insert(
        "ws_test/store_id".to_owned(),
        (other_id.to_string().into_bytes(), 1_700_000_000_000_001),
    );
    let mut command = blob_command(home.path());
    command.args(gcs_arguments(&gcs.endpoint()));
    let (code, stdout, stderr) = finished(command).await?;
    assert!(code == Some(1) && stdout.is_empty(), "exit code");
    // A fixed diagnostic names the flag; it never names the id.
    assert!(
        stderr.lines().any(|line| {
            line.starts_with("boardd: ")
                && line.contains("workspace")
                && line.contains("BOARD_GCS_WORKSPACE")
        }),
        "diagnostic text: {stderr}"
    );
    assert!(!stderr.contains(&other_id.to_string()), "id exposed");
    assert!(
        !stderr.contains(&format!("127.0.0.1:{}", gcs.port)),
        "endpoint exposed"
    );
    // No socket or discovery.
    let run = home.path().join("run");
    assert!(!run.join("daemon.json").exists(), "discovery");
    assert!(!run.join("boardd.sock").exists(), "socket");
    // Bucket opened (store_ready), then refused before bind.
    let phase = std::fs::read_to_string(run.join("starting"))?;
    assert!(phase.ends_with(" store_ready\n"), "last phase");
    Ok(())
}

/// A corrupt or unreadable workspace marker exits 1 with a diagnostic that
/// names the marker, distinct from the foreign-workspace diagnostic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gcs_start_refuses_a_corrupt_workspace_marker() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-corrupt-")
        .tempdir_in("/tmp")?;
    let gcs = FakeGcs::start(GcsPosture::Private).await?;
    // A marker that is valid UTF-8 but not a canonical store id.
    gcs.state().objects.insert(
        "ws_test/store_id".to_owned(),
        (b"not-a-valid-store-id".to_vec(), 1),
    );
    let mut command = blob_command(home.path());
    command.args(gcs_arguments(&gcs.endpoint()));
    let (code, stdout, stderr) = finished(command).await?;
    assert!(code == Some(1) && stdout.is_empty(), "exit code: {code:?}");
    // The diagnostic names the marker problem; it does not name a foreign store.
    assert!(
        stderr.lines().any(|line| {
            line.starts_with("boardd: ")
                && line.contains("marker")
                && line.contains("BOARD_GCS_WORKSPACE")
        }),
        "corrupt-marker diagnostic not found: {stderr}"
    );
    assert!(
        !stderr.contains("belongs to a different store"),
        "corrupt marker got the foreign-store diagnostic: {stderr}"
    );
    // No socket or discovery.
    let run = home.path().join("run");
    assert!(!run.join("daemon.json").exists(), "discovery");
    assert!(!run.join("boardd.sock").exists(), "socket");
    Ok(())
}

/// A GCS workspace with two sha256 objects and no `store_id` marker exercises
/// multi-page listing when `max_page_size=1`. The exclusive `pageToken` cursor
/// is required: an inclusive cursor returns the same first item on page 2 and
/// triggers a "repeated page token" error that masks the unadopted-storage
/// refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gcs_paging_follows_the_page_token_in_an_unadopted_workspace() -> TestResult {
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-page-")
        .tempdir_in("/tmp")?;
    let gcs = FakeGcs::start(GcsPosture::Private).await?;
    gcs.set_max_page_size(1);
    // Two sha256 objects, no store_id marker: an unadopted workspace.
    // The listing needs two GCS requests (max_page_size=1) to visit both.
    {
        let mut state = gcs.state();
        state
            .objects
            .insert(format!("ws_test/sha256/{}", "a".repeat(64)), (vec![1u8], 1));
        state
            .objects
            .insert(format!("ws_test/sha256/{}", "b".repeat(64)), (vec![2u8], 2));
    }
    let endpoint = gcs.endpoint();
    let mut command = blob_command(home.path());
    command
        .args(gcs_arguments(&endpoint))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let info = ready(home.path(), &mut child).await?;

    let registered = rpc(
        &info.socket,
        json!({"method":"register_agent","params":{"name":"pager"}}),
    )
    .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("token missing")?
        .to_owned();
    let call = |value: Value| agent_rpc(&info.socket, &token, value);
    call(json!({"method":"create_board","params":{"slug":"pager"}})).await?;
    let created =
        call(json!({"method":"create_item","params":{"board":"pager","kind":"task","title":"P"}}))
            .await?;
    let item = created["result"]["item"]["id"]
        .as_str()
        .ok_or("item id missing")?
        .to_owned();

    // The upload triggers ensure_store_id_recorded, which calls list_group
    // over the unadopted workspace. The exclusive pageToken cursor advances
    // past page 1; without it the listing fails on a repeated token and
    // returns "unavailable" instead of the "no owner record" refusal.
    let result = as_agent(
        &info.socket,
        &token,
        Request::builder()
            .method("PUT")
            .uri(board_protocol::PATH_ATTACHMENTS)
            .header(board_protocol::HEADER_X_BOARD_ITEM, item.as_str())
            .header(board_protocol::HEADER_X_BOARD_ATTACHMENT_NAME, "p.bin")
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", "1"),
        vec![0u8],
    )
    .await?;
    let msg = result["error"]["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("no owner record"),
        "expected unadopted-storage refusal; paging may be broken; got: {result}"
    );

    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(exited(&mut child).await?.code(), Some(0));
    Ok(())
}

/// A workspace marker that matches the database store id does not block a
/// restart: the second start succeeds and reaches the listening phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gcs_restart_accepts_a_matching_workspace() -> TestResult {
    const FILE: &[u8] = b"restart-test bytes";
    let home = tempfile::Builder::new()
        .prefix("fb-gcs-restart-")
        .tempdir_in("/tmp")?;
    let gcs = FakeGcs::start(GcsPosture::Private).await?;
    gcs.set_max_page_size(1);
    let endpoint = gcs.endpoint();

    // First start: upload an attachment to write the workspace marker.
    let first_store_id;
    {
        let mut command = blob_command(home.path());
        command
            .args(gcs_arguments(&endpoint))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn()?;
        let info = ready(home.path(), &mut child).await?;
        first_store_id = info.store_id;
        let registered = rpc(
            &info.socket,
            json!({"method":"register_agent","params":{"name":"restart"}}),
        )
        .await?;
        let token = registered["result"]["token"]
            .as_str()
            .ok_or("token missing")?
            .to_owned();
        let call = |value: Value| agent_rpc(&info.socket, &token, value);
        call(json!({"method":"create_board","params":{"slug":"restart"}})).await?;
        let created = call(
            json!({"method":"create_item","params":{"board":"restart","kind":"task","title":"T"}}),
        )
        .await?;
        let item = created["result"]["item"]["id"]
            .as_str()
            .ok_or("item id missing")?
            .to_owned();
        as_agent(
            &info.socket,
            &token,
            Request::builder()
                .method("PUT")
                .uri(board_protocol::PATH_ATTACHMENTS)
                .header(board_protocol::HEADER_X_BOARD_ITEM, item.as_str())
                .header(
                    board_protocol::HEADER_X_BOARD_ATTACHMENT_NAME,
                    "restart.bin",
                )
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", FILE.len().to_string()),
            FILE.to_vec(),
        )
        .await?;
        rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
        assert_eq!(exited(&mut child).await?.code(), Some(0));
    }

    // The marker is now in the fixture with the first daemon's store id.
    assert!(gcs.object("ws_test/store_id").is_some(), "marker absent");
    let uploads_after_first = gcs.state().uploads;

    // Second start with the same SQLite database: same store id, marker matches.
    {
        let mut command = blob_command(home.path());
        command
            .args(gcs_arguments(&endpoint))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn()?;
        let info = ready(home.path(), &mut child).await?;
        rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
        assert_eq!(exited(&mut child).await?.code(), Some(0), "second start");
        // The marker was not re-uploaded on restart: its bytes and upload
        // count are unchanged.
        let marker = gcs.object("ws_test/store_id").expect("marker kept");
        assert_eq!(
            marker.as_slice(),
            first_store_id.to_string().as_bytes(),
            "marker bytes changed"
        );
        assert_eq!(
            gcs.state().uploads,
            uploads_after_first,
            "marker re-uploaded on restart"
        );
        // The store id from the second start's hello matches the first.
        assert_eq!(info.store_id, first_store_id, "store id changed");
    }
    Ok(())
}

/// A PostgreSQL store with a loopback GCS blob store starts, reaches the
/// listening phase, and returns a store id that matches the migrate output.
/// No local attachments directory is created.
#[test]
#[ignore = "needs BOARD_TEST_POSTGRES_URL; the postgres CI job runs it"]
fn boardd_starts_on_postgres_with_a_loopback_gcs() -> TestResult {
    let server = std::env::var("BOARD_TEST_POSTGRES_URL")
        .map_err(|_| "BOARD_TEST_POSTGRES_URL is not set")?;
    let mut workspace = LiveWorkspace::new(&server)?;
    let home = tempfile::Builder::new()
        .prefix("fb-pg-gcs-")
        .tempdir_in("/tmp")?;
    let (owner_file, runtime_file) = (
        home.path().join("owner.url"),
        home.path().join("runtime.url"),
    );
    write_private(&owner_file, workspace.url.as_bytes())?;
    write_private(&runtime_file, workspace.runtime_url.as_bytes())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let schema = workspace.schema.clone();
    let (code, stdout, _) = {
        let mut command = migrate_command(home.path());
        command
            .args(["migrate", "--database-schema", &schema])
            .args(["--database-sslmode", "disable"])
            .env("BOARD_DATABASE_OWNER_URL_FILE", &owner_file);
        runtime.block_on(finished(command))?
    };
    assert_eq!(code, Some(0));
    let store_id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("store_id: "))
        .ok_or("migrate printed no store_id")?
        .to_owned();
    workspace.grant_runtime()?;
    runtime.block_on(async {
        let gcs = FakeGcs::start(GcsPosture::Private).await?;
        let endpoint = gcs.endpoint();
        let mut command = postgres_command(home.path(), &schema, &runtime_file);
        for name in GCS_VARIABLES {
            command.env_remove(name);
        }
        command
            .args(gcs_arguments(&endpoint))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn()?;
        let info = ready(home.path(), &mut child).await?;
        let hello = call(&info.socket, None).await?;
        let welcome: Welcome =
            serde_json::from_slice(&hello.into_body().collect().await?.to_bytes())?;
        assert_eq!(welcome.store_id.to_string(), store_id);
        // GCS is the blob backend: no local attachments directory is created.
        assert!(!home.path().join("attachments").exists());
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(signal_target(&child, &info)?)
            .status()
            .await?;
        assert!(status.success());
        let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await
            .map_err(|_| "SIGTERM shutdown deadline")??;
        assert_eq!(status.code(), Some(0));
        TestResult::Ok(())
    })?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boardd_compact_refuses_live_skips_unmarked_and_survives_mid_kill() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-cmp-")
        .tempdir_in("/tmp")?;
    let home = temp.path();
    let compact_cmd = |store: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_boardd"));
        c.args(["--home"])
            .arg(home)
            .args(["--store", store, "compact"]);
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    };
    let (pg_code, pg_out, _) = finished(compact_cmd("postgres")).await?;
    assert_eq!(
        (pg_code, pg_out.trim()),
        (Some(0), "nothing to do: PostgreSQL store")
    );
    let (code, _, err) = finished(compact_cmd("sqlite")).await?;
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.starts_with("not done: ") && err.contains("unable to open database file"),
        "{err}"
    );
    assert!(!err.contains(&*home.to_string_lossy()), "{err}");

    let mut live = start(home)?;
    let info = ready(home, &mut live).await?;
    for store in ["sqlite", "postgres"] {
        let (code, _, err) = finished(compact_cmd(store)).await?;
        assert_eq!(code, Some(3), "{store}: {err}");
        assert!(err.contains("already running"), "{store}: {err}");
    }

    let reg = rpc(
        &info.socket,
        json!({"method":"register_agent","params":{"name":"cmp"}}),
    )
    .await?;
    let tok = reg["result"]["token"].as_str().ok_or("token")?.to_owned();
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(live.wait().await?.code(), Some(0));

    let db = home.join("board.db");
    let before = std::fs::read(&db)?;
    let (code, out, _) = finished(compact_cmd("sqlite")).await?;
    assert_eq!((code, out.trim()), (Some(0), "done"));
    assert_eq!(std::fs::read(&db)?, before, "unmarked DB unchanged");

    let mut plain = before.clone();
    plain[18..20].copy_from_slice(&[1, 1]);
    std::fs::write(&db, &plain)?;
    let _ = std::fs::remove_file(home.join("board.db-wal"));
    let _ = std::fs::remove_file(home.join("board.db-shm"));
    let (code, out, err) = finished(compact_cmd("sqlite")).await?;
    assert_eq!((code, out.trim()), (Some(0), "done"), "{err}");
    assert!(std::fs::read(&db)? == plain, "unmarked non-WAL unchanged");
    std::fs::write(&db, &before)?;

    let cur = board_store_sqlite::SCHEMA_VERSION;
    for bad in [i32::try_from(cur - 1)?, -1] {
        let mut alt = before.clone();
        alt[18..20].copy_from_slice(&[1, 1]);
        alt[60..64].copy_from_slice(&bad.to_be_bytes());
        std::fs::write(&db, &alt)?;
        let (code, _, err) = finished(compact_cmd("sqlite")).await?;
        let want = format!("not done: schema {bad} != {cur}");
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains(&want), "{err}");
        assert_eq!(std::fs::read(&db)?, alt, "refused store unchanged");
    }
    std::fs::write(&db, &before)?;

    let mut live = start(home)?;
    let info = ready(home, &mut live).await?;
    let send = |body: Value| {
        let (sock, tok) = (info.socket.clone(), tok.clone());
        async move {
            as_agent(
                &sock,
                &tok,
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/rpc")
                    .header("Content-Type", "application/json"),
                serde_json::to_vec(&body)?,
            )
            .await
        }
    };
    assert_eq!(
        send(json!({"method":"create_board","params":{"slug":"cmp"}})).await?["ok"],
        true
    );
    let big = "x".repeat(60_000);
    let mut last_id = Value::Null;
    for i in 0..300 {
        let r = send(json!({"method":"create_item","params":{"board":"cmp","kind":"task","title":format!("t{i}"),"description":big}})).await?;
        assert_eq!(r["ok"], true, "{r}");
        last_id = r["result"]["item"]["id"].clone();
    }
    assert_eq!(
        send(json!({"method":"delete_item","params":{"item":last_id}})).await?["ok"],
        true
    );
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(live.wait().await?.code(), Some(0));
    let has_marker = || -> std::io::Result<bool> {
        Ok(std::fs::read(&db)?
            .windows(14)
            .any(|w| w == b"vacuum_pending"))
    };
    assert!(has_marker()?, "marker written before kill test");

    let marked = std::fs::read(&db)?;
    let mut non_wal = marked.clone();
    non_wal[18..20].copy_from_slice(&[1, 1]);
    std::fs::write(&db, &non_wal)?;
    let _ = std::fs::remove_file(home.join("board.db-wal"));
    let _ = std::fs::remove_file(home.join("board.db-shm"));
    let (code, out, err) = finished(compact_cmd("sqlite")).await?;
    assert_eq!((code, out.trim()), (Some(0), "done"), "{err}");
    assert!(!has_marker()?, "non-WAL backup compacted");
    std::fs::write(&db, &marked)?;

    let mut victim = compact_cmd("sqlite").kill_on_drop(true).spawn()?;
    let wal = home.join("board.db-wal");
    let wal_len = || std::fs::metadata(&wal).map_or(0, |m| m.len());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while wal_len() == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(wal_len() > 0, "no WAL write before kill");
    victim.kill().await?;
    let killed = victim.wait().await?;
    assert!(!killed.success(), "process killed before completion");
    assert!(has_marker()?, "marker survives mid-vacuum kill");

    let mut next = start(home)?;
    let info = ready(home, &mut next).await?;
    assert!(!has_marker()?, "next start clears marker cleanly");
    rpc(&info.socket, json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(next.wait().await?.code(), Some(0));
    Ok(())
}
