//! The `tomted` engine: the single writer of the SQLite WAL store and of the
//! native Git task refs (`refs/tomte/tasks/*`), with the journal-before-CAS
//! protocol and crash reconciliation of ADR-0001.
//!
//! All lifecycle decisions are made by `tomte_core`; this crate performs the
//! I/O around them. Stdout is never written (workspace lints and
//! `crates/tomted/clippy.toml`).

pub mod backup;
pub mod codec;
pub mod engine;
pub mod error;
pub mod git;
pub mod ids;
pub mod quiescence;
pub mod store;
pub mod task;

pub use engine::{Config, Engine, Mutation, NewTask, RecoveryNote, TaskView};
pub use error::{Error, Result};
