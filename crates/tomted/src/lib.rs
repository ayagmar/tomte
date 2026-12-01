//! `tomted` library.
//!
//! The engine (S1-05, ADR-0001) is the single writer of the SQLite WAL store
//! and of the native Git task refs (`refs/tomte/tasks/*`), with the
//! journal-before-CAS protocol and crash reconciliation. All lifecycle
//! decisions are made by `tomte_core`; this crate performs the I/O around
//! them.
//!
//! The Tier-1 Launch boundary (S1-07, ADR-0002 §1–2):
//! - [`host`]: fail-closed host capability probe.
//! - [`manifest`]: the explicit Isolation Manifest and its command line.
//! - [`supervisor`]: the only spawn path for Launch processes.
//! - [`sandbox`]: the in-sandbox Landlock helper (`tomted sandbox-exec`).
//! - [`workspace`]: the private Git clone.
//!
//! Linearized fencing and the independent stop (S1-08, ADR-0002 §4):
//! - [`fence`]: the atomic fence table and broker tokens.
//! - [`broker`]: each Launch's broker socket and the dispatch gate.
//! - [`reconcile`]: restart probing of registered Launches by scope name.
//! - [`daemon`] and [`control`]: `tomted serve` and its owner sockets.
//!
//! The trusted Git broker and forge intents (S1-09, ADR-0002 §3):
//! - [`trusted`]: the daemon-owned bare repository and candidate import.
//! - [`gitbroker`]: the broker dispatcher, journaled push and PR intents,
//!   lost-response reconciliation.
//! - [`forge`]: the GitHub client and the human-merge observer.
//!
//! Data minimization (S1-06, ADR-0001 §5):
//! - [`recorder`]: sanitized excerpts, opt-in raw records, the storage guard.
//! - [`capsule`]: the versioned replay capsule format.
//!
//! Stdout is never written (workspace lints and `crates/tomted/clippy.toml`).

pub mod artifacts;
pub mod backup;
pub mod broker;
pub mod capsule;
pub mod claude;
pub mod codec;
pub mod config;
pub mod control;
pub mod daemon;
mod dashboard;
pub mod engine;
pub mod error;
pub mod fence;
pub mod forge;
pub mod git;
pub mod gitbroker;
pub mod helper;
pub mod host;
pub mod ids;
mod lanes;
pub mod manifest;
pub mod observer;
pub mod pi;
pub mod quiescence;
pub mod reconcile;
pub mod recorder;
mod rehearsal;
pub mod sandbox;
mod scheduler;
pub mod session;
pub mod status;
pub mod store;
pub mod supervisor;
pub mod task;
pub mod telemetry;
pub mod trusted;
pub mod workspace;

mod attach;
mod cmd;
mod pty;

pub use attach::{MAX_SOCKET_PATH, REPLAY_BYTES};
pub use engine::{Config, Engine, Mutation, NewTask, RecoveryNote, TaskView};
pub use error::{Error, Result};
