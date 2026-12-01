#!/usr/bin/env bash
# Model-check the registered modules with a pinned TLC, then prove the safety
# invariants are not vacuous: removing each MUTATION-POINT guard must make
# TLC report the named invariant violation. Exits non-zero on any surprise.
#
# Usage: docs/spec/tla/check-tlc.sh
# Needs: java (11+), curl, sha256sum. TLA2TOOLS_JAR overrides the download.
set -euo pipefail

TLA_VERSION="v1.7.4"
TLA_SHA256="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
TLA_URL="https://github.com/tlaplus/tlaplus/releases/download/${TLA_VERSION}/tla2tools.jar"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cache="${XDG_CACHE_HOME:-$HOME/.cache}/tomte/tla/${TLA_VERSION}"
jar="${TLA2TOOLS_JAR:-$cache/tla2tools.jar}"

if [[ -z "${TLA2TOOLS_JAR:-}" && ! -f "$jar" ]]; then
  mkdir -p "$cache"
  curl -fsSL -o "$jar.part" "$TLA_URL"
  mv "$jar.part" "$jar"
fi
[[ -f "$jar" ]] || { echo "tla2tools.jar not found: $jar" >&2; exit 1; }
# Absolute path: run_tlc changes into scratch directories.
jar="$(cd "$(dirname "$jar")" && pwd)/$(basename "$jar")"
echo "$TLA_SHA256  $jar" | sha256sum -c --quiet - \
  || { echo "tla2tools.jar checksum mismatch: $jar" >&2; exit 1; }

mkdir -p "$cache"
work="$(mktemp -d "$cache/tomte-tlc.XXXXXX")"
trap 'wait; rm -rf "$work"' EXIT

# run_tlc <dir>: model-check the selected module; prints output, returns TLC's exit code.
run_tlc() {
  (cd "$1" && java -XX:+UseParallelGC -Djava.io.tmpdir="$1" -cp "$jar" tlc2.TLC \
    -workers 1 -cleanup -metadir "$1/states" \
    -config "$module.cfg" "$module.tla" 2>&1)
}

overall_fail=0

# Mutation registry: name|expected invariant|sed command[|exclusive].
# Every MUTATION-POINT marker in the spec must appear here exactly once, and vice versa.
# An exclusive mutation must leave every other invariant intact.
MUTATIONS=(
  # Tomte's CAS writes Oid1 without requiring the ref to still be Oid0.
  "cas-guard|NoOverwriteExternalRef|d"
  # Observing OidExt no longer records UnexpectedRefDivergence.
  "divergence-write|NoSilentOverwriteOnDivergence|s/divergence' = TRUE/UNCHANGED divergence/"
  # A recorded divergence no longer blocks further automatic reconcile.
  "divergence-guard|NoSilentOverwriteOnDivergence|d"
  # Reconcile observes the ref while the local CAS subprocess still runs.
  "quiescence-guard|NoSettleNotAppliedWhileRunning|d"
  # Normal settlement records ObservedApplied without a successful CAS.
  "success-guard|AppliedHasBasis|d"
  # Normal settlement fires while a reconcile observation (e.g. OidExt) is held.
  "settle-observation-guard|NoSettlementIgnoresObservation|d"
)

# mutate <name> <expected invariant> <sed command> [exclusive]
mutate() {
  local name="$1" expect="$2" cmd="$3" exclusive="$4" dir="$work/$module-$1" hits code
  echo
  echo "== mutation: $name (expect $expect violated)"
  mkdir "$dir"
  cp "$here/$module.cfg" "$dir/"
  hits="$(grep -c "MUTATION-POINT: $name\$" "$here/$module.tla" || true)"
  if [[ "$hits" != 1 ]]; then
    echo "FAIL: expected exactly one 'MUTATION-POINT: $name' line, found $hits"; fail=1; return
  fi
  sed "/MUTATION-POINT: $name\$/{$cmd}" "$here/$module.tla" >"$dir/$module.tla"
  if cmp -s "$here/$module.tla" "$dir/$module.tla"; then
    echo "FAIL: mutation did not change the spec"; fail=1; return
  fi
  diff "$here/$module.tla" "$dir/$module.tla" || true
  set +e; out="$(run_tlc "$dir")"; code=$?; set -e
  grep -E '^Error: Invariant|states generated' <<<"$out" || true
  if [[ $code -ne 0 ]] && grep -q "^Error: Invariant $expect is violated" <<<"$out"; then
    echo "PASS: TLC failed with $expect (exit $code)"
  else
    echo "FAIL: TLC did not report $expect (exit $code)"; echo "$out"; fail=1; return
  fi
  if [[ "$exclusive" == exclusive ]]; then
    echo "== isolation: $name (check all invariants except $expect)"
    grep -vE "^[[:space:]]+$expect$" "$here/$module.cfg" >"$dir/$module.cfg"
    set +e; out="$(run_tlc "$dir")"; code=$?; set -e
    grep -E '^Error: Invariant|states generated' <<<"$out" || true
    if [[ $code -ne 0 ]] || ! grep -q 'Model checking completed. No error has been found.' <<<"$out"; then
      echo "FAIL: mutation violates another invariant (exit $code)"; echo "$out"; fail=1
    else
      echo "PASS: only $expect is violated"
    fi
  fi
}

check_module() {
  local module="$1" out code declared registered m name expect cmd exclusive fail=0
  shift
  local -a MUTATIONS=("$@")
  echo "== positive: $module.tla with $module.cfg"
  mkdir "$work/$module-positive"
  cp "$here/$module.tla" "$here/$module.cfg" "$work/$module-positive/"
  set +e; out="$(run_tlc "$work/$module-positive")"; code=$?; set -e
  grep -E '^TLC2 Version|states generated|depth of the complete' <<<"$out" || true
  if [[ $code -ne 0 ]] || ! grep -q 'Model checking completed. No error has been found.' <<<"$out"; then
    echo "FAIL: positive check (exit $code)"; echo "$out"; fail=1
  else
    echo "PASS: 0 invariant violations"
  fi

  echo
  echo "== mutation registry matches MUTATION-POINT markers"
  declared="$(grep -o 'MUTATION-POINT: [a-z-]*$' "$here/$module.tla" | sed 's/^MUTATION-POINT: //' | sort)"
  registered="$(for m in "${MUTATIONS[@]}"; do echo "${m%%|*}"; done | sort)"
  if [[ "$declared" != "$registered" ]]; then
    echo "FAIL: markers and registry differ (< spec markers, > registry):"
    diff <(echo "$declared") <(echo "$registered") || true
    fail=1
  else
    echo "PASS: $(wc -l <<<"$declared") markers, each registered once"
  fi

  for m in "${MUTATIONS[@]}"; do
    IFS='|' read -r name expect cmd exclusive <<<"$m"
    mutate "$name" "$expect" "$cmd" "$exclusive"
  done
  if [[ $fail -ne 0 ]]; then
    echo "$module RESULT: FAIL"
    overall_fail=1
  else
    echo "$module RESULT: OK"
  fi
}

check_module IntentJournal "${MUTATIONS[@]}"
# These two suites share neither inputs nor scratch space. Buffer the launch
# suite's output so its counterexamples stay together in the combined log.
check_launch_fencing() (
  overall_fail=0
  check_module LaunchFencing \
  'unique-admission|ReplacementUniqueness|d' \
  'fresh-head|StaleEvidenceExclusion|d' \
  'fresh-base|StaleEvidenceExclusion|d' \
  'fresh-epoch|StaleEvidenceExclusion|d' \
  'unknown-readiness|UnknownOutcomeExclusion|d' \
  'unknown-admission|UnknownOutcomeExclusion|d' \
  'pinned-cas|NoOverwriteHumanPush|d' \
  'refresh-cas|NoOverwriteHumanPush|s/!.expected = push.expected/!.expected = candidate.head/' \
  'drain-obsolete|StopBeforeReplace|d' \
  "drop-adopted-permit|ResourceSafety|s/permits' = permits/permits' = permits \\\\ {s \\\\in Scopes : scopes[s] \\\\in {\"live\", \"adopted\"}}/|exclusive" \
  "drop-unconfirmed-permit|ResourceSafety|s/permits' = permits/permits' = permits \\\\ {s}/|exclusive" \
  'occupancy-known|RestartSafety|d|exclusive' \
  'replacement-known|RestartSafety|d|exclusive' \
  'report-fence|RestartSafety|d' \
  "revoke-fence|RestartSafety|s/fence' = {}/UNCHANGED fence/"

  exit "$overall_fail"
)
check_launch_fencing >"$work/launch.log" 2>&1 &
launch_pid=$!

check_module ShiftSafety \
  'pinned-index|DagReadinessSafety|d' \
  'present-refs|DagReadinessSafety|d' \
  'acyclic|DagReadinessSafety|d' \
  'human-landed|DagReadinessSafety|d' \
  'landed-revision|DagReadinessSafety|d' \
  'prerequisite-base|DagReadinessSafety|d' \
  'reserve-disjoint|WritePathDisjointness|d' \
  'tree-edits|AcceptedChangesWithinAuthorizedWriteSet|s/tree.edits/submitted/' \
  'rename-source|AcceptedChangesWithinAuthorizedWriteSet|d' \
  'rename-destination|AcceptedChangesWithinAuthorizedWriteSet|d' \
  'confirmed-reap|UnresolvedLaunchHazardSafety|d' \
  'settled-intent|UnresolvedLaunchHazardSafety|d' \
  'acknowledge-only|UnresolvedLaunchHazardSafety|s/!.hazards = host.hazards/!.hazards = {}/' \
  'durable-hazards|UnresolvedLaunchHazardSafety|s/!.hazards = host.hazards/!.hazards = {}/' \
  'assert-cause|CordonAdmissionSafety|s/host.causes .* {k}/host.causes/' \
  'clear-one|CordonAdmissionSafety|s/host.causes .* {k}/{}/' \
  'healthy-cooldown|CordonAdmissionSafety|s/host.sample = "fresh"/TRUE/' \
  'all-causes|CordonAdmissionSafety|d' \
  'fresh-sample|CordonAdmissionSafety|d' \
  'inclusive-deadline|DecisionDeadlineSafety|s/c.tick < d.tick/c.tick <= d.tick/' \
  'timely-answer|DecisionDeadlineSafety|s/InTime(question.now, question.deadline)/TRUE/' \
  'discontinuity-default|DecisionDeadlineSafety|s/Default(q)/q/' \
  'timer-terminal-cas|DecisionTerminalOutcomeUnique|s/question.outcomes = {}/TRUE/' \
  'timer-due|DecisionDeadlineSafety|d' \
  'atomic-park|DecisionDeadlineSafety|s/!.parked = TRUE/!.parked = FALSE/' \
  'terminal-cas|DecisionTerminalOutcomeUnique|s/question.outcomes = {}/TRUE/' \
  'draft-ci|DualSeatJoinSafety|d' \
  'complete-round|DualSeatJoinSafety|s/round.frozen/round.policy/' \
  'verdict-pass|DualSeatJoinSafety|d' \
  'exact-review|DualSeatJoinSafety|d' \
  'causal-verdict|BudgetConservation|d' \
  'one-rework|BudgetConservation|d' \
  'replay-debit|BudgetConservation|s/IF <<l,Candidate>> .* ELSE @ + 1/@ + 1/' \
  'invalidate-sample|RestartRecoverySafety|s/!.sample = "missing"/!.sample = host.sample/' \
  'observe-before-recovery|RestartRecoverySafety|d' \
  'restore-round|RestartRecoverySafety|s/= round /= EmptyRound /' \
  'recover-first|RestartRecoverySafety|d'

if ! wait "$launch_pid"; then overall_fail=1; fi
cat "$work/launch.log"
echo
if [[ $overall_fail -ne 0 ]]; then echo "RESULT: FAIL"; exit 1; fi
echo "RESULT: OK"
