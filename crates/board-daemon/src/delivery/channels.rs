//! Worker-only channel I/O. Error classifications never include receiver text.

use async_trait::async_trait;
use board_core::{
    AgentRef, DeliveryChannelRegistration, DeliveryFailure, DeliveryFailureReason, DeliveryPayload,
    FleetSessionState, Timestamp, WebhookFormat,
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::{
    borrow::Cow,
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::process::Command;
use url::Url;

use super::{SendStop, process};

/// Outcome of one transport attempt. A failure carries its reason and exit
/// code or HTTP status, never stderr text; only fleet's caller refusal gets
/// a detail that boardd writes from parsed values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// Receiver accepted the notification.
    Delivered,
    /// Retry with jitter, honoring an optional receiver minimum delay.
    Retry {
        retry_after: Option<Duration>,
        failure: DeliveryFailure,
    },
    /// Receiver is not ready yet; the interval is excluded from
    /// the batch's failing time.
    Wait,
    /// Permanent refusal, such as an HTTP 4xx, an unsafe destination or a
    /// caller fleet refuses (`unauthorized_caller`).
    Dead(DeliveryFailure),
}
impl Attempt {
    pub(super) const fn retry(failure: DeliveryFailure) -> Self {
        Self::Retry {
            retry_after: None,
            failure,
        }
    }

    /// The channel cannot deliver as registered.
    pub(super) fn refused() -> Self {
        Self::Dead(failure(DeliveryFailureReason::Refused))
    }

    /// Why the attempt failed, when it did.
    pub(super) const fn failure(&self) -> Option<&DeliveryFailure> {
        match self {
            Self::Retry { failure, .. } | Self::Dead(failure) => Some(failure),
            Self::Delivered | Self::Wait => None,
        }
    }
}

/// A failure with only its reason, at the current time.
pub(super) fn failure(reason: DeliveryFailureReason) -> DeliveryFailure {
    DeliveryFailure::new(reason, Timestamp::now())
}

/// A process that exited without delivering: its exit code. Its stderr is
/// never stored (free text can hold a secret or echoed
/// message text); only fleet's recognized refusal gets a detail.
fn exit_failure(output: &process::ProcessOutput) -> DeliveryFailure {
    DeliveryFailure {
        exit_code: output.code,
        ..failure(DeliveryFailureReason::ExitStatus)
    }
}

/// A process that gave no exit status.
fn run_failure(error: process::RunError) -> DeliveryFailure {
    failure(match error {
        process::RunError::Spawn => DeliveryFailureReason::SpawnFailed,
        process::RunError::MaybeStarted => DeliveryFailureReason::MaybeStarted,
        process::RunError::Timeout => DeliveryFailureReason::Timeout,
        // A stale run sent nothing; the checked callers never get here.
        process::RunError::Stale => DeliveryFailureReason::Network,
    })
}

/// A failing HTTP status (the response body is never kept).
fn http_failure(status: u16) -> DeliveryFailure {
    DeliveryFailure {
        http_status: Some(status),
        ..failure(DeliveryFailureReason::HttpStatus)
    }
}

/// A worker-owned notification transport, extensible without changing inbox storage.
#[async_trait]
pub trait DeliveryChannel: Send + Sync + std::fmt::Debug {
    /// Runs one bounded attempt. Implementations never log message text or secrets.
    async fn deliver(
        &self,
        registration: &DeliveryChannelRegistration,
        channel_id: &str,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        key: &str,
    ) -> Attempt;
}

/// Direct argv execution (never shell interpolation).
#[cfg(not(feature = "test-support"))]
#[derive(Debug, Default, Clone)]
pub struct ExecChannel;

/// Direct argv execution (never shell interpolation).
#[cfg(feature = "test-support")]
#[derive(Debug, Default, Clone)]
pub struct ExecChannel {
    /// Tests can run the command without a process.
    /// With `None`, the channel calls `process::run`.
    runner: Option<std::sync::Arc<dyn ExecRunner>>,
}

impl ExecChannel {
    /// The channel that starts the command with `process::run`.
    #[cfg(not(feature = "test-support"))]
    pub(super) const fn real() -> Self {
        Self
    }

    /// The channel that starts the command with `process::run`.
    #[cfg(feature = "test-support")]
    pub(super) fn real() -> Self {
        Self { runner: None }
    }
}

/// Runs an exec delivery without starting a process or sending a signal.
#[cfg(feature = "test-support")]
#[async_trait]
pub(super) trait ExecRunner: Send + Sync + std::fmt::Debug {
    async fn run(
        &self,
        command: Command,
        input: process::Input<'_>,
        timeout: Duration,
    ) -> Result<process::ProcessOutput, process::RunError>;
}

#[cfg(all(test, feature = "test-support"))]
impl ExecChannel {
    /// Creates a channel that sends the command to the test runner.
    pub(super) fn with_runner(runner: std::sync::Arc<dyn ExecRunner>) -> Self {
        Self {
            runner: Some(runner),
        }
    }
}

#[async_trait]
impl DeliveryChannel for ExecChannel {
    async fn deliver(
        &self,
        registration: &DeliveryChannelRegistration,
        _channel_id: &str,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        _key: &str,
    ) -> Attempt {
        self.deliver_checked(registration, agent, payload, &super::SendCheck::ALWAYS)
            .await
            .unwrap_or_else(|_| Attempt::retry(failure(DeliveryFailureReason::Network)))
    }
}
impl ExecChannel {
    /// [`DeliveryChannel::deliver`], with `check` run again after the
    /// process starts, right before it writes the payload.
    pub(super) async fn deliver_checked(
        &self,
        registration: &DeliveryChannelRegistration,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        check: &super::SendCheck<'_>,
    ) -> Result<Attempt, SendStop> {
        let DeliveryChannelRegistration::Exec {
            argv,
            cwd,
            timeout_secs,
            env,
            ..
        } = registration
        else {
            return Ok(Attempt::refused());
        };
        let Some(program) = argv.first() else {
            return Ok(Attempt::refused());
        };
        let mut command = Command::new(program);
        command.env_clear();
        // FLEET_*, CLAUDE_* and BOARD_DATABASE_* never reach a child, even
        // when named: they may carry the session credential of whoever started
        // boardd or a database URL.
        for name in ["PATH", "HOME"]
            .into_iter()
            .chain(env.iter().map(String::as_str))
            .filter(|name| !board_core::delivery::scrubbed_env_name(name))
        {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        // Keep exec relays from starting fleetd in the daemon's environment.
        command.env("FLEET_NO_START", "1");
        for arg in &argv[1..] {
            match arg.as_str() {
                "{agent}" => {
                    command.arg(agent.name.as_str());
                }
                "{count}" => {
                    command.arg(payload.unread.to_string());
                }
                // This placeholder is set from the registered harness reference
                // by the worker; it is metadata, never message text.
                "{session}" => {
                    if payload.session.is_empty()
                        || payload.session.len() > 256
                        || !payload.session.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                        })
                    {
                        return Ok(Attempt::refused());
                    }
                    command.arg(&payload.session);
                }
                _ => {
                    command.arg(arg);
                }
            }
        }
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let Ok(input) = serde_json::to_vec(json_payload(payload).as_ref()) else {
            return Ok(Attempt::refused());
        };
        let input = process::Input::checked(&input, check);
        let timeout = Duration::from_secs(u64::from(*timeout_secs));
        #[cfg(feature = "test-support")]
        let ran = match &self.runner {
            Some(runner) => runner.run(command, input, timeout).await,
            None => process::run("exec", command, input, timeout).await,
        };
        #[cfg(not(feature = "test-support"))]
        let ran = {
            let Self = self;
            process::run("exec", command, input, timeout).await
        };
        Ok(match ran {
            Ok(output) if output.code == Some(0) => Attempt::Delivered,
            Ok(output) => Attempt::retry(exit_failure(&output)),
            Err(process::RunError::Stale) => return Err(SendStop::Stale),
            Err(error) => Attempt::retry(run_failure(error)),
        })
    }
}

/// Pinned HTTP transport. Remote HTTPS requires daemon configuration.
#[derive(Debug, Clone)]
pub struct WebhookChannel {
    /// Canonical daemon home; secrets are namespaced by immutable agent id.
    pub home: PathBuf,
    /// Defaults to false, never controllable by a channel registration.
    pub allow_remote_https: bool,
}

impl WebhookChannel {
    async fn secret(&self, agent: &AgentRef, name: &str) -> Result<Vec<u8>, ()> {
        use std::{
            fs::OpenOptions,
            io::Read,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };
        // A registration is validated again at the worker boundary, so neither
        // component can escape this per-agent namespace. O_NOFOLLOW rejects
        // symlinks; the opened descriptor is checked, avoiding stat/open races.
        let root = self.home.join("secrets");
        let agent = agent.id.to_string();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            use nix::{
                fcntl::{OFlag, openat},
                sys::stat::Mode,
            };
            let root = OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY | nix::libc::O_CLOEXEC)
                .open(root)
                .map_err(|_| ())?;
            let directory = openat(
                &root,
                agent.as_str(),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| ())?;
            let descriptor = openat(
                &directory,
                name.as_str(),
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| ())?;
            let mut file = std::fs::File::from(descriptor);
            let metadata = file.metadata().map_err(|_| ())?;
            if !metadata.is_file()
                || metadata.mode() & 0o7777 != 0o600
                || metadata.uid() != nix::unistd::geteuid().as_raw()
                || metadata.len() > 65536
            {
                return Err(());
            }
            let mut bytes = Vec::new();
            file.by_ref()
                .take(65537)
                .read_to_end(&mut bytes)
                .map_err(|_| ())?;
            if bytes.is_empty() || bytes.len() > 65536 {
                return Err(());
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| ())?
    }
}

pub(super) fn checked_addresses(url: &Url, addresses: &[SocketAddr], remote: bool) -> bool {
    !addresses.is_empty()
        && addresses
            .iter()
            .all(|address| is_loopback(address.ip()) || (remote && url.scheme() == "https"))
}
fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback())
        }
    }
}

/// HMAC over the exact timestamp, a dot, and HTTP request body.
pub(super) fn signature(secret: &[u8], timestamp: i64, body: &[u8]) -> Result<String, ()> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| ())?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    Ok(format!(
        "t={timestamp},v1={}",
        data_encoding::HEXLOWER.encode(&digest)
    ))
}

/// The wait answerer is stored for the Fleet text prompt only.
fn json_payload(payload: &DeliveryPayload) -> Cow<'_, DeliveryPayload> {
    if payload
        .messages
        .iter()
        .all(|message| message.wait_target.is_none())
    {
        return Cow::Borrowed(payload);
    }
    let mut payload = payload.clone();
    for message in &mut payload.messages {
        message.wait_target = None;
    }
    Cow::Owned(payload)
}

/// `OpenCode` 1.x accepts text parts at the registered `prompt_async` URL.
pub(super) fn webhook_body(
    format: WebhookFormat,
    payload: &DeliveryPayload,
) -> Result<Vec<u8>, ()> {
    match format {
        WebhookFormat::BoardV1 => {
            serde_json::to_vec(json_payload(payload).as_ref()).map_err(|_| ())
        }
        WebhookFormat::OpencodeV1 => {
            let text = serde_json::to_string(json_payload(payload).as_ref()).map_err(|_| ())?;
            serde_json::to_vec(&serde_json::json!({"parts":[{"type":"text", "text":text}]}))
                .map_err(|_| ())
        }
        WebhookFormat::Unknown => Err(()),
    }
}

#[async_trait]
impl DeliveryChannel for WebhookChannel {
    async fn deliver(
        &self,
        registration: &DeliveryChannelRegistration,
        _channel_id: &str,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        key: &str,
    ) -> Attempt {
        self.deliver_checked(registration, agent, payload, key, &super::SendCheck::ALWAYS)
            .await
            .unwrap_or_else(|_| Attempt::retry(failure(DeliveryFailureReason::Network)))
    }
}
impl WebhookChannel {
    /// [`DeliveryChannel::deliver`], with `check` run right before the send:
    /// after the DNS lookup, the client set-up and the secret load.
    pub(super) async fn deliver_checked(
        &self,
        registration: &DeliveryChannelRegistration,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        key: &str,
        check: &super::SendCheck<'_>,
    ) -> Result<Attempt, SendStop> {
        let DeliveryChannelRegistration::Webhook { url, .. } = registration else {
            return Ok(Attempt::refused());
        };
        let Ok(url) = Url::parse(url) else {
            return Ok(Attempt::refused());
        };
        let Some(host) = url.host_str() else {
            return Ok(Attempt::refused());
        };
        let Some(port) = url.port_or_known_default() else {
            return Ok(Attempt::refused());
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        // Resolve exactly once; the checked snapshot below is the only resolver
        // the HTTP client's connection pool can use for this attempt.
        let addresses = match tokio::net::lookup_host((host, port)).await {
            Ok(addresses) => addresses.collect(),
            Err(_) => return Ok(Attempt::retry(failure(DeliveryFailureReason::Network))),
        };
        self.deliver_resolved_checked(registration, agent, payload, key, addresses, check)
            .await
    }

    #[cfg(test)]
    pub(super) async fn deliver_resolved(
        &self,
        registration: &DeliveryChannelRegistration,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        key: &str,
        addresses: Vec<SocketAddr>,
    ) -> Attempt {
        self.deliver_resolved_checked(
            registration,
            agent,
            payload,
            key,
            addresses,
            &super::SendCheck::ALWAYS,
        )
        .await
        .unwrap_or_else(|_| Attempt::retry(failure(DeliveryFailureReason::Network)))
    }

    async fn deliver_resolved_checked(
        &self,
        registration: &DeliveryChannelRegistration,
        agent: &AgentRef,
        payload: &DeliveryPayload,
        key: &str,
        addresses: Vec<SocketAddr>,
        check: &super::SendCheck<'_>,
    ) -> Result<Attempt, SendStop> {
        let DeliveryChannelRegistration::Webhook {
            url,
            format,
            secret,
            timeout_secs,
            ..
        } = registration
        else {
            return Ok(Attempt::refused());
        };
        let Ok(url) = Url::parse(url) else {
            return Ok(Attempt::refused());
        };
        let Some(host) = url.host_str() else {
            return Ok(Attempt::refused());
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if !checked_addresses(&url, &addresses, self.allow_remote_https) {
            return Ok(Attempt::refused());
        }
        let checked_host = host.to_owned();
        let deadline = Duration::from_secs(u64::from(*timeout_secs));
        // TLS trust initialization can perform blocking OS I/O. Keep it off
        // Tokio workers; no client is reused across DNS checks or attempts.
        let Ok(Ok(client)) = tokio::task::spawn_blocking(move || {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(deadline)
                .resolve_to_addrs(&checked_host, &addresses)
                .build()
        })
        .await
        else {
            return Ok(Attempt::refused());
        };
        let Ok(body) = webhook_body(*format, payload) else {
            return Ok(Attempt::refused());
        };
        let mut request = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", key);
        if let Some(name) = secret {
            let Ok(secret) = self.secret(agent, name).await else {
                return Ok(Attempt::refused());
            };
            let timestamp = board_core::Timestamp::now().0 / 1000;
            let Ok(signature) = signature(&secret, timestamp, &body) else {
                return Ok(Attempt::refused());
            };
            if *format == WebhookFormat::OpencodeV1 {
                // OpenCode 1.x's password-protected server uses the default
                // `opencode` Basic-auth account. The same per-agent secret
                // reference supplies its password; it never enters argv/logs.
                let Ok(password) = std::str::from_utf8(&secret) else {
                    return Ok(Attempt::refused());
                };
                request = request.basic_auth("opencode", Some(password));
            }
            request = request.header("X-Board-Signature", signature);
        }
        // Before the connect: no connection for a payload already stale.
        #[cfg(test)]
        check.hold(super::PauseAt::BeforeTheCheck).await;
        check.current()?;
        #[cfg(test)]
        check.hold(super::PauseAt::AfterTheCheck).await;
        // The connect and a TLS handshake can wait: the body checks again
        // when hyper polls it, with no await before its bytes go out.
        let (mut body, stopped) = CheckedBody::new(body, check.owned());
        body.hold = check.body_hold().map(|(due, resume)| (Some(due), resume));
        let response = match request.body(reqwest::Body::wrap(body)).send().await {
            Ok(response) => response,
            Err(error) => {
                if let Some(&stop) = stopped.get() {
                    return Err(stop);
                }
                return Ok(Attempt::retry(failure(if error.is_timeout() {
                    DeliveryFailureReason::Timeout
                } else {
                    DeliveryFailureReason::Network
                })));
            }
        };
        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(Attempt::Delivered);
        }
        if matches!(status, 408 | 429 | 500..=599) {
            let retry_after = response
                .headers()
                .get("Retry-After")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| {
                    value
                        .parse::<u64>()
                        .ok()
                        .map(Duration::from_secs)
                        .or_else(|| {
                            httpdate::parse_http_date(value).ok().map(|date| {
                                date.duration_since(std::time::SystemTime::now())
                                    .unwrap_or_default()
                            })
                        })
                })
                .map(|delay| delay.min(Duration::from_secs(3600)));
            return Ok(Attempt::Retry {
                retry_after,
                failure: http_failure(status),
            });
        }
        // Redirects are a refusal too; they are never followed, even to loopback.
        Ok(Attempt::Dead(http_failure(status)))
    }
}

/// The webhook body sends one checked frame or records the reason it stopped.
/// Its exact size keeps the `Content-Length` header.
struct CheckedBody<F> {
    bytes: Option<bytes::Bytes>,
    current: F,
    stopped: Arc<OnceLock<SendStop>>,
    /// A test's hold before the check (`SendPause::at_the_body`): it
    /// reports the poll, then waits until the test lets it go.
    hold: Option<(
        Option<tokio::sync::oneshot::Sender<()>>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
}

impl<F> CheckedBody<F> {
    fn new(bytes: Vec<u8>, current: F) -> (Self, Arc<OnceLock<SendStop>>) {
        let stopped = Arc::default();
        let body = Self {
            bytes: Some(bytes.into()),
            current,
            stopped: Arc::clone(&stopped),
            hold: None,
        };
        (body, stopped)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the payload check stopped the request")]
struct BodyStopped;

impl<F: Fn() -> Result<(), SendStop> + Unpin> http_body::Body for CheckedBody<F> {
    type Data = bytes::Bytes;
    type Error = BodyStopped;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if let Some((due, resume)) = &mut self.hold {
            if let Some(due) = due.take() {
                let _ = due.send(());
            }
            if std::future::Future::poll(std::pin::Pin::new(resume), cx).is_pending() {
                return std::task::Poll::Pending;
            }
            self.hold = None;
        }
        let Some(bytes) = self.bytes.take() else {
            return std::task::Poll::Ready(None);
        };
        if let Err(stop) = (self.current)() {
            let _ = self.stopped.set(stop);
            return std::task::Poll::Ready(Some(Err(BodyStopped)));
        }
        std::task::Poll::Ready(Some(Ok(http_body::Frame::data(bytes))))
    }

    fn is_end_stream(&self) -> bool {
        self.bytes.is_none()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        let remaining = self.bytes.as_ref().map_or(0, bytes::Bytes::len);
        http_body::SizeHint::with_exact(u64::try_from(remaining).unwrap_or(u64::MAX))
    }
}

/// Exit codes of `fleet session send` with send options (fleet-rs #39); exit 4
/// (`state_mismatch`) is a wait, not a failing attempt.
const FLEET_USAGE_ERROR: i32 = 2;
const FLEET_STATE_MISMATCH: i32 = 4;
const FLEET_NO_SEND_OPTIONS: i32 = 5;
/// How long a `fleet` without send options is driven the old way before the
/// guarded send is tried again (it may have been upgraded meanwhile).
const OLD_FLEET_RECHECK: Duration = Duration::from_secs(600);
/// The longest one `fleet` command of an attempt may run.
pub(super) const FLEET_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a channel that cannot steer avoids steering before trying again.
const NO_STEERING_RECHECK: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FleetExit5Refusal {
    Incomplete,
    OlderFleet,
    NoSteering,
}

/// Read fleet's machine-readable refusal before consulting its bounded text.
/// Under `--json`, fleet (PR #58 onwards) writes one JSON object to stderr:
/// `{"code":"unsupported_feature","message":…,"details":{"feature":…}}`.
/// Progress lines can precede the object.
fn fleet_exit5_json(stderr: &[u8], last: &[u8]) -> Option<FleetExit5Refusal> {
    let value = serde_json::from_slice::<serde_json::Value>(stderr)
        .or_else(|_| serde_json::from_slice(last))
        .ok()?;
    if value.get("code")?.as_str()? != "unsupported_feature" {
        return None;
    }
    match value.pointer("/details/feature")?.as_str()? {
        "send_turn.options" => Some(FleetExit5Refusal::OlderFleet),
        "steer_mid_turn" => Some(FleetExit5Refusal::NoSteering),
        _ => None,
    }
}

/// fleet's exit code for an error it has no dedicated code for, the caller
/// refusal included (fleet-rs `crates/fleet/src/main.rs`, `ExitCode::FAILURE`).
const FLEET_FAILURE: i32 = 1;

fn fleet_daemon_down(output: &process::ProcessOutput) -> bool {
    output.code == Some(3)
        && output.stdout_complete
        && output.stdout.is_empty()
        && serde_json::from_slice::<serde_json::Value>(&output.stderr)
            .is_ok_and(|error| error["code"] == "daemon_not_running")
}

fn rejects_no_start(output: &process::ProcessOutput) -> bool {
    const ERROR: &str = "error: unexpected argument '--no-start' found\n";
    const SUFFIX: &str = " [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.\n";
    let stderr = std::str::from_utf8(&output.stderr).unwrap_or_default();
    let name = stderr
        .strip_prefix(ERROR)
        .and_then(|rest| rest.strip_prefix("\nUsage: "))
        .and_then(|usage| usage.strip_suffix(SUFFIX));
    output.code == Some(FLEET_USAGE_ERROR)
        && !output.cut
        && output.stdout_complete
        && output.stdout.is_empty()
        && (stderr == ERROR
            || name.is_some_and(|name| !name.is_empty() && !name.contains(char::is_whitespace)))
}

/// A fleet command that exited without delivering. It is `unauthorized_caller`
/// (dead at once: only the operator can fix it) only when fleet exited 1 and
/// its stderr is exactly the caller refusal for this channel's session
/// ([`DeliveryFailure::fleet_refusal_detail`]). Every other failure, one that
/// quotes the refusal text included, keeps its exit status and is retried.
fn fleet_failure(channel_id: &str, session: &str, output: &process::ProcessOutput) -> Attempt {
    if fleet_daemon_down(output) {
        return Attempt::Wait;
    }
    let mut failure = exit_failure(output);
    let refusal = (output.code == Some(FLEET_FAILURE))
        .then(|| DeliveryFailure::fleet_refusal_detail(&output.stderr, session))
        .flatten();
    if let Some(detail) = refusal {
        failure.reason = DeliveryFailureReason::UnauthorizedCaller;
        failure.detail = Some(detail);
        // The reason only: stderr can carry receiver text.
        tracing::warn!(
            channel = channel_id,
            reason = "unauthorized_caller",
            "delivery.refused"
        );
        return Attempt::Dead(failure);
    }
    Attempt::retry(failure)
}

fn classify_fleet_exit5(stderr: &[u8]) -> FleetExit5Refusal {
    let text = stderr.trim_ascii();
    let last = text
        .rsplit(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    fleet_exit5_json(stderr, last).unwrap_or_else(|| {
        if text.is_empty()
            || text.starts_with(b"{")
            || last.trim_ascii_start().starts_with(b"{")
            || !stderr.ends_with(b"\n")
        {
            return FleetExit5Refusal::Incomplete;
        }
        if stderr
            .windows(b"send_turn.options".len())
            .any(|window| window == b"send_turn.options")
        {
            FleetExit5Refusal::OlderFleet
        } else {
            FleetExit5Refusal::NoSteering
        }
    })
}

/// Fleet's CLI adapter.
///
/// It delivers with one guarded call, `fleet --no-start --json session send <ses> -
/// [--steer] --if-state <wake states>`: fleet checks the state and sends (or,
/// for `running`, steers the active turn) atomically, with no side effect on a
/// mismatch (exit 4). A `fleet` without send options (exit 2, or exit 5 naming
/// `send_turn.options`) is driven with `session show` and then `session send`,
/// which keeps the known gap of ARCHITECTURE §8.5 for that fallback only: a
/// session that stops between the two calls can be restarted. Another exit 5
/// retries once without steering and is remembered only for that channel.
#[derive(Debug, Default)]
pub struct FleetChannel {
    fleet_bin: Option<PathBuf>,
    // Test-only PATH override retained for fake fleet scripts.
    path: Option<std::ffi::OsString>,
    /// Until when the installed `fleet` is known to lack send options.
    old_fleet_until: std::sync::Mutex<Option<std::time::Instant>>,
    /// Per-channel expiry for harnesses that cannot steer running turns.
    no_steering_until: std::sync::Mutex<HashMap<String, std::time::Instant>>,
    /// A test's runner of `fleet` commands, so a test spawns no process;
    /// `None` runs `process::run`.
    runner: Option<std::sync::Arc<dyn FleetRunner>>,
}

/// Runs one `fleet` command of a delivery. Production uses
/// `process::run`; a test replaces it, so it spawns no process and its
/// interleavings need no process or signal code.
#[async_trait]
pub(super) trait FleetRunner: Send + Sync + std::fmt::Debug {
    async fn run(
        &self,
        command: Command,
        input: process::Input<'_>,
        timeout: Duration,
    ) -> Result<process::ProcessOutput, process::RunError>;
}
impl FleetChannel {
    pub(super) fn new(fleet_bin: Option<PathBuf>) -> Self {
        Self {
            fleet_bin,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn with_path(path: std::ffi::OsString) -> Self {
        Self {
            fleet_bin: None,
            path: Some(path),
            old_fleet_until: std::sync::Mutex::new(None),
            no_steering_until: std::sync::Mutex::new(HashMap::new()),
            runner: None,
        }
    }

    /// A channel whose `fleet` commands go to `runner` (test only).
    #[cfg(test)]
    pub(super) fn with_runner(runner: std::sync::Arc<dyn FleetRunner>) -> Self {
        Self {
            runner: Some(runner),
            ..Self::default()
        }
    }

    /// Runs one `fleet` command.
    async fn run_fleet(
        &self,
        command: Command,
        input: process::Input<'_>,
        timeout: Duration,
    ) -> Result<Result<process::ProcessOutput, process::RunError>, SendStop> {
        if timeout.is_zero() || (input.can_deliver && timeout < Duration::from_secs(15)) {
            return Ok(Err(process::RunError::Timeout));
        }
        let output = match &self.runner {
            Some(runner) => runner.run(command, input, timeout).await,
            None => process::run("fleet", command, input, timeout).await,
        };
        match output {
            Err(process::RunError::MaybeStarted) if !input.can_deliver => {
                Ok(Err(process::RunError::Spawn))
            }
            Err(process::RunError::Stale) => Err(SendStop::Stale),
            output => Ok(output),
        }
    }

    pub(super) fn lookup_timeout() -> Duration {
        #[cfg(test)]
        if let Some(timeout) = process::seams().lookup_timeout {
            return timeout;
        }
        Duration::from_secs(30)
    }

    fn command(&self, fleet_home: Option<&str>) -> Command {
        let mut command = Command::new(
            self.fleet_bin
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new("fleet")),
        );
        command.env_clear();
        for name in ["PATH", "HOME"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        if self.fleet_bin.is_none()
            && let Some(path) = &self.path
        {
            command.env("PATH", path);
        }
        if let Some(home) = fleet_home {
            command.env("FLEET_HOME", home);
        }
        command
    }

    // --no-start closes the race after status. Only an older CLI that rejects
    // the flag can still restart fleetd during the job, up to its deadline.
    pub(super) async fn start_job(
        &self,
        registration: &DeliveryChannelRegistration,
    ) -> Result<FleetJob<'_>, Attempt> {
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(u64::from(registration.timeout_secs()));
        let job = FleetJob {
            fleet: self,
            deadline,
        };
        let DeliveryChannelRegistration::Fleet { fleet_home, .. } = registration else {
            return Ok(job);
        };
        if registration.validate().is_err() {
            return Err(Attempt::refused());
        }
        if self.missing_fleet() {
            return Err(Attempt::retry(failure(
                DeliveryFailureReason::FleetNotFound,
            )));
        }
        let mut status = self.command(fleet_home.as_deref());
        status.args(["daemon", "status"]);
        match self
            .run_fleet(status, process::Input::PREFLIGHT, FLEET_COMMAND_TIMEOUT)
            .await
        {
            Ok(Ok(output)) if output.code == Some(0) => Ok(job),
            Ok(Ok(output)) if output.code == Some(3) => Err(Attempt::Wait),
            Ok(Ok(output)) => Err(Attempt::retry(exit_failure(&output))),
            Ok(Err(error)) => Err(Attempt::retry(run_failure(error))),
            Err(stop) => Err(stop.preflight()),
        }
    }

    fn missing_fleet(&self) -> bool {
        self.fleet_bin.is_none() && self.path.is_none() && self.runner.is_none()
    }

    fn session_scope(output: &process::ProcessOutput) -> Option<(String, String)> {
        if output.code != Some(0) {
            return None;
        }
        let value = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok()?;
        let session_value = value.get("session").unwrap_or(&value);
        let worktree = session_value
            .get("worktree_id")
            .and_then(serde_json::Value::as_str)?
            .to_owned();
        let project = session_value
            .get("project_id")
            .and_then(serde_json::Value::as_str)?
            .to_owned();
        Some((worktree, project))
    }

    fn known_old(&self) -> bool {
        self.old_fleet_until
            .lock()
            .is_ok_and(|until| until.is_some_and(|until| std::time::Instant::now() < until))
    }

    fn mark_old(&self) {
        if let Ok(mut until) = self.old_fleet_until.lock() {
            *until = Some(std::time::Instant::now() + OLD_FLEET_RECHECK);
        }
    }

    fn known_no_steering(&self, channel_id: &str) -> bool {
        let now = std::time::Instant::now();
        self.no_steering_until.lock().is_ok_and(|mut until| {
            until.retain(|_, expiry| *expiry > now);
            until.get(channel_id).is_some_and(|expiry| *expiry > now)
        })
    }

    fn mark_no_steering(&self, channel_id: &str) {
        if let Ok(mut until) = self.no_steering_until.lock() {
            until.insert(
                channel_id.to_owned(),
                std::time::Instant::now() + NO_STEERING_RECHECK,
            );
        }
    }

    #[cfg(test)]
    pub(super) fn expire_old_for_test(&self) {
        if let Ok(mut until) = self.old_fleet_until.lock() {
            *until =
                std::time::Instant::now().checked_sub(OLD_FLEET_RECHECK + Duration::from_secs(1));
        }
    }

    #[cfg(test)]
    pub(super) fn expire_no_steering_for_test(&self, channel_id: &str) {
        if let Ok(mut until) = self.no_steering_until.lock()
            && let Some(past) =
                std::time::Instant::now().checked_sub(NO_STEERING_RECHECK + Duration::from_secs(1))
        {
            until.insert(channel_id.to_owned(), past);
        }
    }
}

/// The `--if-state` predicate for a wake list (fleet spells states in kebab
/// case), and whether it needs `--steer` (a running session).
fn fleet_predicate(wake: &[FleetSessionState], allow_running: bool) -> (String, bool) {
    let states = wake
        .iter()
        .filter_map(|state| match state {
            FleetSessionState::Idle => Some("idle"),
            FleetSessionState::Parked => Some("parked"),
            FleetSessionState::Running if allow_running => Some("running"),
            FleetSessionState::Stopped => Some("stopped"),
            FleetSessionState::Running | FleetSessionState::Unknown => None,
        })
        .collect::<Vec<_>>();
    let steer = allow_running && wake.contains(&FleetSessionState::Running);
    (states.join(","), steer)
}

fn fleet_json_envelope(payload: &DeliveryPayload) -> Result<Vec<u8>, ()> {
    let mut value = serde_json::to_value(json_payload(payload).as_ref()).map_err(|_| ())?;
    if let Some(messages) = value
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    {
        for message in messages {
            if let Some(fields) = message.as_object_mut() {
                for field in [
                    "sender_name",
                    "item_ref",
                    "item_title",
                    "status_from",
                    "status_to",
                ] {
                    fields.remove(field);
                }
            }
        }
    }
    serde_json::to_vec(&value).map_err(|_| ())
}

#[async_trait]
impl DeliveryChannel for FleetChannel {
    async fn deliver(
        &self,
        registration: &DeliveryChannelRegistration,
        channel_id: &str,
        _agent: &AgentRef,
        payload: &DeliveryPayload,
        _key: &str,
    ) -> Attempt {
        let job = match self.start_job(registration).await {
            Ok(job) => job,
            Err(attempt) => return attempt,
        };
        job.deliver_checked(
            registration,
            channel_id,
            payload,
            None,
            &super::SendCheck::ALWAYS,
        )
        .await
        .unwrap_or_else(|_| Attempt::retry(failure(DeliveryFailureReason::Network)))
    }
}

pub(super) struct FleetJob<'a> {
    fleet: &'a FleetChannel,
    pub(super) deadline: tokio::time::Instant,
}

impl FleetJob<'_> {
    async fn run_session(
        &self,
        home: Option<&str>,
        args: &[&str],
        payload: Option<&[u8]>,
        check: &super::SendCheck<'_>,
    ) -> Result<Result<process::ProcessOutput, process::RunError>, SendStop> {
        let input = payload.map_or(process::Input::PREFLIGHT, |bytes| {
            process::Input::checked(bytes, check)
        });
        let limit = if input.can_deliver {
            FLEET_COMMAND_TIMEOUT
        } else {
            FleetChannel::lookup_timeout()
        };
        let run = |no_start: bool| {
            let mut command = self.fleet.command(home);
            if no_start {
                command.arg("--no-start");
            }
            command.args(["--json", "session"]).args(args);
            let remaining = self
                .deadline
                .saturating_duration_since(tokio::time::Instant::now());
            self.fleet.run_fleet(command, input, remaining.min(limit))
        };
        let result = run(true).await?;
        if result.as_ref().is_ok_and(rejects_no_start) {
            check.current()?;
            return run(false).await;
        }
        Ok(result)
    }

    pub(super) async fn show_session_scope(
        &self,
        registration: &DeliveryChannelRegistration,
        session: &str,
    ) -> Result<Option<(String, String)>, Attempt> {
        let DeliveryChannelRegistration::Fleet { fleet_home, .. } = registration else {
            return Ok(None);
        };
        if !board_core::delivery::valid_session(session) {
            return Ok(None);
        }
        #[cfg(test)]
        process::attach_lookup_reap().await;
        let output = self
            .run_session(
                fleet_home.as_deref(),
                &["show", session],
                None,
                &super::SendCheck::ALWAYS,
            )
            .await
            .map_err(SendStop::preflight)?
            .map_err(|error| Attempt::retry(run_failure(error)))?;
        if fleet_daemon_down(&output) {
            return Err(Attempt::Wait);
        }
        if output.code == Some(FLEET_FAILURE)
            && let Ok(stderr) = std::str::from_utf8(&output.stderr)
            && let Some(stderr) = stderr.strip_suffix('\n')
            && let Some(words) = board_core::delivery::fleet_error_words(stderr, "not_found")
            && words == format!("get session: NotFound: {session} not found")
        {
            return Ok(None);
        }
        FleetChannel::session_scope(&output)
            .filter(|(tree, project)| !tree.trim().is_empty() && !project.trim().is_empty())
            .map(Some)
            .ok_or_else(|| Attempt::retry(exit_failure(&output)))
    }

    /// [`DeliveryChannel::deliver`], with `check` run right before each
    /// `send`: the guarded send, the retry after a steering
    /// refusal, and the older-fleet fallback after `session show`. A delete
    /// that commits during an earlier command of the attempt makes the next
    /// send stale: it does not run, and the worker reloads the payload.
    pub(super) async fn deliver_checked(
        &self,
        registration: &DeliveryChannelRegistration,
        channel_id: &str,
        payload: &DeliveryPayload,
        mention_source: Option<&str>,
        check: &super::SendCheck<'_>,
    ) -> Result<Attempt, SendStop> {
        let DeliveryChannelRegistration::Fleet {
            session,
            fleet_home,
            wake,
            content,
            ..
        } = registration
        else {
            return Ok(Attempt::refused());
        };
        let attempt_deadline = self.deadline;
        let budget = || {
            attempt_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(FLEET_COMMAND_TIMEOUT)
        };
        let home = fleet_home.as_deref();
        let input = if registration.fleet_format_json() {
            fleet_json_envelope(payload)
        } else if mention_source.is_some() {
            Ok(payload
                .fleet_prompt_with_mention_source(*content, mention_source)
                .into_bytes())
        } else {
            Ok(payload.fleet_prompt(*content).into_bytes())
        };
        let Ok(input) = input else {
            return Ok(Attempt::refused());
        };
        // Each `send` checks again after its process starts.
        if !self.fleet.known_old() {
            let no_steering = self.fleet.known_no_steering(channel_id);
            let (states, steer) = fleet_predicate(wake, !no_steering);
            if no_steering && states.is_empty() {
                // In particular, a wake list containing only `running` cannot
                // match once this channel has learned that steering is refused.
                // That is a refusal, not a wait: it counts as failing, so a
                // channel that can never deliver still degrades and escalates.
                return Ok(Attempt::retry(failure(DeliveryFailureReason::Refused)));
            }
            let mut send = vec!["send", session.as_str(), "-"];
            if steer {
                send.push("--steer");
            }
            send.extend(["--if-state", &states]);
            #[cfg(test)]
            check.hold(super::PauseAt::BeforeTheCheck).await;
            check.current()?;
            #[cfg(test)]
            check.hold(super::PauseAt::AfterTheCheck).await;
            match self.run_session(home, &send, Some(&input), check).await? {
                Ok(output) => match output.code {
                    Some(0) => return Ok(Attempt::Delivered),
                    // A stopped input with a flag refusal keeps the child's failure outcome.
                    Some(FLEET_USAGE_ERROR | FLEET_NO_SEND_OPTIONS) if output.cut => {
                        return Ok(fleet_failure(channel_id, session, &output));
                    }
                    // A CLI that rejects the guarded-send flags is older fleet.
                    Some(FLEET_USAGE_ERROR) => self.fleet.mark_old(),
                    // Exit 5 covers both missing daemon send options and a
                    // harness that rejects steering; only the former is a
                    // per-daemon compatibility decision.
                    Some(FLEET_NO_SEND_OPTIONS) => match classify_fleet_exit5(&output.stderr) {
                        FleetExit5Refusal::Incomplete => {
                            return Ok(fleet_failure(channel_id, session, &output));
                        }
                        FleetExit5Refusal::OlderFleet => self.fleet.mark_old(),
                        FleetExit5Refusal::NoSteering => {
                            self.fleet.mark_no_steering(channel_id);
                            let (states, _) = fleet_predicate(wake, false);
                            if states.is_empty() {
                                // A refusal, as above: never a wait.
                                return Ok(Attempt::retry(failure(DeliveryFailureReason::Refused)));
                            }
                            let retry = ["send", session, "-", "--if-state", &states];
                            if budget().is_zero() {
                                return Ok(Attempt::retry(failure(DeliveryFailureReason::Timeout)));
                            }
                            check.current()?;
                            return Ok(
                                match self.run_session(home, &retry, Some(&input), check).await? {
                                    Ok(output) if output.code == Some(0) => Attempt::Delivered,
                                    Ok(output) if output.code == Some(FLEET_STATE_MISMATCH) => {
                                        Attempt::Wait
                                    }
                                    Ok(output) => fleet_failure(channel_id, session, &output),
                                    Err(error) => Attempt::retry(run_failure(error)),
                                },
                            );
                        }
                    },
                    // Exit 4 (`state_mismatch`: the session is in no wake
                    // state, nothing happened) waits without counting toward
                    // the batch's failing time.
                    Some(FLEET_STATE_MISMATCH) => return Ok(Attempt::Wait),
                    _ => return Ok(fleet_failure(channel_id, session, &output)),
                },
                Err(error) => return Ok(Attempt::retry(run_failure(error))),
            }
        }
        if budget().is_zero() {
            return Ok(Attempt::retry(failure(DeliveryFailureReason::Timeout)));
        }
        if check.hosted_deadline.is_some() {
            check.current()?;
        }
        let output = match self
            .run_session(home, &["show", session], None, check)
            .await?
        {
            Ok(output) => output,
            Err(error) => return Ok(Attempt::retry(run_failure(error))),
        };
        if output.code != Some(0) {
            return Ok(fleet_failure(channel_id, session, &output));
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
            // `session show` succeeded but printed no JSON.
            return Ok(Attempt::retry(exit_failure(&output)));
        };
        // Fleet's session state is internally tagged, so `session show` gives
        // `"state": {"state": "idle"}` (with fields for running and failed);
        // a bare string is accepted too.
        let state = value
            .get("state")
            .or_else(|| value.pointer("/session/state"))
            .and_then(|state| state.as_str().or_else(|| state.get("state")?.as_str()));
        let allowed = match state {
            None => return Ok(Attempt::retry(exit_failure(&output))),
            Some("idle") => wake.contains(&FleetSessionState::Idle),
            Some("parked") => wake.contains(&FleetSessionState::Parked),
            Some("stopped") => wake.contains(&FleetSessionState::Stopped),
            // An older fleet cannot steer: a running session waits for a
            // turn boundary.
            _ => false,
        };
        if !allowed {
            // Waiting only makes sense when some listed state can be
            // delivered without steering. A wake list of only `running`
            // never can on an older fleet: that is a refusal, which counts
            // as failing (so the channel degrades and escalates), as after a
            // steering refusal.
            let deliverable = wake.iter().any(|state| {
                matches!(
                    state,
                    FleetSessionState::Idle
                        | FleetSessionState::Parked
                        | FleetSessionState::Stopped
                )
            });
            return Ok(if deliverable {
                Attempt::Wait
            } else {
                Attempt::retry(failure(DeliveryFailureReason::Refused))
            });
        }
        let send = ["send", session, "-"];
        // Fallback for a fleet without send options: a session stopping between
        // show and send can restart even without wake:stopped (§8.5).
        // No command starts without time left: a send that cannot finish
        // before the deadline is a retry, never a second send.
        if budget().is_zero() {
            return Ok(Attempt::retry(failure(DeliveryFailureReason::Timeout)));
        }
        check.current()?;
        Ok(
            match self.run_session(home, &send, Some(&input), check).await? {
                Ok(output) if output.code == Some(0) => Attempt::Delivered,
                Ok(output) => fleet_failure(channel_id, session, &output),
                Err(error) => Attempt::retry(run_failure(error)),
            },
        )
    }
}
