#!/usr/bin/env bash
# The functions of the scripts that drive sandboxes through the harness
# gateway: gateway-test.sh and pool-test.sh. Sourced, not run. The caller sets
# ATESPACE, GW_PORT and TMP, and starts with PF=''.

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
