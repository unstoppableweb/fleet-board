//! Shape of `$BOARD_HOME/run/daemon.json` (§4).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use board_core::{StoreId, Timestamp};

/// Inclusive range of wire versions spoken by a daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolRange {
    /// Lowest supported version.
    pub min: u32,
    /// Highest supported version.
    pub max: u32,
}

/// Discovery record atomically written while the daemon is ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    /// Process id of the daemon.
    pub pid: u32,
    /// Daemon start time.
    pub started_at: Timestamp,
    /// Package version.
    pub version: String,
    /// Build identifier.
    pub build: String,
    /// Supported wire protocol versions.
    pub protocol: ProtocolRange,
    /// Stable id of the store.
    pub store_id: StoreId,
    /// Unix domain socket path.
    pub socket: PathBuf,
    /// Optional loopback HTTP URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_url: Option<String>,
}
