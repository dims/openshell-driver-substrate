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

The driver has one mode: shared supervisors. No setting selects another
mode. OpenShell documents the supervisor pool as
[(Experimental) Multi-tenant supervisor](https://github.com/ai-openshell/openshell/blob/2b9b535669d7348d109ca3193a8114eb30d53435/docs/kubernetes/high-availability.mdx).

Start here: [`docs/handoff.md`](docs/handoff.md) has the reading order, the
words of these docs and the open work.

| Document | Its job |
|---|---|
| This README | What this is, how the parts fit together, the layout, the pins and the commands of a run |
| [`docs/architecture.md`](docs/architecture.md) | How it works: each component, the record of the driver, the lifecycle, the sequences, the network policies and the credentials |
| [`docs/shortcomings.md`](docs/shortcomings.md) | What does not work, what is not tested and what a user loses, by number. What needs a change in OpenShell or in Substrate |
| [`docs/handoff.md`](docs/handoff.md) | For the next owner: the words, a first run, the branches, what is proven and the open work in order |
| [`docs/walkthrough.md`](docs/walkthrough.md) | A run on a new host, step by step: what each script makes, a sandbox by hand, the tests and the teardown |
| [`docs/debugging.md`](docs/debugging.md) | Where the output is, the lines of a boot that does not get Ready, and the gates of the scripts |
| [`docs/development.md`](docs/development.md) | The build and the tests of CI, the golden files, and a move of a pin |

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
docs/                     the other documents of the table above, and the pictures in img/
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

## Pins

| Pin | Value | Where it is set |
|---|---|---|
| OpenShell | Release `v0.1.12`, commit `2b9b53566` | The `rev` of each OpenShell crate in `Cargo.toml` and `gateway/Cargo.toml` |
| Substrate | Commit `58e8ad21e` | `substrate.rev` |
| Toolchain | Rust 1.95 or later. Go and kind at the versions that Substrate pins | `rust-version` in each `Cargo.toml`. `GO_VERSION` and `KIND_VERSION` of `prep-host.sh` |

[`docs/development.md`](docs/development.md) has the build, the tests of CI
and the steps of a move of a pin.

## A run on a new host

The harness is made for Ubuntu 24.04 on amd64 or arm64. The host needs
`/dev/kvm`, 16 GB of RAM and about 30 GB of free disk. Run the commands in
one root shell (`sudo -i`). No step needs a credential. The comment beside
each script shows the end of a pass:

```sh
git clone https://github.com/dims/openshell-driver-substrate.git
cd openshell-driver-substrate
harness/scripts/prep-host.sh        # step 0: == <time> done
harness/scripts/kind-up.sh          # step 1: workers: 2 active, then == <time> done
export PATH=${WORK:-$HOME/openshell-substrate}/bin:$PATH
examples/helpdesk/build.sh          # step 2: SANDBOX_IMAGE=<image>
harness/scripts/gateway-up.sh       # step 3: a last line that starts with front openshell-front.
harness/scripts/gateway-test.sh     # step 4: GATEWAY_TEST_EXIT=0
```

[`docs/walkthrough.md`](docs/walkthrough.md) has each step: what it needs,
what it makes, the variables, a sandbox by hand, the other tests, OpenShell's
conformance tests and the teardown. When a step fails, read
[`docs/debugging.md`](docs/debugging.md).

## Known gaps

[`docs/shortcomings.md`](docs/shortcomings.md) lists what does not work
and what is not tested, by number. The largest gaps: nothing keeps the
memory of a workload, a member is one trust domain for its sandboxes, and
CI runs no cluster.
[`docs/handoff.md`](docs/handoff.md#open-work-in-order) has the open work in order.

## License

Apache-2.0. See [LICENSE](LICENSE).
