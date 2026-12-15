#!/usr/bin/env bash
# Four images that differ from the helpdesk image, each built on it. owned:
# each directory belongs to uid 1000, as after a tool gave a root image to
# another user. Its sandbox must reach Ready and run as uid 1000. workdir:
# the image has a WORKDIR. Its workload must work there. rootdir: the
# WORKDIR belongs to root. Its sandbox must show Error with OpenShell's
# reason WorkspaceValidationFailed, or its create must fail with OpenShell's
# text for it. broken: a file is at /sandbox, so the root phase of the agent
# fails. Its create must fail with the agent's text in less than a minute,
# and leave no actor and no record of the driver. At the end the atespace
# has no actor and the driver has no record. Needs gateway-up.sh,
# examples/helpdesk/build.sh, docker, go and one free worker. The last line
# printed is IMAGE_TEST_EXIT=<rc>.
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
rc=1 PF=''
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
  rm -rf "$TMP"
  echo "IMAGE_TEST_EXIT=$rc"
}
trap finish EXIT

for t in kubectl kubectl-ate openshell jq docker; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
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

step "rootdir: the supervisor refuses a WORKDIR of root, and the sandbox shows OpenShell's reason"
out=$(create rootdir "$rootdir" | flat)  # it fails when the gateway shows Error before Ready
cut -c1-500 <<<"$out"
if grep -q 'an agent reported: OCI WorkingDir is not usable by the sandbox identity' <<<"$out"; then
  echo "the report came before the start ended: the create failed with OpenShell's text"
else  # the usual order: create_sandbox passed, and the gateway keeps the sandbox
  wait_phase rootdir Error 60 || fail "rootdir did not reach Error"
  out=$(phase rootdir); echo "$out"
  grep -q 'Ready=False WorkspaceValidationFailed' <<<"$out" || fail "rootdir does not show OpenShell's reason"
  os sandbox delete rootdir || fail "delete rootdir"
fi
wait_no_actor 120 || fail "an actor stays after rootdir"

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
