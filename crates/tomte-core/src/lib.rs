//! Pure Tomte domain core.
//!
//! This crate performs no I/O and reads no clock. The bans are enforced by
//! `crates/tomte-core/clippy.toml` (std I/O, clocks, ambient environment) and
//! `crates/tomte-core/deny.toml` (I/O and runtime crates).
//!
//! The S1 lifecycles live here as explicit enums with exhaustive transition
//! tables (`docs/spec/state-machines.md`): [`intent`], [`launch`],
//! [`attempt`] and [`change`], plus the [`fence`] decision rule, the
//! [`why`] explanation tree, and the data minimization rules in [`record`]. Every transition match lists its events; a `_`
//! arm would let a new event slip through unhandled, so the lint below
//! rejects it.
#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

pub mod attempt;
pub mod change;
pub mod evidence;
pub mod fence;
pub mod ids;
pub mod intent;
pub mod launch;
pub mod record;
pub mod review;
pub mod schedule;
pub mod seat_review;
pub mod shift;
pub mod task_graph;
pub mod why;
pub mod write_paths;

/// Tomte release version, shared by every binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
