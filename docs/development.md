# Development

This page has the build, the tests of CI and a move of a pin. The
[README](../README.md#pins) has the table of the pins.

## Build and test

The repository has four Cargo workspaces. CI (`.github/workflows/ci.yml`)
runs these commands on each push to `main` and on each pull request. It
runs no cluster:

```sh
# build.rs reads api/ateapi/v1/ateapi.proto with `git show` from this clone, at the commit in substrate.rev.
# The build fails without the clone. kind-up.sh leaves one in $WORK/substrate.
git clone -q --filter=blob:none --no-checkout https://github.com/agent-substrate/substrate.git "$HOME/substrate"
export SUBSTRATE_DIR=$HOME/substrate
# The root workspace, with wire/: the driver. One test builds the agent and runs it against src/endpoint.rs.
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --lib
# agent/ has no dependency on OpenShell or on Substrate. Its tests start the binary against a driver that the test plays.
cargo fmt --manifest-path agent/Cargo.toml --all -- --check
cargo clippy --manifest-path agent/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path agent/Cargo.toml
# gateway/ links the driver into OpenShell's gateway. gateway-up.sh builds the binary, with cmake and --features vendored-z3.
cargo fmt --manifest-path gateway/Cargo.toml --all -- --check
cargo clippy --manifest-path gateway/Cargo.toml --all-targets -- -D warnings
# front/ has none either. The feature test-control adds one control for a cluster test.
cargo fmt --manifest-path front/Cargo.toml --all -- --check
cargo clippy --manifest-path front/Cargo.toml --all-targets -- -D warnings
cargo clippy --manifest-path front/Cargo.toml --all-targets --features test-control -- -D warnings
cargo test --manifest-path front/Cargo.toml
cargo test --manifest-path front/Cargo.toml --features test-control
shellcheck -x harness/scripts/*.sh harness/conformance/*.sh examples/helpdesk/*.sh
python3 -m py_compile examples/helpdesk/*.py harness/scripts/*.py
```

Run these commands as a user other than root: two tests refuse root.
`prep-host.sh` installs Rust for root only, with `rustfmt` and `clippy` and
with no `shellcheck`. So another user needs its own Rust (`rustup`). A test
compares each file of `src/golden` with what the code makes.
`UPDATE_GOLDEN=1 cargo test --workspace --lib` writes the files again: read
their diff before a commit.

## A move of a pin

To move the Substrate pin, write the commit to `substrate.rev`, to the table
of the pins in the README, and to each link that names it in
`docs/walkthrough.md` and in `docs/architecture.md`. A move of the OpenShell
pin changes each `rev` and three of the four lock files: `front/Cargo.lock`
has the versions of `gateway/Cargo.lock` for each crate that is in both.
[handoff.md](handoff.md#open-work-in-order) has the steps. These places
follow OpenShell's types by hand:

| Place | What it follows |
|---|---|
| `src/plan.rs` | It builds OpenShell's `BoundaryConfig` and `SandboxRuntimeDescriptor`, and reads `SandboxLaunchAuthentication` |
| `src/golden/launch.txt` | The manifest of the agent and the registration for the pool, as text |
| `front/src/preface.rs` | OpenShell's routing preface, byte for byte |
| `harness/conformance/Dockerfile` | The content of OpenShell's test image, with its Python version |
