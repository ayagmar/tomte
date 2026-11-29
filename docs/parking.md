# Parking Lot (`docs/parking.md`)

Items explicitly parked out of Slice 1 during the Day-0 `sol 6.2` + `astra 6.2` challenge. Nothing here enters S1.

- **S2+:** Successor-launch lifecycle and formal `LaunchFencing.tla` model.
- **S2+:** Full `Incident`, `Decision`, and `HostCordon` state machines (S1 uses a minimal durable divergence record).
- **S2+:** Automated rework, candidate replacement, and multi-round reviews.
- **S2+:** Fine-grained network egress proxy, Tier-2 Rootless Podman containers, and MicroVM isolation tiers.
- **S2+:** Svelte 5 + Bits UI dashboard (`ADR-0003` / `ADR-0002` reserved slot -> next ADR `0003`), SSE protocol, OpenAPI, History & Cost Explorer.
- **S5:** Autonomous landing, GitHub Merge Queue enforcement, Autonomy Envelopes, and `LandingAuthorization.tla`.
- **Post-Core:** Multi-writer distributed Git task synchronization, macOS (`launchd`), multi-machine `ExecutionNode`, `jj` VCS backend, A2A 1.0, built-in merge trains.
- **S1-10:** Owner reauthorization of a scope found live after a restart (`OwnerReauthorized` command, fresh token). It needs exit detection for an adopted scope that is `Running` again: the Launch machine has no `Running` + scope-gone event and an adopted scope has no exit code. Until then such a scope is only stopped (S1-08).
- **S1-10:** Keep a Launch's terminal alive across a `tomted` restart (PTY held outside the daemon); today a Launch that does not ignore SIGHUP dies with the daemon.
