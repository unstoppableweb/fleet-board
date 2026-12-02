//! Local policy for starting a daemon that can belong to launchd.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use board_protocol::{ApiError, ErrorCode};
use serde::Deserialize;
use serde_json::json;

use crate::{
    ClientError, ConnectOptions, DaemonInfo, PID_PROBE_TIMEOUT, STARTUP_POLL_INTERVAL,
    STARTUP_TIMEOUT, Welcome, connect_existing, process_is_alive,
};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

enum StartPolicy {
    Allowed,
    WarnFleet,
    Managed(LaunchdMarker),
    Refuse(ApiError),
}

#[derive(Deserialize)]
struct LaunchdMarker {
    manager: Manager,
    label: String,
    domain: String,
    plist: PathBuf,
}

#[derive(Deserialize)]
enum Manager {
    #[serde(rename = "launchd")]
    Launchd,
}

impl LaunchdMarker {
    fn refusal(self) -> ApiError {
        let Self {
            manager: Manager::Launchd,
            label,
            domain,
            ..
        } = self;
        let kickstart = format!("launchctl kickstart -k {domain}/{label}");
        ApiError::with_details(
            ErrorCode::Unavailable,
            format!(
                "boardd for this BOARD_HOME uses the launchd agent {label}. \
                 This client does not start it here. Start or restart it with `{kickstart}`."
            ),
            Some(json!({"reason": "launchd_agent", "label": label, "kickstart": kickstart})),
            false,
        )
    }

    fn valid(&self) -> bool {
        !self.label.is_empty()
            && self
                .label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && self
                .domain
                .strip_prefix("gui/")
                .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
            && self.plist.is_absolute()
    }
}

async fn start_policy(home: &Path) -> StartPolicy {
    let path = home.join("launchd.json");
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return if std::env::vars_os()
                .any(|(name, _)| name.as_encoded_bytes().starts_with(b"FLEET_SESSION_"))
            {
                StartPolicy::WarnFleet
            } else {
                StartPolicy::Allowed
            };
        }
        Err(_) => return StartPolicy::Refuse(marker_error(&path)),
    };
    match serde_json::from_slice::<LaunchdMarker>(&bytes) {
        Ok(marker) if marker.valid() => StartPolicy::Managed(marker),
        _ => StartPolicy::Refuse(marker_error(&path)),
    }
}

fn marker_error(path: &Path) -> ApiError {
    ApiError::with_details(
        ErrorCode::Unavailable,
        format!(
            "board cannot read a valid launchd marker at {}. \
             board does not start boardd here. See docs/macos-launchd.md.",
            path.display()
        ),
        Some(json!({"reason": "launchd_agent"})),
        false,
    )
}

/// Refuses a manual start or restart when the home has a launchd marker.
///
/// Call this before stopping an existing daemon for a restart.
pub async fn check_daemon_start(home: &Path) -> Result<(), ClientError> {
    match start_policy(home).await {
        StartPolicy::Managed(marker) => Err(ClientError::Api(marker.refusal())),
        StartPolicy::Refuse(error) => Err(ClientError::Api(error)),
        StartPolicy::Allowed | StartPolicy::WarnFleet => Ok(()),
    }
}

/// Checks the start policy and warns before a process starts outside launchd.
///
/// Environment variable values never enter the warning.
pub async fn prepare_daemon_start(home: &Path) -> Result<(), ClientError> {
    match start_policy(home).await {
        StartPolicy::Managed(marker) => Err(ClientError::Api(marker.refusal())),
        StartPolicy::Refuse(error) => Err(ClientError::Api(error)),
        StartPolicy::Allowed => Ok(()),
        StartPolicy::WarnFleet
            if std::env::var_os("BOARD_NOTICE").as_deref() == Some(std::ffi::OsStr::new("0")) =>
        {
            Ok(())
        }
        StartPolicy::WarnFleet => {
            // This operator warning must reach stderr without a tracing subscriber.
            // A closed stderr must not prevent an otherwise permitted start.
            let _ = writeln!(
                io::stderr(),
                "board: warning: starting boardd from a fleet session. \
                 fleetd may refuse its deliveries as an unverified caller. \
                 Run boardd under launchd: see docs/macos-launchd.md"
            );
            Ok(())
        }
    }
}

// Read only: taking the lock here could make the starting launchd process exit 3.
pub(super) async fn connect_managed(
    options: &ConnectOptions,
) -> Result<Option<(DaemonInfo, Welcome)>, ClientError> {
    let marker = match start_policy(&options.home).await {
        StartPolicy::Managed(marker) => marker,
        StartPolicy::Refuse(error) => return Err(ClientError::Api(error)),
        StartPolicy::Allowed | StartPolicy::WarnFleet => return Ok(None),
    };
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let pid = tokio::fs::read_to_string(options.home.join("run/boardd.lock"))
        .await
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok());
    let Some(pid) = pid else {
        return Err(ClientError::Api(marker.refusal()));
    };
    if !matches!(
        timeout(PID_PROBE_TIMEOUT, process_is_alive(pid)).await,
        Ok(Ok(true))
    ) {
        return Err(ClientError::Api(marker.refusal()));
    }
    loop {
        match timeout_at(deadline, connect_existing(options)).await {
            Ok(Ok(Some(ready))) => return Ok(Some(ready)),
            Ok(Ok(None) | Err(ClientError::Io(_))) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        }
        if Instant::now() >= deadline {
            break;
        }
        sleep_until((Instant::now() + STARTUP_POLL_INTERVAL).min(deadline)).await;
    }
    let mut error = marker.refusal();
    error.message = format!(
        "boardd did not become ready in {} s. See {}. {}",
        STARTUP_TIMEOUT.as_secs(),
        options.home.join("logs/boardd.log").display(),
        error.message,
    );
    Err(ClientError::Api(error))
}

/// The names in this process's environment that a started boardd must not
/// inherit (`FLEET_*`, `CLAUDE_*`), so its `ps eww` output
/// never shows a fleet session credential. Values are never read.
pub fn scrubbed_env_names() -> Vec<std::ffi::OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            name.to_str()
                .is_some_and(board_core::delivery::scrubbed_env_name)
        })
        .collect()
}
