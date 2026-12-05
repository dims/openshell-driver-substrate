#!/usr/bin/env bash
# OpenShell's conformance program against the harness gateway: builds
# openshell-conformance at the commit the gateway runs, registers the gateway
# in a CLI config directory of its own, opens the port-forward, waits for the
# gateway, then runs the suite. Needs the Ubuntu image of
# harness/conformance/build.sh, built before gateway-up.sh so that it is the
# gateway's default image. The last line
# printed is CONFORMANCE_EXIT=<rc>: 0 every test passed, 1 a test failed,
# 2 tests could not run.
#
#   harness/scripts/conformance.sh [FILTER]...
#
# A filter selects the tests whose name contains it. With no filter, the whole
# suite. The tests of harness/conformance/unsupported.txt are reported as
# skipped; an entry there that names no test stops the run with exit 2.
# The report is $WORK/logs/conformance/<UTC time>/junit.xml, beside run.log
# and list.txt.
# Environment: WORK (default $HOME/openshell-substrate), ATESPACE (default
# ate-openshell-microvm), OPENSHELL_VERSION (a commit; default the one
# Cargo.toml pins), GATEWAY_LOCAL_PORT (default 17670),
# OPENSHELL_TEST_BASE_IMAGE and OPENSHELL_TEST_PYTHON_IMAGE (by digest;
# default the image of out/conformance.env).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
# shellcheck source=harness/scripts/pins.sh
. "$REPO/harness/scripts/pins.sh"
OPENSHELL_VERSION=${OPENSHELL_VERSION:-$OPENSHELL_REV}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
NAME=substrate-kind
PKI=$WORK/gateway/pki
SRC=$WORK/openshell
OUT=$WORK/logs/conformance/$(date -u +%Y%m%dT%H%M%SZ)
export PATH=$WORK/bin:$PATH
rc=2 PF=''

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 2; }
finish() {
  [ -z "$PF" ] || kill "$PF" 2>/dev/null
  echo "CONFORMANCE_EXIT=$rc"
  exit "$rc"
}
trap finish EXIT

OPENSHELL_TEST_UNSUPPORTED=$(grep -v '^#' "$REPO/harness/conformance/unsupported.txt" | paste -sd, -)
export OPENSHELL_TEST_UNSUPPORTED

step "tools"
for t in cargo git kubectl openssl ssh ssh-keygen openshell; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[ -f "$PKI/ca.key" ] || fail "no $PKI/ca.key: run gateway-up.sh"
[ -f "$REPO/out/conformance.env" ] || fail "no out/conformance.env: run harness/conformance/build.sh, then gateway-up.sh"
# shellcheck source=/dev/null  # CONFORMANCE_IMAGE
. "$REPO/out/conformance.env"
TEST_IMAGE=$CONFORMANCE_IMAGE
kubectl -n "$ATESPACE" get configmap openshell-driver-config -o jsonpath='{.data.driver\.toml}' | grep -qxF "default = \"$TEST_IMAGE\"" ||
  fail "the gateway's default image is not $TEST_IMAGE: run gateway-up.sh after harness/conformance/build.sh"
mkdir -p "$OUT"

step "openshell-conformance at $OPENSHELL_VERSION"
[ -d "$SRC/.git" ] || git clone -q https://github.com/ai-openshell/openshell.git "$SRC" || fail "the clone of OpenShell"
git -C "$SRC" cat-file -e "$OPENSHELL_VERSION^{commit}" 2>/dev/null || git -C "$SRC" fetch -q origin
git -C "$SRC" checkout -q --detach "$OPENSHELL_VERSION" || fail "no commit $OPENSHELL_VERSION in $SRC"
CONF=$SRC/tests/suites/conformance/target/debug/openshell-conformance
# A build for a target that the environment names writes to another place.
rm -f "$CONF"
cargo build -q --locked --manifest-path "$SRC/tests/suites/conformance/Cargo.toml" --target-dir "$SRC/tests/suites/conformance/target" \
  --bin openshell-conformance > "$OUT/build.log" 2>&1 || { tail -20 "$OUT/build.log"; fail "the build of openshell-conformance"; }
[ -x "$CONF" ] || fail "the build wrote no $CONF"

step "gateway registration"
# The test kit and the CLI find a gateway by its registered name. For an https
# endpoint they read ca.crt, tls.crt and tls.key from its mtls directory.
export XDG_CONFIG_HOME=$WORK/conformance-config
REG=$XDG_CONFIG_HOME/openshell/gateways/$NAME
mkdir -p "$REG/mtls"
if [ ! -f "$PKI/client.crt" ]; then
  (
    cd "$PKI" && umask 077 &&
      openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=conformance" \
        -keyout client.key -out client.csr 2>/dev/null &&
      printf 'extendedKeyUsage=clientAuth\n' > client.cnf &&
      openssl x509 -req -in client.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 \
        -extfile client.cnf -out client.crt 2>/dev/null
  ) || fail "the client certificate"
fi
install -m 600 "$PKI/client.key" "$REG/mtls/tls.key"
cp "$PKI/client.crt" "$REG/mtls/tls.crt"
cp "$PKI/ca.crt" "$REG/mtls/ca.crt"
printf '{"name":"%s","gateway_endpoint":"https://127.0.0.1:%s","is_remote":false,"gateway_port":%s,"auth_mode":"mtls"}\n' \
  "$NAME" "$GW_PORT" "$GW_PORT" > "$REG/metadata.json"
export OPENSHELL_GATEWAY=$NAME
OPENSHELL_BIN=$(command -v openshell)
export OPENSHELL_BIN
export OPENSHELL_TEST_BASE_IMAGE=${OPENSHELL_TEST_BASE_IMAGE:-$TEST_IMAGE}
export OPENSHELL_TEST_PYTHON_IMAGE=${OPENSHELL_TEST_PYTHON_IMAGE:-$TEST_IMAGE}
echo "test images: base $OPENSHELL_TEST_BASE_IMAGE, python $OPENSHELL_TEST_PYTHON_IMAGE"

step "port-forward"
kubectl -n "$ATESPACE" port-forward svc/openshell-gateway "$GW_PORT:17670" > "$OUT/port-forward.log" 2>&1 &
PF=$!
for ((i = 0; i < 30; i++)); do
  (exec 3<>"/dev/tcp/127.0.0.1/$GW_PORT") 2>/dev/null && break
  sleep 1
done
[ "$i" -lt 30 ] || fail "no port-forward to the gateway"

step "ready"
"$CONF" list > "$OUT/list.txt" || fail "openshell-conformance list"
"$CONF" ready --timeout 120 > "$OUT/ready.log" 2>&1 || { tail -20 "$OUT/ready.log"; fail "the gateway is not ready for the test kit"; }
tail -2 "$OUT/ready.log"

step "run $*"
"$CONF" run "$@" --junit "$OUT/junit.xml" 2>&1 | tee "$OUT/run.log"
rc=${PIPESTATUS[0]}
echo "report: $OUT/junit.xml"
