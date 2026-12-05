# shellcheck shell=bash
# Sourced with REPO set. CRANE asks a registry for the digest of a tag, which
# is what a template must name: Docker's RepoDigests report the upstream index
# digest for a mirrored tag.
CRANE=${REPO:?}/out/bin/crane
[ -x "$CRANE" ] || GOBIN=$REPO/out/bin go install github.com/google/go-containerregistry/cmd/crane@v0.22.1
