#!/usr/bin/env bash
# Two sandboxes through the gateway, start to finish. alice: create to
# Ready, the TLS of the endpoint of the agents, exec and logs, the agent's
# egress allow-list, a chat, a suspend that
# the gateway refuses, stop and start (the files of the sandbox stay, the
# workload is a new one), a Substrate-side resume behind a stop (it fails, and
# the gateway stays Stopped), a gateway pod restart behind a stop, a
# Substrate-side suspend (a stop for the gateway), her worker's death (Error,
# then stop and start), delete. bob: created after her from the same template
# and untouched until the end. The agent is reached with `openshell sandbox
# exec`. Needs gateway-up.sh, examples/helpdesk/build.sh and two free workers.
# With WITH_MODEL=1 the chats go to the model endpoint
# (examples/helpdesk/model-up.sh) and the egress check expects it reachable
# too; without it the agent answers on its own and the egress check is the
# refusal only. The last line printed is GATEWAY_TEST_EXIT=<rc>.
#
#   harness/scripts/gateway-test.sh
#
# Environment: WORK (default $HOME/openshell-substrate), ATESPACE (default
# ate-openshell-microvm), GATEWAY_LOCAL_PORT (default 17670), WITH_MODEL,
# MODEL_HOST, MODEL_PORT and MODEL_NAME (the defaults of model-up.sh).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
WITH_MODEL=${WITH_MODEL:-}
export MODEL_HOST=${MODEL_HOST:-ollama.${ATESPACE}.svc.cluster.local} MODEL_PORT=${MODEL_PORT:-11434}
MODEL_NAME=${MODEL_NAME:-qwen2.5:1.5b}
LAUNCH_HOST=openshell-driver.${ATESPACE}.svc.cluster.local
export PATH=$WORK/bin:$PATH
TMP=$(mktemp -d)
rc=1 PF='' DRIVER_PF=''
declare -A ID=()
# shellcheck source=harness/scripts/gateway-lib.sh
. "$REPO/harness/scripts/gateway-lib.sh"

actor() { kubectl-ate get actors -a "$ATESPACE" "${ID[$1]}" -o json 2>/dev/null; }
actor_state() { actor "$1" | jq -r '.status.state // empty'; }
worker_pod() { actor "$1" | jq -r '.status.workerAssignment.workerPod // empty'; }
wait_actor() {  # name state-pattern seconds: polls twice a second
  local i
  for ((i = 0; i < 2 * $3; i++)); do [[ $(actor_state "$1") =~ ^($2)$ ]] && return 0; sleep 0.5; done
  echo "the actor of $1 is $(actor_state "$1"), wanted $2" >&2; return 1
}
create() {  # name: the helpdesk agent, with the model's environment when asked
  local env=()
  [ -z "$WITH_MODEL" ] || env=(--env "OPENAI_BASE_URL=http://$MODEL_HOST:$MODEL_PORT/v1" --env "HELPDESK_MODEL=$MODEL_NAME")
  os sandbox create --name "$1" --from "$SANDBOX_IMAGE" --policy "$TMP/policy.yaml" --detach "${env[@]}" \
    -- python3 /opt/helpdesk/agent.py || return 1
  ID[$1]=$(getj "$1" | jq -r '.id // empty')
  [ -n "${ID[$1]}" ] || { echo "no sandbox id for $1" >&2; return 1; }
}
agent() {  # name status|chat|egress [args]: the agent over loopback, from inside the sandbox
  os sandbox exec "$1" -- python3 /opt/helpdesk/agent.py "${@:2}"
}
expect_turns() {  # name n: the agent's history has n turns
  local out got
  out=$(agent "$1" status) || { echo "$out"; return 1; }
  got=$(jq -r '.turns' <<<"$out") || { echo "$out"; return 1; }
  [ "$got" = "$2" ] || { echo "$1 reports turns=$got, expected $2" >&2; return 1; }
  echo "$1 turns=$got"
}
chat() {  # name message: a reply, not the agent's error JSON
  local out
  out=$(agent "$1" chat "$2") || { cut -c1-200 <<<"$out"; return 1; }
  jq -e '.reply' <<<"$out" >/dev/null || { cut -c1-200 <<<"$out"; return 1; }
  cut -c1-120 <<<"$out"
}
egress() {  # name url true|false: whether the agent reaches the url; the sandbox refuses a connection with EACCES
  local out
  out=$(agent "$1" egress "$2") || { echo "$out"; return 1; }
  cut -c1-200 <<<"$out"
  jq -e --argjson want "$3" '.reached == $want and ($want or (.error // "" | contains("[Errno 13]")))' <<<"$out" >/dev/null
}
actor_messages() {
  echo "#### actor container messages"
  kubectl logs -n "$ATESPACE" -l ate.dev/worker-pool --tail=-1 2>/dev/null |
    jq -r --arg a "${ID[alice]:-}" 'select(.labels."ate.actor.name" == $a and (.message | test("agent|Error|error|exited|attached|accepted|PROC:|SSH"))) | "\(.time[11:19]) \(.labels."ate.actor.container.name")\t\(.message)"' 2>/dev/null |
    tail -60 | cut -c1-220
}
diagnose() {
  echo "#### diagnostics"
  for s in "${!ID[@]}"; do phase "$s"; done
  kubectl-ate get actors -a "$ATESPACE" 2>/dev/null
  echo "#### gateway log"; kubectl -n "$ATESPACE" logs deploy/openshell-gateway --tail=70 2>/dev/null | sed -e 's/\x1b\[[0-9;]*m//g' | grep -v 'request{' | cut -c1-240
  actor_messages
}
finish() {
  [ "$rc" -eq 0 ] || diagnose
  [ -z "$PF" ] || kill "$PF" 2>/dev/null
  [ -z "$DRIVER_PF" ] || kill "$DRIVER_PF" 2>/dev/null
  rm -rf "$TMP"
  echo "GATEWAY_TEST_EXIT=$rc"
}
trap finish EXIT

for t in kubectl kubectl-ate openshell jq openssl curl; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$REPO/out/helpdesk.env" ] || fail "no out/helpdesk.env: run examples/helpdesk/build.sh"
# shellcheck source=/dev/null  # SANDBOX_IMAGE
. "$REPO/out/helpdesk.env"
"$REPO/harness/scripts/render.sh" "$REPO/examples/helpdesk/data.yaml.tmpl" > "$TMP/policy.yaml"

step "port-forward"; port_forward
step "cleanup"
for s in alice bob; do os sandbox delete "$s" >/dev/null 2>&1; done; sleep 2

step "create alice, then bob"
create alice || fail "create alice"
wait_phase alice Ready 180 || fail "alice did not reach Ready"
echo "GATEWAY_SANDBOX_READY $(date -u +%H:%M:%SZ)"
create bob || fail "create bob"
wait_phase bob Ready 180 || fail "bob did not reach Ready"
pod_a=$(worker_pod alice) pod_b=$(worker_pod bob)
[[ -n $pod_a && -n $pod_b && $pod_a != "$pod_b" ]] || fail "alice and bob do not have a worker each: '$pod_a' and '$pod_b'"

step "the endpoint of the agents is TLS only"
# Each sandbox that is Ready got its launch through the egress, over TLS on
# both sides: the driver has no other listener. These are the parts.
kubectl-ate get egress-policy "${ID[alice]}" -a "$ATESPACE" -o json |
  jq -e --arg host "$LAUNCH_HOST" 'any(.rules[]?; .https.hostnames == [$host] and .https.ports.numbers == [17790])' >/dev/null ||
  fail "the egress policy of alice has no https rule for the endpoint"
# To the driver's ports, not through the egress. kubectl takes a free local
# port. Each call has a port-forward of its own: kubectl ends a forward when
# one of its connections is reset, and a server that refuses a client in the
# handshake can reset it.
driver_forward() {  # port: the local end is $driver_port
  local i
  : > "$TMP/driver-pf.log"  # not the line of the forward before this one
  kubectl -n "$ATESPACE" port-forward svc/openshell-driver ":$1" > "$TMP/driver-pf.log" 2>&1 & DRIVER_PF=$!
  for ((i = 0; i < 30; i++)); do
    driver_port=$(sed -n 's/^Forwarding from 127\.0\.0\.1:\([0-9]*\) .*/\1/p' "$TMP/driver-pf.log")
    [ -z "$driver_port" ] || return 0
    sleep 1
  done
  fail "no port-forward to the port $1 of the driver"
}
driver_unforward() { kill "$DRIVER_PF" 2>/dev/null; wait "$DRIVER_PF" 2>/dev/null; DRIVER_PF=''; }
driver_forward 17790
openssl s_client -connect "127.0.0.1:$driver_port" -servername "$LAUNCH_HOST" -CAfile "$WORK/egress-roots/ca.crt" \
  -verify_return_error -verify_hostname "$LAUNCH_HOST" </dev/null > "$TMP/s_client.out" 2>&1 ||
  { tail -5 "$TMP/s_client.out"; fail "the driver's certificate is not one of the launch CA for $LAUNCH_HOST"; }
driver_unforward
driver_forward 17790
code=$(curl -q -s --noproxy '*' -o /dev/null -m 10 -w '%{http_code}' -X POST "http://127.0.0.1:$driver_port/v1/agent"); curl_rc=$?
driver_unforward
[ "$curl_rc" -ne 7 ] || fail "no connection to the driver's port"
# A timeout shows no refusal.
[ "$curl_rc" -ne 28 ] || fail "the driver did not close a connection with no TLS in 10 s"
[ "$code" = 000 ] || fail "the driver answered a request with no TLS: HTTP $code"
echo "an https rule, a certificate of the launch CA for $LAUNCH_HOST, no answer with no TLS (curl exit $curl_rc)"

step "each port of the driver has its own router"
# The agents' port serves the agents only, and the other port serves the
# front only: a client with no certificate of the front gets no HTTP answer
# there.
driver_post() {  # port path body [curl argument]...: one request over TLS; sets $answer
  local port=$1 path=$2 body=$3 code
  shift 3
  driver_forward "$port"
  code=$(curl -q -sS --noproxy '*' -o /dev/null -m 10 -w '%{http_code}' --resolve "$LAUNCH_HOST:$driver_port:127.0.0.1" \
    --cacert "$WORK/egress-roots/ca.crt" --tlsv1.3 -H 'content-type: application/json' -d "$body" "$@" \
    "https://$LAUNCH_HOST:$driver_port$path" 2> "$TMP/curl.err")
  answer="HTTP $code, curl exit $?"
  driver_unforward
}
front_cert=(--cert "$WORK/gateway/pki/front-client.crt" --key "$WORK/gateway/pki/front-client.key")
for path in /v1/terms /v1/admit; do
  driver_post 17790 "$path" '{"routes":[]}'
  [ "$answer" = "HTTP 404, curl exit 0" ] || fail "the agents' port has the path $path of the front: $answer"
done
driver_post 17790 /v1/agent '{}'
[ "$answer" = "HTTP 401, curl exit 0" ] || fail "the agents' port answered a request with no token: $answer"
driver_post 8444 /v1/terms '{"routes":[]}' "${front_cert[@]}"
[ "$answer" = "HTTP 200, curl exit 0" ] || fail "the driver did not answer the front: $answer"
driver_post 8444 /v1/agent '{}' "${front_cert[@]}"
[ "$answer" = "HTTP 404, curl exit 0" ] || fail "the port of the front has the path of the agents: $answer"
driver_post 8444 /v1/terms '{"routes":[]}'
[[ $answer == "HTTP 000, curl exit "* && $answer != *"exit 0" && $answer != *"exit 7" ]] ||
  fail "the driver answered a client with no certificate on the port of the front: $answer"
grep -q -i -F 'alert certificate required' "$TMP/curl.err" ||
  fail "no TLS alert 'certificate required' for a client with no certificate: $(head -n 1 "$TMP/curl.err")"
echo "404, 404 and 401 on the agents' port; 200 and 404 for the front and no answer with no certificate on its port"

step "exec and logs"
os sandbox exec alice -- cat /etc/resolv.conf || fail exec
# The supervisor's proxy terminates TLS only when the workload has its CA.
# shellcheck disable=SC2016  # the sandbox's shell expands it
os sandbox exec alice -- sh -c 'test -s "$SSL_CERT_FILE" && echo "CA bundle: $SSL_CERT_FILE"' || fail "the workload has no CA bundle of the supervisor's proxy"
out=$(os logs alice -n 3) || fail logs
[ -n "$out" ] || fail "the gateway has no log line of alice"
cut -c1-160 <<<"$out"

step "the agent is fresh, and its egress is an allow-list"
expect_turns alice 0 || fail status
egress alice https://example.com/ false || fail "the sandbox did not refuse the connection to example.com"
[ -z "$WITH_MODEL" ] || egress alice "http://$MODEL_HOST:$MODEL_PORT/api/tags" true || fail "the model host was not reachable from the sandbox"
chat alice "User foo reports their database is timing out. Answer in one line." || fail chat
expect_turns alice 1 || fail status

step "gateway suspend is refused: the driver has no suspend capability"
# No terminal on stdin: the CLI wraps its error text at the terminal's width.
out=$(os sandbox suspend alice </dev/null) && fail "the gateway accepted a suspend"
echo "$out"
flat <<<"$out" | grep -q 'does not support sandbox suspend' || fail "the refusal does not name the missing capability"
[ "$(getj alice | jq -r '.phase // empty')" = "Ready" ] || fail "alice left Ready after the refused suspend"
expect_turns alice 1 || fail status

step "gateway stop, then start: the files of the sandbox stay, the workload is a new one"
os sandbox exec alice -- sh -c 'echo kept > /sandbox/note' || fail "write a file in the sandbox"
os sandbox stop alice || fail stop; wait_phase alice Stopped 60 || fail "stop phase"
os sandbox start alice || fail start; wait_phase alice Ready 120 || fail "start phase"
out=$(os sandbox exec alice -- cat /sandbox/note) || fail "read the file after the start"
[ "$out" = kept ] || fail "the file of the sandbox is not there after the start: '$out'"
expect_turns alice 0 || fail "the start did not boot a new workload"
chat alice "Say hi in three words." || fail chat; expect_turns alice 1 || fail status

step "a Substrate-side resume behind a stop: no agent gets a launch, the gateway stays Stopped"
os sandbox stop alice || fail stop; wait_phase alice Stopped 60 || fail "stop phase"
# Substrate ends the resume when its wakeup probe gives up, after 2 minutes.
kubectl-ate resume actor -a "$ATESPACE" "${ID[alice]}" > "$TMP/resume.out" 2>&1 & RESUME=$!
for ((i = 0; i < 90; i++)); do
  kill -0 "$RESUME" 2>/dev/null || break
  ph=$(getj alice | jq -r '.phase // empty')
  [ "$ph" = Stopped ] || fail "the gateway shows '$ph' during a resume it did not ask for"
  sleep 2
done
kill "$RESUME" 2>/dev/null && fail "the resume did not end in 90 reads of the phase"
wait "$RESUME" && fail "a resume that the gateway did not ask for started the sandbox"
grep -q 'wakeup probe' "$TMP/resume.out" || fail "the resume failed for another reason: $(cat "$TMP/resume.out")"
wait_actor alice ACTOR_STATE_CRASHED 30 || fail "the actor is not crashed after the resume"
# The gateway gets the crash from the driver, and its phase stays Stopped.
for ((i = 0; i < 15; i++)); do
  getj alice | jq -e '.phase == "Stopped" and any(.conditions[]?; .reason == "ContainerExited")' >/dev/null && break
  sleep 2
done
phase alice
[ "$i" -lt 15 ] || fail "the gateway does not show Stopped with the crash of the actor"
os sandbox start alice || fail "start after the resume behind the gateway's back"
wait_phase alice Ready 120 || fail "start phase"
chat alice "Say hi again." || fail chat; expect_turns alice 1 || fail status

step "a gateway pod restart behind a stop"
os sandbox stop alice || fail stop; wait_phase alice Stopped 60 || fail "stop phase"
kubectl -n "$ATESPACE" rollout restart deploy/openshell-gateway >/dev/null || fail "rollout restart"
kubectl -n "$ATESPACE" rollout status deploy/openshell-gateway --timeout=300s >/dev/null || fail "rollout status"
port_forward
wait_phase alice Stopped 60 || fail "the restarted gateway does not show Stopped"
os sandbox start alice || fail "start after the restart"; wait_phase alice Ready 180 || fail "start phase"
chat alice "One more line, please." || fail chat; expect_turns alice 1 || fail status

step "a Substrate-side suspend: the gateway shows Stopped, and a start boots the sandbox"
kubectl-ate suspend actor -a "$ATESPACE" --mode sync "${ID[alice]}" >/dev/null 2>&1 || fail "kubectl-ate suspend"
wait_actor alice ACTOR_STATE_SUSPENDED 30 || fail "the actor is not suspended"
wait_phase alice Stopped 30 || fail "the gateway does not show Stopped for a sandbox that Substrate suspended"
phase alice
os sandbox start alice || fail "start after the Substrate-side suspend"; wait_phase alice Ready 120 || fail "start phase"
expect_turns alice 0 || fail "the start did not boot a new workload"

step "bob was never involved: Ready again once his supervisor reconnected to the restarted gateway"
wait_phase bob Ready 120 || fail "bob did not return to Ready after the gateway restart"
expect_turns bob 0 || fail "bob's status"

step "alice's worker dies: Error for her, nothing for bob, then stop and start"
pod=$(worker_pod alice); [ -n "$pod" ] || fail "alice has no worker pod"
kubectl delete pod -n "$ATESPACE" "$pod" --grace-period=0 --force >/dev/null 2>&1 || fail "delete the worker pod"
wait_actor alice ACTOR_STATE_CRASHED 90 || fail "the actor did not crash"
wait_phase alice Error 60 || fail "the gateway did not show Error"
expect_turns bob 0 || fail "bob after alice's crash"
os sandbox stop alice || fail "stop from Error"; wait_phase alice Stopped 60 || fail "stop phase after the crash"
# The replacement worker registers within seconds, and the driver waits for it.
os sandbox start alice || fail "start after the crash"
wait_phase alice Ready 180 || fail "start phase after the crash"
chat alice "Back from the dead?" || fail chat; expect_turns alice 1 || fail status
kubectl-ate get workers 2>/dev/null

step "delete"
os sandbox delete alice || fail "delete alice"; os sandbox delete bob || fail "delete bob"
for ((i = 0; i < 60; i++)); do  # the gateway deletes the actor after its answer
  left=$(kubectl-ate get actors -a "$ATESPACE") || fail "kubectl-ate get actors"
  grep -q -e "${ID[alice]}" -e "${ID[bob]}" <<<"$left" || break
  sleep 1
done
os sandbox list; echo "$left"
[ "$i" -lt 60 ] || fail "an actor stays after the delete"
actor_messages
rc=0
