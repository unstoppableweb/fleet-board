//! The single integration test binary for `board-blob`: the backend
//! conformance suite run on the local backend and on the hosted backend
//! against a disposable local server, and the local backend's own security
//! cases.

mod conformance;
mod gcs;
mod local_security;
