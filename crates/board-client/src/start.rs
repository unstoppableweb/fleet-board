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

fn check_store_pin(value: Option<&std::ffi::OsStr>) -> Result<(), ClientError> {
    if let Some(value) = value
        && value
            .to_str()
            .and_then(|text| text.parse::<board_core::StoreId>().ok())
            .is_none()
    {
        return Err(ClientError::Spawn(
            "BOARD_DATABASE_STORE_ID is not a valid store id".into(),
        ));
    }
    Ok(())
}

/// Checks the launchd marker and the store pin before a manual start or restart.
///
/// Call this before stopping an existing daemon for a restart.
pub async fn check_daemon_start(home: &Path) -> Result<(), ClientError> {
    match start_policy(home).await {
        StartPolicy::Managed(marker) => Err(ClientError::Api(marker.refusal())),
        StartPolicy::Refuse(error) => Err(ClientError::Api(error)),
        StartPolicy::Allowed | StartPolicy::WarnFleet => {
            check_store_pin(std::env::var_os("BOARD_DATABASE_STORE_ID").as_deref())
        }
    }
}

/// Checks the start policy and warns before a process starts outside launchd.
///
/// Environment variable values never enter the warning.
pub async fn prepare_daemon_start(home: &Path) -> Result<(), ClientError> {
    check_store_pin(std::env::var_os("BOARD_DATABASE_STORE_ID").as_deref())?;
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

/// The names in this process's environment that the CLI removes before
/// it starts boardd: session variables, the agent token, the database
/// URLs and their file variables.
pub fn scrubbed_env_names() -> Vec<std::ffi::OsString> {
    scrubbed_names_in(std::env::vars_os().map(|(name, _)| name))
}

fn scrubbed_names_in(names: impl Iterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    names
        .filter(|name| board_core::delivery::scrubbed_start_env_name(name.as_os_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;

    #[test]
    fn the_agent_token_stays_with_the_client() {
        let token = OsString::from("BOARD_AGENT_TOKEN");
        assert_eq!(
            super::scrubbed_names_in([token.clone()].into_iter()),
            [token]
        );
    }

    #[test]
    fn the_store_pin_is_optional_and_uses_the_store_id_parser() {
        let pin = OsString::from(board_core::StoreId::new().to_string());
        assert!(super::check_store_pin(None).is_ok());
        assert!(super::check_store_pin(Some(&pin)).is_ok());
        for value in [OsString::new(), OsString::from_vec(vec![0xff])] {
            assert!(super::check_store_pin(Some(&value)).is_err());
        }
    }

    #[test]
    fn session_prefixes_match_os_bytes() {
        let names = [
            OsString::from_vec(b"FLEET_\xff".to_vec()),
            OsString::from_vec(b"CLAUDE_\xff".to_vec()),
        ];
        assert_eq!(super::scrubbed_names_in(names.clone().into_iter()), names);
    }

    /// The CLI start scrub removes the session names and the four
    /// secret database names. It keeps the schema, sslmode and CA file
    /// names.
    #[test]
    fn the_start_scrub_keeps_the_schema_and_mode_names() {
        let names = [
            "FLEET_SESSION_ID",
            "CLAUDE_CODE_TOKEN",
            "BOARD_DATABASE_OWNER_URL",
            "BOARD_DATABASE_OWNER_URL_FILE",
            "BOARD_DATABASE_URL",
            "BOARD_DATABASE_URL_FILE",
            "BOARD_DATABASE_SCHEMA",
            "BOARD_DATABASE_SSLMODE",
            "BOARD_DATABASE_CA_FILE",
            "BOARD_HOME",
        ];
        let removed = super::scrubbed_names_in(names.iter().map(OsString::from));
        assert_eq!(
            removed,
            names[..6].iter().map(OsString::from).collect::<Vec<_>>()
        );
    }
}
