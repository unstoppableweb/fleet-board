use super::channels::{checked_addresses, signature, webhook_body};
use super::*;
use board_core::{AgentName, DeliveryContent, FleetSessionState, WebhookFormat};
use std::{os::unix::fs::PermissionsExt, path::Path};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn inactive_shutdown() -> watch::Receiver<bool> {
    static SHUTDOWN: std::sync::LazyLock<watch::Sender<bool>> =
        std::sync::LazyLock::new(|| watch::channel(false).0);
    SHUTDOWN.subscribe()
}

#[test]
fn hosted_start_and_frame_require_an_open_grant() {
    let grant = Arc::new(board_store::ReadWatch::default());
    assert!(grant.begin_end());
    let check = SendCheck {
        reads: Some(grant.clone()),
        ..SendCheck::ALWAYS
    };
    let frame = check.owned();
    assert_eq!(check.current(), Err(SendStop::Stale));
    assert_eq!(frame(), Err(SendStop::Stale));
    grant.finish_end(true, true, &[None]);
    assert_eq!(check.current(), Err(SendStop::Stale));
    assert_eq!(frame(), Err(SendStop::Stale));
}

fn agent() -> AgentRef {
    AgentRef {
        id: board_core::AgentId::new(),
        name: AgentName::parse("delivery-test").unwrap(),
        presence: None,
    }
}
fn registration(value: serde_json::Value) -> DeliveryChannelRegistration {
    serde_json::from_value(value).unwrap()
}
/// Writes an executable stub script. The test process never holds the stub
/// open for write: a child writes it to a temporary name in the same directory
/// and the test renames it, so no forked child of a test can keep it busy.
async fn script(path: &Path, source: &str) -> TestResult {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".writing");
    let mut writer = tokio::process::Command::new("/bin/sh")
        .args(["-c", r#"umask 077; cat > "$1" && chmod 700 "$1""#, "sh"])
        .arg(&temp)
        .stdin(std::process::Stdio::piped())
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

async fn wait_for_file(path: &Path) -> TestResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !tokio::fs::try_exists(path).await? {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{} was not written", path.display()).into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

async fn wait_for_lines(path: &Path, count: usize) -> TestResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        if tokio::fs::read_to_string(path)
            .await
            .is_ok_and(|text| text.lines().count() >= count)
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{} did not reach {count} lines", path.display()).into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_stdin_templates_environment_and_exit_codes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("relay");
    let output = dir.path().join("input.json");
    script(
        &path,
        r#"#!/bin/sh
/bin/cat > "$1"
/usr/bin/env > "$1.env"
printf '%s\n' "$2" "$3" "$4" > "$1.args"
"#,
    )
    .await?;
    let agent = agent();
    let message = serde_json::from_value(serde_json::json!({
        "id": board_core::MessageId::new(),
        "recipient": agent.id,
        "sender": "system",
        "kind": "notification",
        "topic": "waiting_on",
        "body": "Which option?",
        "created_at": 1,
    }))?;
    let mut payload =
        DeliveryPayload::from_messages(agent.clone(), &[message], 1, DeliveryContent::Notice);
    payload.session = "session_123".to_owned();
    let expected = serde_json::to_value(&payload)?;
    payload.messages[0].wait_target = Some(AgentName::parse("test-answerer")?);
    let channel = registration(
        serde_json::json!({"kind":"exec","argv":[path,output,"{agent}","{count}","{session}"],"timeout_secs":30}),
    );
    assert_eq!(
        ExecChannel::default()
            .deliver(&channel, "test-channel", &agent, &payload, "key")
            .await,
        Attempt::Delivered
    );
    let recorded: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&output).await?)?;
    assert_eq!(recorded, expected);
    let args = tokio::fs::read_to_string(format!("{}.args", output.display())).await?;
    assert_eq!(
        args,
        format!("delivery-test\n{}\nsession_123\n", payload.unread)
    );
    let env = tokio::fs::read_to_string(format!("{}.env", output.display())).await?;
    assert!(
        env.lines().any(|line| line == "FLEET_NO_START=1"),
        "missing FLEET_NO_START=1 in {env:?}"
    );
    for line in env.lines() {
        let name = line.split('=').next().ok_or("env name")?;
        assert!(
            matches!(
                name,
                "FLEET_NO_START"
                    | "HOME"
                    | "PATH"
                    | "PWD"
                    | "SHLVL"
                    | "_"
                    | "__CF_USER_TEXT_ENCODING"
            ),
            "unexpected env name {name}"
        );
    }
    for code in [75, 1] {
        script(&path, &format!("#!/bin/sh\nexit {code}\n")).await?;
        assert!(matches!(
            ExecChannel::default()
                .deliver(&channel, "test-channel", &agent, &payload, "key")
                .await,
            Attempt::Retry { .. }
        ));
    }
    Ok(())
}

/// Waits until the process is gone, a zombie or exiting. Returns its last
/// state when it is still running at the bound.
async fn wait_until_not_running(pid: &board_core::SignalPid) -> TestResult<Option<String>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let status = tokio::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .await?;
        let state = String::from_utf8_lossy(&status.stdout).trim().to_owned();
        if state.is_empty() || state.starts_with('Z') || state.contains('E') {
            return Ok(None);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Some(state));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_timeout_kills_grandchildren_and_caps_output() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("relay");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    // The descendant reports its pid before the timeout; a socket provides
    // synchronization instead of a sleep in the test.
    script(
        &path,
        &format!(
            r#"#!/bin/sh
/bin/sleep 300 &
child=$!
printf '%s\n' "$child" | /usr/bin/nc -w 30 127.0.0.1 {port}
wait
"#
        ),
    )
    .await?;
    let mut command = tokio::process::Command::new(&path);
    command.env_clear();
    let (expire, deadline) = oneshot::channel();
    let task = tokio::spawn(async move {
        process::run_until("test", command, process::Input::plain(&[]), async move {
            let _ = deadline.await;
        })
        .await
    });
    let (mut connection, _) =
        tokio::time::timeout(Duration::from_secs(60), listener.accept()).await??;
    let mut pid = String::new();
    tokio::io::AsyncBufReadExt::read_line(
        &mut tokio::io::BufReader::new(&mut connection),
        &mut pid,
    )
    .await?;
    drop(connection);
    // A real grandchild's pid, only passed to `ps` (no signal is sent to it).
    let pid = board_core::SignalPid::parse(&pid).ok_or("the grandchild sent no pid over 1")?;
    expire.send(()).map_err(|()| "deadline receiver closed")?;
    assert!(
        tokio::time::timeout(Duration::from_secs(30), task)
            .await??
            .is_err()
    );
    // A killed orphan can still be exiting or a zombie; wait until it is
    // gone. The bound only ends a wait on a process that does not exit.
    if let Some(state) = wait_until_not_running(&pid).await? {
        return Err(format!("grandchild survived: {state}").into());
    }
    script(
        &path,
        "#!/bin/sh\n/usr/bin/head -c 200000 /dev/zero\n/usr/bin/head -c 200000 /dev/zero >&2\n",
    )
    .await?;
    let output = process::run(
        "test",
        tokio::process::Command::new(&path),
        process::Input::plain(&[]),
        Duration::from_secs(30),
    )
    .await
    .map_err(|_| "output process failed")?;
    assert_eq!(output.code, Some(0));
    assert_eq!(output.stdout.len(), 65536);
    assert_eq!(output.stderr.len(), 8192);

    // A relay that exits 0 while a background child keeps its stdout open is a
    // success, decided by its exit status, not a timeout (which would retry
    // and deliver the notice twice). The deadline fires half a second after
    // the relay says it is about to exit. The group kill at the exit ends the
    // child, so the drain finishes well within that half second.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    script(
        &path,
        &format!(
            "#!/bin/sh\n/bin/sleep 300 &\nprintf ok\nprintf x | /usr/bin/nc -w 30 127.0.0.1 {port}\nexit 0\n"
        ),
    )
    .await?;
    let output = process::run_until(
        "test",
        tokio::process::Command::new(&path),
        process::Input::plain(&[]),
        async move {
            if let Ok((connection, _)) = listener.accept().await {
                drop(connection);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        },
    )
    .await
    .map_err(|_| "a relay leaving a background child was treated as a timeout")?;
    assert_eq!(output.code, Some(0));
    // Its output is kept: the group dies at the exit, so
    // the pipes close at once. A fixed 1 s drain dropped it before.
    assert_eq!(
        output.stdout, b"ok",
        "the background child's open pipe dropped the relay's output"
    );
    Ok(())
}

#[test]
fn an_attempt_leaves_room_for_the_post_exit_drain() {
    // The worker's backstop must outlast the channel's own deadline plus the
    // drain, or a relay exiting in its last second would be retried.
    for timeout_secs in [1_u32, 30, 60] {
        let relay = registration(
            serde_json::json!({"kind":"exec","argv":["/relay"],"timeout_secs":timeout_secs}),
        );
        assert!(
            super::attempt_timeout(&relay)
                > Duration::from_secs(u64::from(timeout_secs)) + process::DRAIN_GRACE
        );
    }
}

async fn server(
    status: u16,
) -> Result<(String, tokio::task::JoinHandle<Vec<u8>>), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!(
        "http://localhost:{}/session/session_123/prompt_async",
        listener.local_addr()?.port()
    );
    let handle = tokio::spawn(async move {
        // A connection that closes before its body is complete (a client
        // that failed the request) is kept and the next one is accepted:
        // the result holds the bytes of every connection.
        let mut received = Vec::new();
        loop {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(30), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            let complete = loop {
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                if n == 0 {
                    break false;
                }
                request.extend_from_slice(&buffer[..n]);
                if let Some(end) = request.windows(4).position(|value| value == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap();
                    if request.len() >= end + 4 + length {
                        break true;
                    }
                }
            };
            received.extend_from_slice(&request);
            if complete {
                socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nRetry-After: 2\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                return received;
            }
        }
    });
    Ok((url, handle))
}

/// A listener for the rows whose receiver must get nothing. It never
/// answers, and it counts the body bytes (the bytes after the request head)
/// of every connection as they arrive, also of a request that never
/// completes. Send on the returned sender to stop it; it then reads each
/// open connection to its end, and its result is the count.
async fn body_counter() -> TestResult<(
    String,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<TestResult<usize>>,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!(
        "http://localhost:{}/session/session_123/prompt_async",
        listener.local_addr()?.port()
    );
    let (stop, mut stopped) = oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            // Ready connections come first: the stop ends the loop only when
            // no connection waits to be accepted.
            tokio::select! {
                biased;
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted?;
                    connections.spawn(async move {
                        let mut request = Vec::new();
                        let mut buffer = [0; 4096];
                        loop {
                            let n = tokio::time::timeout(
                                Duration::from_secs(30),
                                socket.read(&mut buffer),
                            )
                            .await
                            .map_err(|_| "a connection stayed open")??;
                            if n == 0 {
                                break;
                            }
                            request.extend_from_slice(&buffer[..n]);
                        }
                        let body = request
                            .windows(4)
                            .position(|value| value == b"\r\n\r\n")
                            .map_or(0, |end| request.len() - end - 4);
                        TestResult::Ok(body)
                    });
                }
                _ = &mut stopped => break,
            }
        }
        let mut body = 0;
        while let Some(joined) = connections.join_next().await {
            body += joined??;
        }
        TestResult::Ok(body)
    });
    Ok((url, stop, handle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_formats_signatures_status_and_secret_permissions() -> TestResult {
    let home = tempfile::tempdir()?;
    let agent = agent();
    let secrets = home.path().join("secrets").join(agent.id.to_string());
    tokio::fs::create_dir_all(&secrets).await?;
    let secret = secrets.join("relay");
    tokio::fs::write(&secret, b"test-secret").await?;
    tokio::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).await?;
    let webhook = WebhookChannel {
        home: home.path().to_path_buf(),
        allow_remote_https: false,
    };
    let payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    for (status, format) in [
        (204, "board_v1"),
        (503, "board_v1"),
        (400, "board_v1"),
        (302, "board_v1"),
        (204, "opencode_v1"),
    ] {
        let (url, server) = server(status).await?;
        let channel = registration(
            serde_json::json!({"kind":"webhook","url":url,"format":format,"secret":"relay","timeout_secs":20}),
        );
        let result = webhook
            .deliver(
                &channel,
                "test-channel",
                &agent,
                &payload,
                "stable-batch-key",
            )
            .await;
        match status {
            204 => assert_eq!(result, Attempt::Delivered),
            503 => assert!(matches!(
                result,
                Attempt::Retry {
                    retry_after: Some(delay),
                    ..
                } if delay == Duration::from_secs(2)
            )),
            _ => assert!(matches!(result, Attempt::Dead(_))),
        }
        let request = server.await?;
        let end = request
            .windows(4)
            .position(|value| value == b"\r\n\r\n")
            .ok_or("headers missing")?;
        let headers = String::from_utf8_lossy(&request[..end]);
        assert!(
            headers
                .to_lowercase()
                .contains("idempotency-key: stable-batch-key")
        );
        let sig = headers
            .lines()
            .find_map(|line| line.strip_prefix("x-board-signature: "))
            .ok_or("signature missing")?;
        let timestamp = sig
            .strip_prefix("t=")
            .and_then(|value| value.split(',').next())
            .ok_or("timestamp missing")?
            .parse()?;
        assert_eq!(
            sig,
            signature(b"test-secret", timestamp, &request[end + 4..])
                .map_err(|()| "signing failed")?
        );
        let authorization = headers.lines().find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.trim())
        });
        if format == "opencode_v1" {
            // No Debug print: the header holds the webhook secret.
            assert!(
                authorization == Some("Basic b3BlbmNvZGU6dGVzdC1zZWNyZXQ="),
                "the opencode webhook has another Authorization header"
            );
        } else {
            assert!(authorization.is_none());
        }
        let format = if format == "board_v1" {
            WebhookFormat::BoardV1
        } else {
            WebhookFormat::OpencodeV1
        };
        assert_eq!(
            &request[end + 4..],
            webhook_body(format, &payload).map_err(|()| "encoding failed")?
        );
    }
    assert_eq!(
        signature(b"test-secret", 123, b"hello").map_err(|()| "signature")?,
        "t=123,v1=1dc95ff196009a707e89df6f8d3081622babde35e3d2bc50b208e23a8de1d187"
    );
    tokio::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).await?;
    let channel = registration(
        serde_json::json!({"kind":"webhook","url":"http://127.0.0.1:9/","secret":"relay"}),
    );
    assert!(matches!(
        webhook
            .deliver(&channel, "test-channel", &agent, &payload, "key")
            .await,
        Attempt::Dead(_)
    ));
    tokio::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).await?;
    let other = home.path().join("other-agent-secrets");
    tokio::fs::rename(&secrets, &other).await?;
    tokio::fs::symlink(&other, &secrets).await?;
    assert!(
        matches!(
            webhook
                .deliver(&channel, "test-channel", &agent, &payload, "key")
                .await,
            Attempt::Dead(_)
        ),
        "a secret namespace cannot be redirected through a symlink"
    );

    Ok(())
}

#[test]
fn webhook_refuses_any_unchecked_address_and_remote_http() {
    let url = url::Url::parse("http://example.test/notify").unwrap();
    let local = "127.0.0.1:80".parse().unwrap();
    let remote = "192.0.2.42:80".parse().unwrap();
    assert!(checked_addresses(&url, &[local], false));
    assert!(!checked_addresses(&url, &[local, remote], false));
    assert!(!checked_addresses(&url, &[remote], true));
    assert!(!checked_addresses(&url, &[], false));
    let https = url::Url::parse("https://example.test/notify").unwrap();
    assert!(checked_addresses(&https, &[remote], true));
}

/// A fake `fleet` that records argv and stdin. `$FLEET_HOME/old` makes guarded
/// sends fail with an old-fleet exit code; `refusal` injects one exit-5 error.
const FAKE_FLEET: &str = r#"#!/bin/sh
if [ "$*" = 'daemon status' ]; then
  printf '%s\n' "$*" >> "$FLEET_HOME/calls"
  if [ -f "$FLEET_HOME/down" ]; then exit 3; fi
  exit 0
fi
if [ "$1" = --no-start ]; then
  shift
  if [ -f "$FLEET_HOME/stdout" ]; then /bin/cat "$FLEET_HOME/stdout"; fi
  if [ -f "$FLEET_HOME/legacy" ]; then
    printf '%s\n' "$*" >> "$FLEET_HOME/rejected"
    /bin/cat "$FLEET_HOME/legacy" >&2
    exit 2
  fi
elif [ ! -f "$FLEET_HOME/legacy" ]; then
  : > "$FLEET_HOME/started"
  exit 1
fi
printf '%s\n' "$*" >> "$FLEET_HOME/calls"
printf '%s\n' "$*" >> "$FLEET_HOME/argv"
if [ -f "$FLEET_HOME/offline" ]; then
  /bin/cat "$FLEET_HOME/offline" >&2
  exit 3
fi
state=$(/bin/cat "$FLEET_HOME/state")
if [ "$3" = show ]; then
 if [ -f "$FLEET_HOME/scopes/$4.err" ]; then /bin/cat "$FLEET_HOME/scopes/$4.err" >&2; exit 1; fi
 if [ -f "$FLEET_HOME/scopes/$4" ]; then
  /bin/cat "$FLEET_HOME/scopes/$4"
  exit 0
 fi
 # Fleet's SessionState is internally tagged (`"state": {"state": …}`).
 case "$state" in
  running) printf '{"id":"ses_test","state":{"state":"running","turn":"trn_1"}}\n' ;;
  *) printf '{"id":"ses_test","state":{"state":"%s"}}\n' "$state" ;;
 esac
 exit 0
fi
case "$*" in
 *--if-state*)
  if [ -f "$FLEET_HOME/old" ]; then
   old=$(/bin/cat "$FLEET_HOME/old")
   if [ "$old" = 5 ]; then printf 'fleet: daemon lacks send_turn.options\n' >&2; fi
   exit "$old"
  fi
  if [ -f "$FLEET_HOME/refusal" ]; then
   /bin/cat "$FLEET_HOME/refusal" >&2
   /bin/rm "$FLEET_HOME/refusal"
   exit 5
  fi
  for arg in "$@"; do states="$arg"; done
  case ",$states," in
   *",$state,"*) ;;
   *) printf '{"error":{"code":"state_mismatch","actual_state":"%s"}}\n' "$state" >&2; exit 4 ;;
  esac
  if [ "$state" = running ]; then
   case "$*" in *--steer*) ;; *) exit 2 ;; esac
  fi
  ;;
esac
/bin/cat > "$FLEET_HOME/stdin"
"#;

async fn fake_fleet(dir: &std::path::Path) -> TestResult<FleetChannel> {
    let fleet = dir.join("fleet");
    script(&fleet, FAKE_FLEET).await?;
    warm_up_fake_fleet(&fleet, dir).await?;
    Ok(FleetChannel::with_path(dir.as_os_str().to_owned()))
}

/// Runs a freshly written fake `fleet` once, against its own throwaway home,
/// before any asserted attempt. The first exec of a new script can stall for
/// tens of seconds on a loaded macOS host while the system assesses it, which
/// is longer than the 30 s deadline the channel gives each `fleet` call, so an
/// asserted attempt would time out and read as a retry. The
/// wait is for the script to have run, with a generous bound.
async fn warm_up_fake_fleet(fleet: &Path, dir: &Path) -> TestResult {
    let home = dir.join("warm-up");
    tokio::fs::create_dir_all(&home).await?;
    tokio::fs::write(home.join("state"), "idle").await?;
    let status = tokio::time::timeout(
        Duration::from_secs(180),
        tokio::process::Command::new(fleet)
            .args(["--no-start", "--json", "session", "show", "ses_warm_up"])
            .env("FLEET_HOME", &home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await??;
    if !status.success() {
        return Err(format!("fake fleet warm-up exited with {status}").into());
    }
    Ok(())
}

async fn repoint_fixture(
    dir: &Path,
    now: Timestamp,
) -> TestResult<(Arc<dyn Store>, board_core::AgentId, String, DeliveryBatch)> {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};

    let db_path = dir.join("repoint.db");
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let digest = TokenDigest::new([92; 32]);
    let channel_registration = registration(serde_json::json!({
        "kind":"fleet",
        "session":"ses_current",
        "fleet_home":dir,
        "wake":["idle"]
    }));
    let agent = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("repoint-worker")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![channel_registration],
            },
            digest,
        )
        .await?
        .value;
    let actor = ActorRef::Agent {
        agent: AgentRef::from(&agent),
        token_digest: digest,
    };
    store
        .send_message(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp(now.0.saturating_add(1)),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![agent.id],
                subject: None,
                body: MessageBody::parse("private repoint fixture")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    let channel_id = agent.delivery_channels[0].id.clone();
    store
        .repoint_fleet_channel(
            &WriteCtx {
                actor,
                now: Timestamp(now.0.saturating_add(2)),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            agent.id,
            channel_id.clone(),
            "ses_pending".to_owned(),
        )
        .await?;
    let batch = store
        .claim_delivery(
            Timestamp(now.0.saturating_add(3)),
            &board_store::ChannelExclusion::new(),
        )
        .await?
        .ok_or("repoint batch missing")?;
    Ok((store, agent.id, channel_id, batch))
}

#[derive(Debug)]
struct FleetStatus(Result<i32, process::RunError>);

#[async_trait::async_trait]
impl super::channels::FleetRunner for FleetStatus {
    async fn run(
        &self,
        command: tokio::process::Command,
        _input: process::Input<'_>,
        _timeout: Duration,
    ) -> Result<process::ProcessOutput, process::RunError> {
        assert!(command.as_std().get_args().eq(["daemon", "status"]));
        Ok(process::ProcessOutput {
            code: Some(self.0?),
            stdout: Vec::new(),
            stdout_complete: true,
            stderr: Vec::new(),
            cut: false,
        })
    }
}

#[tokio::test]
async fn fleet_status_must_succeed_before_a_session_command() {
    use process::RunError::{MaybeStarted, Timeout};
    let agent = agent();
    let payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    let channel = registration(serde_json::json!({"kind":"fleet","session":"ses_test"}));
    for status in [Ok(3), Ok(2), Ok(5), Err(Timeout), Err(MaybeStarted)] {
        let fleet = FleetChannel::with_runner(Arc::new(FleetStatus(status)));
        let result = fleet
            .deliver(&channel, "test", &agent, &payload, "key")
            .await;
        if status == Ok(3) {
            assert_eq!(result, Attempt::Wait);
        } else {
            assert!(matches!(result, Attempt::Retry { .. }));
            let reason = result.failure().unwrap().reason;
            assert_ne!(reason, DeliveryFailureReason::MaybeStarted);
        }
    }
    let fleet = FleetChannel::with_runner(Arc::new(FleetStatus(Ok(0))));
    let mut job = fleet.start_job(&channel).await.unwrap();
    job.deadline = tokio::time::Instant::now() + Duration::from_secs(14);
    let result = job
        .deliver_checked(&channel, "test", &payload, None, &SendCheck::ALWAYS)
        .await
        .unwrap();
    assert!(matches!(result, Attempt::Retry { .. }));
    assert_eq!(
        result.failure().unwrap().reason,
        DeliveryFailureReason::Timeout
    );
}

#[tokio::test]
async fn fleet_down_waits_before_the_job_then_delivers_once() -> TestResult {
    Box::pin(fleet_availability(false)).await
}

#[tokio::test]
async fn hosted_shutdown_stops_fleet_before_status() -> TestResult {
    let dir = tempfile::tempdir()?;
    let channel = registration(serde_json::json!({"kind":"fleet","session":"ses_test"}));
    let (store, batch) = claimed_channel(dir.path(), channel).await?;
    store.set_admin_grants_only(true);
    let scripted = Arc::new(ScriptedFleet::default());
    let fleet = Arc::new(FleetChannel::with_runner(scripted.clone()));
    let (_shutdown, stopping) = watch::channel(true);
    let epochs = || Disables::default().watch(batch.agent.id, stopping.clone());
    let webhook = || transports(dir.path()).webhook;
    let (mut probe, answer) = manual_probe(batch.channel.clone());
    probe.agent = batch.agent.clone();
    let recovery = ChannelProbe {
        agent: batch.agent.clone(),
        channel: batch.channel.clone(),
        session: String::new(),
    };
    tokio::time::timeout(DECISION_BUDGET, async {
        deliver_batch(
            store.clone(),
            ExecChannel::default(),
            webhook(),
            fleet.clone(),
            batch.clone(),
            store.redaction_generation().finished,
            epochs(),
            None,
        )
        .await;
        deliver_probe(store.clone(), webhook(), fleet.clone(), probe, epochs()).await;
        deliver_channel_probe(store.clone(), webhook(), fleet, recovery, epochs()).await;
    })
    .await?;
    assert!(scripted.commands.lock().unwrap().is_empty());
    assert!(store.delivery_is_current(&batch).await?);
    assert_eq!(answer.await??.failure, None);
    Ok(())
}

#[tokio::test]
async fn hosted_fleet_checks_shutdown_and_the_job_deadline_after_status() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, _, mut batch) = repoint_fixture(dir.path(), Timestamp::now()).await?;
    store.set_admin_grants_only(true);
    let scripted = Arc::new(ScriptedFleet::default());
    let fleet = FleetChannel::with_runner(scripted.clone());
    let job = fleet.start_job(&batch.channel.registration).await.unwrap();
    let (_shutdown, stopping) = watch::channel(true);
    let result = settle_pending_repoint(
        store.as_ref(),
        &job,
        agent,
        &mut batch.channel,
        Some(&stopping),
    )
    .await;
    assert!(matches!(result, RepointSettlement::Stale));
    assert_eq!(*scripted.commands.lock().unwrap(), ["status"]);
    advance_transport_clock().await;
    assert_eq!(
        hosted_deadline(store.as_ref(), &batch.channel, &job),
        Some(job.deadline)
    );
    Ok(())
}

#[tokio::test]
async fn hosted_recovery_records_a_lookup_timeout_and_keeps_the_repoint() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, id, batch) = repoint_fixture(dir.path(), Timestamp::now()).await?;
    store.set_admin_grants_only(true);
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Dead,
            Some(channels::failure(DeliveryFailureReason::UnauthorizedCaller)),
            Timestamp::now(),
        )
        .await?;
    let channel = latest_delivery_channel(store.as_ref(), agent, &id)
        .await
        .ok_or("channel")?;
    let probe = ChannelProbe {
        agent: batch.agent,
        channel,
        session: String::new(),
    };
    let scripted = Arc::new(ScriptedFleet::default());
    scripted.hang.store(true, Ordering::SeqCst);
    let run = deliver_channel_probe(
        store.clone(),
        transports(dir.path()).webhook,
        Arc::new(FleetChannel::with_runner(scripted.clone())),
        probe,
        Disables::default().watch(agent, inactive_shutdown()),
    );
    assert!(tokio::time::timeout(DECISION_BUDGET, run).await?.is_none());
    assert_eq!(*scripted.commands.lock().unwrap(), ["status", "show"]);
    let channel = latest_delivery_channel(store.as_ref(), agent, &id)
        .await
        .ok_or("channel")?;
    assert_eq!(channel.pending_session.as_deref(), Some("ses_pending"));
    assert_eq!(channel.state, board_core::DeliveryChannelState::Degraded);
    assert_eq!(
        channel.last_error.map(|error| error.reason),
        Some(DeliveryFailureReason::Timeout)
    );
    Ok(())
}

#[tokio::test]
async fn hosted_fleet_preserves_the_repoint_and_claim_across_a_status_wait() -> TestResult {
    Box::pin(fleet_availability(true)).await
}

async fn fleet_availability(hosted: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let fleet = Arc::new(fake_fleet(home).await?);
    let (store, agent_id, _, batch) = repoint_fixture(home, Timestamp::now()).await?;
    store.set_admin_grants_only(hosted);
    let missing = FleetChannel::new(None);
    let Err(failure) = missing.start_job(&batch.channel.registration).await else {
        panic!("missing executable allowed a job");
    };
    assert_eq!(
        failure.failure().unwrap().reason,
        DeliveryFailureReason::FleetNotFound
    );
    let key = batch.key.clone();
    let deliver = |batch, transport| {
        deliver_batch(
            Arc::clone(&store),
            ExecChannel::default(),
            transports(home).webhook,
            transport,
            batch,
            store.redaction_generation().finished,
            Disables::default().watch(agent_id, inactive_shutdown()),
            None,
        )
    };
    let reclaim = || async {
        store
            .claim_delivery(
                Timestamp(Timestamp::now().0 + 600_000),
                &board_store::ChannelExclusion::new(),
            )
            .await
    };
    tokio::fs::create_dir(home.join("scopes")).await?;
    for session in ["ses_current", "ses_pending"] {
        tokio::fs::write(
            home.join("scopes").join(session),
            r#"{"worktree_id":"same","project_id":"same"}"#,
        )
        .await?;
    }
    tokio::fs::write(home.join("state"), "idle").await?;
    tokio::fs::write(home.join("down"), "").await?;
    assert!(deliver(batch, fleet.clone()).await.is_none());
    let retry = reclaim().await?.ok_or("missing retry")?;
    assert_eq!(retry.key, key);
    assert_eq!(retry.failing_ms, 0);
    assert_eq!(
        retry.channel.pending_session.as_deref(),
        Some("ses_pending")
    );
    assert!(!home.join("started").exists());
    assert!(!home.join("stdin").exists());
    tokio::fs::remove_file(home.join("down")).await?;
    tokio::fs::write(home.join("offline"), DAEMON_DOWN).await?;
    assert!(deliver(retry, fleet.clone()).await.is_none());
    let retry = reclaim().await?.ok_or("lost notice after status")?;
    assert!(!home.join("started").exists());
    assert_eq!(retry.key, key);
    assert_eq!(retry.failing_ms, 0);
    assert_eq!(
        retry.channel.pending_session.as_deref(),
        Some("ses_pending")
    );
    assert!(retry.channel.last_error.is_none());
    tokio::fs::remove_file(home.join("offline")).await?;
    let (entered, due) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    let paused = FleetChannel::with_runner(Arc::new(ScriptedFleet {
        pause_status: true,
        inside_show: std::sync::Mutex::new(Some(entered)),
        leave_show: Mutex::new(Some(released)),
        ..Default::default()
    }));
    let supersede = async {
        due.await.unwrap();
        finish_batch(store.as_ref(), &retry, Attempt::Wait).await;
        resume.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(deliver(retry.clone(), Arc::new(paused)), supersede);
    assert!(result.is_none());
    assert!(!home.join("stdin").exists());
    let next = reclaim().await?.ok_or("missing superseded claim")?;
    assert_eq!(next.key, key);
    assert!(deliver(next, fleet).await.is_none());
    assert!(home.join("stdin").exists());
    assert!(reclaim().await?.is_none());
    assert_eq!(
        tokio::fs::read_to_string(home.join("calls"))
            .await?
            .lines()
            .collect::<Vec<_>>(),
        [
            "daemon status",
            "daemon status",
            "--json session show ses_current",
            "daemon status",
            "--json session show ses_current",
            "--json session show ses_pending",
            "--json session send ses_pending - --if-state idle",
        ]
    );
    Ok(())
}

async fn repoint_worker_case(
    current_worktree: &str,
    pending_worktree: &str,
    current_project: &str,
    pending_project: &str,
    wait_then_retry: bool,
    pending_error: Option<&str>,
) -> TestResult<(Vec<String>, board_core::DeliveryChannel)> {
    let dir = tempfile::tempdir()?;
    let scopes = dir.path().join("scopes");
    tokio::fs::create_dir_all(&scopes).await?;
    tokio::fs::write(
        dir.path().join("state"),
        if wait_then_retry { "stopped" } else { "idle" },
    )
    .await?;
    tokio::fs::write(
        scopes.join("ses_current"),
        serde_json::to_vec(&serde_json::json!({
            "session":{"worktree_id":current_worktree,"project_id":current_project}
        }))?,
    )
    .await?;
    tokio::fs::write(
        scopes.join("ses_pending"),
        serde_json::to_vec(&serde_json::json!({
            "session":{"worktree_id":pending_worktree,"project_id":pending_project}
        }))?,
    )
    .await?;

    if let Some(stderr) = pending_error {
        tokio::fs::write(scopes.join("ses_pending.err"), stderr).await?;
    }
    let now = Timestamp::now();
    let (store, agent_id, channel_id, batch) = repoint_fixture(dir.path(), now).await?;
    let fleet = Arc::new(fake_fleet(dir.path()).await?);
    deliver_batch(
        Arc::clone(&store),
        ExecChannel::default(),
        WebhookChannel {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
        },
        fleet,
        batch,
        store.redaction_generation().finished,
        Disables::default().watch(agent_id, inactive_shutdown()),
        None,
    )
    .await;
    if wait_then_retry {
        tokio::fs::write(dir.path().join("state"), "idle").await?;
        let retry = store
            .claim_delivery(
                Timestamp(now.0.saturating_add(600_000)),
                &board_store::ChannelExclusion::new(),
            )
            .await?
            .ok_or("waited repoint batch was not reclaimed")?;
        deliver_batch(
            Arc::clone(&store),
            ExecChannel::default(),
            WebhookChannel {
                home: dir.path().to_path_buf(),
                allow_remote_https: false,
            },
            Arc::new(fake_fleet(dir.path()).await?),
            retry,
            store.redaction_generation().finished,
            Disables::default().watch(agent_id, inactive_shutdown()),
            None,
        )
        .await;
    }
    let updated = store
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?
        .delivery_channels
        .into_iter()
        .find(|channel| channel.id == channel_id)
        .ok_or("repoint channel missing")?;
    let args = tokio::fs::read_to_string(dir.path().join("argv"))
        .await?
        .lines()
        .map(str::to_owned)
        .collect();
    Ok((args, updated))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_accepts_same_worktree_fleet_repoint_before_sending() -> TestResult {
    let (args, channel) = repoint_worker_case(
        "worktree-one",
        "worktree-one",
        "project-one",
        "project-one",
        true,
        None,
    )
    .await?;
    assert!(matches!(
        channel.registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_pending"
    ));
    assert!(channel.pending_session.is_none());
    assert!(channel.repoint_refused.is_none());
    assert_eq!(
        args,
        [
            "--json session show ses_current",
            "--json session show ses_pending",
            "--json session send ses_pending - --if-state idle",
            "--json session send ses_pending - --if-state idle"
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_probe_admission_reserves_the_reap_bound() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, _batch, pid_file) = backstop_case(dir.path()).await?;
    script(
        &dir.path().join("relay.sh"),
        "#!/bin/sh\necho $$ > \"$1\"\n",
    )
    .await?;
    let stored = store.get_agent(&board_core::AgentLookup::Id(agent)).await?;
    let channel = stored.delivery_channels[0].clone();
    let limit = attempt_timeout(&channel.registration) + process::REAP_BOUND;
    assert_eq!(limit, Duration::from_secs(5 + 2 + 10));
    // The clock is held: both probes read the same instant, and the timeouts
    // of the attempt do not fire, so the row does not depend on the time that
    // passes between its steps.
    let now = tokio::time::Instant::now();
    let held = process::Seams {
        probe_now: Some(now),
        hold_attempt_timeout: true,
        ..process::Seams::default()
    };
    let probe_with = |slack: Duration, late: bool| {
        let (mut probe, answer) = manual_probe(channel.clone());
        probe.agent = AgentRef::from(&stored);
        probe.deadline = if late {
            now + limit - slack
        } else {
            now + limit + slack
        };
        (probe, answer)
    };
    let deliver = |probe: Probe| {
        let epochs = Disables::default().watch(probe.agent.id, inactive_shutdown());
        process::SEAMS.scope(
            held.clone(),
            deliver_probe(
                Arc::clone(&store),
                WebhookChannel {
                    home: dir.path().to_path_buf(),
                    allow_remote_https: false,
                },
                Arc::new(FleetChannel::default()),
                probe,
                epochs,
            ),
        )
    };
    let (late, answer) = probe_with(Duration::from_millis(1), true);
    assert!(deliver(late).await.is_none());
    let result = answer.await??;
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert_eq!(result.failure, None);
    assert!(!pid_file.exists(), "no probe runs past its admission");
    let (in_time, answer) = probe_with(Duration::from_millis(1), false);
    assert!(
        tokio::time::timeout(Duration::from_secs(30), deliver(in_time))
            .await?
            .is_none()
    );
    let result = answer.await??;
    assert!(pid_file.exists(), "an admitted probe ran its transport");
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
    Ok(())
}

#[tokio::test]
async fn manual_probe_checks_its_deadline_after_the_credential_read() -> TestResult {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir()?;
    let (store, agent_id, _batch, pid_file) = backstop_case(dir.path()).await?;
    script(
        &dir.path().join("relay.sh"),
        "#!/bin/sh\necho $$ > \"$1\"\n",
    )
    .await?;
    let agent = store
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?;
    let (mut probe, answer) = manual_probe(agent.delivery_channels[0].clone());
    probe.agent = AgentRef::from(&agent);
    probe.requester = board_core::ActorRef::Agent {
        agent: probe.agent.clone(),
        token_digest: board_core::TokenDigest::new([72; 32]),
    };
    probe.deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let (paused, reading) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    let seams = process::Seams {
        credential_read: Some(Arc::new(std::sync::Mutex::new(Some((paused, released))))),
        ..Default::default()
    };
    let elapsed = Arc::clone(&seams.probe_elapsed);
    let transports = transports(dir.path());
    let epochs = Disables::default().watch(probe.agent.id, inactive_shutdown());
    let task = tokio::spawn(process::SEAMS.scope(
        seams,
        deliver_probe(store, transports.webhook, transports.fleet, probe, epochs),
    ));
    tokio::time::timeout(Duration::from_secs(10), reading).await??;
    elapsed.store(61_000, Ordering::Relaxed);
    resume
        .send(())
        .map_err(|()| "the credential read waits for its gate")?;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), task)
            .await??
            .is_none()
    );
    assert!(
        !pid_file.exists(),
        "the probe starts no transport past its deadline"
    );
    let result = answer.await??;
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert_eq!(result.failure, None);
    Ok(())
}

#[tokio::test]
async fn an_overdue_repoint_lookup_stops_the_repoint_until_its_reap() -> TestResult {
    let dir = tempfile::tempdir()?;
    let scopes = dir.path().join("scopes");
    tokio::fs::create_dir_all(&scopes).await?;
    tokio::fs::write(dir.path().join("state"), "idle").await?;
    for session in ["ses_current", "ses_pending"] {
        tokio::fs::write(
            scopes.join(session),
            r#"{"session":{"worktree_id":"worktree-one","project_id":"project-one"}}"#,
        )
        .await?;
    }
    let fleet = Arc::new(fake_fleet(dir.path()).await?);
    let (store, agent_id, channel_id, batch) =
        repoint_fixture(dir.path(), Timestamp::now()).await?;
    let (release, mut held) = watch::channel(false);
    let reap = tokio::spawn(async move {
        let _ = held.wait_for(|confirmed| *confirmed).await;
    });
    let seams = process::Seams {
        lookup_timeout: Some(Duration::from_secs(3)),
        lookup_reap: Some(Arc::new(Mutex::new(Some(reap)))),
        bound: Some(Duration::ZERO),
        ..Default::default()
    };
    let overdue = process::SEAMS
        .scope(
            seams,
            deliver_batch(
                Arc::clone(&store),
                ExecChannel::default(),
                transports(dir.path()).webhook,
                Arc::clone(&fleet),
                batch,
                store.redaction_generation().finished,
                Disables::default().watch(agent_id, inactive_shutdown()),
                None,
            ),
        )
        .await
        .ok_or("the batch hands over its overdue reap")?;
    let argv = || tokio::fs::read_to_string(dir.path().join("argv"));
    assert_eq!(
        argv().await?.lines().collect::<Vec<_>>(),
        ["--json session show ses_current"]
    );
    let channel = || async {
        let channel = store
            .get_agent(&board_core::AgentLookup::Id(agent_id))
            .await?
            .delivery_channels
            .into_iter()
            .find(|channel| channel.id == channel_id)
            .ok_or("the repoint channel exists")?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(channel)
    };
    let mut pending: board_core::DeliveryChannel = channel().await?;
    assert_eq!(pending.pending_session.as_deref(), Some("ses_pending"));
    assert!(pending.repoint_refused.is_none());
    release.send(true)?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), overdue.wait()).await?,
        0
    );
    let job = fleet.start_job(&pending.registration).await.unwrap();
    let current = scopes.join("ses_current");
    let valid = tokio::fs::read_to_string(&current).await?;
    let oversized = format!("{valid}{}x", " ".repeat(64 * 1024 - valid.len()));
    for reply in ["", "{", "{}", &oversized] {
        tokio::fs::write(&current, reply).await?;
        let result =
            settle_pending_repoint(store.as_ref(), &job, agent_id, &mut pending, None).await;
        assert!(matches!(
            result,
            RepointSettlement::Deferred(Attempt::Retry { .. })
        ));
        let stored = channel().await?;
        assert_eq!(stored.pending_session.as_deref(), Some("ses_pending"));
    }
    tokio::fs::write(&current, valid).await?;
    let settled = settle_pending_repoint(store.as_ref(), &job, agent_id, &mut pending, None).await;
    assert!(matches!(settled, RepointSettlement::Ready(Some(session)) if session == "ses_pending"));
    assert!(pending.pending_session.is_none());
    assert_eq!(
        argv().await?.lines().collect::<Vec<_>>(),
        [
            "--json session show ses_current",
            "--json session show ses_current",
            "--json session show ses_current",
            "--json session show ses_current",
            "--json session show ses_current",
            "--json session show ses_current",
            "--json session show ses_pending"
        ]
    );
    Ok(())
}

#[derive(Debug)]
pub(super) struct SchedulerSeed {
    failed_reap: bool,
    sample: std::sync::Mutex<Option<oneshot::Sender<(bool, bool)>>>,
    release_channels: std::sync::Mutex<Vec<String>>,
    release_each_pass: std::sync::Mutex<VecDeque<(oneshot::Sender<()>, tokio::task::AbortHandle)>>,
}

impl SchedulerSeed {
    fn new(failed_reap: bool) -> (Arc<Self>, oneshot::Receiver<(bool, bool)>) {
        let (sample, received) = oneshot::channel();
        (
            Arc::new(Self {
                failed_reap,
                sample: std::sync::Mutex::new(Some(sample)),
                release_channels: std::sync::Mutex::new(Vec::new()),
                release_each_pass: std::sync::Mutex::new(VecDeque::new()),
            }),
            received,
        )
    }

    fn release_each_pass(channels: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            failed_reap: false,
            sample: std::sync::Mutex::new(None),
            release_channels: std::sync::Mutex::new(channels),
            release_each_pass: std::sync::Mutex::new(VecDeque::new()),
        })
    }

    pub(super) async fn prepare(
        &self,
        reservations: &mut Reservations,
        deliveries: &mut Jobs,
        recoveries: &mut Jobs,
    ) {
        let channels = std::mem::take(&mut *self.release_channels.lock().unwrap());
        if !channels.is_empty() {
            let mut queued = self.release_each_pass.lock().unwrap();
            for channel in channels {
                let (go, wait) = oneshot::channel::<()>();
                let handle = deliveries.spawn(async move {
                    let _ = wait.await;
                    None
                });
                reservations
                    .channels
                    .insert(channel.clone(), Reservation::Running);
                reservations.tasks.insert(handle.id(), channel);
                queued.push_back((go, handle));
            }
            return;
        }
        if self.failed_reap {
            let reap = tokio::spawn(std::future::pending::<()>());
            reap.abort();
            reservations.start(deliveries, "held".to_owned(), async move {
                Some(process::Overdue::of(vec![reap]))
            });
            reservations.job_ended(deliveries.join_next_with_id().await.unwrap());
            let ended = reservations.reaps.join_next_with_id().await.unwrap();
            reservations.reap_ended(ended);
            return;
        }
        let reap = reservations.reaps.spawn(async { 0 });
        reservations.hold("held".to_owned());
        reservations.tasks.insert(reap.id(), "held".to_owned());
        let mut ready = vec![reap];
        let recovery = recoveries.spawn(async { None });
        reservations
            .channels
            .insert("recovery".to_owned(), Reservation::Running);
        reservations
            .tasks
            .insert(recovery.id(), "recovery".to_owned());
        ready.push(recovery);
        for index in 0..DELIVERY_SLOTS {
            let delivery = deliveries.spawn(async { None });
            let channel = format!("delivery-{index}");
            reservations
                .channels
                .insert(channel.clone(), Reservation::Running);
            reservations.tasks.insert(delivery.id(), channel);
            ready.push(delivery);
        }
        while ready.iter().any(|job| !job.is_finished()) {
            tokio::task::yield_now().await;
        }
    }

    pub(super) async fn before_second_join(&self) {
        let next = self.release_each_pass.lock().unwrap().pop_front();
        if let Some((go, handle)) = next {
            let _ = go.send(());
            while !handle.is_finished() {
                tokio::task::yield_now().await;
            }
        }
    }

    pub(super) fn observe(&self, reservations: &Reservations, recoveries: &Jobs) {
        if let Some(sample) = self.sample.lock().unwrap().take() {
            let _ = sample.send((
                !reservations.channels.contains_key("held"),
                recoveries.is_empty(),
            ));
        }
    }
}

#[tokio::test]
async fn ready_reaps_and_recoveries_are_served_in_the_same_scheduler_pass() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (seed, sample) = SchedulerSeed::new(false);
    let (_probes, receiver) = mpsc::channel(1);
    let (_nudges, nudges) = mpsc::channel(1);
    let (shutdown, stop) = watch::channel(false);
    let worker = tokio::spawn(process::SEAMS.scope(
        process::Seams {
            scheduler: Some(seed),
            ..Default::default()
        },
        run(
            empty_store(dir.path()).await?,
            Disables::default(),
            delivery_config(dir.path()),
            Arc::default(),
            receiver,
            nudges,
            stop,
        ),
    ));
    let completed = tokio::time::timeout(Duration::from_secs(10), sample).await??;
    shutdown.send(true)?;
    worker.await?;
    assert_eq!(completed, (true, true));
    Ok(())
}

fn delivery_config(dir: &Path) -> DeliveryConfig {
    DeliveryConfig {
        home: dir.to_path_buf(),
        allow_remote_https: false,
        fleet_bin: None,
    }
}

#[tokio::test]
async fn daemon_status_counts_held_channels_and_unresolved_reaps() -> TestResult {
    use board_protocol::rpc::{DaemonStatusParams, Request, RequestBody, RequestMeta};

    let dir = tempfile::tempdir()?;
    let board = crate::Board::new(
        empty_store(dir.path()).await?,
        crate::DaemonMeta {
            version: "test".to_owned(),
            build: "test".to_owned(),
            pid: std::process::id(),
            started_at: Timestamp::now(),
            http_url: None,
            fleet_bin: None,
        },
    );
    let status = || async {
        board
            .dispatch(
                Request {
                    body: RequestBody::DaemonStatus(DaemonStatusParams {}),
                    meta: RequestMeta::default(),
                },
                &board_core::ActorRef::LocalAdmin,
            )
            .await
    };
    let initial = status().await?;
    let (seed, sample) = SchedulerSeed::new(true);
    let worker = process::SEAMS
        .scope(
            process::Seams {
                scheduler: Some(seed),
                ..Default::default()
            },
            async { board.start_delivery(delivery_config(dir.path())) },
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(10), sample).await??;
    let held = status().await?;
    board.request_shutdown();
    worker.await?;
    assert_eq!(initial["delivery_held"], 0);
    assert_eq!(initial["delivery_unresolved"], 0);
    assert_eq!(held["delivery_held"], 1);
    assert_eq!(held["delivery_unresolved"], 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_complete_not_found_refuses_a_pending_session() -> TestResult {
    let missing = "fleet: get session: NotFound: ses_pending not found\n";
    let other = "fleet: get session: Internal: NotFound: no such session\n";
    let oversized = format!("{missing}{}", "x".repeat(8192));
    let json = concat!(
        r#"{"code":"not_found","message":"get session: NotFound: ses_pending not found"}"#,
        "\n"
    );
    let other_code = json.replace("\"not_found\"", "\"internal\"");
    let another = missing.replace("ses_pending", "ses_other");
    let longer = missing.replace("not found", "not found; swordfish");
    for reply in [
        "",
        missing.trim_end(),
        other,
        &oversized,
        &other_code,
        &another,
        &longer,
    ] {
        let (args, channel) = repoint_worker_case("w", "w", "p", "p", false, Some(reply)).await?;
        assert_eq!(args.len(), 2);
        assert_eq!(channel.pending_session.as_deref(), Some("ses_pending"));
        assert!(channel.repoint_refused.is_none());
        assert_eq!(channel.last_error.unwrap().exit_code, Some(1));
    }
    let (args, channel) = repoint_worker_case("w", "w", "p", "p", false, Some(missing)).await?;
    assert!(channel.pending_session.is_none());
    assert_eq!(
        channel.repoint_refused.unwrap().reason,
        board_core::RepointRefusedReason::SessionUnknown
    );
    assert_eq!(args[2], "--json session send ses_current - --if-state idle");
    // The JSON form of the same error, alone and after a warning line.
    for reply in [json.to_owned(), format!("warning: x\n{json}")] {
        let (_, channel) = repoint_worker_case("w", "w", "p", "p", false, Some(&reply)).await?;
        assert_eq!(
            channel.repoint_refused.map(|refused| refused.reason),
            Some(board_core::RepointRefusedReason::SessionUnknown)
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_refuses_other_worktree_and_keeps_sending_to_current_session() -> TestResult {
    let (args, channel) = repoint_worker_case(
        "worktree-one",
        "worktree-two",
        "project-one",
        "project-one",
        false,
        None,
    )
    .await?;
    assert!(matches!(
        channel.registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_current"
    ));
    assert!(channel.pending_session.is_none());
    assert_eq!(
        channel
            .repoint_refused
            .as_ref()
            .map(|refusal| refusal.reason),
        Some(board_core::RepointRefusedReason::OtherWorktree)
    );
    assert_eq!(
        args,
        [
            "--json session show ses_current",
            "--json session show ses_pending",
            "--json session send ses_current - --if-state idle"
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_refuses_different_project_in_same_worktree() -> TestResult {
    let (args, channel) = repoint_worker_case(
        "worktree-one",
        "worktree-one",
        "project-one",
        "project-two",
        false,
        None,
    )
    .await?;
    assert!(matches!(
        channel.registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_current"
    ));
    assert_eq!(
        channel
            .repoint_refused
            .as_ref()
            .map(|refusal| refusal.reason),
        Some(board_core::RepointRefusedReason::OtherWorktree)
    );
    assert_eq!(
        args,
        [
            "--json session show ses_current",
            "--json session show ses_pending",
            "--json session send ses_current - --if-state idle"
        ]
    );
    Ok(())
}

async fn fleet_attempt(
    fleet: &FleetChannel,
    dir: &std::path::Path,
    state: &str,
    wake: Option<Vec<FleetSessionState>>,
) -> TestResult<(Attempt, Vec<String>, bool)> {
    fleet_attempt_for_channel(fleet, "test-channel", dir, state, wake).await
}

async fn fleet_attempt_for_channel(
    fleet: &FleetChannel,
    channel_id: &str,
    dir: &std::path::Path,
    state: &str,
    wake: Option<Vec<FleetSessionState>>,
) -> TestResult<(Attempt, Vec<String>, bool)> {
    let agent = agent();
    let payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    tokio::fs::write(dir.join("state"), state).await?;
    tokio::fs::write(dir.join("argv"), "").await?;
    tokio::fs::write(dir.join("calls"), "").await?;
    let _ = tokio::fs::remove_file(dir.join("stdin")).await;
    let mut value = serde_json::json!({"kind":"fleet","session":"ses_test","fleet_home":dir});
    if let Some(wake) = wake {
        value["wake"] = serde_json::to_value(wake)?;
    }
    let result = fleet
        .deliver(&registration(value), channel_id, &agent, &payload, "key")
        .await;
    let args = tokio::fs::read_to_string(dir.join("argv"))
        .await?
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(
        tokio::fs::read_to_string(dir.join("calls"))
            .await?
            .lines()
            .eq(std::iter::once("daemon status").chain(args.iter().map(String::as_str)))
    );
    let sent = match tokio::fs::read(dir.join("stdin")).await {
        Ok(stdin) => {
            assert_eq!(
                stdin,
                payload.fleet_prompt(DeliveryContent::Notice).as_bytes()
            );
            true
        }
        Err(_) => false,
    };
    Ok((result, args, sent))
}

const DAEMON_DOWN: &str = r#"{"code":"daemon_not_running","message":"fleetd is not running"}"#;

#[tokio::test]
async fn fleet_no_start_waits_only_on_a_complete_daemon_reply() -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let fleet = fake_fleet(home).await?;
    let oversized = format!("{DAEMON_DOWN}{}", " ".repeat(8192));
    for reply in ["", "{", r#"{"code":"other"}"#, &oversized, DAEMON_DOWN] {
        tokio::fs::write(home.join("offline"), reply).await?;
        let (result, args, sent) = fleet_attempt(&fleet, home, "running", None).await?;
        assert!(!home.join("started").exists());
        assert!(!sent);
        assert_eq!(args.len(), 1);
        if reply == DAEMON_DOWN {
            assert_eq!(result, Attempt::Wait);
        } else {
            assert!(matches!(result, Attempt::Retry { .. }));
        }
    }
    tokio::fs::write(home.join("stdout"), vec![0; 65537]).await?;
    let (result, _, sent) = fleet_attempt(&fleet, home, "running", None).await?;
    assert!(matches!(result, Attempt::Retry { .. }) && !sent);
    Ok(())
}

#[tokio::test]
async fn fleet_replays_only_the_exact_no_start_usage_error() -> TestResult {
    let diagnostic = "error: unexpected argument '--no-start' found\n";
    let oversized = format!("{diagnostic}{}\n", "x".repeat(8192));
    let unrelated = format!("{diagnostic}\nother error\n\nFor more information, try '--help'.\n");
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    for reply in [
        "",
        diagnostic.trim_end(),
        "error: unexpected argument '--no-start' found elsewhere\n",
        &oversized,
        &unrelated,
        diagnostic,
    ] {
        let fleet = fake_fleet(home).await?;
        tokio::fs::write(home.join("legacy"), reply).await?;
        tokio::fs::write(home.join("rejected"), "").await?;
        let (result, args, sent) = fleet_attempt(&fleet, home, "running", None).await?;
        let rejected = tokio::fs::read_to_string(home.join("rejected")).await?;
        if reply == diagnostic {
            assert_eq!(result, Attempt::Delivered);
            assert!(sent);
            assert_eq!(args.len(), 1);
            assert!(args[0].contains("--steer"));
            assert_eq!(rejected.lines().collect::<Vec<_>>(), args);
        } else {
            assert!(matches!(result, Attempt::Retry { .. }));
            assert!(!sent && args.is_empty());
        }
    }
    let fleet = fake_fleet(home).await?;
    tokio::fs::write(home.join("stdout"), vec![0; 65537]).await?;
    let (result, args, sent) = fleet_attempt(&fleet, home, "running", None).await?;
    assert!(matches!(result, Attempt::Retry { .. }) && !sent && args.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_guarded_send_starts_resumes_or_steers_in_one_call() -> TestResult {
    use FleetSessionState::{Idle, Parked, Stopped};
    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    let steer = "--json session send ses_test - --steer --if-state idle,parked,running";
    // The default wake list starts a turn, resumes, or steers a running turn.
    for state in ["idle", "parked", "running"] {
        let (result, args, sent) = fleet_attempt(&fleet, dir.path(), state, None).await?;
        assert_eq!(result, Attempt::Delivered, "{state}");
        assert_eq!(args, [steer], "one guarded call and no show");
        assert!(sent);
    }
    // Stopped is not in the default list: exit 4, nothing sent, waited.
    let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "stopped", None).await?;
    assert_eq!(result, Attempt::Wait);
    assert_eq!(args, [steer]);
    assert!(!sent);
    // Without running, no --steer: a running session is a mismatch.
    let boundary = "--json session send ses_test - --if-state idle,parked";
    let (result, args, sent) =
        fleet_attempt(&fleet, dir.path(), "running", Some(vec![Idle, Parked])).await?;
    assert_eq!(result, Attempt::Wait);
    assert_eq!(args, [boundary]);
    assert!(!sent);
    // Stopped only when listed.
    let (result, args, sent) =
        fleet_attempt(&fleet, dir.path(), "stopped", Some(vec![Stopped])).await?;
    assert_eq!(result, Attempt::Delivered);
    assert_eq!(args, ["--json session send ses_test - --if-state stopped"]);
    assert!(sent);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_state_mismatch_and_fallback_show_are_waits() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "stopped", None).await?;
    assert_eq!(result, Attempt::Wait);
    assert_eq!(
        args,
        ["--json session send ses_test - --steer --if-state idle,parked,running"]
    );
    assert!(!sent);

    let old_dir = tempfile::tempdir()?;
    let old_fleet = fake_fleet(old_dir.path()).await?;
    tokio::fs::write(old_dir.path().join("old"), "2").await?;
    let (result, args, sent) = fleet_attempt(&old_fleet, old_dir.path(), "running", None).await?;
    assert_eq!(result, Attempt::Wait);
    assert_eq!(
        args,
        [
            "--json session send ses_test - --steer --if-state idle,parked,running",
            "--json session show ses_test"
        ]
    );
    assert!(!sent);
    tokio::fs::create_dir(old_dir.path().join("scopes")).await?;
    tokio::fs::write(old_dir.path().join("scopes/ses_test"), "{}").await?;
    let (result, _, sent) = fleet_attempt(&old_fleet, old_dir.path(), "idle", None).await?;
    assert!(matches!(result, Attempt::Retry { .. }) && !sent);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_fleet_falls_back_to_show_then_send_and_is_remembered() -> TestResult {
    use FleetSessionState::{Idle, Parked, Stopped};
    for (old, name) in [("5", "fleet"), ("2", "fleet"), ("2", "fleet-old")] {
        let dir = tempfile::tempdir()?;
        let mut fleet = fake_fleet(dir.path()).await?;
        tokio::fs::write(dir.path().join("old"), old).await?;
        if old == "2" {
            let bin = dir.path().join("fleet-old");
            if name == "fleet" {
                script(&bin, "#!/bin/sh\nexec \"$FLEET_HOME/fleet\" \"$@\"\n").await?;
            } else {
                tokio::fs::symlink(dir.path().join("fleet"), &bin).await?;
            }
            fleet = FleetChannel::new(Some(bin));
            let usage = "error: unexpected argument '--no-start' found\n\nUsage: fleet [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.\n";
            tokio::fs::write(dir.path().join("legacy"), usage.replace("fleet", name)).await?;
        }
        // First attempt: the guarded send is refused, then show and send.
        let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "idle", None).await?;
        assert_eq!(result, Attempt::Delivered, "exit {old}");
        if old == "2" {
            let rejected = tokio::fs::read_to_string(dir.path().join("rejected")).await?;
            assert_eq!(rejected.lines().collect::<Vec<_>>(), args);
        }
        assert_eq!(
            args,
            [
                "--json session send ses_test - --steer --if-state idle,parked,running",
                "--json session show ses_test",
                "--json session send ses_test -",
            ]
        );
        assert!(sent);
        let (result, args, sent) =
            fleet_attempt_for_channel(&fleet, "other-channel", dir.path(), "parked", None).await?;
        assert_eq!(result, Attempt::Delivered);
        assert_eq!(
            args,
            [
                "--json session show ses_test",
                "--json session send ses_test -"
            ]
        );
        assert!(sent);
        // Remembered: later attempts go straight to show-then-send.
        for (state, wake, delivered) in [
            ("parked", None, true),
            // An older fleet cannot steer: running waits for a boundary.
            ("running", None, false),
            ("stopped", Some(vec![Idle, Parked]), false),
            ("stopped", Some(vec![Stopped]), true),
        ] {
            let (result, args, sent) = fleet_attempt(&fleet, dir.path(), state, wake).await?;
            assert_eq!(args[0], "--json session show ses_test", "{state}");
            assert_eq!(sent, delivered, "{state}");
            if delivered {
                assert_eq!(result, Attempt::Delivered);
                assert_eq!(args[1], "--json session send ses_test -");
            } else {
                assert_eq!(result, Attempt::Wait);
                assert_eq!(args.len(), 1);
            }
        }
        // The per-daemon old-fleet memory expires after its ten-minute window.
        tokio::fs::remove_file(dir.path().join("old")).await?;
        fleet.expire_old_for_test();
        let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "idle", None).await?;
        assert_eq!(result, Attempt::Delivered);
        assert_eq!(
            args,
            ["--json session send ses_test - --steer --if-state idle,parked,running"]
        );
        assert!(sent);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_refusal_retries_without_steer_and_is_channel_local() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    for stderr in ["", &"x".repeat(8193), "fleet: cut", "{\"code\":\n"] {
        tokio::fs::write(dir.path().join("refusal"), stderr).await?;
        let (result, args, sent) =
            fleet_attempt_for_channel(&fleet, "channel-a", dir.path(), "idle", None).await?;
        assert!(matches!(result, Attempt::Retry { .. }) && !sent);
        assert_eq!(args.len(), 1);
        assert!(args[0].contains("--steer"));
    }
    tokio::fs::write(
        dir.path().join("refusal"),
        "fleet: harness cannot steer a running turn\n",
    )
    .await?;

    // The first exit 5 is retried immediately with running removed from the
    // state guard. The retry sees running and behaves like a state mismatch.
    let (result, args, sent) =
        fleet_attempt_for_channel(&fleet, "channel-a", dir.path(), "running", None).await?;
    assert_eq!(result, Attempt::Wait);
    assert_eq!(
        args,
        [
            "--json session send ses_test - --steer --if-state idle,parked,running",
            "--json session send ses_test - --if-state idle,parked",
        ]
    );
    assert!(!sent);

    // Only channel A remembers the refusal and sends without steering.
    let (result, args, sent) =
        fleet_attempt_for_channel(&fleet, "channel-a", dir.path(), "idle", None).await?;
    assert_eq!(result, Attempt::Delivered);
    assert_eq!(
        args,
        ["--json session send ses_test - --if-state idle,parked"]
    );
    assert!(sent);

    // Channel B remains guarded with --steer; a refusal never sets the
    // per-daemon older-fleet memory.
    let (result, args, sent) =
        fleet_attempt_for_channel(&fleet, "channel-b", dir.path(), "running", None).await?;
    assert_eq!(result, Attempt::Delivered);
    assert_eq!(
        args,
        ["--json session send ses_test - --steer --if-state idle,parked,running"]
    );
    assert!(sent);

    // The no-steering memory expires after ten minutes, restoring the guarded
    // steering attempt for channel A.
    fleet.expire_no_steering_for_test("channel-a");
    let (result, args, sent) =
        fleet_attempt_for_channel(&fleet, "channel-a", dir.path(), "running", None).await?;
    assert_eq!(result, Attempt::Delivered);
    assert_eq!(
        args,
        ["--json session send ses_test - --steer --if-state idle,parked,running"]
    );
    assert!(sent);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_only_wake_waits_after_a_steering_refusal() -> TestResult {
    use FleetSessionState::Running;
    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    tokio::fs::write(
        dir.path().join("refusal"),
        "fleet: harness cannot steer a running turn\n",
    )
    .await?;

    let (result, args, sent) = fleet_attempt_for_channel(
        &fleet,
        "channel-a",
        dir.path(),
        "running",
        Some(vec![Running]),
    )
    .await?;
    assert!(matches!(result, Attempt::Retry { .. }));
    assert_eq!(
        args,
        ["--json session send ses_test - --steer --if-state running"]
    );
    assert!(!sent);

    // The remembered channel has no eligible state and does not make an
    // empty --if-state call.
    let (result, args, sent) = fleet_attempt_for_channel(
        &fleet,
        "channel-a",
        dir.path(),
        "running",
        Some(vec![Running]),
    )
    .await?;
    assert!(matches!(result, Attempt::Retry { .. }));
    assert_eq!(args, Vec::<String>::new());
    assert!(!sent);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_five_prefers_json_unsupported_feature_over_stderr_text() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    tokio::fs::write(
        dir.path().join("legacy"),
        "error: unexpected argument '--no-start' found\n",
    )
    .await?;
    tokio::fs::write(
        dir.path().join("refusal"),
        concat!(
            "fleetd is starting…\n",
            r#"{"code":"unsupported_feature","message":"send_turn.options","details":{"feature":"steer_mid_turn"}}"#,
            "\n",
        ),
    )
    .await?;
    let (result, args, sent) =
        fleet_attempt_for_channel(&fleet, "channel-a", dir.path(), "running", None).await?;
    assert_eq!(result, Attempt::Wait);
    assert_eq!(
        args,
        [
            "--json session send ses_test - --steer --if-state idle,parked,running",
            "--json session send ses_test - --if-state idle,parked",
        ]
    );
    assert!(!sent);

    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    tokio::fs::write(
        dir.path().join("refusal"),
        r#"{"code":"unsupported_feature","message":"harness cannot steer a running turn","details":{"feature":"send_turn.options"}}"#,
    )
    .await?;
    let (result, args, sent) =
        fleet_attempt_for_channel(&fleet, "channel-a", dir.path(), "idle", None).await?;
    assert_eq!(result, Attempt::Delivered);
    assert_eq!(
        args,
        [
            "--json session send ses_test - --steer --if-state idle,parked,running",
            "--json session show ses_test",
            "--json session send ses_test -",
        ]
    );
    assert!(sent);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_five_with_warning_and_unknown_json_retries_the_guarded_send() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fleet = fake_fleet(dir.path()).await?;
    let guarded = "--json session send ses_test - --steer --if-state idle,parked,running";
    for object in [
        r#"{"code":"unsupported_feature","details":{"feature":"other"}}"#,
        r#"{"code":"unsupported_feature","details":{"feature":"other""#,
    ] {
        tokio::fs::write(
            dir.path().join("refusal"),
            format!("warning: send_turn.options\n  {object}\n"),
        )
        .await?;
        let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "idle", None).await?;
        assert_eq!(args, [guarded]);
        assert!(matches!(result, Attempt::Retry { .. }));
        assert!(!sent);
    }
    let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "idle", None).await?;
    assert_eq!(args, [guarded]);
    assert_eq!(result, Attempt::Delivered);
    assert!(sent);
    Ok(())
}

#[test]
fn jitter_stays_within_exponential_cap() {
    for attempt in [1_u32, 2, 10, 100] {
        let cap = 1000_u64
            .saturating_mul(1_u64 << attempt.saturating_sub(1).min(20))
            .min(300_000);
        for _ in 0..100 {
            assert!(retry_delay(attempt) <= Duration::from_millis(cap));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_restarts_frozen_batch_then_completes_probe_and_shutdown() -> TestResult {
    use board_core::{
        ActorRef, AgentKind, Description, ItemKind, ItemTitle, MessageBody, NewAgent, NewBoard,
        NewItem, Priority, TokenDigest, input::Position,
    };
    use board_store::{InboxFilter, SendMessage, Store, WriteCtx};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("worker.db");
    let (url, receiver) = server(204).await?;
    let channel = registration(serde_json::json!({"kind":"webhook","url":url,"timeout_secs":20}));
    let db_path = path.clone();
    let store =
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let digest = TokenDigest::new([91; 32]);
    let agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("worker-recipient")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![channel],
            },
            digest,
        )
        .await?
        .value;
    let author_digest = TokenDigest::new([92; 32]);
    let author = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("mention-author")?,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: None,
            },
            author_digest,
        )
        .await?
        .value;
    let author_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&author),
            token_digest: author_digest,
        },
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &author_ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: board_core::BoardSlug::parse("mention-delivery")?,
                name: "Mention delivery".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    store
        .create_item(
            &author_ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                parent: None,
                title: ItemTitle::parse("Review this, @worker-recipient")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?;
    let mentioned = store
        .list_inbox(
            agent.id,
            InboxFilter {
                topic: Some(board_core::Topic::Mentioned),
                ..InboxFilter::default()
            },
            board_core::PageRequest::first(),
        )
        .await?;
    assert_eq!(mentioned.items.len(), 1);
    let mention_message_id = mentioned.items[0].id;
    let ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&agent),
            token_digest: digest,
        },
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    for _ in 0..3 {
        store
            .send_message(
                &ctx,
                SendMessage {
                    recipients: vec![agent.id],
                    subject: None,
                    body: MessageBody::parse("untrusted text must not reach notice transport")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
    }
    let frozen = store
        .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("no outbox batch")?;
    assert_eq!(frozen.payload.message_ids.len(), 5);
    assert!(frozen.payload.message_ids.contains(&mention_message_id));
    let key = frozen.key;
    store.close().await?;
    let reopened: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path)).await??,
    );
    let (sender, probes) = mpsc::channel(32);
    let (_nudge_sender, nudges) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&reopened),
        Disables::default(),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        },
        Arc::default(),
        probes,
        nudges,
        stop,
    ));
    let request = tokio::time::timeout(Duration::from_secs(30), receiver).await??;
    let request = String::from_utf8(request)?;
    assert!(
        request
            .to_lowercase()
            .contains(&format!("idempotency-key: {key}"))
    );
    assert!(!request.contains("untrusted text"));
    let end = request.find("\r\n\r\n").ok_or("no body")?;
    let payload: serde_json::Value = serde_json::from_str(&request[end + 4..])?;
    assert_eq!(payload["message_ids"].as_array().ok_or("ids")?.len(), 5);
    assert!(payload["message_ids"].as_array().is_some_and(|ids| {
        ids.contains(&serde_json::Value::String(mention_message_id.to_string()))
    }));
    // Probe after receiving the first request. While the batch runs its
    // channel is busy, so the probe is admitted only after the batch job
    // ended, its outcome transaction included: it is also a barrier proving
    // shutdown does not abandon an accepted probe.
    let channel = reopened
        .get_agent(&board_core::AgentLookup::Id(agent.id))
        .await?
        .delivery_channels
        .remove(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let result = loop {
        let (reply, receive) = oneshot::channel();
        sender
            .send(Probe {
                requester: board_core::ActorRef::LocalAdmin,
                deadline: tokio::time::Instant::now() + super::PROBE_DEADLINE,
                agent: AgentRef::from(&agent),
                channel: channel.clone(),
                session: String::new(),
                fleet_bin: None,
                reply,
            })
            .await?;
        match tokio::time::timeout(Duration::from_secs(30), receive).await?? {
            Ok(result) => break result,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    // The one-request server is now closed: the probe deterministically retries.
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert!(
        reopened
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .is_none()
    );
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_waits_then_recovers_degraded_fleet_and_rearms_unread_messages() -> TestResult {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};

    let dir = tempfile::tempdir()?;
    let fleet_bin = dir.path().join("fleet");
    script(
        &fleet_bin,
        r#"#!/bin/sh
if [ "$*" = 'daemon status' ]; then exit 0; fi
[ "$1" = --no-start ] && shift
printf '%s\n' "$*" >> "$FLEET_HOME/argv"
if [ "$3" = show ]; then
  /bin/cat "$FLEET_HOME/scopes/$4"
  exit 0
fi
if [ -f "$FLEET_HOME/fail-old" ] && [ "$3" = send ] && [ "$4" = ses_test ]; then
  exit 1
fi
count=$(/usr/bin/wc -l < "$FLEET_HOME/argv" | /usr/bin/tr -d ' ')
state=$(/bin/cat "$FLEET_HOME/state")
if [ "$count" = 1 ]; then
  /bin/echo idle > "$FLEET_HOME/state"
  exit 4
fi
for arg in "$@"; do states="$arg"; done
case ",$states," in
  *",$state,"*) ;;
  *) exit 4 ;;
esac
/bin/cat > "$FLEET_HOME/stdin.$count.partial"
/bin/mv "$FLEET_HOME/stdin.$count.partial" "$FLEET_HOME/stdin.$count"
"#,
    )
    .await?;
    tokio::fs::write(dir.path().join("state"), "stopped").await?;
    let scopes = dir.path().join("scopes");
    tokio::fs::create_dir_all(&scopes).await?;
    for session in ["ses_test", "ses_replacement"] {
        tokio::fs::write(
            scopes.join(session),
            serde_json::to_vec(&serde_json::json!({
                "session":{"worktree_id":"worktree-one","project_id":"project-one"}
            }))?,
        )
        .await?;
    }

    let db_path = dir.path().join("worker-recovery.db");
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let digest = TokenDigest::new([33; 32]);
    let escalation = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("repoint-notices")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([34; 32]),
        )
        .await?
        .value;
    let recipient = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("fleet-recovery")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: Some("ses_test".to_owned()),
                delivery_channels: vec![registration(serde_json::json!({
                    "kind":"fleet",
                    "session":"ses_test",
                    "fleet_home":dir.path(),
                    "escalate_to":"repoint-notices"
                }))],
            },
            digest,
        )
        .await?
        .value;
    let sender = mpsc::channel::<Probe>(32);
    let (probe_sender, probe_receiver) = sender;
    let (_nudge_sender, nudges) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&store),
        Disables::default(),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: Some(fleet_bin.clone()),
        },
        Arc::default(),
        probe_receiver,
        nudges,
        stop,
    ));
    let actor = ActorRef::Agent {
        agent: AgentRef::from(&recipient),
        token_digest: digest,
    };
    store
        .send_message(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![recipient.id],
                subject: None,
                body: MessageBody::parse("first delivery remains unread")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    wait_for_lines(&dir.path().join("argv"), 2).await?;
    wait_for_file(&dir.path().join("stdin.2")).await?;
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    assert!(
        tokio::fs::read_to_string(dir.path().join("stdin.2"))
            .await?
            .contains("Fleet-board inbox: 1 unread; this notice contains 1 message(s).")
    );

    for sequence in 0..3 {
        store
            .send_message(
                &WriteCtx {
                    actor: actor.clone(),
                    now: Timestamp::now(),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                SendMessage {
                    recipients: vec![recipient.id],
                    subject: None,
                    body: MessageBody::parse(&format!("failed batch {sequence}"))?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        let batch = store
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("no batch to fail")?;
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp::now())
            .await?;
    }
    let degraded = store
        .get_agent(&board_core::AgentLookup::Id(recipient.id))
        .await?;
    assert_eq!(
        degraded.delivery_channels[0].state,
        board_core::DeliveryChannelState::Degraded
    );
    let channel_id = degraded.delivery_channels[0].id.clone();
    store
        .repoint_fleet_channel(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            recipient.id,
            channel_id,
            "ses_replacement".to_owned(),
        )
        .await?;
    tokio::fs::write(dir.path().join("fail-old"), "1").await?;

    let probe = store
        .claim_channel_probes(Timestamp::now(), Some(recipient.id), 1)
        .await?
        .pop()
        .ok_or("missing recovery probe")?;
    let before = last_reason(&store, recipient.id).await?;
    let (mut manual, answer) = manual_probe(probe.channel.clone());
    manual.agent = probe.agent.clone();
    let down = FleetChannel::with_runner(Arc::new(FleetStatus(Ok(3))));
    let watch = Disables::default().watch(recipient.id, inactive_shutdown());
    let webhook = transports(dir.path()).webhook;
    deliver_probe(store.clone(), webhook, Arc::new(down), manual, watch).await;
    let result = answer.await??;
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert_eq!(result.failure, None);
    assert_eq!(last_reason(&store, recipient.id).await?, before);
    let fleet = FleetChannel::with_runner(Arc::new(FleetStatus(Ok(2))));
    deliver_channel_probe(
        Arc::clone(&store),
        transports(dir.path()).webhook,
        Arc::new(fleet),
        probe,
        Disables::default().watch(recipient.id, inactive_shutdown()),
    )
    .await;
    let lookup = board_core::AgentLookup::Id(recipient.id);
    let channel = &store.get_agent(&lookup).await?.delivery_channels[0];
    assert_eq!(channel.state, board_core::DeliveryChannelState::Degraded);
    assert_eq!(channel.pending_session.as_deref(), Some("ses_replacement"));
    let failure = channel.last_error.as_ref().unwrap();
    assert_eq!(failure.reason, DeliveryFailureReason::ExitStatus);
    assert_eq!(failure.exit_code, Some(2));

    let (_probe_sender, probes) = mpsc::channel(32);
    let (nudge_sender, nudges) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&store),
        Disables::default(),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: Some(fleet_bin),
        },
        Arc::default(),
        probes,
        nudges,
        stop,
    ));
    nudge_sender.send(recipient.id).await?;
    wait_for_lines(&dir.path().join("argv"), 6).await?;
    wait_for_file(&dir.path().join("stdin.6")).await?;
    let rearmed = tokio::fs::read_to_string(dir.path().join("stdin.6")).await?;
    // The probe (line 3) wrote nothing to the inbox; the re-armed batch
    // covers the unread message delivered earlier and the three whose
    // batches died.
    assert!(rearmed.contains("Fleet-board inbox: 4 unread; this notice contains 4 message(s)."));
    let recovered = store
        .get_agent(&board_core::AgentLookup::Id(recipient.id))
        .await?;
    assert_eq!(
        recovered.delivery_channels[0].state,
        board_core::DeliveryChannelState::Ok
    );
    assert!(recovered.delivery_channels[0].pending_session.is_none());
    assert!(matches!(
        recovered.delivery_channels[0].registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_replacement"
    ));
    let args = tokio::fs::read_to_string(dir.path().join("argv")).await?;
    assert!(args.contains("--json session show ses_test"));
    assert!(args.contains("--json session show ses_replacement"));
    assert!(
        args.lines()
            .any(|line| line.contains("--json session send ses_replacement "))
    );
    let notices = store
        .list_inbox(
            escalation.id,
            board_store::InboxFilter {
                topic: Some(board_core::Topic::DeliveryRepointed),
                ..board_store::InboxFilter::default()
            },
            board_core::PageRequest::first(),
        )
        .await?;
    assert!(notices.items.iter().any(|notice| {
        notice.topic == Some(board_core::Topic::DeliveryRepointed)
            && notice.reference.as_ref().is_some_and(|reference| {
                reference.agent == Some(recipient.id)
                    && reference.channel.as_deref()
                        == Some(recovered.delivery_channels[0].id.as_str())
            })
    }));
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    drop(probe_sender);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probes_never_hold_back_deliveries_and_a_stale_requester_runs_nothing() -> TestResult {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};
    let dir = tempfile::tempdir()?;
    let slow = dir.path().join("slow.sh");
    script(
        &slow,
        &format!(
            "#!/bin/sh\n/bin/cat > /dev/null\nprintf x >> {}\n/bin/sleep 1\n",
            dir.path().join("probe-ran").display()
        ),
    )
    .await?;
    let path = dir.path().join("probes.db");
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path)).await??,
    );
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let register = |name: &'static str, channel: serde_json::Value, digest: u8| {
        let store = Arc::clone(&store);
        let admin = admin.clone();
        async move {
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                store
                    .register_agent(
                        &admin,
                        NewAgent {
                            name: AgentName::parse(name)?,
                            parent: None,
                            ttl_secs: None,
                            kind: AgentKind::Agent,
                            display_name: None,
                            harness: None,
                            harness_ref: None,
                            delivery_channels: vec![registration(channel)],
                        },
                        TokenDigest::new([digest; 32]),
                    )
                    .await?
                    .value,
            )
        }
    };
    let prober = register(
        "prober",
        serde_json::json!({"kind":"exec","argv":[slow],"timeout_secs":30}),
        11,
    )
    .await?;
    let (url, received) = server(204).await?;
    let receiver = register(
        "receiver",
        serde_json::json!({"kind":"webhook","url":url,"timeout_secs":20}),
        12,
    )
    .await?;
    let (sender, probes) = mpsc::channel(32);
    let (_nudge_sender, nudges) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&store),
        Disables::default(),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        },
        Arc::default(),
        probes,
        nudges,
        stop,
    ));
    let channel = prober.delivery_channels[0].clone();
    let probe = |requester: ActorRef| {
        let (reply, receive) = oneshot::channel();
        (
            Probe {
                requester,
                deadline: tokio::time::Instant::now() + super::PROBE_DEADLINE,
                agent: AgentRef::from(&prober),
                channel: channel.clone(),
                session: String::new(),
                fleet_bin: None,
                reply,
            },
            receive,
        )
    };
    // A requester whose token no longer matches (rotated or revoked while the
    // probe waited) runs nothing.
    let (stale, stale_reply) = probe(ActorRef::Agent {
        agent: AgentRef::from(&prober),
        token_digest: TokenDigest::new([99; 32]),
    });
    sender.send(stale).await?;
    let result = tokio::time::timeout(Duration::from_secs(30), stale_reply).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Dead);
    assert!(!dir.path().join("probe-ran").exists(), "a stale probe ran");
    // A probe whose requester will stop waiting before an attempt could
    // finish is answered without running.
    // The deadline leaves room for the channel's 30 s timeout but not for the
    // whole attempt's backstop (timeout plus drain and margin).
    let (mut late, late_reply) = probe(ActorRef::LocalAdmin);
    late.deadline = tokio::time::Instant::now() + Duration::from_millis(30_500);
    sender.send(late).await?;
    let result = tokio::time::timeout(Duration::from_secs(30), late_reply).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert!(
        !dir.path().join("probe-ran").exists(),
        "a probe ran past its deadline"
    );
    // More slow probes than the worker has delivery slots, of one channel:
    // the first runs, the others answer busy at once, and another agent's
    // delivery still goes out.
    let mut replies = Vec::new();
    for _ in 0..2 * super::PROBE_SLOTS {
        let (slow_probe, reply) = probe(ActorRef::LocalAdmin);
        sender.send(slow_probe).await?;
        replies.push(reply);
    }
    store
        .send_message(
            &WriteCtx {
                actor: ActorRef::Agent {
                    agent: AgentRef::from(&prober),
                    token_digest: TokenDigest::new([11; 32]),
                },
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![receiver.id],
                subject: None,
                body: MessageBody::parse("hello")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(5), received)
        .await
        .map_err(|_| "a delivery waited behind probes")??;
    let mut delivered = 0;
    for reply in replies {
        match tokio::time::timeout(Duration::from_secs(60), reply).await?? {
            Ok(result) => {
                assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
                delivered += 1;
            }
            Err(error) => assert!(error.retryable, "{error:?}"),
        }
    }
    assert!(delivered >= 1, "no probe ran");
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_pins_a_checked_dns_snapshot_and_refuses_mixed_answers() -> TestResult {
    let home = tempfile::tempdir()?;
    let webhook = WebhookChannel {
        home: home.path().to_path_buf(),
        allow_remote_https: false,
    };
    let agent = agent();
    let payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    let (url, receiver) = server(204).await?;
    let mut parsed = url::Url::parse(&url)?;
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], parsed.port().ok_or("port")?));
    // This name cannot resolve. Successful delivery proves that the client
    // connected to the checked address without a second system DNS lookup.
    parsed.set_host(Some("unresolvable.invalid"))?;
    let registration = registration(serde_json::json!({"kind":"webhook","url":parsed.as_str()}));
    let mixed = vec![address, "192.0.2.42:80".parse()?];
    assert!(matches!(
        webhook
            .deliver_resolved(&registration, &agent, &payload, "dns-key", mixed)
            .await,
        Attempt::Dead(_)
    ));
    assert_eq!(
        webhook
            .deliver_resolved(&registration, &agent, &payload, "dns-key", vec![address])
            .await,
        Attempt::Delivered
    );
    let request = String::from_utf8(receiver.await?)?;
    assert!(request.contains("host: unresolvable.invalid:"));
    Ok(())
}

/// Security boundary: a delivery batch claimed before a comment
/// delete, and sent after it, never hands off the removed text: the worker
/// sees that the redaction generation changed since the claim and reloads
/// the payload that the delete rewrote. The channel is a summary webhook to
/// a local listener: the test spawns no process and sends no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_claimed_before_a_delete_is_reloaded_before_it_is_sent() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::BeforeTheWorker).await
}

/// Security boundary: the webhook's DNS lookup, client set-up and
/// secret load sit between the worker's check and the send. A delete that
/// commits there must not see its text sent after it: the channel checks
/// the generation again right before the send, sends nothing, and the
/// worker reloads the rewritten payload. A test pause holds the attempt
/// right before the send while the delete commits; no process is spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_during_the_webhook_set_up_is_reloaded_before_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::BeforeTheSend).await
}

/// Security boundary: on an older fleet CLI the channel runs
/// `session show` before its `send`, after the worker's check. A delete
/// that commits during `show` must not see its text sent after it: the
/// channel checks the generation again right before each `send`, sends
/// nothing, and the worker reloads the rewritten payload. A scripted
/// runner replaces the `fleet` commands, so the test spawns no process and
/// sends no signal: it holds `show` while the delete commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_during_the_older_fleet_show_is_reloaded_before_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::DuringTheFleetShow).await
}

/// Pause after the check that permits the command to start.
/// Commit the delete before the runner writes input.
/// The input check stops the stale payload before the first byte.
/// The worker reloads the payload and tries again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_after_the_exec_check_stops_stale_input() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::BeforeTheExecStart).await
}

/// Pause before the exec channel checks if it can start the command.
/// Commit the delete during the pause.
/// Only the attempt with the reloaded payload reaches the runner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_before_the_exec_check_never_starts_the_stale_attempt() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::BeforeTheExecCheck).await
}

/// G4: the webhook's connect (and a TLS handshake) sit
/// between the check before the send and the body write. A delete that
/// commits there must not see its text sent after it: the body checks the
/// generation again when hyper takes it, fails the request with no payload
/// byte, and the worker reloads the rewritten payload. The test pause holds
/// the body's first poll, which hyper makes only once it has a connection,
/// before the body's check: a check moved before the connect lets the old
/// body go. No process is spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_body_after_a_delete_during_connect_is_reloaded() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AtTheWebhookBody).await
}

/// G4b: a process channel starts its process after the
/// check and then writes the payload. A delete that commits between the
/// start and the write must not see its text written: the run checks the
/// generation again after the start, closes stdin without the payload, and
/// the worker reloads the rewritten payload. A scripted runner replaces the
/// `fleet` commands: it runs the production stdin driver on an in-memory
/// pipe, so the test spawns no process and sends no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_payload_after_a_delete_after_launch_is_not_written() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStart).await?;
    delete_across_a_claimed_batch(DeleteAt::MentionDeleteAfterLaunch).await?;
    delete_across_a_claimed_batch(DeleteAt::MentionRetryAfterDelete).await?;
    delete_across_a_claimed_batch(DeleteAt::MentionLive).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_payload_after_a_revision_purge_after_launch_is_not_written() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::PurgeAfterTheFleetStart).await?;
    delete_across_a_claimed_batch(DeleteAt::LegacyPurgeBeforeRetry).await?;
    delete_across_a_claimed_batch(DeleteAt::MentionPurgeAfterLaunch).await
}

/// Hosted mode: the worker read the mention's comment through the
/// receiver's grant, and the grant ends after the fleet channel's check. The
/// send carries no preview of the comment and no name of the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_payload_after_a_grant_end_after_launch_has_no_preview() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MentionGrantEndAfterLaunch).await
}

/// Hosted mode: the task of the mention moves to a board without a grant
/// for the receiver after the fleet channel's check. The send carries no
/// preview of the comment and no name of the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_payload_after_a_task_move_after_launch_has_no_preview() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MentionMoveAfterLaunch).await
}

/// G4b, with the child alive past its deadline: the run found the payload
/// stale before its first byte, and the timeout keeps that outcome, so the
/// worker reloads at once instead of counting a failed attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_payload_stale_before_a_timeout_is_reloaded() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStartThenTimeout).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_stdin_stops_when_a_delete_commits_mid_payload() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MidStdinWrite).await
}

/// A cut payload on an older fleet: the guarded send takes part of the
/// prompt, the delete commits, and the child then refuses the guarded-send
/// flags. The attempt keeps that child's own outcome (an ordinary failure):
/// it never goes on to `session show` and a stale fallback send, so the
/// worker does not retry the cut prompt at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_payload_refused_by_an_older_fleet_is_not_retried_as_stale() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MidStdinWriteOnAnOlderFleet).await
}

/// R2-D01: the first attempt is stale (no byte went), and the receiver's
/// channel is removed while it runs, which cancels the batch. The worker
/// renews and checks its claim before the retry: it sends nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_retry_of_a_cancelled_batch_sends_nothing() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStartThenCancel).await
}

/// R3-D01: the first attempt is stale (no byte went), and the receiver
/// marks the message read during the retry's channel lookup, which cancels
/// the batch while its channel stays registered. The claim check runs after
/// that lookup: the worker sends nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_retry_cancelled_during_its_channel_lookup_sends_nothing() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStartThenMarkRead).await
}

/// Security boundary: a disable of the receiver that commits while the
/// webhook connects must not see the payload sent after it. The disable
/// goes through the daemon (`disable_agent`), which raises the receiver's
/// epoch before its commit, so the body's check fails when hyper takes it,
/// and the retry finds the batch cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disable_during_the_webhook_connect_stops_the_body() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::DisableAtTheWebhookBody).await
}

/// Security boundary: a disable (through the daemon) that commits while
/// the fleet `send` starts must not see the payload written to it. The
/// scripted runner runs the production stdin driver on an in-memory pipe:
/// no process, no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disable_after_the_fleet_start_stops_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::DisableAfterTheFleetStart).await
}

/// Removing an exec channel after its pre-start check stops payload bytes from
/// reaching the old command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_removal_after_the_exec_check_stops_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RemoveExecAfterTheCheck).await
}

/// Replacing an exec channel after its pre-start check stops payload bytes
/// from reaching the old command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_replacement_after_the_exec_check_stops_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::ReplaceExecAfterTheCheck).await
}

/// Removing a webhook channel while it connects stops the body from reaching
/// the old endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_removal_during_the_webhook_connect_stops_the_body() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RemoveWebhookAtTheBody).await
}

/// Replacing a webhook channel while it connects stops the body from reaching
/// the old endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_replacement_during_the_webhook_connect_stops_the_body() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::ReplaceWebhookAtTheBody).await
}

/// Removing a fleet channel while its `send` starts stops the payload from
/// reaching the old session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_removal_after_the_fleet_start_stops_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RemoveFleetAfterTheCheck).await
}

/// Replacing a fleet channel while its `send` starts stops the payload from
/// reaching the old session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_replacement_after_the_fleet_start_stops_the_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::ReplaceFleetAfterTheCheck).await
}

/// A disable that the store refuses makes one attempt stale and nothing
/// more: no byte goes before the retry, and the retry delivers the batch
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_disable_delivers_the_batch_on_the_retry() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RefusedDisableAfterTheFleetStart).await
}

/// A stop after a prefix ends the attempt as `maybe_started`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_a_prefix_ends_as_maybe_started() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RefusedDisableMidStdin).await
}

#[tokio::test]
async fn a_manual_probe_checks_the_receiver_before_handoff() -> TestResult {
    guarded_probe(false, true, false).await?;
    guarded_probe(false, false, false).await
}

#[tokio::test]
async fn a_manual_probe_started_by_the_worker_checks_the_receiver_before_handoff() -> TestResult {
    guarded_probe(false, true, true).await?;
    guarded_probe(false, false, true).await
}

#[tokio::test]
async fn a_recovery_probe_checks_the_receiver_before_handoff() -> TestResult {
    guarded_probe(true, true, false).await?;
    guarded_probe(true, false, false).await
}

#[tokio::test]
async fn a_recovery_probe_started_by_the_worker_checks_the_receiver_before_handoff() -> TestResult {
    guarded_probe(true, true, true).await?;
    guarded_probe(true, false, true).await
}

#[tokio::test]
async fn fleet_probes_check_after_status() -> TestResult {
    probe_case(false, false, ProbePath::Failed).await?;
    probe_case(true, false, ProbePath::Failed).await?;
    let delayed = probe_case(false, false, ProbePath::Delayed);
    process::SEAMS
        .scope(process::Seams::default(), delayed)
        .await?;
    probe_case(false, false, ProbePath::Cancelled).await?;
    probe_case(false, false, ProbePath::Status).await?;
    probe_case(true, false, ProbePath::Status).await
}

enum ProbePath {
    Failed,
    Delayed,
    Direct,
    Worker,
    Status,
    Cancelled,
}

async fn guarded_probe(recovery: bool, expired: bool, via_start: bool) -> TestResult {
    let path = if via_start {
        ProbePath::Worker
    } else {
        ProbePath::Direct
    };
    probe_case(recovery, expired, path).await
}

async fn probe_case(recovery: bool, expired: bool, path: ProbePath) -> TestResult {
    use board_core::{ActorRef, AgentKind, AgentLookup, AgentState, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};

    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let (url, stop, bytes) = body_counter().await?;
    let channel = if expired {
        registration(serde_json::json!({"kind":"webhook","url":url,"timeout_secs":1}))
    } else {
        registration(serde_json::json!({
            "kind":"fleet","session":"ses_probe","fleet_home":dir.path(),"wake":["idle"]
        }))
    };
    let mut ctx = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    if expired {
        ctx.now = Timestamp(ctx.now.0.saturating_sub(120_000));
    }
    let digest = TokenDigest::new([81; 32]);
    let agent = store
        .register_agent(
            &ctx,
            NewAgent {
                name: AgentName::parse("claimed-receiver")?,
                parent: None,
                ttl_secs: expired.then_some(60),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![channel],
            },
            digest,
        )
        .await?
        .value;
    let lookup = AgentLookup::Id(agent.id);
    if recovery {
        // A sender with no expiry writes the fixture message. An expired
        // receiver cannot write it.
        let sender_digest = TokenDigest::new([82; 32]);
        let sender = store
            .register_agent(
                &ctx,
                NewAgent {
                    name: AgentName::parse("probe-sender")?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                sender_digest,
            )
            .await?
            .value;
        ctx.actor = ActorRef::Agent {
            agent: AgentRef::from(&sender),
            token_digest: sender_digest,
        };
        store
            .send_message(
                &ctx,
                SendMessage {
                    recipients: vec![agent.id],
                    subject: None,
                    body: board_core::MessageBody::parse("probe fixture")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        let due = Timestamp(ctx.now.0.saturating_add(30_000));
        let batch = store
            .claim_delivery(due, &board_store::ChannelExclusion::new())
            .await?
            .ok_or("the fixture has a batch to fail")?;
        store
            .finish_delivery_with_failure(
                &batch,
                DeliveryOutcome::Dead,
                Some(channels::failure(DeliveryFailureReason::UnauthorizedCaller)),
                due,
            )
            .await?;
    }
    let agent = store.get_agent(&lookup).await?;
    assert_eq!(agent.state, AgentState::Active);
    let daemon = crate::Board::new(
        Arc::clone(&store),
        crate::DaemonMeta {
            version: "test".to_owned(),
            build: "delivery-test".to_owned(),
            pid: std::process::id(),
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        },
    );
    let (inside_show, showing) = oneshot::channel();
    let (leave_show, released) = oneshot::channel();
    let during_status = matches!(path, ProbePath::Status | ProbePath::Cancelled);
    let delayed = matches!(path, ProbePath::Delayed);
    let scripted = Arc::new(ScriptedFleet {
        pause_status: during_status,
        status_elapsed_ms: if delayed { 10_000 } else { 0 },
        old: !delayed,
        inside_show: std::sync::Mutex::new(Some(inside_show)),
        leave_show: Mutex::new(Some(released)),
        ..Default::default()
    });
    let failed = matches!(path, ProbePath::Failed);
    let fleet = Arc::new(if failed {
        FleetChannel::with_runner(Arc::new(FleetStatus(Err(process::RunError::Timeout))))
    } else {
        FleetChannel::with_runner(scripted.clone())
    });
    let webhook = transports(dir.path()).webhook;
    let channel = agent.delivery_channels[0].clone();
    let channel_id = channel.id.clone();
    let writer = Arc::clone(&store);
    let (job, mut answer) = if delayed || matches!(path, ProbePath::Worker) {
        let transports = Transports { webhook, fleet };
        let mut reservations = Reservations::new(Arc::default());
        let mut tasks = Jobs::new();
        let (worker_stop, stopping) = watch::channel(false);
        let answer = if recovery {
            assert_eq!(channel.state, board_core::DeliveryChannelState::Degraded);
            let mut queue = VecDeque::from([ChannelProbe {
                agent: AgentRef::from(&agent),
                channel,
                session: String::new(),
            }]);
            start_channel_probes(
                &store,
                &transports,
                &mut reservations,
                &mut queue,
                &mut tasks,
                &daemon.disables,
                &stopping,
            );
            None
        } else {
            let (mut probe, answer) = manual_probe(channel);
            probe.agent = AgentRef::from(&agent);
            if delayed {
                probe.deadline = tokio::time::Instant::now() + Duration::from_secs(75);
            }
            let mut waiting = VecDeque::from([probe]);
            start_probes(
                &store,
                &transports,
                &mut reservations,
                &mut waiting,
                &mut tasks,
                &daemon.disables,
                &stopping,
            );
            Some(answer)
        };
        let job = tokio::spawn(async move {
            let _worker_stop = worker_stop;
            tasks.join_next().await.and_then(Result::ok).flatten()
        });
        (job, answer)
    } else if recovery {
        let epochs = daemon.disables.watch(agent.id, inactive_shutdown());
        assert_eq!(channel.state, board_core::DeliveryChannelState::Degraded);
        let probe = ChannelProbe {
            agent: AgentRef::from(&agent),
            channel,
            session: String::new(),
        };
        (
            tokio::spawn(deliver_channel_probe(store, webhook, fleet, probe, epochs)),
            None,
        )
    } else {
        let epochs = daemon.disables.watch(agent.id, inactive_shutdown());
        let (mut probe, answer) = manual_probe(channel);
        probe.agent = AgentRef::from(&agent);
        if during_status {
            probe.requester = ActorRef::Agent {
                agent: probe.agent.clone(),
                token_digest: digest,
            };
        }
        (
            tokio::spawn(deliver_probe(store, webhook, fleet, probe, epochs)),
            Some(answer),
        )
    };
    if during_status {
        tokio::time::timeout(Duration::from_secs(10), showing).await??;
        if recovery {
            writer
                .test_delivery_succeeded(agent.id, &channel_id, Timestamp::now())
                .await?;
        } else if matches!(path, ProbePath::Cancelled) {
            drop(answer.take().unwrap());
        } else {
            writer
                .rotate_agent_token(&ctx, agent.id, TokenDigest::new([93; 32]))
                .await?;
        }
    } else if !expired && !delayed && !failed {
        tokio::time::timeout(Duration::from_secs(10), showing).await??;
        daemon
            .dispatch(disable_receiver()?, &ActorRef::LocalAdmin)
            .await?;
    }
    let _ = leave_show.send(());
    assert!(
        tokio::time::timeout(Duration::from_secs(10), job)
            .await??
            .is_none()
    );
    let _ = stop.send(());
    if failed {
        let current = &writer.get_agent(&lookup).await?.delivery_channels[0];
        assert_eq!(current.state, agent.delivery_channels[0].state);
        assert_eq!(
            current.last_error.as_ref().unwrap().reason,
            DeliveryFailureReason::Timeout
        );
    }
    if delayed {
        let result = answer.unwrap().await??;
        assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
        assert_eq!(scripted.sent.lock().unwrap().len(), 1);
        assert_eq!(bytes.await??, 0);
        return Ok(());
    }
    if during_status && recovery {
        let current = writer.get_agent(&lookup).await?;
        assert_eq!(
            current.delivery_channels[0].state,
            board_core::DeliveryChannelState::Ok
        );
    }
    assert_eq!(
        bytes.await??,
        0,
        "a probe sends no body to an expired receiver"
    );
    assert!(
        scripted.sent.lock().unwrap().is_empty(),
        "a probe sends no input after a disable"
    );
    if let Some(answer) = answer {
        let expected = if expired || during_status {
            TestDeliveryOutcome::Dead
        } else {
            TestDeliveryOutcome::Retrying
        };
        assert_eq!(answer.await??.outcome, expected);
    }
    Ok(())
}

/// Security boundary, timing row: the receiver's credential expires after
/// the webhook's check, before any sweep runs. Only the body's own clock
/// check can stop the send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expiry_after_the_webhook_check_stops_the_body() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::ExpiryAfterTheCheck).await
}

/// A restart loses the in-memory epochs: a disable committed before it
/// still stops the receiver's deliveries. The store is closed and opened
/// again, and a new worker with new epochs runs on it: it delivers to a
/// control receiver, and the disabled receiver gets nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disable_committed_before_a_restart_still_stops_the_delivery() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::DisabledBeforeARestart).await
}

/// Security boundary: the expiry sweep commits while an attempt is in
/// progress, and then the clock steps back before the receiver's
/// `expires_at` (the sweep reads a clock two hours ahead; the send check
/// reads the real one). The sweep raised the receiver's epoch, so the body's
/// check still fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_stops_the_body_also_after_the_clock_steps_back() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::SweepThenClockStepBack).await
}

/// A stale retry does not wait for a disable's post-commit reads: the
/// pending mark ends when the store call returns, and the retry finds the
/// batch cancelled while those reads are still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_retry_does_not_wait_for_the_disable_post_commit_reads() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::DisableHeldAfterItsCommit).await
}

/// The first attempt starts on a lease that is current at the hand-off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_attempt_runs_on_a_current_lease() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RefusedDisable).await
}

/// The epoch registry holds an entry only while a worker or a disable
/// holds it: the expiry sweep adds none for an agent with no worker, and
/// an entry leaves with its last holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_epoch_registry_holds_an_entry_only_while_it_is_held() -> TestResult {
    use board_core::{ActorRef, AgentKind, NewAgent, TokenDigest};
    use board_store::WriteCtx;

    async fn owned_check(
        watch: &mut EpochWatch,
    ) -> impl Fn() -> Result<(), SendStop> + Send + Sync + 'static + use<> {
        let noted = watch.settled().await.unwrap();
        SendCheck {
            disable: Some((&watch.hold, noted)),
            ..SendCheck::ALWAYS
        }
        .owned()
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.db");
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path)).await??,
    );
    let daemon = crate::Board::new(
        Arc::clone(&store),
        crate::DaemonMeta {
            version: "test".to_owned(),
            build: "delivery-test".to_owned(),
            pid: std::process::id(),
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        },
    );
    let agent = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("registry-agent")?,
                parent: None,
                ttl_secs: Some(3600),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([71; 32]),
        )
        .await?
        .value;
    crate::test_support::set_sweep_clock_offset(&daemon, Duration::from_secs(7200));
    let expired = daemon.expire_due_agents(16).await?;
    assert_eq!(expired, vec![agent.id], "the sweep expired the agent");
    assert_eq!(daemon.disables.len(), 0, "the sweep adds no registry entry");
    let watch = daemon.disables.watch(agent.id, inactive_shutdown());
    let guard = daemon.disables.begin(agent.id);
    assert_eq!(daemon.disables.len(), 1, "a held agent has one entry");
    drop(guard);
    drop(watch);
    assert_eq!(
        daemon.disables.len(),
        0,
        "the entry leaves with its last holder"
    );

    let mut watch = daemon.disables.watch(agent.id, inactive_shutdown());
    let check = owned_check(&mut watch).await;
    drop(watch);
    assert_eq!(daemon.disables.len(), 1, "the owned check keeps its entry");
    let guard = daemon.disables.begin(agent.id);
    assert_eq!(check(), Err(SendStop::Stale));
    drop(guard);
    drop(check);
    assert_eq!(
        daemon.disables.len(),
        0,
        "the entry leaves with its last check"
    );

    let mut watch = daemon.disables.watch(agent.id, inactive_shutdown());
    let check = owned_check(&mut watch).await;
    drop(watch);
    drop(check);
    assert_eq!(
        daemon.disables.len(),
        0,
        "the entry leaves without a disable"
    );

    for round in 1..=1_024 {
        let mut watch = daemon.disables.watch(agent.id, inactive_shutdown());
        let check = owned_check(&mut watch).await;
        let start = std::sync::Barrier::new(2);
        let ready = std::sync::atomic::AtomicUsize::new(0);
        let start_drop = || {
            start.wait();
            ready.fetch_add(1, Ordering::Relaxed);
            while ready.load(Ordering::Relaxed) != 2 {
                std::hint::spin_loop();
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(move || {
                start_drop();
                drop(watch);
            });
            scope.spawn(move || {
                start_drop();
                drop(check);
            });
        });
        assert_eq!(
            daemon.disables.len(),
            0,
            "the registry entry is removed (round {round})"
        );
    }
    assert_eq!(daemon.disables.len(), 0, "the registry is empty");
    Ok(())
}

/// The daemon's `disable_agent` request for the claimed batch's receiver.
fn disable_receiver() -> TestResult<board_protocol::Request> {
    Ok(serde_json::from_value(serde_json::json!({
        "method": "disable_agent",
        "params": {"agent": "claimed-receiver"}
    }))?)
}

/// The daemon's `update_agent` channel request for the claimed batch's receiver.
fn update_channels(channels: &[serde_json::Value]) -> TestResult<board_protocol::Request> {
    Ok(serde_json::from_value(serde_json::json!({
        "method": "update_agent",
        "params": {
            "agent": "claimed-receiver",
            "delivery_channels": channels,
        }
    }))?)
}

/// Where the delete, receiver disable, credential expiry or channel removal or
/// replacement commits in a claimed batch's delivery.
#[derive(Clone, Copy)]
enum DeleteAt {
    /// After the claim, before the worker's own check.
    BeforeTheWorker,
    /// After the worker's check, right before the webhook sends.
    BeforeTheSend,
    /// During an older fleet's `session show`, before its `send`.
    DuringTheFleetShow,
    /// In the webhook body's first poll, after the connect.
    AtTheWebhookBody,
    /// After the fleet channel's check, while its `send` process starts.
    AfterTheFleetStart,
    PurgeAfterTheFleetStart,
    LegacyPurgeBeforeRetry,
    MentionLive,
    MentionDeleteAfterLaunch,
    MentionRetryAfterDelete,
    MentionPurgeAfterLaunch,
    /// Hosted mode: the receiver's board grant ends after the fleet
    /// channel's check, while its `send` process starts.
    MentionGrantEndAfterLaunch,
    /// Hosted mode: the task moves to a board without a grant for the
    /// receiver after the fleet channel's check, while its `send` starts.
    MentionMoveAfterLaunch,
    /// As `AfterTheFleetStart`, and that `send` child never exits.
    AfterTheFleetStartThenTimeout,
    /// While the fleet `send` writes its payload to a full pipe.
    MidStdinWrite,
    RefusedDisableMidStdin,
    /// As `MidStdinWrite`, and that `send` then exits as an older fleet.
    MidStdinWriteOnAnOlderFleet,
    /// As `AfterTheFleetStart`, and the receiver's channel is removed too.
    AfterTheFleetStartThenCancel,
    /// As `AfterTheFleetStart`, and the receiver marks the message read
    /// during the retry's channel lookup.
    AfterTheFleetStartThenMarkRead,
    /// No delete: the receiver's disable commits in the webhook body's
    /// first poll.
    DisableAtTheWebhookBody,
    /// No delete: the receiver's disable commits while the fleet `send`
    /// starts.
    DisableAfterTheFleetStart,
    /// As `DisableAfterTheFleetStart`, but the store refuses the disable.
    RefusedDisableAfterTheFleetStart,
    /// No delete: the receiver's credential expires after the webhook's
    /// check, and no sweep runs before the send.
    ExpiryAfterTheCheck,
    /// No delete: the receiver's disable commits, then the store is opened
    /// again and a new worker runs on it.
    DisabledBeforeARestart,
    /// As `DisableAfterTheFleetStart`, and the disable stops after its
    /// commit, before its post-commit reads, until the retry ended.
    DisableHeldAfterItsCommit,
    /// No delete: the expiry sweep commits after the webhook's check, and
    /// the clock then steps back before the receiver's `expires_at`.
    SweepThenClockStepBack,
    /// A refused disable holds the worker before its first attempt.
    RefusedDisable,
    /// After the check that permits the exec command to start.
    BeforeTheExecStart,
    /// Before the check that permits the exec command to start.
    BeforeTheExecCheck,
    /// Channel removed after the exec pre-start check.
    RemoveExecAfterTheCheck,
    /// Channel replaced after the exec pre-start check.
    ReplaceExecAfterTheCheck,
    /// Channel removed in the webhook body's first poll, after the connect.
    RemoveWebhookAtTheBody,
    /// Channel replaced in the webhook body's first poll, after the connect.
    ReplaceWebhookAtTheBody,
    /// Channel removed while the fleet `send` starts.
    RemoveFleetAfterTheCheck,
    /// Channel replaced while the fleet `send` starts.
    ReplaceFleetAfterTheCheck,
}

/// Runs the production input check without starting a process.
/// Records the bytes that pass the check.
#[derive(Debug, Default)]
struct RecordedExec {
    expired: bool,
    /// Counts one command start for each call.
    starts: std::sync::atomic::AtomicUsize,
    inputs: std::sync::Mutex<Vec<Vec<u8>>>,
}

#[async_trait::async_trait]
impl super::channels::ExecRunner for RecordedExec {
    async fn run(
        &self,
        _command: tokio::process::Command,
        input: super::process::Input<'_>,
        _timeout: Duration,
    ) -> Result<super::process::ProcessOutput, super::process::RunError> {
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut written = Vec::new();
        let input = if self.expired {
            input.with_deadline(Instant::now())
        } else {
            input
        };
        let feed = super::process::write_checked(&mut written, input)
            .await
            .map_err(|_| super::process::RunError::Spawn)?;
        if let Ok(mut inputs) = self.inputs.lock() {
            inputs.push(written);
        }
        super::process::settle(
            feed,
            Ok(super::process::ProcessOutput {
                code: Some(0),
                stdout: Vec::new(),
                stdout_complete: true,
                stderr: Vec::new(),
                cut: false,
            }),
        )
    }
}

impl DeleteAt {
    const fn mention(self) -> bool {
        matches!(
            self,
            Self::MentionLive
                | Self::MentionDeleteAfterLaunch
                | Self::MentionRetryAfterDelete
                | Self::MentionPurgeAfterLaunch
                | Self::MentionGrantEndAfterLaunch
                | Self::MentionMoveAfterLaunch
        )
    }

    const fn fleet(self) -> bool {
        self.mention()
            || matches!(
                self,
                Self::DuringTheFleetShow
                    | Self::AfterTheFleetStart
                    | Self::PurgeAfterTheFleetStart
                    | Self::LegacyPurgeBeforeRetry
                    | Self::AfterTheFleetStartThenTimeout
                    | Self::MidStdinWrite
                    | Self::RefusedDisableMidStdin
                    | Self::MidStdinWriteOnAnOlderFleet
                    | Self::AfterTheFleetStartThenCancel
                    | Self::AfterTheFleetStartThenMarkRead
                    | Self::DisableAfterTheFleetStart
                    | Self::RefusedDisableAfterTheFleetStart
                    | Self::DisableHeldAfterItsCommit
                    | Self::RefusedDisable
                    | Self::RemoveFleetAfterTheCheck
                    | Self::ReplaceFleetAfterTheCheck
            )
    }

    /// Whether the receiver must get nothing (disable, expiry or channel change).
    const fn stops(self) -> bool {
        matches!(
            self,
            Self::DisableAtTheWebhookBody
                | Self::DisableAfterTheFleetStart
                | Self::ExpiryAfterTheCheck
                | Self::DisableHeldAfterItsCommit
                | Self::SweepThenClockStepBack
                | Self::RemoveExecAfterTheCheck
                | Self::ReplaceExecAfterTheCheck
                | Self::RemoveWebhookAtTheBody
                | Self::ReplaceWebhookAtTheBody
                | Self::RemoveFleetAfterTheCheck
                | Self::ReplaceFleetAfterTheCheck
        )
    }

    const fn exec(self) -> bool {
        matches!(
            self,
            Self::BeforeTheExecStart
                | Self::BeforeTheExecCheck
                | Self::RemoveExecAfterTheCheck
                | Self::ReplaceExecAfterTheCheck
        )
    }

    const fn mid_stdin(self) -> bool {
        matches!(
            self,
            Self::MidStdinWrite | Self::RefusedDisableMidStdin | Self::MidStdinWriteOnAnOlderFleet
        )
    }
}

/// The capacity of the in-memory pipe of [`DeleteAt::MidStdinWrite`].
const PIPE_BYTES: usize = 16;

/// The `fleet` commands of one delivery, with no process. Each runs the
/// production stdin driver (`process::drive`, then `process::settle`) on an
/// in-memory pipe, as a started process takes its input: a stale input ends
/// the command with `RunError::Stale`. On an older fleet (`old`) the
/// guarded `send` is refused as an older CLI (exit 2), `session show`
/// waits until the test lets it go and then reports an idle session, and
/// each other `send` records its input; on a current fleet the guarded
/// `send` records its input.
#[derive(Debug, Default)]
struct ScriptedFleet {
    commands: std::sync::Mutex<Vec<&'static str>>,
    pause_status: bool,
    status_elapsed_ms: u64,
    old: bool,
    refuse_steer: bool,
    expired: bool,
    /// When set, the first command writes its input here, a bounded pipe
    /// that the test reads, and exits when its input is done: 0, or 2 (an
    /// older CLI's refusal) on an older fleet.
    pipe: std::sync::Mutex<Option<tokio::io::DuplexStream>>,
    /// When set, the first command's child never exits, and its deadline
    /// comes at once (a timeout, with no process).
    hang: std::sync::atomic::AtomicBool,
    inside_show: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    leave_show: Mutex<Option<oneshot::Receiver<()>>>,
    sent: std::sync::Mutex<Vec<Vec<u8>>>,
}

#[async_trait::async_trait]
impl super::channels::FleetRunner for ScriptedFleet {
    async fn run(
        &self,
        command: tokio::process::Command,
        input: super::process::Input<'_>,
        _timeout: Duration,
    ) -> Result<super::process::ProcessOutput, super::process::RunError> {
        use super::process::{ProcessOutput, RunError};
        use std::os::unix::process::ExitStatusExt as _;
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let action = match args.get(3).map(String::as_str) {
            None if args == ["daemon", "status"] => "status",
            Some("show") => "show",
            Some("send") => "send",
            _ => panic!("expected a Fleet command"),
        };
        self.commands.lock().unwrap().push(action);
        let output = |code: i32, stdout: &[u8]| ProcessOutput {
            code: Some(code),
            stdout: stdout.to_vec(),
            stdout_complete: true,
            stderr: Vec::new(),
            cut: false,
        };
        if args == ["daemon", "status"] {
            if self.status_elapsed_ms != 0 {
                process::seams()
                    .probe_elapsed
                    .store(self.status_elapsed_ms, Ordering::Relaxed);
            }
            if self.pause_status {
                let entered = self.inside_show.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                let release = self.leave_show.lock().await.take().unwrap();
                release.await.unwrap();
            }
            return Ok(output(0, b""));
        }
        assert!(!self.pause_status, "stale job ran a session command");
        let given = self.pipe.lock().ok().and_then(|mut pipe| pipe.take());
        if self.old && given.is_none() && args.iter().any(|arg| arg == "--if-state") {
            return Ok(output(2, b""));
        }
        if self.refuse_steer && args.iter().any(|arg| arg == "--steer") {
            return Ok(ProcessOutput {
                stderr: b"steering is unavailable\n".to_vec(),
                ..output(5, b"")
            });
        }
        let status = if self.old && given.is_some() {
            2 << 8
        } else {
            0
        };
        let (stdin, own) = if let Some(pipe) = given {
            (pipe, None)
        } else {
            let (stdin, own) = tokio::io::duplex(1 << 20);
            (stdin, Some(own))
        };
        let input = if self.expired {
            input.with_deadline(Instant::now())
        } else {
            input
        };
        let exited = if self.hang.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let deadline = std::pin::pin!(std::future::ready(()));
            let exit = std::future::pending::<std::io::Result<std::process::ExitStatus>>();
            super::process::drive(stdin, input, exit, deadline).await
        } else {
            let exit = std::future::ready(Ok(std::process::ExitStatus::from_raw(status)));
            let deadline = std::pin::pin!(std::future::pending::<()>());
            super::process::drive(stdin, input, exit, deadline).await
        };
        let (exited, feed) = exited;
        let ran = super::process::settle(
            feed,
            match exited {
                Some(Ok(status)) => Ok(ProcessOutput {
                    code: status.code(),
                    stdout: Vec::new(),
                    stdout_complete: true,
                    stderr: Vec::new(),
                    cut: false,
                }),
                Some(Err(_)) => Err(RunError::Spawn),
                None => Err(RunError::Timeout),
            },
        );
        let Some(mut own) = own else {
            // The test reads the given pipe.
            return ran;
        };
        ran?;
        let mut input = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut own, &mut input)
            .await
            .map_err(|_| RunError::Spawn)?;
        if args.iter().any(|arg| arg == "show") {
            let inside = self
                .inside_show
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(inside) = inside {
                let _ = inside.send(());
            }
            let leave = self.leave_show.lock().await.take();
            if let Some(leave) = leave {
                let _ = leave.await;
            }
            return Ok(output(0, br#"{"state":{"state":"idle"}}"#));
        }
        if let Ok(mut sent) = self.sent.lock() {
            sent.push(input);
        }
        Ok(output(0, b""))
    }
}

async fn delete_across_a_claimed_batch(at: DeleteAt) -> TestResult {
    use board_core::{ActorRef, AgentKind, NewAgent, TokenDigest};
    use board_store::WriteCtx;
    const SECRET: &str = "ghp_LVP08ClaimedSecret0123456789";
    let dir = tempfile::tempdir()?;
    let (url, received) = server(204).await?;
    let (quiet_url, quiet_stop, quiet) = body_counter().await?;
    let db_path = dir.path().join("claimed.db");
    // Kept concrete as well, so the restart row can close it.
    let concrete = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let store: Arc<dyn Store> = Arc::clone(&concrete) as Arc<dyn Store>;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let register = |name: &'static str, digest: u8, channels, ttl_secs: Option<u64>| {
        let (store, mut admin) = (Arc::clone(&store), admin.clone());
        if ttl_secs == Some(60) {
            // The store's shortest ttl is 60 s: register 57 s in the past,
            // so the agent expires about 3 s from now.
            admin.now = Timestamp(Timestamp::now().0.saturating_sub(57_000));
        }
        async move {
            let agent = store
                .register_agent(
                    &admin,
                    NewAgent {
                        name: AgentName::parse(name)?,
                        parent: None,
                        ttl_secs,
                        kind: AgentKind::Agent,
                        display_name: None,
                        harness: None,
                        harness_ref: None,
                        delivery_channels: channels,
                    },
                    TokenDigest::new([digest; 32]),
                )
                .await?
                .value;
            TestResult::Ok(WriteCtx {
                actor: ActorRef::Agent {
                    agent: AgentRef::from(&agent),
                    token_digest: TokenDigest::new([digest; 32]),
                },
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            })
        }
    };
    let channel = if at.fleet() {
        serde_json::json!({
            "kind":"fleet","session":"ses_claimed","fleet_home":dir.path(),
            "wake":["idle"],"content":"summary"
        })
    } else if at.exec() {
        // The recording runner does not start this command.
        serde_json::json!({
            "kind":"exec","argv":["/nonexistent/board-exec-not-run"],
            "timeout_secs":20,"content":"summary"
        })
    } else {
        let target = if at.stops() || matches!(at, DeleteAt::DisabledBeforeARestart) {
            &quiet_url
        } else {
            &url
        };
        serde_json::json!({
            "kind":"webhook","url":target,"timeout_secs":20,"content":"summary"
        })
    };
    // The expiry row's receiver expires a few seconds after the start, so
    // its batch is claimed and held before then. The sweep row's receiver
    // expires in an hour, before the sweep's clock.
    let ttl = match at {
        DeleteAt::ExpiryAfterTheCheck => Some(60),
        DeleteAt::SweepThenClockStepBack => Some(3600),
        _ => None,
    };
    let receiver = register("claimed-receiver", 61, vec![registration(channel)], ttl).await?;
    let author = register("claimed-author", 62, Vec::new(), None).await?;
    let receiver_id = receiver.actor.id().ok_or("receiver id")?;
    // The disable rows go through the daemon, whose epochs the worker reads.
    let daemon = crate::Board::new(
        Arc::clone(&store),
        crate::DaemonMeta {
            version: "test".to_owned(),
            build: "delivery-test".to_owned(),
            pid: std::process::id(),
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        },
    );
    let board = store
        .create_board(
            &author,
            board_core::input::NewBoard {
                slug: board_core::BoardSlug::parse("claimed")?,
                name: "claimed".to_owned(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
                instructions: board_core::Instructions::empty(),
            },
        )
        .await?
        .value
        .board;
    store.join_board(&receiver, board.id).await?;
    let item = store
        .create_item(
            &author,
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(board_core::CreatorLevel::None),
                board: board.id,
                kind: board_core::ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: board_core::ItemTitle::parse("claimed batch")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                priority: board_core::Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &receiver,
            item.id,
            vec![receiver.actor.id().ok_or("receiver id")?],
            Some(board_core::SubscriptionLevel::All),
            board_core::input::Precondition::default(),
        )
        .await?;
    let body = if at.mention() {
        format!("@claimed-receiver\t{SECRET}\r\nDo not preview this line")
    } else {
        format!("pasted {SECRET}")
    };
    let comment = store
        .add_comment(
            &author,
            item.id,
            board_core::CommentBody::parse(&body)?,
            board_core::CommentKind::Comment,
            None,
            board_core::input::Precondition::default(),
        )
        .await?
        .value
        .comment;

    let away = if matches!(at, DeleteAt::MentionMoveAfterLaunch) {
        let away = board_core::input::NewBoard {
            slug: board_core::BoardSlug::parse("claimed-away")?,
            name: "claimed-away".to_owned(),
            description: String::new(),
            icon: None,
            color: None,
            task_statuses: None,
            project_statuses: None,
            instructions: board_core::Instructions::empty(),
        };
        let away = store.create_board(&author, away).await?.value.board.id;
        // A subscriber joins the target board with the task: the receiver
        // unsubscribes, so the move grants it nothing.
        let precondition = board_core::input::Precondition::default();
        store
            .remove_subscribers(&receiver, item.id, vec![receiver_id], precondition)
            .await?;
        Some(away)
    } else {
        None
    };
    if matches!(
        at,
        DeleteAt::MentionGrantEndAfterLaunch | DeleteAt::MentionMoveAfterLaunch
    ) {
        store.set_admin_grants_only(true);
    }
    // The worker notes the generation, claims the batch (its summary quotes
    // the comment), and the delete commits before the send.
    let mut generation = store.redaction_generation().finished;
    let mut batch = store
        .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("no batch was claimed")?;
    assert_eq!(
        serde_json::to_string(&batch.payload)?.contains(SECRET),
        !at.mention(),
        "only the ordinary comment excerpt can hold the source body"
    );
    if matches!(at, DeleteAt::MentionRetryAfterDelete) {
        let due = Timestamp::now();
        store
            .finish_delivery(&batch, DeliveryOutcome::Retry { next_at: due }, due)
            .await?;
        store.delete_comment(&author, comment.id).await?;
        generation = store.redaction_generation().finished;
        let retry = store
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("no mention retry was claimed")?;
        assert_eq!(retry.key, batch.key);
        assert_eq!(retry.payload.message_ids, batch.payload.message_ids);
        batch = retry;
    }
    let newest = batch
        .payload
        .message_ids
        .last()
        .copied()
        .ok_or("no message")?;
    if matches!(at, DeleteAt::LegacyPurgeBeforeRetry) {
        let due = Timestamp::now();
        store
            .finish_delivery(&batch, DeliveryOutcome::Retry { next_at: due }, due)
            .await?;
        let current = format!("{}\nAdditional context", comment.body.as_str());
        store
            .edit_comment(
                &author,
                comment.id,
                board_core::CommentBody::parse(&current)?,
                None,
            )
            .await?;
        let purged = store.purge_comment_revisions(&author, comment.id).await?;
        assert_eq!(purged.value, 1);
        let path = dir.path().join("claimed.db");
        let (key, stale) = (batch.key.clone(), serde_json::to_string(&batch)?);
        let changed = tokio::task::spawn_blocking(move || {
            rusqlite::Connection::open(path)?.execute(
                "UPDATE deliveries SET batch_data=? WHERE batch_key=? AND batch_data IS NOT NULL",
                rusqlite::params![stale, key],
            )
        })
        .await??;
        assert_eq!(changed, 1, "the legacy retry fixture was not stored");
        let retry = store
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("no retry was claimed")?;
        assert_eq!(retry.key, batch.key);
        assert_eq!(retry.payload.message_ids, batch.payload.message_ids);
        let prompt = retry.payload.fleet_prompt(DeliveryContent::Summary);
        assert!(!prompt.contains(SECRET), "the retry contains removed text");
        assert!(
            !prompt.contains("Preview for message "),
            "unexpected preview"
        );
        return Ok(());
    }
    if matches!(
        at,
        DeleteAt::AfterTheFleetStart | DeleteAt::PurgeAfterTheFleetStart
    ) {
        let newest = batch
            .payload
            .message_ids
            .last()
            .ok_or("no message in the batch")?;
        let prompt = batch.payload.fleet_prompt(DeliveryContent::Summary);
        let label = format!(
            "Preview for message {newest} · comment {}: pasted {SECRET}",
            comment.id
        );
        assert!(
            prompt.lines().any(|line| line == label),
            "the claimed preview lacks its labels or text"
        );
    }
    let (pause, due, resume) = match at {
        DeleteAt::AtTheWebhookBody
        | DeleteAt::DisableAtTheWebhookBody
        | DeleteAt::RemoveWebhookAtTheBody
        | DeleteAt::ReplaceWebhookAtTheBody => SendPause::at_the_body(),
        DeleteAt::AfterTheFleetStart
        | DeleteAt::PurgeAfterTheFleetStart
        | DeleteAt::MentionDeleteAfterLaunch
        | DeleteAt::MentionPurgeAfterLaunch
        | DeleteAt::MentionGrantEndAfterLaunch
        | DeleteAt::MentionMoveAfterLaunch
        | DeleteAt::AfterTheFleetStartThenTimeout
        | DeleteAt::AfterTheFleetStartThenCancel
        | DeleteAt::AfterTheFleetStartThenMarkRead
        | DeleteAt::BeforeTheExecStart
        | DeleteAt::DisableAfterTheFleetStart
        | DeleteAt::RefusedDisableAfterTheFleetStart
        | DeleteAt::DisableHeldAfterItsCommit
        | DeleteAt::RefusedDisable
        | DeleteAt::SweepThenClockStepBack
        | DeleteAt::ExpiryAfterTheCheck
        | DeleteAt::RemoveExecAfterTheCheck
        | DeleteAt::ReplaceExecAfterTheCheck
        | DeleteAt::RemoveFleetAfterTheCheck
        | DeleteAt::ReplaceFleetAfterTheCheck => SendPause::after_the_check(),
        _ => SendPause::new(),
    };
    let paused = matches!(
        at,
        DeleteAt::BeforeTheSend
            | DeleteAt::BeforeTheExecStart
            | DeleteAt::BeforeTheExecCheck
            | DeleteAt::AtTheWebhookBody
            | DeleteAt::AfterTheFleetStart
            | DeleteAt::PurgeAfterTheFleetStart
            | DeleteAt::MentionDeleteAfterLaunch
            | DeleteAt::MentionPurgeAfterLaunch
            | DeleteAt::MentionGrantEndAfterLaunch
            | DeleteAt::MentionMoveAfterLaunch
            | DeleteAt::AfterTheFleetStartThenTimeout
            | DeleteAt::AfterTheFleetStartThenCancel
            | DeleteAt::AfterTheFleetStartThenMarkRead
            | DeleteAt::DisableAtTheWebhookBody
            | DeleteAt::DisableAfterTheFleetStart
            | DeleteAt::RefusedDisableAfterTheFleetStart
            | DeleteAt::DisableHeldAfterItsCommit
            | DeleteAt::RefusedDisable
            | DeleteAt::SweepThenClockStepBack
            | DeleteAt::ExpiryAfterTheCheck
            | DeleteAt::RemoveExecAfterTheCheck
            | DeleteAt::ReplaceExecAfterTheCheck
            | DeleteAt::RemoveWebhookAtTheBody
            | DeleteAt::ReplaceWebhookAtTheBody
            | DeleteAt::RemoveFleetAfterTheCheck
            | DeleteAt::ReplaceFleetAfterTheCheck
    );
    let retry_hold = matches!(
        at,
        DeleteAt::AfterTheFleetStartThenMarkRead | DeleteAt::RefusedDisableAfterTheFleetStart
    )
    .then(|| pause.hold_the_retry());
    let pause = paused.then(|| Arc::new(pause));
    let recorded = Arc::new(RecordedExec::default());
    let (inside_show, show_entered) = oneshot::channel();
    let (leave_show, show_released) = oneshot::channel();
    let (pipe, mut piped) = tokio::io::duplex(PIPE_BYTES);
    let scripted = Arc::new(ScriptedFleet {
        pause_status: false,
        status_elapsed_ms: 0,
        old: matches!(
            at,
            DeleteAt::DuringTheFleetShow | DeleteAt::MidStdinWriteOnAnOlderFleet
        ),
        pipe: std::sync::Mutex::new(at.mid_stdin().then_some(pipe)),
        hang: std::sync::atomic::AtomicBool::new(matches!(
            at,
            DeleteAt::AfterTheFleetStartThenTimeout
        )),
        inside_show: std::sync::Mutex::new(Some(inside_show)),
        leave_show: Mutex::new(Some(show_released)),
        ..Default::default()
    });
    let fleet = if at.fleet() {
        Arc::new(FleetChannel::with_runner(
            Arc::clone(&scripted) as Arc<dyn super::channels::FleetRunner>
        ))
    } else {
        // A webhook batch never calls `fleet`; no fake is run.
        Arc::new(FleetChannel::with_path(dir.path().as_os_str().to_owned()))
    };
    if matches!(at, DeleteAt::BeforeTheWorker) {
        store.delete_comment(&author, comment.id).await?;
    }
    if matches!(at, DeleteAt::DisabledBeforeARestart) {
        // A control receiver, subscribed after the claim, gets the next
        // comment: the new worker's delivery to it shows that it ran. The
        // receiver gets that comment too, as a pending batch.
        let (control_url, control_received) = server(204).await?;
        let control_channel = serde_json::json!({
            "kind":"webhook","url":control_url,"timeout_secs":20,"content":"summary"
        });
        let control = register(
            "claimed-control",
            63,
            vec![registration(control_channel)],
            None,
        )
        .await?;
        store.join_board(&control, board.id).await?;
        store
            .add_subscribers(
                &control,
                item.id,
                vec![control.actor.id().ok_or("control id")?],
                Some(board_core::SubscriptionLevel::All),
                board_core::input::Precondition::default(),
            )
            .await?;
        store
            .add_comment(
                &author,
                item.id,
                board_core::CommentBody::parse("a later comment")?,
                board_core::CommentKind::Comment,
                None,
                board_core::input::Precondition::default(),
            )
            .await?;
        daemon
            .dispatch(disable_receiver()?, &ActorRef::LocalAdmin)
            .await?;
        // The restart: the daemon and its epochs go, the store is closed and
        // opened again (its start-up recovery runs), and a new worker with
        // new epochs runs on it.
        drop(daemon);
        drop(batch);
        drop(store);
        Arc::try_unwrap(concrete)
            .map_err(|_| "the store is still shared")?
            .close()
            .await?;
        let path = dir.path().join("claimed.db");
        let reopened: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path))
                .await??,
        );
        let (_probe_sender, probes) = mpsc::channel(4);
        let (_nudge_sender, nudges) = mpsc::channel(4);
        let (shutdown, stop) = watch::channel(false);
        let task = tokio::spawn(run(
            Arc::clone(&reopened),
            Disables::default(),
            DeliveryConfig {
                home: dir.path().to_path_buf(),
                allow_remote_https: false,
                fleet_bin: None,
            },
            Arc::default(),
            probes,
            nudges,
            stop,
        ));
        tokio::time::timeout(Duration::from_secs(30), control_received).await??;
        // The worker claims every due batch in one pass and finishes its
        // attempts before it stops: a receiver batch it could claim has
        // completed its request by now.
        let _ = shutdown.send(true);
        tokio::time::timeout(Duration::from_secs(30), task).await??;
        let _ = quiet_stop.send(());
        let body = tokio::time::timeout(Duration::from_secs(60), quiet).await???;
        assert_eq!(
            body, 0,
            "the disabled receiver gets zero body bytes after the restart"
        );
        return Ok(());
    }
    let lease_hold = if matches!(at, DeleteAt::RefusedDisable) {
        crate::test_support::refuse_next_credential_change(&daemon);
        let (pending, release) = crate::test_support::hold_next_credential_change(&daemon);
        let request = disable_receiver()?;
        let caller = {
            let daemon = daemon.clone();
            tokio::spawn(async move { daemon.dispatch(request, &ActorRef::LocalAdmin).await })
        };
        tokio::time::timeout(Duration::from_secs(30), pending).await??;
        let (committed, commits) = std::sync::mpsc::channel();
        let probe: board_store_sqlite::CommitProbe = Arc::new(
            move |_: &[serde_json::Value], _: &[Arc<board_core::Event>]| {
                let _ = committed.send(Timestamp::now());
            },
        );
        board_store_sqlite::test_support::set_commit_probe(&concrete, Some(probe));
        Some((caller, release, commits))
    } else {
        None
    };
    let mut worker = tokio::spawn(deliver_batch(
        Arc::clone(&store),
        ExecChannel::with_runner(Arc::clone(&recorded) as Arc<dyn super::channels::ExecRunner>),
        WebhookChannel {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
        },
        fleet,
        batch,
        generation,
        daemon.disables.watch(receiver_id, inactive_shutdown()),
        pause,
    ));
    // The lease ends 2 minutes after its last renewal.
    let mut lease_cutoff = None;
    if let Some((caller, release, commits)) = lease_hold {
        let renewed =
            tokio::task::spawn_blocking(move || commits.recv_timeout(Duration::from_secs(30)))
                .await??;
        board_store_sqlite::test_support::set_commit_probe(&concrete, None);
        while Timestamp::now() <= renewed {
            tokio::task::yield_now().await;
        }
        lease_cutoff = Some(Timestamp(renewed.0 + 120_000 + 1));
        let _ = release.send(());
        let refused = tokio::time::timeout(Duration::from_secs(30), caller).await??;
        assert!(refused.is_err(), "the store refused the disable");
    }
    if paused {
        // Wait for the worker to reach the selected pause.
        // Run the test action before the worker resumes.
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        match at {
            DeleteAt::DisableAtTheWebhookBody | DeleteAt::DisableAfterTheFleetStart => {
                daemon
                    .dispatch(disable_receiver()?, &ActorRef::LocalAdmin)
                    .await?;
            }
            DeleteAt::RemoveExecAfterTheCheck
            | DeleteAt::RemoveWebhookAtTheBody
            | DeleteAt::RemoveFleetAfterTheCheck => {
                daemon
                    .dispatch(update_channels(&[])?, &ActorRef::LocalAdmin)
                    .await?;
            }
            DeleteAt::ReplaceExecAfterTheCheck => {
                let replacement = serde_json::json!({
                    "kind": "exec",
                    "argv": ["/nonexistent/board-exec-replaced"],
                    "timeout_secs": 20,
                    "content": "summary"
                });
                daemon
                    .dispatch(update_channels(&[replacement])?, &ActorRef::LocalAdmin)
                    .await?;
            }
            DeleteAt::ReplaceWebhookAtTheBody => {
                let replacement = serde_json::json!({
                    "kind": "webhook",
                    "url": url,
                    "timeout_secs": 20,
                    "content": "summary"
                });
                daemon
                    .dispatch(update_channels(&[replacement])?, &ActorRef::LocalAdmin)
                    .await?;
            }
            DeleteAt::ReplaceFleetAfterTheCheck => {
                let replacement = serde_json::json!({
                    "kind": "fleet",
                    "session": "ses_replaced",
                    "fleet_home": dir.path(),
                    "wake": ["idle"],
                    "content": "summary"
                });
                daemon
                    .dispatch(update_channels(&[replacement])?, &ActorRef::LocalAdmin)
                    .await?;
            }
            DeleteAt::RefusedDisableAfterTheFleetStart => {
                crate::test_support::refuse_next_credential_change(&daemon);
                let refused = daemon
                    .dispatch(disable_receiver()?, &ActorRef::LocalAdmin)
                    .await;
                assert!(refused.is_err(), "the store refused the disable");
            }
            DeleteAt::RefusedDisable => {
                let cutoff = lease_cutoff.ok_or("no lease cutoff")?;
                store.maintain_deliveries(cutoff).await?;
                let reclaimed = store
                    .claim_delivery(cutoff, &board_store::ChannelExclusion::new())
                    .await?;
                assert!(
                    reclaimed.is_none(),
                    "the worker holds a current lease at the hand-off"
                );
            }
            DeleteAt::DisableHeldAfterItsCommit => {
                let (committed, release) =
                    crate::test_support::hold_next_credential_commit(&daemon);
                let request = disable_receiver()?;
                let caller = {
                    let daemon = daemon.clone();
                    tokio::spawn(
                        async move { daemon.dispatch(request, &ActorRef::LocalAdmin).await },
                    )
                };
                tokio::time::timeout(Duration::from_secs(30), committed).await??;
                let _ = resume.send(());
                // The disable committed and holds before its post-commit
                // reads: the stale retry must end without them.
                let ended = tokio::time::timeout(Duration::from_secs(10), &mut worker).await;
                assert!(
                    ended.is_ok(),
                    "the stale retry ends while the disable's post-commit reads are held"
                );
                assert!(
                    ended.is_ok_and(|joined| joined.is_ok()),
                    "the worker task ends without a panic"
                );
                let _ = release.send(());
                tokio::time::timeout(Duration::from_secs(30), caller).await???;
                let sent = scripted
                    .sent
                    .lock()
                    .map_err(|_| "the scripted runner is poisoned")?
                    .len();
                assert_eq!(sent, 0, "a cancelled batch sends nothing");
                return Ok(());
            }
            DeleteAt::SweepThenClockStepBack => {
                crate::test_support::set_sweep_clock_offset(&daemon, Duration::from_secs(7200));
                let mut epochs = daemon.disables.watch(receiver_id, inactive_shutdown());
                let epoch = epochs
                    .settled()
                    .await
                    .ok_or("the receiver epoch is settled")?;
                let check = SendCheck {
                    disable: Some((&epochs.hold, epoch)),
                    expires_at: store
                        .get_agent(&board_core::AgentLookup::Id(receiver_id))
                        .await?
                        .expires_at,
                    ..SendCheck::ALWAYS
                }
                .owned();
                assert!(
                    check().is_ok(),
                    "the check accepts the receiver before the sweep"
                );
                let ready = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                let sweep = tokio::spawn(crate::board::SWEEP_HOLD.scope(
                    (Arc::clone(&ready), Arc::clone(&release)),
                    {
                        let daemon = daemon.clone();
                        async move { daemon.expire_due_agents(16).await }
                    },
                ));
                tokio::time::timeout(Duration::from_secs(30), ready.notified()).await?;
                let current = check();
                release.notify_one();
                let expired = tokio::time::timeout(Duration::from_secs(30), sweep).await???;
                assert_eq!(current, Err(SendStop::Stale));
                assert_eq!(expired, vec![receiver_id], "the sweep expired the receiver");
                assert!(
                    Timestamp::now()
                        < store
                            .get_agent(&board_core::AgentLookup::Id(receiver_id))
                            .await?
                            .expires_at
                            .ok_or("no expiry")?,
                    "the send check's clock is before the receiver's expiry"
                );
            }
            DeleteAt::ExpiryAfterTheCheck => {
                let expires_at = store
                    .get_agent(&board_core::AgentLookup::Id(receiver_id))
                    .await?
                    .expires_at
                    .ok_or("no expiry")?;
                assert!(
                    Timestamp::now() < expires_at,
                    "the set-up outlasted the receiver's ttl"
                );
                // No sweep runs: only the send check's clock check can stop
                // the send.
                while Timestamp::now() < expires_at {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            DeleteAt::PurgeAfterTheFleetStart => {
                let current = format!("{}\nAdditional context", comment.body.as_str());
                store
                    .edit_comment(
                        &author,
                        comment.id,
                        board_core::CommentBody::parse(&current)?,
                        None,
                    )
                    .await?;
                let purged = store.purge_comment_revisions(&author, comment.id).await?;
                assert_eq!(purged.value, 1, "the previous revision was purged");
            }
            DeleteAt::MentionGrantEndAfterLaunch => {
                let receiver = board_core::AgentLookup::Id(receiver_id);
                store
                    .remove_member(&admin, board.id, receiver, false)
                    .await?;
            }
            DeleteAt::MentionMoveAfterLaunch => {
                let away = away.ok_or("no away board")?;
                let precondition = board_core::input::Precondition::default();
                store
                    .move_item_board(
                        &admin,
                        item.id,
                        away,
                        None,
                        None,
                        None,
                        precondition,
                        1 << 40,
                    )
                    .await?;
                let granted = store.board_memberships(receiver_id, &[away]).await?;
                assert!(
                    granted.is_empty(),
                    "the move granted the receiver its board"
                );
            }
            DeleteAt::MentionPurgeAfterLaunch => {
                store
                    .edit_comment(
                        &author,
                        comment.id,
                        board_core::CommentBody::parse("Current visible text")?,
                        None,
                    )
                    .await?;
                let purged = store.purge_comment_revisions(&author, comment.id).await?;
                assert_eq!(purged.value, 1, "the previous revision was purged");
            }
            _ => {
                store.delete_comment(&author, comment.id).await?;
            }
        }
        if matches!(at, DeleteAt::AfterTheFleetStartThenCancel) {
            // Removing the channel cancels its batch.
            store
                .update_agent(
                    &admin,
                    receiver.actor.id().ok_or("receiver id")?,
                    board_core::AgentPatch {
                        delivery_channels: Some(Vec::new()),
                        ..board_core::AgentPatch::default()
                    },
                )
                .await?;
        }
        let _ = resume.send(());
    }
    if let Some((due, resume)) = retry_hold {
        let reached = tokio::time::timeout(Duration::from_secs(30), due).await?;
        if matches!(at, DeleteAt::RefusedDisableAfterTheFleetStart) {
            assert!(
                reached.is_ok(),
                "a refused disable makes the first attempt stale, and the retry starts"
            );
            let before = scripted
                .sent
                .lock()
                .map_err(|_| "the scripted runner is poisoned")?
                .len();
            assert_eq!(before, 0, "no payload goes out before the retry");
        } else {
            // The retry renewed its lease and looked its channel up: the
            // receiver reads its inbox there, which cancels the batch.
            reached?;
            store.mark_read(&receiver, None).await?;
        }
        let _ = resume.send(());
    }
    if at.mid_stdin() {
        use tokio::io::AsyncReadExt;
        let mut written = vec![0; PIPE_BYTES];
        tokio::time::timeout(Duration::from_secs(30), piped.read_exact(&mut written)).await??;
        if matches!(at, DeleteAt::RefusedDisableMidStdin) {
            crate::test_support::refuse_next_credential_change(&daemon);
            let refused = daemon
                .dispatch(disable_receiver()?, &ActorRef::LocalAdmin)
                .await;
            assert!(refused.is_err(), "the store refuses the disable");
        } else {
            store.delete_comment(&author, comment.id).await?;
        }
        tokio::time::timeout(Duration::from_secs(30), piped.read_to_end(&mut written)).await??;
        assert!(
            (PIPE_BYTES..=2 * PIPE_BYTES).contains(&written.len()),
            "the check stops the input"
        );
    }
    if at.exec() {
        tokio::time::timeout(Duration::from_secs(30), worker).await??;
        let starts = recorded.starts.load(std::sync::atomic::Ordering::SeqCst);
        let inputs = recorded
            .inputs
            .lock()
            .map_err(|_| "the recording runner is poisoned")?
            .iter()
            .map(|input| String::from_utf8_lossy(input).into_owned())
            .collect::<Vec<_>>();
        assert!(
            inputs.iter().all(|input| !input.contains(SECRET)),
            "the exec input held removed text"
        );
        if at.stops() {
            assert_eq!(starts, 1, "no retry starts after the channel change");
            assert!(
                inputs.iter().all(String::is_empty),
                "zero payload bytes go out after the channel change"
            );
            return Ok(());
        }
        if matches!(at, DeleteAt::BeforeTheExecCheck) {
            // The check stops the stale attempt before it starts the command.
            assert_eq!(
                starts, 1,
                "the pre-start check keeps a stale attempt from the runner"
            );
            assert_eq!(inputs.len(), 1, "only the reloaded attempt ran");
            assert!(inputs[0].contains("summary"), "the summary payload");
            return Ok(());
        }
        assert_eq!(starts, 2, "the stale start, then the reloaded one");
        assert_eq!(inputs.len(), 2, "the stale start, then the reloaded one");
        assert_eq!(inputs[0], "", "the stale start got no bytes");
        assert!(inputs[1].contains("summary"), "the summary payload");
        return Ok(());
    }
    if matches!(at, DeleteAt::DuringTheFleetShow) {
        // The worker checked the payload, the guarded send found an older
        // fleet, and `session show` runs: the delete commits there.
        tokio::time::timeout(Duration::from_secs(30), show_entered).await??;
        store.delete_comment(&author, comment.id).await?;
        let _ = leave_show.send(());
    } else {
        // No other case holds `session show`.
        drop(leave_show);
    }
    if at.fleet() {
        tokio::time::timeout(Duration::from_secs(30), worker).await??;
        let sent = scripted
            .sent
            .lock()
            .map_err(|_| "the scripted runner is poisoned")?
            .iter()
            .map(|input| String::from_utf8_lossy(input).into_owned())
            .collect::<Vec<_>>();
        if matches!(at, DeleteAt::MidStdinWriteOnAnOlderFleet) {
            assert!(sent.is_empty(), "a failing exit keeps its outcome");
            return Ok(());
        }
        if matches!(
            at,
            DeleteAt::MidStdinWrite | DeleteAt::RefusedDisableMidStdin
        ) {
            assert!(sent.is_empty(), "no full payload goes out in the same run");
            let channel = &store
                .get_agent(&board_core::AgentLookup::Id(receiver_id))
                .await?
                .delivery_channels[0];
            assert_eq!(
                channel.last_error.as_ref().map(|failure| failure.reason),
                Some(DeliveryFailureReason::MaybeStarted),
                "a stop after a prefix ends as maybe_started"
            );
            let events = store
                .inbox_after(
                    receiver_id,
                    &board_core::Cursor::start(store.store_id()),
                    100,
                )
                .await?;
            assert!(
                events.iter().any(|event| matches!(
                    event.body,
                    board_core::InboxEventBody::DeliveryMaybeStarted { attempt: 1, .. }
                )),
                "the receiver sees that the messages may repeat"
            );
            return Ok(());
        }
        if matches!(at, DeleteAt::RefusedDisableAfterTheFleetStart) {
            assert_eq!(sent.len(), 1, "the retry delivers the batch once");
            return Ok(());
        }
        if matches!(at, DeleteAt::RefusedDisable) {
            assert_eq!(sent.len(), 1, "the batch is sent once");
            return Ok(());
        }
        if at.stops()
            || matches!(
                at,
                DeleteAt::AfterTheFleetStartThenCancel | DeleteAt::AfterTheFleetStartThenMarkRead
            )
        {
            assert!(
                sent.is_empty(),
                "the cancelled batch was sent ({} inputs)",
                sent.len()
            );
            return Ok(());
        }
        assert_eq!(sent.len(), 1, "one send, with the reloaded payload");
        if matches!(
            at,
            DeleteAt::MentionLive | DeleteAt::MentionPurgeAfterLaunch
        ) {
            let first_line = if matches!(at, DeleteAt::MentionLive) {
                format!("@claimed-receiver\\t{SECRET}")
            } else {
                assert!(!sent[0].contains(SECRET), "the mention quotes removed text");
                "Current visible text".to_owned()
            };
            let label = format!(
                "Preview for message {newest} · comment {}: {first_line}",
                comment.id
            );
            assert!(
                sent[0].lines().any(|line| line == label),
                "the Fleet mention lacks the current source preview"
            );
            assert!(!sent[0].contains("Do not preview this line"), "extra line");
            return Ok(());
        }
        assert!(
            sent.iter().all(|input| !input.contains(SECRET)),
            "the fleet channel sent removed text"
        );
        if matches!(
            at,
            DeleteAt::AfterTheFleetStart
                | DeleteAt::PurgeAfterTheFleetStart
                | DeleteAt::MentionDeleteAfterLaunch
                | DeleteAt::MentionRetryAfterDelete
                | DeleteAt::MentionGrantEndAfterLaunch
                | DeleteAt::MentionMoveAfterLaunch
        ) {
            assert!(
                !sent[0].contains("Preview for message "),
                "the reloaded prompt must not preview removed text"
            );
        }
        if matches!(
            at,
            DeleteAt::MentionGrantEndAfterLaunch | DeleteAt::MentionMoveAfterLaunch
        ) {
            // The item line of each message: its reference and title.
            let items = sent[0].lines().filter(|line| line.starts_with("- from "));
            for line in items {
                for name in ["claimed#1", "claimed batch", "claimed-away"] {
                    assert!(!line.contains(name), "the retry names its task: {line}");
                }
            }
        }
        return Ok(());
    }
    tokio::time::timeout(Duration::from_secs(30), worker).await??;
    if at.stops() {
        // The worker ended and dropped its client: the counter reads each
        // connection to its end.
        let _ = quiet_stop.send(());
        let body = tokio::time::timeout(Duration::from_secs(60), quiet).await???;
        assert_eq!(
            body, 0,
            "zero body bytes go out after the disable, expiry or channel change"
        );
        return Ok(());
    }
    let sent = String::from_utf8(tokio::time::timeout(Duration::from_secs(30), received).await??)?;
    assert!(
        sent.contains("summary"),
        "the webhook got the summary payload"
    );
    assert!(!sent.contains(SECRET), "the worker sent removed text");
    Ok(())
}

/// Starts a real child in the group that `group` leads (a group of its own
/// with no pin), as `process::run` does. The child starts a real grandchild
/// (`sleep <secs>`, in the same group), writes the grandchild's pid to
/// `pid_file` (written to a temporary name first and moved, so the file
/// exists only with the whole pid in it), and, unless `exit_first`, waits for
/// it. Both end by themselves within `secs`.
async fn group_with_grandchild(
    dir: &Path,
    group: &process::ProcessGroup,
    secs: u32,
    exit_first: bool,
) -> Result<(tokio::process::Child, std::path::PathBuf), Box<dyn std::error::Error + Send + Sync>> {
    let path = dir.join("group.sh");
    let pid_file = dir.join("grandchild.pid");
    script(
        &path,
        &format!(
            "#!/bin/sh\n/bin/sleep {secs} &\necho $! > '{pid}.tmp'\nmv '{pid}.tmp' '{pid}'\n{wait}\n",
            pid = pid_file.display(),
            wait = if exit_first { "exit 0" } else { "wait" }
        ),
    )
    .await?;
    let child = tokio::process::Command::new(&path)
        .process_group(group.leader().map_or(0, board_core::SignalPid::get))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    wait_for_file(&pid_file).await?;
    Ok((child, pid_file))
}

/// Whether the real process recorded in `pid_file` still runs (not gone, not
/// a zombie). Only `ps` reads the pid: no signal is sent to it.
async fn recorded_process_runs(
    pid_file: &Path,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let text = tokio::fs::read_to_string(pid_file).await?;
    let pid = board_core::SignalPid::parse(&text).ok_or("the recorded pid is not over 1")?;
    let status = tokio::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .await?;
    let state = String::from_utf8_lossy(&status.stdout);
    Ok(!state.trim().is_empty() && !state.trim().starts_with('Z'))
}

/// The pin starts with an empty environment: a pin script that lists its
/// environment sees neither `PATH` nor `HOME`, which the test process has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pin_starts_with_an_empty_environment() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listing = dir.path().join("pin-env");
    let pin = dir.path().join("pin.sh");
    script(
        &pin,
        &format!(
            "#!/bin/sh\n/usr/bin/env > '{path}.tmp'\n/bin/mv '{path}.tmp' '{path}'\nexec /bin/cat\n",
            path = listing.display()
        ),
    )
    .await?;
    let group = process::ProcessGroup::start_with(
        "test",
        &pin.to_string_lossy(),
        process::install_child_handler,
    )?;
    wait_for_file(&listing).await?;
    let text = tokio::fs::read_to_string(&listing).await?;
    for line in text.lines() {
        let name = line.split('=').next().ok_or("env name")?;
        assert!(
            !matches!(name, "PATH" | "HOME" | "BOARD_HOME") && !name.starts_with("CARGO"),
            "the pin inherited {name}"
        );
    }
    drop(group);
    Ok(())
}

/// A pin that cannot start leaves the group unpinned, and
/// the guard then sends no group signal at all (the grandchild still runs).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpinned_group_gets_no_group_signal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let group = process::ProcessGroup::start_with(
        "test",
        "/nonexistent/fleet-board-114-pin",
        process::install_child_handler,
    )?;
    assert!(group.leader().is_none());
    let (mut child, pid_file) = group_with_grandchild(dir.path(), &group, 3, false).await?;
    drop(group);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        recorded_process_runs(&pid_file).await?,
        "no group signal without a pin"
    );
    // Both end by themselves; nothing here signals them.
    assert!(
        tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await?
            .is_ok()
    );
    Ok(())
}

/// A pin (the group's leader) that
/// died early is a zombie until the guard reaps it. It still holds its pid
/// and its group id, so the group is still the guard's own, and the guard
/// still kills it: the grandchild dies, on Linux and on macOS.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_whose_pin_died_early_is_still_killed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut group = process::ProcessGroup::start("test")?;
    let (_child, pid_file) = group_with_grandchild(dir.path(), &group, 20, false).await?;
    // Kill the pin early, through its own handle; nothing reaps it.
    group.kill_pin_early()?;
    // Before the guard drops, the pin is a zombie: dead and not reaped.
    // Only `ps` reads its pid; no signal follows this read.
    let pin = group.leader().ok_or("the dead pin is not reaped")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = tokio::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pin.to_string()])
            .output()
            .await?;
        if String::from_utf8_lossy(&status.stdout)
            .trim()
            .starts_with('Z')
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the killed pin is not a zombie before the guard drops".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(group);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while recorded_process_runs(&pid_file).await? {
        if tokio::time::Instant::now() >= deadline {
            return Err("the grandchild survived: no group signal for a zombie pin".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// The delivery child is reaped first, as
/// on a normal exit, and the guard then kills its group, because the group
/// is the pin's and the pin is not reaped before the group signal. On macOS
/// the check reads no group id for a reaped pin or a zombie, so the
/// grandchild's death also shows that the pin still ran at the signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_is_killed_after_its_child_is_reaped_while_the_pin_is_not() -> TestResult {
    let dir = tempfile::tempdir()?;
    let group = process::ProcessGroup::start("test")?;
    let (mut child, pid_file) = group_with_grandchild(dir.path(), &group, 30, true).await?;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await??;
    assert!(status.success(), "the child exited by itself: {status}");
    assert!(
        recorded_process_runs(&pid_file).await?,
        "the grandchild outlives the reaped child"
    );
    assert!(
        group.leader().is_some(),
        "the pin is not reaped before the group signal"
    );
    drop(group);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while recorded_process_runs(&pid_file).await? {
        if tokio::time::Instant::now() >= deadline {
            return Err("the grandchild survived the group signal".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// If the SIGCHLD handler cannot be installed,
/// the kernel could reap the pin by itself, so the attempt fails closed
/// before any spawn: no pin starts and the delivery command never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_sigchld_install_fails_the_attempt_before_any_spawn() -> TestResult {
    let dir = tempfile::tempdir()?;
    let pin_mark = dir.path().join("pin-started");
    let command_mark = dir.path().join("command-started");
    let pin = dir.path().join("pin.sh");
    script(
        &pin,
        &format!("#!/bin/sh\ntouch '{}'\nexec /bin/cat\n", pin_mark.display()),
    )
    .await?;
    let command = dir.path().join("command.sh");
    script(
        &command,
        &format!("#!/bin/sh\ntouch '{}'\n", command_mark.display()),
    )
    .await?;
    let group = process::ProcessGroup::start_with("test", &pin.to_string_lossy(), || {
        Err(std::io::Error::other("forced install failure"))
    });
    assert!(group.is_err(), "no group without the SIGCHLD handler");
    let result = process::run_in_group(
        "test",
        tokio::process::Command::new(&command),
        process::Input::plain(&[]),
        std::future::pending(),
        group,
    )
    .await;
    assert!(matches!(result, Err(process::RunError::Spawn)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!pin_mark.exists(), "no pin started");
    assert!(!command_mark.exists(), "the command never ran");
    Ok(())
}

/// Waits, blocking, until `path` exists (a test seam runs inside the
/// attempt, where no await is possible).
fn wait_for_file_blocking(path: &Path) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::other("the child wrote no pid"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Whether the real process recorded in `pid_file` is gone: no process
/// and no zombie, so it was reaped. Only `ps` reads the pid.
async fn recorded_process_gone(
    pid_file: &Path,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let text = tokio::fs::read_to_string(pid_file).await?;
    let pid = board_core::SignalPid::parse(&text).ok_or("the recorded pid is not over 1")?;
    let status = tokio::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .await?;
    Ok(String::from_utf8_lossy(&status.stdout).trim().is_empty())
}

/// A script that starts a real grandchild (`sleep 30`, in its group),
/// records the grandchild's pid in `grandchild.pid` and then its own pid in
/// `child.pid`, and waits. Both end by themselves within 30 s.
async fn recorded_child(dir: &Path) -> TestResult<(std::path::PathBuf, std::path::PathBuf)> {
    let path = dir.join("child.sh");
    let child_pid = dir.join("child.pid");
    script(
        &path,
        &format!(
            "#!/bin/sh\n/bin/sleep 30 &\necho $! > '{dir}/grandchild.pid'\necho $$ > '{dir}/child.tmp'\nmv '{dir}/child.tmp' '{pid}'\nwait\n",
            dir = dir.display(),
            pid = child_pid.display(),
        ),
    )
    .await?;
    Ok((path, child_pid))
}

/// A pipe conversion error after std started the program
/// is `MaybeStarted`, not `Spawn`. Before the attempt returns, the group is
/// killed (the grandchild dies) and the child is killed and reaped by its
/// own waiter (its pid is gone, not a zombie).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_error_after_the_spawn_kills_and_reaps_the_started_child() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (path, child_pid) = recorded_child(dir.path()).await?;
    let seam_pid = child_pid.clone();
    let result = process::run_with_pipes(
        "test",
        tokio::process::Command::new(&path),
        process::Input::plain(&[]),
        std::future::pending(),
        process::ProcessGroup::start("test"),
        move |_child| {
            // The program runs and started its grandchild; then the
            // conversion fails.
            wait_for_file_blocking(&seam_pid)?;
            Err(std::io::Error::other("forced conversion failure"))
        },
    )
    .await;
    assert!(matches!(result, Err(process::RunError::MaybeStarted)));
    assert!(
        recorded_process_gone(&child_pid).await?,
        "the started child is reaped before the attempt returns"
    );
    let grandchild = dir.path().join("grandchild.pid");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while recorded_process_runs(&grandchild).await? {
        if tokio::time::Instant::now() >= deadline {
            return Err("the grandchild survived: no group kill".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// A program that std cannot start is `Spawn`: no program runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_program_is_a_spawn_failure() -> TestResult {
    let result = process::run(
        "test",
        tokio::process::Command::new("/nonexistent/fleet-board-182"),
        process::Input::plain(b"x"),
        Duration::from_secs(30),
    )
    .await;
    assert!(matches!(result, Err(process::RunError::Spawn)));
    Ok(())
}

/// A stdin write error (not `BrokenPipe`) is
/// `MaybeStarted`, and the child is killed and reaped before the attempt
/// returns. The seam gives the attempt the read end of a pipe as stdin, so
/// the write fails with `EBADF`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stdin_write_error_kills_and_reaps_the_child() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (path, child_pid) = recorded_child(dir.path()).await?;
    let seam_pid = child_pid.clone();
    let converted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seam_converted = Arc::clone(&converted);
    let result = process::run_with_pipes(
        "test",
        tokio::process::Command::new(&path),
        process::Input::plain(b"payload"),
        std::future::pending(),
        process::ProcessGroup::start("test"),
        move |child| {
            wait_for_file_blocking(&seam_pid)?;
            let mut pipes = process::Pipes::take(child)?;
            let (reader, _writer) = std::io::pipe()?;
            pipes.stdin = tokio::process::ChildStdin::from_std(std::process::ChildStdin::from(
                std::os::fd::OwnedFd::from(reader),
            ))?;
            seam_converted.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(pipes)
        },
    )
    .await;
    assert!(
        converted.load(std::sync::atomic::Ordering::SeqCst),
        "the pipes converted, so the write failed"
    );
    assert!(matches!(result, Err(process::RunError::MaybeStarted)));
    assert!(
        recorded_process_gone(&child_pid).await?,
        "the child is reaped before the attempt returns"
    );
    Ok(())
}

/// Runs each `fleet` command of a delivery as a real child, the script at
/// `script` with the marks file and the run number. The first run fails
/// after the spawn (a forced pipe conversion error) once the child wrote its
/// start mark. After each run returns, the runner writes its end mark.
#[derive(Debug)]
struct MaybeStartedFleet {
    script: std::path::PathBuf,
    marks: std::path::PathBuf,
    runs: std::sync::atomic::AtomicU32,
}

#[async_trait::async_trait]
impl super::channels::FleetRunner for MaybeStartedFleet {
    async fn run(
        &self,
        command: tokio::process::Command,
        input: super::process::Input<'_>,
        timeout: Duration,
    ) -> Result<super::process::ProcessOutput, super::process::RunError> {
        use std::io::Write as _;
        if command.as_std().get_args().eq(["daemon", "status"]) {
            return Ok(process::ProcessOutput {
                code: Some(0),
                stdout: Vec::new(),
                stdout_complete: true,
                stderr: Vec::new(),
                cut: false,
            });
        }
        let run = self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let mut command = tokio::process::Command::new(&self.script);
        command.arg(&self.marks).arg(run.to_string());
        let result = if run == 1 {
            let started = self.marks.with_extension("pid1");
            process::run_with_pipes(
                "test",
                command,
                input,
                tokio::time::sleep(timeout),
                process::ProcessGroup::start("test"),
                move |_child| {
                    wait_for_file_blocking(&started)?;
                    Err(std::io::Error::other("forced conversion failure"))
                },
            )
            .await
        } else {
            process::run("test", command, input, timeout).await
        };
        if let Ok(mut marks) = std::fs::OpenOptions::new().append(true).open(&self.marks) {
            let _ = writeln!(marks, "end {run} at={}", Timestamp::now().0);
        }
        result
    }
}

/// Through the worker, a delivery whose first run may have
/// started is retried, and the retry never overlaps the first run. Each run
/// appends a start mark (the child) and an end mark (after the run
/// returned) to one file, in order. The second run also reads the first
/// child's pid with `ps` at its start: it is gone (killed and reaped).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_maybe_started_attempt_is_retried_only_after_its_child_is_reaped() -> TestResult {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};
    let dir = tempfile::tempdir()?;
    let marks = dir.path().join("marks");
    tokio::fs::write(&marks, "").await?;
    let path = dir.path().join("fleet.sh");
    script(
        &path,
        r#"#!/bin/sh
marks=$1
run=$2
first=$(cat "$marks.pid1" 2>/dev/null)
state=""
if [ -n "$first" ]; then state=$(/bin/ps -o stat= -p "$first"); fi
echo "start $run first=[$state]" >> "$marks"
if [ "$run" = 1 ]; then
  echo $$ > "$marks.tmp"
  mv "$marks.tmp" "$marks.pid1"
  exec /bin/sleep 30
fi
/bin/cat > /dev/null
"#,
    )
    .await?;
    let db_path = dir.path().join("maybe-started.db");
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let digest = TokenDigest::new([71; 32]);
    let agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("maybe-started")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![registration(serde_json::json!({
                    "kind":"fleet","session":"ses_maybe","fleet_home":dir.path(),"wake":["idle"]
                }))],
            },
            digest,
        )
        .await?
        .value;
    store
        .send_message(
            &WriteCtx {
                actor: ActorRef::Agent {
                    agent: AgentRef::from(&agent),
                    token_digest: digest,
                },
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![agent.id],
                subject: None,
                body: MessageBody::parse("maybe started fixture")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    let runner = Arc::new(MaybeStartedFleet {
        script: path,
        marks: marks.clone(),
        runs: std::sync::atomic::AtomicU32::new(0),
    });
    let fleet = Arc::new(FleetChannel::with_runner(
        Arc::clone(&runner) as Arc<dyn super::channels::FleetRunner>
    ));
    let webhook = WebhookChannel {
        home: dir.path().to_path_buf(),
        allow_remote_https: false,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    for attempt in 1..=2_u32 {
        let batch = loop {
            if let Some(batch) = store
                .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
                .await?
            {
                break batch;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("attempt {attempt} was never claimed").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(batch.attempt, attempt);
        let generation = store.redaction_generation().finished;
        tokio::time::timeout(
            Duration::from_secs(60),
            deliver_batch(
                Arc::clone(&store),
                ExecChannel::default(),
                webhook.clone(),
                Arc::clone(&fleet),
                batch,
                generation,
                Disables::default().watch(agent.id, inactive_shutdown()),
                None,
            ),
        )
        .await?;
        let channel = &store
            .get_agent(&board_core::AgentLookup::Id(agent.id))
            .await?
            .delivery_channels[0];
        if attempt == 1 {
            assert_eq!(
                channel.last_error.as_ref().map(|failure| failure.reason),
                Some(DeliveryFailureReason::MaybeStarted)
            );
        } else {
            assert!(channel.last_error.is_none(), "the retry delivered");
        }
    }
    let events = store
        .inbox_after(agent.id, &board_core::Cursor::start(store.store_id()), 100)
        .await?;
    assert!(events.iter().any(|event| matches!(
        event.body,
        board_core::InboxEventBody::DeliveryMaybeStarted { attempt: 1, .. }
    )));
    let text = tokio::fs::read_to_string(&marks).await?;
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert_eq!(lines[0], "start 1 first=[]", "{text}");
    assert!(lines[1].starts_with("end 1 "), "{text}");
    // The first child is gone (not running, not a zombie) when the second
    // run starts.
    assert_eq!(lines[2], "start 2 first=[]", "{text}");
    assert!(lines[3].starts_with("end 2 "), "{text}");
    Ok(())
}

/// The pin's life is tied to its feed. When the feed's write
/// end closes (as when boardd stops or crashes), the pin exits by itself
/// instead of outliving boardd.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pin_exits_when_its_feed_closes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut group = process::ProcessGroup::start("test")?;
    let (mut child, _pid_file) = group_with_grandchild(dir.path(), &group, 3, false).await?;
    let status =
        tokio::time::timeout(Duration::from_secs(5), group.close_feed_and_wait()).await??;
    assert!(
        status.success(),
        "the pin ended at its end of file: {status}"
    );
    drop(group);
    // The group ends by itself; nothing here signals it.
    assert!(
        tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await?
            .is_ok()
    );
    Ok(())
}

/// One exec delivery whose child records its pid in `child.pid` and then
/// runs until it is killed, with a 5 s channel timeout (so a 7 s backstop,
/// long enough for a slow shell start under a parallel test load).
/// Returns the store, the agent, the claimed batch and the pid file.
async fn backstop_case(
    dir: &Path,
) -> TestResult<(
    Arc<dyn Store>,
    board_core::AgentId,
    DeliveryBatch,
    std::path::PathBuf,
)> {
    let path = dir.join("relay.sh");
    let pid_file = dir.join("child.pid");
    script(
        &path,
        "#!/bin/sh\necho $$ > \"$1.tmp\"\n/bin/mv \"$1.tmp\" \"$1\"\nexec /bin/sleep 30\n",
    )
    .await?;
    let (store, batch) = claimed_exec(dir, &path, &pid_file).await?;
    Ok((store, batch.agent.id, batch, pid_file))
}

async fn claimed_exec(
    dir: &Path,
    path: &Path,
    pid_file: &Path,
) -> TestResult<(Arc<board_store_sqlite::SqliteStore>, DeliveryBatch)> {
    claimed_channel(
        dir,
        registration(serde_json::json!({
            "kind":"exec","argv":[path,pid_file],"timeout_secs":5
        })),
    )
    .await
}

async fn claimed_channel(
    dir: &Path,
    channel: DeliveryChannelRegistration,
) -> TestResult<(Arc<board_store_sqlite::SqliteStore>, DeliveryBatch)> {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};
    let db_path = dir.join("backstop.db");
    let store = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let digest = TokenDigest::new([72; 32]);
    let agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("backstop")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![channel],
            },
            digest,
        )
        .await?
        .value;
    store
        .send_message(
            &WriteCtx {
                actor: ActorRef::Agent {
                    agent: AgentRef::from(&agent),
                    token_digest: digest,
                },
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![agent.id],
                subject: None,
                body: MessageBody::parse("backstop fixture")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    let batch = store
        .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("delivery claim")?;
    Ok((store, batch))
}

#[tokio::test]
async fn hosted_start_prepares_again_after_grant_rollback() -> TestResult {
    grant_rollback(false, false).await
}

#[tokio::test]
async fn hosted_fleet_uses_one_status_check_across_a_grant_rollback() -> TestResult {
    grant_rollback(false, true).await
}

#[tokio::test]
async fn hosted_start_stops_on_shutdown_during_grant_settlement() -> TestResult {
    grant_rollback(true, false).await
}

async fn grant_rollback(stopping: bool, fleet: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, batch) = if fleet {
        let channel = registration(serde_json::json!({"kind":"fleet","session":"ses_test"}));
        claimed_channel(dir.path(), channel).await?
    } else {
        claimed_exec(dir.path(), Path::new("/record"), Path::new("output")).await?
    };
    store.set_admin_grants_only(true);
    let (shutdown, stop) = watch::channel(false);
    let epochs = Disables::default().watch(batch.agent.id, stop);
    let recorded = Arc::new(RecordedExec::default());
    let (pause, due, resume) = SendPause::new();
    let (retry, release) = pause.hold_the_retry();
    let scripted = Arc::new(ScriptedFleet::default());
    let mut delivery = std::pin::pin!(deliver_batch(
        store.clone(),
        ExecChannel::with_runner(recorded.clone()),
        transports(dir.path()).webhook,
        Arc::new(FleetChannel::with_runner(scripted.clone())),
        batch,
        store.redaction_generation().finished,
        epochs,
        Some(Arc::new(pause)),
    ));
    let by = tokio::time::Instant::now() + Duration::from_secs(10);
    tokio::select! {
        result = tokio::time::timeout_at(by, due) => result??,
        _ = &mut delivery => return Err("expected start".into()),
    }
    let grant = board_store_sqlite::test_support::latest_watch(&store)
        .await
        .ok_or("grant watch")?;
    assert!(grant.begin_end());
    resume.send(()).map_err(|()| "start")?;
    assert!(futures::poll!(&mut delivery).is_pending());
    if stopping {
        shutdown.send_replace(true);
    }
    grant.finish_end(true, false, &[]);
    if !stopping {
        tokio::select! {
            result = tokio::time::timeout_at(by, retry) => result??,
            _ = &mut delivery => return Err("expected fresh preparation".into()),
        }
        assert_eq!(recorded.starts.load(Ordering::SeqCst), 0);
        release.send(()).map_err(|()| "retry")?;
    }
    assert!(tokio::time::timeout_at(by, delivery).await?.is_none());
    if fleet {
        assert_eq!(*scripted.commands.lock().unwrap(), ["status", "send"]);
        assert_eq!(scripted.sent.lock().unwrap().len(), 1);
        return Ok(());
    }
    assert_eq!(
        recorded.starts.load(Ordering::SeqCst),
        usize::from(!stopping)
    );
    assert_eq!(
        recorded
            .inputs
            .lock()
            .unwrap()
            .iter()
            .filter(|bytes| !bytes.is_empty())
            .count(),
        usize::from(!stopping)
    );
    Ok(())
}

#[tokio::test]
async fn hosted_webhook_uses_the_claimed_channel_after_authorization() -> TestResult {
    let (url, stop, counter) = body_counter().await?;
    let channel = registration(serde_json::json!({"kind":"webhook","url":url,"timeout_secs":3}));
    let result =
        check_resumed_handoff(channel, PauseAt::AtTheBody, Change::ReplaceDuringDisable).await;
    let _ = stop.send(());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), counter).await???,
        0
    );
    result
}

#[tokio::test]
async fn hosted_exec_uses_the_claimed_channel_after_authorization() -> TestResult {
    let channel = registration(serde_json::json!({"kind":"exec","argv":["/record"]}));
    check_resumed_handoff(
        channel.clone(),
        PauseAt::AfterTheCheck,
        Change::ReplaceDuringDisable,
    )
    .await?;
    check_resumed_handoff(channel, PauseAt::AfterTheCheck, Change::ReplaceDuringGrant).await
}

#[tokio::test]
async fn hosted_start_requires_an_active_receiver_after_settlement() -> TestResult {
    let channel = registration(serde_json::json!({"kind":"exec","argv":["/record"]}));
    check_resumed_handoff(channel, PauseAt::BeforeTheCheck, Change::Disable).await
}

#[tokio::test]
async fn hosted_fleet_uses_the_claimed_channel_after_authorization() -> TestResult {
    let channel = registration(serde_json::json!({"kind":"fleet","session":"ses_claimed"}));
    check_resumed_handoff(channel, PauseAt::AfterTheCheck, Change::ReplaceDuringGrant).await
}

enum Change {
    Disable,
    ReplaceDuringGrant,
    ReplaceDuringDisable,
}

async fn check_resumed_handoff(
    channel: DeliveryChannelRegistration,
    at: PauseAt,
    change: Change,
) -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, batch) = claimed_channel(dir.path(), channel).await?;
    store.set_admin_grants_only(true);
    let agent = batch.agent.id;
    let disables = Disables::default();
    let recorded = Arc::new(RecordedExec::default());
    let scripted = Arc::new(ScriptedFleet::default());
    let (pause, due, resume) = SendPause::at(at);
    let mut delivery = std::pin::pin!(deliver_batch(
        store.clone(),
        ExecChannel::with_runner(recorded.clone()),
        transports(dir.path()).webhook,
        Arc::new(FleetChannel::with_runner(scripted.clone())),
        batch.clone(),
        store.redaction_generation().finished,
        disables.watch(agent, inactive_shutdown()),
        Some(Arc::new(pause)),
    ));
    let by = tokio::time::Instant::now() + Duration::from_secs(10);
    tokio::select! {
        result = tokio::time::timeout_at(by, due) => result??,
        _ = &mut delivery => return Err("expected the handoff".into()),
    }
    let watch = board_store_sqlite::test_support::latest_watch(&store)
        .await
        .ok_or("grant watch")?;
    let grant = matches!(change, Change::ReplaceDuringGrant);
    let pending = (!grant).then(|| disables.begin(agent));
    if grant {
        assert!(watch.begin_end());
    }
    resume.send(()).map_err(|()| "handoff")?;
    assert!(futures::poll!(&mut delivery).is_pending());
    let admin = board_store::WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    if matches!(change, Change::Disable) {
        assert_eq!(recorded.starts.load(Ordering::SeqCst), 0);
        store.disable_agent(&admin, agent).await?;
    } else {
        store
            .update_agent(
                &admin,
                agent,
                board_core::AgentPatch {
                    delivery_channels: Some(Vec::new()),
                    ..Default::default()
                },
            )
            .await?;
    }
    assert!(!store.delivery_is_current(&batch).await?);
    if grant {
        watch.finish_end(true, false, &[]);
    }
    drop(pending);
    assert!(tokio::time::timeout_at(by, delivery).await?.is_none());
    assert!(recorded.inputs.lock().unwrap().iter().all(Vec::is_empty));
    assert!(scripted.sent.lock().unwrap().is_empty());
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Webhook,
    Exec,
    Guarded,
    WithoutSteering,
    BeforeShow,
    AfterShow,
}

#[tokio::test]
async fn hosted_deadlines_charge_transport_starts_and_writes() -> TestResult {
    Box::pin(check_transport_deadlines(false)).await
}

#[tokio::test]
async fn hosted_deadlines_charge_exec_and_fleet_commands() -> TestResult {
    Box::pin(check_transport_deadlines(true)).await
}

async fn check_transport_deadlines(command: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let (url, stop, bytes) = body_counter().await?;
    let agent = agent();
    let payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    let mut outcomes = Vec::new();
    for route in [
        Route::Webhook,
        Route::Exec,
        Route::Guarded,
        Route::WithoutSteering,
        Route::BeforeShow,
        Route::AfterShow,
    ] {
        let channel = match route {
            Route::Webhook | Route::BeforeShow if command => continue,
            Route::Webhook => {
                registration(serde_json::json!({"kind":"webhook","url":url,"timeout_secs":30}))
            }
            Route::Exec => exec_channel("test").registration,
            _ => registration(
                serde_json::json!({"kind":"fleet","session":"ses_test","wake":["idle","running"]}),
            ),
        };
        let write = if route == Route::Webhook {
            PauseAt::AtTheBody
        } else {
            PauseAt::AfterTheCheck
        };
        for at in [PauseAt::BeforeTheCheck, write] {
            if at == PauseAt::BeforeTheCheck
                && (command
                    || matches!(
                        route,
                        Route::WithoutSteering | Route::BeforeShow | Route::AfterShow
                    ))
            {
                continue;
            }
            let recorded = Arc::new(RecordedExec {
                expired: command,
                ..Default::default()
            });
            let (pause, due, resume) = SendPause::at(at);
            let mut scripted = ScriptedFleet {
                old: matches!(route, Route::BeforeShow | Route::AfterShow),
                refuse_steer: route == Route::WithoutSteering,
                expired: command,
                ..Default::default()
            };
            if route == Route::AfterShow {
                let (entered, released) = pause.slot.lock().unwrap().take().unwrap();
                *scripted.inside_show.get_mut().unwrap() = Some(entered);
                *scripted.leave_show.get_mut() = Some(released);
            }
            let scripted = Arc::new(scripted);
            let check = SendCheck {
                hosted_deadline: Some(Instant::now() + TRANSPORT_WINDOW),
                pause: Some(&pause),
                ..SendCheck::ALWAYS
            };
            let exec = ExecChannel::with_runner(recorded.clone());
            let webhook = transports(dir.path()).webhook;
            let fleet = FleetChannel::with_runner(scripted.clone());
            let job = fleet.start_job(&channel).await.unwrap();
            let mut send = std::pin::pin!(attempt_checked(
                &exec, &webhook, &job, &channel, "test", &agent, &payload, "key", None, &check,
            ));
            tokio::select! {
                result = tokio::time::timeout(DECISION_BUDGET, due) => result??,
                _ = &mut send => return Err("expected a transport check".into()),
            }
            if !command {
                advance_transport_clock().await;
            }
            let _ = resume.send(());
            let result = tokio::time::timeout(DECISION_BUDGET, send).await?;
            let expected: &[&str] = match route {
                Route::Webhook | Route::Exec => &[],
                Route::Guarded if at == PauseAt::BeforeTheCheck => &["status"],
                Route::WithoutSteering if command => &["status", "send", "send"],
                Route::Guarded | Route::WithoutSteering | Route::BeforeShow => &["status", "send"],
                Route::AfterShow if command => &["status", "send", "show", "send"],
                Route::AfterShow => &["status", "send", "show"],
            };
            assert_eq!(*scripted.commands.lock().unwrap(), expected, "{route:?}");
            assert!(recorded.inputs.lock().unwrap().iter().all(Vec::is_empty));
            assert!(scripted.sent.lock().unwrap().is_empty());
            outcomes.push((
                route,
                at,
                result.map(|attempt| attempt.failure().map(|failure| failure.reason)),
            ));
        }
    }
    let _ = stop.send(());
    assert_eq!(tokio::time::timeout(DECISION_BUDGET, bytes).await???, 0);
    assert!(
        outcomes
            .iter()
            .all(|(_, _, outcome)| matches!(outcome, Ok(Some(DeliveryFailureReason::Timeout)))),
        "{outcomes:?}"
    );
    Ok(())
}

const TRANSPORT_WINDOW: Duration = Duration::from_secs(5);

async fn advance_transport_clock() {
    tokio::time::pause();
    tokio::time::advance(TRANSPORT_WINDOW).await;
    tokio::time::resume();
}

#[tokio::test]
async fn hosted_deadlines_charge_the_claim_and_schedule_a_retry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, batch) =
        claimed_exec(dir.path(), Path::new("/record"), Path::new("output")).await?;
    store.set_admin_grants_only(true);
    let prior = Timestamp(Timestamp::now().0 - 1000);
    store
        .finish_delivery(&batch, DeliveryOutcome::Retry { next_at: prior }, prior)
        .await?;
    let batch = store
        .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("retry claim")?;
    let (pause, due, resume) = SendPause::after_the_check();
    let recorded = Arc::new(RecordedExec::default());
    let transports = transports(dir.path());
    let mut delivery = std::pin::pin!(deliver_batch(
        store.clone(),
        ExecChannel::with_runner(recorded.clone()),
        transports.webhook,
        transports.fleet,
        batch.clone(),
        store.redaction_generation().finished,
        Disables::default().watch(batch.agent.id, inactive_shutdown()),
        Some(Arc::new(pause)),
    ));
    tokio::select! {
        result = tokio::time::timeout(DECISION_BUDGET, due) => result??,
        _ = &mut delivery => return Err("expected a pipe write".into()),
    }
    advance_transport_clock().await;
    let _ = resume.send(());
    assert!(
        tokio::time::timeout(DECISION_BUDGET, delivery)
            .await?
            .is_none()
    );
    assert_eq!(recorded.starts.load(Ordering::SeqCst), 1);
    assert!(recorded.inputs.lock().unwrap().iter().all(Vec::is_empty));
    let channel = latest_delivery_channel(store.as_ref(), batch.agent.id, &batch.channel.id)
        .await
        .ok_or("channel")?;
    assert_eq!(
        channel.last_error.map(|error| error.reason),
        Some(DeliveryFailureReason::Timeout)
    );
    let database = dir.path().join("backstop.db");
    let charged = tokio::task::spawn_blocking(move || {
        rusqlite::Connection::open(database)?.query_row(
            "SELECT waits=0 AND failing_ms>=1000 AND next_at BETWEEN interval_at AND interval_at+2000 FROM deliveries WHERE state='retrying'",
            [], |row| row.get::<_, bool>(0),
        )
    }).await??;
    assert!(charged);
    Ok(())
}

#[derive(Clone, Copy)]
enum ProbeStop {
    Shutdown,
    Disable,
    Transport,
    Command,
    Down,
    StatusTimeout,
}

#[tokio::test]
async fn hosted_fleet_probes_distinguish_a_status_wait_from_a_timeout() -> TestResult {
    for recovery in [false, true] {
        Box::pin(check_probe_stop(recovery, ProbeStop::Down)).await?;
        Box::pin(check_probe_stop(recovery, ProbeStop::StatusTimeout)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn hosted_deadlines_record_manual_transport_timeouts() -> TestResult {
    Box::pin(check_probe_stop(false, ProbeStop::Transport)).await
}

#[tokio::test]
async fn hosted_deadlines_record_manual_command_timeouts() -> TestResult {
    Box::pin(check_probe_stop(false, ProbeStop::Command)).await
}

#[tokio::test]
async fn hosted_deadlines_record_recovery_transport_timeouts() -> TestResult {
    Box::pin(check_probe_stop(true, ProbeStop::Transport)).await
}

#[tokio::test]
async fn hosted_deadlines_record_recovery_command_timeouts() -> TestResult {
    Box::pin(check_probe_stop(true, ProbeStop::Command)).await
}

#[tokio::test]
async fn hosted_shutdown_preserves_the_manual_probe_diagnosis() -> TestResult {
    Box::pin(check_probe_stop(false, ProbeStop::Shutdown)).await
}

#[tokio::test]
async fn hosted_shutdown_preserves_the_recovery_probe_diagnosis() -> TestResult {
    Box::pin(check_probe_stop(true, ProbeStop::Shutdown)).await
}

#[tokio::test]
async fn hosted_disable_preserves_the_manual_probe_diagnosis() -> TestResult {
    Box::pin(check_probe_stop(false, ProbeStop::Disable)).await
}

#[tokio::test]
async fn hosted_disable_preserves_the_recovery_probe_diagnosis() -> TestResult {
    Box::pin(check_probe_stop(true, ProbeStop::Disable)).await
}

/// A channel update that stops a local manual or recovery probe at its handoff
/// records no failure and keeps the channel's existing `last_error`.
#[tokio::test]
async fn a_channel_change_stops_a_local_probe_without_recording_a_failure() -> TestResult {
    for recovery in [false, true] {
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let spec = serde_json::json!({"kind": "webhook", "url": url, "timeout_secs": 5});
        let (store, batch) = claimed_channel(dir.path(), registration(spec.clone())).await?;
        let prior = channels::failure(DeliveryFailureReason::UnauthorizedCaller);
        store
            .finish_delivery_with_failure(
                &batch,
                DeliveryOutcome::Dead,
                Some(prior.clone()),
                Timestamp::now(),
            )
            .await?;
        let agent = batch.agent;
        let channel = latest_delivery_channel(store.as_ref(), agent.id, &batch.channel.id)
            .await
            .ok_or("channel")?;
        assert_eq!(channel.state, board_core::DeliveryChannelState::Degraded);
        let daemon_store: Arc<dyn Store> = store.clone();
        let daemon = crate::Board::new(
            daemon_store,
            crate::DaemonMeta {
                version: "test".to_owned(),
                build: "delivery-test".to_owned(),
                pid: std::process::id(),
                started_at: Timestamp(1),
                http_url: None,
                fleet_bin: None,
            },
        );
        let epochs = daemon.disables.watch(agent.id, inactive_shutdown());
        let (pause, due, resume) = SendPause::new();
        let seams = process::Seams {
            probe_pause: Some(Arc::new(pause)),
            ..Default::default()
        };
        let transports = transports(dir.path());
        let (mut probe, answer) = manual_probe(channel.clone());
        probe.agent = agent.clone();
        let mut run = std::pin::pin!(process::SEAMS.scope(seams, async {
            if recovery {
                let probe = ChannelProbe {
                    agent: agent.clone(),
                    channel,
                    session: String::new(),
                };
                deliver_channel_probe(
                    store.clone(),
                    transports.webhook,
                    transports.fleet,
                    probe,
                    epochs,
                )
                .await
            } else {
                deliver_probe(
                    store.clone(),
                    transports.webhook,
                    transports.fleet,
                    probe,
                    epochs,
                )
                .await
            }
        }));
        tokio::select! {
            result = tokio::time::timeout(DECISION_BUDGET, due) => result??,
            _ = &mut run => return Err("expected a probe start".into()),
        }
        let update: board_protocol::Request = serde_json::from_value(serde_json::json!({
            "method": "update_agent",
            "params": {
                "agent": agent.name.as_str(),
                "delivery_channels": [spec],
            }
        }))?;
        daemon
            .dispatch(update, &board_core::ActorRef::LocalAdmin)
            .await?;
        let _ = resume.send(());
        assert!(tokio::time::timeout(DECISION_BUDGET, run).await?.is_none());
        assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
        let after = latest_delivery_channel(store.as_ref(), agent.id, &batch.channel.id)
            .await
            .ok_or("channel")?;
        assert_eq!(after.state, board_core::DeliveryChannelState::Degraded);
        assert_eq!(after.last_error, Some(prior));
        if !recovery {
            let reply = tokio::time::timeout(DECISION_BUDGET, answer).await???;
            assert_eq!(reply.outcome, TestDeliveryOutcome::Retrying);
            assert!(reply.failure.is_none());
        }
    }
    Ok(())
}

fn test_board(store: Arc<board_store_sqlite::SqliteStore>) -> crate::Board {
    let meta = crate::DaemonMeta {
        version: "test".to_owned(),
        build: "delivery-test".to_owned(),
        pid: std::process::id(),
        started_at: Timestamp(1),
        http_url: None,
        fleet_bin: None,
    };
    crate::Board::new(store as Arc<dyn Store>, meta)
}

#[tokio::test]
async fn readonly_auth_skips_activity_and_delivery_nudges() -> TestResult {
    let (dir, now) = (tempfile::tempdir()?, Timestamp::now());
    let spec = serde_json::json!({"kind": "exec", "argv": ["/bin/true"]});
    let (store, batch) = claimed_channel(dir.path(), registration(spec)).await?;
    let fail = Some(channels::failure(DeliveryFailureReason::UnauthorizedCaller));
    let done = store.finish_delivery_with_failure(&batch, DeliveryOutcome::Dead, fail, now);
    done.await?;
    let (board, id) = (test_board(store), batch.agent.id);
    let (tx, mut rx) = mpsc::channel(4);
    board.delivery_nudges.set(tx).unwrap();
    let admin = board_core::ActorRef::LocalAdmin;
    let req = serde_json::json!({"method": "rotate_agent_token", "params": {"agent": id}});
    let out = board.dispatch(serde_json::from_value(req)?, &admin).await?;
    let tok = out["token"].as_str().ok_or("token")?;
    let seen = || board.presence_for(id, Timestamp::now());
    let ro = board.authenticate_mode(tok, false).await?;
    assert!(ro.agent.last_seen_at.is_none() && seen().is_none() && rx.try_recv().is_err());
    let rw = board.authenticate(tok).await?;
    assert!(rw.agent.last_seen_at.is_some() && rx.try_recv().ok() == Some(id));
    assert_eq!(seen().unwrap().state, board_core::PresenceState::Active);
    Ok(())
}

async fn paused_exec_update(
    dir: &Path,
    initial: DeliveryChannelRegistration,
    params: &serde_json::Value,
) -> TestResult<(Arc<dyn Store>, AgentId, Arc<RecordedExec>)> {
    let (store, batch) = claimed_channel(dir, initial).await?;
    let id = batch.agent.id;
    let daemon = test_board(store.clone());
    let (pause, due, resume) = SendPause::after_the_check();
    let recorded = Arc::new(RecordedExec::default());
    let t = transports(dir);
    let worker = tokio::spawn(deliver_batch(
        store.clone(),
        ExecChannel::with_runner(recorded.clone()),
        t.webhook,
        t.fleet,
        batch,
        store.redaction_generation().finished,
        daemon.disables.watch(id, inactive_shutdown()),
        Some(Arc::new(pause)),
    ));
    tokio::time::timeout(DECISION_BUDGET, due).await??;
    let body = serde_json::json!({"method": "update_agent", "params": params});
    let admin = board_core::ActorRef::LocalAdmin;
    daemon
        .dispatch(serde_json::from_value(body)?, &admin)
        .await?;
    let _ = resume.send(());
    let done = tokio::time::timeout(DECISION_BUDGET, worker).await??;
    assert!(done.is_none());
    Ok((store, id, recorded))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_channel_update_holds_the_delivery_stop_until_store_return() -> TestResult {
    use board_core::{ActorRef, AgentLookup};
    let dir = tempfile::tempdir()?;
    let exec = registration(serde_json::json!({"kind": "exec", "argv": ["/nonexistent/a"]}));
    let (store, batch) = claimed_channel(dir.path(), exec).await?;
    let id = batch.agent.id;
    let daemon = test_board(store.clone());
    let mut epochs = daemon.disables.watch(id, inactive_shutdown());
    assert_eq!(epochs.settled().await, Some(0));
    let (release, reached) = board_store_sqlite::test_support::hold_next_batch(&store);
    let wait = tokio::task::spawn_blocking(move || reached.recv_timeout(DECISION_BUDGET));
    let body = serde_json::json!({"method": "update_agent", "params": {"agent": "backstop", "delivery_channels": []}});
    let req = serde_json::from_value(body)?;
    let caller = tokio::spawn(async move { daemon.dispatch(req, &ActorRef::LocalAdmin).await });
    wait.await??;
    caller.abort();
    let _ = caller.await;
    let mut settled = Box::pin(epochs.settled());
    let held = futures::poll!(settled.as_mut()).is_pending();
    let _ = release.send(());
    assert!(held, "stop stays pending until the store write returns");
    let epoch = tokio::time::timeout(DECISION_BUDGET, settled).await?;
    assert_eq!(epoch, Some(1));
    let after = store.get_agent(&AgentLookup::Id(id)).await?;
    assert_eq!(
        after.delivery_channels,
        [] as [board_core::DeliveryChannel; 0]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_update_without_channels_takes_no_delivery_stop() -> TestResult {
    let dir = tempfile::tempdir()?;
    let exec = registration(serde_json::json!({"kind": "exec", "argv": ["/nonexistent/b"]}));
    let params = serde_json::json!({"agent": "backstop", "display_name": "renamed"});
    let (_, _, recorded) = paused_exec_update(dir.path(), exec, &params).await?;
    assert_eq!(recorded.starts.load(Ordering::SeqCst), 1);
    let inputs = recorded.inputs.lock().map_err(|_| "poisoned")?;
    assert_eq!(inputs.len(), 1);
    assert!(!inputs[0].is_empty(), "claimed batch arrives");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_channel_has_no_failure_or_failing_time_after_a_channel_change() -> TestResult {
    let dir = tempfile::tempdir()?;
    let keep = serde_json::json!({"kind": "exec", "argv": ["/nonexistent/keep"]});
    let add = serde_json::json!({"kind": "exec", "argv": ["/nonexistent/add"]});
    let keep_reg = registration(keep.clone());
    let params = serde_json::json!({"agent": "backstop", "delivery_channels": [keep, add]});
    let (store, id, recorded) = paused_exec_update(dir.path(), keep_reg.clone(), &params).await?;
    let after = store.get_agent(&board_core::AgentLookup::Id(id)).await?;
    let kept = after
        .delivery_channels
        .into_iter()
        .find(|c| c.registration == keep_reg)
        .ok_or("kept")?;
    assert_eq!(kept.state, board_core::DeliveryChannelState::Ok);
    assert!(kept.last_error.is_none());
    let db = dir.path().join("backstop.db");
    let sql = "SELECT COALESCE(MAX(failing_ms), 0) FROM deliveries";
    let max_failing: i64 = tokio::task::spawn_blocking(move || {
        rusqlite::Connection::open(db)?.query_row(sql, [], |r| r.get(0))
    })
    .await??;
    assert_eq!(max_failing, 0);
    let inputs = recorded.inputs.lock().map_err(|_| "poisoned")?;
    assert!(inputs.iter().all(Vec::is_empty));
    Ok(())
}

#[tokio::test]
async fn hosted_credential_expiry_cancels_probe_output() -> TestResult {
    let dir = tempfile::tempdir()?;
    let transports = transports(dir.path());
    let agent = agent();
    let payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    let check = SendCheck {
        hosted_deadline: Some(Instant::now() + TRANSPORT_WINDOW),
        expires_at: Some(Timestamp::now()),
        ..SendCheck::ALWAYS
    };
    let channel = exec_channel("test");
    let job = transports
        .fleet
        .start_job(&channel.registration)
        .await
        .unwrap();
    let result = attempt(
        &transports.webhook,
        &job,
        &channel.registration,
        "test",
        &agent,
        &payload,
        "key",
        &check,
    )
    .await
    .unwrap();
    assert_eq!(result, Attempt::Wait);
    Ok(())
}

async fn check_probe_stop(recovery: bool, stop: ProbeStop) -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/", listener.local_addr()?);
    let status = matches!(stop, ProbeStop::Down | ProbeStop::StatusTimeout);
    let channel = if status || matches!(stop, ProbeStop::Command) {
        registration(serde_json::json!({"kind":"fleet","session":"ses_test"}))
    } else {
        registration(serde_json::json!({"kind":"webhook","url":url,"timeout_secs":5}))
    };
    let (store, batch) = claimed_channel(dir.path(), channel).await?;
    store.set_admin_grants_only(true);
    let prior = channels::failure(DeliveryFailureReason::UnauthorizedCaller);
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Dead,
            Some(prior.clone()),
            Timestamp::now(),
        )
        .await?;
    let agent = batch.agent;
    let channel = latest_delivery_channel(store.as_ref(), agent.id, &batch.channel.id)
        .await
        .ok_or("channel")?;
    assert_eq!(channel.state, board_core::DeliveryChannelState::Degraded);
    let (shutdown, stopping) = watch::channel(false);
    let disables = Disables::default();
    let epochs = disables.watch(agent.id, stopping);
    let (pause, due, resume) = SendPause::new();
    let seams = process::Seams {
        probe_pause: Some(Arc::new(pause)),
        ..Default::default()
    };
    let scripted = Arc::new(ScriptedFleet {
        expired: true,
        ..Default::default()
    });
    let runner: Arc<dyn channels::FleetRunner> = match stop {
        ProbeStop::Down => Arc::new(FleetStatus(Ok(3))),
        ProbeStop::StatusTimeout => Arc::new(FleetStatus(Err(process::RunError::Timeout))),
        _ => scripted.clone(),
    };
    let fleet = Arc::new(FleetChannel::with_runner(runner));
    let webhook = transports(dir.path()).webhook;
    let (mut probe, answer) = manual_probe(channel.clone());
    probe.agent = agent.clone();
    let mut run = std::pin::pin!(process::SEAMS.scope(seams, async {
        if recovery {
            let probe = ChannelProbe {
                agent: agent.clone(),
                channel,
                session: String::new(),
            };
            deliver_channel_probe(store.clone(), webhook, fleet, probe, epochs).await
        } else {
            deliver_probe(store.clone(), webhook, fleet, probe, epochs).await
        }
    }));
    if !status {
        tokio::select! {
            result = tokio::time::timeout(DECISION_BUDGET, due) => result??,
            _ = &mut run => return Err("expected a probe start".into()),
        }
    }
    match stop {
        ProbeStop::Shutdown => shutdown.send(true)?,
        ProbeStop::Disable => drop(disables.begin(agent.id)),
        ProbeStop::Transport => advance_transport_clock().await,
        ProbeStop::Command | ProbeStop::Down | ProbeStop::StatusTimeout => {}
    }
    let _ = resume.send(());
    assert!(tokio::time::timeout(DECISION_BUDGET, run).await?.is_none());
    assert!(futures::poll!(Box::pin(listener.accept())).is_pending());
    assert!(scripted.sent.lock().unwrap().is_empty());
    let after = latest_delivery_channel(store.as_ref(), agent.id, &batch.channel.id)
        .await
        .ok_or("channel")?;
    assert_eq!(after.state, board_core::DeliveryChannelState::Degraded);
    let expected = if matches!(
        stop,
        ProbeStop::Shutdown | ProbeStop::Disable | ProbeStop::Down
    ) {
        assert_eq!(after.last_error, Some(prior));
        None
    } else {
        assert_eq!(
            after.last_error.map(|error| error.reason),
            Some(DeliveryFailureReason::Timeout)
        );
        Some(DeliveryFailureReason::Timeout)
    };
    if !recovery {
        let reply = tokio::time::timeout(DECISION_BUDGET, answer).await???;
        assert_eq!(reply.outcome, TestDeliveryOutcome::Retrying);
        assert_eq!(reply.failure.map(|error| error.reason), expected);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn hosted_handoff_requires_time_for_each_pipe_write() -> TestResult {
    let duration = Duration::from_secs(1);
    let check = SendCheck {
        hosted_deadline: Some(Instant::now() + duration),
        ..SendCheck::ALWAYS
    };
    let (mut pipe, mut reader) = tokio::io::duplex(1);
    let input = process::Input::checked(b"ab", &check);
    let mut write = std::pin::pin!(process::write_checked(&mut pipe, input));
    assert!(futures::poll!(&mut write).is_pending());
    tokio::time::advance(duration).await;
    assert_eq!(reader.read_u8().await?, b'a');
    assert_eq!(
        tokio::time::timeout(duration, write).await??,
        process::Feed::Cut
    );
    Ok(())
}

#[tokio::test]
async fn hosted_handoff_includes_the_frozen_reload_in_preparation() -> TestResult {
    decision_retry(PauseAt::Reload, true).await
}

#[tokio::test]
async fn hosted_preparation_timeout_records_one_wait() -> TestResult {
    for at in [
        PauseAt::BeforeEpoch,
        PauseAt::Redaction,
        PauseAt::Scope,
        PauseAt::AfterTheCheck,
    ] {
        decision_retry(at, true).await?;
    }
    Ok(())
}

#[tokio::test]
async fn local_preparation_waits_for_receiver_settlement() -> TestResult {
    decision_retry(PauseAt::BeforeEpoch, false).await
}

async fn decision_retry(at: PauseAt, hosted: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, batch) =
        claimed_exec(dir.path(), Path::new("/record"), Path::new("output")).await?;
    store.set_admin_grants_only(hosted);
    let agent = batch.agent.id;
    let disables = Disables::default();
    let recorded = Arc::new(RecordedExec::default());
    let (pause, due, resume) = SendPause::at(at);
    let deliver = |batch, pause| {
        let transports = transports(dir.path());
        Box::pin(deliver_batch(
            store.clone(),
            ExecChannel::with_runner(recorded.clone()),
            transports.webhook,
            transports.fleet,
            batch,
            store.redaction_generation().finished,
            disables.watch(agent, inactive_shutdown()),
            pause,
        ))
    };
    let mut delivery = deliver(batch.clone(), Some(Arc::new(pause)));
    if matches!(at, PauseAt::Redaction | PauseAt::Reload) {
        board_store_sqlite::test_support::advance_redaction_generation(&store);
    }
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(10), due) => result??,
        _ = &mut delivery => return Err("expected a decision".into()),
    }
    let pending =
        matches!(at, PauseAt::BeforeEpoch | PauseAt::AfterTheCheck).then(|| disables.begin(agent));
    tokio::time::pause();
    if pending.is_some() {
        let _ = resume.send(());
        assert!(futures::poll!(&mut delivery).is_pending());
        tokio::time::advance(DECISION_BUDGET).await;
    } else {
        tokio::time::advance(DECISION_BUDGET).await;
        if at == PauseAt::Reload {
            let _ = resume.send(());
        }
    }
    if !hosted {
        assert!(
            futures::poll!(&mut delivery).is_pending(),
            "local settlement has no hosted deadline"
        );
        drop(pending);
        tokio::time::resume();
        assert!(
            tokio::time::timeout(Duration::from_secs(10), delivery)
                .await?
                .is_none()
        );
        assert_eq!(recorded.inputs.lock().unwrap().len(), 1);
        return Ok(());
    }
    drop(pending);
    tokio::time::resume();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), delivery)
            .await?
            .is_none()
    );
    assert!(
        !store.delivery_is_current(&batch).await?,
        "the wait releases the claim at {at:?}"
    );
    assert!(
        recorded.inputs.lock().unwrap().iter().all(Vec::is_empty),
        "the deadline precedes all data at {at:?}"
    );
    if at != PauseAt::AfterTheCheck {
        assert_eq!(recorded.starts.load(Ordering::SeqCst), 0);
    }
    let database = dir.path().join("backstop.db");
    let waits = tokio::task::spawn_blocking(move || {
        rusqlite::Connection::open(database)?.query_row(
            "SELECT waits FROM deliveries WHERE state='retrying'",
            [],
            |row| row.get::<_, u32>(0),
        )
    })
    .await??;
    assert_eq!(waits, 1, "the claim records one wait at {at:?}");
    let due = Timestamp(Timestamp::now().0 + WAIT_BACKOFF_CAP_MS);
    let excluded = board_store::ChannelExclusion::new();
    let retry = store
        .claim_delivery(due, &excluded)
        .await?
        .ok_or("waiting batch")?;
    assert_eq!(retry.key, batch.key);
    assert_eq!(retry.payload.message_ids, batch.payload.message_ids);
    assert_eq!(retry.failing_ms, 0);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), deliver(retry, None))
            .await?
            .is_none()
    );
    assert_eq!(
        recorded
            .inputs
            .lock()
            .unwrap()
            .iter()
            .filter(|bytes| !bytes.is_empty())
            .count(),
        1
    );
    assert!(store.claim_delivery(due, &excluded).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn shutdown_frees_a_delivery_slot_with_a_pending_disable() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, batch, pid_file) = backstop_case(dir.path()).await?;
    let channel = batch.channel.id.clone();
    let generation = store.redaction_generation().finished;
    let (shutdown, stop) = watch::channel(false);
    let disables = Disables::default();
    let disable = disables.begin(agent);
    let epochs = disables.watch(agent, stop);
    let transports = transports(dir.path());
    let mut jobs = Jobs::new();
    let mut reservations = Reservations::new(Arc::default());
    let (entered, waiting) = oneshot::channel();
    reservations.start(&mut jobs, channel.clone(), async move {
        let mut entered = Some(entered);
        let mut delivery = std::pin::pin!(deliver_batch(
            store,
            ExecChannel::default(),
            transports.webhook,
            transports.fleet,
            batch,
            generation,
            epochs,
            None,
        ));
        std::future::poll_fn(|cx| {
            let result = std::future::Future::poll(delivery.as_mut(), cx);
            if result.is_pending()
                && let Some(entered) = entered.take()
            {
                let _ = entered.send(());
            }
            result
        })
        .await
    });
    assert!(reservations.busy(&channel));
    tokio::time::timeout(Duration::from_secs(3), waiting).await??;
    shutdown.send_replace(true);
    let ended = tokio::time::timeout(Duration::from_secs(3), jobs.join_next_with_id())
        .await
        .map_err(|_| "the delivery slot clears while the disable is pending")?
        .ok_or("the delivery has a job")?;
    reservations.job_ended(ended);
    assert!(
        !reservations.busy(&channel),
        "shutdown releases the channel reservation"
    );
    assert!(
        !pid_file.exists(),
        "shutdown leaves the transport unstarted"
    );
    drop(disable);
    Ok(())
}

/// Runs `batch` through the worker's step with `seams`, as a task.
fn deliver_with_seams(
    store: &Arc<dyn Store>,
    dir: &Path,
    batch: DeliveryBatch,
    seams: process::Seams,
) -> tokio::task::JoinHandle<Option<process::Overdue>> {
    let generation = store.redaction_generation().finished;
    let epochs = Disables::default().watch(batch.agent.id, inactive_shutdown());
    tokio::spawn(process::SEAMS.scope(
        seams,
        deliver_batch(
            Arc::clone(store),
            ExecChannel::default(),
            WebhookChannel {
                home: dir.to_path_buf(),
                allow_remote_https: false,
            },
            Arc::new(FleetChannel::default()),
            batch,
            generation,
            epochs,
            None,
        ),
    ))
}

/// The channel's last failure reason.
async fn last_reason(
    store: &Arc<dyn Store>,
    agent: board_core::AgentId,
) -> TestResult<Option<DeliveryFailureReason>> {
    Ok(store
        .get_agent(&board_core::AgentLookup::Id(agent))
        .await?
        .delivery_channels[0]
        .last_error
        .as_ref()
        .map(|failure| failure.reason))
}

/// A claim far in the future: anything retrying is due by then.
fn far_claim_time() -> Timestamp {
    Timestamp(Timestamp::now().0.saturating_add(3_600_000))
}

/// The worker's backstop cuts the attempt
/// while `Attempt::stop` still waits to reap the child. The dropped child's
/// reap joins the attempt's scope, and the worker records nothing until
/// that reap ends: the batch stays in flight and its retry is not claimable
/// while the killed child is unreaped. After the reap the outcome is
/// `maybe_started` (the child was spawned), not `timeout`, and the retry is
/// claimable. The test signals nothing; the code under test kills only its
/// own unreaped child, through its own handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backstop_during_the_stop_records_maybe_started_only_after_the_reap() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, batch, pid_file) = backstop_case(dir.path()).await?;
    let (release, hold) = tokio::sync::watch::channel(false);
    let held = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let task = deliver_with_seams(
        &store,
        dir.path(),
        batch,
        process::Seams {
            stop_delay: Duration::from_secs(30),
            reap_hold: Some(hold),
            held: Arc::clone(&held),
            bound: Some(Duration::from_secs(30)),
            ..process::Seams::default()
        },
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while held.load(std::sync::atomic::Ordering::SeqCst) == 0 && !task.is_finished() {
        if tokio::time::Instant::now() >= deadline {
            return Err("the backstop never cut the stop".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The reap is held: the killed child is a zombie, and nothing is
    // recorded or claimable.
    assert_eq!(
        last_reason(&store, agent).await?,
        None,
        "an outcome was recorded before the child was reaped"
    );
    assert!(
        store
            .claim_delivery(far_claim_time(), &board_store::ChannelExclusion::new())
            .await?
            .is_none(),
        "the retry is claimable before the child is reaped"
    );
    assert!(!task.is_finished(), "the worker waits for the reap");
    assert!(
        !recorded_process_runs(&pid_file).await? && !recorded_process_gone(&pid_file).await?,
        "the killed child is not reaped while its reap is held"
    );
    release.send(true)?;
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    assert!(
        recorded_process_gone(&pid_file).await?,
        "the child is reaped before the outcome"
    );
    assert_eq!(
        last_reason(&store, agent).await?,
        Some(DeliveryFailureReason::MaybeStarted)
    );
    let retry = store
        .claim_delivery(far_claim_time(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("the retry is claimable after the reap")?;
    assert_eq!(retry.attempt, 2);
    Ok(())
}

/// The seams of an attempt whose stop and reap are held, with a barrier
/// bound of 300 ms: the reap passes the bound. Returns the seams, the
/// sender that lets the reap go, and the count of held reaps.
fn overdue_reap_seams() -> (
    process::Seams,
    tokio::sync::watch::Sender<bool>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let (release, hold) = tokio::sync::watch::channel(false);
    let held = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seams = process::Seams {
        stop_delay: Duration::from_secs(30),
        reap_hold: Some(hold),
        held: Arc::clone(&held),
        bound: Some(Duration::from_millis(300)),
        ..process::Seams::default()
    };
    (seams, release, held)
}

/// After a job whose reap passed the bound returned its overdue reaps:
/// they do not end while the child is unreaped, so the scheduler keeps the
/// channel `Held`; once the test lets the reap go, they end, confirmed, and
/// the child was reaped by its own handle first.
async fn held_until_the_reap(
    overdue: Option<process::Overdue>,
    release: &tokio::sync::watch::Sender<bool>,
    pid_file: &Path,
) -> TestResult {
    let wait = tokio::spawn(overdue.ok_or("the job returned no overdue reap")?.wait());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !wait.is_finished(),
        "the reaps ended while the child is unreaped"
    );
    release.send(true)?;
    let unresolved = tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .map_err(|_| "the reaps did not end after the release")??;
    assert_eq!(unresolved, 0, "the reaps are confirmed");
    assert!(
        recorded_process_gone(pid_file).await?,
        "the child is reaped before the channel is free"
    );
    Ok(())
}

/// A reap that does not end within the barrier's bound makes the worker
/// record nothing: no retry, no failure, and the batch stays in flight (the
/// store's reclaim decides its outcome). The job hands the reaps to the
/// scheduler, which keeps the channel `Held` until they end.
/// The test then lets the reap go, and the child is reaped by its own handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reap_past_the_bound_records_nothing_and_leaves_the_batch_in_flight() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, batch, pid_file) = backstop_case(dir.path()).await?;
    let key = batch.key.clone();
    let channel = batch.channel.id.clone();
    let (seams, release, held) = overdue_reap_seams();
    let task = deliver_with_seams(&store, dir.path(), batch, seams);
    let overdue = tokio::time::timeout(Duration::from_secs(30), task).await??;
    assert_eq!(held.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(last_reason(&store, agent).await?, None, "nothing recorded");
    assert!(
        store
            .claim_delivery(far_claim_time(), &board_store::ChannelExclusion::new())
            .await?
            .is_none(),
        "no retry is recorded"
    );
    assert!(
        store.delivery_batch(&channel, &key).await?.is_some(),
        "the batch stays in flight"
    );
    held_until_the_reap(overdue, &release, &pid_file).await
}

/// A `test_delivery` probe whose reap
/// passes the bound records nothing (no failure on the channel), and its
/// caller sees `retrying` with no failure: no delivery and no stop-and-reap
/// is claimed. The channel stays `Held` until the reap ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_past_the_reap_bound_records_nothing_and_holds_the_channel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let (store, agent, _batch, pid_file) = backstop_case(dir.path()).await?;
    let stored = store.get_agent(&board_core::AgentLookup::Id(agent)).await?;
    let (reply, answer) = oneshot::channel();
    let probe = Probe {
        requester: board_core::ActorRef::LocalAdmin,
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
        agent: AgentRef::from(&stored),
        channel: stored.delivery_channels[0].clone(),
        session: String::new(),
        fleet_bin: None,
        reply,
    };
    let (seams, release, held) = overdue_reap_seams();
    let epochs = Disables::default().watch(agent, inactive_shutdown());
    let task = tokio::spawn(process::SEAMS.scope(
        seams,
        deliver_probe(
            Arc::clone(&store),
            WebhookChannel {
                home: dir.path().to_path_buf(),
                allow_remote_https: false,
            },
            Arc::new(FleetChannel::default()),
            probe,
            epochs,
        ),
    ));
    let overdue = tokio::time::timeout(Duration::from_secs(30), task).await??;
    let result = answer.await??;
    assert_eq!(held.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(result.failure, None, "the probe claims no failure");
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert_eq!(last_reason(&store, agent).await?, None, "nothing recorded");
    held_until_the_reap(overdue, &release, &pid_file).await
}

/// A run cut by a timeout around it (as
/// the worker's backstop does) drops its child inside the reap scope: the
/// scope notes the spawn and holds the reap that the drop started, and the
/// barrier then sees the child reaped (its pid is gone, not a zombie).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_run_drops_its_child_inside_the_reap_scope() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("child.sh");
    let pid_file = dir.path().join("child.pid");
    script(
        &path,
        &format!(
            "#!/bin/sh\necho $$ > '{pid}.tmp'\nmv '{pid}.tmp' '{pid}'\nexec /bin/sleep 30\n",
            pid = pid_file.display()
        ),
    )
    .await?;
    let scope = Arc::new(process::ReapScope::default());
    let seam_pid = pid_file.clone();
    let cut = process::REAP_SCOPE
        .scope(Arc::clone(&scope), async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                let run = process::run_until(
                    "test",
                    tokio::process::Command::new(&path),
                    process::Input::plain(&[]),
                    std::future::pending(),
                );
                tokio::pin!(run);
                // Cut the run once the child has recorded its pid.
                tokio::select! {
                    _ = &mut run => Err("the run ended by itself"),
                    result = wait_for_file(&seam_pid) => result.map_err(|_| "no pid"),
                }
            })
            .await
        })
        .await;
    assert!(matches!(cut, Ok(Ok(()))), "{cut:?}");
    assert!(scope.spawned(), "the scope noted the spawn");
    assert_eq!(
        scope.reaps(),
        1,
        "the dropped child's reap joined the scope"
    );
    assert!(
        scope.settle().await.is_ok(),
        "the reap ended within the bound"
    );
    assert!(
        recorded_process_gone(&pid_file).await?,
        "the child is reaped once the barrier passes"
    );
    Ok(())
}

/// An exec channel snapshot with the id `id` (no store).
fn exec_channel(id: &str) -> board_core::DeliveryChannel {
    board_core::DeliveryChannel {
        id: id.to_owned(),
        registration: registration(serde_json::json!({
            "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":5
        })),
        state: board_core::DeliveryChannelState::Ok,
        next_probe_at: None,
        pending_session: None,
        repoint_refused: None,
        last_error: None,
        last_delivery: None,
    }
}

/// A `test_delivery` probe of `channel` with a full deadline, and its answer.
fn manual_probe(
    channel: board_core::DeliveryChannel,
) -> (
    Probe,
    oneshot::Receiver<Result<TestDeliveryResult, ApiError>>,
) {
    let (reply, answer) = oneshot::channel();
    (
        Probe {
            requester: board_core::ActorRef::LocalAdmin,
            deadline: tokio::time::Instant::now() + PROBE_DEADLINE,
            agent: agent(),
            channel,
            session: String::new(),
            fleet_bin: None,
            reply,
        },
        answer,
    )
}

/// A job that never ends (it stands for a job in its slot).
async fn running_job() -> Option<process::Overdue> {
    std::future::pending().await
}

/// The result of a job whose reaps passed the bound: they end when
/// `release` reads `true`.
fn held_job(mut release: tokio::sync::watch::Receiver<bool>) -> process::Overdue {
    process::Overdue::of(vec![tokio::spawn(async move {
        let _ = release.wait_for(|go| *go).await;
    })])
}

/// A store for the scheduler's unit tests (no channel needs to exist in it).
async fn empty_store(dir: &Path) -> TestResult<Arc<dyn Store>> {
    let path = dir.join("scheduler.db");
    Ok(Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path)).await??,
    ))
}

fn transports(dir: &Path) -> Transports {
    Transports {
        webhook: WebhookChannel {
            home: dir.to_path_buf(),
            allow_remote_https: false,
        },
        fleet: Arc::new(FleetChannel::default()),
    }
}

/// A recoverable wait error is read again: the reap returns only once the
/// child's own pid is reaped. The child exits by itself; nothing is
/// signalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recoverable_reap_error_is_read_again() -> TestResult {
    process::install_child_handler()?;
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 3"])
        .spawn()?;
    let mut slot = Some(child);
    let status =
        tokio::time::timeout(Duration::from_secs(10), process::reap(&mut slot, 1)).await??;
    assert_eq!(status.code(), Some(3), "the child's own status");
    assert!(slot.is_none(), "the reaped child is forgotten");
    Ok(())
}

/// A reap task that panicked confirms nothing, and a job that panicked
/// leaves its state unknown: both keep the channel `Held` (fail closed). A
/// reap that ends frees its channel.
#[tokio::test]
async fn a_failed_reap_or_job_keeps_the_channel_held() -> TestResult {
    async fn panics() -> Option<process::Overdue> {
        tokio::task::yield_now().await;
        panic!("a job panic (test)")
    }
    let mut reservations = Reservations::new(Arc::default());
    let mut jobs = Jobs::new();
    reservations.start(&mut jobs, "panicked-reap".to_owned(), async {
        Some(process::Overdue::of(vec![tokio::spawn(async {
            panic!("a reap panic (test)")
        })]))
    });
    reservations.start(&mut jobs, "reaped".to_owned(), async {
        Some(process::Overdue::of(vec![tokio::spawn(async {})]))
    });
    reservations.start(&mut jobs, "panicked-job".to_owned(), panics());
    while let Some(ended) = jobs.join_next_with_id().await {
        reservations.job_ended(ended);
    }
    while let Some(ended) = reservations.reaps.join_next_with_id().await {
        reservations.reap_ended(ended);
    }
    for channel in ["panicked-reap", "panicked-job"] {
        assert_eq!(
            reservations.channels.get(channel),
            Some(&Reservation::Held),
            "{channel} stays held"
        );
        assert!(reservations.busy(channel));
    }
    assert!(!reservations.busy("reaped"), "a confirmed reap frees it");
    Ok(())
}

/// A reap task that failed (a panic, or a cancellation) when the attempt's
/// barrier reads it is not a confirmed reap, also when it is the scope's
/// last reap: the scheduler keeps the channel `Held`, admits no job of it,
/// and takes the unresolved path once per channel (the path that logs the
/// fixed event class and counts it).
#[tokio::test]
async fn a_reap_that_failed_in_the_barrier_keeps_the_channel_held() -> TestResult {
    let panicked = tokio::spawn(async { panic!("a reap panic (test)") });
    let cancelled = tokio::spawn(std::future::pending::<()>());
    cancelled.abort();
    let mut reservations = Reservations::new(Arc::default());
    let mut jobs = Jobs::new();
    for (channel, reap) in [("panicked", panicked), ("cancelled", cancelled)] {
        reservations.start(&mut jobs, channel.to_owned(), async move {
            process::ReapScope::of(vec![reap]).settle().await.err()
        });
    }
    while let Some(ended) = jobs.join_next_with_id().await {
        reservations.job_ended(ended);
    }
    while let Some(ended) = reservations.reaps.join_next_with_id().await {
        reservations.reap_ended(ended);
    }
    for channel in ["panicked", "cancelled"] {
        assert_eq!(
            reservations.channels.get(channel),
            Some(&Reservation::Held),
            "{channel} stays held"
        );
        assert!(reservations.busy(channel), "{channel} is not admitted");
        assert!(
            reservations.excluded().contains(channel),
            "{channel} stays out of claims"
        );
    }
    assert_eq!(
        reservations.counts.snapshot(),
        (2, 2),
        "each unresolved reap takes the logged path once"
    );
    Ok(())
}

/// Manual probes of a held channel are answered busy and take no probe
/// slot, but they still count toward the drain's bound: one scheduler pass
/// takes at most `PROBE_SLOTS` probes, so claims and completions are
/// handled between them, and the rest stay queued for the next passes.
#[tokio::test]
async fn busy_probes_count_toward_the_per_pass_probe_drain() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let mut reservations = Reservations::new(Arc::default());
    let mut held = Jobs::new();
    let (_release, hold) = tokio::sync::watch::channel(false);
    reservations.start(
        &mut held,
        "held".to_owned(),
        std::future::ready(Some(held_job(hold))),
    );
    let ended = held.join_next_with_id().await.ok_or("no job")?;
    reservations.job_ended(ended);
    let (sender, mut queue) = mpsc::channel(32);
    let mut answers = Vec::new();
    for _ in 0..32 {
        let (probe, answer) = manual_probe(exec_channel("held"));
        sender
            .try_send(probe)
            .map_err(|_| "the probe queue is full")?;
        answers.push(answer);
    }
    let (_shutdown, stop) = watch::channel(false);
    let mut tasks = Jobs::new();
    drain_probes(
        &store,
        &transports(dir.path()),
        &mut reservations,
        std::iter::from_fn(|| queue.try_recv().ok()),
        &mut VecDeque::new(),
        &mut tasks,
        &stop,
        &Disables::default(),
    )
    .await;
    assert!(tasks.is_empty(), "a busy probe takes no slot");
    let answered = answers
        .iter_mut()
        .filter_map(|answer| answer.try_recv().ok())
        .count();
    assert_eq!(answered, PROBE_SLOTS, "one pass answers at most the bound");
    assert_eq!(queue.len(), 32 - PROBE_SLOTS, "the rest stay queued");
    Ok(())
}

/// Scheduled and nudged recovery probes start from the same queue: one of a
/// held channel is deferred to its next interval (dropped, no job, no wait),
/// and one of another channel still starts.
#[tokio::test]
async fn a_recovery_probe_of_a_held_channel_is_deferred() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let mut reservations = Reservations::new(Arc::default());
    let mut held = Jobs::new();
    let (_release, hold) = tokio::sync::watch::channel(false);
    reservations.start(
        &mut held,
        "held".to_owned(),
        std::future::ready(Some(held_job(hold))),
    );
    let ended = held.join_next_with_id().await.ok_or("no job")?;
    reservations.job_ended(ended);
    assert_eq!(reservations.channels.get("held"), Some(&Reservation::Held));
    let probe = |id: &str| ChannelProbe {
        agent: agent(),
        channel: exec_channel(id),
        session: String::new(),
    };
    let mut queue = VecDeque::from([probe("held"), probe("free")]);
    let mut tasks = Jobs::new();
    let (_shutdown, stop) = watch::channel(false);
    start_channel_probes(
        &store,
        &transports(dir.path()),
        &mut reservations,
        &mut queue,
        &mut tasks,
        &Disables::default(),
        &stop,
    );
    assert!(queue.is_empty(), "the held channel's probe is not kept");
    assert_eq!(tasks.len(), 1, "only the free channel's probe runs");
    assert_eq!(
        reservations.channels.get("free"),
        Some(&Reservation::Running)
    );
    tasks.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn no_recovery_probe_starts_after_shutdown() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let transports = transports(dir.path());
    let mut reservations = Reservations::new(Arc::default());
    let mut tasks = Jobs::new();
    let probe = |id: &str| ChannelProbe {
        agent: agent(),
        channel: exec_channel(id),
        session: String::new(),
    };
    let mut queue = VecDeque::from([probe("first")]);
    let (shutdown, stop) = watch::channel(true);
    start_channel_probes(
        &store,
        &transports,
        &mut reservations,
        &mut queue,
        &mut tasks,
        &Disables::default(),
        &stop,
    );
    assert!(tasks.is_empty());
    assert!(queue.is_empty());

    shutdown.send_replace(false);
    queue.extend([probe("first"), probe("second")]);
    let seams = process::Seams {
        shutdown_after_probe_start: Some(shutdown),
        ..process::Seams::default()
    };
    process::SEAMS
        .scope(seams, async {
            start_channel_probes(
                &store,
                &transports,
                &mut reservations,
                &mut queue,
                &mut tasks,
                &Disables::default(),
                &stop,
            );
        })
        .await;
    assert_eq!(tasks.len(), 1);
    assert!(queue.is_empty());
    assert!(reservations.busy("first"));
    assert!(!reservations.busy("second"));
    while let Some(ended) = tasks.join_next_with_id().await {
        reservations.job_ended(ended);
    }
    Ok(())
}

/// With both probe slots taken, a probe of a held channel is answered busy at
/// once (the retryable `unavailable`), and a probe of a free channel waits
/// for a slot without a reservation.
#[tokio::test]
async fn a_busy_probe_is_answered_without_a_probe_slot() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let mut reservations = Reservations::new(Arc::default());
    let mut probe_tasks = Jobs::new();
    for channel in ["slot-one", "slot-two"] {
        reservations.start(&mut probe_tasks, channel.to_owned(), running_job());
    }
    assert_eq!(probe_tasks.len(), PROBE_SLOTS);
    let mut held = Jobs::new();
    let (_release, hold) = tokio::sync::watch::channel(false);
    reservations.start(
        &mut held,
        "held".to_owned(),
        std::future::ready(Some(held_job(hold))),
    );
    let ended = held.join_next_with_id().await.ok_or("no job")?;
    reservations.job_ended(ended);
    let (busy_probe, mut busy_answer) = manual_probe(exec_channel("held"));
    let (free_probe, mut free_answer) = manual_probe(exec_channel("free"));
    let mut waiting = VecDeque::from([free_probe, busy_probe]);
    let (_shutdown, stop) = watch::channel(false);
    start_probes(
        &store,
        &transports(dir.path()),
        &mut reservations,
        &mut waiting,
        &mut probe_tasks,
        &Disables::default(),
        &stop,
    );
    let error = busy_answer
        .try_recv()?
        .err()
        .ok_or("the held channel's probe never runs")?;
    assert!(error.retryable, "{error:?}");
    assert_eq!(error.code, board_protocol::ErrorCode::Unavailable);
    assert!(free_answer.try_recv().is_err(), "the free probe waits");
    assert_eq!(waiting.len(), 1);
    assert!(!reservations.channels.contains_key("free"));
    probe_tasks.shutdown().await;
    Ok(())
}

/// The reservation cap counts `Running` and `Held` together. At the cap (2
/// here) no new reservation is made: a manual probe answers busy and a
/// recovery probe is deferred. A `Running` job that goes `Held` keeps the
/// count at 2, never 3; after its confirmed reap the count drops and
/// admission reopens.
#[tokio::test]
async fn the_reservation_cap_counts_running_and_held() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let transports = transports(dir.path());
    let mut reservations = Reservations::new(Arc::default());
    reservations.cap = 2;
    let mut jobs = Jobs::new();
    let (release, hold) = tokio::sync::watch::channel(false);
    let (go_held, stay) = oneshot::channel::<()>();
    reservations.start(&mut jobs, "running".to_owned(), running_job());
    reservations.start(&mut jobs, "goes-held".to_owned(), async move {
        let _ = stay.await;
        Some(held_job(hold))
    });
    let refused = |reservations: &mut Reservations| -> TestResult {
        let (probe, mut answer) = manual_probe(exec_channel("new"));
        let mut waiting = VecDeque::from([probe]);
        let mut probe_tasks = Jobs::new();
        let (_shutdown, stop) = watch::channel(false);
        start_probes(
            &store,
            &transports,
            reservations,
            &mut waiting,
            &mut probe_tasks,
            &Disables::default(),
            &stop,
        );
        assert!(answer.try_recv()?.is_err(), "a probe at the cap ran");
        let mut queue = VecDeque::from([ChannelProbe {
            agent: agent(),
            channel: exec_channel("new"),
            session: String::new(),
        }]);
        start_channel_probes(
            &store,
            &transports,
            reservations,
            &mut queue,
            &mut probe_tasks,
            &Disables::default(),
            &stop,
        );
        assert!(probe_tasks.is_empty(), "a recovery probe at the cap ran");
        assert!(reservations.full());
        Ok(())
    };
    refused(&mut reservations)?;
    go_held.send(()).map_err(|()| "the job ended")?;
    let ended = jobs.join_next_with_id().await.ok_or("no job")?;
    reservations.job_ended(ended);
    assert_eq!(
        reservations.channels.get("goes-held"),
        Some(&Reservation::Held)
    );
    assert_eq!(reservations.channels.len(), 2, "held keeps its count");
    refused(&mut reservations)?;
    release.send(true)?;
    let ended = reservations
        .reaps
        .join_next_with_id()
        .await
        .ok_or("no reap")?;
    reservations.reap_ended(ended);
    assert_eq!(reservations.channels.len(), 1);
    assert!(!reservations.busy("new"), "admission reopens");
    jobs.shutdown().await;
    Ok(())
}

/// A store with two agents, each with one exec channel. `held` runs a relay
/// that, while `<dir>/hang` exists, records its pid in `<dir>/h.pid` and a
/// line in `<dir>/h-runs`, then waits until it is killed (5 s channel
/// timeout, so a 7 s backstop, long enough for a slow shell start under a
/// parallel test load); otherwise it appends to
/// `<dir>/h-delivered` and exits. `other` appends to `<dir>/o-delivered` and
/// exits. Both relays run once first, as the fake `fleet` does.
struct HeldCase {
    store: Arc<dyn Store>,
    held: board_core::Agent,
    held_ctx: board_store::WriteCtx,
    other: board_core::Agent,
    other_ctx: board_store::WriteCtx,
}

impl HeldCase {
    async fn new(dir: &Path) -> TestResult<Self> {
        use board_core::{ActorRef, AgentKind, NewAgent, TokenDigest};
        use board_store::WriteCtx;
        let held_relay = dir.join("held.sh");
        script(
            &held_relay,
            "#!/bin/sh\nif [ -f \"$1/save-payload\" ]; then /bin/cat > \"$1/h-payload\"; else /bin/cat > /dev/null; fi\nif [ -f \"$1/hang\" ]; then\n echo run >> \"$1/h-runs\"\n echo $$ > \"$1/h.pid.tmp\"\n /bin/mv \"$1/h.pid.tmp\" \"$1/h.pid\"\n exec /bin/sleep 30\nfi\necho ok >> \"$1/h-delivered\"\n",
        )
        .await?;
        let other_relay = dir.join("other.sh");
        script(
            &other_relay,
            "#!/bin/sh\n/bin/cat > /dev/null\necho ok >> \"$1/o-delivered\"\n",
        )
        .await?;
        let warm = dir.join("warm-up");
        tokio::fs::create_dir_all(&warm).await?;
        for relay in [&held_relay, &other_relay] {
            let status = tokio::time::timeout(
                Duration::from_secs(180),
                tokio::process::Command::new(relay)
                    .arg(&warm)
                    .stdin(std::process::Stdio::null())
                    .status(),
            )
            .await??;
            if !status.success() {
                return Err(format!("relay warm-up exited with {status}").into());
            }
        }
        let store = empty_store(dir).await?;
        let register = |name: &'static str, relay: &Path, timeout: u32, digest: u8| {
            let store = Arc::clone(&store);
            let argv = serde_json::json!([relay, dir]);
            async move {
                let digest = TokenDigest::new([digest; 32]);
                let agent = store
                    .register_agent(
                        &WriteCtx {
                            actor: ActorRef::LocalAdmin,
                            now: Timestamp::now(),
                            idempotency: None,
                            surface: None,
                            client_session: None,
                        },
                        NewAgent {
                            name: AgentName::parse(name)?,
                            parent: None,
                            ttl_secs: None,
                            kind: AgentKind::Agent,
                            display_name: None,
                            harness: None,
                            harness_ref: None,
                            delivery_channels: vec![registration(serde_json::json!({
                                "kind":"exec","argv":argv,"timeout_secs":timeout
                            }))],
                        },
                        digest,
                    )
                    .await?
                    .value;
                let ctx = WriteCtx {
                    actor: ActorRef::Agent {
                        agent: AgentRef::from(&agent),
                        token_digest: digest,
                    },
                    now: Timestamp::now(),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                };
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((agent, ctx))
            }
        };
        let (held, held_ctx) = register("held-channel", &held_relay, 5, 81).await?;
        let (other, other_ctx) = register("other-channel", &other_relay, 5, 82).await?;
        Ok(Self {
            store,
            held,
            held_ctx,
            other,
            other_ctx,
        })
    }

    /// Registers `name` with a relay that writes `<dir>/<name>-started`
    /// and waits for `<dir>/<name>-go`. Its relay runs once first.
    async fn slow(&self, dir: &Path, name: &str, digest: u8) -> TestResult<board_core::Agent> {
        use board_core::{ActorRef, AgentKind, NewAgent, TokenDigest};
        let relay = dir.join(format!("{name}.sh"));
        script(
            &relay,
            &format!(
                "#!/bin/sh\n/bin/cat > /dev/null\n: > \"$1/{name}-started\"\nn=0\nwhile [ ! -f \"$1/{name}-go\" ] && [ $n -lt 1200 ]; do /bin/sleep 0.05; n=$((n+1)); done\n"
            ),
        )
        .await?;
        let warm = dir.join("warm-up");
        tokio::fs::create_dir_all(&warm).await?;
        tokio::fs::write(warm.join(format!("{name}-go")), "").await?;
        let status = tokio::time::timeout(
            Duration::from_secs(180),
            tokio::process::Command::new(&relay)
                .arg(&warm)
                .stdin(std::process::Stdio::null())
                .status(),
        )
        .await??;
        if !status.success() {
            return Err(format!("relay warm-up exited with {status}").into());
        }
        let ctx = board_store::WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp::now(),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let new = NewAgent {
            name: AgentName::parse(name)?,
            parent: None,
            ttl_secs: None,
            kind: AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            delivery_channels: vec![registration(serde_json::json!({
                "kind":"exec","argv":[relay, dir],"timeout_secs":60
            }))],
        };
        Ok(self
            .store
            .register_agent(&ctx, new, TokenDigest::new([digest; 32]))
            .await?
            .value)
    }

    /// Sends one message to `agent` from the actor in `ctx`.
    async fn send(&self, agent: &board_core::Agent, ctx: &board_store::WriteCtx) -> TestResult {
        let mut ctx = ctx.clone();
        ctx.now = Timestamp::now();
        self.store
            .send_message(
                &ctx,
                board_store::SendMessage {
                    recipients: vec![agent.id],
                    subject: None,
                    body: board_core::MessageBody::parse("held fixture")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        Ok(())
    }

    async fn degrade(&self, agent: &board_core::Agent) -> TestResult {
        for _ in 0..3 {
            self.send(agent, &self.other_ctx).await?;
            let batch = self
                .store
                .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
                .await?
                .ok_or("a delivery is available to finish")?;
            self.store
                .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp::now())
                .await?;
        }
        Ok(())
    }

    /// A manual probe of `agent`'s channel, with a full deadline.
    fn probe(
        agent: &board_core::Agent,
    ) -> (
        Probe,
        oneshot::Receiver<Result<TestDeliveryResult, ApiError>>,
    ) {
        let (mut probe, answer) = manual_probe(agent.delivery_channels[0].clone());
        probe.agent = AgentRef::from(agent);
        (probe, answer)
    }

    /// Starts the worker with `seams`. Returns its task, the probe sender and
    /// the shutdown sender.
    fn worker(
        &self,
        dir: &Path,
        seams: process::Seams,
    ) -> (
        tokio::task::JoinHandle<()>,
        mpsc::Sender<Probe>,
        watch::Sender<bool>,
    ) {
        let (probes, receiver) = mpsc::channel(PROBE_QUEUE);
        let (_nudges, nudge_receiver) = mpsc::channel(16);
        let (shutdown, stop) = watch::channel(false);
        let task = tokio::spawn(process::SEAMS.scope(
            seams,
            run(
                Arc::clone(&self.store),
                Disables::default(),
                DeliveryConfig {
                    home: dir.to_path_buf(),
                    allow_remote_https: false,
                    fleet_bin: None,
                },
                Arc::default(),
                receiver,
                nudge_receiver,
                stop,
            ),
        ));
        (task, probes, shutdown)
    }

    /// Makes the held channel `Held` in the running worker: a manual probe
    /// whose child is killed and whose reap the seams hold past the bound.
    /// The probe answers `retrying` with no failure.
    async fn hold(&self, dir: &Path, probes: &mpsc::Sender<Probe>) -> TestResult {
        tokio::fs::write(dir.join("hang"), "").await?;
        let (probe, answer) = Self::probe(&self.held);
        probes.send(probe).await?;
        let result = tokio::time::timeout(Duration::from_secs(30), answer).await???;
        assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
        assert_eq!(result.failure, None, "an overdue probe claims no failure");
        Ok(())
    }

    /// Starts the worker, makes the held channel `Held`, sends it a message,
    /// and returns once the worker pauses before its wait at a quiet pass:
    /// the held batch is due, and its channel stays out of claims. The
    /// steps recorded until the pause are dropped.
    async fn paused(&self, dir: &Path) -> TestResult<Paused> {
        let (mut seams, release, _held) = overdue_reap_seams();
        let gap = process::Gap::default();
        seams.gap = Some(Arc::clone(&gap));
        let (reaped_sender, reaped) = tokio::sync::mpsc::unbounded_channel();
        seams.reaped = Some(reaped_sender);
        let (steps_sender, steps) = std::sync::mpsc::channel();
        seams.steps = Some(steps_sender);
        let (task, probes, shutdown) = self.worker(dir, seams);
        self.hold(dir, &probes).await?;
        let (paused, at_gap) = oneshot::channel();
        let (go, resume) = oneshot::channel();
        *gap.lock().map_err(|_| "poisoned")? = Some((paused, resume));
        self.send(&self.held, &self.held_ctx).await?;
        tokio::time::timeout(Duration::from_secs(30), at_gap).await??;
        assert!(
            !dir.join("h-delivered").exists(),
            "the held channel's batch is never claimed while held"
        );
        steps.try_iter().for_each(drop);
        Ok(Paused {
            task,
            probes,
            shutdown,
            release,
            reaped,
            steps,
            go,
        })
    }
}

/// A worker paused before its wait ([`HeldCase::paused`]).
struct Paused {
    task: tokio::task::JoinHandle<()>,
    probes: mpsc::Sender<Probe>,
    shutdown: watch::Sender<bool>,
    /// Lets the held reap go.
    release: tokio::sync::watch::Sender<bool>,
    /// One message when the held reap has ended.
    reaped: tokio::sync::mpsc::UnboundedReceiver<()>,
    /// The scheduler's steps since the pause.
    steps: std::sync::mpsc::Receiver<&'static str>,
    /// Resumes the worker.
    go: oneshot::Sender<()>,
}

impl Paused {
    /// Lets the held reap go and waits until the reap seam confirms it.
    async fn reap(&mut self) -> TestResult {
        self.release.send(true)?;
        tokio::time::timeout(Duration::from_secs(10), self.reaped.recv())
            .await?
            .ok_or("the reap seam sent no acknowledgement")?;
        Ok(())
    }

    /// Resumes the worker.
    fn resume(&mut self) -> TestResult {
        let (go, _) = oneshot::channel();
        std::mem::replace(&mut self.go, go)
            .send(())
            .map_err(|()| "the worker left the gap".into())
    }

    /// Shuts the worker down and waits for it to end.
    async fn stop(self) -> TestResult {
        self.shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), self.task).await??;
        Ok(())
    }
}

/// The scheduler publishes `Held` when the job ends, before its next
/// claim: a held channel's due batch (here a recorded retry) is neither
/// claimed nor reported due (no timer spin), while another channel's batch
/// is claimed. After the confirmed reap the held channel's batch is claimed
/// at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_channel_is_neither_claimed_nor_due_until_its_reap() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let store = &case.store;
    case.send(&case.held, &case.held_ctx).await?;
    let mut reservations = Reservations::new(Arc::default());
    let first = store
        .claim_delivery(Timestamp::now(), &reservations.excluded())
        .await?
        .ok_or("the held channel's batch was not claimed")?;
    let held_channel = case.held.delivery_channels[0].id.clone();
    assert_eq!(first.channel.id, held_channel);
    // Its attempt recorded a retry, due at once.
    let now = Timestamp::now();
    store
        .finish_delivery(&first, DeliveryOutcome::Retry { next_at: now }, now)
        .await?;
    // A probe of the channel left a child that is not reaped: `Held`.
    let mut jobs = Jobs::new();
    let (release, hold) = tokio::sync::watch::channel(false);
    reservations.start(
        &mut jobs,
        held_channel.clone(),
        std::future::ready(Some(held_job(hold))),
    );
    let ended = jobs.join_next_with_id().await.ok_or("no job")?;
    reservations.job_ended(ended);
    case.send(&case.other, &case.other_ctx).await?;
    let later = Timestamp(now.0.saturating_add(60_000));
    let claimed = store
        .claim_delivery(later, &reservations.excluded())
        .await?
        .ok_or("the other channel's batch was not claimed")?;
    assert_eq!(
        claimed.channel.id, case.other.delivery_channels[0].id,
        "a held channel's batch was claimed"
    );
    assert!(
        store
            .claim_delivery(later, &reservations.excluded())
            .await?
            .is_none(),
        "a held channel's batch was claimed"
    );
    assert!(
        store
            .next_delivery_due(&reservations.excluded())
            .await?
            .is_none(),
        "a held channel's due row wakes the worker"
    );
    release.send(true)?;
    let ended = reservations
        .reaps
        .join_next_with_id()
        .await
        .ok_or("no reap")?;
    reservations.reap_ended(ended);
    let resumed = store
        .claim_delivery(later, &reservations.excluded())
        .await?
        .ok_or("the held channel's batch was not claimed after the reap")?;
    assert_eq!(resumed.key, first.key);
    assert_eq!(resumed.attempt, first.attempt + 1, "the recorded retry");
    Ok(())
}

/// One channel is `Held` (its probe's child is killed and its reap is held
/// past the bound). Its manual probe answers busy before its deadline, its
/// batch is not claimed and its relay does not run again, while a batch and
/// a probe of another channel still run, so no slot is held by a waiter.
/// Shutdown ends while the reap is still held. Then the test lets the reap
/// go, and the child is reaped by its own handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_channel_never_holds_a_slot_and_shutdown_ends() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let (seams, release, held) = overdue_reap_seams();
    let (task, probes, shutdown) = case.worker(dir.path(), seams);
    case.hold(dir.path(), &probes).await?;
    assert_eq!(held.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (busy_probe, busy_answer) = HeldCase::probe(&case.held);
    probes.send(busy_probe).await?;
    let error = tokio::time::timeout(Duration::from_secs(5), busy_answer)
        .await
        .map_err(|_| "the held channel's probe waited")??
        .err()
        .ok_or("the held channel's probe ran")?;
    assert!(error.retryable, "{error:?}");
    case.send(&case.held, &case.held_ctx).await?;
    case.send(&case.other, &case.other_ctx).await?;
    wait_for_file(&dir.path().join("o-delivered")).await?;
    // The other channel's batch job can still be recording its outcome
    // (its channel busy): the probe is sent again, as a client does.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let result = loop {
        let (other_probe, other_answer) = HeldCase::probe(&case.other);
        probes.send(other_probe).await?;
        match tokio::time::timeout(Duration::from_secs(10), other_answer).await?? {
            Ok(result) => break result,
            Err(error) if error.retryable && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        tokio::fs::read_to_string(dir.path().join("h-runs"))
            .await?
            .lines()
            .count(),
        1,
        "the held channel ran again"
    );
    assert!(!dir.path().join("h-delivered").exists());
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .map_err(|_| "shutdown waited for a held channel")??;
    let pid_file = dir.path().join("h.pid");
    assert!(
        !recorded_process_gone(&pid_file).await?,
        "the reap was held until now"
    );
    release.send(true)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !recorded_process_gone(&pid_file).await? {
        if tokio::time::Instant::now() >= deadline {
            return Err("the held child was not reaped after the release".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// With both probe slots taken and the waiting queue full, a probe of a held
/// channel sent through the request queue gets the busy answer at once
/// (the retryable `unavailable`), and a probe of a free channel is refused
/// at once (retryable): the waiting queue stays bounded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_probe_is_answered_busy_when_the_waiting_queue_is_full() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let slow = ["slow-one", "slow-two"];
    let mut slow_agents = Vec::new();
    for (name, digest) in slow.into_iter().zip([83, 84]) {
        slow_agents.push(case.slow(dir.path(), name, digest).await?);
    }
    let (seams, release, _held) = overdue_reap_seams();
    let (task, probes, shutdown) = case.worker(dir.path(), seams);
    case.hold(dir.path(), &probes).await?;
    let mut answers = Vec::new();
    for (agent, name) in slow_agents.iter().zip(slow) {
        let (probe, answer) = HeldCase::probe(agent);
        probes.send(probe).await?;
        answers.push(answer);
        wait_for_file(&dir.path().join(format!("{name}-started"))).await?;
    }
    let mut waiting_answers = Vec::new();
    for _ in 0..32 {
        let (probe, answer) = HeldCase::probe(&case.other);
        probes.send(probe).await?;
        waiting_answers.push(answer);
    }
    // Requests are read in order: the held channel's busy reply
    // acknowledges admission of the preceding probes.
    let (held_probe, held_answer) = HeldCase::probe(&case.held);
    probes.send(held_probe).await?;
    let error = tokio::time::timeout(Duration::from_secs(30), held_answer)
        .await
        .map_err(|_| "a held channel's probe gets the busy answer at once")??
        .err()
        .ok_or("a held channel's probe never runs")?;
    assert!(error.retryable, "{error:?}");
    assert_eq!(error.code, board_protocol::ErrorCode::Unavailable);
    assert_eq!(error.message, busy().message);
    for answer in &mut waiting_answers {
        assert!(
            matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
            "each of the 32 waiting probes still waits for a slot"
        );
    }
    let (extra, extra_answer) = HeldCase::probe(&case.other);
    probes.send(extra).await?;
    let error = tokio::time::timeout(Duration::from_secs(30), extra_answer)
        .await
        .map_err(|_| "a probe past the waiting queue is refused at once")??
        .err()
        .ok_or("a probe past the waiting queue never runs")?;
    assert!(error.retryable, "{error:?}");
    assert_eq!(error.code, board_protocol::ErrorCode::Unavailable);
    assert_eq!(error.message, "delivery worker is busy");
    shutdown.send_replace(true);
    for name in slow {
        tokio::fs::write(dir.path().join(format!("{name}-go")), "").await?;
    }
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .map_err(|_| "the worker ends at shutdown")??;
    release.send(true)?;
    Ok(())
}

/// A manual probe that waits for a slot does not start after shutdown is
/// requested (its relay never runs and its reply sender is dropped), and
/// the worker ends. A seam pauses the worker once in its maintenance step;
/// the test requests shutdown during the pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_probe_does_not_start_after_shutdown() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let slow = ["slow-one", "slow-two"];
    let mut slow_agents = Vec::new();
    for (name, digest) in slow.into_iter().zip([83, 84]) {
        slow_agents.push(case.slow(dir.path(), name, digest).await?);
    }
    let gap = process::Gap::default();
    let seams = process::Seams {
        maintenance: Some(Arc::clone(&gap)),
        ..process::Seams::default()
    };
    let (task, probes, shutdown) = case.worker(dir.path(), seams);
    let mut answers = Vec::new();
    for (agent, name) in slow_agents.iter().zip(slow) {
        let (probe, answer) = HeldCase::probe(agent);
        probes.send(probe).await?;
        answers.push(answer);
        wait_for_file(&dir.path().join(format!("{name}-started"))).await?;
    }
    let (paused, at_pause) = oneshot::channel();
    let (go, resume) = oneshot::channel();
    *gap.lock().map_err(|_| "poisoned")? = Some((paused, resume));
    let (waiting_probe, waiting_answer) = HeldCase::probe(&case.other);
    probes.send(waiting_probe).await?;
    // Requests are read in order: the busy reply to a probe of a running
    // channel shows that the probe before it waits in the worker's queue.
    let (barrier, barrier_answer) = HeldCase::probe(&slow_agents[1]);
    probes.send(barrier).await?;
    let error = tokio::time::timeout(Duration::from_secs(10), barrier_answer)
        .await??
        .err()
        .ok_or("a probe of a running channel does not run")?;
    assert_eq!(error.message, busy().message, "{error:?}");
    // A freed slot: the next pass pauses in its maintenance await first.
    tokio::fs::write(dir.path().join("slow-one-go"), "").await?;
    tokio::time::timeout(Duration::from_secs(30), at_pause).await??;
    shutdown.send_replace(true);
    go.send(()).map_err(|()| "the worker waits in the pause")?;
    tokio::fs::write(dir.path().join("slow-two-go"), "").await?;
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .map_err(|_| "the worker ends at shutdown")??;
    assert!(
        tokio::time::timeout(Duration::from_secs(30), waiting_answer)
            .await?
            .is_err(),
        "no waiting probe starts after shutdown"
    );
    assert!(
        !dir.path().join("o-delivered").exists(),
        "no waiting probe's relay runs after shutdown"
    );
    Ok(())
}

/// A job of a channel ends while the worker is in a pass that began before
/// it. The maintenance pause holds the worker after its first join of the
/// pass. With `batch_due`, a batch for the channel is due as well.
async fn probe_after_job_ended(batch_due: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let slow = ["slow-one", "slow-two"];
    let mut slow_agents = Vec::new();
    for (name, digest) in slow.into_iter().zip([83, 84]) {
        slow_agents.push(case.slow(dir.path(), name, digest).await?);
    }
    let gap = process::Gap::default();
    let (steps_sender, steps) = std::sync::mpsc::channel();
    let seams = process::Seams {
        maintenance: Some(Arc::clone(&gap)),
        steps: Some(steps_sender),
        ..process::Seams::default()
    };
    let (task, probes, shutdown) = case.worker(dir.path(), seams);
    let mut answers = Vec::new();
    for (agent, name) in slow_agents.iter().zip(slow) {
        let (probe, answer) = HeldCase::probe(agent);
        probes.send(probe).await?;
        answers.push(answer);
        wait_for_file(&dir.path().join(format!("{name}-started"))).await?;
    }
    let [one_answer, two_answer] = answers
        .try_into()
        .map_err(|_| "expected two probe answers")?;

    let (waiting_probe, waiting_answer) = HeldCase::probe(&case.other);
    probes.send(waiting_probe).await?;
    let (barrier, barrier_answer) = HeldCase::probe(&slow_agents[1]);
    probes.send(barrier).await?;
    let error = tokio::time::timeout(Duration::from_secs(10), barrier_answer)
        .await??
        .err()
        .ok_or("a probe of a running channel does not run")?;
    assert_eq!(error.message, busy().message, "{error:?}");

    let (paused, at_pause) = oneshot::channel();
    let (go, resume) = oneshot::channel();
    *gap.lock().map_err(|_| "poisoned")? = Some((paused, resume));
    tokio::fs::write(dir.path().join("slow-one-go"), "").await?;
    tokio::time::timeout(Duration::from_secs(30), at_pause).await??;
    steps.try_iter().for_each(drop);

    tokio::fs::write(dir.path().join("slow-two-go"), "").await?;
    let result = tokio::time::timeout(Duration::from_secs(30), two_answer).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);

    if batch_due {
        tokio::fs::remove_file(dir.path().join("slow-two-go")).await?;
        case.send(&slow_agents[1], &case.other_ctx).await?;
    }
    let (again_probe, again_answer) = HeldCase::probe(&slow_agents[1]);
    probes.send(again_probe).await?;
    go.send(()).map_err(|()| "the worker waits in the pause")?;

    if batch_due {
        let error = tokio::time::timeout(Duration::from_secs(10), again_answer)
            .await??
            .err()
            .ok_or("the due batch runs before a probe of its channel")?;
        assert_eq!(error.message, busy().message, "{error:?}");
        let steps = steps.try_iter().collect::<Vec<_>>();
        let claims_before_probe = steps
            .iter()
            .take_while(|step| **step != "probe")
            .filter(|step| **step == "claims")
            .count();
        assert_eq!(
            claims_before_probe, 2,
            "the pass starts again before it admits the probe: {steps:?}"
        );
        tokio::fs::write(dir.path().join("slow-two-go"), "").await?;
    } else {
        let result = tokio::time::timeout(Duration::from_secs(30), again_answer).await???;
        assert_eq!(
            result.outcome,
            TestDeliveryOutcome::Delivered,
            "a probe of a channel whose job ended is admitted"
        );
    }
    let result = tokio::time::timeout(Duration::from_secs(30), waiting_answer).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
    let result = tokio::time::timeout(Duration::from_secs(30), one_answer).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);

    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .map_err(|_| "the worker ends at shutdown")??;
    Ok(())
}

/// A manual probe is admitted after its channel's job ends, not answered busy.
#[tokio::test]
async fn a_probe_of_a_channel_whose_job_just_ended_is_admitted_not_busy() -> TestResult {
    probe_after_job_ended(false).await
}

/// A channel freed during a pass runs its due batch before a probe of it.
#[tokio::test]
async fn a_channel_freed_during_a_pass_runs_its_due_batch_before_a_probe() -> TestResult {
    probe_after_job_ended(true).await
}

/// A job of a channel ends while the worker is about to answer a late probe,
/// and the caller sends its next probe at once. The pause holds the worker
/// before that answer. The late probe is either a request of the pass or a
/// waiting probe that cannot finish in time (the elapsed-time seam); its
/// caller waits in both.
async fn probe_after_a_late_answer(waiting_late: bool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let slow_one = case.slow(dir.path(), "slow-one", 83).await?;
    let slow_two = case.slow(dir.path(), "slow-two", 84).await?;
    let gap = process::Gap::default();
    let seams = process::Seams {
        late_answer: Some(Arc::clone(&gap)),
        ..process::Seams::default()
    };
    let elapsed = Arc::clone(&seams.probe_elapsed);
    let (task, probes, shutdown) = case.worker(dir.path(), seams);
    let (first, first_answer) = HeldCase::probe(&slow_one);
    probes.send(first).await?;
    wait_for_file(&dir.path().join("slow-one-started")).await?;

    let (paused, at_pause) = oneshot::channel();
    let (go, resume) = oneshot::channel();
    let late_answer = if waiting_late {
        let (filler, filler_answer) = HeldCase::probe(&slow_two);
        probes.send(filler).await?;
        wait_for_file(&dir.path().join("slow-two-started")).await?;
        let (waiting, waiting_answer) = HeldCase::probe(&case.other);
        probes.send(waiting).await?;
        let (barrier, barrier_answer) = HeldCase::probe(&slow_one);
        probes.send(barrier).await?;
        let error = tokio::time::timeout(Duration::from_secs(10), barrier_answer)
            .await??
            .err()
            .ok_or("a probe of a running channel does not run")?;
        assert_eq!(error.message, busy().message, "{error:?}");
        *gap.lock().map_err(|_| "poisoned")? = Some((paused, resume));
        elapsed.store(3_600_000, std::sync::atomic::Ordering::Relaxed);
        tokio::fs::write(dir.path().join("slow-two-go"), "").await?;
        tokio::time::timeout(Duration::from_secs(30), filler_answer).await???;
        waiting_answer
    } else {
        *gap.lock().map_err(|_| "poisoned")? = Some((paused, resume));
        let (mut late, answer) = HeldCase::probe(&case.other);
        late.deadline = tokio::time::Instant::now();
        probes.send(late).await?;
        answer
    };
    tokio::time::timeout(Duration::from_secs(30), at_pause).await??;
    elapsed.store(0, std::sync::atomic::Ordering::Relaxed);

    tokio::fs::write(dir.path().join("slow-one-go"), "").await?;
    let result = tokio::time::timeout(Duration::from_secs(30), first_answer).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
    let (next, next_answer) = HeldCase::probe(&slow_one);
    probes.send(next).await?;
    go.send(()).map_err(|()| "the worker waits in the pause")?;

    let result = tokio::time::timeout(Duration::from_secs(30), late_answer).await???;
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    let result = tokio::time::timeout(Duration::from_secs(30), next_answer).await???;
    assert_eq!(
        result.outcome,
        TestDeliveryOutcome::Delivered,
        "a probe of a channel whose job ended is admitted"
    );

    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .map_err(|_| "the worker ends at shutdown")??;
    Ok(())
}

/// A late request of the pass does not hold the next probe of a channel
/// whose job just ended.
#[tokio::test]
async fn a_probe_after_a_job_ended_during_a_late_answer_is_admitted_not_busy() -> TestResult {
    probe_after_a_late_answer(false).await
}

/// A late waiting probe does not hold the next probe of a channel whose job
/// just ended.
#[tokio::test]
async fn a_probe_after_a_job_ended_during_a_waiting_probes_answer_is_admitted_not_busy()
-> TestResult {
    probe_after_a_late_answer(true).await
}

/// Starts a delivery job of a new channel and waits until it has ended.
async fn ended_short_job(reservations: &mut Reservations, deliveries: &mut Jobs, channel: String) {
    let job = deliveries.spawn(async { None });
    reservations
        .channels
        .insert(channel.clone(), Reservation::Running);
    reservations.tasks.insert(job.id(), channel);
    while !job.is_finished() {
        tokio::task::yield_now().await;
    }
}

/// A pass whose second join ends a job starts again at most `MAX_JOIN_RESTARTS`
/// times in a row; a pass that does not start again resets the count.
#[tokio::test]
async fn a_pass_starts_again_at_most_four_times_in_a_row() {
    let mut reservations = Reservations::new(Arc::default());
    let mut recoveries = Jobs::new();
    let mut probes = Jobs::new();
    let mut deliveries = Jobs::new();
    let mut restarts = 0;
    let mut again = Vec::new();
    for round in 0..MAX_JOIN_RESTARTS + 2 {
        let channel = format!("short-{round}");
        ended_short_job(&mut reservations, &mut deliveries, channel).await;
        again.push(second_join(
            &mut reservations,
            &mut recoveries,
            &mut probes,
            &mut deliveries,
            &mut restarts,
        ));
        assert!(
            reservations.channels.is_empty(),
            "the second join joins the job that ended, also in the pass that does not start again"
        );
    }
    assert_eq!(again, [true, true, true, true, false, true]);
    assert!(!second_join(
        &mut reservations,
        &mut recoveries,
        &mut probes,
        &mut deliveries,
        &mut restarts
    ));
    assert_eq!(restarts, 0, "a pass that joins nothing resets the count");
}

#[tokio::test]
async fn a_waiting_probe_whose_caller_left_holds_no_place_and_reserves_no_channel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let transports = transports(dir.path());
    let mut reservations = Reservations::new(Arc::default());
    let mut probe_tasks = Jobs::new();
    let (_shutdown, stop) = watch::channel(false);
    let closed_probe = || manual_probe(exec_channel("closed")).0;
    let mut waiting = (0..PROBE_QUEUE).map(|_| closed_probe()).collect();
    for _ in 0..PROBE_SLOTS {
        probe_tasks.spawn(running_job());
    }
    let (live, mut live_answer) = HeldCase::probe(&case.other);
    drain_probes(
        &case.store,
        &transports,
        &mut reservations,
        std::iter::once(live),
        &mut waiting,
        &mut probe_tasks,
        &stop,
        &Disables::default(),
    )
    .await;
    assert_eq!(waiting.len(), 1);
    assert!(matches!(
        live_answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(probe_tasks.len(), PROBE_SLOTS);
    assert!(!reservations.busy("closed"));
    probe_tasks.shutdown().await;

    waiting = VecDeque::from([closed_probe()]);
    start_probes(
        &case.store,
        &transports,
        &mut reservations,
        &mut waiting,
        &mut probe_tasks,
        &Disables::default(),
        &stop,
    );
    assert!(probe_tasks.is_empty());
    assert!(!reservations.busy("closed"));

    let slow = case.slow(dir.path(), "slow-running", 83).await?;
    let (running, running_answer) = HeldCase::probe(&slow);
    let seams = process::Seams::default();
    waiting.push_back(running);
    process::SEAMS
        .scope(seams, async {
            start_probes(
                &case.store,
                &transports,
                &mut reservations,
                &mut waiting,
                &mut probe_tasks,
                &Disables::default(),
                &stop,
            );
        })
        .await;
    wait_for_file(&dir.path().join("slow-running-started")).await?;
    drop(running_answer);
    let (next, mut next_answer) = HeldCase::probe(&slow);
    drain_probes(
        &case.store,
        &transports,
        &mut reservations,
        std::iter::once(next),
        &mut waiting,
        &mut probe_tasks,
        &stop,
        &Disables::default(),
    )
    .await;
    let reserved = reservations.busy(&slow.delivery_channels[0].id);
    tokio::fs::write(dir.path().join("slow-running-go"), "").await?;
    while let Some(ended) = probe_tasks.join_next_with_id().await {
        reservations.job_ended(ended);
    }
    assert!(reserved);
    let error = next_answer
        .try_recv()?
        .err()
        .ok_or("a running channel answers busy")?;
    assert_eq!(error.message, busy().message);
    Ok(())
}

/// An unusable request leaves the last waiting place for a live request.
async fn drain_nearly_full_probe_queue(
    store: &Arc<dyn Store>,
    transports: &Transports,
    unusable: Probe,
    queued: bool,
) {
    let (mut waiting, _waiting_answers): (VecDeque<_>, Vec<_>) = (1..PROBE_QUEUE)
        .map(|_| manual_probe(exec_channel("free")))
        .unzip();
    let unusable_channel = unusable.channel.id.clone();
    let incoming = if queued {
        waiting.push_back(unusable);
        None
    } else {
        Some(unusable)
    };
    let (live, mut live_answer) = manual_probe(exec_channel("free"));
    let mut reservations = Reservations::new(Arc::default());
    let mut probe_tasks = Jobs::new();
    for slot in 0..PROBE_SLOTS {
        reservations.start(&mut probe_tasks, format!("running-{slot}"), running_job());
    }
    drain_probes(
        store,
        transports,
        &mut reservations,
        incoming.into_iter().chain(std::iter::once(live)),
        &mut waiting,
        &mut probe_tasks,
        &inactive_shutdown(),
        &Disables::default(),
    )
    .await;
    assert_eq!(waiting.len(), PROBE_QUEUE);
    assert!(matches!(
        live_answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(probe_tasks.len(), PROBE_SLOTS);
    assert!(!reservations.busy(&unusable_channel));
}

#[tokio::test]
async fn a_closed_incoming_probe_holds_no_waiting_place() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let (closed, answer) = manual_probe(exec_channel("closed"));
    drop(answer);
    drain_nearly_full_probe_queue(&store, &transports(dir.path()), closed, false).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_of_closed_requests_does_not_hold_a_pass() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let slow = case.slow(dir.path(), "slow-waiter", 83).await?;
    let (live, live_answer) = HeldCase::probe(&slow);
    let transports = transports(dir.path());
    let (incoming_open, stop_incoming) = oneshot::channel::<()>();
    let mut pass = tokio::spawn(async move {
        let produced = std::sync::atomic::AtomicUsize::new(0);
        let incoming = std::iter::repeat_with(|| {
            produced.fetch_add(1, Ordering::Relaxed);
            let (probe, answer) = manual_probe(exec_channel("closed"));
            drop(answer);
            probe
        })
        .take_while(|_| !incoming_open.is_closed());
        let mut reservations = Reservations::new(Arc::default());
        let mut waiting = VecDeque::from([live]);
        let mut tasks = Jobs::new();
        drain_probes(
            &case.store,
            &transports,
            &mut reservations,
            incoming,
            &mut waiting,
            &mut tasks,
            &inactive_shutdown(),
            &Disables::default(),
        )
        .await;
        (produced.into_inner(), tasks)
    });
    let finished = tokio::time::timeout(Duration::from_secs(30), &mut pass).await;
    drop(stop_incoming);
    let (result, within_deadline) = match finished {
        Ok(result) => (result, Ok(())),
        Err(elapsed) => (pass.await, Err(elapsed)),
    };
    let (produced, mut tasks) = result?;
    let started = tasks.len();
    tokio::fs::write(dir.path().join("slow-waiter-go"), "").await?;
    while let Some(ended) = tasks.join_next().await {
        assert!(ended?.is_none());
    }
    within_deadline?;
    assert_eq!(produced, PROBES_INSPECTED_PER_PASS);
    assert_eq!(started, 1);
    assert_eq!(live_answer.await??.outcome, TestDeliveryOutcome::Delivered);
    Ok(())
}

#[tokio::test]
async fn a_late_waiting_probe_holds_no_place_and_gets_the_retrying_answer() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let transports = transports(dir.path());
    for queued in [false, true] {
        let (mut late, mut answer) = HeldCase::probe(&case.other);
        late.deadline = tokio::time::Instant::now();
        drain_nearly_full_probe_queue(&case.store, &transports, late, queued).await;
        assert_eq!(answer.try_recv()??.outcome, TestDeliveryOutcome::Retrying);
    }
    Ok(())
}

#[tokio::test]
async fn a_late_waiter_is_not_answered_busy_or_started() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = empty_store(dir.path()).await?;
    let transports = transports(dir.path());
    let mut reservations = Reservations::new(Arc::default());
    let mut jobs = Jobs::new();
    reservations.start(&mut jobs, "running".to_owned(), running_job());
    for (channel, with_live) in [("running", false), ("free", false), ("free", true)] {
        let (mut probe, mut answer) = manual_probe(exec_channel(channel));
        probe.deadline = tokio::time::Instant::now();
        let mut waiting = VecDeque::from([probe]);
        let (live, _live_answer) = manual_probe(exec_channel("live"));
        if with_live {
            waiting.push_back(live);
        }
        let mut probe_tasks = Jobs::new();
        let mut late = start_probes(
            &store,
            &transports,
            &mut reservations,
            &mut waiting,
            &mut probe_tasks,
            &Disables::default(),
            &inactive_shutdown(),
        );
        assert_eq!(late.len(), 1);
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(probe_tasks.len(), usize::from(with_live));
        assert_eq!(
            reservations.channels.get("running"),
            Some(&Reservation::Running)
        );
        assert!(!reservations.busy("free"));
        assert_eq!(reservations.busy("live"), with_live);
        let probe = late.pop().ok_or("the late waiter is returned")?;
        answer_late(&store, probe).await;
        assert_eq!(answer.try_recv()??.outcome, TestDeliveryOutcome::Retrying);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_buffered_at_shutdown_ends_before_the_active_jobs() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let (paused, at_pause) = oneshot::channel();
    let (go, resume) = oneshot::channel();
    let seams = process::Seams {
        full_probe_wait: Some(Arc::new(std::sync::Mutex::new(Some((paused, resume))))),
        ..process::Seams::default()
    };
    let (task, probes, shutdown) = case.worker(dir.path(), seams);
    let slow = ["slow-one", "slow-two"];
    let mut answers = Vec::new();
    for (name, digest) in slow.into_iter().zip([83, 84]) {
        let agent = case.slow(dir.path(), name, digest).await?;
        let (probe, answer) = HeldCase::probe(&agent);
        probes.send(probe).await?;
        answers.push(answer);
        wait_for_file(&dir.path().join(format!("{name}-started"))).await?;
    }
    tokio::time::timeout(Duration::from_secs(30), at_pause).await??;
    let (buffered, buffered_answer) = HeldCase::probe(&case.other);
    probes.send(buffered).await?;
    shutdown.send_replace(true);
    go.send(()).map_err(|()| "the worker waits in the pause")?;
    let reply = tokio::time::timeout(Duration::from_secs(30), buffered_answer).await;
    let closed = probes.is_closed();
    let active = !task.is_finished()
        && answers
            .iter_mut()
            .all(|answer| matches!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    for name in slow {
        tokio::fs::write(dir.path().join(format!("{name}-go")), "").await?;
    }
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    assert!(reply?.is_err(), "a buffered probe ends without a result");
    assert!(closed, "shutdown closes the request queue");
    assert!(active, "shutdown joins active jobs after closing the queue");
    for answer in answers {
        assert_eq!(answer.await??.outcome, TestDeliveryOutcome::Delivered);
    }
    Ok(())
}

#[tokio::test]
async fn a_shutdown_between_two_probe_starts_starts_no_further_probe() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let (first, first_answer) = HeldCase::probe(&case.held);
    let (second, second_answer) = HeldCase::probe(&case.other);
    let mut waiting = VecDeque::from([first, second]);
    let mut reservations = Reservations::new(Arc::default());
    let mut jobs = Jobs::new();
    let (shutdown, stop) = watch::channel(false);
    let seams = process::Seams {
        shutdown_after_probe_start: Some(shutdown),
        ..process::Seams::default()
    };
    process::SEAMS
        .scope(seams, async {
            start_probes(
                &case.store,
                &transports(dir.path()),
                &mut reservations,
                &mut waiting,
                &mut jobs,
                &Disables::default(),
                &stop,
            );
        })
        .await;
    assert!(waiting.is_empty(), "shutdown empties the waiting queue");
    while let Some(result) = jobs.join_next().await {
        let _ = result?;
    }
    assert_eq!(first_answer.await??.outcome, TestDeliveryOutcome::Retrying);
    assert!(!dir.path().join("h-delivered").exists());
    // Guards the per-start shutdown check.
    assert!(
        second_answer.await.is_err(),
        "a probe still waiting at shutdown ends without a result"
    );
    assert!(!dir.path().join("o-delivered").exists());
    Ok(())
}

#[tokio::test]
async fn a_ready_nudge_is_read_before_a_manual_probe() -> TestResult {
    let steps = probe_steps_with_ready_nudges(1).await?;
    let first = steps.into_iter().find(|step| *step != "nudge");
    assert_eq!(
        first,
        Some("recovery"),
        "a ready nudge starts recovery before manual admission"
    );
    Ok(())
}

async fn probe_steps_with_ready_nudges(nudges_ready: usize) -> TestResult<Vec<&'static str>> {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    case.degrade(&case.other).await?;
    let slow = ["slow-one", "slow-two"];
    let mut slot_agents = Vec::new();
    for (name, digest) in slow.into_iter().zip([83, 84]) {
        slot_agents.push(case.slow(dir.path(), name, digest).await?);
    }
    let (probes, receiver) = mpsc::channel(PROBE_QUEUE);
    let mut slot_answers = Vec::new();
    for agent in &slot_agents {
        let (probe, answer) = HeldCase::probe(agent);
        probes.send(probe).await?;
        slot_answers.push(answer);
    }
    let (paused, at_pause) = oneshot::channel();
    let (go, resume) = oneshot::channel();
    let (step_sender, steps) = std::sync::mpsc::channel();
    let seams = process::Seams {
        full_probe_wait: Some(Arc::new(std::sync::Mutex::new(Some((paused, resume))))),
        steps: Some(step_sender),
        ..process::Seams::default()
    };
    let (nudges, nudge_receiver) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(process::SEAMS.scope(
        seams,
        run(
            Arc::clone(&case.store),
            Disables::default(),
            DeliveryConfig {
                home: dir.path().to_path_buf(),
                allow_remote_https: false,
                fleet_bin: None,
            },
            Arc::default(),
            receiver,
            nudge_receiver,
            stop,
        ),
    ));
    tokio::time::timeout(Duration::from_secs(30), at_pause).await??;
    steps.try_iter().for_each(drop);
    let mut answers = Vec::new();
    for _ in 0..PROBE_SLOTS {
        let (probe, answer) = HeldCase::probe(&case.other);
        probes.send(probe).await?;
        answers.push(answer);
    }
    for _ in 0..nudges_ready {
        nudges.send(case.other.id).await?;
    }
    go.send(()).map_err(|()| "the worker waits in the pause")?;
    let replies =
        tokio::time::timeout(Duration::from_secs(10), futures::future::join_all(answers)).await;
    shutdown.send_replace(true);
    for name in slow {
        tokio::fs::write(dir.path().join(format!("{name}-go")), "").await?;
    }
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    for reply in replies? {
        let error = reply?.err().ok_or("the recovery holds its channel")?;
        assert_eq!(error.message, busy().message);
    }
    Ok(steps.try_iter().filter(|step| *step != "claims").collect())
}

#[tokio::test]
async fn a_pass_never_serves_more_than_two_nudges_whichever_arm_woke_it() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let third = case.slow(dir.path(), "third-channel", 83).await?;
    let fourth = case.slow(dir.path(), "fourth-channel", 84).await?;
    let fifth = case.slow(dir.path(), "fifth-channel", 85).await?;
    let agents = [&case.held, &case.other, &third, &fourth, &fifth];
    let (nudges, nudge_receiver) = mpsc::channel(agents.len());
    for agent in agents {
        case.degrade(agent).await?;
        nudges.send(agent.id).await?;
    }
    let (probes, receiver) = mpsc::channel(PROBE_QUEUE);
    drop(probes);
    let (step_sender, steps) = std::sync::mpsc::channel();
    let seams = process::Seams {
        cap: Some(0),
        steps: Some(step_sender),
        ..process::Seams::default()
    };
    let (_shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(process::SEAMS.scope(
        seams,
        run(
            Arc::clone(&case.store),
            Disables::default(),
            delivery_config(dir.path()),
            Arc::default(),
            receiver,
            nudge_receiver,
            stop,
        ),
    ));
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    let steps: Vec<_> = steps.try_iter().collect();
    let mut served = 0;
    for pass in steps.split(|step| *step == "claims") {
        let nudges = pass.iter().filter(|step| **step == "nudge").count();
        assert!(
            nudges <= NUDGES_PER_PASS,
            "one pass serves at most {NUDGES_PER_PASS} nudges: {steps:?}"
        );
        assert!(nudges <= 2, "one pass serves at most two nudges: {steps:?}");
        served += nudges;
    }
    assert_eq!(served, 5, "the worker serves all five nudges: {steps:?}");
    Ok(())
}

#[tokio::test]
async fn a_pass_serves_a_bounded_number_of_ready_nudges() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let third = case.slow(dir.path(), "third-channel", 83).await?;
    let agents = [&case.held, &case.other, &third];
    let (sender, mut nudges) = mpsc::channel(agents.len());
    for agent in agents {
        case.degrade(agent).await?;
        sender.send(agent.id).await?;
    }
    let (shutdown, stop) = watch::channel(false);
    let mut queue = VecDeque::new();
    serve_nudges(
        case.store.as_ref(),
        &mut nudges,
        &mut None,
        &mut queue,
        &stop,
    )
    .await;
    let claimed: Vec<_> = queue.iter().map(|probe| probe.agent.id).collect();
    assert_eq!(claimed, [case.held.id, case.other.id]);
    shutdown.send_replace(true);
    serve_nudges(
        case.store.as_ref(),
        &mut nudges,
        &mut None,
        &mut queue,
        &stop,
    )
    .await;
    assert_eq!(nudges.try_recv()?, third.id);
    assert_eq!(queue.len(), claimed.len());
    let steps = probe_steps_with_ready_nudges(2).await?;
    assert!(
        steps.starts_with(&["nudge", "nudge", "recovery", "probe"]),
        "a pass serves ready nudges before recovery starts and manual admission: {steps:?}"
    );
    Ok(())
}

/// A confirmed reap resumes the worker with no other wake, below the
/// reservation cap: the reap completion is retained and polled in the wait,
/// so the held channel's batch is delivered promptly. A seam pauses the
/// worker once before its wait, at a quiet pass with the held batch due; the
/// test releases the reap during the pause and resumes the worker only after
/// the reap seam acknowledges the ended reap. No sleep orders the steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_confirmed_reap_resumes_claims_with_no_other_wake() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let mut paused = case.paused(dir.path()).await?;
    tokio::fs::remove_file(dir.path().join("hang")).await?;
    paused.reap().await?;
    paused.resume()?;
    let released = tokio::time::Instant::now();
    let path = dir.path().join("h-delivered");
    while !tokio::fs::try_exists(&path).await? {
        if released.elapsed() > Duration::from_secs(10) {
            return Err("the held batch was not delivered after the release".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        recorded_process_gone(&dir.path().join("h.pid")).await?,
        "the held child is reaped"
    );
    paused.stop().await
}

/// When a reap frees a channel with a due batch, the next pass claims the
/// batch before it takes a queued probe of that channel: each probe queued
/// meanwhile is answered busy, and the batch is delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_freed_channel_runs_its_due_batch_before_queued_probes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let mut paused = case.paused(dir.path()).await?;
    tokio::fs::remove_file(dir.path().join("hang")).await?;
    let mut answers = Vec::new();
    for _ in 0..PROBE_SLOTS {
        let (probe, answer) = HeldCase::probe(&case.held);
        paused.probes.send(probe).await?;
        answers.push(answer);
    }
    paused.reap().await?;
    paused.resume()?;
    for answer in answers {
        let error = tokio::time::timeout(Duration::from_secs(10), answer)
            .await??
            .err()
            .ok_or("the due batch runs before a probe of its channel")?;
        assert_eq!(error.message, busy().message, "{error:?}");
    }
    wait_for_file(&dir.path().join("h-delivered")).await?;
    paused.stop().await
}

/// One scheduler pass takes at most `PROBE_SLOTS` manual probes, busy
/// answers included, and only after its claims. A probe that the wait
/// takes counts toward the next pass: with three probes of a held channel
/// queued, the steps after the wake are the claims, two probes, the next
/// pass's claims, then the third probe.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probe_taken_by_the_wait_counts_toward_the_next_pass() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    let mut paused = case.paused(dir.path()).await?;
    let mut answers = Vec::new();
    for _ in 0..=PROBE_SLOTS {
        let (probe, answer) = HeldCase::probe(&case.held);
        paused.probes.send(probe).await?;
        answers.push(answer);
    }
    paused.resume()?;
    for answer in answers {
        let error = tokio::time::timeout(Duration::from_secs(10), answer)
            .await??
            .err()
            .ok_or("a probe of the held channel never runs")?;
        assert_eq!(error.message, busy().message, "{error:?}");
    }
    let steps = paused.steps.try_iter().collect::<Vec<_>>();
    let mut taken = 0;
    for step in &steps {
        if *step == "claims" {
            taken = 0;
        } else {
            taken += 1;
            assert!(
                taken <= PROBE_SLOTS,
                "one pass takes at most {PROBE_SLOTS} probes: {steps:?}"
            );
        }
    }
    assert_eq!(
        steps.first(),
        Some(&"claims"),
        "a pass takes probes only after its claims: {steps:?}"
    );
    assert_eq!(
        steps.iter().filter(|step| **step == "probe").count(),
        PROBE_SLOTS + 1,
        "{steps:?}"
    );
    paused.reap().await?;
    paused.stop().await
}

/// Scheduler wait after a skipped head: waits one second, ends at once
/// on an inbox wake, resets when a channel is released after an empty claim,
/// and does not wait for an overdue maintenance deadline.
#[tokio::test]
async fn scheduler_wait_after_skipped_head_reset_maintenance_and_wake() -> TestResult {
    use process::WaitEvent;

    async fn next(rx: &mut mpsc::UnboundedReceiver<WaitEvent>) -> TestResult<Option<WaitEvent>> {
        Ok(tokio::time::timeout(Duration::from_secs(10), rx.recv()).await?)
    }
    let spawn = |store: &Arc<dyn Store>, dir: &Path, seams: process::Seams| {
        let (probes, receiver) = mpsc::channel(PROBE_QUEUE);
        let (nudges, nudge_receiver) = mpsc::channel(16);
        let (shutdown, stop) = watch::channel(false);
        let task = tokio::spawn(process::SEAMS.scope(
            seams,
            run(
                Arc::clone(store),
                Disables::default(),
                delivery_config(dir),
                Arc::default(),
                receiver,
                nudge_receiver,
                stop,
            ),
        ));
        (task, probes, nudges, shutdown)
    };

    // Wait after a skipped head (production 1 s default), then wake on an inbox
    // message during a long wait override so the wake depends on event order.
    {
        let dir = tempfile::tempdir()?;
        let case = HeldCase::new(dir.path()).await?;
        case.send(&case.held, &case.held_ctx).await?;
        rusqlite::Connection::open(dir.path().join("scheduler.db"))?.execute(
            "UPDATE delivery_channels SET data='{not json' WHERE id=?",
            rusqlite::params![case.held.delivery_channels[0].id],
        )?;
        let (wait_tx, mut wait_rx) = mpsc::unbounded_channel();
        let seams = process::Seams {
            waits: Some(wait_tx),
            ..Default::default()
        };
        let (task, _probes, _nudges, shutdown) = spawn(&case.store, dir.path(), seams);
        assert_eq!(
            next(&mut wait_rx).await?,
            Some(WaitEvent::Delay(Duration::from_secs(1)))
        );
        assert_eq!(next(&mut wait_rx).await?, Some(WaitEvent::Wake("sleep")));
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), task).await??;

        let long_wait = Duration::from_hours(8760);
        let (wait_tx, mut wait_rx) = mpsc::unbounded_channel();
        let seams = process::Seams {
            waits: Some(wait_tx),
            skipped_wait: Some(long_wait),
            ..Default::default()
        };
        let (task, _probes, _nudges, shutdown) = spawn(&case.store, dir.path(), seams);
        assert_eq!(next(&mut wait_rx).await?, Some(WaitEvent::Delay(long_wait)));
        case.send(&case.other, &case.other_ctx).await?;
        assert_eq!(next(&mut wait_rx).await?, Some(WaitEvent::Wake("inbox")));
        wait_for_file(&dir.path().join("o-delivered")).await?;
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), task).await??;
    }

    // A channel released after an empty claim clears the skipped-head wait.
    {
        let dir = tempfile::tempdir()?;
        let case = HeldCase::new(dir.path()).await?;
        case.send(&case.held, &case.held_ctx).await?;
        let mut channels: Vec<String> = (0..MAX_JOIN_RESTARTS)
            .map(|i| format!("dummy-{i}"))
            .collect();
        channels.push(case.held.delivery_channels[0].id.clone());
        let (wait_tx, mut wait_rx) = mpsc::unbounded_channel();
        let seams = process::Seams {
            scheduler: Some(SchedulerSeed::release_each_pass(channels)),
            waits: Some(wait_tx),
            ..Default::default()
        };
        let (task, _probes, _nudges, shutdown) = spawn(&case.store, dir.path(), seams);
        assert_eq!(
            next(&mut wait_rx).await?,
            Some(WaitEvent::Delay(Duration::ZERO))
        );
        wait_for_file(&dir.path().join("h-delivered")).await?;
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), task).await??;
    }

    // An overdue maintenance pass does not take the one-second wait.
    {
        let dir = tempfile::tempdir()?;
        let store = empty_store(dir.path()).await?;
        let (wait_tx, mut wait_rx) = mpsc::unbounded_channel();
        let seams = process::Seams {
            waits: Some(wait_tx),
            maintenance_interval_ms: Some(0),
            ..Default::default()
        };
        let (task, _probes, _nudges, shutdown) = spawn(&store, dir.path(), seams);
        let events = [
            next(&mut wait_rx).await?,
            next(&mut wait_rx).await?,
            next(&mut wait_rx).await?,
        ];
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), task).await??;
        assert_eq!(
            events,
            [
                Some(WaitEvent::Delay(Duration::ZERO)),
                Some(WaitEvent::Wake("sleep")),
                Some(WaitEvent::Delay(Duration::ZERO)),
            ]
        );
    }

    Ok(())
}

/// Redaction refresh rejects any stored batch envelope whose attempt, channel,
/// batch key, or recipient disagrees with the claimed batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redaction_refresh_refuses_a_mismatched_envelope() -> TestResult {
    for kind in [
        "attempt",
        "payload_recipient",
        "batch_agent",
        "channel",
        "key",
    ] {
        let dir = tempfile::tempdir()?;
        let case = HeldCase::new(dir.path()).await?;
        case.send(&case.held, &case.held_ctx).await?;
        let batch = case
            .store
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("claimed")?;
        let sql = match kind {
            "attempt" => "UPDATE deliveries SET batch_data=json_set(batch_data,'$.attempt',9) WHERE batch_key=?".to_owned(),
            "payload_recipient" => format!("UPDATE deliveries SET batch_data=json_set(batch_data,'$.payload.agent.id','{}') WHERE batch_key=?", case.other.id),
            "batch_agent" => format!("UPDATE deliveries SET batch_data=json_set(batch_data,'$.agent.id','{}') WHERE batch_key=?", case.other.id),
            "channel" => format!("UPDATE deliveries SET batch_data=json_set(batch_data,'$.channel.id','{}') WHERE batch_key=?", case.other.delivery_channels[0].id),
            _ => "UPDATE deliveries SET batch_data=json_set(batch_data,'$.key','batch_other') WHERE batch_key=?".to_owned(),
        };
        rusqlite::Connection::open(dir.path().join("scheduler.db"))?
            .execute(&sql, rusqlite::params![batch.key])?;
        let stale_gen = case.store.redaction_generation().finished.wrapping_add(1);
        let epochs = Disables::default().watch(batch.agent.id, inactive_shutdown());
        let t = transports(dir.path());
        let overdue = deliver_batch(
            Arc::clone(&case.store),
            ExecChannel::real(),
            t.webhook,
            t.fleet,
            batch,
            stale_gen,
            epochs,
            None,
        )
        .await;
        assert!(overdue.is_none(), "{kind}");
        assert!(!dir.path().join("h-delivered").exists(), "{kind}");
    }
    Ok(())
}

/// Redaction refresh adopts and sends a stored batch envelope whose channel,
/// batch key, attempt, and recipient match the claimed batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redaction_refresh_adopts_a_matching_envelope() -> TestResult {
    let dir = tempfile::tempdir()?;
    let case = HeldCase::new(dir.path()).await?;
    tokio::fs::write(dir.path().join("save-payload"), b"").await?;
    case.send(&case.held, &case.held_ctx).await?;
    let mut batch = case
        .store
        .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("claimed")?;
    batch.payload.session = "kept-session".to_owned();
    rusqlite::Connection::open(dir.path().join("scheduler.db"))?.execute(
        "UPDATE deliveries SET batch_data=json_set(batch_data,'$.payload.unread',77) WHERE batch_key=?",
        rusqlite::params![batch.key],
    )?;
    let stale_gen = case.store.redaction_generation().finished.wrapping_add(1);
    let epochs = Disables::default().watch(batch.agent.id, inactive_shutdown());
    let t = transports(dir.path());
    let overdue = deliver_batch(
        Arc::clone(&case.store),
        ExecChannel::real(),
        t.webhook,
        t.fleet,
        batch,
        stale_gen,
        epochs,
        None,
    )
    .await;
    assert!(overdue.is_none());
    assert!(
        dir.path().join("h-delivered").exists(),
        "matching refreshed envelope must be delivered"
    );
    let sent: DeliveryPayload =
        serde_json::from_slice(&tokio::fs::read(dir.path().join("h-payload")).await?)?;
    assert_eq!(sent.unread, 77, "refreshed stored payload must be adopted");
    assert_eq!(sent.session, "kept-session", "repoint session must be kept");
    Ok(())
}
