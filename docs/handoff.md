# Handoff

For a person who takes over this work with this repository as the only
source. It says what to read, how to get a first run, what is proven, and
what to do next, in order.

## Start here

1. Read the first screen of the [README](../README.md), then "In one
   paragraph" and "The big picture" of [architecture.md](architecture.md).
2. Read [Words](#words) below. The docs use each word in one sense.
3. Get a host and do [a first run](#a-first-run). It needs no credential.
4. Read "What a gateway user loses" and "What to fix first" of
   [shortcomings.md](shortcomings.md).
5. Take the first item of [Open work](#open-work-in-order).

The three other documents have different jobs:

| Document | Read it for |
|---|---|
| [README](../README.md) | The build, the walkthrough of a run, and debugging |
| [architecture.md](architecture.md) | Each component, the record of the driver, the lifecycle, the sequences, the network policies and the credentials |
| [shortcomings.md](shortcomings.md) | What does not work or is not tested, by number, and what needs a change in OpenShell or in Substrate |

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
| Relay | The part of the agent that carries the connection of `openshell-sandbox` out of the actor |
| Supervisor | OpenShell's role that applies the policy of a sandbox, makes its allowed connections and serves `exec`. Here it is an instance in a member |
| Supervisor pool | OpenShell's set of shared supervisors. The gateway hosts it. "The pool" with no other word is this one |
| Member | One pod of the pool: stock `openshell-supervisor` in shared mode. It supervises many sandboxes |
| Instance | The supervisor of one sandbox, inside a member |
| Front | The TLS server of `front/` between an actor and the members. An actor never gets a member address |
| Boot | One run of the microVM of an actor. Each create and each start is a new boot with a new workload |
| Generation | The gateway's number for a start. The launch of a boot names it |
| Launch | What the driver makes for one boot: the manifest for the agent and the registration of the sandbox with the supervisor pool. A launch has a state: `launching`, `launched`, `stopping`, `retired` |
| Manifest | The part of a launch that the agent gets: the credentials and the plan of that boot |
| Route | The name of one boot in the pool. No two boots share a route |
| Owner, epoch | The member that has a route, and a number that grows when the owner changes |
| Record | The driver's file for one sandbox, `<state_dir>/sandboxes/<actor>.json`. It holds no secret |
| Ticket | The launch of a start that is under way, in the memory of the driver |
| Cause | Why a sandbox failed, in the record. A `stop` acknowledges it |
| Pin | The commit of OpenShell (`Cargo.toml`, `gateway/Cargo.toml`) and of Substrate (`substrate.rev`) that the build uses |

## The design in six sentences

The gateway calls the driver in process. The driver makes one actor for a
sandbox. The actor holds the workload, `openshell-sandbox` and the agent,
and no supervisor. The supervisor of the sandbox is an instance in a member
of the pool, outside the actor. The connection from `openshell-sandbox` to its instance goes
through the relay, Substrate's egress and a front, with mutual TLS on that
path and OpenShell's own TLS inside it. The driver keeps a record of each
sandbox with the launch of its current boot, so that a restart, a crash or
a lost member ends in one known state.
Nothing in OpenShell or in Substrate is patched.

```mermaid
flowchart LR
  classDef stock fill:#ecfdf5,stroke:#059669,color:#064e3b
  classDef ours fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a,stroke-width:2px
  classDef sub fill:#fff7ed,stroke:#ea580c,color:#7c2d12
  classDef store fill:#f1f5f9,stroke:#475569,color:#0f172a

  subgraph actor["one actor, one microVM"]
    sbx["openshell-sandbox<br/>with the workload"]
    agent["agent<br/>with the relay"]
  end
  egress["Substrate<br/>egress"]
  front["front"]
  member["member of the pool<br/>one instance for<br/>each sandbox"]
  gw["gateway<br/>with the driver"]
  out["hosts that the<br/>policy allows"]

  sbx --- agent
  agent -- "1 launch<br/>2 relay, mTLS" --> egress
  egress -- "1 launch" --> gw
  egress -- "2 passthrough" --> front
  front -- "3 which member?" --> gw
  front -- "4 splice" --> member
  member -- "session" --> gw
  member --> out

  class sbx,member stock
  class agent,front,gw ours
  class egress sub
  class out store
```

Green is stock OpenShell or the workload, blue is this repository, orange
is Substrate. The numbers give the order of a boot. The full diagrams are in
[architecture.md](architecture.md#sequences).

## A first run

Use the walkthrough of the README,
[Reproducing a working run](../README.md#reproducing-a-working-run). The
host is Ubuntu 24.04 on amd64 or arm64 with `/dev/kvm` and about 30 GB of
free disk. Steps 1 to 4 need 16 GB of RAM, and step 5 needs 32 GB. An
amd64 VM with nested virtualization works.

| Step | Command | A pass ends with | Time |
|---|---|---|---|
| 0 | `harness/scripts/prep-host.sh` | no error | |
| 1 | `harness/scripts/kind-up.sh` | `workers: 2 active`, then `== <time> done` | about 9 minutes the first time |
| 2 | `examples/helpdesk/build.sh` | the file `out/helpdesk.env` | |
| 3 | `harness/scripts/gateway-up.sh` | a line `gateway https://…`, then a last line that starts with `front openshell-front.` | the longest step: it builds the CLI, the gateway and the front |
| 3 | the `openshell sandbox` commands of the README | `Ready`, a chat answer, `"turns": 1` | |
| 4 | `harness/scripts/gateway-test.sh` | `GATEWAY_TEST_EXIT=0` | about 5 minutes |
| 4 | `harness/scripts/soak.sh 5` | `SOAK_PASS 5 of 5` | 5 times the lifecycle test |
| 4 | `pool-test.sh`, `image-test.sh`, `exit-test.sh` | `POOL_TEST_EXIT=0`, `IMAGE_TEST_EXIT=0`, `EXIT_TEST_EXIT=0` | |
| 5 | the four commands of step 5 of the README | `CONFORMANCE_EXIT=0`, 95 tests, 0 failed, 0 skipped | about 30 to 35 minutes for the suite |

The scripts build this on the host:

```mermaid
flowchart TB
  classDef ours fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a,stroke-width:2px
  classDef stock fill:#ecfdf5,stroke:#059669,color:#064e3b
  classDef sub fill:#fff7ed,stroke:#ea580c,color:#7c2d12
  classDef store fill:#f1f5f9,stroke:#475569,color:#0f172a

  cli["openshell CLI<br/>kubectl-ate<br/>in $WORK/bin"]
  reg[("registry<br/>localhost:5001")]

  subgraph kind["kind cluster, one node"]
    subgraph sys["ate-system"]
      substrate["Substrate<br/>ate-api-server<br/>atenet-egress<br/>and its other parts"]
    end
    subgraph ate["ate-openshell-microvm"]
      gw["gateway pod<br/>openshell-gateway:17670<br/>openshell-driver:17790 and 8444"]
      workers["worker pods<br/>one actor in each"]
    end
    subgraph sup["openshell-supervisor"]
      members["2 members<br/>port 5500"]
      fronts["2 fronts<br/>openshell-front:8443"]
      secret[("Secret<br/>openshell-supervisor-token")]
    end
  end

  cli -- "port-forward to 17670" --> gw
  reg -. "images" .-> kind

  class gw,fronts ours
  class members,cli stock
  class substrate,workers sub
  class reg,secret store
```

The three inner boxes are namespaces. `ate-openshell-microvm` is also the
atespace.

| Script | What it makes |
|---|---|
| `kind-up.sh` | The cluster, the registry, `ate-system`, the worker pool and the atespace. Under `$WORK`: the Substrate clone, `bin/kubectl-ate`, `logs/` and the launch CA |
| `examples/helpdesk/build.sh` | The image of the example, and `out/helpdesk.env` with its digest |
| `gateway-up.sh` | The gateway pod and its two Services, the namespace `openshell-supervisor` with the members, the Secret and the NetworkPolicies, and the images of an actor. Under `$WORK`: `bin/openshell`, and the keys, the CAs and the build logs in `gateway/` |
| `front-up.sh`, which `gateway-up.sh` runs last | The fronts, their Service and two of the NetworkPolicies |

When a step fails, read [Debugging](../README.md#debugging) of the README
first. [Where the output is](../README.md#where-the-output-is) names each
log. These are the faults that cost the most time:

- A host firewall. The two cases are in step 0 of the README.
- A cluster of an earlier run or of other work. `kind-up.sh` refuses a
  cluster that has another Substrate commit. Delete the cluster and the
  registry, as the teardown line of step 4 does.
- `OPENSHELL_VERSION` that changes between two runs of `gateway-up.sh`.
  Leave it unset.
- The conformance suite on a worker pool of two. It needs five
  (`POOL_REPLICAS=5`).

## Branches and tags

| Name | What it is |
|---|---|
| `main` | The driver with shared supervisors only. OpenShell `v0.1.12`, Substrate at the commit in `substrate.rev` |
| `shared-supervisor` | The branch that the work was done on. `main` has all of it |
| `sss-edge-trial` | A trial of the same driver against OpenShell `main` at `d8707611f`. Not for a merge. Its commit `15bf792` shows what a move of the pin touches |
| Tag `dedicated-supervisor` | The last commit of the earlier mode, with a supervisor in each actor |
| `sss-release-trial`, `openshell-v0.1.12` | Earlier states of `main`. Nothing here needs them |
| `openshell-main`, `gvisor-lane` | Older work on the earlier mode. Nothing here needs them |

To go back to the earlier mode, install the tag in a cluster of its own,
with its own atespace and state directory. One atespace has one mode: the
gateway of `main` does not start in an atespace that has an actor of the
earlier mode, and the error names the actors.

## What is proven

Each host got a new cluster for the commit under test, with the harness of
this repository. Several tests ran on one cluster.

| Host | OpenShell `v0.1.12` (`main`) | OpenShell `d8707611f` (`sss-edge-trial`) |
|---|---|---|
| amd64, 4 KiB pages | Conformance 95 of 95, 0 skipped, on two hosts. Soak 20 of 20. `pool-test.sh` and `image-test.sh` pass. `exit-test.sh` last passed before `98615d9` | Conformance 99 of 99, 0 skipped, on two hosts |
| arm64, 4 KiB pages | Conformance 95 of 95, 0 skipped. Soak 5 of 5. `pool-test.sh` and `image-test.sh` pass. `exit-test.sh` last passed before `98615d9` | Conformance 99 of 99, 0 skipped. Soak 5 of 5. `pool-test.sh` and `image-test.sh` pass |
| arm64, 64 KiB pages | Conformance 95 of 95 in two runs. Soak 5 of 5. `pool-test.sh`, `image-test.sh` and `exit-test.sh` pass. These ran at `83e13a671`, before `ad425d3` and `98615d9` | Not run |

`ad425d3` and `98615d9` are the last two commits that change the code of
the driver. Each later commit changes tests and docs only.

CI runs the unit tests, fmt, clippy, shellcheck and `py_compile` on each
push to `main` and on each pull request. It runs no cluster.

### Fault and security checks

Sixteen checks ran on clusters beside the tests of the harness. Most have
a control: a changed setup that the check must fail on. The scripts of
these checks are not in this repository yet (item 2 of the open work), so
this table says what each one did. Where the result names no host, the
check ran on amd64 and on arm64 with 4 KiB pages. On amd64, N3 to N13 and
N15 ran one more time at `98615d9`, with the same results and without the
member memory kill of N8. N1, N2, N14, N16 and each arm64 run are from
before that commit.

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
| N10 | A member that does not come back | A sandbox that loses its member for longer than the 30 s that OpenShell waits: Error after 33 s with `SupervisorFailed`, the slot free, the actor suspended | Pass |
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

At OpenShell `v0.1.12` a create or a start takes about 2 s, or about 16 to
22 s when it waits behind the removal of an earlier instance on its member.
In one series of 50 cycles, 33 starts and 30 creates took the slow path.
With OpenShell at `d8707611f`, in a trace with two members, one transition
of 22 was slow on amd64 and three of 22 on arm64. The cause and the traces
are in Lifecycle 17 of
[shortcomings.md](shortcomings.md).

## Open work, in order

1. **Move the OpenShell pin to `v0.1.13`.** The release has a commit
   (`a176d8455`) that removes most of the slow path, as the traces at
   `d8707611f` show. No run used the release. Its commit is
   `18fae6bd0f145b6dcff94069478f2f5163e4f3de`, 14 commits after
   `d8707611f`.
   - Start: a new branch from `main`. Take the changes of commit `15bf792`
     of `sss-edge-trial`, which apply to `main` with no conflict, and then
     set each `rev` to the release commit. The files are `Cargo.toml`,
     `gateway/Cargo.toml`, three lock files (`Cargo.lock`,
     `front/Cargo.lock`, `gateway/Cargo.lock`), `src/launches.rs`,
     `src/supervision.rs`, `harness/conformance/Dockerfile`,
     `harness/scripts/conformance.sh` and `harness/scripts/pins.sh`. The
     lock files of `15bf792` name `d8707611f`: make them again for the
     release commit, because `gateway-up.sh` builds with `--locked`. A
     comment in `gateway/Cargo.toml` says where its lock file starts.
     Read "Build and test" of the README for the three places that
     follow OpenShell's types by hand.
   - Verify: the commands of `.github/workflows/ci.yml`, then steps 1 to 5
     of the walkthrough on a new cluster, on amd64 and on arm64. The suite
     at that commit has more tests than 95: each must pass, with none
     skipped, in two runs.
   - Then time 12 cycles of create, stop, start and delete of one sandbox
     with the CLI (the repository has no script for it), and write the
     times into Lifecycle 17. Change each place that names the pin
     (`grep -rn -e 'v0\.1\.12' -e '0\.1\.12' -e 2b9b535 README.md docs harness`),
     and read each statement that says "at the pin" again.
2. **Put the fault checks into the harness.** Start with the ones that
   need `kubectl` and the `openshell` CLI only: N4, N5 with a kill, N6, N9
   and N11. Write each as a script of `harness/scripts` that ends with one
   line such as `FRONT_LOSS_EXIT=0`, with its control in the same script.
   This closes item 2 of "What to fix first".
3. **A cluster in CI.** Tests 1, 3 and 4 of
   [shortcomings.md](shortcomings.md) say that CI runs no cluster.
   Substrate boots microVMs on the free `ubuntu-latest` runners: read the
   step `Enable KVM` of `.github/workflows/pr-workflow.yaml` in the
   Substrate clone. Try steps 1 to 4 with `gateway-test.sh` in a workflow
   first, then the conformance suite. Compare the RAM and the disk of a
   runner with step 0 of the README before the conformance suite.
4. **The checks that ran smaller than intended.** N3 with a hard cut of
   the egress and with 16 sandboxes, N6 with 16 sandboxes, and the full
   set on a host with 64 KiB pages at the head.
5. **"What to fix first"** of [shortcomings.md](shortcomings.md), from
   item 3. Item 1 waits for a change in Substrate, and item 2 is item 2
   of this list.

Work that waits for a change in OpenShell or in Substrate is in
"What needs a change upstream" of the same file. The largest one is a
suspend and resume contract in OpenShell that keeps the memory of a
workload.

## How to work in this repository

- Run the commands of `.github/workflows/ci.yml` before each push. The
  README has them under "Build and test".
- One change in a commit. The message says what changed and why, in plain
  words, and has a `Signed-off-by` line (`git commit -s`).
- A new test must fail without its change. A new cluster check needs a
  control that it must fail on.
- A change of behavior changes the README, `docs/architecture.md` and
  `docs/shortcomings.md` in the same commit. The docs say what is true
  now, with no history.
- Render each mermaid block before a commit, for example with `mmdc`.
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
