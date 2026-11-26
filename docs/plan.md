# Tomte — Final Build-Ready Master Plan (v12)

**Product:** **Tomte** (`tomte`, alias `tm`) — open-source (`MIT OR Apache-2.0`), local-first Rust software factory for coding agents.
**Status:** **FINAL, BUILD-READY SPECIFICATION.** Synthesizes all design rounds, `brand-neon.md`, `sol 6.2` (`tomte-challenge-v8-sol.md`), `gpt-6.2-astra` architectural challenge (`tomte-challenge-v10-astra.md`), `gpt-6.2-astra` bird's-eye flow/UX review (`tomte-birdeye-astra.md`), and 6 battle-tested operational lessons from the live `fretboard` factory.
**No code or repo yet.** Ready to create `ayagmar/tomte` and start Slice 1 on a disposable synthetic Git fixture + real GitHub draft-CI & merge-queue probe.

---

## 1. Thesis, Core Invariants & Brand

> **Tomte is not fundamentally an agent orchestrator. It is an evidence-driven change authorization engine that happens to employ coding agents — designed around finishing a shift usefully, not keeping agents busy.**

### Two Non-Negotiable Release Criteria
1. **Authorization & Crash Criterion:** After a base change, disconnect, plugin failure, or daemon crash, Tomte still says *exactly* what remains authorized — and refuses everything else.
2. **Unattended Shift Invariant:** Every active item has a **next action, an accountable consumer, and a condition or deadline for waking it**; otherwise it is explicitly parked with a reason. *(Waiting for CI is legitimate; waiting for someone to notice CI finished is a defect.)*

### Governance Rule (Mandatory)
- **Dual-Model Challenge Gate:** Every ADR, specification, and plan document in Tomte must be challenged adversarially with **both `sol 6.2` and `astra 6.2`** before implementation starts.
- **No Implicit State Machines:** Every lifecycle (`Attempt`, `Launch`, `Change`, `Decision`, `Intent`, `Incident`, `HostCordon`) is an explicit, typed Rust `enum` with exhaustive transition tables (zero boolean-flag soups), documented in `docs/spec/state-machines.md`, with small TLA+ models checking the 3 highest-stakes machines (landing authorization binding, outbox/intent crash recovery, launch generation fencing).
- **Structured Mistake-Class Elimination & Agentic Principles (`AGENTS.md`):** Repeated agent mistakes (≥2 occurrences) graduate in strict order: **Architecture → Types → Lint naming the fix → Test → Docs last**. Core principles: subtract before adding, separate before serializing shared state, make operations idempotent, migrate callers then delete legacy APIs, guard the context window, test behavior not implementation, and vet all benchmarks (`uptime`/load, interleaved A/B, verify work ran).

### Locked Identity (`brand-neon.md`)
- **Name & CLI:** **Tomte** (`tomte`, alias `tm`).
- **Mark & Status Glyph:** **Hooded Lantern** (`◬` / `[▲]`) + 20 px faceless geometric status glyph (`working`, `waiting`, `needs-you`, `done`, `error`).
- **Palette & Typography:** Warm paper instrument (Light `#F6F4EF` / `#FFFFFF` / `#1A1917` / `#A84A08`) and night-watch slate (Dark `#121315` / `#1B1D20` / `#ECEAE4` / `#F0A04B`), WCAG AA status tokens, IBM Plex Sans + JetBrains Mono, tabular numerals, `cubic-bezier(0.2, 0, 0, 1)` 150 ms.
- **Platform:** Linux first (systemd, Landlock/`bwrap`, rootless Podman). macOS and multi-machine execution are post-core expansion milestones. Windows via WSL only.

---

## 2. The Whole-Shift Flow (Daytime → Overnight → Morning)

1. **Daytime Intake:** Owner names an outcome and how they will recognize it. A planner checks dependencies, acceptance criteria, scope, and required authority. Missing product judgment becomes one concrete question; missing mechanical context becomes a bounded investigation, not homework for the owner.
2. **Shift Rehearsal (Before Leaving):** `tomte rehearse` runs the real admission rules against current dependencies, Autonomy Envelopes, and host/runner capacity (*"What can finish by morning if the laptop is unavailable?"*) — separating certain exclusions from timing estimates. Owner authorizes the bounded shift once; outages or exhausted budgets may narrow the shift, never widen it.
3. **Finish-First Execution & Parallel Lanes:** Scheduler reserves downstream reviewer and verifier capacity before filling every builder slot (*"Builder intentionally idle: another start would queue behind 3 unreviewed changes"*). Every push immediately starts **parallel independent review + eligible draft CI**, keyed to the same immutable candidate. Neither lane's success hides the other's failure; *"not configured"* is never *"passed"*.
4. **Autonomous Self-Healing & Bounded Recovery:**
   - Code/check failure → durable repair assignment routed **directly to the active builder generation** (or authorized successor) without waiting on an orchestrator/human.
   - Ambiguous retry (e.g., HTTP 500 on rerun) → enters reconciliation (`OutcomeUnknown`); retry budget charges **only confirmed accepted retries**, never transport errors.
   - Suspect/throttled runner → thermal telemetry + same-head differential results trigger a precautionary **`host × capability` cordon** with cooldown + bounded canary (never claiming a reroute where runner placement isn't controlled).
   - Ambiguous product choice → parks *that* item with a **Question Deadline**; independent work continues uninterrupted.
5. **10-Second Morning Triage:** Now opens as a **Shift Handoff** (not a tiled metrics wall) answering in order: *What shipped? What needs me? Is it safe to leave running?* Recovered incidents sit underneath, never cluttering the inbox.
6. **Verified Landing & Outcome Receipt:** Passing both draft lanes makes a head eligible to advance, not authorized to land. Re-evaluate the actual integration candidate under active policy. Count delivery only after `LandingObserved` + acceptance conditions, attaching a human-readable **Outcome Receipt** alongside the signed **Change Capsule**.

---

## 3. Authoritative Lifecycles & Single-Authority Stores

Visible task status (`Inbox → Ready → Queued → Active → Review → Landing → Done | Parked`) is a **derived projection**, never authoritative state.

| Entity | Owns |
|---|---|
| **Task** (`WorkItem`) | Specification, dependencies, acceptance criteria, origin vs purpose, home binding |
| **Attempt** | Bounded effort with explicit **Attempt Budgets** (max launches, review rounds, elapsed time, cost, no-progress iterations) |
| **Launch** | **Only supported spawn path** for every role (`planner`, `builder`, `reviewer`, `investigator`, `verifier`, `resolver`): owning Attempt, isolation manifest, generation, completion destination, ack deadline; separates `process_exited`, `report_available`, and `report_consumed` |
| **Change** | Branch + PR lifecycle linking one or more Tasks |
| **CandidateEvaluated** *(immutable)* | Exact integration candidate (`pr_head_sha`, `tree_oid`, `target_base_sha`, `merge_group_sha`, `metadata_hash`) |
| **LandingObserved** *(separate event)* | Authoritative forge observation of actual `landed_sha` and target ref update |
| **Evidence** | `(subject, claim, observer, producer_identity + digest, input_bindings, execution_policy, outcome, freshness)` |
| **Decision** | Human authorization bound to `(repo, target_ref, candidate_id, task_spec_rev, policy_digest, evidence_set, expiry)` |
| **Intent** | External effect lifecycle (`Pending → Executing → ObservedApplied \| ObservedRejected \| OutcomeUnknown → Resolved`) with pending reservation vs accepted retry vs transport limit |
| **Incident** | Operational failure, `host × capability` cordon state, blast radius, suppression, recovery condition |

### Single Authority Per Fact & S1 Crash Recovery
- Native task spec & deps → **Git task store** (`refs/tomte/tasks/*`, single writer `tomted`).
- Execution state, attempts, intents, decisions → **SQLite WAL** (single writer thread; explicit WAL growth, checkpoint, durability, retention).
- Foreign issue status → **Foreign tracker**; PR & merge status → **Forge**; Views → **Rebuildable projection**.
- **No fictional Git+SQLite 2PC:** Journal `(op_id, expected_old_oid, expected_new_oid)` before conditional ref update, reconcile observable state on crash; mismatch raises an Incident rather than overwriting owner work.
- **Independent Supervisor Stop Path:** `tomte stop` / `Emergency Stop` fences capabilities and reaps scopes even if SQLite is wedged or the state disk is full, reporting separately what was fenced, what stopped, and what external outcomes remain unknown.

---

## 4. Signature Differentiators & Engine Mechanisms

- **Evidence Compiler & Claim-Specific Trust Rules:** Declarative, versioned authorization predicate graph shared across engine, `tomte why`, dashboard, and Change Capsules. Owner policy names which producers satisfy which predicates; a candidate can change its tests, never the verifier or policy deciding sufficiency.
- **Landing Bound to Actual Merge-Group Candidate:** Enqueueing ≠ authorizing landing. GitHub Merge Queue requires the Tomte check on the actual merge-group candidate under verified branch rules. If the forge cannot enforce the condition, offer **human landing** — never an unsafe local check-then-merge fallback.
- **Autonomy Envelopes:** Scoped, time- and cost-bounded authorization rules replacing blunt auto-merge.
- **Finish-First Admission & Wait Ledger:** Reserve downstream review/CI capacity first; attribute critical-path elapsed time to actionable waits (reviewer unavailable, runner cordoned, owner judgment, unconsumed result), counting overlapping review+CI once.
- **Shift Rehearsal & Policy Shadow Mode:** *Shift Rehearsal* previews tonight's plan against live capacity/envelopes; *Policy Shadow Mode* replays a proposed `tomte.toml` against 30 days of historical capsules.
- **Question Deadlines & Diagnostic Experiment Selector:** Tell the owner *when* an answer blocks progress; when a failure has competing explanations, propose the cheapest authorized distinguishing experiment (e.g., same head on healthy runner) before blind retries.
- **Backlog Churn Control:** Issue creation is an admission decision. Tiny in-scope findings within budget fix in-PR (rerunning affected obligations); otherwise attach to **one open maintenance item per normalized failure class** with atomic dedup and split support.
- **Progress Accounting, Outcome Receipts, Change Capsules & Incident Packs:** Deterministic loop detection, human-readable Outcome Receipts, signed portable Change Capsules (`tomte bundle`), and sanitized Reproducible Incident Packs for regression tests.

---

## 5. Proven Execution Boundary, Confidentiality & Extension Contracts

- **Cross-Launch Isolation (Proven in S1 with 2 Simultaneous Launches):** Explicit PID, socket, filesystem (read + write), credential, and network boundaries. Fail-closed **Isolation Manifest**; constrained privilege helper; daemon-owned git config/metadata in the local git broker (never executing candidate hooks/helpers/filters). Fence capabilities at admission, revoke **before** stopping scope, reconcile in-flight writes.
- **Confidentiality Disclosure:** `tomte init` discloses which hosted LLM providers receive source/prompts/tool output (transparency, not enforcement).
- **Four Tight Extension Contracts:**
  1. **Notification Hooks ≠ Custom Verifiers:** Hooks consume a bounded durable outbox (never blocking auth); Verifiers run under a separate evidence contract with zero notification creds, bounded concurrent stdout/stderr draining, and reaped scopes.
  2. **Runtime & Host Adapters:** Built-in PTY (default), `herdr`, `herdr-core`, `tmux`; Claude, pi, codex, Gemini; opt-in ACP after a measured capability matrix. Distinguish requested vs demonstrated guarantees.
  3. **Trackers:** Bind to `(installation, project, immutable_id)`; outages never turn the backlog into an empty authoritative snapshot.
  4. **Declarative Plugin Panels:** Bounded typed data only (no HTML, remote-asset Markdown, arbitrary URLs, ANSI escapes, or action IDs); host-owned chrome stamps producer identity; wire-schema fixture tests.

---

## 6. Zero-Slop Five-Question Dashboard (Svelte 5 + Bits UI)

- **Stack & Stream:** Svelte 5 + Bits UI (validated on a representative streaming screen, ADR-0002), single plain typed event reducer + `$derived` views (`$effect` only for external subscriptions with cleanup), runtime JSON validation at wire ingress, epoch + high-water cursor snapshot/delta SSE (coalesce gauges, **never** decisions/revocations/acks). **Impeccable** in `Operate` mode (dashboard) and `Persuade` mode (Astro site).
- **One Vocabulary, Honest States:** Reserve strong color for action-required states; show stale/unknown observations with age and text (never a dim green dot or fabricated `%`); never let live row reordering shift a destructive button under the pointer.
- **Separate Product Delivery vs Factory Maintenance Lanes:** Track **origin** separately from **purpose** across the same time window — never a combined "tasks completed" vanity headline.

| View | Primary Question & Design |
|---|---|
| **Now (Shift Handoff)** | *What shipped? What needs me? Is it safe to leave running?* Product outcomes landed/prepared, Decisions ordered by consequence & Question Deadline (inline evidence, exact approval scope, stable ordering while acting), reduced-capacity host banners. |
| **Work** | *Is this outcome moving?* One row per outcome expanding to attempts, parallel review/CI lanes for current head, last material change vs activity, and next wake condition. |
| **Fleet** | *Where is usable capacity?* Grouped by **host and capability** (not agent brand): telemetry freshness, thermal/throttling, queue pressure, cordon reason, recovery condition, and *every* Launch (including finished investigators awaiting consumption). Read-only Fleet + next-turn steering + local `tomte attach` (no browser PTY in S3). |
| **DAG** | *What would this decision release?* Opens on selected task's neighborhood; separates immediately runnable tasks from downstream reach; keeps speculative collision overlays visually separate; searchable blocker list as primary accessible view. |
| **Flight Recorder** | *Why did this happen?* Deep-links from any badge straight to the persisted causal chain (`failure → host comparison → cordon → reassignment`), scrubbing a stable historical snapshot with controls disabled. |
| **History & Cost Explorer** | *What happened over the past weeks, what did it cost, and how does it connect?* Keyset-paginated (`<10 ms`, never `OFFSET`), SQLite FTS5 searchable archive over weeks/months: cost & quota per Task and per landed Outcome (API `$` + subscription `% of 5h/weekly window`, value vs waste), filterable by date range, project, Product vs Maintenance, runtime/model, files touched, and defect code. Every entity (`tm-4k2f`, `C42`, `D14`, `L89`, `INC-7`) has canonical deep links and bidirectional cross-references (Task ↔ Changes ↔ Attempts ↔ Launches ↔ Reviews ↔ Decisions ↔ Outcome Receipt ↔ Change Capsule ↔ Incidents ↔ `discovered_from` / `supersedes`) with hover previews and 1-click copy-reference. |

---

## 7. Observability, History, Replay & Rust Quality Bar

- **Data Minimization + Storage Backpressure (from S1):** 3 recording classes (structured events retained; sanitized excerpts bounded; raw prompts & casts opt-in and capped) with explicit gap markers.
- **Deterministic `tomte seance`:** Structured recovery packet first; optional LLM summary marked advisory.
- **Memory ≠ Authority:** Owner Precedents and verified Trap Cards have scope, provenance, expiry, and supersession — never granting permissions or overriding policy.
- **Measured Rust Hygiene & Build Discipline:**
  - Pin `rust-toolchain.toml` + `Cargo.lock` + `--locked`; `unsafe_code = "forbid"` on first-party crates.
  - Hard-deny daemon-path panics, unfinished code, sync locks across `.await`, and protocol stdout pollution; allow assertions in tests & printing in CLI; select pedantic lints by defect class; run `nursery`/size/complexity as diagnostics first.
  - `cargo-deny`, Cargo-metadata dependency-direction check (zero I/O in `tomte-core`), `cargo-machete`, `taplo`, `typos`.
  - `mold` + `sccache` (isolated by trust level in CI) + `line-tables-only` diagnostic builds + `cargo-sweep` on idle worktrees; add `cargo-hakari` only after measuring duplication; record real cold/warm/disk baselines in S1.

---

## 8. Vertical Delivery Plan (S1–S9)

| Slice | Focus | Deliverables & Exit Criteria |
|---|---|---|
| **S1** | **Durable Single-Task Core (`v0.0.1`)** | Disposable synthetic Git fixture + real GitHub draft-CI & merge-queue capability probes. Linux, Rust lint/build baselines (`0.0.1`), single-writer `refs/tomte/tasks/*` (`op_id` + old/new OID recovery), 2-launch cross-launch isolation proof, brokered PR (daemon-owned git config), built-in PTY + local `attach`, registered Launch path, data minimization, replay-compatible journal, independent supervisor `stop`, CLI (`init`, `try`, `why`, `status`, `stop`, `tasks reindex`), 12 crash/reconciliation tests, early `v0.0.1` release pipeline (`install.sh`, `cargo`, `npm`, GitHub Releases CI/CD), and lean Astro landing page. Human lands. |
| **S2** | **Evidence Compiler, Parallel Lanes & Bounded Recovery** | Claim-specific trust rules & Evidence Compiler, minimum readiness check, **parallel review + draft CI join**, **direct builder failure routing**, accepted-only retry accounting, Attempt Budgets & Progress Accounting, `pi` (`sol 6.2`) runtime, Wait Ledger & Finish-First admission foundations, Svelte 5 + Bits UI streaming prototype & minimal Now/Work UI (ADR-0002). |
| **S3** | **Unattended Shift & Control Room** | Multi-task dependencies, **Shift Rehearsal**, **Question Deadlines**, **Outcome Receipts**, **host × capability thermal/differential cordoning**, Product vs Maintenance lanes, blocker list + neighborhood DAG, host-grouped Fleet + next-turn steering (no browser PTY), epoch/cursor SSE, QR Tailscale pairing, Web Push/ntfy, **Synthetic Night-Shift Acceptance Test**, 10-second human triage check, Playwright + axe + burst/focus tests. |
| **S4** | **Observable & Recoverable Factory** | Causal Flight Recorder (persisted causal links, deep-link from badges, stable scrub), local OTLP GenAI receiver, storage backpressure, deterministic `tomte seance`, Engine Replay, Reproducible Incident Packs, signed Change Capsules (`tomte bundle`). |
| **S5** | **Safe Autonomous Landing & Hooks** | GitHub Merge Queue bound to actual merge-group candidate (human landing fallback if forge cannot enforce), Autonomy Envelopes, backlog churn admission & 1-per-class flake deduplication, separated Notification Hooks (outbox) & Custom Verifiers (evidence contract). |
| **S6** | **Real Backlog & Smart Scheduling** | GitHub Issues + Linear adapters (`installation/project/immutable_id`, outage-safe), overlays, `tomte plan import/export`, Plan-First Gate, **Diagnostic Experiment Selector**, conflict-aware scheduling + Dependency Impact Forecasting, quota accounting. |
| **S7** | **Strict Isolation, ACP & Host Integrations** | Rootless Podman + egress proxy, measured ACP capability matrix + opt-in client, `herdr`/`herdr-core`/`tmux` adapters, typed Declarative Plugin Panels (host-owned chrome, wire-schema fixtures), Claude Code mod, `pi` extension, `herdr` plugin UI. |
| **S8** | **Learning, Shadow Policy & Experiments** | Policy Shadow Mode (30-day replay), Owner Precedents & Trap Cards (separated from authority), Branching Experiments, Insights after ≥ 30 days real telemetry. |
| **S9** | **Public v1 Release** | Upgrades, compatibility policy, independent security review, full Astro docs & landing site expansion (Impeccable `Persuade`), SLSA provenance, v1.0 release hardening. |

**Post-Core (Conditional on Measured Need):** macOS (`launchd`), multi-machine `ExecutionNode`, `jj` VCS backend, A2A 1.0, built-in merge trains, remote browser PTY (step-up auth + exclusive lease), external Tracker OpenRPC ABI.
