# openshell-driver-substrate

An [Agent Substrate](https://github.com/agent-substrate/substrate) compute
driver for [NVIDIA OpenShell](https://github.com/ai-openshell/openshell), plus the
harness to reproduce a working run.

OpenShell's per-request sandbox becomes a Substrate actor, so it can be
snapshotted and resumed instead of cold-started. Stock OpenShell (`main` of
2026-12-03, commit `a043bc5bb`) runs on Substrate's **micro-VM** sandbox class
(`main` of the same day, commit `09501b6b5`), with no patch to either project.
A stock `openshell-gateway` drives the driver over its
socket: `openshell sandbox create` reaches `Ready` in a few seconds, and
`exec`, `logs`, `stop`, `start` and `delete` work. The
workload in [`examples/helpdesk`](examples/helpdesk) runs inside a real
OpenShell sandbox, its egress is mediated by the supervisor, and its memory
survives a Substrate suspend and resume. The lifecycle test passes ten times
in a row on arm64 and on amd64.

A start through the gateway restarts the workload; only a Substrate-side
suspend keeps its memory. The gateway refuses `openshell sandbox suspend`,
because the driver has no suspend capability. See [Known gaps](#known-gaps).

---

## How it fits together

[`docs/architecture.md`](docs/architecture.md) has the full picture: every
component, the lifecycle, and sequence diagrams for create, the request
path, suspend and resume, host death, and how a sandbox gets its credentials.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 300, "nodeSpacing": 30, "rankSpacing": 30}}}%%
flowchart TB
  classDef stock fill:#ecfdf5,stroke:#059669,color:#064e3b
  classDef ours fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a,stroke-width:2px
  classDef sub fill:#fff7ed,stroke:#ea580c,color:#7c2d12
  classDef guest fill:#fdf4ff,stroke:#a21caf,color:#701a75

  cli["openshell CLI"]
  kate["kubectl-ate"]
  gw["openshell-gateway<br/>stock, main a043bc5bb"]
  drv["openshell-driver-substrate<br/>this repository"]
  api["ate-api-server"]
  worker["worker pod<br/>ateworker-microvm"]
  egress["atenet egress<br/>adds the actor JWT"]

  subgraph vm["one actor, one micro-VM"]
    direction LR
    sbx["sandbox<br/>openshell-sandbox"] -- "boundary, TLS" --> sup["supervisor<br/>openshell-supervisor"]
  end

  cli --> gw
  gw -- "ComputeDriver" --> drv
  drv -- "Control API" --> api
  kate -- "suspend, resume" --> api
  api -- "restore, checkpoint" --> worker
  worker --> vm
  vm -- "supervisor: GET /v1/launch" --> egress
  egress --> drv
  vm -- "supervisor session, exec" --> gw

  class cli,gw stock
  class drv ours
  class api,worker,egress sub
  class sbx,sup guest
```

The driver implements OpenShell's `ComputeDriver` gRPC trait and maps it onto
Substrate's actor lifecycle:

| OpenShell call | What the driver does |
|---|---|
| `create_sandbox` | `CreateActorTemplate` (reused by content hash), `CreateActor`, `CreateActorEgressPolicy`, store the bundle bound to the actor's uid, `ResumeActor` |
| `start_sandbox` | store the bundle of the new generation, clear the stopped mark, `ResumeActor`; a suspend or a revert that is under way is finished first |
| `stop_sandbox` | set the stopped mark, then `SuspendActor` with synchronous durability; `RevertActor` for a `CRASHED` or `REVERTING` actor |
| `delete_sandbox` | name the sandbox to the watch loop, `DeleteActor`, drop the bundle and the mark |
| `get_sandbox` / `list_sandboxes` | `GetActor` / `ListActors`, the actors of `oshl-` templates |
| `watch_sandboxes` | polls `ListActors` every 2 s (Substrate has no watch RPC); suspends again a stopped actor Substrate resumed; reports a sandbox `delete_sandbox` named as deleted when no list holds it, also one that no poll saw |
| `ensure_workspace` | `GetAtespace`, then `CreateAtespace` when it is missing |
| `delete_workspace` | no-op: one atespace serves every workspace |

One `ActorTemplate` is reused for every actor whose template comes out
identical, because its name is a hash of the template itself. So only the first
`create_sandbox` for a workload pays for a golden-snapshot build. Nothing that
varies per sandbox goes into a template: a snapshot freezes process memory, so
a per-sandbox value would come back identical in every actor restored from it.
A template selects its workers by label (`substrate.worker_selector` in the
configuration file), and the pool those labels name decides the sandbox class.
The driver builds the template in code (`src/shape.rs`): a `sandbox` container
with the request's image, a `supervisor` container with the runtime image, two
durable directories and the identity volume. Every container drops all
capabilities, the template takes memory snapshots, and its limits are the
sandbox template's `cpu_limit` and `memory_limit` (Kubernetes quantities), or
the operator's default size. A limit above the operator's largest size is
refused.

The configuration file (`--config`, TOML) holds what an operator decides, as
typed values that the driver checks at start (`src/config.rs`;
`harness/gateway/driver.toml.tmpl` is an example): the atespace and the worker
selector, the `Control` address and credentials, the images, the default and
the largest size, the launch and gateway addresses, more hosts a workload may
reach, and the token settings. Every actor gets its egress rules from it
before its first resume: the launch endpoint, the gateway and those hosts.
Each path in the file is absolute. A supervisor reaches the gateway over TLS
at `network.gateway_host`, with that name on the gateway's certificate. With
no `images.default`, a spec must name its image.

A sandbox gets its credentials after the restore, not from the snapshot. The
gateway mints a launch bundle per sandbox and per start; the driver keeps it
on disk and serves it on `GET /v1/launch/<atespace>/<name>`. Inside the actor
a launcher polls that URL, atenet-egress puts a Substrate-minted actor JWT on
the request, and the driver answers only with that actor's bundle; the
launcher then starts `openshell-supervisor` and `openshell-sandbox` on it,
and the supervisor's session takes the sandbox to `Ready`. The
[Credentials](docs/architecture.md#credentials) section has the checks on
both sides.

The driver registers out of process over a Unix socket, as OpenShell's in-tree
`openshell-driver-podman` / `-docker` / `-kubernetes` / `-vm` binaries do. A
stock gateway picks it up with
`--compute-driver substrate --compute-driver-socket <path>`, or
`compute_driver` and `[openshell.drivers.substrate] socket_path` in its
configuration. No OpenShell fork is involved; `openshell-core` is a plain git
dependency pinned by rev.

`src/`: `driver.rs` (the trait impl), `shape.rs` (the ActorTemplate, its name,
the egress rules and what a spec may ask), `config.rs` (the configuration
file), `substrate.rs` (the `Control` client), `watch.rs` (the poll loop),
`registry.rs` (names and stop marks), `bundle.rs` (a bundle from the gateway's
launch authentication), `launch.rs` (the bundle store and the launch
endpoint), `main.rs` (the servers). The
[architecture](docs/architecture.md#openshell-driver-substrate-this-repository)
lists every module.

## Layout

```
src/                  the driver
docs/                 architecture, shortcomings
runtime/              the image every workload starts from: the OpenShell binaries and the launcher
examples/helpdesk/    the example workload: a Python agent on the runtime image, and the optional model endpoint
harness/
  gateway/            the gateway and driver pod: Deployment, gateway.toml, driver.toml, access policy
  conformance/        the image and the list of unsupported tests for OpenShell's conformance tests
  manifests/          the WorkerPool
  scripts/prep-host.sh  packages, Docker, Go, kind, kubectl and Rust on Ubuntu 24.04
  scripts/kind-up.sh    Substrate on kind, the pool and the atespace
  scripts/gateway-up.sh the stock gateway and this driver in the cluster, the openshell CLI
  scripts/gateway-test.sh two sandboxes through the gateway, start to finish
  scripts/soak.sh       gateway-test.sh N times in a row
  scripts/conformance.sh OpenShell's conformance tests against the gateway
  scripts/render.sh     renders a .tmpl from the environment
```

## Build and test

```sh
export SUBSTRATE_DIR=<a clone of agent-substrate/substrate>
cargo build --release
cargo test --lib          # no cluster needed
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

Needs rustc ≥ 1.95 (OpenShell's floor). The cluster tests are
`harness/scripts/gateway-test.sh`, `soak.sh` and `conformance.sh` below.

The Substrate client is generated from `api/ateapi/v1/ateapi.proto` at the
commit in `substrate.rev`. `build.rs` reads the file with `git show` from the
clone that `SUBSTRATE_DIR` names, and the build fails when the variable is
unset or the clone lacks the commit. `kind-up.sh` leaves such a clone in
`$WORK/substrate`. To move the pin, which usually means driver changes in the
same commit:

```sh
echo <substrate commit> > substrate.rev
```

Bumping the OpenShell pin in `Cargo.toml` is not a one-line change:
`src/bundle.rs` builds `BoundaryConfig` and `SandboxRuntimeDescriptor` by
hand and reads the gateway's `SandboxLaunchAuthentication`, and those types
move between releases. Budget that work with every bump. The harness scripts
read their default `OPENSHELL_VERSION` from that line
(`harness/scripts/pins.sh`).

---

## Reproducing a working run

### 0. A host

A Linux host with **`/dev/kvm`** (nested virtualization if the host is itself
a VM), Ubuntu 24.04 on amd64 or arm64. Each micro-VM worker takes 2 GiB; the
pool below makes two. 16 GB of RAM is the floor, 32 GB is comfortable, and the
clone, the builds and the images want about 30 GB of free disk. Everything
cloned or pulled is public; no credentials are needed. Run every step as the
same user; the walkthrough below assumes root, which is where `prep-host.sh`
installs Rust.

```sh
harness/scripts/prep-host.sh      # packages, Docker, Go, kind, kubectl, Rust; idempotent
```

A host firewall that drops forwarded traffic leaves the kind node with no
egress, and the install then looks like a slow registry. `kind-up.sh` checks
the node's egress before installing anything, and runs `POST_KIND_HOOK` after
the cluster exists so a site script can open the kind bridge. `ufw` in its
default configuration is fine.

### 1. Substrate on kind

```sh
harness/scripts/kind-up.sh
export PATH=${WORK:-$HOME/openshell-substrate}/bin:$PATH   # kubectl-ate, ahead of any older copy
```

One command: it clones Substrate at `SUBSTRATE_REF` (default the commit in
`substrate.rev`) under `WORK` (default `$HOME/openshell-substrate`, which
holds the clone,
`bin/` and `logs/`), builds `kubectl-ate`, creates the kind cluster and its
registry at `localhost:5001`, installs `ate-system` with the micro-VM class
(`ate-setup --kind deploy ate-system --sandbox-classes=microvm`, with the
bundled credential provider), and creates the pool of two micro-VM workers
and the atespace `ate-openshell-microvm`. Steps already done are skipped. The
install log is `$WORK/logs/install.log`. Knobs: `WORK`, `SUBSTRATE_REF`,
`ATESPACE`, `POOL_REPLICAS` (the workers of a new pool), `POST_KIND_HOOK`.

Substrate, OpenShell and kata run unmodified. One gap stays: micro-VM
containers run without `no_new_privileges`, and `SecurityContext` has no field
for it, so the launcher in `runtime/` sets it itself.

### 2. Build the example

```sh
REGISTRY=localhost:5001 examples/helpdesk/build.sh
```

This builds the runtime image first (`runtime/build.sh`: OpenShell's
`sandbox` and `supervisor` images mirrored from `quay.io/ai-openshell`
into the registry, python and the launcher; its digest goes to
`out/runtime.env`), then the helpdesk image on top of it, and writes the
digests to `out/helpdesk.env`. Only this platform's manifest is mirrored, so
build on the architecture the cluster runs. Substrate's API requires image
digests, and Docker's own `RepoDigests` name the upstream index for a
mirrored tag, so the digests come from the registry. Knobs: `REGISTRY`
(required), `OPENSHELL_VERSION`, `OPENSHELL_REGISTRY`.

`OPENSHELL_VERSION` is an image tag: a release version, or the full commit
hash of a main build, which is the default. A main build has images for both
architectures, but its CLI is only in the rolling `dev` release until the
next push to main. Save that tarball and `openshell-checksums-sha256.txt`
when you take a pin, and name the directory in `OPENSHELL_CLI_DIR`.

### 3. The gateway and the driver

```sh
harness/scripts/gateway-up.sh
```

This puts OpenShell's `openshell-gateway` image and this driver in one pod
in the atespace, as OpenShell's own e2e runs an external driver: the driver
serves `ComputeDriver` on a socket in a shared `emptyDir` and its launch
endpoint on a port, with two Services, `openshell-gateway:17670` and
`openshell-driver:17790`. It builds the driver image from this checkout,
makes the gateway's TLS pair and Ed25519 JWT keys, renders
`harness/gateway/*.tmpl` into ConfigMaps, labels the namespace for API access,
gives the driver's ServiceAccount the `editor` role on the atespace, and
installs the `openshell` CLI under `$WORK/bin`. It fails when the CLI on `PATH` is not
`OPENSHELL_VERSION`. Rerun it after `build.sh` or a driver change:
the pod restarts, its database, its credential key and the driver's state
directory are on volumes, and the supervisors reconnect. Knobs: `WORK`, `REGISTRY`,
`ATESPACE`, `OPENSHELL_VERSION`, `OPENSHELL_REGISTRY`, `OPENSHELL_CLI_DIR`,
`MODEL_HOST`, `MODEL_PORT`.

Then, with a port-forward to the gateway:

```sh
kubectl -n ate-openshell-microvm port-forward svc/openshell-gateway 17670:17670 &
export OPENSHELL_GATEWAY_ENDPOINT=https://127.0.0.1:17670 OPENSHELL_GATEWAY_INSECURE=1
. out/helpdesk.env
MODEL_HOST=ollama.ate-openshell-microvm.svc.cluster.local MODEL_PORT=11434 \
  harness/scripts/render.sh examples/helpdesk/data.yaml.tmpl > policy.yaml
openshell sandbox create --name alice --from "$SANDBOX_IMAGE" --policy policy.yaml --detach \
  -- python3 /opt/helpdesk/agent.py
openshell sandbox get alice            # Ready in 5 to 10 s; 15 to 30 s the first time, for the golden snapshot
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py chat "my database is timing out"
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py status      # turns: 1
openshell logs alice
openshell sandbox stop alice           # the actor is checkpointed and its worker freed
openshell sandbox start alice          # restored, new credentials, workload restarted
openshell sandbox delete alice
```

Without a model endpoint the agent answers on its own. For a real model,
`examples/helpdesk/model-up.sh` deploys Ollama in the atespace, and the create
takes `--env OPENAI_BASE_URL=http://ollama.ate-openshell-microvm.svc.cluster.local:11434/v1 --env HELPDESK_MODEL=qwen2.5:1.5b`.
The policy file matters: without one, the gateway's default Landlock rules do
not cover `/opt/helpdesk` and the workload exits with `Permission denied`.
The `--from` image must be built on the runtime image, as the helpdesk image
is; [`runtime/README.md`](runtime/README.md) has the contract.

### 4. The lifecycle test

```sh
harness/scripts/gateway-test.sh    # about three minutes
harness/scripts/soak.sh 10         # the same, ten times in a row
```

`gateway-test.sh` drives two sandboxes through the gateway: create to Ready,
exec and logs, the egress allow-list, a chat, a refused suspend, stop and
start, a Substrate-side resume behind a stop, a gateway pod restart behind a
stop, a Substrate-side suspend with the memory check, the death of one
sandbox's worker with the gateway's recovery (`stop`, then `start`), delete;
the second sandbox stays untouched until the end. With `WITH_MODEL=1` the
chats go to the model endpoint. `soak.sh` keeps one log per run under
`SOAK_LOGS` (default `$WORK/logs/soak-<time>`).

To tear everything down:

```sh
kind delete cluster && docker rm -f kind-registry && rm -rf "${WORK:-$HOME/openshell-substrate}" out
```

`harness/scripts/rerun-all.sh` does that teardown and then steps 1 to 4 in
one run. Each step must leave its evidence line in `$WORK/logs`, and the last
line is `RERUN_PASS` or `RERUN_FAIL <step>`. `WITH_MODEL=1` adds the model
and a lifecycle run with it.

### 5. OpenShell's conformance tests

```sh
REGISTRY=localhost:5001 harness/conformance/build.sh   # the image the tests start their sandboxes from
harness/scripts/gateway-up.sh                          # again: that image is now the gateway's default image
harness/scripts/conformance.sh                         # about ten minutes
```

`conformance.sh` builds OpenShell's `openshell-conformance` program at the
pinned commit, registers the harness gateway in a CLI config directory of
its own, and runs the suite one test at a time: 66 of the 92 run. The other
26 are named in `harness/conformance/unsupported.txt` and are reported as
skipped. Each starts a server on the test machine that the sandbox must reach
as `host.openshell.internal`, and this driver gives a sandbox no route to it
([`docs/shortcomings.md`](docs/shortcomings.md)). An argument is a filter
and runs a part of the suite: `harness/scripts/conformance.sh smoke::`. The
last line is `CONFORMANCE_EXIT=<rc>`, and the report is
`$WORK/logs/conformance/<time>/junit.xml`.

One test holds four sandboxes at once and a worker runs one sandbox, so
create the pool with `POOL_REPLICAS=5` in step 1. The image is Ubuntu 24.04
with the content of OpenShell's own test image and the runtime layer, and
its sandbox user has uid and gid 65532 (`harness/conformance/Dockerfile`).

---

## Debugging

### The gates

`openshell-sandbox` runs `qualify_runtime()` before anything else; a failed
gate ends the sandbox, and the worker pod log names it.

| # | Gate | What it needs |
|---|---|---|
| 1 | non-root UID **and** GID | the image's `USER 65532:65532`, which Substrate honors |
| 2 | all five capability sets empty | `capabilities.drop: ["ALL"]`; a non-root process holds none |
| 3 | `no_new_privs == 1` | `launcher.py` runs `setpriv --no-new-privs`, which needs no privilege; Substrate has no field for it |
| 4 | same-UID task-memory probe | nothing; stock kata passes |
| 5 | Landlock allow/deny, ABI ≥ 3 | a writable `/tmp`; Substrate mounts a tmpfs there, and the guest kernel has Landlock |
| 6 | seccomp notification | nothing; stock kata passes |
| 7 | socket virtualization, DNS relay bind on `127.0.0.53:53`, loopback confinement | nothing; Substrate lifts the guest's privileged-port limit |

### The boundary channel

OpenShell refuses a boundary listener on a loopback address and a supervisor
peer whose address is the sandbox's own. The sandbox and supervisor containers
share the actor's network namespace, so the channel runs the other way round:
the supervisor listens on the actor's address, `169.254.17.2:17777`, the same
in every Substrate actor, and the sandbox dials it over TLS
(`RuntimeInitiatedTlsTcp`). The launcher waits for that listener before
starting the sandbox. In the worker pod log, `Runtime-initiated Sandbox
Protocol listener ready` is the supervisor and `Isolation boundary attached`
is the pair.

### The launch endpoint

The launcher's lines in the worker pod log say what it waits for: `launch
endpoint unreachable` while the egress has no policy yet or the Service is
not up, `launch endpoint answered 401` or `403` when the driver refused the
actor JWT (the driver's log says why), and `generation <id> (epoch N)
published` when the files are in place. The driver logs `bundle
handed out` for each delivery. A supervisor that dies logs its reason just
before `the supervisor exited`; the SSH relay's socket, for example, must sit
on the container's own filesystem, because a durable dir takes no Unix
socket. After `the supervisor exited` or `openshell-sandbox exited` the
container is gone, nothing restarts it, and the actor stays `RUNNING` around
it; delete the sandbox.

### DNS

The sandbox answers the workload's DNS at `127.0.0.53` and its broker refuses
any other nameserver. Substrate writes the actor gateway into `/etc/resolv.conf`
in the rootfs base layer and keeps the actor's own edits, so the launcher
replaces the file with `nameserver 127.0.0.53` on the first boot and the golden
snapshot carries it; the image's `/etc` belongs to the sandbox user so no root
is needed. The supervisor keeps its own container, because its policy DNS
resolves upstream names through the container's resolver. The supervisor's
policy DNS then resolves only the hosts the policy names; a refused name shows
as `NET:REFUSE ... policy_dns_ineligible`.

### Two transient conditions

`kubectl-ate delete actor-template` returns `Aborted: another operation is in
progress` while that template's golden warm-up runs. Retry after it finishes.

The golden snapshot is taken when every container's wakeup probe answers
200 (`/healthz` on the two launchers); a probe that never answers fails the
golden actor after 30 s and the template records the error, so
`create_sandbox` fails instead of snapshotting a dead container.

### Where the output is

The worker pod forwards actor logs, each line labelled with the actor and
container; `kubectl-ate logs actor <name> -a <atespace>` filters them, and
`gateway-test.sh` prints the matching lines when a step fails:

```sh
kubectl logs -n "${ATESPACE}" <worker-pod> | grep -i openshell
```

`Isolation boundary attached` and `PROC:LAUNCH` say the supervisor reached the
sandbox and started the workload.

---

## Known gaps

[`docs/shortcomings.md`](docs/shortcomings.md) lists what the driver, the
launcher and the harness do not do, and which of it needs a change in
OpenShell or Substrate. The two that matter most: a start through the
gateway restarts the workload, and only an image built on the runtime image
runs.

## License

Apache-2.0. See [LICENSE](LICENSE).
