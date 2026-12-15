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
    Command::new(env!("CARGO_BIN_EXE_boardd"))
        .arg("--home")
        .arg(home)
        .args(["--http-addr", "127.0.0.1:0"])
        .env("BOARD_HOME", home)
        .env("BOARD_EXIT_WITH_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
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
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .map_err(|_| "initial shutdown deadline")??;
    assert_eq!(output.status.code(), Some(0));
    let logged = String::from_utf8(output.stderr)?;
    assert!(!logged.contains("delete.shutdown.tasks_unfinished"));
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
    first.wait().await?;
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
    parent.wait().await?;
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
            .output()
            .await?;
        assert!(!output.status.success(), "{address}");
        let message = String::from_utf8(output.stderr)?;
        assert!(message.contains("127.0.0.1"), "{address}: {message}");
        assert!(message.contains("::1"), "{address}: {message}");
        assert!(!PathBuf::from(temp.path()).join("run/daemon.json").exists());
        assert!(!temp.path().join("run/boardd.sock").exists());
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
            "#!/bin/sh\n: > '{1}'\ncat >/dev/null\n: > '{2}'\nenv | grep -c -E '^(FLEET_|CLAUDE_)' > '{0}'\nenv | grep -c '{SECRET}' >> '{0}'\n: > '{3}'\nexit 0\n",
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
        .env("FLEET_SESSION_CREDENTIAL", SECRET)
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
            "delivery_channels":[{"kind":"exec","argv":[relay]}]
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
    assert_eq!(tokio::fs::read_to_string(&count).await?, "0\n0\n");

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

/// Leaves a file and its pending erase record in a stopped daemon's home.
async fn prepare_failed_erase(home: &Path) -> TestResult<PathBuf> {
    const FILE: &[u8] = b"attachment bytes for the restart test";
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
    Ok(file)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_start_erases_a_file_whose_erase_failed() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-erase-")
        .tempdir_in("/tmp")?;
    let home = temp.path();
    let file = prepare_failed_erase(home).await?;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_after_the_collector_starts_ends_after_its_first_erase() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-erase-")
        .tempdir_in("/tmp")?;
    let home = temp.path();
    let file = prepare_failed_erase(home).await?;
    std::fs::create_dir(home.join("run/daemon.json.tmp"))?;

    let mut child = start(home)?;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| "failed start did not exit")??;
    assert_eq!(status.code(), Some(1));
    assert!(!file.exists(), "the first erase did not remove the file");
    assert_eq!(pending_erasures(home).await?.len(), 0);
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
