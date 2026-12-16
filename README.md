# openshell-driver-substrate

This repository has a compute driver that runs each sandbox of
[OpenShell](https://github.com/ai-openshell/openshell) as one microVM actor
of [Agent Substrate](https://github.com/agent-substrate/substrate). It also
has the harness that reproduces a working run on one host.

The driver is linked into the gateway binary that `gateway/` builds. An
actor has one container with the workload, OpenShell's `openshell-sandbox`
and the agent (`agent/`). The supervisor of a sandbox is an instance in a
member of OpenShell's supervisor pool, outside the actor. The connection
from `openshell-sandbox` to that instance goes through the relay of the
agent, Substrate's egress and a front (`front/`). Nothing in OpenShell or
in Substrate is patched.

The earlier mode of the driver, with a supervisor in each actor, is the git
tag `dedicated-supervisor`.

Start here: [`docs/handoff.md`](docs/handoff.md) has the reading order, the
words of these docs and the open work.

| Document | Its job |
|---|---|
| This README | What this is, the layout, build and test, a run on a new host, and debugging |
| [`docs/architecture.md`](docs/architecture.md) | How it works: each component, the record of the driver, the lifecycle, the sequences, the network policies and the credentials |
| [`docs/shortcomings.md`](docs/shortcomings.md) | What does not work, what is not tested and what a user loses, by number. What needs a change in OpenShell or in Substrate |
| [`docs/handoff.md`](docs/handoff.md) | For the next owner: the words, a first run, the branches, what is proven and the open work in order |

## How it fits together

![The parts: one actor with openshell-sandbox and the agent, Substrate's egress, the gateway pod with the driver, the fronts, the members with the Secret of the supervisor token, and the hosts that a policy allows. The numbers give the order of a boot: 1 the launch, 2 the tunnel.](docs/img/overview.svg)

| Part | What it is |
|---|---|
| Gateway pod | OpenShell's gateway with the driver linked in, as one process. It serves the users and the members (port 17670), the agents (port 17790) and the fronts (port 8444) |
| Actor | One microVM with one container, `sandbox`: the agent, `openshell-sandbox` and the workload |
| `atenet-egress` | Substrate's egress, the only way out of an actor. An actor has two rules: one for the driver and one for the front |
| Front | `openshell-front`, a TLS server between the actors and the members |
| Member | Stock `openshell-supervisor --mode=shared`. It has the instance of each sandbox that it supervises. It mounts the Secret `openshell-supervisor-token`, where the gateway writes the supervisor token |

Each create and each start is a boot. Arrow 1 of the picture is step 4 of
this list, and arrow 2 is step 7. [Words](docs/handoff.md#words) has the
meaning of launch, manifest, route, owner and record:

1. The gateway calls the driver in process. For a create, the driver makes
   the template, the actor and the two egress rules of the actor.
2. The driver calls Substrate's `ResumeActor`, and Substrate boots the
   microVM on a worker.
3. The agent is the first process of the container. It drops from root to
   the uid and gid of the workload.
4. The agent asks the driver for its manifest (`POST /v1/agent`) through the
   egress, which puts the JWT of the actor on the request.
5. The driver signs a client certificate for the relay and writes the
   launch to the record. It registers the sandbox with the pool under a
   route, and answers the agent.
6. The agent starts the relay, writes the files of the manifest and starts
   `openshell-sandbox`, which dials the relay.
7. The relay dials a front through the egress. The front asks the driver
   (`POST /v1/admit`) and joins the connection to the owner of the route.

The gateway shows the sandbox as Ready when its supervisor has a session.
[`docs/architecture.md`](docs/architecture.md) has the rest, with
[the driver](docs/architecture.md#the-driver), [the sequences](docs/architecture.md#sequences),
[the network policies](docs/architecture.md#network-policies) and [the credentials](docs/architecture.md#credentials).

This table says what a gateway user gets and loses. The full list is in
[`docs/shortcomings.md`](docs/shortcomings.md#what-a-gateway-user-loses):

| Topic | Gets | Loses |
|---|---|---|
| Commands | `openshell sandbox create`, `exec`, `stop`, `start` and `delete`, `openshell logs`, and a file in and out | `openshell sandbox suspend`: the gateway refuses it |
| A stop and a start | The changes that the container made to its root file system | The memory of the workload. Each start is a boot with a new workload |
| The image | The image that the request names, by digest, with no file of OpenShell in it | The `USER` of the image. The workload has the uid and gid of the driver's configuration |
| The size | CPU and memory limits, which size the microVM | GPUs, user namespaces and resource requests |
| The network | The policy of the sandbox, which a member applies | A Substrate limit or log for its connections. They leave from the member |
| Isolation | One microVM for each sandbox | A supervisor of its own. One member supervises many sandboxes |

## Layout

```text
src/                      the driver: OpenShell's ComputeDriver calls as Substrate calls
src/driver/sequences/     tests of those calls against a Substrate in memory (src/fake.rs)
src/golden/               the template, the egress rules and the launch as text, which a test compares
gateway/                  the gateway binary openshell-gateway-substrate, with the driver linked in
wire/                     the messages between the driver and the agent
agent/                    the agent with its relay, and the Dockerfile of its image
front/                    the front, openshell-front, and in contract/ the bodies of its two calls on the driver
build.rs, substrate.rev   the Substrate client, generated from the proto at the pinned commit
docs/                     architecture.md, shortcomings.md, handoff.md and the pictures in img/
examples/helpdesk/        an example workload: its image, its policy and an optional model
harness/gateway/          the gateway pod, the members and the fronts: manifests, configuration files, Dockerfiles
harness/manifests/        the worker pool
harness/conformance/      the image and the NetworkPolicy for OpenShell's conformance suite
harness/scripts/          the scripts of the walkthrough (the head of each one says what it does)
  prep-host.sh, kind-up.sh, gateway-up.sh, front-up.sh                   steps 0, 1 and 3
  gateway-test.sh, soak.sh, pool-test.sh, image-test.sh, exit-test.sh    step 4
  conformance.sh                                                         step 5
  client-config.sh        a configuration home for the openshell CLI
  rerun-all.sh            the teardown, then steps 1 to 4
.github/workflows/ci.yml  CI
```

## Build and test

| Pin | Value | Where it is set |
|---|---|---|
| OpenShell | Release `v0.1.12`, commit `2b9b53566` | The `rev` of each OpenShell crate in `Cargo.toml` and `gateway/Cargo.toml` |
| Substrate | Commit `58e8ad21e` | `substrate.rev` |
| Toolchain | Rust 1.95 or later. Go and kind at the versions that Substrate pins | `rust-version` in each `Cargo.toml`. `GO_VERSION` and `KIND_VERSION` of `prep-host.sh` |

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

To move the Substrate pin, write the commit to `substrate.rev`, to the table
above, and to each link that names it in this file and in
`docs/architecture.md`. A move of the OpenShell pin changes each `rev` and
three of the four lock files: `front/Cargo.lock` has the versions of
`gateway/Cargo.lock` for each crate that is in both.
[`docs/handoff.md`](docs/handoff.md#open-work-in-order) has the steps. These
places follow OpenShell's types by hand:

| Place | What it follows |
|---|---|
| `src/plan.rs` | It builds OpenShell's `BoundaryConfig` and `SandboxRuntimeDescriptor`, and reads `SandboxLaunchAuthentication` |
| `src/golden/launch.txt` | The manifest of the agent and the registration for the pool, as text |
| `front/src/preface.rs` | OpenShell's routing preface, byte for byte |
| `harness/conformance/Dockerfile` | The content of OpenShell's test image, with its Python version |

## Reproducing a working run

Run each step in one root shell (`sudo -i`), from the root of this
repository. Each clone, pull and download is public, so no step needs a
credential. Most scripts print a line that starts with `FAILED:` when one of
their checks fails. `prep-host.sh` and the build scripts stop at the first
command that fails. The head of most scripts lists its variables. A run
changes these most:

| Variable | Default | Meaning |
|---|---|---|
| `WORK` | `$HOME/openshell-substrate` | The directory of the clones, `bin/`, `logs/`, the keys and the CAs |
| `ATESPACE` | `ate-openshell-microvm` | The atespace, which is also the namespace of the gateway pod |
| `POOL_REPLICAS`, `WORKER_MEMORY` | 2 and `2Gi` in a new worker pool | The count of workers, and the memory of one worker in whole gibibytes |
| `OPENSHELL_VERSION` | The pinned commit | The tag of OpenShell's images and the version of the CLI: the pinned commit, or its release version with no `v` (`0.1.12`) |
| `WITH_MODEL` | Not set | `1` sends the chats of `gateway-test.sh` to the model of `examples/helpdesk/model-up.sh` |

### 0. A host

The harness is made for Ubuntu 24.04 on amd64 or arm64. The host needs `/dev/kvm`
([Substrate's notes](https://github.com/agent-substrate/substrate/blob/58e8ad21e910d72ab620ece28ee9721487d00ac4/docs/dev/microvm-local.md)).
A host that is a VM needs nested virtualization. Steps 1 to 4 need 16 GB of
RAM and about 30 GB of free disk. Step 5 and the model of `WITH_MODEL=1`
need 32 GB of RAM.

```sh
ls -l /dev/kvm                    # must exist: each worker boots a microVM
git clone https://github.com/dims/openshell-driver-substrate.git   # a host with no git: apt-get install -y git
cd openshell-driver-substrate     # each later command runs from here
harness/scripts/prep-host.sh
```

A pass ends with `== <time> done`. The script installs the build packages,
Docker, Go, kind, kubectl and Rust, and sets two inotify limits for kind.

A host firewall can cause two faults. When it drops forwarded traffic,
`kind-up.sh` fails with `the kind node has no egress`. `iptables -S FORWARD`
shows the rule that drops. Write rules that accept the traffic of the kind
bridge in that chain into a script, and set `POST_KIND_HOOK` to its path:
`kind-up.sh` runs it after the cluster exists. The third rule below shows
how to name the bridge. When the `INPUT` chain of the firewall accepts the
interfaces of the host only, kind makes no cluster. Then add the first two
rules before step 1, and the third rule before step 5:

```sh
# Not for a host whose `iptables -S INPUT` shows only `-P INPUT ACCEPT`.
iptables -I INPUT -i docker0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
iptables -I INPUT -i br-+ -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
# After step 1, because the Docker network `kind` must exist:
iptables -I INPUT -i "br-$(docker network inspect kind -f '{{.Id}}' | cut -c1-12)" -p tcp --dport 1024:65535 -j ACCEPT
```

### 1. Substrate on kind

```sh
harness/scripts/kind-up.sh
export PATH=${WORK:-$HOME/openshell-substrate}/bin:$PATH
```

A pass ends with `workers: 2 active`, then `== <time> done`. A first run
takes about nine minutes. The install prints nothing for most of that
time, and its progress is in `$WORK/logs/install.log`. Set that `PATH` in
each new shell: the directory has `kubectl-ate`, and step 3 adds the
`openshell` CLI. The script needs `/dev/kvm` and OpenSSL 3.

| The script makes | Where |
|---|---|
| The Substrate clone at the pin, and `kubectl-ate` | `$WORK/substrate`, `$WORK/bin` |
| A kind cluster with one node and a registry, and Substrate with the microVM class | The registry is at `localhost:5001`, and Substrate is in the namespace `ate-system` |
| The launch CA, with the public roots beside it. Substrate's egress verifies each `https` origin against them | `$WORK/egress-roots`, the ConfigMap `openshell-egress-roots` |
| The worker pool `openshell-microvm` with two workers, and the atespace | The namespace `ate-openshell-microvm` |

A rerun skips what exists, and sets the worker pool to `POOL_REPLICAS` and
`WORKER_MEMORY` when they are set. A change of `WORKER_MEMORY` replaces the
workers. A rerun fails on a cluster that has the install of another
Substrate commit: delete the cluster first.
`kubectl-ate` prints `Warning: no --token-file given` in each step,
because the harness acts as the shared identity of the install.

### 2. Build the example

```sh
examples/helpdesk/build.sh
```

A pass ends with the line `SANDBOX_IMAGE=<registry>/helpdesk-sandbox:dev@sha256:<digest>`.
The script needs Docker and Go. It builds the image of
[`examples/helpdesk`](examples/helpdesk/README.md), pushes it to the
registry and writes that line to `out/helpdesk.env`.

### 3. The gateway and the driver

```sh
harness/scripts/gateway-up.sh
```

A pass ends with a line `gateway https://…`, a line `front pod …` for each
front, and a last line that starts with `front openshell-front.`. The
script needs steps 1 and 2. A first run is the longest step: it builds the
`openshell` CLI, the gateway and the front, with the logs in
`$WORK/gateway/cli-build.log` and `$WORK/gateway/gateway-build.log`.

![What the harness builds: on the host, kubectl-ate, the openshell CLI and a registry at localhost:5001. In a kind cluster with one node: the namespace ate-system with Substrate, the atespace ate-openshell-microvm with the gateway pod and the worker pods, and the namespace openshell-supervisor with 2 fronts, 2 members and the Secret openshell-supervisor-token.](docs/img/harness.svg)

| The script makes | Where |
|---|---|
| The images of the gateway, the agent and the front, and a mirror of OpenShell's `supervisor` and `sandbox` images for this platform. The `openshell` CLI, when `PATH` has none. The keys, the CAs and the certificates | The registry, `$WORK/bin`, `$WORK/gateway/pki` |
| The Deployment `openshell-gateway` with one pod, the Services `openshell-gateway` (17670) and `openshell-driver` (17790 for the agents, 8444 for the fronts), and the NetworkPolicy `openshell-gateway` | The atespace |
| The Deployments `openshell-supervisor` (two members) and `openshell-front` (two fronts), the Service `openshell-front` (8443), the Secret `openshell-supervisor-token` and six NetworkPolicies | The namespace `openshell-supervisor` |

The script waits until each member logged `gateway accepted the supervisor
host` and each front has an answer of the driver. Run the script again after
a change to the driver, the agent, the front or the image of step 2. The
gateway pod restarts then, and its database and the records of the driver
stay on volumes. Give each run the same `OPENSHELL_VERSION`. The
configuration file of the driver is `harness/gateway/driver.toml.tmpl`, and
`src/config.rs` says what each key is.

Then make a sandbox by hand, with a port-forward to the gateway:

```sh
kubectl -n ate-openshell-microvm port-forward svc/openshell-gateway 17670:17670 &
export OPENSHELL_GATEWAY_ENDPOINT=https://127.0.0.1:17670 OPENSHELL_GATEWAY_INSECURE=true
. out/helpdesk.env
MODEL_HOST=ollama.ate-openshell-microvm.svc.cluster.local MODEL_PORT=11434 harness/scripts/render.sh examples/helpdesk/data.yaml.tmpl > out/policy.yaml
openshell sandbox create --name alice --from "$SANDBOX_IMAGE" --policy out/policy.yaml --detach -- python3 /opt/helpdesk/agent.py
openshell sandbox get alice            # repeat until it shows Ready; gateway-test.sh waits up to 180 s
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py chat "my database is timing out"
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py status      # "turns": 1
openshell logs alice
openshell sandbox stop alice           # Substrate takes a snapshot, and the worker is free
openshell sandbox start alice          # a boot with a new workload
openshell sandbox delete alice
```

- Each `openshell` command warns that TLS certificate verification is
  disabled. A tool that must verify the gateway needs the configuration home
  of `harness/scripts/client-config.sh`, and no `OPENSHELL_*` variable: read
  the head of the script.
- The port-forward ends when the gateway pod restarts. Stop it before
  step 4 (`kill %1`): the test scripts open their own on the same port.
- [`examples/helpdesk/README.md`](examples/helpdesk/README.md) has the policy, the model and the faults of the example.

### 4. The lifecycle test

```sh
harness/scripts/gateway-test.sh
harness/scripts/soak.sh 10
harness/scripts/pool-test.sh
harness/scripts/image-test.sh
harness/scripts/exit-test.sh
```

| Script | What it checks | Last line of a pass |
|---|---|---|
| `gateway-test.sh` | Two sandboxes through the gateway, in the order below. It needs two free workers, and takes about 5 minutes | `GATEWAY_TEST_EXIT=0` |
| `soak.sh 10` | `gateway-test.sh` ten times. It stops at the first failure | `SOAK_PASS 10 of 10; logs in <directory>` |
| `pool-test.sh` | Two more creates than workers: each refused create leaves no actor and no record. A start waits for a worker with room, and fails after 120 s with none. It needs an atespace with no actor | `POOL_TEST_EXIT=0` |
| `image-test.sh` | Four images: directories of uid 1000, a `WORKDIR`, a `WORKDIR` of root (Error, `WorkspaceValidationFailed`), and a file at `/sandbox` (the create fails). It needs an atespace with no actor | `IMAGE_TEST_EXIT=0` |
| `exit-test.sh` | The end of the main process. With `never`, exit 0 gives Completed and exit 3 gives Error. With `on-failure` after exit 3, and with `always`, a new boot follows. It needs an atespace with no actor | `EXIT_TEST_EXIT=0` |

| # | `gateway-test.sh` checks, in this order |
|---|---|
| 1 | A create to Ready, with each sandbox on a worker of its own |
| 2 | The two egress rules of an actor, the certificate of the driver's endpoint, and the two ports of the driver |
| 3 | The route of each boot: the driver calls it live, with an owner and an epoch. After a later boot, the earlier route is gone |
| 4 | An `exec` with its exit code, the logs, and a file in and out |
| 5 | The template and the workload: one container `sandbox`, the uid and gid of the workload, `NoNewPrivs`, no capability, and no read of the environment of the agent |
| 6 | The egress allow-list of the policy, a chat, and a suspend, which the gateway refuses |
| 7 | A stop and a start: a file under `/sandbox` stays, and the workload is a new one |
| 8 | Behind a stop: a Substrate-side resume, which fails and gives Stopped with the reason `ActorCrashed`, and a restart of the gateway pod |
| 9 | A Substrate-side suspend, which the gateway shows as Stopped. The second sandbox, which no step touched, is Ready with the route of its create |
| 10 | The delete of a worker pod: Error for its sandbox, then a stop and a start. Then a delete: no sandbox, no actor, no record, and each route is gone |

`harness/scripts/rerun-all.sh` does the teardown below, then steps 1 to 4
with `gateway-test.sh`, `soak.sh` and `exit-test.sh`. Its last line is
`RERUN_PASS` or `RERUN_FAIL <step>`. This is the teardown.
[Harness and portability 11](docs/shortcomings.md#harness-and-portability)
says what it leaves on the host:

```sh
kind delete cluster && docker rm -f -v kind-registry && rm -rf "${WORK:-$HOME/openshell-substrate}" out
```

### 5. OpenShell's conformance tests

```sh
POOL_REPLICAS=5 harness/scripts/kind-up.sh    # step 1 again: it sets the worker pool to five workers
harness/conformance/build.sh                  # the image that the tests start their sandboxes from
harness/scripts/gateway-up.sh                 # step 3 again: that image is the default image
harness/scripts/conformance.sh
```

A pass ends with `CONFORMANCE_EXIT=0`: 95 tests, 0 failed, 0 skipped. The
suite takes about 30 to 35 minutes. The step needs 32 GB of RAM and the
default `OPENSHELL_VERSION`.

- `CONFORMANCE_EXIT=1` says that a test failed. `CONFORMANCE_EXIT=2` says
  that tests did not run, or that the script has no proof of its cleanup.
- The report is `$WORK/logs/conformance/<time>/junit.xml`, beside `run.log`.
- An argument is a filter: `harness/scripts/conformance.sh smoke::`.
- Many tests start a server on the host, and a member dials it as
  `host.openshell.internal`. For the time of its run the script adds the
  NetworkPolicy `supervisor-to-test-host`, and checks that path first.
- `harness/conformance/unsupported.txt` names the tests to skip: none.

## Debugging

### Where the output is

The name of an actor is the id of its sandbox. The `openshell` line needs
the port-forward and the two variables of step 3:

```sh
ATESPACE=ate-openshell-microvm
id=$(openshell sandbox get alice -o json | grep -v 'TLS certificate verification' | jq -r .id)
kubectl-ate logs actor "$id" -a "$ATESPACE"            # the agent, its relay and openshell-sandbox
kubectl -n "$ATESPACE" logs deploy/openshell-gateway   # the gateway and the driver
kubectl -n openshell-supervisor logs -l app=openshell-supervisor --prefix --tail=-1   # the members, with their instances
kubectl -n openshell-supervisor logs -l app=openshell-front --prefix --tail=-1        # the fronts
kubectl -n "$ATESPACE" exec deploy/openshell-gateway -c gateway -- cat "/var/lib/openshell-driver/sandboxes/$id.json"   # the record
kubectl-ate get actors -a "$ATESPACE"; kubectl-ate get workers
kubectl-ate get egress-policy "$id" -a "$ATESPACE" -o json
```

The agent writes its lines as `agent:`, and its relay as `agent: relay:`. A
front writes one line for each event: `t=<seconds> event=<name> key=value`.
The record has the launch of the boot and the cause. `kind-up.sh`,
`soak.sh`, `conformance.sh` and `rerun-all.sh` write logs to `$WORK/logs`,
and the builds of `gateway-up.sh` to `$WORK/gateway`. Each other script
writes to the terminal only.

### A boot that does not get Ready

| Part | Lines | Meaning |
|---|---|---|
| The agent | `the lookup of <host> at <resolver>`, `the request to <host>:<port>`, `<host>:<port> answered <status>` | The question for the manifest failed. The agent asks again after 1 s, and stops after a `409` |
| The agent | `generation <id>: process <pid>`, then `the child ended (<status>)` | `openshell-sandbox` started and then ended, for example at a check of its `qualify_runtime()`. Its own lines come before |
| The driver | `agent request with a token that is refused`, `request in no box of an agent`, `request of an agent of another actor` | The driver refused the question of an agent |
| The driver | `launch`, `launch result`, `manifest of a launch handed out` | The launch of a boot, and the answer to its agent |
| The driver | A start error: `the supervisor pool did not take the sandbox: <cause>`, or `actor <name> runs, and its agent did not take the launch of this start` | The pool refused the registration, or no agent asked for the launch |
| The relay | `relay: c<n> upstream failed in dns`, `tcp` or `tls` | The relay did not reach a front through the egress |
| The front | `event=refused` with `reason=<reason>` | A connection got no member. The next table has the reasons |
| The front | `event=tls_failed` with `cause=<text>` | The TLS handshake of a relay with the front failed |
| The member | No line `gateway accepted the supervisor host` | The member has no session with the gateway. The gateway log has the error of its write to the Secret of the supervisor token |

| `reason` | Meaning |
|---|---|
| `bad_preface` | The bytes after the handshake are not OpenShell's routing preface |
| `limit`, `deadline` | The front has too many handshakes or opens in progress (`scope=` says which limit), or the open did not end in the time of `--open-deadline-ms` (`step=` names the step) |
| `admit_403:<reason>`, `admit_error` | The driver refused the route for this certificate and says why, or gave no answer that the front can use |
| `dial_error` | The front did not reach the member at the address of the driver's answer |
| `member_port` | That address has another port than `--member-port`, so the front does not dial it |
| `member_unknown`, `member_error` | The member does not have the route, or gave no reply that the front can read |
| `redirect_denied` | A member named another member for the route, and the driver did not name that address, or the front dialed two members already |
| `retired`, `term`, `shutdown` | The driver called the route gone, the driver named a greater epoch for the route, or the front shuts down |
| `client_error` | The front could not write its accept to the client |

### The supervisor of a sandbox

The supervisor of a sandbox is an instance in a member, so its lines are
in the log of that member. The driver reads the state of each instance one
time each second.

| What the gateway shows | Why |
|---|---|
| Error, `WorkspaceValidationFailed` | The workload cannot use the working directory of the image |
| Error, `SupervisorFailed`, with the text `the supervisor of the sandbox failed` | The instance failed. The log of its member has the text of the failure |
| Error, `SupervisorFailed`, with the text `the supervisor pool does not host the sandbox` | No member had the instance for 30 s |
| Error, `NoChild` | `openshell-sandbox` ended or did not start, and the agent reported it |
| Error, `NoLaunch` | The actor runs with no launch of its boot. Stop the sandbox, then start it |
| The event `InstanceExited` | The instance exited. The driver changes no record |

After a failed instance the driver withdraws the route and suspends the
actor ([Lifecycle 4](docs/shortcomings.md#lifecycle) has the exception).
Nothing starts the instance again: stop the sandbox, then start it. The
actor of a sandbox whose main process ended runs on, and holds its worker
until a stop or a delete ([Lifecycle 13](docs/shortcomings.md#lifecycle)).
OpenShell refuses an `exec` in such a sandbox.

### DNS

The workload asks `127.0.0.53`. The agent writes that address to
`/etc/resolv.conf` at each start of the container: check it with
`openshell sandbox exec alice -- cat /etc/resolv.conf`. The agent asks
Substrate's resolver at `169.254.17.1` for the driver and for the front.
A failure shows as `the lookup of <host>` or `upstream failed in dns`.
The NetworkPolicy `supervisor-egress` lets a member ask the DNS of the cluster.

### The gates of the scripts

| Message after `FAILED:` | What to do |
|---|---|
| `the kind node has no egress` | Open the host firewall (step 0) |
| `this checkout is <commit>: kind delete cluster to reinstall` | Delete the cluster and the registry, as the teardown of step 4 does. Then run steps 1 to 3 again: the images of step 2 were in that registry |
| `no image for a sandbox that names none` | Run `examples/helpdesk/build.sh` or `harness/conformance/build.sh` |
| `OPENSHELL_VERSION=<value> is not the commit <commit> that Cargo.toml pins` | Leave `OPENSHELL_VERSION` unset |
| `the gateway's default image is not <image>` | Run `gateway-up.sh` after `harness/conformance/build.sh` |
| `a sandbox does not reach this host as host.openshell.internal` | Add the third firewall rule of step 0 |
| `the <CA> in <file> ends within two days` | Delete the cluster, `$WORK/gateway/pki` and `$WORK/egress-roots`. Then run steps 1 and 3 |

## Known gaps

[`docs/shortcomings.md`](docs/shortcomings.md) lists what does not work
and what is not tested, by number. The largest gaps: nothing keeps the
memory of a workload, a member is one trust domain for its sandboxes, and
CI runs no cluster.
[`docs/handoff.md`](docs/handoff.md#open-work-in-order) has the open work in order.

## License

Apache-2.0. See [LICENSE](LICENSE).
