# Walkthrough

This page reproduces a working run on one host, in six steps: the host,
Substrate on kind, the example, the gateway with the driver, the lifecycle
tests and OpenShell's conformance tests. [debugging.md](debugging.md) says
what to do when a step fails.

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

## 0. A host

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

## 1. Substrate on kind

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

## 2. Build the example

```sh
examples/helpdesk/build.sh
```

A pass ends with the line `SANDBOX_IMAGE=<registry>/helpdesk-sandbox:dev@sha256:<digest>`.
The script needs Docker and Go. It builds the image of
[`examples/helpdesk`](../examples/helpdesk/README.md), pushes it to the
registry and writes that line to `out/helpdesk.env`.

## 3. The gateway and the driver

```sh
harness/scripts/gateway-up.sh
```

A pass ends with a line `gateway https://…`, a line `front pod …` for each
front, and a last line that starts with `front openshell-front.`. The
script needs steps 1 and 2. A first run is the longest step: it builds the
`openshell` CLI, the gateway and the front, with the logs in
`$WORK/gateway/cli-build.log` and `$WORK/gateway/gateway-build.log`.

![What the harness builds: on the host, kubectl-ate, the openshell CLI and a registry at localhost:5001. In a kind cluster with one node: the namespace ate-system with Substrate, the atespace ate-openshell-microvm with the gateway pod and the worker pods, and the namespace openshell-supervisor with 2 fronts, 2 members and the Secret openshell-supervisor-token.](img/harness.svg)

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
- [`examples/helpdesk/README.md`](../examples/helpdesk/README.md) has the policy, the model and the faults of the example.

## 4. The lifecycle test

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
[Harness and portability 11](shortcomings.md#harness-and-portability)
says what it leaves on the host:

```sh
kind delete cluster && docker rm -f -v kind-registry && rm -rf "${WORK:-$HOME/openshell-substrate}" out
```

## 5. OpenShell's conformance tests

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
