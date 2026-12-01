# S1 Trusted Git Broker and Forge Intents

Implements [ADR-0002](../adr/0002-launch-and-stop-boundary.md) §3 (trusted
repository, exact-object forwarding) and the forge half of
[ADR-0001](../adr/0001-authority-and-recovery.md) §4 (separate journaled push
and PR intents, lost-response reconciliation) for S1-09. Code:
`crates/tomted/src/` (`trusted.rs`, `gitbroker.rs`, `forge.rs`). Acceptance
tests: `crates/tomted/tests/broker.rs` (Scenarios 7 and 9, any host) and
`crates/tomted/tests/tier1/broker.rs` (Scenarios 6 and 10 inside real
Launches).

## Draft CI observation

`[forge.draft_ci]` selects one GitHub Actions workflow ID, its check suite's
app ID, and the required job names. The observer verifies the PR's test merge
commit has exactly the candidate base and head as parents, in that order.
Call that commit `M`. The supported setup runs the configured workflow on `M` itself, for example by having a trusted service push `M` to a CI ref. The owner must protect the workflow definition and make its required jobs test the triggering commit. GitHub's API identifies the revision attached to a run; it does not prove what an arbitrary test script checked out.

The observer reads these repository REST resources:

1. `pulls/{number}` must name the expected open PR, head SHA, base ref and base SHA. Its `merge_commit_sha` identifies `M`; `commits/{M}` must return `sha=M` and exactly `[base, head]` as its ordered parents.
2. `actions/workflows/{workflow_id}/runs?head_sha=M` must return runs for that repository, numeric workflow ID and SHA. The greatest `(run_number, run_attempt)` selects the run. `check-suites/{check_suite_id}` for that run must name the configured `app.id` and `head_sha=M`.
3. `actions/runs/{id}/attempts/{attempt}/jobs` must return jobs with the same run ID, attempt and `head_sha=M`. Each required name must occur once with `status=completed` and `conclusion=success` for a pass. The overall run must also succeed (draft refusal is a distinct verdict below).

A green check on the PR head alone cannot pass, even if its workflow normally checks out `refs/pull/N/merge`. Tomte does not use a job's log, `check_run_url`, run title or `pull_requests` array to infer the tested pair. It does not accept standalone Checks API attestations. An incomplete page or a transport error aborts the poll.

A trusted workflow can distinguish an intentional draft refusal by running a
job named `tomte-draft-policy-refused` to success only on that condition. The
PR must be a draft, `tomte-landing-gate` must be the sole failing job, and
all other jobs must have succeeded. Required leaves still take precedence.
Neither job logs nor PR text can attest to a refusal.

## Submission

A Launch calls its broker socket with the verb `submit:<commit-oid>`
([fencing-and-stop.md](fencing-and-stop.md)). Branch, remote, repository
and base branch come from `tomted serve` flags, never from the Launch; the
branch is `tomte/<launch-id>`.

| Step | Where | Notes |
|---|---|---|
| 0. Prior submissions | pre-dispatch | A Launch prepares one candidate. An unsettled push answers `unknown`; the same candidate already pushed resumes at step 5; another candidate is `candidate-already-submitted` |
| 1. Import | pre-dispatch | Copy object files into `broker/staging/<op>.git`, fetch exactly `<commit-oid>` into `broker/trusted.git`, pin it at `refs/tomte/candidates/<op>/head` |
| 2. Validate | pre-dispatch | Fetch the remote base branch (pinned at `.../base`); the candidate must be a commit, differ from the base, descend from it and meet the candidate rules below |
| 3. Journal push | pre-dispatch | `git ls-remote` must find the branch absent (else `branch-exists`: never lease over a ref the broker did not create); journal `RemotePush { remote, repo, branch, expected_remote_old: absent, candidate }` as `Pending` and its submission row (candidate, tree, target ref, target base, forge API origin) in one transaction. The base pin is dropped; a failed journal drops the head pin too |
| 4. Cross, push | ordering point | Journal `Crossing`, then cross. Refused: `ObservedNotApplied(FencedBeforeDispatch)`. Admitted: start `git push --force-with-lease=<branch>: <remote> <oid>:refs/heads/<branch>` at once, then journal `Executing`. The head pin is dropped once the push settles |
| 5. Journal PR | after the push applied | Refused `submission-target-changed` unless the submission's target ref, forge origin and repository are the configured ones. `PrCreate { repo, head_branch, base_branch, candidate }` from the submission's stored repository and branch; the PR title is the stored title and the body is the intent marker (below), a blank line, then the stored body (S2-03, schema 6), linked to the submission in one transaction by compare-and-set on the previous link (none, or the not-applied PR intent it supersedes); a call that loses the race answers from the winner's PR intent |
| 6. Cross, create PR | ordering point | As step 4, its own crossing: a fence after the push refuses the PR |

`Crossing` is the last durable write before an effect and is made before
the gate, so a stop that lands while any journal write waits on SQLite
refuses the effect (ADR-0002 §4). A restart that finds an intent
`Crossing` cannot tell whether the gate admitted it and makes the outcome
unknown.

The reply is `ok push=<op> pr=<op> number=<n>`, `unknown ...` while an
outcome is unknown, `refused <reason>` at an ordering point, or `error
<code>`. Codes are fixed words (`unknown-verb`, `bad-object-id`,
`import-failed`, `base-unavailable`, `validation-failed`,
`remote-unavailable`, `journal-failed`, `push-failed`, `pr-failed`, a
candidate rule's code, `branch-exists`, `candidate-already-submitted`,
`push=<op> rejected`, `push=<op> pr=<op> not-created`): Git's and the
forge's output goes to the daemon log, never back to the Launch. A refused
or rejected step ends the call; the next step never runs.

### Candidate rules

Checked on `git diff-tree -r --no-renames <base> <candidate>` before
anything is journaled, configured with `tomted serve` flags:

| Rule | Code | Default |
|---|---|---|
| No forbidden path is added, changed or removed (`--forbid-path`, repeatable, replaces the defaults; `dir/` is a prefix, any other entry a file or directory) | `forbidden-path` | `.github/`, `.gitmodules` |
| No submodule (gitlink) is added, changed or removed | `submodule-change` | always |
| At most this many changed paths (`--max-changed-files`) | `too-many-files` | 1000 |
| At most this many bytes of new blob content (`--max-diff-bytes`) | `diff-too-large` | 8 MiB |

Object-level refusals are `not-a-commit`, `no-change` (the candidate is the
base) and `not-based-on-target`.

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
to the API and, scoped to the remote URL (`http.<remote>.extraHeader`), to
Git through `GIT_CONFIG_*` environment variables, never in an argument
list. With a token, both the API base and the remote must be `https://`
URLs; plain `http://` is only for an unauthenticated loopback mock. The API
client reads no proxy from the environment and follows no redirect.

## Intents and reconciliation

| Dispatch outcome | Event | Then |
|---|---|---|
| push exits 0 | `AuthoritativeSuccess(PushExitedOk)` | PR step |
| porcelain `!` line with `[rejected]` / `[remote rejected]` for the branch | `AuthoritativeRejection(RemotePushRejected)` | `error` reply |
| push exits non-zero otherwise | `AmbiguousError` | reconcile |
| push past `push_timeout` | `TimedOut` (process group SIGKILLed, leader reaped) | reconcile |
| 201 for this intent's repo, head branch, base branch and candidate head | `AuthoritativeSuccess(PrCreated)` (the core re-checks all four) | `ok` reply |
| 201 for anything else, transport error, unreadable answer | `AmbiguousError` | reconcile |
| status the core accepts as rejection (400, 401, 403, 404, 422) | `AuthoritativeRejection(ForgeStatus)` | `error` reply |
| any other status (5xx, 408, 429) | `AmbiguousError` | reconcile |
| no answer within the forge timeout | `TimedOut` | reconcile |

Reconciliation takes one observation and commits it
(`ObservationTaken` + `ObservationCommitted`, classified by the core,
[state-machines.md](state-machines.md) §1):

- **Push:** only once the push is quiescent: its op lock (held by the push
  child through its stdin, as for the task CAS) is free and the recorded
  process group is absent in the same boot and PID namespace (or spawning
  returned an error). A later kernel boot on the same host independently proves that no process from the witnessed boot survived, even if the group record was lost. The op lock must still be free. A free lock or dead group leader alone is insufficient. Then `git ls-remote`:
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

Recovery is bound to what the intent journaled: a push intent whose remote
or repository, or a PR intent whose repository or recorded forge API origin
(`scheme://host[:port]`), differs from the configured one is refused before
any request, so no credential goes to a target the
owner has since replaced. Inconclusive probes spend the intent's probe
budget; the third parks it for the owner. The broker probes immediately after an ambiguous response and on startup after engine recovery. While serving, it visits at most one due intent per `forge.observe_interval_secs` (minimum one second), cycling by op ID and skipping busy operations. Parked intents do not consume poll slots. A held observation is committed without a second lookup. The same worker retries a missing Change for a confirmed PR without issuing another POST. When a probe settles an intent, it releases any outstanding fence ticket.

## Owner commands (S2-03)

`GitBroker::resolve(op, resolution)` (`tomte intent resolve`) journals
`OwnerResolved` on a parked push or PR intent. The core refuses an intent
still `Probing` or holding an observation, a blank or unstructured
rationale, and evidence that does not fit (a PR number exactly when a PR is
resolved as applied). A push counts as quiescent only once no process holds
its op lock and the same durable push-quiescence check used by polling succeeds, even offline; a PR request has no local child. Nothing else is journaled and
no request is sent: a manual settlement adds no observation, starts no
Change and triggers no follow-up push or PR. Once settled, the intent's
fence entry is removed and its op lock and candidate pin are released.
Task-ref intents are resolved by the engine.

`GitBroker::finish_submission(push)` (`tomte submission finish`) creates
the PR of a pushed submission whose PR step did not finish, for example
because a stop refused it and the fenced Launch cannot resubmit. It returns
the submission's PR intent. It sends nothing, and fails with the code, when
the submission, its remote, repository, forge origin or target ref differ
from the configured ones (`submission-target-changed`), the push is not
applied (`push-outcome-unknown`, `push-not-applied`), the linked PR intent
is unresolved (`pr-outcome-unknown`), or `git ls-remote` does not find the
branch at the candidate (`branch-not-at-candidate`). The PR's repository,
branch, title and body come from the submission row. That check means an owner resolving a push
as applied is never taken as proof that the branch is there. An applied PR intent is
answered as it stands, as is one a concurrent call linked first. Otherwise a
new PR intent supersedes the not-applied one, links compare-and-set like a
Launch's, and is dispatched with no fence
ticket (no Launch generation authorizes an owner command). Its outcome is
handled like a Launch's PR step: a lost answer is reconciled by marker lookup,
and the Change starts with `PrCreated` once the PR is applied. The branch is
never pushed again.

## Evaluated candidate and landing observer

`GitBroker::candidate_evaluated(push)` builds the Change's immutable
`CandidateEvaluated` from SQLite only: the push's submission row
(candidate, tree, target ref, target base, repository, branch, PR title and
body) and its linked PR intent. The push must be applied and the PR
`ObservedApplied` (created or discovered by the forge): a PR the owner
resolved as applied is not proof of the PR, so it starts no Change at a
session end, at startup or on `finish`. Both must name the same repository,
branch, base and candidate. The metadata hash digests the PR title and body
as sent. It does not read trusted-repository refs, so a backup of the
database holds the whole evidence.

`track_changes` starts a missing Change only for an eligible submission; a
failed read or write is an error, not "not eligible". When two trackers both
find a Change missing and the first one's has moved on, the second
`PrCreated` is refused and that tracker answers with the recorded Change.

`forge::observe_change(forge, change, observed_at)` polls the Change's PR
once and returns the event it implies: `LandingObserved` with the PR head at
merge time as `merged_pr_head_oid` and the merge commit as `landed_sha`;
`ForgeObservedClosed`; `ForgeObservedHeadMoved` when the open PR's head
differs from the last one seen; or nothing. The landing carries the PR's
base at merge time as `target_ref`. The Change classifies it by head and
target (`LandedMatchingCandidate` only for the evaluated head on the
evaluated target ref, else `LandedModifiedExternally`, which covers a PR
retargeted to another base) and the Attempt reacts (`Succeeded` /
`Parked(LandedDifferentHead)`).

## Limits

- S1-10 persists the Change per submission and polls the observer on a
  schedule; the Attempt's state is derived from durable facts
  ([runtime.md](runtime.md)).
- One candidate per Launch; reworking a candidate is S2+.
- A push whose PR step was refused by a stop stays pushed without a PR: its
  Launch is fenced and cannot resubmit. `tomte status` shows the pushed
  submission with its refused PR intent; the owner finishes it with
  `tomte submission finish` (above).
- A push that fails to start is recorded `AmbiguousError` and stays
  `OutcomeUnknown` (an unchanged remote never settles), for the owner.
- Candidate objects stay in the trusted repository after their pins are
  dropped; automatic GC is off. At startup, before any Launch can submit,
  `tomted serve` sweeps `refs/tomte/candidates/`: it keeps only the head pin
  of a journaled push that is still unsettled, so a crash between import
  and journaling leaves no pin behind.
