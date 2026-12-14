# shellcheck shell=bash
# The checks of the scripts that make a CA: kind-up.sh and gateway-up.sh.
# Sourced, not run. The caller defines fail and WORK.

# The CAs get basicConstraints from -addext of req -x509. Before OpenSSL 3.0,
# and in LibreSSL, that adds to the extensions of the configuration file, and
# a CA with two basicConstraints is not valid.
need_openssl3() {
  local version
  version=$(openssl version) || fail "openssl did not print its version"
  [[ $version =~ ^OpenSSL\ ([0-9]+)\. && ${BASH_REMATCH[1]} -ge 3 ]] ||
    fail "openssl must be OpenSSL 3.0 or later, and it is: $version"
}

# file name: the CA of the file ends more than two days from now. A script
# makes a CA one time, for 365 days, and the driver signs nothing with a CA
# that ends within 24 hours. The remedy is a new cluster: gateway-up.sh makes
# its keys with its CAs, and the templates of the cluster hold the driver's key.
ca_lasts() {
  openssl x509 -in "$1" -noout 2>/dev/null || fail "the $2 in $1 is no certificate that openssl reads"
  openssl x509 -in "$1" -noout -checkend 172800 >/dev/null ||
    fail "the $2 in $1 ends within two days: delete the kind cluster, remove $WORK/gateway/pki and $WORK/egress-roots, then run kind-up.sh and gateway-up.sh"
}
