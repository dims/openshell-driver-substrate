#!/usr/bin/env bash
# A configuration home with which the openshell CLI, or a tool that calls it,
# reaches the harness gateway with no --gateway-insecure and no OPENSHELL_*
# variable. The gateway's certificate is from the harness CA of gateway-up.sh,
# which no trust store has. For an https endpoint the CLI reads ca.crt,
# tls.crt and tls.key from the gateway's mtls directory, so this makes a
# client pair from the harness CA; the gateway asks for none. Needs
# gateway-up.sh and a port-forward to the gateway. The last line printed is
# CLIENT_CONFIG_HOME=<directory>, after `gateway info` answered through it.
#
#   kubectl -n ate-openshell-microvm port-forward svc/openshell-gateway 17670:17670 &
#   harness/scripts/client-config.sh [DIRECTORY]
#   XDG_CONFIG_HOME=DIRECTORY openshell --gateway-endpoint https://127.0.0.1:17670 sandbox list
#
# DIRECTORY defaults to $WORK/client-config. Environment: WORK (default
# $HOME/openshell-substrate), GATEWAY_LOCAL_PORT (default 17670), GATEWAY_NAME
# (the gateway's name in the configuration home, default substrate).
set -u -o pipefail
WORK=${WORK:-$HOME/openshell-substrate}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
NAME=${GATEWAY_NAME:-substrate}
CONFIG=${1:-$WORK/client-config}
[[ $CONFIG == /* ]] || CONFIG=$PWD/$CONFIG
PKI=$WORK/gateway/pki
ENDPOINT=https://127.0.0.1:$GW_PORT
REG=$CONFIG/openshell/gateways/$NAME
export PATH=$WORK/bin:$PATH

fail() { echo "FAILED: $*" >&2; exit 1; }
# The CLI with this configuration home only: an OPENSHELL_* variable of the
# calling shell would answer for it.
cli() { env -i PATH="$PATH" HOME="$HOME" XDG_CONFIG_HOME="$CONFIG" openshell "$@" < /dev/null; }

for t in openshell openssl; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$PKI/ca.crt" ] && [ -f "$PKI/ca.key" ] || fail "no harness CA in $PKI: run gateway-up.sh"

(umask 077 && mkdir -p "$REG/mtls") || fail "cannot make $REG/mtls"
# The CLI finds the gateway by the endpoint in this file, as in conformance.sh.
# `openshell gateway add --local` would replace the pair with that of a local
# gateway package when the host has one.
if [ -f "$REG/metadata.json" ]; then
  grep -q "\"$ENDPOINT\"" "$REG/metadata.json" ||
    fail "$REG/metadata.json names another endpoint than $ENDPOINT: give another DIRECTORY or GATEWAY_NAME"
else
  printf '{"name":"%s","gateway_endpoint":"%s","is_remote":false,"gateway_port":%s,"auth_mode":"mtls"}\n' \
    "$NAME" "$ENDPOINT" "$GW_PORT" > "$REG/metadata.json" || fail "cannot write $REG/metadata.json"
fi
cp "$PKI/ca.crt" "$REG/mtls/ca.crt" || fail "the copy of the CA certificate"
# A pair from an earlier harness CA does not verify: make a new one. It is made
# in a temporary directory, so a failure leaves no key without its certificate.
if [ ! -f "$REG/mtls/tls.key" ] || ! openssl verify -CAfile "$PKI/ca.crt" "$REG/mtls/tls.crt" >/dev/null 2>&1; then
  TMP=$(mktemp -d) || fail "mktemp"
  trap 'rm -rf "$TMP"' EXIT
  (
    umask 077 &&
      openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=openshell-client" \
        -keyout "$TMP/tls.key" -out "$TMP/client.csr" &&
      printf 'extendedKeyUsage=clientAuth\n' > "$TMP/client.cnf" &&
      openssl x509 -req -in "$TMP/client.csr" -CA "$PKI/ca.crt" -CAkey "$PKI/ca.key" -CAserial "$PKI/ca.srl" \
        -CAcreateserial -days 365 -extfile "$TMP/client.cnf" -out "$TMP/tls.crt" &&
      mv "$TMP/tls.key" "$TMP/tls.crt" "$REG/mtls/"
  ) 2> "$TMP/err" || { cat "$TMP/err" >&2; fail "the client certificate"; }
fi

# A port-forward that was started just before this needs a moment to listen.
listening=''
for ((i = 0; i < 30; i++)); do
  (exec 3<>"/dev/tcp/127.0.0.1/$GW_PORT") 2>/dev/null && { listening=1; break; }
  sleep 1
done
[ -n "$listening" ] || fail "nothing listens on 127.0.0.1:$GW_PORT: start the port-forward to svc/openshell-gateway"

cli --gateway-endpoint "$ENDPOINT" gateway info >/dev/null || fail "no answer from $ENDPOINT through $CONFIG"
echo "CLIENT_CONFIG_HOME=$CONFIG"
