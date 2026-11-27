# P2: Draft CI Behavior

**Result: `passed`** (behavior observed and recorded), 2026-11-26, on the disposable private repo `ayagmar/tomte-s1-probe` (see [merge-queue.md](merge-queue.md) for repo status).

The pass criterion was to confirm that "not configured" is never treated as "passed". The probe shows that GitHub's own aggregates do treat it that way, so Tomte must compute readiness itself.

## Workflows on the probe repo

| Workflow | Trigger | Job | Job condition |
|---|---|---|---|
| `pr-default` | `on: pull_request` (default types) | `default-types` | none |
| `pr-skip-draft` | `pull_request: [opened, synchronize, reopened, ready_for_review]` | `non-draft-only` | `if: github.event.pull_request.draft == false` |
| `pr-ready-only` | `pull_request: [ready_for_review]` | `ready-only` | none |
| `merge-group` | `pull_request` + `merge_group` | `tomte-verify` | none |
| `pr-draft-only` (PR #2 branch only) | `on: pull_request` | `draft-only` | `if: github.event.pull_request.draft == true` |

Ruleset `p2-required-checks` on `main` (active), with required contexts changed during the probe as noted below. `tomte/not-configured` is a required context that no workflow produces.

## Observed: PR #1, opened as draft (head `2c79842`)

| Check | On draft open | After `gh pr ready` (same SHA) |
|---|---|---|
| `default-types` | `success` | not re-run (default types exclude `ready_for_review`) |
| `tomte-verify` | `success` | not re-run |
| `non-draft-only` | `skipped` | new run `success` (now two check runs with this name on one SHA) |
| `ready-only` | absent (no run) | `success` |
| `tomte/not-configured` | absent | absent |

`gh pr view 1` while draft: `isDraft=true, mergeStateStatus=BLOCKED, mergeable=MERGEABLE`. After ready, with required `[tomte-verify, tomte/not-configured, non-draft-only]`: `isDraft=false, mergeStateStatus=BLOCKED`. Combined commit status for the SHA: `{"state":"pending","total_count":0}` (Actions report check runs, not statuses).

The `statusCheckRollup` listed only checks that ran. The required-but-never-reported `tomte/not-configured` did **not** appear in it at all, not even as pending.

## Observed: PR #2, opened ready (non-draft)

Required contexts `[tomte-verify, draft-only]`. `draft-only` is skipped because the PR is not a draft:

```
{"isDraft":false,"mergeStateStatus":"CLEAN","mergeable":"MERGEABLE",
 "rollup":[{"name":"draft-only","conclusion":"SKIPPED"},{"name":"tomte-verify","conclusion":"SUCCESS"}, ...]}
```

**GitHub treats a skipped required check as satisfied:** the PR was `CLEAN` (mergeable) with a required check that never ran.

Then `tomte/not-configured` was added to the required list:

```
mergeStateStatus: BLOCKED
statusCheckRollup.state: SUCCESS
contexts: draft-only SKIPPED isRequired=true; tomte-verify SUCCESS isRequired=true;
          default-types SUCCESS isRequired=false; non-draft-only SUCCESS isRequired=false
```

**The rollup `state` is `SUCCESS` while a required check is missing.** The missing check shows up only through the ruleset (`GET /repos/{r}/rules/branches/main` lists all three required contexts) and through `mergeStateStatus=BLOCKED`.

## Rules for Tomte's readiness check (S2)

1. Default-type `pull_request` workflows run on drafts. Workflows with job-level `if: draft == false` produce a `skipped` check run on drafts. Workflows triggered only by `ready_for_review` produce no check run at all until the PR leaves draft, and the default-type workflows do not re-run then.
2. Read the required set from the branch rules (`/rules/branches/<base>`), then match each required context against the latest check run of that name on the exact head SHA. A required context with no check run is `not configured / not reported`, never `passed`.
3. `skipped` is not `passed`, even though GitHub's merge gate accepts it.
4. Never use `statusCheckRollup.state` or the combined status `state` as a readiness signal: the first said `SUCCESS` with a required check missing, the second said `pending` with zero statuses.
5. Several check runs can share a name on one SHA (`non-draft-only`: `skipped` on draft, `success` after ready). Select by latest `started_at` or `id`, and record which one was used.
6. `mergeStateStatus=BLOCKED` is the only GitHub-side signal that something required is missing, and it does not say what; it is evidence, not an explanation.

## Run IDs

Actions runs for PR #1 head `2c79842`: `pr-default`, `pr-skip-draft` (`skipped`), `merge-group` at 23:53:08Z on open; `pr-skip-draft`, `pr-ready-only` at 23:54:57Z after ready. Example job URL: `https://github.com/ayagmar/tomte-s1-probe/actions/runs/45913524288/job/140227206942` (private repo).
