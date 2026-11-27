# P1: GitHub Merge Queue

**Result: `unavailable`** (not `passed`, not `failed`) for the account Tomte S1 runs under, 2026-11-26. Informational for S5; it does not block S1 human landing.

## Setup

- Disposable repo `ayagmar/tomte-s1-probe`: **private**, owner type `User`, account plan `pro`. The account belongs to no organization (`gh api user/orgs` returned nothing).
- Workflow `merge-group.yml` with job `tomte-verify` triggered on both `pull_request` and `merge_group`.

## Observed

Creating a branch ruleset on `~DEFAULT_BRANCH` with a `merge_queue` rule plus `required_status_checks: [tomte-verify]`:

```
POST /repos/ayagmar/tomte-s1-probe/rulesets
HTTP/2.0 422 Unprocessable Entity
{"message":"Validation Failed","errors":["Invalid rule 'merge_queue': "],"status":"422"}
```

Control: the same ruleset without the `merge_queue` rule was accepted (id `28200966`, `enforcement: active`), so rulesets themselves work on this repo; only the merge queue rule is refused.

GraphQL after the ruleset existed:

```
{repository(owner:"ayagmar",name:"tomte-s1-probe"){isPrivate owner{__typename} mergeQueue(branch:"main"){id}}}
=> {"isPrivate":true,"owner":{"__typename":"User"},"mergeQueue":null}
```

No `merge_group` event fired and no `merge_group` check run exists, because no queue could be created. Whether GitHub requires a Tomte check on the actual `merge_group` candidate therefore remains **unanswered**.

## What this means

- On a user-owned repo (at least a private one on Pro), the merge queue rule is rejected by the API with an empty-reason 422. Tomte's forge capability probe must report this as `unavailable` with the raw error, never as `passed`.
- GitHub's merge queue documentation (`managing-a-merge-queue`, fetched 2026-11-26) says verbatim: "You **must** use the `merge_group` event to trigger your GitHub Actions workflow when a pull request is added to a merge queue. Otherwise, status checks will not be triggered when you add a pull request to a merge queue." The S5 probe should confirm that a check missing its `merge_group` trigger blocks the queue rather than passing it.
- Not tried: a public user-owned repo (would publish content) and an organization-owned repo (none available). Rerun P1 on an org repo before S5 relies on merge queues.

## Probe repo status

Rulesets deleted, both PRs closed, repo **archived and still private**. It could not be deleted: the `gh` token lacks the `delete_repo` scope (`HTTP 403: Must have admin rights to Repository`). Owner command to delete it:

```sh
gh auth refresh -h github.com -s delete_repo && gh repo delete ayagmar/tomte-s1-probe --yes
```
