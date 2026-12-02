use super::channels::{checked_addresses, signature, webhook_body};
use super::*;
use board_core::{AgentName, DeliveryContent, FleetSessionState, WebhookFormat};
use std::{os::unix::fs::PermissionsExt, path::Path};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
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
async fn script(path: &Path, source: &str) -> TestResult {
    tokio::fs::write(path, source).await?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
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
    let mut payload = DeliveryPayload::test(agent.clone(), DeliveryContent::Notice);
    payload.session = "session_123".to_owned();
    let channel = registration(
        serde_json::json!({"kind":"exec","argv":[path,output,"{agent}","{count}","{session}"],"timeout_secs":30}),
    );
    assert_eq!(
        ExecChannel
            .deliver(&channel, "test-channel", &agent, &payload, "key")
            .await,
        Attempt::Delivered
    );
    let recorded: serde_json::Value = serde_json::from_slice(&tokio::fs::read(&output).await?)?;
    assert_eq!(recorded, serde_json::to_value(&payload)?);
    let args = tokio::fs::read_to_string(format!("{}.args", output.display())).await?;
    assert_eq!(
        args,
        format!("delivery-test\n{}\nsession_123\n", payload.unread)
    );
    let env = tokio::fs::read_to_string(format!("{}.env", output.display())).await?;
    for line in env.lines() {
        let name = line.split('=').next().ok_or("env name")?;
        assert!(
            matches!(
                name,
                "HOME" | "PATH" | "PWD" | "SHLVL" | "_" | "__CF_USER_TEXT_ENCODING"
            ),
            "unexpected env name {name}"
        );
    }
    for code in [75, 1] {
        script(&path, &format!("#!/bin/sh\nexit {code}\n")).await?;
        assert!(matches!(
            ExecChannel
                .deliver(&channel, "test-channel", &agent, &payload, "key")
                .await,
            Attempt::Retry { .. }
        ));
    }
    Ok(())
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
    // A killed orphan can briefly remain a zombie, which is no longer running.
    let status = tokio::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .await?;
    let state = String::from_utf8_lossy(&status.stdout);
    assert!(
        state.trim().is_empty() || state.trim().starts_with('Z'),
        "grandchild survived: {state}"
    );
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
printf '%s\n' "$*" >> "$FLEET_HOME/argv"
state=$(/bin/cat "$FLEET_HOME/state")
if [ "$3" = show ]; then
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
            .args(["--json", "session", "show", "ses_warm_up"])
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

async fn repoint_worker_case(
    current_worktree: &str,
    pending_worktree: &str,
    current_project: &str,
    pending_project: &str,
    wait_then_retry: bool,
) -> TestResult<(Vec<String>, board_core::DeliveryChannel)> {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, Store, WriteCtx};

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

    let db_path = dir.path().join("repoint.db");
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let now = Timestamp::now();
    let digest = TokenDigest::new([92; 32]);
    let channel_registration = registration(serde_json::json!({
        "kind":"fleet",
        "session":"ses_current",
        "fleet_home":dir.path(),
        "wake":["idle"]
    }));
    let agent = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now,
                idempotency: None,
                surface: None,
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
    let fleet = Arc::new(fake_fleet(dir.path()).await?);
    deliver_batch(
        Arc::clone(&store),
        WebhookChannel {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
        },
        fleet,
        Arc::new(Mutex::new(())),
        batch,
        store.redaction_generation().finished,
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
            WebhookChannel {
                home: dir.path().to_path_buf(),
                allow_remote_https: false,
            },
            Arc::new(fake_fleet(dir.path()).await?),
            Arc::new(Mutex::new(())),
            retry,
            store.redaction_generation().finished,
            None,
        )
        .await;
    }
    let updated = store
        .get_agent(&board_core::AgentLookup::Id(agent.id))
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
async fn worker_refuses_other_worktree_and_keeps_sending_to_current_session() -> TestResult {
    let (args, channel) = repoint_worker_case(
        "worktree-one",
        "worktree-two",
        "project-one",
        "project-one",
        false,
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
        .collect();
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
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_fleet_falls_back_to_show_then_send_and_is_remembered() -> TestResult {
    use FleetSessionState::{Idle, Parked, Stopped};
    for old in ["5", "2"] {
        let dir = tempfile::tempdir()?;
        let fleet = fake_fleet(dir.path()).await?;
        tokio::fs::write(dir.path().join("old"), old).await?;
        // First attempt: the guarded send is refused, then show and send.
        let (result, args, sent) = fleet_attempt(&fleet, dir.path(), "idle", None).await?;
        assert_eq!(result, Attempt::Delivered, "exit {old}");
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
        dir.path().join("refusal"),
        r#"{"code":"unsupported_feature","message":"send_turn.options","details":{"feature":"steer_mid_turn"}}"#,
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

/// A stop with no drain (a crash or a kill) leaves a batch in flight: the
/// next start cuts it, never sends it again, and leaves its messages unread.
/// A probe still runs, and shutdown waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_cuts_the_batch_in_flight_then_completes_probe_and_shutdown() -> TestResult {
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
    let start = store.inbox_head(agent.id).await?;
    store.close().await?;
    // The daemon stops with the batch in flight and no drain: at the next
    // start the batch is cut (part of it may have gone out), and its
    // messages stay unread.
    let reopened: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path)).await??,
    );
    for message in &frozen.payload.message_ids {
        assert_eq!(
            reopened.delivery_cuts(*message).await?.len(),
            1,
            "the restart did not cut the batch in flight"
        );
    }
    let failed = reopened
        .inbox_after(agent.id, &start, 100)
        .await?
        .iter()
        .filter(|event| {
            matches!(
                &event.body,
                board_core::InboxEventBody::DeliveryFailed { batch, .. } if *batch == key
            )
        })
        .count();
    assert_eq!(failed, 1);
    assert!(
        reopened
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .is_none(),
        "the restart handed out a batch that may have gone out in part"
    );
    let (sender, probes) = mpsc::channel(32);
    let (_nudge_sender, nudges) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&reopened),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        },
        probes,
        nudges,
        stop,
    ));
    // A probe still runs on the channel, and shutdown does not abandon an
    // accepted probe. It is the one request the server gets: the cut batch
    // is never sent.
    let channel = reopened
        .get_agent(&board_core::AgentLookup::Id(agent.id))
        .await?
        .delivery_channels
        .remove(0);
    let (reply, receive) = oneshot::channel();
    sender
        .send(Probe {
            requester: board_core::ActorRef::LocalAdmin,
            deadline: tokio::time::Instant::now() + super::PROBE_DEADLINE,
            agent: AgentRef::from(&agent),
            channel,
            session: String::new(),
            fleet_bin: None,
            reply,
        })
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(30), receive).await??;
    assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
    let request = tokio::time::timeout(Duration::from_secs(30), receiver).await??;
    let request = String::from_utf8(request)?;
    assert!(
        !request
            .to_lowercase()
            .contains(&format!("idempotency-key: {key}")),
        "the cut batch was sent after the restart"
    );
    assert!(!request.contains("untrusted text"));
    assert!(!request.contains(&mention_message_id.to_string()));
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

/// A graceful stop (the shutdown watch that SIGTERM and `board daemon stop`
/// set) drains first: the worker claims nothing more and waits for the
/// attempt in flight, which finishes as delivered, so the next start has
/// nothing to cut. The receiver is a local webhook that holds its response;
/// the test spawns no process and sends no signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_graceful_stop_drains_the_attempt_in_flight() -> TestResult {
    use board_core::{ActorRef, AgentKind, MessageBody, NewAgent, TokenDigest};
    use board_store::{SendMessage, WriteCtx};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("drain.db");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://localhost:{}/drain", listener.local_addr()?.port());
    let (got, request_in) = oneshot::channel::<()>();
    let (respond, release) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let n = socket.read(&mut buffer).await?;
            if n == 0 {
                return Err("the request ended early".into());
            }
            request.extend_from_slice(&buffer[..n]);
            if let Some(end) = request.windows(4).position(|value| value == b"\r\n\r\n") {
                let length = String::from_utf8_lossy(&request[..end])
                    .to_lowercase()
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let _ = got.send(());
        let _ = release.await;
        socket
            .write_all(b"HTTP/1.1 204 Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        TestResult::Ok(())
    });
    let db_path = path.clone();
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
    };
    let digest = TokenDigest::new([93; 32]);
    let agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("drain-recipient")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![registration(
                    serde_json::json!({"kind":"webhook","url":url,"timeout_secs":20}),
                )],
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
    };
    let sent = store
        .send_message(
            &ctx,
            SendMessage {
                recipients: vec![agent.id],
                subject: None,
                body: MessageBody::parse("drain fixture")?,
                reference: None,
                urgent: false,
            },
        )
        .await?
        .value
        .ids;
    let (_probe_sender, probes) = mpsc::channel(4);
    let (_nudge_sender, nudges) = mpsc::channel(4);
    let (shutdown, stop) = watch::channel(false);
    let mut task = tokio::spawn(run(
        Arc::clone(&store),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        },
        probes,
        nudges,
        stop,
    ));
    // The attempt is in flight: the receiver has the request and holds its
    // response. The stop comes now.
    tokio::time::timeout(Duration::from_secs(30), request_in).await??;
    assert_eq!(store.delivery_counts().await?.get("in_flight"), Some(&1));
    shutdown.send_replace(true);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut task)
            .await
            .is_err(),
        "the worker stopped before the attempt in flight finished"
    );
    let _ = respond.send(());
    tokio::time::timeout(Duration::from_secs(30), task).await??;
    tokio::time::timeout(Duration::from_secs(30), server).await???;
    let counts = store.delivery_counts().await?;
    assert_eq!(counts.get("delivered"), Some(&1));
    assert!(!counts.contains_key("in_flight"));
    let start = store.inbox_head(agent.id).await?;
    drop(store);
    Arc::try_unwrap(concrete)
        .map_err(|_| "the store is still in use")?
        .close()
        .await?;
    // The next start finds nothing in flight, so it cuts nothing.
    let reopened =
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path)).await??;
    for &message in &sent {
        assert_eq!(
            reopened.delivery_cuts(message).await?,
            [] as [board_store::DeliveryCut; 0]
        );
    }
    let events = reopened.inbox_after(agent.id, &start, 100).await?.len();
    assert_eq!(events, 0, "the next start wrote an inbox event");
    assert!(
        reopened
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .is_none()
    );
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
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: Some(fleet_bin.clone()),
        },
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
            },
            recipient.id,
            channel_id,
            "ses_replacement".to_owned(),
        )
        .await?;
    tokio::fs::write(dir.path().join("fail-old"), "1").await?;

    let (_probe_sender, probes) = mpsc::channel(32);
    let (nudge_sender, nudges) = mpsc::channel(16);
    let (shutdown, stop) = watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&store),
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: Some(fleet_bin),
        },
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
        DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        },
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
    let result = tokio::time::timeout(Duration::from_secs(30), stale_reply).await??;
    assert_eq!(result.outcome, TestDeliveryOutcome::Dead);
    assert!(!dir.path().join("probe-ran").exists(), "a stale probe ran");
    // A probe whose requester will stop waiting before an attempt could
    // finish is answered without running.
    // The deadline leaves room for the channel's 30 s timeout but not for the
    // whole attempt's backstop (timeout plus drain and margin).
    let (mut late, late_reply) = probe(ActorRef::LocalAdmin);
    late.deadline = tokio::time::Instant::now() + Duration::from_millis(30_500);
    sender.send(late).await?;
    let result = tokio::time::timeout(Duration::from_secs(30), late_reply).await??;
    assert_eq!(result.outcome, TestDeliveryOutcome::Retrying);
    assert!(
        !dir.path().join("probe-ran").exists(),
        "a probe ran past its deadline"
    );
    // More slow probes than the worker has delivery slots: they fill the
    // probe slots and queue, and another agent's delivery still goes out.
    // Twice the slot count fills every slot and queues as many again; each
    // probe sleeps 1 s, so more would only lengthen the test.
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
    for reply in replies {
        let result = tokio::time::timeout(Duration::from_secs(60), reply).await??;
        assert_eq!(result.outcome, TestDeliveryOutcome::Delivered);
    }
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
/// channel checks the generation again right before the `send` and sends
/// nothing. The refused guarded send before `show` already took the whole
/// payload, so the stop is a cut, not a reload that sends it again. A
/// scripted runner replaces the `fleet` commands, so the test spawns no
/// process and sends no signal: it holds `show` while the delete commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_during_the_older_fleet_show_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::DuringTheFleetShow).await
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
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStart).await
}

/// G4b, with the child alive past its deadline: the run found the payload
/// stale before its first byte, and the timeout keeps that outcome, so the
/// worker reloads at once instead of counting a failed attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_payload_stale_before_a_timeout_is_reloaded() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStartThenTimeout).await
}

/// H3: a process takes its payload from a full pipe in
/// parts, so a write waits between them. A delete that commits during that
/// wait must not see the rest of its text written: the production stdin
/// driver checks the generation again before each write, stops and closes
/// stdin. The child got part of the prompt and can have sent it, so the run
/// is not retried as stale: no second, duplicate prompt. The scripted
/// runner writes to a bounded in-memory pipe that the test reads; no
/// process is spawned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_stdin_stops_when_a_delete_commits_mid_payload() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MidStdinWrite).await
}

/// A cut payload on an older fleet: the guarded send takes part of the
/// prompt, the delete commits, and the child then refuses the guarded-send
/// flags (an ordinary failure, which a normal retry would send again). The
/// attempt is cut whatever the child did: it never goes on to `session
/// show` and a fallback send, the store records a cut for each message on
/// the channel, and the batch is dead, so no later claim sends it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_payload_is_recorded_and_never_sent_again() -> TestResult {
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

/// The first attempt is stale (no byte went), and the receiver repoints its
/// fleet channel during the retry's channel lookup, which cancels the batch
/// in flight and leaves its rows to the attempt's finish. The worker stops
/// before the send, and its early return finishes the attempt: the message
/// goes back to the channel at once, not after the maintenance backstop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repoint_during_an_attempt_rearms_at_once_on_the_early_return() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AfterTheFleetStartThenRepoint).await
}

/// The lease of an attempt runs out while the attempt is past its check,
/// before it writes the payload: the maintenance pass cuts the batch (it
/// may have gone out in part), which stops the attempt at its last check
/// before the send. It sends nothing, and no later claim sends the batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reclaim_cut_stops_the_attempt_before_its_send() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AReclaimCutAfterTheFleetStart).await
}

/// A cut on another agent's channel raises the store-wide redaction
/// generation while this batch's payload goes to stdin, so its write stops
/// part way. Part of the payload went out, so the attempt is cut whatever
/// raised the generation: a cut is recorded for its messages, and the
/// payload is never sent again on the channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrelated_rise_mid_payload_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MidStdinWriteDuringAnUnrelatedCut).await
}

/// A cut attempt whose Cut finish fails (the database is locked) is not
/// left to the lease: the worker tries the finish again. While that finish
/// is still not durable, the maintenance pass reclaims the lease and cuts
/// the batch, so the store hands nothing out, and the late finish changes
/// nothing. The payload goes out once, in part, and never again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_cut_finish_is_retried_and_the_batch_is_never_handed_out() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MidStdinWriteThenTheCutFinishFails).await
}

/// The batch is cut (its lease reclaimed) between the worker's first claim
/// check and its first payload reload: the reload checks the claim again,
/// and the worker sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_after_the_claim_check_stops_the_first_reload() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AReclaimCutAfterTheClaimCheck).await
}

/// Each payload reload checks the claim again: a delete makes the worker
/// reload (its claim is still current), and the batch is cut before the
/// next reload, which then finds the claim gone and sends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_payload_reload_checks_the_claim_again() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AReclaimCutAfterTheFirstReload).await
}

/// The guarded send takes the whole payload and its harness refuses to
/// steer (exit 5), and a delete commits before the send without steering:
/// the first send already took the payload, so the stop is a cut, never a
/// stale reload that sends it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_a_refused_steering_send_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::NoSteeringRefusalThenADelete).await
}

/// The guarded send takes part of the payload, then its reader closes and
/// it exits as an older fleet (exit 2): the exit status does not show that
/// the payload went in full, so the attempt is a cut, not an older-fleet
/// fallback that sends it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_stdin_before_an_older_fleet_refusal_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::PartialStdinThenAnOlderFleet).await
}

/// The payload's first bytes go out, a delete stops the rest (a known cut),
/// and the attempt then runs into its timeout while the child is still
/// there: the cut stays a cut, never a retry that sends the payload again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_known_cut_stays_a_cut_when_the_attempt_times_out() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::MidStdinWriteThenTheAttemptTimesOut).await
}

/// The send without steering (after a steering refusal) takes part of the
/// payload, its stdin closes early, and it exits 5: as for the guarded
/// send, the exit status does not show what it got, so the attempt is a
/// cut, not a retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partial_stdin_before_a_fallback_refusal_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::NoSteeringThenAPartialFallback).await
}

/// A store error before the first byte (the database is locked when the
/// worker renews its lease): nothing went out, so the attempt ends as
/// unsent and the batch goes back for a later attempt, which delivers it
/// once. It is not left to the maintenance pass, which would cut it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_error_before_the_first_byte_sends_the_batch_later() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::AStoreErrorBeforeTheFirstByte).await
}

/// The guarded send takes part of the payload, its reader closes, and it
/// exits 0: the exit status does not show that fleet got the whole payload,
/// so the attempt is a cut, never a delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_guarded_send_that_exits_zero_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::PartialStdinThenExitZero).await
}

/// The guarded send takes part of the payload, its reader closes, and it
/// exits 1 (a failure that is not a refusal): part of the payload went out,
/// so the attempt is a cut, never a retry that sends it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_guarded_send_that_fails_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::PartialStdinThenAFailureExit).await
}

/// As above, for the send without steering after a steering refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_send_without_steering_that_exits_zero_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::NoSteeringThenAPartialFallbackExitsZero).await
}

/// As above, for an older fleet's plain send after `session show`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_older_fleet_send_that_exits_zero_is_a_cut() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::PartialStdinOnTheOlderFallbackExitsZero).await
}

/// A send took the whole payload and was refused (no steering); a delete
/// then stops the send without steering before its first byte, and that
/// command does not end: the attempt timeout ends the run. The payload went
/// out once, so the stop is a cut also when the timeout ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_an_earlier_send_stays_a_cut_at_the_attempt_timeout() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::NoSteeringThenAStaleFallbackTimesOut).await
}

/// The worker renews its lease after the repoint check, which can take two
/// `fleet session show` calls: the maintenance pass then does not cut a batch
/// that sent nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lease_is_renewed_after_the_repoint_check() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::ASlowRepointCheck).await
}

/// The worker returns before its send while its claim is still current, and
/// a repoint commits while that unsent finish runs (a test hold between the
/// start of the finish and its store write). The repoint is honored: the
/// message goes back to the channel at once, and only once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repoint_during_an_unsent_finish_rearms_at_once() -> TestResult {
    delete_across_a_claimed_batch(DeleteAt::RepointDuringAnUnsentFinish).await
}

/// An exec relay, with the stdin driver that every process run uses: a child
/// that takes part of its input is a cut whatever its exit status (0 or a
/// failure), and one that takes none of it and exits 0 is no delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_stdin_write_is_a_cut_whatever_the_exit_status() -> TestResult {
    use std::os::unix::process::ExitStatusExt as _;
    let bytes = [b'x'; 4 * PIPE_BYTES];
    for (takes, code) in [(PIPE_BYTES, 0), (0, 0), (PIPE_BYTES, 1)] {
        let (stdin, mut child) = tokio::io::duplex(PIPE_BYTES);
        let mut reader = Some(tokio::spawn(async move {
            let mut part = vec![0; takes];
            child.read_exact(&mut part).await?;
            // The child closes its stdin: the rest of the write fails.
            drop(child);
            std::io::Result::Ok(())
        }));
        if takes == 0
            && let Some(reader) = reader.take()
        {
            // The child takes nothing: its stdin is closed before the write.
            reader.await??;
        }
        let progress = process::Progress::new();
        let current = || true;
        let exit = std::future::ready(Ok(std::process::ExitStatus::from_raw(code << 8)));
        let deadline = std::pin::pin!(std::future::pending::<()>());
        let (exited, feed) = process::drive(
            stdin,
            process::Input::checked(&bytes, &current, &progress),
            exit,
            deadline,
        )
        .await;
        if let Some(reader) = reader {
            reader.await??;
        }
        let ran = process::settle(
            feed,
            match exited {
                Some(Ok(status)) => Ok(process::ProcessOutput {
                    code: status.code(),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    input_complete: true,
                    short: false,
                }),
                _ => Err(process::RunError::Spawn),
            },
        );
        let attempt = super::channels::exec_outcome(ran);
        assert!(
            !matches!(attempt, Ok(Attempt::Delivered)),
            "a child that took {takes} of {} bytes and exited {code} was a delivery",
            bytes.len()
        );
        if takes > 0 {
            assert!(
                matches!(attempt, Ok(Attempt::Cut)),
                "a short write that exited {code} was not a cut"
            );
        }
    }
    Ok(())
}

/// Where the delete commits in a claimed batch's delivery.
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
    /// As `AfterTheFleetStart`, and that `send` child never exits.
    AfterTheFleetStartThenTimeout,
    /// While the fleet `send` writes its payload to a full pipe.
    MidStdinWrite,
    /// As `MidStdinWrite`, and that `send` then exits as an older fleet.
    MidStdinWriteOnAnOlderFleet,
    /// As `AfterTheFleetStart`, and the receiver's channel is removed too.
    AfterTheFleetStartThenCancel,
    /// As `AfterTheFleetStart`, and the receiver marks the message read
    /// during the retry's channel lookup.
    AfterTheFleetStartThenMarkRead,
    /// As `AfterTheFleetStart`, and the receiver repoints its channel during
    /// the retry's channel lookup.
    AfterTheFleetStartThenRepoint,
    /// No delete: the maintenance pass reclaims the lease after the fleet
    /// channel's check, before the write.
    AReclaimCutAfterTheFleetStart,
    /// No delete: as `MidStdinWrite`, and a batch of another agent's channel
    /// finishes cut while the write waits.
    MidStdinWriteDuringAnUnrelatedCut,
    /// No send: the worker's unsent finish runs on a current claim, and a
    /// repoint commits during it.
    RepointDuringAnUnsentFinish,
    /// As `MidStdinWrite`, with the database locked while the attempt
    /// finishes as Cut, so that first finish fails.
    MidStdinWriteThenTheCutFinishFails,
    /// No delete: the maintenance pass reclaims the lease right after the
    /// worker's first claim check.
    AReclaimCutAfterTheClaimCheck,
    /// A delete right after the first claim check, then the reclaim right
    /// after the first reload.
    AReclaimCutAfterTheFirstReload,
    /// The guarded send takes the payload and its harness refuses to steer;
    /// the delete commits before the send without steering.
    NoSteeringRefusalThenADelete,
    /// No delete: the guarded send takes part of the payload, its reader
    /// closes, and it exits as an older fleet.
    PartialStdinThenAnOlderFleet,
    /// As `MidStdinWrite`, and that `send` then never ends: the attempt's
    /// timeout ends it.
    MidStdinWriteThenTheAttemptTimesOut,
    /// No delete: the guarded send is refused as a harness that cannot steer,
    /// and the send without steering takes part of the payload, its reader
    /// closes, and it exits 5.
    NoSteeringThenAPartialFallback,
    /// No delete: the database is locked when the worker starts, so its
    /// first store write fails before any byte goes out.
    AStoreErrorBeforeTheFirstByte,
    /// No delete: the guarded send takes part of the payload, its reader
    /// closes, and it exits 0.
    PartialStdinThenExitZero,
    /// As `PartialStdinThenExitZero`, and it exits 1.
    PartialStdinThenAFailureExit,
    /// No delete: as `NoSteeringThenAPartialFallback`, and the send without
    /// steering exits 0.
    NoSteeringThenAPartialFallbackExitsZero,
    /// No delete: an older fleet refuses the guarded send, and its plain send
    /// after `session show` takes part of the payload, its reader closes, and
    /// it exits 0.
    PartialStdinOnTheOlderFallbackExitsZero,
    /// The guarded send takes the payload and its harness refuses to steer;
    /// the delete commits after the send without steering starts, before its
    /// first byte, and that send never ends.
    NoSteeringThenAStaleFallbackTimesOut,
    /// No delete: the worker holds after its repoint check, then goes on.
    ASlowRepointCheck,
}

impl DeleteAt {
    const fn fleet(self) -> bool {
        matches!(
            self,
            Self::DuringTheFleetShow
                | Self::AfterTheFleetStart
                | Self::AfterTheFleetStartThenTimeout
                | Self::MidStdinWrite
                | Self::MidStdinWriteOnAnOlderFleet
                | Self::AfterTheFleetStartThenCancel
                | Self::AfterTheFleetStartThenMarkRead
                | Self::AfterTheFleetStartThenRepoint
                | Self::AReclaimCutAfterTheFleetStart
                | Self::MidStdinWriteDuringAnUnrelatedCut
                | Self::RepointDuringAnUnsentFinish
                | Self::MidStdinWriteThenTheCutFinishFails
                | Self::AReclaimCutAfterTheClaimCheck
                | Self::AReclaimCutAfterTheFirstReload
                | Self::NoSteeringRefusalThenADelete
                | Self::PartialStdinThenAnOlderFleet
                | Self::MidStdinWriteThenTheAttemptTimesOut
                | Self::NoSteeringThenAPartialFallback
                | Self::AStoreErrorBeforeTheFirstByte
                | Self::PartialStdinThenExitZero
                | Self::PartialStdinThenAFailureExit
                | Self::NoSteeringThenAPartialFallbackExitsZero
                | Self::PartialStdinOnTheOlderFallbackExitsZero
                | Self::NoSteeringThenAStaleFallbackTimesOut
                | Self::ASlowRepointCheck
        )
    }

    const fn mid_stdin(self) -> bool {
        matches!(
            self,
            Self::MidStdinWrite
                | Self::MidStdinWriteOnAnOlderFleet
                | Self::MidStdinWriteDuringAnUnrelatedCut
                | Self::MidStdinWriteThenTheCutFinishFails
                | Self::PartialStdinThenAnOlderFleet
                | Self::MidStdinWriteThenTheAttemptTimesOut
                | Self::NoSteeringThenAPartialFallback
                | Self::PartialStdinThenExitZero
                | Self::PartialStdinThenAFailureExit
                | Self::NoSteeringThenAPartialFallbackExitsZero
                | Self::PartialStdinOnTheOlderFallbackExitsZero
        )
    }

    /// The reader of the given pipe closes after the first bytes (a broken
    /// pipe for the writer), with no delete.
    const fn reader_closes(self) -> bool {
        matches!(
            self,
            Self::PartialStdinThenAnOlderFleet
                | Self::NoSteeringThenAPartialFallback
                | Self::PartialStdinThenExitZero
                | Self::PartialStdinThenAFailureExit
                | Self::NoSteeringThenAPartialFallbackExitsZero
                | Self::PartialStdinOnTheOlderFallbackExitsZero
        )
    }

    /// The guarded send takes the whole payload and its harness refuses to
    /// steer.
    const fn refuse_steering(self) -> bool {
        matches!(
            self,
            Self::NoSteeringRefusalThenADelete
                | Self::NoSteeringThenAPartialFallback
                | Self::NoSteeringThenAPartialFallbackExitsZero
                | Self::NoSteeringThenAStaleFallbackTimesOut
        )
    }

    /// The attempt ends as a cut: nothing is sent after the part that went,
    /// each message has a cut on the channel, and no later claim takes it.
    const fn cut(self) -> bool {
        matches!(
            self,
            Self::DuringTheFleetShow
                | Self::MidStdinWrite
                | Self::MidStdinWriteOnAnOlderFleet
                | Self::MidStdinWriteThenTheCutFinishFails
                | Self::AReclaimCutAfterTheFleetStart
                | Self::AReclaimCutAfterTheClaimCheck
                | Self::AReclaimCutAfterTheFirstReload
                | Self::NoSteeringRefusalThenADelete
                | Self::PartialStdinThenAnOlderFleet
                | Self::MidStdinWriteThenTheAttemptTimesOut
                | Self::NoSteeringThenAPartialFallback
                | Self::PartialStdinThenExitZero
                | Self::PartialStdinThenAFailureExit
                | Self::NoSteeringThenAPartialFallbackExitsZero
                | Self::PartialStdinOnTheOlderFallbackExitsZero
                | Self::NoSteeringThenAStaleFallbackTimesOut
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
#[derive(Debug)]
struct ScriptedFleet {
    old: bool,
    /// When set, the first command writes its input here, a bounded pipe
    /// that the test reads, and exits when its input is done: 0, or 2 (an
    /// older CLI's refusal) on an older fleet.
    pipe: std::sync::Mutex<Option<tokio::io::DuplexStream>>,
    /// When set, the first command's child never exits, and its deadline
    /// comes at once (a timeout, with no process).
    hang: std::sync::atomic::AtomicBool,
    /// When set, the command that takes the given pipe never exits and its
    /// own deadline never comes.
    stall: std::sync::atomic::AtomicBool,
    inside_show: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    leave_show: Mutex<Option<oneshot::Receiver<()>>>,
    /// When set, a `send --steer` takes its whole input, waits until the
    /// test lets it go, and exits 5 as a harness that cannot steer.
    refuse_steering: bool,
    inside_send: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    leave_send: Mutex<Option<oneshot::Receiver<()>>>,
    /// When set, the command that takes the given pipe exits with this code,
    /// also on an older fleet or after a steering refusal.
    exit: Option<i32>,
    /// When set (on an older fleet), the given pipe goes to the plain `send`
    /// after `session show`, not to the guarded send.
    pipe_to_the_fallback: bool,
    /// When set, the command that takes the given pipe reports here and
    /// waits until the test lets it go, before its first write.
    before_write: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    leave_write: Mutex<Option<oneshot::Receiver<()>>>,
    /// The arguments of each command, in order.
    commands: std::sync::Mutex<Vec<Vec<String>>>,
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
        if let Ok(mut commands) = self.commands.lock() {
            commands.push(args.clone());
        }
        // A refused steering send takes its input from its own pipe, so the
        // given pipe goes to the send after it; so do an older fleet's guarded
        // send and its `session show` when the pipe is for the fallback.
        let has = |flag: &str| args.iter().any(|arg| arg == flag);
        let given = if (self.refuse_steering && has("--steer"))
            || (self.pipe_to_the_fallback && (has("--if-state") || has("show")))
        {
            None
        } else {
            self.pipe.lock().ok().and_then(|mut pipe| pipe.take())
        };
        let status = match (given.is_some(), self.exit, self.old, self.refuse_steering) {
            (true, Some(code), _, _) => code << 8,
            (true, None, true, _) => 2 << 8,
            (true, None, false, true) => 5 << 8,
            _ => 0,
        };
        let inside = given
            .is_some()
            .then(|| {
                self.before_write
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
            })
            .flatten();
        if let Some(inside) = inside {
            let _ = inside.send(());
            let leave = self.leave_write.lock().await.take();
            if let Some(leave) = leave {
                let _ = leave.await;
            }
        }
        let stall = given.is_some() && self.stall.load(std::sync::atomic::Ordering::SeqCst);
        let (stdin, own) = if let Some(pipe) = given {
            (pipe, None)
        } else {
            let (stdin, own) = tokio::io::duplex(1 << 20);
            (stdin, Some(own))
        };
        let exited = if self.hang.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let deadline = std::pin::pin!(std::future::ready(()));
            let exit = std::future::pending::<std::io::Result<std::process::ExitStatus>>();
            super::process::drive(stdin, input, exit, deadline).await
        } else if stall {
            // The child never exits and its own deadline never comes: only
            // the attempt's timeout ends the run.
            let deadline = std::pin::pin!(std::future::pending::<()>());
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
                    stderr: Vec::new(),
                    input_complete: true,
                    short: false,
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
        let output = |code: i32, stdout: &[u8]| ProcessOutput {
            code: Some(code),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
            input_complete: true,
            short: false,
        };
        if self.refuse_steering && args.iter().any(|arg| arg == "--steer") {
            let inside = self
                .inside_send
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(inside) = inside {
                let _ = inside.send(());
            }
            let leave = self.leave_send.lock().await.take();
            if let Some(leave) = leave {
                let _ = leave.await;
            }
            return Ok(ProcessOutput {
                stderr: b"harness cannot steer a running turn".to_vec(),
                ..output(5, b"")
            });
        }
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
        if self.old && args.iter().any(|arg| arg == "--if-state") {
            // An older fleet rejects the guarded-send flags.
            return Ok(output(2, b""));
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
    let db_path = dir.path().join("claimed.db");
    let db_file = db_path.clone();
    let store: Arc<dyn Store> = Arc::new(
        tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&db_path))
            .await??,
    );
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
    };
    let register = |name: &'static str, digest: u8, channels| {
        let (store, admin) = (Arc::clone(&store), admin.clone());
        async move {
            let agent = store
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
            })
        }
    };
    let channel = if at.refuse_steering() {
        // `running` in the wake list makes the guarded send steer.
        serde_json::json!({
            "kind":"fleet","session":"ses_claimed","fleet_home":dir.path(),
            "wake":["idle","running"],"content":"summary"
        })
    } else if at.fleet() {
        serde_json::json!({
            "kind":"fleet","session":"ses_claimed","fleet_home":dir.path(),
            "wake":["idle"],"content":"summary"
        })
    } else {
        serde_json::json!({
            "kind":"webhook","url":url,"timeout_secs":20,"content":"summary"
        })
    };
    let receiver = register("claimed-receiver", 61, vec![registration(channel)]).await?;
    let author = register("claimed-author", 62, Vec::new()).await?;
    let board = store
        .create_board(
            &author,
            board_core::input::NewBoard {
                slug: board_core::BoardSlug::parse("claimed")?,
                name: "claimed".to_owned(),
                description: String::new(),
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
    let unrelated = matches!(at, DeleteAt::MidStdinWriteDuringAnUnrelatedCut);
    if unrelated {
        // Another agent with its own fleet channel gets the same notice.
        let other = register(
            "claimed-other",
            63,
            vec![registration(serde_json::json!({
                "kind":"fleet","session":"ses_other","fleet_home":dir.path(),
                "wake":["idle"],"content":"summary"
            }))],
        )
        .await?;
        store.join_board(&other, board.id).await?;
        store
            .add_subscribers(
                &other,
                item.id,
                vec![other.actor.id().ok_or("other id")?],
                Some(board_core::SubscriptionLevel::All),
                board_core::input::Precondition::default(),
            )
            .await?;
    }
    let comment = store
        .add_comment(
            &author,
            item.id,
            board_core::CommentBody::parse(&format!("pasted {SECRET}"))?,
            board_core::CommentKind::Comment,
            None,
            board_core::input::Precondition::default(),
        )
        .await?
        .value
        .comment;

    // The worker notes the generation, claims the batch (its summary quotes
    // the comment), and the delete commits before the send.
    let generation = store.redaction_generation().finished;
    let batch = store
        .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("no batch was claimed")?;
    assert!(serde_json::to_string(&batch.payload)?.contains(SECRET));
    let receiver_id = receiver.actor.id().ok_or("receiver id")?;
    let (other_batch, batch) = if unrelated {
        // The worker runs the receiver's batch; the other one is cut.
        let second = store
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("no second batch was claimed")?;
        if batch.agent.id == receiver_id {
            (Some(second), batch)
        } else {
            (Some(batch), second)
        }
    } else {
        (None, batch)
    };
    let (message_ids, channel_id) = (batch.payload.message_ids.clone(), batch.channel.id.clone());
    let batch_key = batch.key.clone();
    if matches!(at, DeleteAt::RepointDuringAnUnsentFinish) {
        // The worker returns before its send with the claim still current,
        // and a repoint commits while its unsent finish runs.
        let (pause, _, _) = SendPause::new();
        let (due, resume) = pause.hold_the_unsent();
        let finish = tokio::spawn({
            let store = Arc::clone(&store);
            async move { finish_unsent(store.as_ref(), &batch, Some(&pause)).await }
        });
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        store
            .repoint_fleet_channel(
                &receiver,
                receiver_id,
                channel_id.clone(),
                "ses_repointed".to_owned(),
            )
            .await?;
        let _ = resume.send(());
        tokio::time::timeout(Duration::from_secs(30), finish).await??;
        let rearmed = store
            .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("the repoint's rows were not re-armed")?;
        assert_eq!(rearmed.payload.message_ids, message_ids);
        assert!(
            store
                .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
                .await?
                .is_none(),
            "the repoint's rows were re-armed twice"
        );
        return Ok(());
    }
    // Past the lease of any attempt claimed now (fleet: 60 s, plus 60 s).
    let later = Timestamp(Timestamp::now().0.saturating_add(600_000));
    let start = store.inbox_head(receiver_id).await?;
    let (mut pause, due, resume) = match at {
        DeleteAt::AtTheWebhookBody => SendPause::at_the_body(),
        DeleteAt::AfterTheFleetStart
        | DeleteAt::AfterTheFleetStartThenTimeout
        | DeleteAt::AfterTheFleetStartThenCancel
        | DeleteAt::AfterTheFleetStartThenMarkRead
        | DeleteAt::AfterTheFleetStartThenRepoint
        | DeleteAt::AReclaimCutAfterTheFleetStart => SendPause::after_the_check(),
        _ => SendPause::new(),
    };
    let paused = matches!(
        at,
        DeleteAt::BeforeTheSend
            | DeleteAt::AtTheWebhookBody
            | DeleteAt::AfterTheFleetStart
            | DeleteAt::AfterTheFleetStartThenTimeout
            | DeleteAt::AfterTheFleetStartThenCancel
            | DeleteAt::AfterTheFleetStartThenMarkRead
            | DeleteAt::AfterTheFleetStartThenRepoint
            | DeleteAt::AReclaimCutAfterTheFleetStart
    );
    let retry_hold = matches!(
        at,
        DeleteAt::AfterTheFleetStartThenMarkRead | DeleteAt::AfterTheFleetStartThenRepoint
    )
    .then(|| pause.hold_the_retry());
    let claim_hold = matches!(
        at,
        DeleteAt::AReclaimCutAfterTheClaimCheck
            | DeleteAt::AReclaimCutAfterTheFirstReload
            | DeleteAt::ASlowRepointCheck
    )
    .then(|| pause.hold_the_claim());
    let repoint_hold = matches!(at, DeleteAt::ASlowRepointCheck).then(|| pause.hold_the_repoint());
    let reload_hold =
        matches!(at, DeleteAt::AReclaimCutAfterTheFirstReload).then(|| pause.hold_the_reload());
    let cut_retry_hold = matches!(at, DeleteAt::MidStdinWriteThenTheCutFinishFails)
        .then(|| pause.hold_the_cut_retry());
    let unsent_hold =
        matches!(at, DeleteAt::AStoreErrorBeforeTheFirstByte).then(|| pause.hold_the_unsent());
    if matches!(
        at,
        DeleteAt::MidStdinWriteThenTheAttemptTimesOut
            | DeleteAt::NoSteeringThenAStaleFallbackTimesOut
    ) {
        // The fleet attempt timeout is a minute; the test needs a short one.
        pause.attempt_timeout = Some(Duration::from_secs(2));
    }
    // Without a hold at the send, the pause lets the attempt go there at
    // once: only its armed holds stop it.
    let resume = paused.then_some(resume);
    let pause = (paused
        || claim_hold.is_some()
        || cut_retry_hold.is_some()
        || unsent_hold.is_some()
        || pause.attempt_timeout.is_some())
    .then(|| Arc::new(pause));
    let (inside_show, show_entered) = oneshot::channel();
    let (leave_show, show_released) = oneshot::channel();
    let (inside_send, send_entered) = oneshot::channel();
    let (leave_send, send_released) = oneshot::channel();
    let (inside_write, write_entered) = oneshot::channel();
    let (leave_write, write_released) = oneshot::channel();
    let (pipe, mut piped) = tokio::io::duplex(PIPE_BYTES);
    let stale_fallback = matches!(at, DeleteAt::NoSteeringThenAStaleFallbackTimesOut);
    let scripted = Arc::new(ScriptedFleet {
        old: matches!(
            at,
            DeleteAt::DuringTheFleetShow
                | DeleteAt::MidStdinWriteOnAnOlderFleet
                | DeleteAt::PartialStdinThenAnOlderFleet
                | DeleteAt::PartialStdinOnTheOlderFallbackExitsZero
        ),
        pipe: std::sync::Mutex::new((at.mid_stdin() || stale_fallback).then_some(pipe)),
        hang: std::sync::atomic::AtomicBool::new(matches!(
            at,
            DeleteAt::AfterTheFleetStartThenTimeout
        )),
        inside_show: std::sync::Mutex::new(Some(inside_show)),
        leave_show: Mutex::new(Some(show_released)),
        refuse_steering: at.refuse_steering(),
        inside_send: std::sync::Mutex::new(Some(inside_send)),
        leave_send: Mutex::new(Some(send_released)),
        stall: std::sync::atomic::AtomicBool::new(matches!(
            at,
            DeleteAt::MidStdinWriteThenTheAttemptTimesOut
                | DeleteAt::NoSteeringThenAStaleFallbackTimesOut
        )),
        exit: match at {
            DeleteAt::PartialStdinThenExitZero
            | DeleteAt::NoSteeringThenAPartialFallbackExitsZero
            | DeleteAt::PartialStdinOnTheOlderFallbackExitsZero => Some(0),
            DeleteAt::PartialStdinThenAFailureExit => Some(1),
            _ => None,
        },
        pipe_to_the_fallback: matches!(at, DeleteAt::PartialStdinOnTheOlderFallbackExitsZero),
        before_write: std::sync::Mutex::new(stale_fallback.then_some(inside_write)),
        leave_write: Mutex::new(Some(write_released)),
        commands: std::sync::Mutex::new(Vec::new()),
        sent: std::sync::Mutex::new(Vec::new()),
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
    // Lock the database before the worker starts: its first store write (the
    // lease renewal) then fails, before any byte goes out.
    let db_lock = unsent_hold
        .is_some()
        .then(
            || -> TestResult<board_store_sqlite::test_support::Connection> {
                let lock = board_store_sqlite::test_support::Connection::open(&db_file)?;
                lock.execute_batch("BEGIN EXCLUSIVE")?;
                Ok(lock)
            },
        )
        .transpose()?;
    let worker = tokio::spawn(deliver_batch(
        Arc::clone(&store),
        WebhookChannel {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
        },
        Arc::clone(&fleet),
        Arc::new(Mutex::new(())),
        batch,
        generation,
        pause,
    ));
    if let (Some(lock), Some((due, resume))) = (db_lock, unsent_hold) {
        // The renewal waited for the busy timeout and failed: the worker ends
        // the attempt as unsent, and the database is free for that write.
        tokio::time::timeout(Duration::from_secs(20), due)
            .await
            .map_err(|_| "an attempt stopped before its first byte was not finished as unsent")?
            .map_err(|_| "an attempt stopped before its first byte was not finished as unsent")?;
        lock.execute_batch("COMMIT")?;
        drop(lock);
        let _ = resume.send(());
        tokio::time::timeout(Duration::from_secs(30), worker).await??;
        for message in &message_ids {
            assert_eq!(
                store.delivery_cuts(*message).await?,
                [] as [board_store::DeliveryCut; 0],
                "an attempt that sent nothing was cut"
            );
        }
        // A later attempt takes the batch again and delivers it once.
        let again = store
            .claim_delivery(later, &board_store::ChannelExclusion::new())
            .await?
            .ok_or("the unsent batch did not go back for a later attempt")?;
        assert_eq!(again.payload.message_ids, message_ids);
        deliver_batch(
            Arc::clone(&store),
            WebhookChannel {
                home: dir.path().to_path_buf(),
                allow_remote_https: false,
            },
            Arc::clone(&fleet),
            Arc::new(Mutex::new(())),
            again,
            store.redaction_generation().finished,
            None,
        )
        .await;
        let sent = scripted
            .sent
            .lock()
            .map_err(|_| "the scripted runner is poisoned")?
            .len();
        assert_eq!(sent, 1, "the batch was not delivered once");
        assert!(
            store
                .claim_delivery(later, &board_store::ChannelExclusion::new())
                .await?
                .is_none()
        );
        return Ok(());
    }
    if let Some(resume) = resume {
        // The worker checked the payload (no delete yet), set up the client
        // and stopped right before the send (or after the channel's check,
        // where the process start runs, or in the webhook body's first poll,
        // after the connect): the delete commits there.
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        if matches!(at, DeleteAt::AReclaimCutAfterTheFleetStart) {
            // The lease runs out here: the maintenance pass reclaims it.
            store.maintain_deliveries(later).await?;
        } else {
            store.delete_comment(&author, comment.id).await?;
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
        // The retry renewed its lease and looked its channel up: the
        // receiver reads its inbox there, or repoints the channel, which
        // cancels the batch.
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        if matches!(at, DeleteAt::AfterTheFleetStartThenRepoint) {
            store
                .repoint_fleet_channel(
                    &receiver,
                    receiver.actor.id().ok_or("receiver id")?,
                    channel_id.clone(),
                    "ses_repointed".to_owned(),
                )
                .await?;
        } else {
            store.mark_read(&receiver, None).await?;
        }
        let _ = resume.send(());
    }
    let lease = || -> TestResult<i64> {
        Ok(
            board_store_sqlite::test_support::Connection::open(&db_file)?.query_row(
                "SELECT MAX(started_at) FROM deliveries WHERE batch_key=?",
                [&batch_key],
                |row| row.get(0),
            )?,
        )
    };
    let mut renewed_before = None;
    if let Some((due, resume)) = repoint_hold {
        // The repoint check is done; it took a while.
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        renewed_before = Some(lease()?);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = resume.send(());
    }
    if let Some((due, resume)) = claim_hold {
        // The worker passed its first claim check: the reclaim cuts the
        // batch here, or a delete makes the worker reload.
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        if let Some(before) = renewed_before {
            assert!(
                lease()? > before,
                "the lease was not renewed after the repoint check"
            );
        } else if matches!(at, DeleteAt::AReclaimCutAfterTheClaimCheck) {
            store.maintain_deliveries(later).await?;
        } else {
            store.delete_comment(&author, comment.id).await?;
        }
        let _ = resume.send(());
    }
    if let Some((due, resume)) = reload_hold {
        // The first reload is done and its claim was still current: the
        // reclaim cuts the batch before the next reload.
        tokio::time::timeout(Duration::from_secs(30), due).await??;
        store.maintain_deliveries(later).await?;
        let _ = resume.send(());
    }
    if matches!(at, DeleteAt::NoSteeringRefusalThenADelete) {
        // The guarded send took the whole payload: the delete commits before
        // it exits 5 (no steering).
        tokio::time::timeout(Duration::from_secs(30), send_entered).await??;
        store.delete_comment(&author, comment.id).await?;
        let _ = leave_send.send(());
    } else {
        // No other case holds the guarded send.
        drop(leave_send);
    }
    if stale_fallback {
        // The send without steering started, before its first write.
        tokio::time::timeout(Duration::from_secs(30), write_entered).await??;
        store.delete_comment(&author, comment.id).await?;
        let _ = leave_write.send(());
    } else {
        drop(leave_write);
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
    if at.mid_stdin() {
        // The first bytes fill the pipe and the write waits for the rest:
        // the delete commits there, then the test reads what follows.
        use tokio::io::AsyncReadExt;
        let mut written = vec![0; PIPE_BYTES];
        tokio::time::timeout(Duration::from_secs(30), piped.read_exact(&mut written)).await??;
        if at.reader_closes() {
            // The reader closes: the rest of the write fails.
            drop(piped);
        } else {
            if let Some(other) = &other_batch {
                store
                    .finish_delivery(other, DeliveryOutcome::Cut, Timestamp::now())
                    .await?;
            } else {
                store.delete_comment(&author, comment.id).await?;
            }
            // Lock the database: the attempt's Cut finish then fails.
            let lock = cut_retry_hold
                .is_some()
                .then(
                    || -> TestResult<board_store_sqlite::test_support::Connection> {
                        let lock = board_store_sqlite::test_support::Connection::open(&db_file)?;
                        lock.execute_batch("BEGIN EXCLUSIVE")?;
                        Ok(lock)
                    },
                )
                .transpose()?;
            tokio::time::timeout(Duration::from_secs(30), piped.read_to_end(&mut written))
                .await??;
            let written = String::from_utf8_lossy(&written);
            assert!(
                !written.contains(SECRET),
                "the payload went on after the delete"
            );
            if let (Some(lock), Some((due, resume))) = (lock, cut_retry_hold) {
                // The first Cut finish waits for the busy timeout and fails;
                // the worker holds before it tries again.
                tokio::time::timeout(Duration::from_secs(20), due)
                    .await
                    .map_err(|_| "the failed Cut finish was not tried again")?
                    .map_err(|_| "the failed Cut finish was not tried again")?;
                lock.execute_batch("COMMIT")?;
                drop(lock);
                // The Cut is not durable yet: the lease runs out, and the
                // reclaim hands nothing out.
                store.maintain_deliveries(later).await?;
                assert!(
                    store
                        .claim_delivery(later, &board_store::ChannelExclusion::new())
                        .await?
                        .is_none(),
                    "a reclaim handed out a batch that started to go out"
                );
                let _ = resume.send(());
            }
        }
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
        if let Some(other) = &other_batch {
            assert!(
                sent.is_empty(),
                "a payload that went out in part was sent again"
            );
            for message in &message_ids {
                assert_eq!(
                    store
                        .delivery_cuts(*message)
                        .await?
                        .iter()
                        .map(|cut| cut.channel_id.as_str())
                        .collect::<Vec<_>>(),
                    [channel_id.as_str()],
                    "a stop part way was not recorded as cut"
                );
            }
            for message in &other.payload.message_ids {
                assert_eq!(store.delivery_cuts(*message).await?.len(), 1);
            }
            return Ok(());
        }
        if at.cut() {
            assert!(sent.is_empty(), "a cut prompt was sent again");
            // One `delivery_failed` for the cut, whatever recorded it first.
            let failed = store
                .inbox_after(receiver_id, &start, 100)
                .await?
                .iter()
                .filter(|event| {
                    matches!(
                        event.body,
                        board_core::InboxEventBody::DeliveryFailed { .. }
                    )
                })
                .count();
            assert_eq!(failed, 1, "one delivery_failed for the cut batch");
            // Each message has a cut on the channel, and the batch is dead.
            for message in &message_ids {
                let cuts = store.delivery_cuts(*message).await?;
                assert_eq!(
                    cuts.iter()
                        .map(|cut| cut.channel_id.as_str())
                        .collect::<Vec<_>>(),
                    [channel_id.as_str()],
                    "the cut was not recorded"
                );
            }
            let after = Timestamp(later.0.saturating_add(600_000));
            store.maintain_deliveries(after).await?;
            assert!(
                store
                    .claim_delivery(after, &board_store::ChannelExclusion::new())
                    .await?
                    .is_none(),
                "a later claim took the cut batch"
            );
            if matches!(at, DeleteAt::PartialStdinThenAnOlderFleet) {
                // The refusal of the cut payload still marked the CLI old: the
                // next payload goes through `session show` and a plain send,
                // with no guarded send first.
                store
                    .add_comment(
                        &author,
                        item.id,
                        board_core::CommentBody::parse("a second payload")?,
                        board_core::CommentKind::Comment,
                        None,
                        board_core::input::Precondition::default(),
                    )
                    .await?;
                let next = store
                    .claim_delivery(after, &board_store::ChannelExclusion::new())
                    .await?
                    .ok_or("the second payload was not due")?;
                scripted
                    .commands
                    .lock()
                    .map_err(|_| "the scripted runner is poisoned")?
                    .clear();
                deliver_batch(
                    Arc::clone(&store),
                    WebhookChannel {
                        home: dir.path().to_path_buf(),
                        allow_remote_https: false,
                    },
                    Arc::clone(&fleet),
                    Arc::new(Mutex::new(())),
                    next,
                    store.redaction_generation().finished,
                    None,
                )
                .await;
                let commands = scripted
                    .commands
                    .lock()
                    .map_err(|_| "the scripted runner is poisoned")?
                    .clone();
                assert!(
                    commands
                        .iter()
                        .all(|args| !args.iter().any(|arg| arg == "--if-state")),
                    "the next payload tried the guarded send again: {commands:?}"
                );
                assert!(
                    commands
                        .iter()
                        .any(|args| args.iter().any(|arg| arg == "show")),
                    "the next payload did not take the older-fleet path"
                );
                assert_eq!(
                    scripted
                        .sent
                        .lock()
                        .map_err(|_| "the scripted runner is poisoned")?
                        .len(),
                    1,
                    "the next payload was not sent once"
                );
            }
            return Ok(());
        }
        if matches!(at, DeleteAt::ASlowRepointCheck) {
            assert_eq!(sent.len(), 1, "the batch was not sent once");
            for message in &message_ids {
                assert_eq!(
                    store.delivery_cuts(*message).await?,
                    [] as [board_store::DeliveryCut; 0]
                );
            }
            return Ok(());
        }
        if matches!(at, DeleteAt::AfterTheFleetStartThenRepoint) {
            assert!(sent.is_empty(), "the cancelled batch was sent");
            // The finish re-armed the message at once: a claim now takes it.
            let rearmed = store
                .claim_delivery(Timestamp::now(), &board_store::ChannelExclusion::new())
                .await?
                .ok_or("the repoint's rows were not re-armed")?;
            assert_eq!(rearmed.payload.message_ids, message_ids);
            return Ok(());
        }
        if matches!(
            at,
            DeleteAt::AfterTheFleetStartThenCancel | DeleteAt::AfterTheFleetStartThenMarkRead
        ) {
            assert!(
                sent.is_empty(),
                "the cancelled batch was sent ({} inputs)",
                sent.len()
            );
            return Ok(());
        }
        assert_eq!(sent.len(), 1, "one send, with the reloaded payload");
        assert!(
            sent.iter().all(|input| !input.contains(SECRET)),
            "the fleet channel sent removed text"
        );
        return Ok(());
    }
    tokio::time::timeout(Duration::from_secs(30), worker).await??;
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
/// `pid_file`, and, unless `exit_first`, waits for it. Both end by
/// themselves within `secs`.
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
            "#!/bin/sh\n/bin/sleep {secs} &\necho $! > '{}'\n{}\n",
            pid_file.display(),
            if exit_first { "exit 0" } else { "wait" }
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
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(group.leader().is_some(), "the dead pin is not reaped");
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

/// The pin's life is tied to its feed. When the feed's write
/// end closes (as when boardd stops or crashes), the pin exits by itself
/// instead of outliving boardd.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_pin_exits_when_its_feed_closes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut group = process::ProcessGroup::start("test")?;
    let (mut child, _pid_file) = group_with_grandchild(dir.path(), &group, 3, false).await?;
    let mut pin = group.close_feed().ok_or("no pin")?;
    let status = tokio::time::timeout(Duration::from_secs(5), pin.wait()).await??;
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
