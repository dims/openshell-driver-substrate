#!/usr/bin/env bash
# Four images that differ from the helpdesk image, each built on it. owned:
# each directory belongs to uid 1000, as after a tool gave a root image to
# another user. Its sandbox must reach Ready and run as uid 1000. workdir:
# the image has a WORKDIR. Its workload must work there. rootdir: the
# WORKDIR belongs to root, so each boot of its sandbox fails. The sandbox
# must show Error with OpenShell's reason WorkspaceValidationFailed until a
# stop: the driver keeps the cause of the boot, calls its route gone and
# suspends the actor, the gateway refuses a start, and a gateway restart
# changes none of that. After a stop the sandbox is Stopped, and its next
# start must fail the same way with another route. broken: a file is at
# /sandbox, so the root phase of the agent fails. Its create must fail with
# the agent's text in less than a minute, and leave no actor and no record
# of the driver. At the end the atespace has no actor and the driver has no
# record. Needs gateway-up.sh, examples/helpdesk/build.sh, docker, go and
# one free worker. The last line printed is IMAGE_TEST_EXIT=<rc>.
#
#   harness/scripts/image-test.sh
#
# Environment: WORK (default $HOME/openshell-substrate), ATESPACE (default
# ate-openshell-microvm), GATEWAY_LOCAL_PORT (default 17670), REGISTRY
# (default localhost:5001, the registry of kind-up.sh), MODEL_HOST and
# MODEL_PORT (the defaults of gateway-test.sh, for the policy).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
REGISTRY=${REGISTRY:-localhost:5001}
export MODEL_HOST=${MODEL_HOST:-ollama.${ATESPACE}.svc.cluster.local} MODEL_PORT=${MODEL_PORT:-11434}
export PATH=$WORK/bin:$PATH
TMP=$(mktemp -d)
rc=1 PF='' DRIVER_PF=''
# shellcheck source=harness/scripts/gateway-lib.sh
. "$REPO/harness/scripts/gateway-lib.sh"

build() {  # tag, the Dockerfile lines after FROM on stdin: the image by digest
  local ref=$REGISTRY/helpdesk-sandbox:$1
  { echo "FROM $SANDBOX_IMAGE"; cat; } | docker build -q --provenance=false --sbom=false -t "$ref" - >/dev/null || return 1
  docker push -q "$ref" >/dev/null || return 1
  echo "$ref@$("$CRANE" digest "$ref")"
}
create() {  # name image
  os sandbox create --name "$1" --from "$2" --policy "$TMP/policy.yaml" --detach \
    -- python3 /opt/helpdesk/agent.py </dev/null
}
failed_boot() {  # name id: the boot of the sandbox failed and is over; sets $cause, the uid, the route and the generation of that boot in the driver's record
  local i look state='' uid rec
  for ((i = 0; i < 90; i++)); do  # the driver suspends the actor after it wrote the cause
    look=$(kubectl-ate get actors -a "$ATESPACE" "$2" -o json 2>/dev/null) || look=''
    state=$(jq -r '.status.state // empty' <<<"$look" 2>/dev/null)
    [ "$state" = ACTOR_STATE_SUSPENDED ] && break
    sleep 1
  done
  [ "$state" = ACTOR_STATE_SUSPENDED ] || { echo "the actor of $1 is '$state', and the driver suspends the actor of a failed boot" >&2; return 1; }
  uid=$(jq -ser 'select(length == 1) | .[0].metadata.uid | strings | select(length > 0)' <<<"$look" 2>/dev/null) ||
    { echo "no uid of the actor of $1" >&2; return 1; }
  rec=$(record "$2") || return 1
  # The cause is of that actor, no start superseded it, and it has the route
  # and the generation of the launch of the record, which is over.
  cause=$(jq -sce --arg id "$2" --arg uid "$uid" 'select(length == 1) | .[0] | .launch as $l | .failed |
      select(.superseded == false and .actor_uid == $uid and $l.sandbox_id == $id and $l.state == "retired" and
        [$l.actor_uid, $l.route, $l.generation] == [.actor_uid, .route, .generation] and
        (.route | type) == "string" and (.route | test("\\A[a-z0-9-]{16,64}\\z")) and
        (.generation | type) == "string" and .generation != "") |
      {actor_uid, route, generation}' <<<"$rec" 2>/dev/null) ||
    { echo "the driver's record of $2 is not one record with the cause of the boot of its retired launch" >&2; return 1; }
  driver_terms "$(jq -r '.route' <<<"$cause")" || return 1
  jq -e 'all(.[]; .state == "gone")' <<<"$terms" >/dev/null ||
    { echo "the driver (boot $boot) does not call the route of the failed boot gone: $terms" >&2; return 1; }
  # The Error is of the boot and of no stop: Suspended=True is the row of a stop.
  getj "$1" | jq -se --arg id "$2" 'length == 1 and (.[0] | .id == $id and .phase == "Error" and
      any(.conditions[]?; .type == "Ready" and .status == "False" and .reason == "WorkspaceValidationFailed") and
      all(.conditions[]?; (.type == "Suspended" and .status == "True") | not))' >/dev/null 2>&1 ||
    { echo "$1 does not show Error with Ready=False WorkspaceValidationFailed and no Suspended=True" >&2; return 1; }
}
diagnose() {
  echo "#### diagnostics"
  os sandbox list
  kubectl-ate get actors -a "$ATESPACE" 2>/dev/null
  echo "#### gateway log"; kubectl -n "$ATESPACE" logs deploy/openshell-gateway --tail=30 2>/dev/null
  echo "#### agent messages"
  kubectl logs -n "$ATESPACE" -l ate.dev/worker-pool --tail=-1 2>/dev/null |
    jq -r 'select(.message | test("agent")) | "\(.time[11:19]) \(.labels."ate.actor.container.name")\t\(.message)"' 2>/dev/null |
    tail -20 | cut -c1-220
}
finish() {
  [ "$rc" -eq 0 ] || diagnose
  [ -z "$PF" ] || kill "$PF" 2>/dev/null
  [ -z "$DRIVER_PF" ] || kill "$DRIVER_PF" 2>/dev/null
  rm -rf "$TMP"
  echo "IMAGE_TEST_EXIT=$rc"
}
trap finish EXIT

for t in kubectl kubectl-ate openshell jq curl docker; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$REPO/out/helpdesk.env" ] || fail "no out/helpdesk.env: run examples/helpdesk/build.sh"
# shellcheck source=/dev/null  # SANDBOX_IMAGE
. "$REPO/out/helpdesk.env"
# shellcheck source=harness/scripts/crane.sh
. "$REPO/harness/scripts/crane.sh"
"$REPO/harness/scripts/render.sh" "$REPO/examples/helpdesk/data.yaml.tmpl" > "$TMP/policy.yaml"

step "port-forward"; port_forward
names=$(actor_names) || fail "no list of the actors"
[ "$names" = '[]' ] || fail "the atespace has an actor"

step "the four images"
owned=$(build owned <<'EOF'
USER root
RUN find / -xdev \( -path /proc -o -path /sys -o -path /dev \) -prune -o -type d -print0 | xargs -0 chown 1000:1000
USER 1000:1000
EOF
) || fail "the build of the image owned"
workdir=$(build workdir <<'EOF'
USER root
RUN mkdir /app && chown 1000:1000 /app
WORKDIR /app
USER 1000:1000
EOF
) || fail "the build of the image workdir"
rootdir=$(build rootdir <<'EOF'
USER root
RUN mkdir /app
WORKDIR /app
USER 1000:1000
EOF
) || fail "the build of the image rootdir"
broken=$(build broken <<'EOF'
USER root
RUN rm -rf /sandbox && : > /sandbox
USER 1000:1000
EOF
) || fail "the build of the image broken"
echo "$owned"; echo "$workdir"; echo "$rootdir"; echo "$broken"

step "owned: each directory of the image belongs to uid 1000"
create owned "$owned" || fail "create owned"
wait_phase owned Ready 180 || fail "owned did not reach Ready"
out=$(os sandbox exec owned -- sh -c 'id -u; stat -c %u /etc /run /usr') || fail "exec in owned"
echo "$out" | tr '\n' ' '; echo
[ "$out" = $'1000\n1000\n1000\n1000' ] || fail "owned does not run as uid 1000 in an image of uid 1000"
os sandbox exec owned -- cat /etc/resolv.conf || fail "the resolver file of owned"
os sandbox delete owned || fail "delete owned"
wait_no_actor 120 || fail "an actor stays after the delete of owned"

step "workdir: the workload works in the WORKDIR of its image"
create workdir "$workdir" || fail "create workdir"
wait_phase workdir Ready 180 || fail "workdir did not reach Ready"
out=$(os sandbox exec workdir -- sh -c 'pwd; echo kept > note; cat /app/note') || fail "exec in workdir"
echo "$out" | tr '\n' ' '; echo
[ "$out" = $'/app\nkept' ] || fail "the workload of workdir does not work in /app"
os sandbox delete workdir || fail "delete workdir"
wait_no_actor 120 || fail "an actor stays after the delete of workdir"

step "rootdir: the supervisor refuses a WORKDIR of root, and the sandbox stays in Error until a stop"
out=$(create rootdir "$rootdir" | flat)  # the CLI ends with an error when the sandbox shows Error before Ready
cut -c1-500 <<<"$out"
wait_phase rootdir Error 60 || fail "rootdir did not reach Error"
phase rootdir
id=$(sandbox_id rootdir Error) || fail "no id of rootdir in Error"
failed_boot rootdir "$id" || fail "the failed boot of rootdir"
first=$cause old_boot=$boot
echo "the driver keeps the cause of the boot with the route $(jq -r '.route' <<<"$first") and calls that route gone; the actor is suspended"
# The gateway refuses a start of a sandbox in Error, and the driver gets no call.
out=$(os sandbox start rootdir </dev/null | flat) && fail "a start of rootdir in Error passed"
cut -c1-400 <<<"$out"
grep -q 'stop the sandbox before retrying start' <<<"$out" || fail "the refusal of the start does not say to stop the sandbox first"
failed_boot rootdir "$id" || fail "rootdir after the refused start"
[ "$cause" = "$first" ] || fail "the driver's record of rootdir has another cause after the refused start"
# The gateway keeps an Error by itself. The record in a new process of the
# driver shows that the driver keeps the cause.
kubectl -n "$ATESPACE" rollout restart deploy/openshell-gateway >/dev/null || fail "rollout restart"
kubectl -n "$ATESPACE" rollout status deploy/openshell-gateway --timeout=300s >/dev/null || fail "rollout status"
port_forward
wait_phase rootdir Error 60 || fail "rootdir is not in Error after the restart of the gateway"
failed_boot rootdir "$id" || fail "rootdir after the restart of the gateway"
[ "$boot" != "$old_boot" ] || fail "the driver has the boot $boot before the restart of the gateway and after it"
[ "$cause" = "$first" ] || fail "the driver's record of rootdir has another cause after the restart of the gateway"
echo "after the restart of the gateway the driver (boot $boot) has the same cause"
# A stop is the way out of the Error. The next boot fails the same way.
os sandbox stop rootdir || fail "stop rootdir"
wait_phase rootdir Stopped 60 || fail "rootdir is not Stopped after its stop"
out=$(os sandbox start rootdir </dev/null | flat)  # the CLI can end with the Error of the boot
cut -c1-400 <<<"$out"
wait_phase rootdir Error 120 || fail "rootdir did not reach Error after its second start"
failed_boot rootdir "$id" || fail "the second failed boot of rootdir"
[ "$(jq -r '.route' <<<"$cause")" != "$(jq -r '.route' <<<"$first")" ] || fail "the second boot of rootdir has the route of the first"
echo "the second boot failed with the route $(jq -r '.route' <<<"$cause")"
os sandbox delete rootdir || fail "delete rootdir"
wait_no_actor 120 || fail "an actor stays after rootdir"
wait_no_record 60 || fail "the records of the driver after the delete of rootdir"

step "broken: the root phase of the agent fails, and the create says why"
began=$SECONDS
out=$(create broken "$broken") && fail "the create of an image with a file at /sandbox passed"
took=$((SECONDS - began))
out=$(flat <<<"$out")
cut -c1-500 <<<"$out"
echo "the create failed after $took s"
grep -q 'the root phase: /sandbox is not a directory' <<<"$out" || fail "the failure does not name the reason of the agent"
[ "$took" -lt 60 ] || fail "the create failed after $took s: the report did not end the start"
wait_no_actor 120 || fail "an actor stays after the failed create"
wait_no_record 60 || fail "the records of the driver after the failed create"
for ((i = 0; i < 60; i++)); do  # the gateway deletes the sandbox of a failed create itself
  now=$(sandboxes) || fail "no list of the sandboxes of the gateway"
  left=$(jq -c '[.[].name | select(IN("owned", "workdir", "rootdir", "broken"))]' <<<"$now")
  [ "$left" = '[]' ] && break
  sleep 1
done
os sandbox list
[ "$i" -lt 60 ] || fail "these stay in the list of the gateway: $left"
echo "the list is free of each after $i s"
names=$(actor_names) || fail "no list of the actors"
kept=$(records) || fail "no list of the records of the driver"
[ "$names$kept" = '[][]' ] || fail "at the end the atespace has the actors $names and the driver has the records $kept"
echo "no actor and no record of the driver at the end"
kubectl-ate get workers 2>/dev/null
rc=0
