#!/usr/bin/env bash
# A main process that ends, under each restart policy. The main of a sandbox
# writes a line for its run, waits for an exit code in a file and ends with
# it. never: an exit 0 must give Completed and an exit 3 must give Error,
# each with the exit code and OpenShell's reason. The boot stays: the actor
# runs and holds its worker until a stop or a delete, the route is live and
# the driver has no cause, and the sandbox keeps its id, the instance of
# its main and its count of restarts. OpenShell refuses an exec in a sandbox
# that is not Ready, and the test asserts that refusal. on-failure: an exit
# 3 must give a new boot of the same sandbox: Ready, a second run, a new
# instance of the main, a new route that is live, the route before it gone,
# and no cause. The exit 0 of that boot must give Completed, with no restart
# in 10 s. always: an exit 0 must give a new boot too. At the end the
# atespace has no actor and the driver has no record. Needs gateway-up.sh,
# examples/helpdesk/build.sh and one free worker. The last line printed is
# EXIT_TEST_EXIT=<rc>.
#
#   harness/scripts/exit-test.sh
#
# Environment: WORK (default $HOME/openshell-substrate), ATESPACE (default
# ate-openshell-microvm), GATEWAY_LOCAL_PORT (default 17670), MODEL_HOST and
# MODEL_PORT (the defaults of gateway-test.sh, for the policy).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
export MODEL_HOST=${MODEL_HOST:-ollama.${ATESPACE}.svc.cluster.local} MODEL_PORT=${MODEL_PORT:-11434}
export PATH=$WORK/bin:$PATH
TMP=$(mktemp -d)
rc=1 PF='' DRIVER_PF=''
# shellcheck source=harness/scripts/gateway-lib.sh
. "$REPO/harness/scripts/gateway-lib.sh"

create() {  # name policy: the main writes a line for its run, waits for an exit code in /sandbox/code and ends with it
  # shellcheck disable=SC2016  # the sandbox's shell expands it
  os sandbox create --name "$1" --from "$SANDBOX_IMAGE" --policy "$TMP/policy.yaml" --detach --restart-policy "$2" \
    -- sh -c 'echo run >> /sandbox/runs; until [ -s /sandbox/code ]; do sleep 1; done; code=$(cat /sandbox/code); rm /sandbox/code; exit "$code"' </dev/null
}
end_main() { os sandbox exec "$1" -- sh -c "echo $2 > /sandbox/code"; }  # name code: the main of the sandbox ends with the code
runs() {  # name: sets $ran, the count of the runs of its main, from an exec that prints a mark too and ends with 7
  local out st
  out=$(os sandbox exec "$1" -- sh -c 'echo exec-mark; grep -c "" /sandbox/runs; exit 7'); st=$?
  ran=$(sed -n 2p <<<"$out")
  [ "$st" -eq 7 ] && [ "$(sed -n 1p <<<"$out")" = exec-mark ] && [[ $ran =~ ^[0-9]+$ ]] ||
    { echo "an exec in $1 ended with $st, and its output is not the mark and a count of runs" >&2; return 1; }
}
instance() {  # name: the instance of its main, as the gateway names it
  getj "$1" | jq -ser 'select(length == 1) | .[0].main_process_instance_id | strings | select(length > 0)' 2>/dev/null
}
ready() {  # name: its first boot is Ready and its main ran one time; sets $id, $inst, the instance of that main, and $route, the route of the boot, which the driver calls live
  local i
  wait_phase "$1" Ready 180 || return 1
  id=$(sandbox_id "$1" Ready) || { echo "no id of $1 in Ready" >&2; return 1; }
  inst=$(instance "$1") || { echo "$1 names no instance of its main in Ready" >&2; return 1; }
  live_route "$id" || return 1
  for ((i = 0; i < 30; i++)); do runs "$1" 2>/dev/null && break; sleep 1; done  # the main writes its line after Ready
  [ "$i" -lt 30 ] && [ "$ran" = 1 ] || { echo "the main of $1 did not run one time at its first Ready" >&2; return 1; }
}
main_result() {  # name phase code reason: the sandbox shows the result of its main: the phase, the exit code, the reason of Ready=False, and no Suspended=True
  getj "$1" | jq -se --arg ph "$2" --argjson code "$3" --arg reason "$4" 'length == 1 and (.[0] | .phase == $ph and .exit_code == $code and
      any(.conditions[]?; .type == "Ready" and .status == "False" and .reason == $reason) and
      all(.conditions[]?; (.type == "Suspended" and .status == "True") | not))' >/dev/null 2>&1
}
no_cause() {  # sandbox id: the driver's record of it has no cause, or one that a later start superseded
  local rec
  rec=$(record "$1") || return 1
  jq -se 'length == 1 and (.[0].failed | . == null or .superseded == true)' <<<"$rec" >/dev/null 2>&1 ||
    { echo "the driver's record of $1 is not one record with no cause of a boot" >&2; return 1; }
}
ended() {  # name id phase instance restarts: the sandbox of the id is in the phase, with the instance of the main that ended and that count of restarts
  getj "$1" | jq -se --arg id "$2" --arg ph "$3" --arg inst "$4" --argjson n "$5" 'length == 1 and (.[0] |
      .id == $id and .phase == $ph and .main_process_instance_id == $inst and .restart_count == $n)' >/dev/null 2>&1
}
boot_stays() {  # name id route phase instance restarts: the boot of the route stays after the end of its main: the sandbox passes ended, the actor runs, the route is live, the driver has no cause, and OpenShell refuses an exec in that phase
  local out
  ended "$1" "$2" "$4" "$5" "$6" || { echo "$1 is not the sandbox $2 in $4 with the instance of the main that ended and $6 restarts" >&2; return 1; }
  kubectl-ate get actors -a "$ATESPACE" "$2" -o json 2>/dev/null | jq -se 'length == 1 and .[0].status.state == "ACTOR_STATE_RUNNING"' >/dev/null 2>&1 ||
    { echo "the actor of $1 does not run after the end of its main" >&2; return 1; }
  live_route "$2" || return 1
  [ "$route" = "$3" ] || { echo "$1 has the route $route after the end of its main, and its boot had $3" >&2; return 1; }
  no_cause "$2" || return 1
  out=$(os sandbox exec "$1" -- true | flat) && { echo "an exec in $1 passed, and $1 is $4" >&2; return 1; }
  grep -q -F "sandbox '$1' is not ready (phase: $4)" <<<"$out" ||
    { echo "the refusal of an exec in $1 does not say that it is not ready in the phase $4" >&2; return 1; }
}
boot_replaced() {  # name id route instance: after the end of its main the same sandbox has a new boot: Ready, one restart, a second run, a new instance, a new route that is live, that route gone, and no cause; sets $inst and $route of the new boot
  local i look='' now
  for ((i = 0; i < 180; i++)); do  # a Ready with no restart is the Ready of the boot before
    look=$(getj "$1" | jq -sc --arg id "$2" 'select(length == 1) | .[0] | select(.id == $id) | {phase, restart_count}' 2>/dev/null) || look=''
    [ "$look" = '{"phase":"Ready","restart_count":1}' ] && runs "$1" 2>/dev/null && [ "$ran" = 2 ] && break
    sleep 1
  done
  [ "$i" -lt 180 ] || { echo "$1 is not Ready with one restart and a second run of its main: $look" >&2; return 1; }
  now=$(instance "$1") || { echo "$1 names no instance of its main after the restart" >&2; return 1; }
  [ "$now" != "$4" ] || { echo "$1 has the instance $now of the main that ended" >&2; return 1; }
  inst=$now
  live_route "$2" || return 1
  [ "$route" != "$3" ] || { echo "$1 has the route $route of the boot before its restart" >&2; return 1; }
  driver_terms "$3" || return 1
  jq -e 'all(.[]; .state == "gone")' <<<"$terms" >/dev/null ||
    { echo "the driver (boot $boot) does not call the route $3 of the boot before the restart gone: $terms" >&2; return 1; }
  no_cause "$2"
}
remove() {  # name: deletes the sandbox; no actor and no record of the driver stay
  os sandbox delete "$1" || return 1
  wait_no_actor 120 || return 1
  wait_no_record 60
}
never() {  # code phase reason: a sandbox of the policy never, whose main ends with the code
  local name=never$1
  step "never, exit $1: the sandbox shows $2, its boot stays and OpenShell refuses an exec"
  create "$name" never >/dev/null || fail "create $name"
  ready "$name" || fail "$name after its create"
  first=$route
  end_main "$name" "$1" || fail "the exit code for the main of $name"
  wait_phase "$name" "$2" 60 || fail "$name is not $2 after the exit $1 of its main"
  main_result "$name" "$2" "$1" "$3" || fail "$name does not show the exit code $1 with Ready=False $3 and no Suspended=True"
  boot_stays "$name" "$id" "$first" "$2" "$inst" 0 || fail "the boot of $name after the end of its main"
  echo "$name: exit code $1, Ready=False $3, the actor runs, the route $first is live, and OpenShell refuses an exec"
  remove "$name" || fail "the delete of $name"
}
diagnose() {
  echo "#### diagnostics"
  os sandbox list
  kubectl-ate get actors -a "$ATESPACE" 2>/dev/null
  echo "#### gateway log"; kubectl -n "$ATESPACE" logs deploy/openshell-gateway --tail=40 2>/dev/null
}
finish() {
  [ "$rc" -eq 0 ] || diagnose
  [ -z "$PF" ] || kill "$PF" 2>/dev/null
  [ -z "$DRIVER_PF" ] || kill "$DRIVER_PF" 2>/dev/null
  rm -rf "$TMP"
  echo "EXIT_TEST_EXIT=$rc"
}
trap finish EXIT

for t in kubectl kubectl-ate openshell jq curl; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$REPO/out/helpdesk.env" ] || fail "no out/helpdesk.env: run examples/helpdesk/build.sh"
# shellcheck source=/dev/null  # SANDBOX_IMAGE
. "$REPO/out/helpdesk.env"
"$REPO/harness/scripts/render.sh" "$REPO/examples/helpdesk/data.yaml.tmpl" > "$TMP/policy.yaml"

step "port-forward"; port_forward
names=$(actor_names) || fail "no list of the actors"
[ "$names" = '[]' ] || fail "the atespace has an actor"

never 0 Completed MainProcessCompleted
never 3 Error MainProcessFailed

step "on-failure: an exit 3 gives a new boot, and the exit 0 of that boot ends the sandbox"
create onfailure on-failure >/dev/null || fail "create onfailure"
ready onfailure || fail "onfailure after its create"
first=$route
end_main onfailure 3 || fail "the exit code for the first main of onfailure"
boot_replaced onfailure "$id" "$first" "$inst" || fail "the boot of onfailure after the exit 3 of its main"
second=$route
echo "onfailure runs again: the route $second is live, and the route $first is gone"
end_main onfailure 0 || fail "the exit code for the second main of onfailure"
wait_phase onfailure Completed 60 || fail "onfailure is not Completed after the exit 0 of its second main"
main_result onfailure Completed 0 MainProcessCompleted || fail "onfailure does not show the exit code 0 with Ready=False MainProcessCompleted and no Suspended=True"
for ((i = 0; i < 10; i++)); do  # 10 s: a third run of the main needs a restart
  ended onfailure "$id" Completed "$inst" 1 || fail "onfailure did not stay Completed with the instance of its second main and one restart"
  sleep 1
done
boot_stays onfailure "$id" "$second" Completed "$inst" 1 || fail "the boot of onfailure after the end of its second main"
echo "onfailure: Completed with one restart, the actor runs, the route $second is live, and OpenShell refuses an exec"
remove onfailure || fail "the delete of onfailure"

step "always: an exit 0 gives a new boot"
create always always >/dev/null || fail "create always"
ready always || fail "always after its create"
first=$route
end_main always 0 || fail "the exit code for the main of always"
boot_replaced always "$id" "$first" "$inst" || fail "the boot of always after the exit 0 of its main"
echo "always runs again: the route $route is live, and the route $first is gone"
remove always || fail "the delete of always"

names=$(actor_names) || fail "no list of the actors"
kept=$(records) || fail "no list of the records of the driver"
[ "$names$kept" = '[][]' ] || fail "at the end the atespace has the actors $names and the driver has the records $kept"
echo "no actor and no record of the driver at the end"
kubectl-ate get workers 2>/dev/null
rc=0
