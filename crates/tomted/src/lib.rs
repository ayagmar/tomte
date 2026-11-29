//! `tomted` library: the Tier-1 Launch boundary (S1-07, ADR-0002 §1–2).
//!
//! - [`host`]: fail-closed host capability probe.
//! - [`manifest`]: the explicit Isolation Manifest and its command line.
//! - [`supervisor`]: the only spawn path for Launch processes.
//! - [`sandbox`]: the in-sandbox Landlock helper (`tomted sandbox-exec`).
//! - [`workspace`]: the private Git clone.

pub mod host;
pub mod manifest;
pub mod sandbox;
pub mod supervisor;
pub mod workspace;

mod attach;
mod cmd;
mod pty;

pub use attach::{MAX_SOCKET_PATH, REPLAY_BYTES};
