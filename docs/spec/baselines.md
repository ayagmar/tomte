# Build and Disk Baselines (S1-03)

Recorded 2026-11-26 on the S1-03 skeleton: three crates, no third-party dependencies. These numbers are the starting point to compare against once S1-05 adds tokio and rusqlite, not a performance claim.

Re-record with `scripts/baseline.sh [rounds] [scratch-dir]`. It gives every run a fresh target directory and an empty `CARGO_HOME`, so only the repo's `.cargo/config.toml` applies and the owner's sccache wrapper and linker settings are out of the picture. Variants run interleaved (ABCD, then DCBA) so load drift hits each one equally.

## Host

| | |
|---|---|
| Kernel | Linux 7.3.4-arch1-2, x86_64 |
| CPUs (`nproc`) | 32 |
| Toolchain | rustc 1.99.0 (b940084d7 2026-09-28), from `rust-toolchain.toml` |
| Linkers | clang driver; mold 3.0.0 or GNU ld (bfd) |
| Load (`uptime`) | 1-minute load 45 to 60 during the runs (other owner workloads: Java and Node processes). The host was oversubscribed and single runs of one variant differed by up to 2x (mold cold build: 0.30 to 0.57 s), so compare medians. |

## How each run was checked

A run counts only if all of these hold, otherwise the script exits non-zero:

- the cold build compiled exactly 3 crates, the no-op build compiled 0, and the rebuild after `touch crates/tomte-core/src/lib.rs` compiled 3;
- `target/debug/tomte` and `target/debug/tomted` exist;
- the `.comment` section of `tomte` names mold for mold variants, and names neither mold nor lld for the bfd variant (GNU ld leaves no signature).

## Results

6 rounds per variant, `cargo build --workspace --all-targets --locked`, dev profile, incremental on. Times are wall-clock seconds: median (min to max).

| Variant | Cold build | No-op build | Rebuild after touching tomte-core | `target/` size | `tomte` binary |
|---|---|---|---|---|---|
| `repo-config` (repo `.cargo/config.toml` only: clang + mold, `line-tables-only`) | 0.38 (0.35 to 0.43) | 0.05 (0.05 to 0.06) | 0.35 (0.27 to 0.38) | 41.9 MB | 4.58 MB |
| `mold` (`RUSTFLAGS=-Clink-arg=-fuse-ld=mold`) | 0.41 (0.30 to 0.57) | 0.06 (0.05 to 0.07) | 0.38 (0.27 to 0.64) | 41.9 MB | 4.58 MB |
| `bfd` (`RUSTFLAGS=-Clink-arg=-fuse-ld=bfd`) | 0.30 (0.27 to 0.34) | 0.06 (0.06 to 0.07) | 0.26 (0.24 to 0.26) | 41.6 MB | 4.52 MB |
| `full-debug` (mold, `CARGO_PROFILE_DEV_DEBUG=true`) | 0.39 (0.30 to 0.44) | 0.06 (0.05 to 0.06) | 0.37 (0.33 to 0.56) | 42.8 MB | 4.62 MB |

Most of `target/` is `debug/deps` (37.7 MB): the two binaries plus four test harnesses, each statically linking std.

## Gate timings

The S1 gate, with an empty `CARGO_HOME` and target directory, run once cold and then once warm (1-minute load about 63):

| Command | Cold | Warm |
|---|---|---|
| `cargo fmt --check` | 0.06 s | 0.05 s |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | 0.14 s | 0.09 s |
| `cargo deny --locked check` (cold run includes the advisory-db fetch, 7.7 MB) | 0.99 s | 0.73 s |
| `cargo deny --locked --manifest-path crates/tomte-core/Cargo.toml --config crates/tomte-core/deny.toml check bans` | 0.12 s | 0.13 s |
| `cargo nextest run --workspace --locked` | 0.65 s | 0.17 s |

Target directory after the cold gate: 35 MB.

## What this says

- At this size mold is slower than GNU ld: about 0.1 s worse on cold and touch rebuilds. A likely reason: a 4.5 MB link is too small for mold's parallelism to pay off on a host with no idle cores. mold stays because the plan expects the win once the dependency graph grows. Re-run `scripts/baseline.sh` when S1-05 lands; if bfd still matches or beats mold there, drop mold from `.cargo/config.toml`.
- `line-tables-only` against full debug info saves 0.9 MB of `target/` (2%) here. The gap should widen with dependencies, though `[profile.dev.package."*"] debug = false` already strips their debug info.
- sccache is not part of these numbers or of CI yet. The plan wants CI caches isolated by trust level, which needs its own design.
