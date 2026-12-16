# openshell-driver-substrate

An [Agent Substrate](https://github.com/agent-substrate/substrate) compute
driver for [NVIDIA OpenShell](https://github.com/ai-openshell/openshell), plus the
harness to reproduce a working run.

OpenShell's per-request sandbox becomes a Substrate actor, so it can be
snapshotted and resumed. Stock OpenShell (release `v0.1.12`, commit
`2b9b53566`) runs on Substrate's **microVM** sandbox class (`main` of
2026-12-11, commit `58e8ad21e`), with no patch to either project. An actor
has one container. It runs the image that the request names, unchanged, and
OpenShell's `openshell-sandbox` from OpenShell's sandbox image. The
supervisor of a sandbox runs outside the actor, in a pool of shared
supervisor Pods of OpenShell's supervisor image. OpenShell's gateway, built
here with the driver linked in, hosts that pool and calls the driver in
process. `openshell sandbox create`, `exec`, `logs`, `stop`, `start` and
`delete` go through it. The workload in
[`examples/helpdesk`](examples/helpdesk) runs inside a real OpenShell
sandbox. A member of the pool applies the policy of the sandbox and makes
the connections that the policy allows.

Each start boots the microVM and starts a new workload. A stop keeps the
changes that the container made to its root file system, so the files of
the workload in its working directory are there after the next start.
Nothing keeps the memory of a workload. The gateway refuses `openshell
sandbox suspend`, because the driver has no suspend capability. The workload
runs as the uid and gid of the driver's configuration, 1000 unless the
operator names another, whatever `USER` its image names. See
[Known gaps](#known-gaps).

New here? Start with [`docs/handoff.md`](docs/handoff.md): what to read, a
first run, what is proven on which host, and the open work in order. The
repository is a prototype with no release.

---

## How it fits together

[`docs/architecture.md`](docs/architecture.md) has the full picture: every
component, the record of the driver, the lifecycle, the network policies,
sequence diagrams for a boot, a stop, the end of a member and the loss of a
worker, and a table of each kind of loss.

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 300, "nodeSpacing": 30, "rankSpacing": 30}}}%%
flowchart TB
  classDef stock fill:#ecfdf5,stroke:#059669,color:#064e3b
  classDef ours fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a,stroke-width:2px
  classDef sub fill:#fff7ed,stroke:#ea580c,color:#7c2d12
  classDef guest fill:#fdf4ff,stroke:#a21caf,color:#701a75

  cli["openshell CLI"]
  gw["openshell-gateway-substrate<br/>OpenShell gateway, the driver, the pool"]
  api["ate-api-server"]
  worker["worker pod<br/>ateworker-microvm"]
  egress["atenet-egress"]
  front["front"]
  member["member<br/>openshell-supervisor, shared mode"]

  subgraph vm["one actor, one microVM, one container"]
    sbx["agent with the relay<br/>openshell-sandbox, workload"]
  end

  cli --> gw
  gw -- "Control API" --> api
  api -- "boot, checkpoint" --> worker
  worker --> vm
  vm -- "POST /v1/agent" --> egress
  egress -- "TLS, actor JWT" --> gw
  vm -- "relay, mTLS" --> egress
  egress -- "TLS passthrough" --> front
  front -- "admit, terms" --> gw
  front -- "splice" --> member
  member -- "supervisor session" --> gw

  class cli,member stock
  class gw,front ours
  class api,worker,egress sub
  class sbx guest
```

The driver implements OpenShell's `ComputeDriver` gRPC trait and maps it onto
Substrate's actor lifecycle:

| OpenShell call | What the driver does |
|---|---|
| `create_sandbox` | `CreateActorTemplate` (reused by content hash). For a record that names an actor, one `GetActor`: the create sends no `CreateActor` when the name has an actor, and makes the record one of no actor when that actor is gone. For a record of no actor, `CreateActor` and the uid of that actor into the record of the sandbox. Then `GetActor`, `CreateActorEgressPolicy`, then a start. A create that fails at a read sends no policy call and no resume: `NotFound` when the name has no actor at the second read, `AlreadyExists` when the name has an actor of another template, `FailedPrecondition` when it has an actor of the same template that is not the one of the record, and `Unavailable` when the record names an actor and the read of an actor of the same template has no uid |
| `start_sandbox` | hold the launch of the new generation for the actor's agent, then `ResumeActor`, which boots the actor; a `RUNNING` or `SUSPENDING` actor is suspended first, and a `CRASHED` or `REVERTING` actor is reverted first. The first question of the agent of the boot registers the sandbox with the supervisor pool, under a route that no other boot has. The start fails when the agent did not take the launch, and when an agent reported that a container has no child: after a `ResumeActor` that returned Ok, the driver then owes the revert of the boot of that start. `FailedPrecondition`, after the first `GetActor` and with no other call, when the record names another actor than the one that the name has. A start with the gateway's generation of the boot that runs answers Ok, and that boot goes on |
| `stop_sandbox` | write the stop to the record of the sandbox, then `SuspendActor` with synchronous durability, or `RevertActor` for a `CRASHED` or `REVERTING` actor; then withdraw the route of the boot from the pool |
| `delete_sandbox` | name the sandbox to the watch loop, `DeleteActor` with the uid of the actor that the record names, withdraw the route of the boot, remove the record of the sandbox; with no uid in the record, and with no record, one `GetActor`, and a delete only of an actor of an `oshs-` template, by the uid of that read |
| `get_sandbox` / `list_sandboxes` | `GetActor` / `ListActors`, the actors of `oshs-` templates, with the record of each |
| `watch_sandboxes` | polls `ListActors` every 2 s (Substrate has no watch RPC); reports a sandbox `delete_sandbox` named as deleted when a list that began after the notice does not hold it, also one that no poll saw; reports a sandbox whose actor changed between two polls, also when its conditions are the same; sends a platform event when a start begins to wait for room (`WaitingForRoom`), when a resume lost the claim of a worker (`ClaimLost`), for the first report of an agent that the driver keeps for a start or for a boot (`NoChild`), when the supervisor instance of a boot failed or the pool does not have it for 30 s (`SupervisorFailed`), and when that instance exited (`InstanceExited`) |
| `ensure_workspace` | `GetAtespace`, then `CreateAtespace` when it is missing |
| `delete_workspace` | no-op: one atespace serves every workspace |

One `ActorTemplate` is reused for every actor whose template comes out
identical, because its name is a hash of the template itself. Nothing that
varies per sandbox goes into a template: the sandbox id, the gateway's tokens
and the request's environment come to the actor with each start. A template
selects its workers by label (`substrate.worker_selector` in the configuration
file), and the pool those labels name decides the sandbox class. The driver
builds the template in code (`src/shape.rs`): one container, `sandbox`, with
the request's image. Its first process is the agent of this repository
(`agent/`), a static binary from an image volume. OpenShell's sandbox image
is a second image volume, and an identity volume gives the container the
actor's uid and the CA of Substrate's egress. The environment of the
container holds one value, the key of the agent. The driver makes that key
from its own, and it is the same in each sandbox of the driver. The
container starts as root with `CHOWN`, `DAC_OVERRIDE`, `SETGID`, `SETPCAP`
and `SETUID` only, and the agent drops to the uid and gid of the workload
with no capability before it starts anything. The template asks for rootfs
snapshots and has no golden snapshot, so each create and each start boots a
microVM. Its limits are the sandbox template's `cpu_limit` and
`memory_limit` (Kubernetes quantities), or the operator's default size. A
limit above the operator's largest size is refused.

The configuration file (TOML) holds what an operator decides, as typed
values that the driver checks at start (`src/config.rs`;
`harness/gateway/driver.toml.tmpl` is an example): the state directory, the
atespace and the worker selector, the `Control` address and credentials, the
images (the agent, OpenShell's sandbox image, and the image of a spec that
names none), the default and the largest size, the address of the agents'
endpoint, its certificate and the driver's key, the token settings, the
`[relay]` table, and the uid and gid of the workloads (`[workload]`, 1000
for both when the file has no such table). The `[relay]` table names the
front as an actor reaches it (`front_host`, `front_port`), the CA of the
front's server certificate (`front_ca_file`), the CA of the agents and its
key (`client_ca_cert_file`, `client_ca_key_file`), the listener of the
driver's API for the front (`api_listen`), and the one DNS name that a
client certificate of that API must carry (`front_client_name`).

One atespace has one driver mode. The driver lists the whole atespace at
its start, before it reads a record or binds a port (`src/startup.rs`). The
start fails when the list fails. It also fails when the atespace has an
actor of an `oshl-` template, which is of the driver mode with a supervisor
in each actor. The tag `dedicated-supervisor` of this repository has that
mode. The error names the atespace, the count of such actors and
three of them at most. The gateway does not start then. The driver starts
inside the start of the gateway (`gateway/src/main.rs`), so that failure
does not say that the gateway wrote nothing to its database before it.
Delete each sandbox
of that mode before the first start of this driver in the atespace, or give
this driver another atespace and another `state_dir`. With another atespace
and the same `state_dir`, the start tries to remove each record whose
actor name is not in the list of the new atespace. It compares names only,
and a removal that fails can leave a record. Do not share a state
directory across atespaces.

Every actor gets exactly two egress rules before its first resume. The
first is an `https` rule for the agents' endpoint, and Substrate's egress
puts the actor's JWT on each request that matches it. The second is a
`tls_passthrough` rule for the front. The actor has no other egress rule. A
member of the supervisor pool makes the connections that the policy of a
sandbox allows, so the NetworkPolicy of the members decides what a workload
can reach ([`docs/architecture.md`](docs/architecture.md#network-policies)).
That NetworkPolicy lets a member dial the gateway. So a sandbox policy
that names the host and the port of the gateway lets the workload reach
the gateway through a member, and the gateway of the harness asks a user
for no authentication ([`docs/shortcomings.md`](docs/shortcomings.md),
Security 14).
With `network.host_gateway_ip`, a sandbox has the name
`host.openshell.internal`, and the member dials that address for the name
when the policy of the sandbox allows the name. Without the setting a
sandbox does not have the name.
The agents' endpoint serves TLS only, with the chain of
`network.launch_tls_cert_file` and the key of
`network.launch_tls_key_file`. The first certificate names
`network.launch_host`, and the actors get an `https` rule for that name.
Substrate's egress verifies the certificate against the bundle of roots of
the install (`ate-setup --egress-upstream-ca-bundle-configmap`), which must
hold its CA ([`docs/shortcomings.md`](docs/shortcomings.md), Security 1).
Each path in the file is absolute. With no `images.default`, a spec must
name its image.

A sandbox gets its credentials at each start, and no image or template holds
one. The gateway mints the launch credentials per sandbox and per start. The
driver makes a launch from them (`src/plan.rs`) and holds it in memory for
the time of the start. A launch has two parts: the manifest for the agent,
and the registration of the sandbox with the supervisor pool. At each boot
of the actor, the agent asks the driver for its manifest (`POST /v1/agent`,
over TLS), until it gets it. The question is in a box from the key of the
container. It names the actor's uid, the working directory of the image,
and the public half of a TLS key that the agent made for this boot. The
private half stays in the memory of the agent.
atenet-egress ends the agent's TLS with a certificate of its own CA, which
the agent verifies, puts a Substrate-minted actor JWT on the request and
sends it to the driver over TLS. The driver
answers only a box of an agent, and only when the box and the token name the
same actor. In the actor, only the agent has the key of the container, so
another process of the actor gets no answer. The driver seals the answer to a
key that the agent made for the question, and the answer names the actor.
Only the agent has that key, so it takes an answer from the
driver only, and only one for its own actor.

On the first question of a boot the driver signs a client certificate for
the TLS key of the agent with the CA of the agents, writes the launch to
the record of the sandbox, and registers the sandbox with the pool under a
new route (`src/launches.rs`). The gateway assigns the route to a member of
the pool. The manifest holds the bootstrap files and the arguments of
`openshell-sandbox`, the address and the CA of the front, and the client
certificate. The agent starts its relay on `169.254.17.2:17777`, writes the
files to a tmpfs directory and starts `openshell-sandbox`.
`openshell-sandbox` dials the relay. For each connection the relay dials
the front through Substrate's egress, with the client certificate. The
front asks the driver whether that certificate may have the route, and
splices the connection to the member that has it. The TLS of OpenShell's
boundary runs inside, between `openshell-sandbox` and the member. The relay
and the front copy its bytes and cannot read them.

The agent answers Substrate's wakeup probe with 200 while its child runs.
So `ResumeActor` returns when the container runs `openshell-sandbox`, and
the session of the member with the gateway takes the sandbox to `Ready`.
When the container has no child, the agent tells the driver, the probe gets
200 too, and the driver fails the start with the report. The driver then
owes the revert of the boot that the resume of that start made, which
takes the actor back to its last external snapshot.
The [Credentials](docs/architecture.md#credentials) section has the checks on
each side.

`gateway/` builds `openshell-gateway-substrate`: OpenShell's gateway with
the driver registered as `substrate`, as OpenShell's own gateway binary
links its Kubernetes driver. The driver is a library, and this binary is
its only form. The gateway's configuration selects it with
`compute_driver = "substrate"` and names three keys in
`[openshell.drivers.substrate]`, all required: `config_file` (the driver's
file), and `supervisor_namespace` and `supervisor_token_secret` (the Secret
of the supervisor token). The process has three parts:

- OpenShell's gateway, which hosts the pool of shared supervisors: it takes
  the session of each member, and assigns each registered sandbox to one.
- The driver, with two listeners of its own: the endpoint of the agents,
  and the API for the front.
- The delivery of the supervisor token (`gateway/src/token.rs`): the
  gateway patches its token into the Secret, which the members mount.

This gateway starts only in a pod, and patches the Secret with the pod's
ServiceAccount token. The Secret must exist, and a Role must let that
ServiceAccount patch it. The gateway ends when the server of the driver's
listeners stops, or when the delivery of the token stops with no shutdown.
The gateway refuses to start when its launch signing is off. No OpenShell
fork is involved: the OpenShell crates are plain git dependencies pinned by
rev.

`front/` builds `openshell-front`, the TLS server between an actor and the
pool. It ends the mTLS of a relay, reads OpenShell's routing preface, asks
the driver for the member of the route (`POST /v1/admit`), and splices the
connection to that member. It asks the driver every 2 s for the state of
its routes (`POST /v1/terms`), and closes the connections of a route that
is gone or that has a greater epoch. A relay gets no member address from
it.

`src/`: `driver.rs` (the trait impl), `lifecycle.rs` (the Substrate calls of
a start and a stop, by the state of the actor), `shape.rs` (the
ActorTemplate, its name, the egress rules and what a spec may ask),
`plan.rs` (the manifest and the registration of one launch), `launches.rs`
(the instance of each boot in the pool, and what a stop and a restart of
the driver do with it), `verdict.rs` (the watcher of a boot, the report of
an agent, and the call that the driver owes for a boot that failed),
`supervision.rs` (what the pool says about an instance), `leaf.rs` (the
client certificate of a relay), `frontapi.rs` (the API for the front),
`tickets.rs` (the launch of each start under way, and the report that
fails that start), `endpoint.rs` (the endpoint of the agents),
`registry.rs` (the
record of each sandbox), `order.rs` (one call at a time for a sandbox),
`config.rs` (the configuration file), `substrate.rs` (the `Control`
client), `watch.rs` (the poll loop), `startup.rs` (the start from the
configuration file). The
[architecture](docs/architecture.md#the-driver) lists every module.

## Layout

```
src/                  the driver
gateway/              OpenShell's gateway with the driver linked in
wire/                 the messages between the driver and the agent
agent/                the agent: the first process of the container of an actor, with the relay
front/                the front of the supervisor pool: the TLS server between an actor and the member that has its route
docs/                 handoff (start here), architecture, shortcomings
examples/helpdesk/    the example workload: a Python agent on a stock Python image, and the optional model endpoint
harness/
  gateway/            the gateway pod, the supervisor pool and the front: Deployments, images, network policies, gateway.toml, driver.toml, access policy
  conformance/        the image and the list of unsupported tests for OpenShell's conformance tests
  manifests/          the WorkerPool
  scripts/prep-host.sh  packages, Docker, Go, kind, kubectl and Rust on Ubuntu 24.04
  scripts/kind-up.sh    Substrate on kind, the roots of its egress, the pool and the atespace
  scripts/gateway-up.sh the gateway with this driver, the two members of the supervisor pool and the two fronts in the cluster, the images of an actor, the openshell CLI
  scripts/front-up.sh   the fronts: their image, their Deployment, and the check of the first call of each on the driver
  scripts/client-config.sh a configuration home for a client that verifies the gateway's certificate
  scripts/gateway-test.sh two sandboxes through the gateway, start to finish
  scripts/soak.sh       gateway-test.sh N times in a row
  scripts/pool-test.sh  a pool with no free worker: the create race, a start that waits for room
  scripts/image-test.sh four images: directories of uid 1000, a WORKDIR, a WORKDIR of root, and a start that fails in the actor
  scripts/exit-test.sh  a main process that ends, under each restart policy
  scripts/gateway-lib.sh the functions that the four test scripts source
  scripts/workload-look.py what a workload sees of the files of a boot; gateway-test.sh runs it in a sandbox
  scripts/conformance.sh OpenShell's conformance tests against the gateway
  scripts/render.sh     renders a .tmpl from the environment
  scripts/rerun-all.sh  a teardown, then steps 1 to 4 in one run, without the pool test and the image test
  scripts/pins.sh, pki-lib.sh, crane.sh  parts of the scripts above: the pinned commits, the checks of a CA, the digest of a tag
  scripts/listen-once.py  a listener for one request: conformance.sh checks with it that a sandbox reaches this host
  scripts/access-policy-add-editor.py  one more editor in an AccessPolicy, for gateway-up.sh
```

## Build and test

```sh
git clone --filter=blob:none --no-checkout https://github.com/agent-substrate/substrate.git "$HOME/substrate"
export SUBSTRATE_DIR=$HOME/substrate    # or the clone that kind-up.sh leaves in $WORK/substrate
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

The front is a workspace of its own too, with no dependency on OpenShell or
on Substrate. Its tests play the relay, the driver and the members.
`front/contract/` has the bodies of the two calls on the driver, and the
tests of the front read them. The feature
`test-control` adds one control for a test on a cluster. A build with no
feature has no such control, and it ends at its start when
`FRONT_KEEP_OLDER_PAIRS` is set:

```sh
cargo test --manifest-path front/Cargo.toml
cargo test --manifest-path front/Cargo.toml --features test-control
cargo fmt --manifest-path front/Cargo.toml --all -- --check
cargo clippy --manifest-path front/Cargo.toml --all-targets -- -D warnings
cargo clippy --manifest-path front/Cargo.toml --all-targets --features test-control -- -D warnings
```

The scripts have two checks:

```sh
shellcheck -x harness/scripts/*.sh harness/conformance/*.sh examples/helpdesk/*.sh
python3 -m py_compile examples/helpdesk/*.py harness/scripts/*.py
```

CI (`.github/workflows/ci.yml`) runs the fmt, clippy and test commands of
this section and these two checks. `prep-host.sh` installs `rustfmt` and
`clippy` with Rust, and it does not install `shellcheck`.

Needs rustc ≥ 1.95 (OpenShell's floor). The cluster tests are
`harness/scripts/gateway-test.sh`, `soak.sh`, `pool-test.sh`, `image-test.sh`,
`exit-test.sh` and `conformance.sh` below.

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
move between releases. `src/golden/launch.txt` shows the manifest of the
agent and the registration for the pool, so a bump shows there. A test
compares each file of `src/golden` with what the code makes.
`UPDATE_GOLDEN=1 cargo test --workspace --lib` writes the files again: read
their diff before a commit.
`front/src/preface.rs` has OpenShell's routing preface byte for byte, as
the pin has it. The harness scripts read their default
`OPENSHELL_VERSION` from that line (`harness/scripts/pins.sh`).

---

## Reproducing a working run

### 0. A host

A Linux host with **`/dev/kvm`** (nested virtualization if the host is itself
a VM), Ubuntu 24.04 on amd64 or arm64. Substrate's
[`docs/dev/microvm-local.md`](https://github.com/agent-substrate/substrate/blob/58e8ad21e910d72ab620ece28ee9721487d00ac4/docs/dev/microvm-local.md)
names cloud VM types that have it. Each microVM worker takes 2 GiB; the
pool below makes two. 16 GB of RAM is the floor for that pool, 32 GB is
comfortable, and the
clone, the builds and the images want about 30 GB of free disk. Step 5
makes five workers, which ask for 10 GiB together, and the model of
`WITH_MODEL=1` asks for 4 GiB more: use 32 GB for those. Everything
cloned or pulled is public; no credentials are needed. Run every step as the
same user; the walkthrough below assumes root, which is where `prep-host.sh`
installs Rust. Open a root shell first (`sudo -i`) and run each step in it.
`prep-host.sh` links `/usr/local/bin/cargo` and `rustc` to the Rust of the
`HOME` that it runs with, so a run with another `HOME` moves the links.

```sh
ls -l /dev/kvm                    # must exist: each worker boots a microVM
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
connection to the host comes from a member of the supervisor pool, a pod of
the kind cluster, so it is a new connection on the bridge of the Docker
network `kind`. `conformance.sh` checks for it before the tests. The network must
exist, so add the rule after `kind-up.sh`:

```sh
iptables -I INPUT -i "br-$(docker network inspect kind -f '{{.Id}}' | cut -c1-12)" -p tcp --dport 1024:65535 -j ACCEPT
```

### 1. Substrate on kind

```sh
harness/scripts/kind-up.sh        # a first run takes about nine minutes
export PATH=${WORK:-$HOME/openshell-substrate}/bin:$PATH   # kubectl-ate, ahead of any older copy
```

Set that `PATH` in each new shell: step 3 puts the `openshell` CLI into the
same directory.

One command: it clones Substrate at `SUBSTRATE_REF` (default the commit in
`substrate.rev`) under `WORK` (default `$HOME/openshell-substrate`, which
holds the clone,
`bin/`, `logs/` and `egress-roots/`), builds `kubectl-ate`, creates the kind cluster and its
registry at `localhost:5001`, installs `ate-system` with the microVM class
(`ate-setup --kind deploy ate-system --sandbox-classes=microvm`, with the
bundled credential provider, at most 40 Postgres connections for each
API server, and the ConfigMap `openshell-egress-roots` as the bundle of
roots of the egress), and creates the pool of two microVM workers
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

Substrate, OpenShell and kata run unmodified. One gap stays: microVM
containers run without `no_new_privileges`, and `SecurityContext` has no field
for it, so the agent sets it itself.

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
harness/scripts/gateway-up.sh     # a first run builds the openshell CLI, the gateway and the front
```

A pass ends with a line `gateway https://…`, a line `front pod …` for each
front, and a last line that starts with `front openshell-front.`. The
output of the two long builds goes to `$WORK/gateway/cli-build.log` and
`$WORK/gateway/gateway-build.log`.

This runs `openshell-gateway-substrate` as one pod in the atespace. It
serves the gateway on one port, the endpoint of the agents on a second and
the driver's API for the front on a third, each over TLS. Two Services name
them: `openshell-gateway:17670`, and `openshell-driver` with port 17790 for
the agents and port 8444 for the front. In the namespace
`openshell-supervisor` it runs two members of the supervisor pool, pods of
OpenShell's supervisor image in shared mode, and two fronts
(`front-up.sh`) behind the Service `openshell-front:8443`. The Service
gives each connection of an actor to one front. A rollout of the members
or of the fronts starts a new pod before an old one stops. That namespace
also gets an empty Secret for the supervisor token, a Role that lets the
gateway's ServiceAccount patch that Secret only, the NetworkPolicies of
the members and of the fronts, and a PodDisruptionBudget for each of the
two Deployments, which lets a node drain evict one pod at a time.

The script builds the gateway image, the agent image and the front image
from this checkout, and mirrors OpenShell's `supervisor` and `sandbox`
images from `quay.io/ai-openshell` into the registry. It makes the
gateway's TLS pair and Ed25519 JWT keys and the driver's key for its
replies to the agents, and a certificate for the driver's endpoint from the
launch CA of step 1 at each run. It makes two more CAs one time: the CA of
the front, which signs the server certificate and the client certificate
of the front, and the CA of the agents, with which the driver signs the
client certificate of each relay. Each CA of the harness lasts 365 days,
and the script fails when one ends within two days. It renders
`gateway.toml.tmpl` and `driver.toml.tmpl` of `harness/gateway` into
ConfigMaps, labels the namespace for API access, gives the driver's
ServiceAccount the `editor` role on the atespace, and puts the
`openshell` CLI of `OPENSHELL_VERSION` under `$WORK/bin` when `PATH` has
none. It replaces a copy there that is of another version, and it fails when
a CLI elsewhere on `PATH` is. It waits until the gateway wrote its token to
the Secret and each member logged `gateway accepted the supervisor host`,
and then until each front logged its first answer from the driver. A member
is Ready when its health port is open, which does not show that it attached
to the gateway, so the script reads the attach in the log of each member.
It needs OpenSSL 3.

Rerun it after `build.sh` or a driver change: the gateway pod restarts, and
its database, its credential key and the driver's state directory are on
volumes. Only this platform's manifest of an OpenShell image is mirrored,
so run it on the architecture the cluster runs. Knobs: `WORK`, `REGISTRY`,
`ATESPACE`, `SUBSTRATE_DIR`, `OPENSHELL_VERSION`, `OPENSHELL_REGISTRY`,
`OPENSHELL_CLI_DIR`, `HOST_GATEWAY_IP` (the address of
`host.openshell.internal`, for `network.host_gateway_ip`; default the IPv4
gateway of the Docker network `kind`, which is this host), `DEFAULT_IMAGE`,
`LARGEST_MEMORY` (the memory of the largest sandbox the driver accepts,
default `1Gi`; `2Gi` runs on workers with `WORKER_MEMORY=4Gi`),
`WORKLOAD_UID` and `WORKLOAD_GID` (the identity of the workload in each
sandbox, default 1000 and the uid; the test scripts and the helpdesk policy
need the default), `FRONT_TEST_CONTROL` (`front-up.sh` says what it is).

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
openshell sandbox get alice            # Ready: the microVM boots, openshell-sandbox starts, and a member of the pool supervises it
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py chat "my database is timing out"
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py status      # "turns": 1
openshell logs alice
openshell sandbox stop alice           # the actor is checkpointed and its worker freed
openshell sandbox start alice          # booted from its snapshot, new credentials, a new workload
openshell sandbox delete alice
```

The create returns before the sandbox is Ready: repeat `openshell sandbox
get alice` until it shows Ready. `gateway-test.sh` waits up to 180 s for
that.

With `OPENSHELL_GATEWAY_INSECURE=true` each `openshell` command warns that
TLS certificate verification is disabled: the harness CA is self-signed.

The port-forward ends when the gateway pod restarts, which each run of
`gateway-up.sh` and of `gateway-test.sh` causes. A sandbox that runs keeps
its boot and its route through that restart, and the gateway shows it Ready
again after it. The scripts of steps 4 and
5 open their own, and use this one while it listens on the port.

Without a model endpoint the agent answers on its own. For a real model,
`examples/helpdesk/model-up.sh` deploys Ollama in the atespace, and the create
takes `--env OPENAI_BASE_URL=http://ollama.ate-openshell-microvm.svc.cluster.local:11434/v1 --env HELPDESK_MODEL=qwen2.5:1.5b`.
The policy file matters: without one, the gateway's default Landlock rules do
not cover `/opt/helpdesk` and the workload exits with `Permission denied`.

The `--from` image needs no file of OpenShell or of this repository, and its
directories can belong to a user that is not root. The container
starts as root, whatever `USER` the image names, and the agent drops to the
uid and gid of the configuration (1000 by default) before it starts
`openshell-sandbox`, which runs the workload as that identity in the
`WORKDIR` of the image. The image keeps that directory as it is, so that
identity must be able to write it. When it cannot, the supervisor instance
of the sandbox fails, and the sandbox shows Error with OpenShell's reason
`WorkspaceValidationFailed`. An instance that fails before the start ends
fails the create with OpenShell's text for that reason. An image with no `WORKDIR`,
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
harness/scripts/gateway-test.sh
harness/scripts/soak.sh 10         # the same, ten times in a row
harness/scripts/pool-test.sh
harness/scripts/image-test.sh
harness/scripts/exit-test.sh
```

The last line of a pass is `GATEWAY_TEST_EXIT=0`, `SOAK_PASS 10 of 10` with
the directory of the logs, `POOL_TEST_EXIT=0`, `IMAGE_TEST_EXIT=0` and
`EXIT_TEST_EXIT=0`.

`gateway-test.sh` drives two sandboxes through the gateway. It checks these,
in this order:

- Create to Ready, each sandbox on a worker of its own.
- The endpoint of the agents. The egress policy of an actor has exactly two
  rules: the `https` rule for the endpoint with the actor's JWT, and the
  `tls_passthrough` rule for the front. The driver's port shows a
  certificate of the launch CA. A request with no TLS gets no answer.
- The two ports of the driver. The agents' port does not have the paths of
  the front. The port of the front answers a client that shows the
  certificate of the front, and gives a client with no certificate the TLS
  alert `certificate required`.
- The route of each boot. The driver calls it live, with an owner and an
  epoch, and no earlier boot of the run had it. After each later boot of a
  sandbox, the driver calls the route of the boot before it gone.
- An exec with its exit code, and the logs.
- A file in and out: an upload, a read of it by the workload, and a
  download of the same bytes.
- The template look. The template has the one container `sandbox` and one
  environment name. The workload has the uid and gid of the template,
  `NoNewPrivs` and no capability. It cannot read the environment of the
  agent, and an exec does not have the agent's key.
- The workload look (`workload-look.py`). The private directory of the
  bootstrap files refuses a listing by the workload. The public directory
  has the two files of the supervisor's CA and no other name.
- The egress allow-list of the policy, and a chat.
- A suspend, which the gateway refuses.
- Stop and start: a file under `/sandbox` stays, and the workload is a new
  one.
- A Substrate-side resume behind a stop: it fails, the actor is crashed,
  and the gateway stays Stopped with the reason `ActorCrashed`.
- A gateway pod restart behind a stop. The driver calls the route of the
  stopped boot gone before the restart and after it. The answer after it is
  of a new process of the driver.
- A Substrate-side suspend, which is a stop for the gateway.
- The second sandbox, which no step touched: it is Ready after the restart
  of the gateway, with the route of its create.
- The death of one sandbox's worker: Error for that sandbox, then `stop`
  and `start`.
- Delete. The gateway has no sandbox of the two, the atespace has no actor
  of them, the driver has no record of them, and the driver calls each
  route of the run gone.

The Substrate-side resume ends when its wakeup probe gives up, which the
template sets to 120 s. With `WITH_MODEL=1` the chats go to the model
endpoint. `soak.sh` keeps one log per run under `SOAK_LOGS` (default
`$WORK/logs/soak-<time>`).

`pool-test.sh` needs a pool that runs no sandbox. `ROUNDS` times (default 3)
it starts two more creates than the pool has workers at the same time: one
sandbox for each worker reaches Ready, and each other create fails with
Substrate's no-room text and leaves no actor and no record of the driver.
While the sandboxes of a round run, the driver has a record of each, with a
route of its own that it calls live, and no other record. The gateway can
still have the sandbox of a refused create in Deleting, and the test does
not look at which member of the pool has a route. Then a stopped sandbox
starts while each worker runs a sandbox: the start waits, and gets the
worker of a sandbox that the script deletes. With no free worker for two
minutes the start fails with Substrate's text, the time and the count. The
driver has no record after the last delete.

`image-test.sh` builds four images on the helpdesk image. In the first each
directory belongs to uid 1000, as after a tool gave a root image to another
user: its sandbox reaches Ready and runs as uid 1000. The second has a
`WORKDIR`: its workload works there. In the third the `WORKDIR` belongs to
root: its sandbox shows Error with OpenShell's reason
`WorkspaceValidationFailed`. The driver keeps the cause of the failed boot,
calls its route gone and suspends the actor. The gateway refuses a start,
and a gateway restart changes none of that. After a stop and a start the
next boot fails the same way. In the fourth a file is at `/sandbox`: its
create fails in less than a minute with the reason of the agent, and leaves
no actor and no record of the driver. At the end the atespace has no actor
and the driver has no record.

`exit-test.sh` ends the main process of a sandbox under each restart policy.
With `never` an exit 0 gives Completed and an exit 3 gives Error, each with
the exit code. The boot stays: the actor runs and holds its worker until a
`stop` or a `delete`, and its route is live. OpenShell refuses an exec in a
sandbox that is not Ready. With `on-failure` an exit 3 gives a new boot of
the same sandbox, with a new route, and the exit 0 of that boot gives
Completed. With `always` an exit 0 gives a new boot.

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
one run, without `pool-test.sh` and `image-test.sh`. Each step must leave
its evidence line in `$WORK/logs`, and the last
line is `RERUN_PASS` or `RERUN_FAIL <step>`. `WITH_MODEL=1` adds the model
and a lifecycle run with it.

### 5. OpenShell's conformance tests

```sh
POOL_REPLICAS=5 harness/scripts/kind-up.sh    # step 1 again: it changes the pool only
harness/conformance/build.sh      # the image the tests start their sandboxes from
harness/scripts/gateway-up.sh     # again: that image is now the gateway's default image
harness/scripts/conformance.sh
```

`conformance.sh` builds OpenShell's `openshell-conformance` program at the
pinned commit, registers the harness gateway with `client-config.sh` in a CLI
config directory of its own, and runs the suite. The tests that
`harness/conformance/unsupported.txt` names are reported as skipped. The
list is empty. Many tests start a server on this host, which a sandbox
reaches as `host.openshell.internal`: a member of the supervisor pool dials
it. The NetworkPolicy of the members does not let a member dial this host.
So for the time of its run the script adds a NetworkPolicy for that one
address (`harness/conformance/host-servers.yaml.tmpl`), and it checks first,
with a sandbox of its own, that a sandbox reaches a listener here by that
name. An argument is a filter and runs a part of the suite:
`harness/scripts/conformance.sh smoke::`. The last line is
`CONFORMANCE_EXIT=<rc>`: 0 when each test passed, 1 when a test failed, and
2 when tests could not run or the script could not show that what it made
in the cluster and in the gateway is gone. The report is
`$WORK/logs/conformance/<time>/junit.xml`.

One test holds four sandboxes at once and a worker runs one sandbox, so
the pool gets five workers. The image is Ubuntu 24.04
with the content of OpenShell's own test image, without its `USER` line, and
its sandbox user has uid and gid 1000 (`harness/conformance/Dockerfile`).

This step needs the default `OPENSHELL_VERSION`. The suite tests the CLI of
its own commit, and `conformance.sh` refuses a release version and a CLI of
another commit.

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

OpenShell refuses a boundary listener on a loopback address. So the relay
of the agent listens on the actor's address, `169.254.17.2:17777`, the same
in every Substrate actor, and `openshell-sandbox` dials it with the route
of its boot (`RuntimeInitiatedTlsTcp`). The agent binds the relay before it
writes the bootstrap files and starts `openshell-sandbox`. The relay takes
a connection from the actor's own address only. For each connection it
asks Substrate's resolver for the front, dials the front through
Substrate's egress, and shows the client certificate of the boot. In the
worker pod log the relay writes as `agent: relay:`: `listening on
<address>` at its start, `c<n> refused peer <address>` for a peer that is
not the actor, and `c<n> <text>` for what a connection did.

A front writes one line for each event to its own log
(`kubectl -n openshell-supervisor logs -l app=openshell-front --prefix`
reads both fronts), as
`t=<unix seconds> event=<name> key=value ...`. `event=listening` is its
start. `event=driver_api result=ok` is its first answer from the driver,
and `event=ready` says that its readiness port is open. A connection has
`accept`, `preface`, `admit`, `dial`, `member_reply`, `open` and `closed`,
each in the log of the front that the Service gave the connection to.
`event=tls_failed` is a client whose TLS handshake failed. `event=refused`
has the cause of a connection that got no member in `reason`:

| `reason` | Cause |
|---|---|
| `bad_preface` | the bytes after the handshake are not OpenShell's routing preface |
| `limit` | this front, or this client certificate on this front, has too many opens in progress |
| `admit_403:<reason>` | the driver refused the route for this certificate: `the route is no route handle`, `the driver cannot read its records`, `unknown route`, `the launch is <state>`, `another client certificate`, `the pool view is not loaded`, `the route is not desired`, `the route is expired`, `the route has no owner`, `the owner is not a member`, `the owner is leaving` |
| `admit_error` | the driver gave no answer that the front can use |
| `deadline` | the open did not end in the time of `--open-deadline-ms` |
| `dial_error`, `member_port` | the front did not reach the member at the address of the driver's answer |
| `member_unknown`, `member_error` | the member does not have the route, or gave no reply that the front can read |
| `redirect_denied` | a member named another member for the route, and the driver did not name the same address, or the second member named one more |

### The agent

The agent writes to the worker pod log as `agent`:
`generation <id>: process <pid>` when it started `openshell-sandbox`, the
text of a question that failed
(`the lookup of <host>`, `the request to <host>`, `<host> answered 401`,
`403`, `404`, `409` or `503` with the driver's reason, or a reply that is for
another actor; `the request to <host>: invalid peer certificate` is a
certificate of the egress that the agent does not accept: the CA in
`/run/ate/egress-ca.pem` does not sign it for the driver's name, the file
holds a certificate that the agent cannot read, or the certificate is not
valid at the clock of the guest), `the child ended (<status>)`,
and `the report: <why>` when a report got no 200. A text that repeats is one line.
The agent asks again one second after a question that failed, and no more
after a `409`. The driver logs `manifest of a launch handed out` with the
generation when an answer goes to an agent.
It logs `connection with no TLS handshake` with the reason for a peer that
speaks no TLS or does not take the driver's certificate,
`connection whose TLS handshake did not end` for a peer that does not finish
the handshake in 10 s,
`agent request with a token that is refused` with the reason,
`request in no box of an agent` for a body that the key of the container
does not open or that names no actor,
`request of an agent of another actor` for a box that names another actor
than the token, and `a container has no child` with what an agent reported.
In a start that has a report, an agent that still asks gets `409` with `a
container of this start has no child`, and its probe gets 200 from then on.
An agent that asks while no start of
its actor is under way gets `404` with `no start of the actor is under way`.
So does an agent whose question the driver refuses after the manifest of
its boot. An agent gets `503` with `the driver did not keep why the
container has no child: send it again` when the driver cannot write its
report to the record, and says it again 1 s later.
An agent that asks while the driver waits for the pool gets `503` with `the
launch of this boot is under way`, and asks again. The driver waits at most
6 s in one answer.

A start whose launch the pool does not take fails with `the supervisor pool
did not take the sandbox:` and the cause.

An agent that has no child reports it to the driver. The driver writes the
report to the record of the sandbox as its cause, and the gateway shows the
sandbox as Error with that text. For a boot that runs, the same write ends
the launch of the boot. The driver then withdraws its route, and suspends
the actor of a boot that its record names by Substrate's activation uid,
as for a supervisor instance that failed (the next section).
Nothing restarts the child before the next start: `stop`, then `start`.

After a `ResumeActor` that returned Ok, a report that comes before the end
of the start fails that start with `FailedPrecondition`, and the error
carries the report. The driver then owes the revert of the boot that
the resume of that start made, and of no other boot of the actor. After a
`ResumeActor` that failed, the error is the one of that call, and the
driver sends no revert. When the driver has the report at its check after
a failed resume, the error names it, with `; an agent reported: <report>`
after its text. The error of a start whose resume returned Ok says what
became of that boot:

- `actor <name> had no child in a container, and that boot is over; an
  agent reported: <report>`: the driver owes no revert after its first
  try. Substrate took the call, or a read shows that the boot is over.
- `actor <name> runs with no child in a container; an agent reported:
  <report>; the driver did not revert it, and tries again`: the record has
  the revert as a call that the driver owes, and a task sends it again
  after a wait that doubles from 1 s to 60 s. An explicit stop and the
  launch of a later start end that debt.
- `actor <name> runs with no child in a container; an agent reported:
  <report>; the driver reverts no boot: <why>`: the driver sends no
  revert, for example when the answer of the resume names no boot.
  `stop`, then `start`, makes a new boot.

The usual reports: `the child ended (<status>)` with the child's own
reason in the lines before it, and `the start of [...]: No such file or
directory` for a path that the image lacks.

### The supervisor of a sandbox

The supervisor of a sandbox is an instance in a member of the pool, so its
lines are in the log of that member
(`kubectl -n openshell-supervisor logs -l app=openshell-supervisor --prefix`
reads both members) and not in the worker pod log. The driver reads what
the pool says about the instance of each boot once a second. When the
instance failed, the gateway shows the sandbox as Error: with OpenShell's
reason `WorkspaceValidationFailed` for a working directory that the
workload cannot use, otherwise with `SupervisorFailed`. When each reading
for 30 s says that the instance is absent, the text is `the supervisor
pool does not host the sandbox`. The driver then ends the launch of the
boot, withdraws its route, and suspends the actor of a boot that its
record names by Substrate's activation uid. The driver log has `the driver
owes no call for the failed boot` after that. A suspend that fails goes
again, after a wait that doubles from 1 s to 60 s. Nothing starts the
instance again before the next start: `stop`, then `start`. A route with
no owner in the pool gives no absent reading, and starts the 30 s again
([`docs/shortcomings.md`](docs/shortcomings.md), Lifecycle 13).

An instance that exited gives the platform event `InstanceExited` with its
exit code, and the driver changes no record. The driver reports an actor
that runs with no matching launch of its boot as not ready, with the
reason `NoLaunch`. OpenShell normally shows Error then: `stop`, then
`start`.

OpenShell refuses an `exec` in a sandbox that is not Ready, and the
refusal names the phase of the sandbox. For a sandbox in Completed it is
`sandbox '<name>' is not ready (phase: Completed); wait for it to reach
Ready state`. A `start` boots a sandbox in Completed again
([`docs/shortcomings.md`](docs/shortcomings.md), Lifecycle 15).

A member logs `gateway accepted the supervisor host` when the gateway
took its session, and `gateway-up.sh` waits for that line of each member. A
member needs
the token of the running gateway for it. The gateway patches the token into
the Secret `openshell-supervisor-token`, and tries a write that failed
again after 5 s. The error of a write names its cause: the Secret does not
exist, or the Role of the gateway lacks the verb `patch` on it.

### DNS

The sandbox answers the workload's DNS at `127.0.0.53` and its broker refuses
any other nameserver. Substrate writes the actor gateway into
`/etc/resolv.conf` of the container, so the agent replaces the file with
`nameserver 127.0.0.53` at each start of the container, while it is root.
The agent itself asks Substrate's resolver at `169.254.17.1` for the
driver's address and for the front's address. A member dials the hosts
that a policy allows, and the NetworkPolicy `supervisor-egress` lets a
member reach the DNS of the cluster for their names.

### Where the output is

The worker pod forwards actor logs, each line labelled with the actor and
container; `kubectl-ate logs actor <name> -a <atespace>` filters them, and
`gateway-test.sh` prints the matching lines when a step fails. The name of
an actor is the id of its sandbox, and not the name of the sandbox. The
`openshell` line needs the port-forward and the two variables of step 3:

```sh
ATESPACE=ate-openshell-microvm
id=$(openshell sandbox get alice -o json | grep -v 'TLS certificate verification' | jq -r .id)
kubectl-ate logs actor "$id" -a "$ATESPACE"
pod=$(kubectl-ate get actors -a "$ATESPACE" "$id" -o json | jq -r '.status.workerAssignment.workerPod // empty')
kubectl logs -n "$ATESPACE" "$pod" | grep -i openshell          # the worker pod of a running sandbox
kubectl logs -n "${ATESPACE}" deploy/openshell-gateway            # the gateway and the driver
kubectl logs -n openshell-supervisor -l app=openshell-supervisor --prefix  # the members
kubectl logs -n openshell-supervisor -l app=openshell-front --prefix       # the fronts
```

The driver keeps one record for each sandbox in the gateway pod, under
`sandboxes/` of its state directory (`/var/lib/openshell-driver` in the
harness). A record holds no secret.

---

## Known gaps

[`docs/shortcomings.md`](docs/shortcomings.md) lists what the driver, the
agent, the front and the harness do not do, and which of it needs a change
in OpenShell or Substrate. The ones that matter most: nothing keeps the
memory of a workload, each create and each start is a cold boot, a member
of the pool is one trust domain for all the sandboxes that it supervises,
and no test ends a member or a front.

[`docs/handoff.md`](docs/handoff.md#open-work-in-order) has the open work
in order.

## License

Apache-2.0. See [LICENSE](LICENSE).
