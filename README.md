# openshell-driver-substrate

An [Agent Substrate](https://github.com/agent-substrate/substrate) compute
driver for [NVIDIA OpenShell](https://github.com/ai-openshell/openshell), plus the
harness to reproduce a working run.

OpenShell's per-request sandbox becomes a Substrate actor, so it can be
snapshotted and resumed. Stock OpenShell (release `v0.1.12`, commit
`2b9b53566`) runs on Substrate's **micro-VM** sandbox class (`main` of
2026-12-11, commit `58e8ad21e`), with no patch to either project. The sandbox
container runs the image that the request names, and the supervisor container
runs OpenShell's supervisor image, both unchanged. OpenShell's gateway,
built here with the driver linked in, drives the driver in process:
`openshell sandbox create` reaches `Ready` in a few seconds, and `exec`,
`logs`, `stop`, `start` and `delete` work. The workload in
[`examples/helpdesk`](examples/helpdesk)
runs inside a real OpenShell sandbox, and its egress is mediated by the
supervisor. On amd64 the lifecycle test passes, and 92 of OpenShell's 95
conformance tests pass. The last arm64 run was at the OpenShell pin before
`v0.1.12`: the lifecycle test passed, and 89 of that pin's 92 conformance
tests.

Each start boots the micro-VM and starts a new workload. A stop keeps the
changes that each container made to its root file system, so the files of
the workload in its working directory are there after the next start.
Nothing keeps the memory of a workload. The gateway refuses `openshell
sandbox suspend`, because the driver has no suspend capability. The workload
runs as the uid and gid of the driver's configuration, 1000 unless the
operator names another, whatever `USER` its image names. See
[Known gaps](#known-gaps).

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
  gw["OpenShell gateway<br/>v0.1.12, built here"]
  drv["openshell-driver-substrate<br/>this repository"]
  api["ate-api-server"]
  worker["worker pod<br/>ateworker-microvm"]
  egress["atenet egress<br/>adds the actor JWT"]

  subgraph vm["one actor, one micro-VM"]
    direction LR
    sbx["sandbox<br/>agent, openshell-sandbox"] -- "boundary, TLS" --> sup["supervisor<br/>agent, openshell-supervisor"]
  end

  cli --> gw
  gw -- "ComputeDriver" --> drv
  drv -- "Control API" --> api
  kate -- "get, logs, suspend" --> api
  api -- "boot, checkpoint" --> worker
  worker --> vm
  vm -- "agents: POST /v1/agent, TLS" --> egress
  egress -- "TLS" --> drv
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
| `create_sandbox` | `CreateActorTemplate` (reused by content hash), `CreateActor`, `CreateActorEgressPolicy`, then a start |
| `start_sandbox` | hold the launch of the new generation for the actor's agents, then `ResumeActor`, which boots the actor; a `RUNNING` or `SUSPENDING` actor is suspended first, and a `CRASHED` or `REVERTING` actor is reverted first. The start fails when the agents did not take the launch |
| `stop_sandbox` | `SuspendActor` with synchronous durability; `RevertActor` for a `CRASHED` or `REVERTING` actor |
| `delete_sandbox` | name the sandbox to the watch loop, `DeleteActor`, drop what the driver holds for the actor |
| `get_sandbox` / `list_sandboxes` | `GetActor` / `ListActors`, the actors of `oshl-` templates |
| `watch_sandboxes` | polls `ListActors` every 2 s (Substrate has no watch RPC); reports a sandbox `delete_sandbox` named as deleted when no list holds it, also one that no poll saw; reports a sandbox whose actor changed between two polls, also when its conditions are the same; sends a platform event when a start begins to wait for room (`WaitingForRoom`), when a resume lost the claim of a worker (`ClaimLost`), for the first report of an agent since a start (`NoChild`), and for the hosts of a policy that got no egress rule at a create (`EgressSkipped`) |
| `ensure_workspace` | `GetAtespace`, then `CreateAtespace` when it is missing |
| `delete_workspace` | no-op: one atespace serves every workspace |

One `ActorTemplate` is reused for every actor whose template comes out
identical, because its name is a hash of the template itself. Nothing that
varies per sandbox goes into a template: the sandbox id, the gateway's tokens
and the request's environment come to the actor with each start. A template
selects its workers by label (`substrate.worker_selector` in the configuration
file), and the pool those labels name decides the sandbox class. The driver
builds the template in code (`src/shape.rs`): a `sandbox` container with the
request's image and a `supervisor` container with OpenShell's supervisor
image. The first process of each is the agent of this repository (`agent/`), a
static binary from an image volume. OpenShell's sandbox image is a second
image volume of the sandbox container, and an identity volume gives both
containers the actor's uid. The environment of each container holds the key of
its agent. The driver makes that key from its own, and it is the same in each
sandbox of the driver. The supervisor container drops all capabilities. The
sandbox container starts as root with `CHOWN`, `DAC_OVERRIDE`, `SETGID`,
`SETPCAP` and `SETUID` only, and its agent drops to the uid and gid of the
workload with no capability before it starts anything. The template asks for rootfs snapshots and has no
golden snapshot, so each create and each start boots a micro-VM. Its limits
are the
sandbox template's `cpu_limit` and `memory_limit` (Kubernetes quantities), or
the operator's default size. A limit above the operator's largest size is
refused.

The configuration file (`--config`, TOML) holds what an operator decides, as
typed values that the driver checks at start (`src/config.rs`;
`harness/gateway/driver.toml.tmpl` is an example): the atespace and the worker
selector, the `Control` address and credentials, the images (the agent,
OpenShell's supervisor and sandbox images, and the image of a spec that names
none), the default and the largest size, the address of the agents' endpoint,
its certificate and the driver's key, the gateway's address, more hosts a workload may
reach, the token settings, and the uid and gid of the workloads
(`[workload]`, 1000 for both when the file has no such table). Every actor
gets its egress rules from it before its first resume: the agents' endpoint,
the gateway and those hosts. With `network.egress_from_policy = true`, an
actor also gets the hosts of its sandbox's policy, as the gateway sends it
with the create, in one rule for each port. The author of a policy then
names what an actor reaches through Substrate's egress, a Service of the
cluster too. The default is false: a workload then reaches the hosts of the
file only, whatever its policy allows. With `network.host_gateway_ip`, a
sandbox reaches the operator's host as `host.openshell.internal`. The
supervisor dials that address for the name when the sandbox's policy allows
the name, and an actor gets an egress rule for the name, plain HTTP, on the
ports of the endpoints of its sandbox's policy that match the name, as the
gateway sends it with the create. A sandbox whose policy has no such
endpoint has no rule for it, and a policy change after the create does not
change the rule.
Substrate's egress dials what cluster DNS answers for the name, so cluster
DNS must answer it with the same address. Without the setting a sandbox does
not have the name.
The agents' endpoint serves TLS only, with the chain of
`network.launch_tls_cert_file` and the key of
`network.launch_tls_key_file`. The first certificate names
`network.launch_host`, and the actors get an `https` rule for that name.
Substrate's egress verifies the certificate against the bundle of roots of
the install (`ate-setup --egress-upstream-ca-bundle-configmap`), which must
hold its CA ([`docs/shortcomings.md`](docs/shortcomings.md), Security 1).
Each path in the file is absolute. A supervisor reaches the gateway over TLS
at `network.gateway_host`, with that name on the gateway's certificate. With
no `images.default`, a spec must name its image.

A sandbox gets its credentials at each start, and no image or template holds
one. The gateway mints the launch credentials per sandbox and per start. The
driver makes from them what each container runs (`src/plan.rs`) and holds it
in memory for the time of the start. At each boot of the actor, the agent of
each container asks the driver for the part of its container in the launch
(`POST /v1/agent`, over TLS), until it gets it. The question
is in a box from the key of its container and names the actor's uid.
atenet-egress ends the agent's TLS with a certificate of its own CA, which
the agent verifies, puts a Substrate-minted actor JWT on the request and
sends it to the driver over TLS. The driver
answers only a box of an agent, and only when the box and the token name the
same actor. In the actor, only the agent of a container has its key, so
another process of the actor gets no answer. The driver seals the answer to a
key that the agent made for the question, and the answer names the actor and
the container. Only the agent has that key, so it takes an answer from the
driver only, and only one for its own container. The agent writes the files
and starts `openshell-supervisor` or `openshell-sandbox`. It answers
Substrate's wakeup probe with 200 while that child runs. So `ResumeActor`
returns when both containers run their child, and the supervisor's session
takes the sandbox to `Ready`. When a container has no child, its agent tells
the driver, the probes get 200 too, and the driver fails the start with the
report and reverts the actor to its last snapshot.
The [Credentials](docs/architecture.md#credentials) section has the checks on
both sides.

The driver runs in two forms. `gateway/` builds `openshell-gateway-substrate`:
OpenShell's gateway with the driver registered as `substrate`, as OpenShell's
own gateway binary links its Kubernetes driver. The gateway's configuration
selects it with `compute_driver = "substrate"` and names the driver's file in
`[openshell.drivers.substrate] config_file`. In this form the gateway also
hosts OpenShell's pool of shared supervisors, and writes its supervisor
token (`gateway/src/token.rs`) to the Secret that `supervisor_namespace` and
`supervisor_token_secret` of that table name. Both keys are required. This
gateway starts only in a pod, and patches the Secret with the pod's
ServiceAccount token. The Secret must exist, and a Role must let that
ServiceAccount patch it. No sandbox runs on the pool yet: each sandbox has
its own supervisor. The harness runs this form. The
binary `openshell-driver-substrate` serves the same driver out of process
over a Unix socket, as OpenShell's in-tree `openshell-driver-podman` /
`-docker` / `-vm` binaries do. A stock gateway picks it up with
`--compute-driver substrate --compute-driver-socket <path>`, or
`compute_driver` and `[openshell.drivers.substrate] socket_path` in its
configuration. No OpenShell fork is involved; the OpenShell crates are plain
git dependencies pinned by rev.

`src/`: `driver.rs` (the trait impl), `shape.rs` (the ActorTemplate, its name,
the egress rules and what a spec may ask), `plan.rs` (what each container
runs for one launch), `tickets.rs` (the launch of each start under way, and
what the agents reported), `endpoint.rs` (the endpoint of the agents),
`config.rs` (the configuration file), `substrate.rs` (the `Control` client),
`watch.rs` (the poll loop), `registry.rs` (the gateway's name for each
sandbox and its workspace), `startup.rs` (the start from the configuration
file), `main.rs` (the socket server). The
[architecture](docs/architecture.md#openshell-driver-substrate-this-repository)
lists every module.

## Layout

```
src/                  the driver
gateway/              OpenShell's gateway with the driver linked in
wire/                 the messages between the driver and the agent
agent/                the agent: the first process of both containers of an actor
front/                the front of the supervisor pool: the TLS server between an actor and the member that has its route
docs/                 architecture, shortcomings
examples/helpdesk/    the example workload: a Python agent on a stock Python image, and the optional model endpoint
harness/
  gateway/            the gateway pod and the supervisor pod: Deployments, image, gateway.toml, driver.toml, access policy
  conformance/        the image and the list of unsupported tests for OpenShell's conformance tests
  manifests/          the WorkerPool
  scripts/prep-host.sh  packages, Docker, Go, kind, kubectl and Rust on Ubuntu 24.04
  scripts/kind-up.sh    Substrate on kind, the roots of its egress, the pool and the atespace
  scripts/gateway-up.sh the gateway with this driver and one shared supervisor in the cluster, the images of an actor, the openshell CLI
  scripts/client-config.sh a configuration home for a client that verifies the gateway's certificate
  scripts/gateway-test.sh two sandboxes through the gateway, start to finish
  scripts/soak.sh       gateway-test.sh N times in a row
  scripts/pool-test.sh  a pool with no free worker: the create race, a start that waits for room
  scripts/image-test.sh an image whose directories belong to uid 1000, and a start that fails in the actor
  scripts/gateway-lib.sh the functions of the three test scripts
  scripts/conformance.sh OpenShell's conformance tests against the gateway
  scripts/render.sh     renders a .tmpl from the environment
```

## Build and test

```sh
export SUBSTRATE_DIR=<a clone of agent-substrate/substrate>
cargo build --release
cargo test --workspace --lib    # the driver and wire; no cluster needed
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

The agent is a workspace of its own, with no dependency on OpenShell or on
Substrate:

```sh
cargo test --manifest-path agent/Cargo.toml
cargo fmt --manifest-path agent/Cargo.toml --all -- --check
cargo clippy --manifest-path agent/Cargo.toml --all-targets -- -D warnings
```

Its tests start the binary against a driver that the test plays. One of them
reads the kernel's table of listeners and runs on Linux only. One test of the
root workspace builds the agent and runs it against the driver's endpoint
(`src/endpoint.rs`).

The gateway that links the driver is a workspace of its own too, with
OpenShell's lock file. These two need no Z3. The build of the binary needs
cmake and `--features vendored-z3`, and `gateway-up.sh` runs it:

```sh
cargo fmt --manifest-path gateway/Cargo.toml --all -- --check
cargo clippy --manifest-path gateway/Cargo.toml --all-targets -- -D warnings
```

Needs rustc ≥ 1.95 (OpenShell's floor). The cluster tests are
`harness/scripts/gateway-test.sh`, `soak.sh`, `pool-test.sh`, `image-test.sh`
and `conformance.sh` below.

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
`src/plan.rs` builds `BoundaryConfig` and `SandboxRuntimeDescriptor` by
hand and reads the gateway's `SandboxLaunchAuthentication`, and those types
move between releases. `src/golden/launch.txt` shows what each container gets,
so a bump shows there. The harness scripts read their default
`OPENSHELL_VERSION` from that line (`harness/scripts/pins.sh`).

---

## Reproducing a working run

### 0. A host

A Linux host with **`/dev/kvm`** (nested virtualization if the host is itself
a VM), Ubuntu 24.04 on amd64 or arm64. Each micro-VM worker takes 2 GiB; the
pool below makes two. 16 GB of RAM is the floor, 32 GB is comfortable, and the
clone, the builds and the images want about 30 GB of free disk. Everything
cloned or pulled is public; no credentials are needed. Run every step as the
same user; the walkthrough below assumes root, which is where `prep-host.sh`
installs Rust. It links `/usr/local/bin/cargo` and `rustc` to the Rust of the
`HOME` that it runs with, so a run with another `HOME` moves the links.

```sh
git clone https://github.com/dims/openshell-driver-substrate.git
cd openshell-driver-substrate     # each command below runs from here
harness/scripts/prep-host.sh      # packages, Docker, Go, kind, kubectl, Rust; idempotent
```

`prep-host.sh` also raises two inotify limits for kind and keeps them in
`/etc/sysctl.d/90-kind.conf`. Its `apt-get install` upgrades a package that
it names when the host has an older one, and Ubuntu then restarts the
services that use an upgraded library. On a new image these can be many,
with `ssh` and the network services among them.

A host firewall that drops forwarded traffic leaves the kind node with no
egress, and the install then looks like a slow registry. `kind-up.sh` checks
the node's egress before installing anything, and runs `POST_KIND_HOOK` after
the cluster exists so a site script can open the kind bridge. `ufw` in its
default configuration is fine.

A host firewall whose `INPUT` chain accepts the host's own interfaces only
is another fault, and the hook is too late for it. The reply of a container
to a connection that the host opened comes in on a Docker bridge and is
rejected. So the host cannot reach a published port, and the kind cluster,
whose API server is one, is not made. `iptables -S INPUT` shows the
chain: a host where its one line is `-P INPUT ACCEPT` does not have this
fault. Accept those replies before `kind-up.sh`. The rules accept replies
only, so a container still cannot open a connection to the host:

```sh
iptables -I INPUT -i docker0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
iptables -I INPUT -i br-+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```

On such a host `host.openshell.internal` needs one more rule. A sandbox's
connection to the host comes from Substrate's egress, a pod of the kind
cluster, so it is a new connection on the bridge of the Docker network
`kind`. `conformance.sh` checks for it before the tests. The network must
exist, so add the rule after `kind-up.sh`:

```sh
iptables -I INPUT -i "br-$(docker network inspect kind -f '{{.Id}}' | cut -c1-12)" -p tcp --dport 1024:65535 -j ACCEPT
```

### 1. Substrate on kind

```sh
harness/scripts/kind-up.sh        # a first run takes about nine minutes
export PATH=${WORK:-$HOME/openshell-substrate}/bin:$PATH   # kubectl-ate, ahead of any older copy
```

One command: it clones Substrate at `SUBSTRATE_REF` (default the commit in
`substrate.rev`) under `WORK` (default `$HOME/openshell-substrate`, which
holds the clone,
`bin/`, `logs/` and `egress-roots/`), builds `kubectl-ate`, creates the kind cluster and its
registry at `localhost:5001`, installs `ate-system` with the micro-VM class
(`ate-setup --kind deploy ate-system --sandbox-classes=microvm`, with the
bundled credential provider, at most 40 Postgres connections for each
API server, and the ConfigMap `openshell-egress-roots` as the bundle of
roots of the egress), and creates the pool of two micro-VM workers
and the atespace `ate-openshell-microvm`. Steps already done are skipped,
except two. A rerun copies the public roots of the egress image into the
ConfigMap again. A rerun gives the pool the `POOL_REPLICAS` and the
`WORKER_MEMORY` that are set, and a change of the memory replaces the
workers. A rerun fails on a cluster that has the install of another
Substrate commit, or an install that does not mount the ConfigMap: delete
the cluster first. The `ate-system` phase prints
nothing for most of the run, and its progress is in
`$WORK/logs/install.log`. The last lines are `workers: 2 active` and
`== <time> done`. Knobs: `WORK`, `SUBSTRATE_REF`, `SUBSTRATE_RELEASE` (a
release tag such as `v1.1.0-rc.3`: the clone is at the tag, and the install
takes the images that the release published to
`ghcr.io/agent-substrate/substrate` and builds none), `ATESPACE`,
`POOL_REPLICAS` (the workers of the pool, 2 in a new pool), `WORKER_MEMORY`
(the memory of a worker in whole gibibytes, `2Gi` in a new pool),
`POST_KIND_HOOK`.

The egress of the install verifies each `https` origin against the
ConfigMap, in the place of the public roots of its image. `kind-up.sh` makes
a launch CA under `$WORK/egress-roots`, which signs the certificate of the
driver's endpoint in step 3, and puts it into the ConfigMap with a copy of
those public roots. The CA has a name constraint for the names under
`<atespace>.svc.cluster.local`. No test shows that the egress enforces it
([`docs/shortcomings.md`](docs/shortcomings.md), Security 1).

In this step and the later ones `kubectl-ate` prints `Warning: no
--token-file given`. The harness works as the shared identity of the
install, so the warning is expected.

Substrate, OpenShell and kata run unmodified. One gap stays: micro-VM
containers run without `no_new_privileges`, and `SecurityContext` has no field
for it, so the agent of the sandbox container sets it itself.

### 2. Build the example

```sh
examples/helpdesk/build.sh
```

This builds the helpdesk image, a stock Python image plus `agent.py`, pushes
it and writes its digest to `out/helpdesk.env`. Substrate's API requires image
digests, and Docker's own `RepoDigests` name the upstream index for a mirrored
tag, so the digest comes from the registry. Knob: `REGISTRY` (default
`localhost:5001`, the registry of `kind-up.sh`).

### 3. The gateway and the driver

```sh
harness/scripts/gateway-up.sh     # a first run takes about eleven minutes: three build the openshell CLI, five the gateway
```

This runs `openshell-gateway-substrate` as one pod in the atespace: the
gateway on one port and the endpoint of the agents on another, over TLS,
with two Services, `openshell-gateway:17670` and `openshell-driver:17790`.
In the namespace `openshell-supervisor` it runs one pod of OpenShell's
supervisor image in shared mode, with an empty Secret for its token and a
Role that lets the gateway's ServiceAccount patch that Secret only.
It builds the gateway image and the agent image from this checkout, mirrors
OpenShell's `supervisor` and `sandbox` images from
`quay.io/ai-openshell` into the registry, makes the gateway's TLS pair and
Ed25519 JWT keys and the driver's key for its replies to the agents, makes
a certificate for the driver's endpoint from the launch CA of step 1 at each
run, renders
`gateway.toml.tmpl` and `driver.toml.tmpl` of `harness/gateway` into
ConfigMaps, labels the namespace for API access, gives the driver's
ServiceAccount the `editor` role on the atespace, adds a server block for
`host.openshell.internal` to the Corefile of the cluster's CoreDNS and
restarts CoreDNS when the block changed, and puts the
`openshell` CLI of `OPENSHELL_VERSION` under `$WORK/bin` when `PATH` has
none. It replaces a copy there that is of another version, and it fails when
a CLI elsewhere on `PATH` is. Rerun it after `build.sh` or a
driver change: the pod restarts, its database, its credential key and the
driver's state directory are on volumes, and the supervisors reconnect. Only
this platform's manifest of an OpenShell image is mirrored, so run it on the
architecture the cluster runs. Knobs: `WORK`, `REGISTRY`, `ATESPACE`,
`SUBSTRATE_DIR`, `OPENSHELL_VERSION`, `OPENSHELL_REGISTRY`,
`OPENSHELL_CLI_DIR`, `MODEL_HOST`, `MODEL_PORT`, `EGRESS_HOSTS` (more hosts
for `network.egress`, each as `host:port`, or `host:port:tls` for one that
speaks TLS), `EGRESS_FROM_POLICY` (`true` for `network.egress_from_policy`,
default `false`), `HOST_GATEWAY_IP` (the address of
`host.openshell.internal`, for `network.host_gateway_ip` and for the name in
the cluster's CoreDNS; default the IPv4 gateway of the Docker network `kind`,
which is this host), `DEFAULT_IMAGE`,
`LARGEST_MEMORY` (the memory of the largest sandbox the driver accepts,
default `1Gi`; `2Gi` runs on workers with `WORKER_MEMORY=4Gi`),
`WORKLOAD_UID` and `WORKLOAD_GID` (the identity of the workload in each
sandbox, default 1000 and the uid; the test scripts and the helpdesk policy
need the default).

`OPENSHELL_VERSION` is the image tag of the commit that `Cargo.toml` pins:
the full commit hash, which is the default, or the release version of that
commit. The gateway is always a build of that commit, and `gateway-up.sh`
refuses the version of another commit. A release has its CLI as a
download. A main build has images for both architectures and no download of
its CLI that stays: the rolling `dev` release has the CLI of the newest
commit only. For a commit, `gateway-up.sh` builds the CLI from OpenShell's
source in the clone `$WORK/openshell`. `OPENSHELL_CLI_DIR` names a directory
with a saved CLI tarball and `openshell-checksums-sha256.txt`, in place of
the download or the build. `OPENSHELL_VERSION=0.1.12` passes
`gateway-test.sh` with this driver. Only `gateway-up.sh` and
`conformance.sh` read the variable, so give each run of `gateway-up.sh` the
same value.

Then, with a port-forward to the gateway:

```sh
kubectl -n ate-openshell-microvm port-forward svc/openshell-gateway 17670:17670 &
export OPENSHELL_GATEWAY_ENDPOINT=https://127.0.0.1:17670 OPENSHELL_GATEWAY_INSECURE=true
. out/helpdesk.env
MODEL_HOST=ollama.ate-openshell-microvm.svc.cluster.local MODEL_PORT=11434 \
  harness/scripts/render.sh examples/helpdesk/data.yaml.tmpl > policy.yaml
openshell sandbox create --name alice --from "$SANDBOX_IMAGE" --policy policy.yaml --detach \
  -- python3 /opt/helpdesk/agent.py
openshell sandbox get alice            # Ready in a few seconds: the micro-VM boots, then the two OpenShell processes start
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py chat "my database is timing out"
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py status      # "turns": 1
openshell logs alice
openshell sandbox stop alice           # the actor is checkpointed and its worker freed
openshell sandbox start alice          # booted from its snapshot, new credentials, a new workload
openshell sandbox delete alice
```

With `OPENSHELL_GATEWAY_INSECURE=true` each `openshell` command warns that
TLS certificate verification is disabled: the harness CA is self-signed.

The port-forward ends when the gateway pod restarts, which each run of
`gateway-up.sh` and of `gateway-test.sh` causes. The scripts of steps 4 and
5 open their own, and use this one while it listens on the port.

Without a model endpoint the agent answers on its own. For a real model,
`examples/helpdesk/model-up.sh` deploys Ollama in the atespace, and the create
takes `--env OPENAI_BASE_URL=http://ollama.ate-openshell-microvm.svc.cluster.local:11434/v1 --env HELPDESK_MODEL=qwen2.5:1.5b`.
The policy file matters: without one, the gateway's default Landlock rules do
not cover `/opt/helpdesk` and the workload exits with `Permission denied`.

The `--from` image needs no file of OpenShell or of this repository, and its
directories can belong to a user that is not root. The sandbox container
starts as root, whatever `USER` the image names, and the agent drops to the
uid and gid of the configuration (1000 by default) before it starts
`openshell-sandbox`, which runs the workload as that identity in the
`WORKDIR` of the image. The image keeps that directory as it is, so that
identity must be able to write it. When it cannot, the supervisor ends, and
the sandbox shows Error with OpenShell's reason `WorkspaceValidationFailed`.
A supervisor that ends before the start does fails the create with
OpenShell's text for that reason. An image with no `WORKDIR`,
or with `/`, gets `/sandbox`, which the agent makes for the workload.

`OPENSHELL_GATEWAY_INSECURE` is for a person at a shell. A tool that calls
the CLI, and takes no `OPENSHELL_*` variable or must verify the gateway,
needs a configuration home. With the port-forward up:

```sh
harness/scripts/client-config.sh "$HOME/openshell-client"    # last line: CLIENT_CONFIG_HOME=<the directory>
env -u OPENSHELL_GATEWAY_ENDPOINT -u OPENSHELL_GATEWAY_INSECURE XDG_CONFIG_HOME=$HOME/openshell-client \
  openshell --gateway-endpoint https://127.0.0.1:17670 sandbox list
```

The directory holds the harness CA and a client pair from it, under the
gateway name `substrate`. The CLI reads the pair for an https endpoint; the
gateway asks for none. The script checks the directory with a `gateway info`
through it, which prints nothing, and it fails when nothing listens on the
port. Knobs: `WORK`,
`GATEWAY_LOCAL_PORT`, `GATEWAY_NAME`, and the directory as the one argument
(default `$WORK/client-config`).

### 4. The lifecycle test

```sh
harness/scripts/gateway-test.sh    # about two and a half minutes
harness/scripts/soak.sh 10         # the same, ten times in a row
harness/scripts/pool-test.sh       # about three minutes
harness/scripts/image-test.sh      # less than a minute
```

The last line of a pass is `GATEWAY_TEST_EXIT=0`, `SOAK_PASS 10 of 10` with
the directory of the logs, `POOL_TEST_EXIT=0` and `IMAGE_TEST_EXIT=0`.

`gateway-test.sh` drives two sandboxes through the gateway: create to Ready,
the TLS of the endpoint of the agents (an `https` rule in the policy of an
actor, a certificate of the launch CA on the driver's port, and no answer
to a request with no TLS), exec and logs, the egress allow-list, a chat, a refused suspend, stop and
start (a file under `/sandbox` stays, the workload is a new one), a
Substrate-side resume behind a stop (it fails, and the gateway stays
Stopped), a gateway pod restart behind a stop, a Substrate-side suspend (a
stop for the gateway), the death of one sandbox's worker with the gateway's
recovery (`stop`, then `start`), delete;
the second sandbox stays untouched until the end. Two of the minutes are the
Substrate-side resume, which ends when its wakeup probes time out. With
`WITH_MODEL=1` the
chats go to the model endpoint. `soak.sh` keeps one log per run under
`SOAK_LOGS` (default `$WORK/logs/soak-<time>`).

`pool-test.sh` needs a pool that runs no sandbox. `ROUNDS` times (default 3)
it starts two more creates than the pool has workers at the same time: one
sandbox for each worker reaches Ready, and each other create fails with
Substrate's no-room text. Then a stopped sandbox starts while each worker
runs a sandbox: the start waits, and gets the worker of a sandbox that the
script deletes. With no free worker for two minutes the start fails with
Substrate's text, the time and the count.

`image-test.sh` builds four images on the helpdesk image. In the first each
directory belongs to uid 1000, as after a tool gave a root image to another
user: its sandbox reaches Ready. The second has a `WORKDIR`: its workload
works there. In the third the `WORKDIR` belongs to root: its sandbox shows
Error with OpenShell's reason `WorkspaceValidationFailed`, or its create
fails with OpenShell's text for it. In the fourth a
file is at `/sandbox`: its create fails in seconds with the reason of the
agent, and no actor stays.

To tear everything down:

```sh
kind delete cluster && docker rm -f -v kind-registry && rm -rf "${WORK:-$HOME/openshell-substrate}" out
```

`-v` removes the volume with the registry's content. `policy.yaml`, the
directory that `client-config.sh` wrote, Docker's images, build cache and
`kind` network, the caches of Go, Cargo and `ate-setup` under `$HOME`,
`$HOME/.kube/config`, and the tools and settings of `prep-host.sh` stay. So
does the mode 666 of the host's `/dev/kvm`, until a reboot: Substrate's kind
setup sets it through the bind mount of the node.

`harness/scripts/rerun-all.sh` does that teardown and then steps 1 to 4 in
one run. Each step must leave its evidence line in `$WORK/logs`, and the last
line is `RERUN_PASS` or `RERUN_FAIL <step>`. `WITH_MODEL=1` adds the model
and a lifecycle run with it.

### 5. OpenShell's conformance tests

```sh
POOL_REPLICAS=5 harness/scripts/kind-up.sh    # step 1 again: it changes the pool only
harness/conformance/build.sh      # the image the tests start their sandboxes from
harness/scripts/gateway-up.sh     # again: that image is now the gateway's default image
harness/scripts/conformance.sh    # about twenty minutes
```

`conformance.sh` builds OpenShell's `openshell-conformance` program at the
pinned commit, registers the harness gateway with `client-config.sh` in a CLI
config directory of its own, and runs the suite one test at a time: 92 of the
95 run. The other 3 are named in `harness/conformance/unsupported.txt` and
are reported as skipped: two send bytes that are not HTTP to a server on the
test machine, and the client of one waits for the end of a connection that
stays open ([`docs/shortcomings.md`](docs/shortcomings.md)). 24 of the 92
start a server on this host, which a sandbox reaches as
`host.openshell.internal`, so the script checks first that a pod reaches a
listener here by that name. An argument is a filter
and runs a part of the suite: `harness/scripts/conformance.sh smoke::`. The
last line is `CONFORMANCE_EXIT=<rc>`, and the report is
`$WORK/logs/conformance/<time>/junit.xml`.

One test holds four sandboxes at once and a worker runs one sandbox, so
the pool gets five workers. The image is Ubuntu 24.04
with the content of OpenShell's own test image, without its `USER` line, and
its sandbox user has uid and gid 1000 (`harness/conformance/Dockerfile`).

This step needs the default `OPENSHELL_VERSION`. `unsupported.txt` names
tests of the suite at the pinned commit, and the suite tests the CLI of its
own commit. `conformance.sh` refuses a release version and a CLI of another
commit.

---

## Debugging

### The gates

`openshell-sandbox` runs `qualify_runtime()` before anything else; a failed
gate ends the sandbox, and the worker pod log names it.

| # | Gate | What it needs |
|---|---|---|
| 1 | non-root UID **and** GID | the agent's drop to the uid and gid of the workload; the template starts the container as root (`run_as_user`) |
| 2 | all five capability sets empty | the agent empties the bounding set as root, and the other sets after it changed its identity |
| 3 | `no_new_privs == 1` | the agent sets it; Substrate has no field for it |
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
(`RuntimeInitiatedTlsTcp`). The agent of the sandbox container starts
`openshell-sandbox` only when that address listens. In the worker
pod log, `Runtime-initiated Sandbox Protocol listener ready` is the supervisor
and `Isolation boundary attached` is the pair.

### The agents

Each agent writes to the worker pod log as `agent[supervisor]` or
`agent[sandbox]`: `generation <id>: the wait for <address>` when the agent of
the sandbox container has its part and waits for the supervisor's listener,
`generation <id>: process <pid>` when it started a child, the text of a
question that failed
(`the lookup of <host>`, `the request to <host>`, `<host> answered 401`,
`403`, `404`, `409` or `503` with the driver's reason, or a reply that is for
another container; `the request to <host>: invalid peer certificate` is a
certificate of the egress that the agent does not accept: the CA in
`/run/ate/egress-ca.pem` does not sign it for the driver's name, the file
holds a certificate that the agent cannot read, or the certificate is not
valid at the clock of the guest), `the child ended (<status>)`, `the wait for <address>
ended: <why>` when the other container has no child or nothing listens there
after 60 s, and `the report: <why>` when a report got no 200. A text that repeats is one line.
An agent asks again one second after a question that failed, and no more
after a `409`. The driver logs `part
of a launch handed out` for each part, and `part of a launch handed out
again` when a part goes out a second time in one start: the first reply did
not come to the agent, the agent of the sandbox container waits for the
supervisor's listener and asks each 5 s, or another holder of the key of
the container asked.
It logs `connection with no TLS handshake` with the reason for a peer that
speaks no TLS or does not take the driver's certificate,
`connection whose TLS handshake did not end` for a peer that does not finish
the handshake in 10 s,
`agent request with a token that is refused` with the reason,
`request in no box of an agent` for a body that no key of a container opens
or that names no actor,
`request of an agent of another actor` for a box that names another actor
than the token, and `a container has no child` with what an agent reported.
In a start that has a report, an agent that still asks gets `409` with `a
container of this start has no child`, and its probe gets 200 from then on.
An agent that asks while no start of
its actor is under way gets `404` with `no start of the actor is under way`.

An agent that has no child reports it to the driver, and the gateway shows
the sandbox as Error with that text. Nothing restarts the child before the
next start: `stop`, then `start`. A start that fails carries the report in
its error, and it fails when the driver has the report. The driver then
reverts the actor, which holds no worker after that. The usual reports: `the child ended (<status>)` with the child's own
reason in the lines before it, and `the start of [...]: No such file or
directory` for a path that the image lacks.

### DNS

The sandbox answers the workload's DNS at `127.0.0.53` and its broker refuses
any other nameserver. Substrate writes the actor gateway into
`/etc/resolv.conf` of each container, so the agent of the sandbox container
replaces the file with `nameserver 127.0.0.53` at each start of the container,
while it is root. The agent itself asks Substrate's resolver at
`169.254.17.1` for the driver's address. The supervisor keeps its own
container, because its policy DNS resolves upstream names through the
container's resolver. The supervisor's policy DNS then resolves only the hosts
the policy names; a refused name shows as `NET:REFUSE ...
policy_dns_ineligible`.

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
agent and the harness do not do, and which of it needs a change in
OpenShell or Substrate. The two that matter most: nothing keeps the memory
of a workload, and each create and each start is a cold boot.

## License

Apache-2.0. See [LICENSE](LICENSE).
