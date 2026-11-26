# Working on Tomte

Rules for everyone changing this repository, people and agents alike.
`Tomte` (`tomte`, alias `tm`) is an evidence-driven change authorization engine that employs coding agents.
Context: [docs/plan.md](docs/plan.md) (frozen v12 roadmap — context only; S1 truth lives in `docs/adr/`, `docs/spec/`, and `docs/plan/s1.md`; deferred items live in [docs/parking.md](docs/parking.md)).

## Core Architectural Rules

1. **Pure Core (`tomte-core`):** Zero I/O and zero wall-clock reads.
   - *Mechanically enforced:* `cargo-deny` bans `tokio`, `rusqlite`, `reqwest`, etc. in `tomte-core`; `clippy.toml` `disallowed-types` / `disallowed-methods` blocks `std::fs`, `std::net`, `std::process`, `std::time::SystemTime::now`, and `std::time::Instant::now` in `tomte-core`.
   - *Reviewer duty:* Catch any remaining ambient I/O (`std::env`, global mutable state, thread-local randomness).
2. **No Implicit State Machines:** Every lifecycle (`Intent`, `Launch`, `Attempt`, `Change`, and later `Decision`, `Incident`, `HostCordon`) is an explicit, typed Rust `enum` with exhaustive `match` transition tables — never boolean-flag soups or ad-hoc `if` chains. Every state, event, guard, refused transition, and wake condition is updated in [docs/spec/state-machines.md](docs/spec/state-machines.md) in the same PR.
3. **Single Authority Per Fact:** Git task refs (`refs/tomte/tasks/*`) own native task specs/deps; SQLite WAL owns execution state/intents/journal; Forge owns PR/merge state. Never build a fake Git+SQLite 2PC — reconcile via durable intents ([ADR-0001](docs/adr/0001-authority-and-recovery.md)).
4. **Registered Launch = Only Spawn Path:** Every agent/helper process is spawned through the Launch supervisor with an explicit fail-closed Isolation Manifest and immutable `generation` ([ADR-0002](docs/adr/0002-launch-and-stop-boundary.md)).
5. **TimedOut ≠ Failed:** Any timed-out external mutation enters `OutcomeUnknown` until an authoritative observer resolves it. Agent claims never settle authoritative verification or external effect completion.

## Governance & Quality Gates

- **Dual-Model Challenge Gate:** Every ADR, state-machine spec, TLA+ model, and slice plan that defines **authority, durability, or security boundaries** is challenged adversarially with **both `sol 6.2` and `astra 6.2`** (one round; findings either update the doc/S1 row or go to [docs/parking.md](docs/parking.md)).
- **TLA+ Before Mechanism:** Each TLA+ obligation named in [docs/spec/state-machines.md](docs/spec/state-machines.md) must pass TLC with its committed `.cfg` before implementing its corresponding Rust mechanism.
- **Mistake-Class Escalation Ladder:** When agents repeat a mistake twice, eliminate the whole class in strict order: **Architecture → Types → Lint whose error message names the fix → Test → Docs last**. Prove each new check fails on a real past mistake.
- **Rust Hygiene:** Pin `rust-toolchain.toml` and `Cargo.lock` (`--locked` everywhere). `unsafe_code = "forbid"` on first-party crates. Deny panics on daemon request paths (`unwrap_used`, `expect_used`, `panic`), unfinished code (`todo`, `unimplemented`), synchronous locks across `.await`, and stdout pollution in protocol binaries. Allow assertions in tests and printing in CLI binaries. Configure defect-class lints in `Cargo.toml` `[workspace.lints.clippy]` (`deny` for hard rules, `warn` only for active diagnostics — do not combine diagnostic `nursery` warnings with blanket `-D warnings` until promoted).
- **Benchmark Vetting:** Never report a build, link, disk, or perf number without checking host load (`uptime`/`nproc`), interleaving A/B runs, and verifying the work actually ran.

## Engineering Principles

- **Subtract before you add:** Prefer removing a branch or flag over adding a new layer.
- **Separate before serializing shared state:** Keep independent lifecycles and worktrees isolated; serialize only at explicit authority boundaries.
- **Make operations idempotent (or explicitly discoverable):** Every external intent carries a correlation key and a recovery table.
- **Migrate callers, then delete legacy APIs:** No compatibility shims before v1.0.
- **Test behavior, not implementation:** Every test names the realistic failure or invariant it protects.
- **Guard the context window:** Keep modules cohesive and small; put rules in the narrowest `AGENTS.md` that applies.

## Local Gate Commands (S1)

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo deny --locked check
cargo deny --locked --manifest-path crates/tomte-core/Cargo.toml --config crates/tomte-core/deny.toml check bans
scripts/prove-core-bans.sh   # after editing a clippy.toml or deny.toml
cargo nextest run --workspace --locked
```
