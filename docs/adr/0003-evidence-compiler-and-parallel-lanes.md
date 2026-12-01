# ADR-0003: Evidence Compiler, Parallel Review + Draft CI Lanes, Bounded Rework, and Local Read-Only SSE

- **Status:** Accepted (S2, post `sol 6.2` + `astra 6.2` dual-model challenge)
- **Date:** 2026-12-01
- **Scope:** S2 multi-launch successor fencing, candidate-epoch replacement barrier, Evidence Compiler trust rules, parallel review + draft CI join, bounded rework, durable resource permits, Wait Ledger / Finish-First admission, and opt-in local-only dashboard stream.
- **Amends / Extends:** [ADR-0001](0001-authority-and-recovery.md), [ADR-0002](0002-launch-and-stop-boundary.md)

## Context

Slice 1 proved a durable, isolated single-task flow (`builder -> brokered push + PR -> human lands`). Moving to parallel review + CI lanes and bounded rework introduces five authority, concurrency, and security boundaries:
1. **Candidate replacement durability:** Pushing a rework commit and updating SQLite cannot be atomic. A crash between remote push and local state commit — or a concurrent human push — must never lose track of the true remote head or authorize review of an unpushed commit.
2. **Cross-lane coordination:** Same-role fencing alone does not prevent a CI failure and a reviewer failure from dispatching two competing rework builders, or a stale reviewer report from applying to a replacement candidate.
3. **Exact evidence binding:** Agent claims are untrusted, and a CI run fetched while `base` is `B2` does not prove it tested `(head, B2)` unless the observation proves the tested pair and trusted workflow/producer.
4. **Artifact & resource-permit races:** Mutable brief/report paths can be clobbered by a dying Launch; in-memory resource permits leak or double-admit across daemon restarts.
5. **Runtime & local UI boundaries:** A `pi` reviewer must be isolated from host agent state and workspace tampering, untrusted CI/review excerpts must not launder instructions into builder privileges, and a loopback HTTP/SSE stream is vulnerable to local readers and DNS rebinding without explicit auth and `Host`/`Origin` checks.

## Decision

### 1. Candidate-Epoch Barrier & Durable Replacement (`LaunchFencing.tla`)
- **Single authority per candidate epoch:** Every `Change` tracks a monotonic `epoch` bound to its current `CandidateEvaluated`. At most **one** rework/replacement operation may be admitted per epoch, recorded in the same SQLite transaction that closes the epoch's evidence join.
- **Stop-before-replace & cross-lane drain:** Before spawning a successor Launch (for rework or round-2 review), `tomted` fences all obsolete Launches for that epoch at `FenceTable`, confirms every obsolete scope is reaped (`Completed` or `Failed` — never `ReapUnconfirmed`), and resolves any outstanding mutation intents (`OutcomeUnknown` blocks readiness and replacement).
- **Durable rework push protocol (reusing ADR-0001):** When admitting rework for epoch `E` built on candidate head `H1`, `tomted` pins `expected_remote_old = H1` in SQLite at rework-admission time and **never refreshes it** on dispatch or retry. Before crossing `FenceTable`, candidate replacement dispatches a durable `RemotePush` intent persisting `(op_id, expected_remote_old = H1, candidate = new_oid, target_ref, generation)`, requiring an expected-old-head CAS on the remote. If a human pushes `H2` before dispatch or before the push lands, the CAS against `H1` mismatches and blocks replacement (leaving `H2` untouched and emitting no `CandidateReplaced`).
  - Confirmed push success -> emit `CandidateReplaced(new_candidate)` (advancing epoch, superseding prior evidence).
  - Confirmed rejection -> remain on prior epoch; route to `Parked` or bounded retry per Attempt budget.
  - `TimedOut` / crash -> `OutcomeUnknown` (blocks readiness; reconciled via authoritative remote observation; never silently overwrites a divergent remote head; `OwnerResolved` stops automation or records manual resolution without fabricating proof).
- **Immutable generation-scoped artifacts:** Briefs and reports use immutable generation-scoped paths (`launch-<id>-g<gen>-brief.md`, `launch-<id>-g<gen>-report.md`). `tomted` writes the brief, persists one durable active-generation reference in SQLite only after confirmed reap of prior scopes, and spawns strictly through the registered Launch path. A dying Launch cannot clobber a successor's brief or report.
- **TLA+ gate (S2-01):** `docs/spec/tla/LaunchFencing.tla` must verify `ReplacementUniqueness`, `StaleEvidenceExclusion`, `UnknownOutcomeExclusion`, `ResourceSafety`, and `RestartSafety` (including negative guard mutations) in TLC before S2 multi-launch Rust code lands.

### 2. Evidence Compiler & Claim-Specific Trust Rules (`tomte-core`)
- Every authorization-relevant fact is compiled into a typed `EvidenceRecord` in pure `tomte-core`, strictly bound to `(repo, pr_number, head_sha, base_sha, epoch)`:
  - **Builder claims** (`ClaimedTestsPassed`, `ClaimedReady`): **untrusted** — never satisfy any readiness or review gate; recorded only as Class 1/2 diagnostics.
  - **Forge Draft CI** (`DraftCiVerdict`): authoritative only when fetched by `tomted`'s trusted forge observer and proving: exact tested `(head_sha, base_sha)` (or verified merge commit), expected trusted workflow/producer from policy, run attempt, and complete required leaves. Distinguishes a draft-policy gate refusal carrying positive required-leaf evidence from a real leaf failure. If any required binding is unavailable, the compiler returns `Unknown`, never `Pass`.
  - **Independent Review** (`ReviewVerdict`): authoritative only when produced by a `reviewer` Launch with a **distinct `launch_id`, distinct isolated workspace, and non-builder role**, bound to the exact reviewed `(head_sha, base_sha, epoch)`.
- **Strict dual-ref invalidation:** Movement of **either** `head_sha` **or** `base_sha` supersedes both Draft CI and Review evidence for that epoch. Freshness is rechecked before consuming any join. Late reports from obsolete epochs may be retained as history but never satisfy current readiness.

### 3. Parallel Review + Draft CI Join, Bounded Rework & Injection Containment
- Once `Change` enters `OpenPrepared(candidate, epoch)`, `tomted` runs two lanes in parallel:
  1. **Draft CI lane:** polls GitHub check-runs/annotations for the candidate.
  2. **Review lane:** spawns one isolated `reviewer` Launch (`pi` with configured model/effort, e.g. `gpt-6.2-astra` or `gpt-6.2-sol` at `medium`). *(Optional parallel second reviewer is parked to S3; seat identities remain explicit so S3 extends without schema breakage.)*
- **Round discipline & durable Attempt budgets:**
  - Review state belongs to `(pr_number, epoch)`, while **Attempt budgets** (max launches, max rework rounds) live durably on the `Attempt` across `CandidateReplaced` and `park`/`resume` and never reset on push. Acceptance is deduplicated on replay.
  - Low-risk changes (explicitly matched by policy, zero vetoed paths) cap at **1 round**; standard changes cap at **2 rounds** (round 2 is explicitly a scoped re-check of round 1's findings on the new head).
  - **No inherited pass:** If a rework push expands beyond re-check scope or touches a vetoed path, adequate review is required within remaining budget or the Attempt parks for the owner.
- **Direct builder failure routing & prompt-injection containment:** Failures route on **typed verdict codes**, never raw prose. CI/review excerpts passed to a rework builder are bounded, sanitized (Class 2), and explicitly labeled as untrusted diagnostic data — never interpolated into shell commands, Launch manifests, or broker requests.

### 4. `pi` Runtime Isolation & Durable Host Resource Permits
- **`pi` Tier-1 manifest:** Enforces clean isolated `HOME`/config, zero inherited host agent sockets, extensions, or session stores, and provider credentials isolated from workspace commands. If the host/adapter cannot satisfy this manifest, launch is refused fail-closed.
- **Durable resource permits (`heavy`, `browser`):** Permits are reserved in SQLite bound to `(launch_id, generation)` **before** spawn, reconstructed on daemon restart before admitting new work, and released only on confirmed scope reap or authoritative absence (never on timeout). A `ReapUnconfirmed` scope retains its permit until resolved.

### 5. Wait Ledger & Finish-First Admission
- `tomted` persists immutable wait-start timestamps per eligible `Attempt`/`Change` (immune to duplicate reports or clock rollback).
- The pure scheduler in `tomte-core` ranks **only eligible** work strictly Finish-First with deterministic tie-breaking: (1) bounded-cadence reconciliation of unresolved intents & draining launches (a permanently unknown intent cannot starve unrelated work), (2) rework / round-2 review on open Changes ordered by longest wait age, (3) round-1 review on newly prepared Changes, (4) fresh Tasks from `Ready`.

### 6. Opt-In Local-Only Dashboard (`127.0.0.1` HTTP + SSE, S2b)
- Disabled by default (`--dashboard` opt-in). Bound strictly to `127.0.0.1`.
- Authenticated with an owner-scoped session token (never in URL query strings or logs), validating exact `Host` and browser `Origin` headers (denying cross-origin access and DNS rebinding).
- Exposes only an explicit allowlist of Class 1/2 derived projection fields (Now / Work / Waits / Why / Evidence) with snapshot resync on SSE disconnect; zero mutation endpoints and zero business logic in the Svelte 5 + Bits UI frontend.

## Consequences
- **Positive:** Parallel review + CI cuts wall-clock latency; candidate-epoch barriers and immutable generation-scoped paths eliminate cross-lane and dying-launch races; strict `(head, base)` + trusted-producer binding prevents false-green joins.
- **Trade-offs:** Adds SQLite schema v6 (`attempt_events`, `evidence_records`, `review_rounds`, `resource_permits`, `wait_ledger`) and `LaunchFencing.tla`.
- **Parked to S3 (`docs/parking.md`):** Optional parallel second reviewer, hard cross-runtime token budgets, live adopted-scope `OwnerReauthorized` (S2 keeps safe drain-only restart recovery), and daemon-routed task writes.
