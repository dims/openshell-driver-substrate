#!/usr/bin/env bash
# The functions of the scripts that drive sandboxes through the harness
# gateway: gateway-test.sh and pool-test.sh. Sourced, not run. The caller sets
# WORK, ATESPACE, GW_PORT and TMP, and starts with PF=''. A caller of
# driver_post, or of a function that calls it, starts with DRIVER_PF='' too
# and kills that process when it ends.

step() { printf '\n#### %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 1; }  # never inside $(...): the exit would end only the subshell
os() {  # the CLI against the port-forward; the harness CA is self-signed, so every call warns
  local out st=0
  out=$(openshell --gateway-endpoint "https://127.0.0.1:$GW_PORT" --gateway-insecure "$@" 2>&1) || st=$?
  [ -z "$out" ] || grep -v 'TLS certificate verification' <<<"$out" || true
  return $st
}
flat() { tr -d '\n│' | tr -s ' '; }  # one line of stdin: the CLI wraps a long error and marks the wrap with a bar
getj() {  # name: the sandbox as JSON; the warning lands on stdout too
  openshell --gateway-endpoint "https://127.0.0.1:$GW_PORT" --gateway-insecure sandbox get "$1" -o json 2>/dev/null |
    grep -v 'TLS certificate verification'
}
sandbox_id() {  # name [phase]: the id of the sandbox; fails unless the Get passes with one document of that name, in that phase when given
  getj "$1" | jq -ser --arg n "$1" --arg ph "${2:-}" 'select(length == 1) | .[0] |
    select(.name == $n and ($ph == "" or .phase == $ph)) | .id | strings | select(length > 0)' 2>/dev/null
}
phase() { getj "$1" | jq -c '{phase, conditions: [.conditions[]? | "\(.type)=\(.status) \(.reason)"]}'; }
wait_phase() {  # name phase seconds
  local ph='' i
  for ((i = 0; i < $3; i += 2)); do
    ph=$(getj "$1" | jq -r '.phase // empty')
    [ "$ph" = "$2" ] && { echo "$(date -u +%H:%M:%SZ) $1 phase=$ph"; return 0; }
    sleep 2
  done
  echo "$(date -u +%H:%M:%SZ) $1 phase=$ph, wanted $2" >&2; return 1
}
port_forward() {  # open, or reopen after a pod restart
  [ -z "$PF" ] || { kill "$PF" 2>/dev/null; wait "$PF" 2>/dev/null; }
  kubectl -n "$ATESPACE" port-forward svc/openshell-gateway "$GW_PORT:17670" > "$TMP/gateway-pf.log" 2>&1 & PF=$!
  local i
  for ((i = 0; i < 30; i++)); do (exec 3<>"/dev/tcp/127.0.0.1/$GW_PORT") 2>/dev/null && return 0; sleep 1; done
  fail "no port-forward to the gateway"
}
sandboxes() {  # the sandboxes of the gateway as [{name, id}]; fails unless the answer is one whole page
  local out
  out=$(os sandbox list -o json) || { echo "$out" >&2; return 1; }
  jq -sce 'if length == 1 and .[0].next_page_token == "" and (.[0].sandboxes | type) == "array" and
      all(.[0].sandboxes[]; (.name | type) == "string" and .name != "" and (.id | type) == "string" and .id != "")
    then .[0].sandboxes | map({name, id}) else error("not one whole page") end' <<<"$out" 2>/dev/null
}
actor_names() {  # the names of the actors of the atespace as a JSON array; fails unless the answer is one list
  kubectl-ate get actors -a "$ATESPACE" -o json 2>/dev/null |
    jq -sce 'if length == 1 and (.[0] == {} or ((.[0] | type) == "object" and (.[0].actors | type) == "array" and
        all(.[0].actors[]; (.metadata.name | type) == "string" and .metadata.name != "")))
      then [.[0].actors[]?.metadata.name] else error("not one list of actors") end' 2>/dev/null
}
wait_no_actor() {  # seconds: the gateway deletes an actor after its answer
  local i names=''
  for ((i = 0; i < $1; i++)); do
    names=$(actor_names) || { echo "no list of the actors" >&2; return 1; }
    [ "$names" = '[]' ] && return 0
    sleep 1
  done
  echo "the actors of the atespace: $names" >&2; return 1
}
in_gateway() {  # command...: runs it in the gateway Pod, where the driver keeps a record of each sandbox
  local st
  kubectl -n "$ATESPACE" exec deploy/openshell-gateway -c gateway -- "$@" 2> "$TMP/exec.err"; st=$?
  [ "$st" -eq 0 ] || echo "'$1' in the gateway Pod ended with $st: $(head -n 1 "$TMP/exec.err" | cut -c1-200)" >&2
  return "$st"
}
record() { in_gateway cat "/var/lib/openshell-driver/sandboxes/$1.json"; }  # sandbox id: the driver's record of it
records() {  # the sandbox ids of the driver's records as a JSON array; fails unless the answer lists a directory
  local names
  # With -a a directory with no record lists . and ..: an answer with no line is no listing.
  names=$(in_gateway ls -1a /var/lib/openshell-driver/sandboxes/) || return 1
  jq -R -s -c -e 'split("\n") | select(index(".") != null and index("..") != null) |
      map(select(endswith(".json")) | rtrimstr(".json"))' <<<"$names" ||
    { echo "the listing of the driver's records does not have the . and the .. of a directory" >&2; return 1; }
}
wait_no_record() {  # seconds: the driver removes the record of a sandbox at the end of its delete
  local i kept=''
  for ((i = 0; i < $1; i++)); do
    kept=$(records) || return 1
    [ "$kept" = '[]' ] && return 0
    sleep 1
  done
  echo "the records of the driver: $kept" >&2; return 1
}
# The name in the driver's certificate, and the client certificate that its
# port for the front asks for.
LAUNCH_HOST=openshell-driver.${ATESPACE}.svc.cluster.local
front_cert=(--cert "$WORK/gateway/pki/front-client.crt" --key "$WORK/gateway/pki/front-client.key")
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
driver_post() {  # port path body [curl argument]...: one request over TLS; sets $answer, and the body goes to $TMP/answer
  local port=$1 path=$2 body=$3 code
  shift 3
  driver_forward "$port"
  code=$(curl -q -sS --noproxy '*' -o "$TMP/answer" -m 10 -w '%{http_code}' --resolve "$LAUNCH_HOST:$driver_port:127.0.0.1" \
    --cacert "$WORK/egress-roots/ca.crt" --tlsv1.3 -H 'content-type: application/json' -d "$body" "$@" \
    "https://$LAUNCH_HOST:$driver_port$path" 2> "$TMP/curl.err")
  answer="HTTP $code, curl exit $?"
  driver_unforward
}
# What the front asks the driver about routes.
driver_terms() {  # route...: sets $terms, the driver's term of each route: {route: {state, epoch, owner}}, $boot, its process, and $revision
  local doc
  driver_post 8444 /v1/terms "$(jq -c -n '{routes: $ARGS.positional}' --args "$@")" "${front_cert[@]}"
  [ "$answer" = "HTTP 200, curl exit 0" ] || { echo "no terms of the driver: $answer $(head -n 1 "$TMP/curl.err" | cut -c1-200)" >&2; return 1; }
  doc=$(jq -s -c 'if length == 1 and (.[0] | (.boot | type) == "string" and (.boot | test("\\A[0-9a-f]{16}\\z")) and
        (.revision | type) == "number" and .revision > 0 and .revision == (.revision | floor) and
        (.routes | type) == "object" and (.routes | keys) == ($ARGS.positional | unique))
    then .[0] else error("not the terms of the routes") end' --args "$@" < "$TMP/answer" 2>/dev/null) ||
    { echo "the answer of the driver is not its boot, a revision and the term of each route asked" >&2; return 1; }
  # A process of the driver counts its answers: a later answer of the same boot
  # has a greater revision. That does not show that its view of the pool is new.
  jq -e --arg boot "${boot:-}" --argjson revision "${revision:-0}" '.boot != $boot or .revision > $revision' <<<"$doc" >/dev/null ||
    { echo "the driver (boot $boot) gave the revision $(jq '.revision' <<<"$doc") after the revision $revision" >&2; return 1; }
  boot=$(jq -r '.boot' <<<"$doc") revision=$(jq '.revision' <<<"$doc") terms=$(jq -c '.routes' <<<"$doc")
}
live_route() {  # sandbox id: sets $route, the route of its launched boot; the driver calls it live, with an owner and an epoch
  local rec
  rec=$(record "$1") || return 1
  # The file is one record, its launch is of this sandbox, and the route has the form that OpenShell takes.
  route=$(jq -ser --arg id "$1" 'select(length == 1) | .[0].launch | select(.state == "launched" and .sandbox_id == $id) |
      .route | strings | select(test("\\A[a-z0-9-]{16,64}\\z"))' <<<"$rec" 2>/dev/null) ||
    { echo "the driver's record of $1 is not one record of it with a launched route" >&2; return 1; }
  driver_terms "$route" || return 1
  jq -e --arg r "$route" '.[$r] | .state == "live" and (.owner | type) == "string" and (.owner | test("\\S")) and
      (.epoch | type) == "number" and .epoch > 0 and .epoch == (.epoch | floor)' <<<"$terms" >/dev/null ||
    { echo "the driver (boot $boot) does not call the route $route live with an owner and an epoch: $terms" >&2; return 1; }
}
