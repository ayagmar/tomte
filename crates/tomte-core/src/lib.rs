//! Pure Tomte domain core.
//!
//! This crate performs no I/O and reads no clock. The bans are enforced by
//! `crates/tomte-core/clippy.toml` (std I/O, clocks, ambient environment) and
//! `crates/tomte-core/deny.toml` (I/O and runtime crates).

/// Tomte release version, shared by every binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
