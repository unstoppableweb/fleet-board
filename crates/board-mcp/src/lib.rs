//! fleet-board's MCP surface (ARCHITECTURE §8.3, ADR 0002).
//!
//! The tool registry, argument decoding into [`board_protocol::RequestBody`],
//! result and error mapping, the unread notice, manifest gating and bounded
//! inline waits. It is transport-neutral: each transport implements
//! [`Backend`] (`board mcp` over `board-client`; `/mcp` over the kernel), so
//! no board logic lives here and every call is authorized by the daemon.

mod backend;
mod events;
mod result;
mod server;
mod tools;
mod toolset;

pub use backend::{
    Backend, InboxWaitFilter, InboxWaitMatch, LogWatch, MissedFlag, TaskCondition, TaskWaitEnd,
    TaskWaitTarget,
};
#[cfg(feature = "test-support")]
pub use events::ManualHeartbeat;
pub use events::{EVENTS_DRAFT, StreamTiming, event_type_names};
pub use result::{UNREAD_META_KEY, redact_text, unknown_outcome};
pub use server::{
    DaemonLimits, MAX_AGENT_STREAMS, MAX_DAEMON_POLLS, MAX_DAEMON_STREAMS, MAX_DAEMON_WAITS,
    MAX_IN_FLIGHT_CALLS, MAX_OPEN_WAITS, McpServer, ServeError, SharedLimits, StdioEnd,
};
pub use tools::{
    DEFAULT_WAIT_SECS, MAX_WAIT_SECS, NEVER_EXPOSED, NOT_YET_EXPOSED, tool_definitions, tool_names,
    toolset_of,
};
pub use toolset::{Toolset, Toolsets, UnknownToolset};

#[cfg(test)]
mod tests;
