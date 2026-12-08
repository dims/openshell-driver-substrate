#!/usr/bin/env bash
# Sandboxes on a pool with no free worker, in three parts. The create race:
# ROUNDS times, two more creates than the pool has workers at the same time.
# One sandbox for each worker must reach Ready, and each other create must
# fail with Substrate's no-room text. A start that waits for room: a stopped sandbox starts
# while each worker runs a sandbox, and gets the worker of a sandbox that is
# deleted FREE_AFTER seconds later. A start that finds no room: it fails
# after two minutes with Substrate's text, the time and the count. Needs
# gateway-up.sh, examples/helpdesk/build.sh, and a pool that runs no sandbox.
# The last line printed is POOL_TEST_EXIT=<rc>.
#
#   harness/scripts/pool-test.sh
#
# Environment: WORK (default $HOME/openshell-substrate), ATESPACE (default
# ate-openshell-microvm), GATEWAY_LOCAL_PORT (default 17670), POOL (default
# openshell-microvm), ROUNDS (default 3), FREE_AFTER (default 20), MODEL_HOST
# and MODEL_PORT (the defaults of gateway-test.sh, for the policy).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
export MODEL_HOST=${MODEL_HOST:-ollama.${ATESPACE}.svc.cluster.local} MODEL_PORT=${MODEL_PORT:-11434}
POOL=${POOL:-openshell-microvm}
ROUNDS=${ROUNDS:-3}
FREE_AFTER=${FREE_AFTER:-20}
export PATH=$WORK/bin:$PATH
TMP=$(mktemp -d)
rc=1 PF='' W=0
# shellcheck source=harness/scripts/gateway-lib.sh
. "$REPO/harness/scripts/gateway-lib.sh"

create() {  # name: a sandbox of the helpdesk image
  os sandbox create --name "$1" --from "$SANDBOX_IMAGE" --policy "$TMP/policy.yaml" --detach \
    -- python3 /opt/helpdesk/agent.py </dev/null
}
actors() { kubectl-ate get actors -a "$ATESPACE" -o json | jq '[.actors[]?] | length'; }
wait_no_actor() {  # seconds: the gateway deletes an actor after its answer
  local i
  for ((i = 0; i < $1; i++)); do [ "$(actors)" = 0 ] && return 0; sleep 1; done
  return 1
}
driver_log() { kubectl -n "$ATESPACE" logs deploy/openshell-gateway -c driver --since-time="$1" 2>/dev/null; }
diagnose() {
  echo "#### diagnostics"
  os sandbox list
  kubectl-ate get actors -a "$ATESPACE" 2>/dev/null
  kubectl-ate get workers 2>/dev/null
  echo "#### driver log"; kubectl -n "$ATESPACE" logs deploy/openshell-gateway -c driver --tail=40 2>/dev/null
}
finish() {
  [ "$rc" -eq 0 ] || diagnose
  [ -z "$PF" ] || kill "$PF" 2>/dev/null
  rm -rf "$TMP"
  echo "POOL_TEST_EXIT=$rc"
}
trap finish EXIT

for t in kubectl kubectl-ate openshell jq; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$REPO/out/helpdesk.env" ] || fail "no out/helpdesk.env: run examples/helpdesk/build.sh"
# shellcheck source=/dev/null  # SANDBOX_IMAGE
. "$REPO/out/helpdesk.env"
"$REPO/harness/scripts/render.sh" "$REPO/examples/helpdesk/data.yaml.tmpl" > "$TMP/policy.yaml"

step "port-forward"; port_forward
step "the pool"
W=$(kubectl -n "$ATESPACE" get workerpool "$POOL" -o jsonpath='{.spec.replicas}') || fail "no WorkerPool $POOL in $ATESPACE"
[[ $W =~ ^[1-9][0-9]*$ ]] || fail "the WorkerPool $POOL has replicas '$W'"
[ "$(actors)" = 0 ] || fail "the atespace has an actor: the pool must run no sandbox"
echo "$W workers, no sandbox"

K=$((W + 2))
faults=0 lost=0
for ((r = 1; r <= ROUNDS; r++)); do
  step "the create race, round $r of $ROUNDS: $K creates at the same time on $W workers"
  since=$(date -u +%FT%TZ)
  pids=() made=()
  # A name for each round: the CLI waits when a create uses the name of a sandbox that the gateway deletes.
  for ((n = 1; n <= K; n++)); do create "race-$r-$n" > "$TMP/create-$n.out" 2>&1 & pids[n]=$!; done
  for ((n = 1; n <= K; n++)); do
    if wait "${pids[n]}"; then
      made+=("race-$r-$n")
      wait_phase "race-$r-$n" Ready 180 || faults=$((faults + 1))
    elif ! flat < "$TMP/create-$n.out" | grep -q 'no worker has room for the actor'; then
      faults=$((faults + 1))
      echo "race-$r-$n: $(flat < "$TMP/create-$n.out" | cut -c1-400)"
    fi
  done
  [ "${#made[@]}" -eq "$W" ] || { faults=$((faults + 1)); echo "round $r: ${#made[@]} sandboxes on $W workers"; }
  # A resume that lost a claim and went again is a line of the driver log.
  lost=$((lost + $(driver_log "$since" | grep -c 'lost the claim of a worker')))
  for name in "${made[@]}"; do os sandbox delete "$name" >/dev/null 2>&1; done
  wait_no_actor 120 || fail "an actor stays after round $r"
done
echo "creates: $((ROUNDS * K)), faults: $faults, lost claims in the driver log: $lost"
[ "$faults" -eq 0 ] || fail "$faults faults in the create race"

step "a start waits for room: held stops, each worker gets a sandbox, and one is deleted $FREE_AFTER s later"
create held >/dev/null || fail "create held"
wait_phase held Ready 180 || fail "held did not reach Ready"
os sandbox exec held -- sh -c 'echo kept > /sandbox/note' || fail "write a file in the sandbox"
os sandbox stop held || fail stop; wait_phase held Stopped 60 || fail "stop phase"
for ((n = 1; n <= W; n++)); do create "fill-$n" >/dev/null || fail "create fill-$n"; done
for ((n = 1; n <= W; n++)); do wait_phase "fill-$n" Ready 180 || fail "fill-$n did not reach Ready"; done
since=$(date -u +%FT%TZ) began=$SECONDS
os sandbox start held > "$TMP/start.out" 2>&1 </dev/null & START=$!
sleep "$FREE_AFTER"
kill -0 "$START" 2>/dev/null || { cat "$TMP/start.out"; fail "the start ended in less than $FREE_AFTER s on a full pool"; }
phase held
driver_log "$since" | grep -q 'a start waits for a worker with room' || fail "the driver did not log the wait"
os sandbox delete fill-1 || fail "delete fill-1"
wait "$START" || { cat "$TMP/start.out"; fail "the start failed after a worker was free"; }
echo "the start took $((SECONDS - began)) s"
wait_phase held Ready 180 || fail "start phase"
out=$(os sandbox exec held -- cat /sandbox/note) || fail "read the file after the start"
[ "$out" = kept ] || fail "the file of the sandbox is not there after the start: '$out'"

step "a start that finds no room in two minutes fails with Substrate's text, the time and the count"
os sandbox stop held || fail stop; wait_phase held Stopped 60 || fail "stop phase"
create fill-1 >/dev/null || fail "create fill-1"
wait_phase fill-1 Ready 180 || fail "fill-1 did not reach Ready"
began=$SECONDS
out=$(os sandbox start held </dev/null) && fail "a start on a full pool passed"
took=$((SECONDS - began))
out=$(flat <<<"$out")
cut -c1-400 <<<"$out"
echo "the start failed after $took s"
grep -q 'no worker has room for the actor; waited 120 s in' <<<"$out" || fail "the failure does not name the wait"
[ "$took" -ge 120 ] || fail "the start failed after $took s, before the two minutes ended"
wait_phase held Stopped 30 || fail "the gateway does not show Stopped after the start that found no room"

step "delete"
os sandbox delete held || fail "delete held"
for ((n = 1; n <= W; n++)); do os sandbox delete "fill-$n" || fail "delete fill-$n"; done
wait_no_actor 120 || fail "an actor stays after the delete"
kubectl-ate get workers 2>/dev/null
rc=0
