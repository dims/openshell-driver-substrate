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

# version-text commit clone: the CLI with this version text is a build of the
# commit. Such a build reports <next version>-dev.<n>+g<commit>, or the version
# of a release tag or a pre-release tag (v0.1.13-pre.2) of the OpenShell clone
# that is on the commit.
built_at() {
  [[ $1 == *"+g${2:0:7}"* ]] && return
  local tag
  for tag in $(git -C "$3" tag --points-at "$2" 2>/dev/null || true); do
    [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-pre\.[0-9]+)?$ && $1 == *" ${tag#v}" ]] && return
  done
  return 1
}
