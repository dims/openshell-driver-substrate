#!/usr/bin/env bash
# Two sandboxes through the gateway, start to finish. alice: create to
# Ready, the TLS of the endpoint of the agents, the two rules of her actor's
# egress, exec and logs, a file in and out, the template of her actor, the
# privileges of her workload and what it sees of the files of a boot, the
# agent's egress allow-list, a chat, a suspend that the gateway refuses,
# stop and start (the files of the sandbox stay, the workload is a new one),
# a Substrate-side resume behind a stop (it fails, and the gateway stays
# Stopped), a gateway pod restart behind a stop, a Substrate-side suspend (a
# stop for the gateway), her worker's death (Error, then stop and start),
# delete. bob: created after her from the same template and untouched until
# the end. The agent is reached with `openshell sandbox exec`. Needs
# gateway-up.sh, examples/helpdesk/build.sh and two free workers. With
# WITH_MODEL=1 the chats go to the model endpoint
# (examples/helpdesk/model-up.sh): the egress check expects an HTTP 200 from
# it too, the agent names the endpoint and the model in its status, and a
# line GATEWAY_TEST_MODEL has both; without it the agent answers on its own
# and the egress check is the refusal only. Each boot of a sandbox has a
# route of its own in the driver's record, and the driver calls it live. At
# each start the driver calls the route of the boot before it gone. One boot
# of alice stops before the restart of the gateway: the driver calls its
# route gone before that restart and after it. After the delete the driver
# has no record of the two and calls each route of the run gone. The last
# line printed is GATEWAY_TEST_EXIT=<rc>.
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
MODEL_BASE=http://$MODEL_HOST:$MODEL_PORT/v1
export PATH=$WORK/bin:$PATH
TMP=$(mktemp -d)
rc=1 PF='' DRIVER_PF=''
declare -A ID=()
ROUTES=()            # the route of each boot of the run
declare -A ROUTE=()  # by name: the route of the boot that runs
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
  [ -z "$WITH_MODEL" ] || env=(--env "OPENAI_BASE_URL=$MODEL_BASE" --env "HELPDESK_MODEL=$MODEL_NAME")
  os sandbox create --name "$1" --from "$SANDBOX_IMAGE" --policy "$TMP/policy.yaml" --detach "${env[@]}" \
    -- python3 /opt/helpdesk/agent.py || return 1
  ID[$1]=$(sandbox_id "$1") || { echo "no sandbox id for $1" >&2; return 1; }
}
agent() {  # name status|chat|egress [args]: the agent over loopback, from inside the sandbox
  os sandbox exec "$1" -- python3 /opt/helpdesk/agent.py "${@:2}"
}
expect_turns() {  # name n: the agent's history has n turns; with a model, the agent names it and its endpoint
  local out got
  out=$(agent "$1" status) || { echo "$out"; return 1; }
  got=$(jq -c '.turns' <<<"$out") || { echo "$out"; return 1; }
  jq -se --argjson n "$2" 'length == 1 and .[0].turns == $n' <<<"$out" >/dev/null ||
    { echo "$1 reports turns=$got, expected $2" >&2; return 1; }
  [ -z "$WITH_MODEL" ] || jq -e --arg base "$MODEL_BASE" --arg model "$MODEL_NAME" '.inference_base == $base and .model == $model' <<<"$out" >/dev/null ||
    { echo "$1 does not report the model $MODEL_NAME at $MODEL_BASE: $out" >&2; return 1; }
  echo "$1 turns=$got"
}
chat() {  # name message: one reply that is not blank, not the agent's error JSON
  local out
  out=$(agent "$1" chat "$2") || { cut -c1-200 <<<"$out"; return 1; }
  jq -se 'length == 1 and (.[0].reply | type == "string" and test("\\S"))' <<<"$out" >/dev/null || { cut -c1-200 <<<"$out"; return 1; }
  cut -c1-120 <<<"$out"
}
egress() {  # name url true|false: the agent gets an HTTP 200 from the url, or the sandbox refuses the connection with EACCES
  local out
  out=$(agent "$1" egress "$2") || { echo "$out"; return 1; }
  cut -c1-200 <<<"$out"
  jq -se --arg url "$2" --argjson want "$3" 'length == 1 and (.[0] | .url == $url and .reached == $want and
    (if $want then .http_status == 200 else .error // "" | contains("[Errno 13]") end))' <<<"$out" >/dev/null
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

[ -d "$TMP" ] || fail "mktemp made no directory"
for t in kubectl kubectl-ate openshell jq openssl curl ssh cmp; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$REPO/out/helpdesk.env" ] || fail "no out/helpdesk.env: run examples/helpdesk/build.sh"
# shellcheck source=/dev/null  # SANDBOX_IMAGE
. "$REPO/out/helpdesk.env"
"$REPO/harness/scripts/render.sh" "$REPO/examples/helpdesk/data.yaml.tmpl" > "$TMP/policy.yaml"

step "port-forward"; port_forward
step "cleanup"
# An alice or a bob of an earlier run, as the gateway lists it. A delete
# returns before the sandbox ends: the gateway lists it until then, and its
# actor keeps its worker. A sandbox that left the list before this look has
# no id here, so an actor of it can stay.
before=$(sandboxes) || fail "no list of the sandboxes of the gateway"
ids=$(jq -c '[.[] | select(.name == "alice" or .name == "bob") | .id]' <<<"$before")
for s in alice bob; do
  jq -e --arg s "$s" 'any(.[]; .name == $s)' <<<"$before" >/dev/null || continue
  os sandbox delete "$s" || echo "the delete of $s failed: the wait decides"
done
for ((i = 0; i < 60; i++)); do
  now=$(sandboxes) || fail "no list of the sandboxes of the gateway"
  actors=$(actor_names) || fail "no list of the actors"
  jq -n -e --argjson ids "$ids" --argjson now "$now" --argjson actors "$actors" \
    '(any($now[]; .name == "alice" or .name == "bob") | not) and $ids - $actors == $ids' >/dev/null && break
  sleep 1
done
[ "$i" -lt 60 ] || fail "an alice or a bob of an earlier run stays after $i looks"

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
# The policy of the actor has the rule for that endpoint, with the token of
# the actor as its one effect, the rule for the front, and no other.
policy=$(kubectl-ate get egress-policy "${ID[alice]}" -a "$ATESPACE" -o json 2>/dev/null) || fail "no read of the egress policy of alice"
jq -se --arg launch "$LAUNCH_HOST" 'length == 1 and (.[0].rules | type) == "array" and (.[0].rules | sort) == ([
    {https: {hostnames: [$launch], ports: {numbers: [17790]}, effects: {replaceHeaders: [
      {header: "Authorization", prefix: "Bearer ", actorJwt: {audiences: ["openshell-driver-substrate"], expirationSeconds: "600"}}]}}},
    {tlsPassthrough: {hostnames: ["openshell-front.openshell-supervisor.svc.cluster.local"], ports: {numbers: [8443]}}}
  ] | sort)' <<<"$policy" >/dev/null 2>&1 || {
  # A header of another policy can hold a value: only its name is printed.
  jq -c '[.rules[]? | to_entries[] | {kind: .key, hostnames: .value.hostnames, ports: .value.ports, headers: [.value.effects.replaceHeaders[]?.header]}]' <<<"$policy" 2>/dev/null
  fail "the egress policy of alice is not the https rule for the endpoint, with the token of the actor, and the passthrough rule for the front"
}
# To the driver's port, not through the egress.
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
echo "the two egress rules, a certificate of the launch CA for $LAUNCH_HOST, no answer with no TLS (curl exit $curl_rc)"

step "each port of the driver has its own router"
# The agents' port serves the agents only, and the other port serves the
# front only: a client with no certificate of the front gets no HTTP answer
# there.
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

step "each boot has a route of its own, and the driver calls it live"
# The driver calls a route gone also when it never had it: a look for gone
# counts for a route that was live at a look before.
new_boot() {  # name: the boot that runs has a live route that no boot of the run before it had; the route of the boot before it is gone
  local before=${ROUTE[$1]:-}
  live_route "${ID[$1]}" || return 1
  [[ " ${ROUTES[*]} " != *" $route "* ]] || { echo "$1 has the route $route of an earlier boot" >&2; return 1; }
  ROUTES+=("$route"); ROUTE[$1]=$route
  echo "$1 has the route $route: $(jq -c --arg r "$route" '.[$r]' <<<"$terms") from the driver's boot $boot"
  [ -n "$before" ] || return 0
  gone "$before" || return 1
  echo "the driver calls the route $before of the boot before it gone"
}
gone() {  # route...: the driver calls each route gone
  driver_terms "$@" || return 1
  jq -e 'all(.[]; .state == "gone")' <<<"$terms" >/dev/null || { echo "the driver does not call each of these routes gone: $terms" >&2; return 1; }
}
new_boot alice || fail "the first boot of alice"
new_boot bob || fail "the first boot of bob"

step "exec and logs"
os sandbox exec alice -- cat /etc/resolv.conf || fail exec
out=$(os sandbox exec alice -- sh -c 'echo exec-mark; exit 7'); st=$?
[ "$st" -eq 7 ] || fail "an exec of 'exit 7' ended with $st: $out"
grep -q -x exec-mark <<<"$out" || fail "an exec of 'echo exec-mark' printed: $out"
# The supervisor's proxy terminates TLS only when the workload has its CA.
# shellcheck disable=SC2016  # the sandbox's shell expands it
os sandbox exec alice -- sh -c 'test -s "$SSL_CERT_FILE" && echo "CA bundle: $SSL_CERT_FILE"' || fail "the workload has no CA bundle of the supervisor's proxy"
out=$(os logs alice -n 3) || fail logs
[ -n "$out" ] || fail "the gateway has no log line of alice"
cut -c1-160 <<<"$out"

step "a file goes in and comes out"
# Upload and download go through an ssh proxy. The two calls verify the
# gateway's certificate with the harness CA.
WORK=$WORK GATEWAY_LOCAL_PORT=$GW_PORT GATEWAY_NAME=gateway-test \
  "$REPO/harness/scripts/client-config.sh" "$TMP/config" >/dev/null || fail "the configuration home for upload and download"
file_call() {
  env -u OPENSHELL_GATEWAY -u OPENSHELL_GATEWAY_ENDPOINT -u OPENSHELL_GATEWAY_INSECURE XDG_CONFIG_HOME="$TMP/config" \
    openshell --gateway-endpoint "https://127.0.0.1:$GW_PORT" sandbox "$@"
}
printf 'a file\000of gateway-test.sh\n\n' > "$TMP/in" || fail "write the file for the upload"
file_call upload --no-git-ignore alice "$TMP/in" /sandbox/in || fail "upload"
# The workload has the bytes of the upload, and writes what it read to a second file.
os sandbox exec alice -- python3 -c 'import sys; got = open("/sandbox/in", "rb").read(); got == b"a file\x00of gateway-test.sh\n\n" or sys.exit(f"/sandbox/in has {len(got)} bytes, and they are not the 27 of the upload"); open("/sandbox/out", "wb").write(got)' ||
  fail "the workload does not have the bytes of the upload"
file_call download alice /sandbox/out "$TMP/out" || fail "download"
cmp "$TMP/in" "$TMP/out" || fail "the file that came out is not the file that went in"
echo "a file of $(($(wc -c < "$TMP/out"))) bytes, with a NUL in it and two newlines at its end, went in and came out"

step "the actor has one container and one key, and the workload has no privilege"
template=$(actor alice | jq -r '.actorTemplate.name // empty')
[ -n "$template" ] || fail "the actor of alice names no template"
# The command has the driver's key and the environment has the agent's key:
# jq gives the names and three values of the command, and its errors are dropped.
look=$(kubectl-ate get actor-template "$template" -a "$ATESPACE" -o json 2>/dev/null | jq -c '
  def after($flag): index($flag) as $i | if $i == null then null else .[$i + 1] end;
  {containers: [.containers[].name], env: [.containers[].env[]?.name]} +
    (.containers[0].command | {uid: after("--uid"), gid: after("--gid"), nameserver: after("--nameserver")})' 2>/dev/null) ||
  fail "no read of the template $template"
echo "$look"
jq -e '.containers == ["sandbox"] and .env == ["OPENSHELL_SUBSTRATE_AGENT_KEY"]' <<<"$look" >/dev/null ||
  fail "the template is not the one container sandbox with the one environment name"
uid=$(jq -r .uid <<<"$look") gid=$(jq -r .gid <<<"$look") nameserver=$(jq -r .nameserver <<<"$look")
[[ $uid =~ ^[1-9][0-9]*$ && $gid =~ ^[1-9][0-9]*$ ]] || fail "the template gives the workload the user $uid and the group $gid"
out=$(os sandbox exec alice -- cat /proc/self/status | tr '\t' ' ') || fail "read /proc/self/status in the sandbox"
grep -E '^(Uid|Gid|NoNewPrivs|Cap(Inh|Prm|Eff|Bnd|Amb)):' <<<"$out"
for line in "Uid: $uid $uid $uid $uid" "Gid: $gid $gid $gid $gid" "NoNewPrivs: 1" Cap{Inh,Prm,Eff,Bnd,Amb}": 0000000000000000"; do
  grep -q -x -F "$line" <<<"$out" || fail "the workload does not have '$line'"
done
out=$(os sandbox exec alice -- cat /etc/resolv.conf) || fail "read /etc/resolv.conf in the sandbox"
[ "$out" = "nameserver $nameserver" ] || fail "the resolver file of the workload is not the one line 'nameserver $nameserver': $out"
# Process 1 is the agent, with its key in its environment. The workload
# cannot read that environment, and an exec does not get the key. The echo of
# the status shows that cat ran.
# shellcheck disable=SC2016  # the sandbox's shell expands it
out=$(os sandbox exec alice -- sh -c 'cat /proc/1/environ > /dev/null; echo "cat exit $?"; if [ "${OPENSHELL_SUBSTRATE_AGENT_KEY+set}" ]; then echo "agent key in this environment: yes"; else echo "agent key in this environment: no"; fi') || fail "exec"
echo "$out"
grep -q -x 'cat exit 1' <<<"$out" || fail "the workload read the environment of process 1, or cat did not run"
grep -q -F '/proc/1/environ: Permission denied' <<<"$out" || fail "the read of the environment of process 1 failed for another cause"
grep -q -x 'agent key in this environment: no' <<<"$out" || fail "an exec has the agent's key in its environment"

step "no bootstrap file is in reach of the workload"
# The look runs as the workload, from the stdin of python3: it leaves no file
# in the sandbox. An empty stdin passes with no line, so its last line counts.
out=$(os sandbox exec alice -- python3 - < "$REPO/harness/scripts/workload-look.py"); st=$?
echo "$out"
[ "$st" -eq 0 ] || fail "the look of the workload at the files of a boot ended with $st"
[ "$(tail -n 1 <<<"$out")" = LOOK_OK ] || fail "the look of the workload did not run to its end"

step "the agent is fresh, and its egress is an allow-list"
expect_turns alice 0 || fail status
egress alice https://example.com/ false || fail "the sandbox did not refuse the connection to example.com"
[ -z "$WITH_MODEL" ] || egress alice "http://$MODEL_HOST:$MODEL_PORT/api/tags" true || fail "no HTTP 200 from the model host in the sandbox"
chat alice "User foo reports their database is timing out. Answer in one line." || fail chat
expect_turns alice 1 || fail status
[ -z "$WITH_MODEL" ] || echo "GATEWAY_TEST_MODEL $MODEL_NAME $MODEL_BASE"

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
new_boot alice || fail "the boot of alice after the start"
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
  getj alice | jq -e '.phase == "Stopped" and any(.conditions[]?; .reason == "ActorCrashed")' >/dev/null && break
  sleep 2
done
phase alice
[ "$i" -lt 15 ] || fail "the gateway does not show Stopped with the crash of the actor"
os sandbox start alice || fail "start after the resume behind the gateway's back"
wait_phase alice Ready 120 || fail "start phase"
chat alice "Say hi again." || fail chat; expect_turns alice 1 || fail status

step "a gateway pod restart behind a stop"
new_boot alice || fail "the boot of alice after the resume that failed"
os sandbox stop alice || fail stop; wait_phase alice Stopped 60 || fail "stop phase"
gone "${ROUTE[alice]}" || fail "the route of alice after her stop"
old_boot=$boot
kubectl -n "$ATESPACE" rollout restart deploy/openshell-gateway >/dev/null || fail "rollout restart"
kubectl -n "$ATESPACE" rollout status deploy/openshell-gateway --timeout=300s >/dev/null || fail "rollout status"
port_forward
wait_phase alice Stopped 60 || fail "the restarted gateway does not show Stopped"
gone "${ROUTE[alice]}" || fail "the route of alice after her stop and the restart of the gateway"
# Each process of the driver has a boot of its own: the second answer is of the new one.
[ "$boot" != "$old_boot" ] || fail "the driver has the boot $boot before the restart of the gateway and after it"
restart_boot=$boot
echo "the driver calls the route ${ROUTE[alice]} of the stopped alice gone: its boot $old_boot before the restart of the gateway, its boot $boot after it"
os sandbox start alice || fail "start after the restart"; wait_phase alice Ready 180 || fail "start phase"
new_boot alice || fail "the boot of alice after the restart of the gateway"
chat alice "One more line, please." || fail chat; expect_turns alice 1 || fail status

step "a Substrate-side suspend: the gateway shows Stopped, and a start boots the sandbox"
kubectl-ate suspend actor -a "$ATESPACE" --mode sync "${ID[alice]}" >/dev/null 2>&1 || fail "kubectl-ate suspend"
wait_actor alice ACTOR_STATE_SUSPENDED 30 || fail "the actor is not suspended"
wait_phase alice Stopped 30 || fail "the gateway does not show Stopped for a sandbox that Substrate suspended"
phase alice
os sandbox start alice || fail "start after the Substrate-side suspend"; wait_phase alice Ready 120 || fail "start phase"
new_boot alice || fail "the boot of alice after the Substrate-side suspend"
expect_turns alice 0 || fail "the start did not boot a new workload"

step "bob was never involved: he is Ready after the restart of the gateway"
wait_phase bob Ready 120 || fail "bob did not return to Ready after the gateway restart"
expect_turns bob 0 || fail "bob's status"
# He did not boot again: his route is the one of his create.
live_route "${ID[bob]}" || fail "the route of bob after the restart of the gateway"
[ "$route" = "${ROUTE[bob]}" ] || fail "bob has the route $route, and his first boot had ${ROUTE[bob]}"
# The answer is of the process that the restart made, not of the one before it.
[ "$boot" = "$restart_boot" ] || fail "the driver has the boot $boot at the look at bob, and it had $restart_boot after the restart of the gateway"
echo "bob has the route of his create: $(jq -c --arg r "$route" '.[$r]' <<<"$terms") from the driver's boot $boot"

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
new_boot alice || fail "the boot of alice after the crash"
chat alice "Back from the dead?" || fail chat; expect_turns alice 1 || fail status
kubectl-ate get workers 2>/dev/null

step "delete: nothing of alice and of bob is left"
os sandbox delete alice || fail "delete alice"; os sandbox delete bob || fail "delete bob"
# A delete returns before the sandbox ends. The driver deletes the actor and
# then removes its record, and the gateway lists the sandbox until then.
ids=$(jq -c -n '$ARGS.positional' --args "${ID[alice]}" "${ID[bob]}")
for ((i = 0; i < 60; i++)); do
  now=$(sandboxes) || fail "no list of the sandboxes of the gateway"
  actors=$(actor_names) || fail "no list of the actors"
  kept=$(records) || fail "no list of the records of the driver"
  left=$(jq -c -n --argjson ids "$ids" --argjson now "$now" --argjson actors "$actors" --argjson records "$kept" \
    '{sandboxes: [$now[] | select(.id | IN($ids[])) | .name], actors: ($ids - ($ids - $actors)), records: ($ids - ($ids - $records))}')
  [ "$left" = '{"sandboxes":[],"actors":[],"records":[]}' ] && break
  sleep 1
done
os sandbox list
[ "$i" -lt 60 ] || fail "after the delete of alice and of bob these stay: $left"
gone "${ROUTES[@]}" || fail "the driver does not call each route of the run gone after the delete"
echo "no sandbox, no actor and no record of the two at look $((i + 1)); the driver calls the ${#ROUTES[@]} routes of the run gone"
actor_messages
rc=0
