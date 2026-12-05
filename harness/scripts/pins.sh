# shellcheck shell=bash
# Sourced with REPO set. The upstream commits this repo builds against, each
# from its one source:
#   SUBSTRATE_REV  substrate.rev
#   OPENSHELL_REV  the rev of the OpenShell crates in Cargo.toml
SUBSTRATE_REV=$(cat "${REPO:?}/substrate.rev")
OPENSHELL_REV=$(grep -oE 'ai-openshell/openshell", rev = "[0-9a-f]{40}"' "$REPO/Cargo.toml" | grep -oE '[0-9a-f]{40}' | sort -u || true)
[[ $SUBSTRATE_REV =~ ^[0-9a-f]{40}$ ]] || { echo "FAILED: substrate.rev does not hold one commit" >&2; exit 1; }
[[ $OPENSHELL_REV =~ ^[0-9a-f]{40}$ ]] || { echo "FAILED: Cargo.toml does not pin the OpenShell crates to one commit" >&2; exit 1; }
export SUBSTRATE_REV OPENSHELL_REV
