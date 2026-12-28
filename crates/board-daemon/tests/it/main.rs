//! The single integration test binary for `board-daemon` (docs/agents/rust.md
//! "Testing"): one module per area, so the crate links one test binary.

mod attachments;
mod history;
mod milestones;
mod redaction;
mod retry;
mod startup_handoff;
