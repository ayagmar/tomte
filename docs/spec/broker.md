# S1 Trusted Git Broker and Forge Intents

Implements [ADR-0002](../adr/0002-launch-and-stop-boundary.md) §3 (trusted
repository, exact-object forwarding) and the forge half of
[ADR-0001](../adr/0001-authority-and-recovery.md) §4 (separate journaled push
and PR intents, lost-response reconciliation) for S1-09. Code:
`crates/tomted/src/` (`trusted.rs`, `gitbroker.rs`, `forge.rs`). Acceptance
tests: `crates/tomted/tests/broker.rs` (Scenarios 7 and 9, any host) and
`crates/tomted/tests/tier1/broker.rs` (Scenarios 6 and 10 inside real
Launches).

## Submission

A Launch calls its broker socket with the verb `submit:<commit-oid>`
([fencing-and-stop.md](fencing-and-stop.md)). Branch, remote, repository
and base branch come from `tomted serve` flags, never from the Launch; the
branch is `tomte/<launch-id>`.

| Step | Where | Notes |
|---|---|---|
| 1. Import | pre-dispatch | Copy object files into `broker/staging/<op>.git`, fetch exactly `<commit-oid>` into `broker/trusted.git`, pin it at `refs/tomte/candidates/<op>/head` |
| 2. Validate | pre-dispatch | Fetch the remote base branch (pinned at `.../base`); the candidate must be a commit, differ from the base and descend from it |
| 3. Journal push | pre-dispatch | `git ls-remote` gives `expected_remote_old`; journal `RemotePush { remote, repo, branch, expected_remote_old, candidate }` as `Pending` |
| 4. Cross, push | ordering point | Refused: `ObservedNotApplied(FencedBeforeDispatch)`. Admitted: journal `Executing`, then `git push --force-with-lease=<branch>:<old> <remote> <oid>:refs/heads/<branch>` |
| 5. Journal PR | after the push applied | `PrCreate { repo, head_branch, base_branch, candidate }`, body marker below |
| 6. Cross, create PR | ordering point | Its own crossing: a fence after the push refuses the PR |

The reply is `ok push=<op> pr=<op> number=<n>`, `unknown ...` while an
outcome is unknown, `refused <reason>` at an ordering point, or `error ...`.
A refused or rejected step ends the call; the next step never runs.

## Trusted repository

Every Git command the broker runs has a cleared environment (`PATH`,
`HOME=/nonexistent`, `LC_ALL=C`), `GIT_CONFIG_NOSYSTEM=1`,
`GIT_CONFIG_GLOBAL=/dev/null`, `GIT_NO_REPLACE_OBJECTS=1`, `GIT_DIR` and
working directory inside the daemon's own repository, and `-c`
`core.hooksPath=/dev/null`, `core.fsmonitor=false`,
`transfer.fsckObjects=true`, `protocol.allow=never` with only `file` and
`https` allowed, an empty `credential.helper`, and automatic GC off.

The Launch's repository is never a Git working directory, `GIT_DIR` or fetch
source. ADR-0002 §3 step 2 ("fetch raw pack objects") is done in two parts so
that no Git process reads the Launch's config:

1. The daemon opens `<work>/.git/objects` one component at a time with
   `O_NOFOLLOW` (a symlink anywhere fails or is skipped) and copies only
   regular files (`O_NONBLOCK`, so a FIFO cannot stall it) named like loose
   objects or `pack-<hash>.pack` / `.idx`, up to 512 MiB and 100 000 files.
   `info/alternates`, commit graphs, bitmaps, reverse indexes,
   multi-pack indexes, grafts and shallow files are never copied.
2. The trusted repository fetches the exact object id from that staging copy
   (a daemon-created bare repository whose only setting is
   `uploadpack.allowAnySHA1InWant`). `transfer.fsckObjects` recomputes every
   object id and the fetch checks connectivity, so a crafted index or a file
   rewritten during the copy fails the import instead of entering the trusted
   repository.

No ref of the Launch is read, so moving its branch before or after the
request changes nothing: the pushed object is the requested one.

A configured token (`--forge-token-file`) is sent as `Authorization: Bearer`
to the API and as an `http.extraHeader` to Git through `GIT_CONFIG_*`
environment variables, never in an argument list. The API client reads no
proxy from the environment and follows no redirect.

## Intents and reconciliation

| Dispatch outcome | Event | Then |
|---|---|---|
| push exits 0 | `AuthoritativeSuccess(PushExitedOk)` | PR step |
| porcelain `!` line with `[rejected]` / `[remote rejected]` for the branch | `AuthoritativeRejection(RemotePushRejected)` | `error` reply |
| push exits non-zero otherwise | `AmbiguousError` | reconcile |
| push past `push_timeout` | `TimedOut` (process group SIGKILLed, leader reaped) | reconcile |
| 201 with head = candidate | `AuthoritativeSuccess(PrCreated)` | `ok` reply |
| 201 with another head, transport error, unreadable answer | `AmbiguousError` | reconcile |
| status the core accepts as rejection (400, 401, 403, 404, 422) | `AuthoritativeRejection(ForgeStatus)` | `error` reply |
| any other status (5xx, 408, 429) | `AmbiguousError` | reconcile |
| no answer within the forge timeout | `TimedOut` | reconcile |

Reconciliation takes one observation and commits it
(`ObservationTaken` + `ObservationCommitted`, classified by the core,
[state-machines.md](state-machines.md) §1):

- **Push:** only once the push is quiescent: its op lock (held by the push
  child through its stdin, as for the task CAS) is free and, for a push
  this daemon killed, its process group is empty. Then `git ls-remote`:
  at the candidate is `ObservedApplied(RemoteObservedAtCandidate)`;
  unchanged is inconclusive and stays `OutcomeUnknown`; anything else parks
  on a divergence. The push is never repeated.
- **PR:** `GET /repos/{repo}/pulls?state=all&head={owner}:{branch}&base={base}`.
  A PR matches when its body contains the intent's exact marker
  `<!-- tomte:intent=<op> repo=<repo> head=<head> base=<base> candidate=<oid> -->`,
  derived only from the journaled intent. One match with head = candidate is
  `ObservedApplied(PrDiscovered)`; one with another head parks on a
  divergence; none, several, or a full page of 100 results is inconclusive.
  Creation is never requested again.

Inconclusive probes spend the intent's probe budget; the third parks it for
the owner. The broker reconciles once right after the ambiguous end and once
at `tomted serve` startup (after engine recovery moved `Executing` intents to
`OutcomeUnknown`). When a probe settles an intent whose fence ticket was left
unknown, the fence entry is settled too.

## Evaluated candidate and landing observer

`GitBroker::candidate_evaluated(push, pr)` builds the Change's immutable
`CandidateEvaluated` from two applied intents for one candidate: repository,
PR number, candidate as `pr_head_oid`, its tree and the pinned target base
from the trusted repository, and the digest of the PR title and body.

`forge::observe_change(forge, change, observed_at)` polls the Change's PR
once and returns the event it implies: `LandingObserved` with the PR head at
merge time as `merged_pr_head_oid` and the merge commit as `landed_sha`;
`ForgeObservedClosed`; `ForgeObservedHeadMoved` when the open PR's head
differs from the last one seen; or nothing. The Change then classifies the
landing by head (`LandedMatchingCandidate` / `LandedModifiedExternally`) and
the Attempt reacts (`Succeeded` / `Parked(LandedDifferentHead)`).

## Limits

- `Attempt` and `Change` are not persisted yet, and the observer is not
  polled on a schedule ([parking.md](../parking.md), S1-10).
- The first push of a branch expects it absent. A Launch's second submission
  pushes over its first (the lease names the first candidate), and its PR
  creation is then rejected by the forge (422, the PR exists): S1 prepares
  one candidate per Launch.
- Diff rules against the base (protected paths, size) are parked; S1-09
  validates object type and integrity, descent from the base, and the import
  caps.
- A push that fails to start is recorded `AmbiguousError` and stays
  `OutcomeUnknown` (an unchanged remote never settles), for the owner.
- Trusted-repository pins are not removed yet; automatic GC is off.
