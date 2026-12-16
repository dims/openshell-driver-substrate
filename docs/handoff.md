# Handoff

This page is for the person who takes over this work, with this repository
as the only source. It gives the reading order, the words, a first run,
what is proven, and the open work in order.

## Start here

1. Read the first screen of the [README](../README.md). Then read "In one
   paragraph" and "The big picture" of [architecture.md](architecture.md).
2. Read [Words](#words). The docs use each word in one sense.
3. Get a host and do [a first run](#a-first-run). It needs no credential.
4. Read "What a gateway user loses" and "What to fix first" of
   [shortcomings.md](shortcomings.md).
5. Take the first item of [Open work](#open-work-in-order).

Each document has one job:

| Document | Read it for |
|---|---|
| [README](../README.md) | What this is, how the parts fit together, the layout and the pins |
| [architecture.md](architecture.md) | Each component, the record of the driver, the lifecycle, the sequences, the network policies and the credentials |
| [shortcomings.md](shortcomings.md) | What does not work or is not tested, by number, and what needs a change in OpenShell or in Substrate |
| [walkthrough.md](walkthrough.md) | A run on a new host, step by step |
| [debugging.md](debugging.md) | Where the output is, and what a failure means |
| [development.md](development.md) | The build, the tests of CI, and a move of a pin |
| This page | The words, a first run, what is proven, and what to do next |

## Words

| Word | Meaning here |
|---|---|
| Sandbox | OpenShell's unit: a workload under a policy. A user makes one with `openshell sandbox create` |
| Actor | Substrate's unit. One sandbox is one actor, and one actor is one microVM with one container |
| Atespace | Substrate's namespace for actors. The driver uses one, and one atespace has one driver mode |
| Worker | A Substrate pod that hosts actors. With the sizes of the harness, one worker holds one sandbox |
| Worker pool | Substrate's set of workers (`WorkerPool`). A worker pool with no free worker refuses a create |
| Template | Substrate's `ActorTemplate`. The driver builds it in code, and its name is a hash of its content |
| Gateway | OpenShell's server. `gateway/` builds it with this driver linked in |
| Driver | The code of `src/`: OpenShell's `ComputeDriver` calls, turned into Substrate calls |
| Agent | The first process of the container (`agent/`). It asks the driver for its manifest and starts `openshell-sandbox` |
| Root phase | The steps that the agent does as root, before it drops to the uid and gid of the workload |
| Relay | The part of the agent that carries the connection of `openshell-sandbox` out of the actor |
| Supervisor | OpenShell's role that applies the policy of a sandbox, makes its allowed connections and serves `exec`. Here it is an instance in a member |
| Supervisor pool | OpenShell's set of shared supervisors. The gateway hosts it. "The pool" with no other word is this one |
| Member | One pod of the pool: stock `openshell-supervisor` in shared mode. It supervises many sandboxes |
| Supervisor token | The token with which each member dials the gateway. The gateway writes it to the Secret `openshell-supervisor-token` |
| Instance | The supervisor of one sandbox, inside a member |
| Front | The TLS server of `front/` between an actor and the members. An actor never gets a member address |
| Boot | One run of the microVM of an actor. Each create and each start is a new boot with a new workload |
| Activation | Substrate's name for one run of an actor on a worker. Each resume starts one, with a new uid |
| Wakeup probe | Substrate's check of a resume: `GET /healthz` of the agent on port 17902, for 120 s at most. With no 200 in that time the actor is `CRASHED` |
| Generation | The gateway's id for one create or one start. The launch of a boot names it |
| Launch authentication | The signed value that the gateway sends with a create and a start: the credentials of the supervisor for one generation, and the keys that verify them |
| Launch | What the driver makes for one boot: the manifest for the agent and the registration of the sandbox with the pool. A launch has a state: `launching`, `launched`, `stopping`, `retired` |
| Manifest | The part of a launch that the agent gets: the command and the bootstrap file of `openshell-sandbox`, the TLS pair of the boundary, and the settings of the relay with its client certificate. It has no supervisor token |
| Boundary | OpenShell's interface between `openshell-sandbox` and its supervisor. Its connection has a TLS pair of its own for each boot |
| Proxy CA | The CA of one boot, with which its instance answers the TLS connections of the workload. The pool has its key, and the actor does not |
| Route | The name of one boot in the pool. No two boots share a route |
| Owner, epoch | The member that has a route, and a number that grows when the owner changes |
| Record | The driver's file for one sandbox, `<state_dir>/sandboxes/<actor>.json`. It holds no secret |
| Ticket | The launch of a start that is under way, in the memory of the driver |
| Cause | Why a sandbox failed, in the record. A `stop` acknowledges it |
| Watcher, reading | The task of the driver that reads the pool each second for the instance of one boot. A reading is one such read |
| Verdict | The finding of a watcher that the instance of its boot failed, or that no member hosts it. It becomes the cause |
| Turn | The place of a call in the order of one actor (`src/order.rs`): a create, a start, a stop and a delete of one name run one at a time |
| Mark, target | The mark is the entry `stop` of the record, for an explicit stop. Its target is the activation that the stop ends, or a revert |
| Owed call, debt | A `SuspendActor` or a `RevertActor` that the driver must still send for a failed boot (`owes` in the record) |
| Box | A NaCl box: the encryption of the question of an agent and of the manifest, between the key of the agent or of the question and the key of the driver |
| Pair | In a front: the connection of one client, joined to its connection to a member |
| IdP | Substrate's `ate-idp-server`. It publishes the keys that verify the JWT of an actor |
| Launch CA | The CA of the harness that signs the certificate of the driver's endpoint for the agents. Substrate's egress verifies the endpoint with it |
| Pin | The commit of OpenShell (`Cargo.toml`, `gateway/Cargo.toml`) and of Substrate (`substrate.rev`) that the build uses |

## The design in six sentences

1. The gateway calls the driver in process.
2. The driver makes one actor for a sandbox.
3. The actor holds the workload, `openshell-sandbox` and the agent, and no
   supervisor.
4. The supervisor of the sandbox is an instance in a member of the pool,
   outside the actor.
5. The connection from `openshell-sandbox` to its instance goes through the
   relay, Substrate's egress and a front. That path has mutual TLS, and
   OpenShell's own TLS is inside it.
6. The driver keeps a record of each sandbox with the launch of its current
   boot, and at its start it ends each launch that did not finish.

Nothing in OpenShell or in Substrate is patched. The driver has this one
mode, and no setting selects another one.

![The parts: one actor with openshell-sandbox and the agent, Substrate's egress, the gateway pod with the driver, the fronts, the members with the Secret of the supervisor token, and the hosts that a policy allows. The numbers give the order of a boot: 1 the launch, 2 the tunnel.](img/overview.svg)

The numbers give the order of a boot. Each sequence is in
[architecture.md](architecture.md#sequences).

## A first run

Use [the walkthrough](walkthrough.md). The host is Ubuntu 24.04 on amd64 or
arm64 with `/dev/kvm` and about 30 GB of free disk. Steps 1 to 4 need 16 GB
of RAM, and step 5 needs 32 GB. An amd64 VM with nested virtualization
works.

| Step | Command | A pass ends with | Time |
|---|---|---|---|
| 0 | `harness/scripts/prep-host.sh` | `== <time> done` | |
| 1 | `harness/scripts/kind-up.sh` | `workers: 2 active`, then `== <time> done` | about 9 minutes the first time |
| 2 | `examples/helpdesk/build.sh` | a line `SANDBOX_IMAGE=…`, which is also in `out/helpdesk.env` | |
| 3 | `harness/scripts/gateway-up.sh` | a line `gateway https://…`, then a last line that starts with `front openshell-front.` | the longest step: it builds the CLI, the gateway and the front |
| 3 | the `openshell sandbox` commands of the walkthrough | `Ready`, a chat answer, `"turns": 1` | |
| 4 | `harness/scripts/gateway-test.sh` | `GATEWAY_TEST_EXIT=0` | about 5 minutes |
| 4 | `harness/scripts/soak.sh 10` | `SOAK_PASS 10 of 10; logs in <directory>` | 10 times the lifecycle test |
| 4 | `pool-test.sh`, `image-test.sh`, `exit-test.sh` | `POOL_TEST_EXIT=0`, `IMAGE_TEST_EXIT=0`, `EXIT_TEST_EXIT=0` | |
| 5 | the four commands of step 5 of the walkthrough | `CONFORMANCE_EXIT=0`, 95 tests, 0 failed, 0 skipped | about 30 to 35 minutes for the suite |

The scripts build this on the host:

![What the harness builds: on the host, kubectl-ate, the openshell CLI and a registry at localhost:5001. In a kind cluster with one node: the namespace ate-system with Substrate, the atespace ate-openshell-microvm with the gateway pod and the worker pods, and the namespace openshell-supervisor with 2 fronts, 2 members and the Secret openshell-supervisor-token.](img/harness.svg)

`ate-openshell-microvm` is a namespace and also the atespace.

| Script | What it makes |
|---|---|
| `kind-up.sh` | The cluster, the registry, `ate-system`, the worker pool and the atespace. Under `$WORK`: the Substrate clone, `bin/kubectl-ate`, `logs/` and the launch CA |
| `examples/helpdesk/build.sh` | The image of the example, and `out/helpdesk.env` with its digest |
| `gateway-up.sh` | The gateway pod and its two Services, the namespace `openshell-supervisor` with the members, the Secret and the NetworkPolicies, and the images of an actor. Under `$WORK`: `bin/openshell`, and the keys, the CAs and the build logs in `gateway/` |
| `front-up.sh`, which `gateway-up.sh` runs last | The fronts, their Service and two of the NetworkPolicies |

When a step fails, read [debugging.md](debugging.md) first.
[Where the output is](debugging.md#where-the-output-is) names each log.
These faults cost the most time:

- **A host firewall.** [Step 0](walkthrough.md#0-a-host) of the walkthrough
  has the two cases.
- **A cluster of an earlier run or of other work.** `kind-up.sh` refuses a
  cluster that has another Substrate commit. Delete the cluster and the
  registry, as the teardown line of step 4 does. Then run steps 1 to 3
  again.
- **`OPENSHELL_VERSION` that changes between two runs of `gateway-up.sh`.**
  Leave it unset.
- **The conformance suite on a worker pool of two.** It needs five
  (`POOL_REPLICAS=5`).

## Branches and tags

| Name | What it is |
|---|---|
| `main` | The driver with shared supervisors only. OpenShell `v0.1.12`, Substrate at the commit in `substrate.rev` |
| `sss-edge-trial` | A trial of the same driver against OpenShell `main` at `d8707611f`. Not for a merge. Its commit `15bf792` shows what a move of the pin touches |
| Tag `dedicated-supervisor` | The last commit of the earlier mode, with a supervisor in each actor |
| `openshell-main`, `gvisor-lane` | Branches of the earlier mode. Nothing here needs them |

To go back to the earlier mode, install the tag in a cluster of its own,
with its own atespace and state directory. One atespace has one mode. The
gateway of `main` does not start in an atespace that has an actor of the
earlier mode. The error gives their count and names up to three of them.

## What is proven

Each host got a new cluster for the commit under test, with the harness of
this repository. Several tests ran on one cluster.

| Host | OpenShell `v0.1.12` (`main`) | OpenShell `d8707611f` (`sss-edge-trial`) |
|---|---|---|
| amd64, 4 KiB pages | Conformance 95 of 95, 0 skipped, on two hosts. Soak 20 of 20. `pool-test.sh` and `image-test.sh` pass. `exit-test.sh` last passed before `98615d9` | Conformance 99 of 99, 0 skipped, on two hosts |
| arm64, 4 KiB pages | Conformance 95 of 95, 0 skipped. Soak 5 of 5. `pool-test.sh` and `image-test.sh` pass. `exit-test.sh` last passed before `98615d9` | Conformance 99 of 99, 0 skipped. Soak 5 of 5. `pool-test.sh` and `image-test.sh` pass |
| arm64, 64 KiB pages | Conformance 95 of 95 in two runs. Soak 5 of 5. `pool-test.sh`, `image-test.sh` and `exit-test.sh` pass. These ran at `83e13a671`, before `ad425d3` and `98615d9` | Not run |

`ad425d3` and `98615d9` are the last two commits that change the code of
the driver. Each later commit changes tests, docs, comments, and the
packages that `prep-host.sh` installs.

CI runs the unit tests, fmt, clippy, shellcheck and `py_compile` on each
push to `main` and on each pull request. It runs no cluster.

### Fault and security checks

Sixteen checks ran on clusters beside the tests of the harness. Most have
a control: a changed setup that the check must fail on. The scripts of
these checks are not in this repository (item 2 of the open work), so this
table says what each one did.

- Where the result names no host, the check ran on amd64 and on arm64 with
  4 KiB pages.
- On amd64, N3 to N13 and N15 ran one more time at `98615d9`, with the same
  results and without the member memory kill of N8.
- N1, N2, N14, N16 and each arm64 run are from before that commit.

| # | Check | What it showed | Result |
|---|---|---|---|
| N1 | One sandbox | Ready, an exec with its exit code, a file in and out, a policy allow and deny, a delete. One container. No instance, route or record is left | Pass, amd64 |
| N2 | Idle tunnel | On amd64: 77 idle minutes with 11 renewals of the token, then an exec in 94 ms and 64 MiB each way. On arm64: 72 minutes, 10 renewals, 321 ms. The control: with the write of the supervisor token denied for 20 minutes, the sandbox goes to Error and does not come back by itself | Pass |
| N3 | Egress loss | A rollout of Substrate's egress: each sandbox runs on. A gap of 45 s: 4 of 4 run on. A gap of 70 s or 100 s: each ends in a clean Error | Part, amd64: no hard cut of the egress, and 4 sandboxes, not 16 |
| N4 | Front loss | A delete of the front that carries the connection, a scale and a rollout of the fronts: each sandbox stays live | Pass |
| N5 | Member loss | The owner is killed, leaves, drops its packets, or loses only its stream to the gateway. The route gets a new owner in 1.8 s, 3.1 s, 19.5 s and 16.0 s | Pass |
| N6 | Member rollout | Three rollouts of the members with three sandboxes: each stays live, and the longest stall is 9.0 s against a bound of 30 s | Pass. One run of six missed its check window, and the cause is not known. Not run with 16 sandboxes |
| N7 | Gateway restart and crash | A restart with live sandboxes. A kill after the reply, after a withdrawal, and while a worker is chosen. After the restart and the first two kills: one workload, one route, no orphan. After the last kill: the actor is `CRASHED`, its route is withdrawn, and the worker is free after about 120 s | Pass. After the last kill the gateway keeps a sandbox in Error that it cannot delete |
| N8 | Worker death and memory kills | A deleted worker: Error after 7 s. A worker that the kernel kills for memory: Error after 3 s. The other sandbox is not touched | Part: a member that is killed for memory gives no Error. Another member takes the sandbox (amd64 only, at `83e13a671`) |
| N9 | Supervisor pool at capacity | A member that is full: the next create fails with the pool's text and leaves no actor. The slot is free 0.6 s after a delete | Pass |
| N10 | A member that does not come back | A sandbox that loses its member for longer than the 30 s that the driver waits: Error after 33 s with `SupervisorFailed`, the slot free, the actor suspended | Pass |
| N11 | Network negatives | 71 path checks under the 7 NetworkPolicies. A member and a front reach no Kubernetes API, no Substrate API and no node. A removed rule fails its check | Pass. No proof for the cloud metadata address |
| N12 | Two tenants | Two sandboxes on one member and on two: each is denied what only the other may reach, also after a change of owner. A certificate of one is refused for the route of the other | Pass |
| N13 | Snapshot and secrets | The files of a stop snapshot hold no token and no private key, after a normal stop and after a failed start. After a start the old certificate and the old route are refused | Pass |
| N14 | 64 KiB pages | On a kernel with 64 KiB pages a member attaches and serves one sandbox, with an exec and a new connection | Pass, one run on arm64 with 64 KiB pages, at `83e13a671` |
| N15 | Logs by sandbox | Marker lines of two sandboxes come one time each, in order, from the right sandbox, also across a restart | Pass |
| N16 | Way back | The tag `dedicated-supervisor` installs in a cluster of its own and passes the lifecycle test. The gateway of `main` refuses an atespace with actors of that mode | Pass, amd64 |

### Not proven

- No run used OpenShell `v0.1.13`.
- The 64 KiB host did not run the head of `main`.
- No check cut the egress hard, and none ran 16 sandboxes at one time.
- N1, N2, N14, N16, the member memory kill of N8 and each arm64 run of a
  fault check are from before `98615d9`, the last commit of driver code.
- No test showed how a sandbox comes back after the control of N2.
- A cluster with more than one node, a second gateway replica, and a run
  of many hours were not tried.
- [shortcomings.md](shortcomings.md) has the full list.

### Speed at the pin

At OpenShell `v0.1.12` a create or a start takes about 2 s. It takes about
16 to 22 s when it waits behind the removal of an earlier instance on its
member. In one series of 50 cycles, 33 starts and 30 creates took the slow
path. With OpenShell at `d8707611f`, in a trace with two members, one
transition of 22 was slow on amd64 and three of 22 on arm64. The cause and
the traces are in Lifecycle 15 of [shortcomings.md](shortcomings.md).

## Open work, in order

1. **Move the OpenShell pin to `v0.1.13`.** The release has a commit
   (`a176d8455`) that removes most of the slow path, as the traces at
   `d8707611f` show. No run used the release. Its commit is
   `18fae6bd0f145b6dcff94069478f2f5163e4f3de`, 14 commits after
   `d8707611f`.
   - Start: a new branch from `main`. Take the changes of commit `15bf792`
     of `sss-edge-trial`, which apply to `main` with no conflict. Then set
     each `rev` to the release commit. The files are `Cargo.toml`,
     `gateway/Cargo.toml`, three lock files (`Cargo.lock`,
     `front/Cargo.lock`, `gateway/Cargo.lock`), `src/launches.rs`,
     `src/supervision.rs`, `harness/conformance/Dockerfile`,
     `harness/scripts/conformance.sh` and `harness/scripts/pins.sh`.
   - `Cargo.lock` and `gateway/Cargo.lock` of `15bf792` name `d8707611f`.
     Make the three lock files again for the release commit, because
     `gateway-up.sh` builds with `--locked`. A comment in
     `gateway/Cargo.toml` says where its lock file starts.
     `front/Cargo.lock` has the versions of `gateway/Cargo.lock` for each
     crate that is in both (`front/Cargo.toml`).
   - Read [A move of a pin](development.md#a-move-of-a-pin) for the places
     that follow OpenShell's types by hand.
   - Verify: the commands of `.github/workflows/ci.yml`, then steps 1 to 5
     of the walkthrough on a new cluster, on amd64 and on arm64. The suite
     at that commit has more tests than 95. Each must pass, with none
     skipped, in two runs.
   - Then time 12 cycles of create, stop, start and delete of one sandbox
     with the CLI. The repository has no script for it. Write the times
     into Lifecycle 15 of shortcomings.md.
   - Change each place that names the pin
     (`grep -rn -e 'v0\.1\.12' -e '0\.1\.12' -e 2b9b535 README.md docs harness`),
     and read each statement that says "at the pin" again.
2. **Put the fault checks into the harness.** Start with the ones that
   need `kubectl` and the `openshell` CLI only: N4, N5 with a kill, N6, N9
   and N11. Write each as a script of `harness/scripts` that ends with one
   line such as `FRONT_LOSS_EXIT=0`, with its control in the same script.
3. **A cluster in CI.** CI runs no cluster (Tests 1). Substrate
   boots microVMs on the free `ubuntu-latest` runners: read the step
   `Enable KVM` of `.github/workflows/pr-workflow.yaml` in the Substrate
   clone. Try steps 1 to 4 with `gateway-test.sh` in a workflow first, then
   the conformance suite. Compare the RAM and the disk of a runner with
   step 0 of the walkthrough before the conformance suite.
4. **The checks that ran smaller than intended.** N3 with a hard cut of
   the egress and with 16 sandboxes, N6 with 16 sandboxes, and the full
   set on a host with 64 KiB pages at the head.
5. **"What to fix first"** of [shortcomings.md](shortcomings.md): each item
   that is not in this list.

Work that waits for a change in OpenShell or in Substrate is in "What
needs a change upstream" of the same file. The largest one is a suspend
and resume contract in OpenShell that keeps the memory of a workload.

## How to work in this repository

- Run the commands of `.github/workflows/ci.yml` before each push, as a user
  other than root. [development.md](development.md#build-and-test) has them.
- Make one change in a commit. The message says what changed and why, in
  plain words, and has a `Signed-off-by` line (`git commit -s`).
- A new test must fail without its change. A new cluster check needs a
  control that it must fail on.
- A change of behavior changes the README and each document of `docs/` that
  states it, in the same commit. The docs say what is true now, with no
  history.
- The pictures are SVG files in `docs/img/`, and each is plain text. Open
  a changed picture in a browser before a commit.
- Do not patch OpenShell or Substrate. When the driver needs a change
  there, add it to "What needs a change upstream".
- After a change to the driver, the agent, the front or the gateway, run
  `gateway-up.sh` again and then `gateway-test.sh`.

Where the tests are:

| Code | Tests |
|---|---|
| `src/` | Beside the code, and `src/driver/sequences/`, which runs the calls of the driver against a Substrate in memory (`src/fake.rs`) |
| `src/shape.rs`, `src/plan.rs` | Also the files of `src/golden`: a test compares them with what the code makes |
| `agent/` | Its own workspace. The tests start the binary against a driver that the test plays |
| `front/` | Its own workspace. The tests play the relay, the driver and the members |
| The whole path | The scripts of `harness/scripts` on a cluster. CI does not run them |
