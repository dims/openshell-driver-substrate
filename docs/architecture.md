# Architecture

How an OpenShell sandbox becomes an Agent Substrate actor, what runs where,
and what each piece trusts.

## In one paragraph

OpenShell's gateway creates and drives sandboxes through a `ComputeDriver`
gRPC contract. This repository is one such driver. The harness links it into
the gateway's binary, and it can also run as its own process on a Unix
socket. It maps each gateway call onto Substrate's `Control` API
(`substrate.ateapi.v1`): a sandbox is an `Actor`, a workload is one
`ActorTemplate`, and each start of a sandbox boots a micro-VM: the first one
from the images, each later one with the root file system changes of the
actor's own snapshot in place. Inside the VM, stock OpenShell
binaries run unmodified, from stock images: `openshell-sandbox` holds the
workload and `openshell-supervisor` enforces policy and audits. The first
process of each container is a small agent of this repository, on an image
volume. At each start it gets the sandbox's gateway-minted credentials from
the driver and starts the OpenShell process on them, so no image and no
template holds a credential and a stock gateway takes a sandbox to `Ready`.
Nothing in OpenShell, Substrate, the guest kernel or kata is forked or
patched; the one gap the agent works around, `no_new_privs`, is in
[shortcomings.md](shortcomings.md) with the rest.

## The big picture

```mermaid
%%{init: {"flowchart": {"wrappingWidth": 260, "nodeSpacing": 30, "rankSpacing": 35}}}%%
flowchart TB
  classDef stock fill:#ecfdf5,stroke:#059669,color:#064e3b
  classDef ours fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a,stroke-width:2px
  classDef sub fill:#fff7ed,stroke:#ea580c,color:#7c2d12
  classDef guest fill:#fdf4ff,stroke:#a21caf,color:#701a75
  classDef store fill:#f1f5f9,stroke:#475569,color:#0f172a
  classDef edge fill:#f0fdf4,stroke:#16a34a,color:#14532d

  cli["openshell CLI"]
  kate["kubectl-ate"]

  subgraph openshell["NVIDIA OpenShell, stock"]
    gw["openshell-gateway<br/>compute_driver = substrate"]
  end

  subgraph repo["this repository"]
    driver["openshell-driver-substrate<br/>ComputeDriver, in the gateway's process<br/>the endpoint of the agents"]
  end

  subgraph substrate["Substrate control plane"]
    ctl["ate-controller<br/>WorkerPool → worker pods, syncer"]
    api["ate-api-server<br/>Control: ActorTemplate, Actor,<br/>Worker, EgressPolicy"]
    pg[("postgres")]
    ctl --> api
    api --- pg
  end

  atelet["atelet, one per node<br/>images, durable dirs, snapshot files<br/>Run, Checkpoint, Restore"]

  subgraph pod["worker pod"]
    ateom["ateworker-microvm<br/>cloud-hypervisor, virtiofsd,<br/>kata-agent<br/>wakeup probes"]
  end

  subgraph vm["one actor, one micro-VM, 169.254.17.2"]
    sbx["sandbox container<br/>agent → openshell-sandbox → workload<br/>not root, no capabilities, Landlock, seccomp"]
    sup["supervisor container<br/>agent → openshell-supervisor<br/>boundary on :17777, OPA, policy DNS, proxy, audit"]
    sbx -- "boundary, TLS" --> sup
  end

  store[("object store<br/>actor snapshots")]
  egress["atenet egress<br/>the actor's EgressPolicy only"]
  model["model endpoint, optional<br/>ollama, the one allowed host"]

  cli --> gw
  gw -- "compute_driver.proto" --> driver
  driver -- "Control RPCs" --> api
  kate -- "Control" --> api
  api -- "Run, Restore, Checkpoint" --> atelet
  ctl -. "creates, replaces" .-> pod
  atelet -- "RunWorkload, RestoreWorkload,<br/>CheckpointWorkload" --> ateom
  ateom -- "boot" --> vm
  atelet <-- "snapshot files" --> store
  sup -- "allowed connections, atunnel" --> egress
  egress --> model
  sup -. "POST /v1/agent, supervisor session, exec" .-> egress
  egress -. "the agent's request + actor JWT, over TLS" .-> driver
  egress -. "supervisor session" .-> gw

  class gw stock
  class driver ours
  class api,pg,ctl,atelet,ateom sub
  class egress edge
  class sbx,sup guest
  class store,model store
```

Colors: green is stock OpenShell, blue is this repository, orange is
Substrate, purple is inside the guest, light green is Substrate's network edge.
The diagram leaves out the supervisor pod of the linked gateway, and that
gateway's call to the Kubernetes API.

Four trust domains meet here:

| Domain | Runs | Trusts |
|---|---|---|
| OpenShell gateway and this driver | one process in a pod of the atespace (`harness/scripts/gateway-up.sh`), or the driver alone beside a stock gateway | `ate-api-server` over TLS with a bearer token whose audience is `api.ate-system.svc`; the IdP's JWKS for the actor JWTs on the endpoint of the agents; in the linked form, the Kubernetes API with the pod's ServiceAccount token, to patch one Secret |
| OpenShell's shared supervisor | one pod in the namespace `openshell-supervisor` (`harness/gateway/supervisor.yaml.tmpl`), with no Kubernetes credential and no ingress. It hosts no sandbox yet | the gateway's CA; it dials the gateway with the supervisor token from its Secret |
| Substrate control plane and node agents | namespace `ate-system`, one atelet per node, one ateworker per worker pod | Kubernetes RBAC, image digests, the object store; for an `https` origin such as the endpoint of the agents, the roots of the install |
| The guest | one micro-VM per actor | its own kernel and cloud-hypervisor; inside it, each agent trusts the driver's key in its arguments, and the actor uid and the CA of the egress that Substrate writes under `/run/ate`, seals each request with the key in its container's environment and opens a reply with the key of its question, the sandbox trusts only the gateway keys in its bootstrap and the same actor uid, and the supervisor the gateway's CA from its files |

## Components

### openshell-gateway, stock

A gateway binary calls a driver that it registers under a name in process.
`gateway/src/main.rs` registers this driver as `substrate` and runs
OpenShell's gateway, with no change to its code.
With `--compute-driver-socket`, a gateway binds the name given to
`--compute-driver` to that socket, whether or not a built-in driver has the
same name. The gateway keeps
the sandbox catalog, mints the per-sandbox launch credentials, and derives a
sandbox's phase from the conditions the driver reports (`derive_phase`):
`Ready=True` is Ready, `Suspended=True` without `Ready=True` is Stopped, a
`Ready=False` with a reason on its transient allowlist is Provisioning, and
one with any other reason is a sticky Error. Provisioning has 1800 s to
reach the supervisor's first report and 300 s after it to reach Ready
(`ProvisioningTimedOut`); after Ready there is no deadline.

### openshell-driver-substrate, this repository

`src/startup.rs` reads the configuration file (one TOML file of typed values,
`src/config.rs`), binds the endpoint of the agents over TLS, with the
certificate of the configuration file, and builds the driver. It fails on
the first error of the file, and when that certificate does not name
`network.launch_host`. The linked gateway calls it when it builds its
driver, with the file that `[openshell.drivers.substrate] config_file`
names, and ends with an error when the endpoint of the agents stops. It
also takes the gateway's shared supervision, so the gateway hosts its
supervisor pool, and `gateway/src/token.rs` writes each supervisor token of
the gateway to the Secret that `supervisor_namespace` and
`supervisor_token_secret` of that table name. A supervisor pod reads its
token there at each connection to the gateway.

`src/main.rs` is the driver as its own process. It takes `--bind-socket`,
`--config` and `--log-level`, calls the same start, binds the socket and
serves `ComputeDriverServer` with reflection. On SIGTERM the driver takes no new
connection on the socket, ends its watch streams, lets the calls in flight
finish and exits. The deadlines of their `Control` calls bound that wait, and
the kubelet ends it at the pod's grace period. The endpoint of the agents
stops with the process, and an agent asks again.

The modules, each with one job. A module of rules does no I/O:

| Module | Job | Kind |
|---|---|---|
| `config` | Parse and check the configuration file | Rules |
| `layout` | Paths, ports and addresses inside the actor | Constants |
| `limits` | Quantity strings to millicores and bytes; the size rule | Rules |
| `shape` | The `ActorTemplate`, its hash name, the egress rules, and what a spec may ask | Rules |
| `keys` | The key of the agent in each container of a template, from the driver's key | Rules |
| `plan` | The launch of one generation: what the agent of each container writes and runs, from the gateway's launch authentication | Rules |
| `conditions` | Actor state, and what an agent reported, to gateway conditions | Rules |
| `lifecycle` | Which calls a start and a stop send, by actor state | Rules |
| `tickets` | The launch of each start under way, where its workload starts, and what the agents reported | State, in memory |
| `jwt` | The actor that a token names, against the IdP's keys | Effects |
| `endpoint` | The endpoint of the agents | Effects |
| `substrate` | The `Control` client: `ActorReader` and `ActorWriter` | Effects |
| `registry` | The gateway's name for each sandbox and its workspace, on disk | Effects |
| `driver` | The `ComputeDriver` service | Effects |
| `startup` | The start from the configuration file: the listener of the endpoint, the driver, the registry entries of actors that are gone | Effects |
| `watch` | The poll loop, which holds `ActorReader` only, and the notices of the driver and the endpoint to it | Effects |

`wire/` is a crate of its own: the messages between the driver and the agent,
and the box around each of them. `agent/` is a workspace of its own and depends on
`wire` only.

`src/driver.rs` implements the trait:

| ComputeDriver call | What the driver does |
|---|---|
| `get_capabilities` | Checks the gateway's extension metadata, names itself `substrate` and advertises no capability beside the compute contract, so the gateway refuses `openshell sandbox suspend` and `resume`; `gateway_manages_lifecycle`, `supports_sandbox_authentication` and `driver_reports_runtime_readiness` are false; CPU and memory limits are supported, GPUs are not. |
| `validate_sandbox_create` | Requires `spec.template.image` with an `@sha256:` digest (ate-api-server rejects an unpinned image; the check saves a round trip) and resource limits that parse as Kubernetes quantities and are not above the operator's largest size; rejects GPU requests, `user_namespaces`, `agent_socket_path`, `platform_config`, resource requests and a policy whose `run_as_user` or `run_as_group` is a number other than the uid or the gid of the configuration, each by name. |
| `create_sandbox` | Names the template, `CreateActorTemplate` (an `AlreadyExists` is fine: the same name means the same template), the sandbox's name into the registry (before the actor exists: the gateway takes the name from every snapshot), `CreateActor` (an `AlreadyExists` for an actor of the same template is a retried create and is fine), one `GetActor` for the actor's template and uid, `CreateActorEgressPolicy` with the configured rules and, with `network.egress_from_policy`, the hosts of `spec.policy` in one rule for each port (before the first resume: the egress caches a missing policy; on a retried create, `GetActorEgressPolicy` and `UpdateActorEgressPolicy` put these rules into the policy that exists), then a start (below) with the launch from `spec.launch_authentication`. Refused without launch authentication. |
| `start_sandbox` | `GetActor` for the uid, the name into the registry again, the launch of the new generation from the request's launch authentication, then a start: the launch into `tickets` for the agents of the actor, and `ResumeActor` with that uid as its guard, which boots the actor. A resume that lost each claim of a worker to another actor (`Aborted`, `concurrent update conflict`) goes again, four calls at most. One that finds no worker with room (`ResourceExhausted`) goes again each 2 s for 120 s; the resume of a create does not. A `RUNNING` or `SUSPENDING` actor gets `SuspendActor` first and a `CRASHED` or `REVERTING` one `RevertActor`: the agents take a launch at their boot only, and each call finishes what an earlier one left under way. The start fails with `FailedPrecondition` and the text of an agent's report when the resume returns and an agent sent one, after a `GetActor` and a `RevertActor` that take the actor off its worker, with `Unavailable` when the driver did not hand out both parts of the launch, and with the text of an agent's report when a call failed and an agent sent one. `Aborted` when the name has a later actor, and while another start of the actor is under way. |
| `stop_sandbox` | `GetActor`, then `SuspendActor` with synchronous durability: checkpoint, upload, free the worker, keep the snapshot. A `CRASHED` actor gets `RevertActor` instead, back to its last snapshot, and so does a `REVERTING` one, whose revert an earlier call left under way. Each write carries the uid that the read saw, and the revert the version too, so a revert cannot discard the state of an actor that runs again. After `Aborted` the driver reads and decides one more time. |
| `suspend_sandbox` | Unimplemented. |
| `delete_sandbox` | `DeleteActor`; Substrate deletes from any state. What `tickets` holds for the actor and the registry entry are dropped. The template stays; other actors may share it. |
| `get_sandbox`, `list_sandboxes` | `GetActor`; `ListActors` walked to the last page (1000 per page), keeping the actors of `oshl-` templates. The gateway's name for a sandbox comes from the registry; the actor is named by the sandbox id. |
| `watch_sandboxes` | Substrate has no watch RPC. The driver polls `ListActors` every 2 s, diffs against the last snapshot, and emits changed and deleted sandboxes. A sandbox whose actor has a new version is a changed one: after a start and a Substrate-side suspend between two polls the conditions are the same, and the gateway, which saw the supervisor come and go, shows Provisioning until an event comes or its own sweep reads the sandbox, each minute. A poll also sends the platform events of the resumes under way, with the source `substrate`: `WaitingForRoom` when a start begins to wait for a worker with room, and `ClaimLost` when a resume lost the claim of a worker and goes again. The first report of an agent since a start is a platform event too, of type `Warning`, with the reason `NoChild` and the text of the report. So are the hosts of a policy that got no egress rule at a create, with the reason `EgressSkipped`. It changes no actor. It stops when the gateway drops the stream or the driver gets SIGTERM. |
| `ensure_workspace` | `GetAtespace`, then `CreateAtespace` when it is missing, for the one configured atespace. The trait carries workspace identity only on create, so one atespace serves every workspace. |
| `delete_workspace` | No-op. |
| `authenticate_sandbox` | Unimplemented. |

One `Control` channel connects at the first call and again after a lost
connection; the TLS files are read once, at startup. A TCP connect has 10 s.
While a call waits, the channel sends an HTTP/2 ping every minute, as
Substrate's own client does. A connection that does not answer in 10 s is
closed, and the next call connects again.
Each call has a deadline, 30 s when it reads or writes ate-api-server's
store and 6 minutes for a resume, a suspend, a revert and a delete, and ends
with `DeadlineExceeded` when it passes (`src/substrate.rs`). An interceptor adds
`Authorization: Bearer` from a token file read for every call, so a
rotated projected token needs no restart. TLS is on when a CA bundle is
configured; a client certificate is optional and must come as a pair. At
startup the driver drops the registry entries of actors that no longer exist.

Conditions are the driver's only voice to the gateway, so `actor_state_conditions`
is written against the gateway's phase rules and pinned by a table test:

| Actor state | Conditions reported | Gateway phase |
|---|---|---|
| RUNNING | `Ready=True` (ContainerRunning) | Ready |
| RUNNING, and an agent reported that its container has no child | `Ready=False` (ContainerExited), the message with the report | Error: Substrate's state does not show a dead OpenShell process. A `stop` and a `start` run a new one |
| RUNNING, and the supervisor ended with OpenShell's status for a working directory that the workload's identity cannot use (78) | `Ready=False` (WorkspaceValidationFailed), OpenShell's fixed text for it | Error, with the reason and the text of OpenShell's Docker driver |
| RESUMING, REVERTING | `Ready=False` (ContainerStarting) | Starting while a gateway `start` is under way, else Provisioning. The gateway writes Starting before it calls `start_sandbox`, so no condition has to move a Stopped record |
| SUSPENDING | `Suspended=False` (PodTerminating, the reason the gateway reads as a stop in flight) | Stopping while a gateway `stop` is under way, else Provisioning |
| SUSPENDED, with a snapshot | `Suspended=True`, `Ready=False` (ContainerStopped) | Stopped, whoever suspended the actor: its next resume is a boot, and only a start of the gateway brings a launch |
| SUSPENDED, with no snapshot: in a create before its resume, and after the revert of a crash before the first stop | `Ready=False` (DependenciesNotReady) | Provisioning in a create. After the gateway's `stop` of a crashed sandbox the record stays Stopped, and a `start` boots the actor |
| CRASHED | `Ready=False` (ContainerExited), the message with Substrate's crash reason, and with an agent's report when there is one | Error, on purpose: it needs `RevertActor` |
| DELETING | `Ready=False` (ContainerStopped); the status `deleting` flag is set | Deleting |

The gateway holds a record Stopped after its own stop, whatever the driver
reports, until its next start. So a `RESUMING` or `CRASHED` actor behind a
stop shows as Stopped, and so does a `SUSPENDED` actor with no snapshot.

The registry (`src/registry.rs`) holds the gateway's name for each sandbox
and the workspace of its first start, and nothing else: one file for each
actor under `state_dir/sandboxes`, synced to the disk before the call goes
on. No file holds a secret.

### Template synthesis, `src/shape.rs`

What every actor of a workload has in common goes into the template, and
nothing else: the request's image, the operator's values (the agent image,
OpenShell's supervisor and sandbox images, the address of the agents'
endpoint, the public half of the driver's key, the worker selector), the key
of each container's agent, and the resource limits (the sandbox template's
`cpu_limit` and `memory_limit` as Kubernetes quantities, or the operator's
default size). The template is encoded with prost, its metadata blanked, and
hashed; the name is `oshl-` plus the first eight bytes of the SHA-256. Two
sandboxes with the same inputs share one template. Any change to what the
template contains gets a new one.

Nothing of one sandbox is in a template. The sandbox id, the gateway-minted
tokens and the request's environment come to the agents with the launch of
each start; see [Credentials](#credentials). The golden file of the template
shows what is in it (`src/golden/template.txt`).

A template holds one secret: the key of the agent in each container, in the
environment of the container's first process. The driver makes it from its
own key (`src/keys.rs`: SHA-256 of a label, the container's name and the
driver's key), so it keeps no state for it, and a driver that starts again
makes the same template. A template is shared, and Substrate gives an actor
no value of its own. So the two keys are the same in each sandbox of the
driver, and they differ between the two containers. The key is in the
environment because each process of a container can read the arguments of
the first one. The agent does not give it to its child.

The shape is code, and a change to a template field needs a driver build:

| Part | What it is |
|---|---|
| `sandbox` container | The request's image, unchanged. Its command is the agent with the role `sandbox`. It starts as root, whatever `USER` the image names (`run_as_user` 0), with `CHOWN`, `DAC_OVERRIDE`, `SETGID`, `SETPCAP` and `SETUID` and no other capability; the agent uses them for its root phase and drops them. |
| `supervisor` container | OpenShell's supervisor image, unchanged (`images.supervisor`). Its command is the agent with the role `supervisor`. It drops all capabilities. |
| Environment | One variable in each container, `OPENSHELL_SUBSTRATE_AGENT_KEY`: the key of that container's agent. |
| `agent` volume | The agent image (`images.agent`): one static binary, at `/opt/openshell-substrate` in both containers. |
| `runtime` volume | OpenShell's sandbox image (`images.sandbox`), at `/.openshell/runtime` in the sandbox container, for `openshell-sandbox`. |
| `identity` volume | The actor's uid and the CA of Substrate's egress, from Substrate, as `/run/ate/actor-uid` and `/run/ate/egress-ca.pem` in both containers. |
| Wakeup probes | `GET /healthz` on port 17902 (sandbox) and 17901 (supervisor), which the agents answer. An activation has 120 s for both. |
| Snapshots | Rootfs fidelity, and no golden snapshot: a snapshot holds files and no memory, and each actor boots its own containers. |
| Limits | The size of the micro-VM. |

The agent's arguments are in the template too, so the agent holds no path and
no address of its own: the driver's endpoint and public key, the file with
the CA of the egress, Substrate's resolver in the actor, the probe port, and for the sandbox role the workload's
uid and gid (`workload` in the configuration file), the resolver file and the
directories of the root phase (`src/layout.rs`). A worker selector names the pool that decides the sandbox
class (micro-VM in the harness). Substrate mounts a tmpfs at `/tmp`, where the
Landlock probe writes and where the supervisor's files are.

`ensure_template` in `src/driver.rs` creates the template and tolerates
`AlreadyExists`. Nothing waits for it: with no golden snapshot a template is
ready when it exists.

### Substrate control plane

- **ate-api-server** owns the resources (`Atespace`, `ActorTemplate`, `Actor`,
  `Worker`, `EgressPolicy`, `Tag`) in postgres and runs the workflows: resume
  picks a Worker and asks its node's atelet to run the actor, or to restore
  it when it has a snapshot; suspend asks for a
  checkpoint and clears the assignment; revert puts a crashed or running actor
  back at its last external snapshot; delete tears down from any state. It
  speaks gRPC over TLS with the `servicedns` trust bundle and a bearer token;
  it needs no client certificate.
- **wakeup probes**: at each activation of an actor, which is a boot here,
  the worker asks the probe of each container again and again until it
  answers 200, and the activation ends only then. A request has 250 ms. An
  activation whose probes do not answer in the template's timeout fails.
- **ate-controller** turns a `WorkerPool` into a Deployment of worker pods and
  runs the syncer: a new pod registers as a Worker, a terminating pod marks
  its Worker `DRAINING`, a vanished pod deletes its Worker, which releases the
  actors bound to it into `CRASHED`.
- **atelet** is a DaemonSet, one per node. It pulls images by digest into a
  cache, resolves what each container starts with (its command and
  environment, its user from the template or the image's `USER`, the image's
  `WORKDIR`, and the capabilities as the
  template says, which a container whose user is not root starts without),
  lays out durable dirs, moves the snapshot files to and from the object
  store, and drives the node's workers: Run, Checkpoint, Restore.
- **ateworker-microvm** is the worker pod's process: it builds the OCI specs,
  with the sysctl that lifts the guest's privileged-port limit, writes the
  actor's `/etc/resolv.conf` and `/etc/hosts` into the rootfs base layer,
  launches cloud-hypervisor, serves the rootfs layers over virtiofsd, talks
  to the kata-agent in the guest to start containers. For a rootfs
  checkpoint it pauses the guest, archives the rootfs upper layer of each
  container and the durable dirs, and discards the guest. A restore of such
  a snapshot is a cold boot with the upper layers back in place. A worker
  hosts as many actors as its capacity fits;
  the helpdesk template asks for a worker's whole CPU, so its pool of two
  gives two concurrent actors.
- **object store**: rustfs in kind, GCS on GKE. A rootfs snapshot is one
  rootfs upper tar per container and one tar per durable dir. The template
  of this driver has no durable dir.
- **atenet** is one binary in two roles. The egress terminates the actor's
  outbound `CONNECT`s and allows only the hosts and ports the actor's
  `EgressPolicy` names, 403 otherwise. For an `https` rule it ends the
  actor's TLS with a certificate of its own CA, puts the credential of the
  rule on the request and asks the origin over TLS. The router, Substrate's mTLS ingress,
  has no way into a sandbox: the sandbox's network broker refuses `accept(2)`
  from a non-loopback peer, so the workload is reached through the gateway.

### Inside the micro-VM

One guest, one network namespace with the address `169.254.17.2`, two
containers from the template (`src/shape.rs`): the request's image in the
sandbox container, OpenShell's supervisor image in the supervisor's. The
agent (`agent/`) is the first process of both. It is one static binary with
no knowledge of OpenShell: it gets its arguments from the template and
everything else from the driver.

**The agent.** At its start in the sandbox container the agent runs its root
phase (`agent/src/rootphase.rs`), from its arguments and the directory that
it starts in, and before it takes any input from the network. It points
`/etc/resolv.conf` at the sandbox's DNS relay, makes two directories for the
workload's identity (one for the files of `openshell-sandbox`, one where
`openshell-sandbox` puts the supervisor's CA for the workload), empties the
capability bounding set, becomes the workload's uid and gid with no group
and no capability, sets `no_new_privs`, and enters the working directory of the
workload. That is the directory that Substrate starts the container in: the
`WORKDIR` of the image, which the agent leaves as the image has it. An image
with no `WORKDIR` starts in `/`: the agent makes `/sandbox` for the
workload's identity then. The
template asks Substrate to start the sandbox container as root. One that
does not start as root cannot do this: the agent starts no
child there and reports it. It does the same when a step before the drop
fails, after the drop. When the drop fails, the agent ends. The supervisor
container has no root phase. It
runs as the user of OpenShell's image, with no capability.

Then both agents do the same thing (`agent/src/run.rs`). The life of an agent
is one boot of its container:

- The agent listens on its probe port. A request of the wakeup probe gets 200
  while the child of the agent runs, and 503 before it. A container with no
  child gets 503 until the driver has the agent's report, then 200: the
  activation ends, and the driver fails the start with the report and
  reverts the actor. Substrate
  asks again 1 ms later. So the agent holds a request for 100 ms before a
  503, and answers 200 when the child starts in that time. The agent sends
  nothing to the driver for a probe request.
- The agent asks the driver for the part of its container in the launch,
  until it gets it. After a question that failed, it asks again 1 s later. A
  question fails while no start of the actor is under way. A `409` says
  that the driver has a report for this start, so a container has no child:
  the agent asks no more, and its probe gets 200.
- The agent of the sandbox container says in each question where the
  workload starts. The driver takes that directory by OpenShell's rule for
  the `WORKDIR` of an image (`workspace_root` in `src/plan.rs`), and puts it
  into the command of the supervisor (`--workdir`). A directory that the rule
  refuses, such as `/etc` or one under `/proc`, is a report. So is a
  directory of the driver in the container, such as `/.openshell`, and
  another directory than the one of the sandbox's first start, which the
  registry keeps: OpenShell lets the workload write its workspace, and the
  workload can put a link in the place of its working directory. So a question of the
  supervisor's agent that comes first waits in the driver for the one of the
  sandbox container, for 2 s at most, and gets a `503` then
  (`src/endpoint.rs`).
- A question is `POST /v1/agent` to the driver, over TLS through the egress,
  which the agent verifies with `/run/ate/egress-ca.pem`: the uid
  of the actor, which the agent reads from `/run/ate/actor-uid` at its start,
  and the public half of a key that
  the agent makes for the question. It is in a box to the driver's key from
  the key of the container, which the agent reads from its environment at its
  start. The answer is the manifest of the container, in a box from the
  driver's key to the key of the
  question. The box names the uid of the actor and the container, and the
  agent takes no answer for another one.
- A manifest carries files, an environment, a command, and for the sandbox
  container an address that must listen: `169.254.17.2:17777`, where the
  supervisor listens. The agent waits until that address listens, writes the
  files and starts the command. Then it asks no more. While it waits, it
  asks each 5 s: it takes the part of a later start of the same boot, and a
  `409` ends the wait with a report. The manifest names the time of the
  wait, 60 s (`LISTEN_WAIT_SECS` in `src/shape.rs`): when nothing listens
  after it, the container gets no child, and that is a report too. So the
  probe of the supervisor container passes when `openshell-supervisor` is
  started, and the probe of the sandbox container when `openshell-sandbox`
  is started, after the supervisor listens.
- From then on the agent collects ended processes, as process 1 does. When
  its child ends, it ends each other process of its container, removes the
  child's files and tells the driver which generation ended and the exit
  code of the child, again each
  30 s, and 1 s after a report that got no answer or a 5xx. The driver
  shows the sandbox as Error. The agent starts no child again: the next
  start of the sandbox is a boot, with new agents.

**What the two children do.**

- **supervisor**: `openshell-supervisor` on the runtime descriptor, the auth
  file and the gateway's CA, all mode 0600 below `/tmp/openshell-supervisor`
  on the container's own filesystem, with `OPENSHELL_ENDPOINT`, the sandbox id
  and name, the main-process spec, the SSH relay socket, the directory of its
  proxy CA and `OPENSHELL_ADMITTED_ISOLATION_BACKEND=openshell-sandbox`
  (`src/golden/launch.txt` has every value). The supervisor listens where its
  descriptor says, authenticates the sandbox's token pair, opens its session
  to the gateway, fetches the policy from it and loads it into Open Policy
  Agent (OPA), answers the workload's DNS for the hosts the policy names,
  installs a TLS-interception certificate authority (CA) the workload trusts,
  starts the workload through the sandbox, decides every connection, proxies
  the allowed ones, serves `exec` and `connect` over its SSH relay, and writes
  Open Cybersecurity Schema Framework (OCSF) audit lines.
- **sandbox**: `openshell-sandbox` on its bootstrap file and a TLS pair, mode
  0600 below `/.openshell/channel/sandbox`. The agent starts it only when
  `169.254.17.2:17777` listens.
  `openshell-sandbox` reads its bootstrap and unlinks it, checks the
  `substrate.actor_uid` claim against `/run/ate/actor-uid`, refuses to run
  unless it is non-root, capability-free and `no_new_privs` and has the uid
  and gid that the launch names, and probes the
  kernel for Landlock, seccomp user notification, socket virtualization,
  loopback confinement and a DNS relay bind. Then it dials its supervisor at
  `169.254.17.2:17777` and serves TLS over that connection. It forks the
  workload under seccomp and Landlock, as its own uid and gid in the working
  directory, and brokers the workload's network calls. It refuses a working
  directory of an image that this identity cannot enter and write.

The boundary channel runs from the sandbox to the supervisor. OpenShell
refuses a boundary listener on a loopback address and a supervisor peer whose
address is the sandbox's own, and the two containers share one network
namespace, so the supervisor is the listener, on the actor's address, and the
sandbox dials it (`RuntimeInitiatedTlsTcp`). A Unix socket on a shared durable
dir is no alternative: it is not shared across the containers (`connect(2)`
gives `ECONNREFUSED`).

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant A as ateworker-microvm
  participant SU as supervisor container
  participant SB as sandbox container
  participant D as driver
  participant WL as workload

  A->>SU: start the agent, role supervisor
  A->>SB: start the agent, role sandbox, as root
  SB->>SB: root phase: resolver file, directories, drop to the uid and gid of the workload, no_new_privs, the working directory
  Note over A,SB: the wakeup probes ask GET /healthz on 17901 and 17902 until each answers 200. An agent answers 503 until its child runs
  SU->>D: ask, in the box of the supervisor container: the actor uid, a key for the question
  SB->>D: ask, in the box of the sandbox container: the actor uid, a key for the question, the working directory
  D-->>SB: the sandbox's manifest, in a box for the key of that question. It names 169.254.17.2:17777
  D-->>SU: the supervisor's manifest, in a box for that key. Its command names the working directory
  SU->>SU: write the files, start openshell-supervisor
  SU-->>A: 200 for the supervisor's probe
  Note over SU,SB: the supervisor listens on 169.254.17.2:17777, "Runtime-initiated Sandbox Protocol listener ready"
  SB->>SB: the address listens: write the files, start openshell-sandbox
  SB-->>A: 200 for the sandbox's probe
  A-->>A: both probes answered: the actor is RUNNING, and ResumeActor returns
  Note over SB,SU: qualification gates: non-root uid and gid, empty capability sets, no_new_privs, task-memory probe, Landlock allow and deny under /tmp, seccomp notification, socket virtualization, DNS relay bind, loopback confinement
  SB->>SU: dial the boundary, serve TLS on the connection
  SU->>SB: present the sandbox token
  SB-->>SU: verified against the embedded key, "Isolation boundary attached"
  SU->>SU: load the policy into OPA, from the gateway
  SU->>SB: start_agent(python3 /opt/helpdesk/agent.py, child_env)
  SB->>WL: fork, apply seccomp and Landlock, exec, "PROC:LAUNCH python3"
  WL->>WL: listen on 0.0.0.0:8080
```

## Lifecycle

```mermaid
stateDiagram-v2
  direction TB
  [*] --> SUSPENDED: CreateActor
  SUSPENDED --> RESUMING: ResumeActor (create_sandbox, start_sandbox)
  RESUMING --> RUNNING: booted, both probes answered
  RESUMING --> CRASHED: wakeup probes timed out
  RUNNING --> SUSPENDING: SuspendActor (stop_sandbox)
  SUSPENDING --> SUSPENDED: checkpointed, worker freed
  RUNNING --> CRASHED: worker pod gone
  CRASHED --> REVERTING: RevertActor (stop_sandbox, start_sandbox)
  REVERTING --> SUSPENDED: last external snapshot
  RUNNING --> DELETING: DeleteActor (delete_sandbox)
  SUSPENDED --> DELETING: DeleteActor
  CRASHED --> DELETING: DeleteActor
  DELETING --> [*]

  note right of RUNNING
    gateway phase Ready
    Ready=True (ContainerRunning)
    after an agent's report of a dead child: Error
  end note
  note left of SUSPENDED
    with a snapshot: Stopped
    Suspended=True, Ready=False (ContainerStopped)
    with no snapshot: Ready=False (DependenciesNotReady)
  end note
  note left of RESUMING
    gateway phase Provisioning
    Ready=False (ContainerStarting)
  end note
  note right of CRASHED
    gateway phase Error
    Ready=False (ContainerExited)
    revert or delete only
  end note
```

An actor is born `SUSPENDED`, with no snapshot. Each resume boots a micro-VM
and starts the two containers. A suspend checkpoints the changes that the
containers made to their root file systems and discards the guest, and the
next resume boots the actor with those changes in place. If its worker pod
disappears, or the wakeup probes of a resume time out, it is `CRASHED`; from
there only `RevertActor`, which
puts it back at its last external snapshot, or delete are allowed. The gateway
sees `CRASHED` as Error; its `stop` makes the driver revert the actor, and the
next `start` boots it.

The gateway refuses its own suspend (`openshell sandbox suspend`): the
driver does not advertise the capability, and `suspend_sandbox` answers
Unimplemented. A `start` mints a new generation and boots the actor.
Inside, each agent asks the driver at its boot, gets its part of the new
launch, and starts its child, so each start has a new workload: OpenShell
(`v0.1.12`) gives a new-generation supervisor no way onto a running
sandbox (the sandbox keeps its first TLS identity and session id in memory,
and `openshell-sandbox` does not implement `SuspendBoundary`). The files that
the workload wrote in its working directory are there after the start.
Nothing keeps the memory of a workload.

The agents take a launch at their boot only, and `ResumeActor` does nothing on
an actor that runs. So a `start` of a `RUNNING` actor suspends it first. After
the calls of a start the driver checks that it handed out both parts of the
launch of this start (`Start::taken` in `src/tickets.rs`), and the start fails
when it did not: the resume was no boot, or the agents of the boot have the
parts of an earlier start. An actor has one start at a time. A second
`start_sandbox` fails with `ABORTED` while the first is under way: the agents
of one boot would get the parts of two launches. The gateway sends the starts
of one sandbox one after the other.

A suspend from the Substrate side (`kubectl-ate suspend`) is a stop for the
gateway. The driver reports a `SUSPENDED` actor that has a snapshot as
Stopped, whoever suspended it, and a `start` boots it with a new workload. A
resume from the Substrate side of a stopped sandbox boots the micro-VM, and
its agents get no launch: the driver answers 404 while no start of the actor
is under way. Substrate ends that resume when its wakeup probes time out,
120 s later, and the actor is `CRASHED`. The gateway shows Stopped the whole
time, and its next `start` reverts the actor and boots it. A gateway `start`
while such a resume is in flight gets `ABORTED` from Substrate, which holds
a lease on the actor for the resume. The gateway then shows Starting, and
Error when the resume ends. A `stop` and a `start` boot the sandbox.

## Sequences

### Creating a sandbox

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant GW as openshell-gateway
  participant D as driver
  participant API as ate-api-server
  participant W as atelet → ateworker-microvm
  participant AG as the two agents in the actor

  GW->>D: ValidateSandboxCreate
  D-->>GW: ok, or InvalidArgument when the image has no @sha256 digest
  GW->>D: CreateSandbox(sandbox, launch_authentication)
  Note over D,API: name = "oshl-" + sha256(encoded template)[:8], inputs: the configuration, image, limits
  D->>API: CreateActorTemplate(name, spec)
  Note over D,API: AlreadyExists is fine: the same name means the same inputs
  D->>API: CreateActor(name = sandbox id, template)
  Note over D,API: the actor starts SUSPENDED, with no snapshot
  D->>API: GetActor, for the template and the uid
  D->>API: CreateActorEgressPolicy(the configured rules)
  Note over GW,D: the launch from launch_authentication, with the actor's uid as a claim. It goes to tickets, in memory
  D->>API: ResumeActor
  API->>API: pick a free Worker
  API->>W: Run
  W->>W: boot the micro-VM, start the two containers
  W->>AG: wakeup probes, again and again
  AG->>D: ask, over TLS through the egress with the actor JWT
  D-->>AG: the part of each container in the launch (see Credentials)
  AG-->>W: 200 from both containers
  W-->>API: RUNNING
  API-->>D: ResumeActor returns
  Note over D,AG: the driver checks that it handed out both parts of this launch, and drops the ticket
  D-->>GW: CreateSandboxResponse
  Note over GW,AG: the supervisor's session takes the gateway to Ready
  loop watch_sandboxes: ListActors every 2 s, diffed
    D-->>GW: DriverSandbox with conditions
    Note over GW,D: derive_phase: Ready=True → Ready, Suspended=True → Stopped, Ready=False with a transient reason → Provisioning
  end
```

Every `create_sandbox` is a boot of a micro-VM, and so is every
`start_sandbox`: there is no golden snapshot, and a snapshot holds no
memory. In the harness runs the gateway shows `Ready` about two seconds
after the create. The gateway's provisioning ceiling is far above this.

### Reaching the agent, and the two egress layers

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant C as openshell sandbox exec
  participant SU as supervisor
  participant X as agent.py chat, in the sandbox
  participant WL as agent.py
  participant SB as sandbox broker
  participant EG as atenet egress
  participant M as model

  C->>SU: exec, through the gateway and the supervisor's SSH relay
  SU->>X: start the client inside the sandbox
  X->>WL: POST /chat on 127.0.0.1:8080
  Note over X,SB: a loopback peer, which the broker allows
  Note over WL,SU: the model is ollama.<atespace>.svc.cluster.local, the one host data.yaml allows
  WL->>SB: resolve the model's name at 127.0.0.53
  SB->>SU: the query
  alt the host is not in data.yaml network_policies
    SU-->>SB: refused, OCSF NET:REFUSE [policy_dns_ineligible]
    SB-->>WL: the name does not resolve, the connect fails with EACCES
  else the host is allowed
    SU-->>SB: the address, "Policy DNS mapped ..."
    WL->>SB: connect(2) to it, intercepted
    SB->>SU: who and where: /usr/local/bin/python3.12 → host:11434
    SU-->>SB: allow, OCSF NET:OPEN ALLOWED [policy:model engine:opa]
    SU->>EG: HTTP CONNECT to the model's name, port 11434 (atunnel)
    alt no EgressPolicy on the actor
      EG-->>SU: 403, the agent sees RemoteDisconnected
    else EgressPolicy allows http to that host on 11434
      EG->>M: TCP tunnel
      SU->>M: POST /v1/chat/completions, OCSF HTTP:POST ALLOWED
      M-->>WL: reply
    end
  end
  WL-->>X: {"reply": ..., "turns": n}
  X-->>C: printed, the exit code is the client's
```

Ingress is the gateway: `openshell sandbox exec` runs the agent's own client
inside the sandbox, over the supervisor's SSH relay, and that client talks
to the agent over loopback. Substrate's router has no path in; see atenet
above. Egress is decided twice, in order. First OpenShell: the supervisor's policy
DNS answers only for the hosts `data.yaml` names, the sandbox intercepts the
workload's `connect(2)` with seccomp user notification and asks the
supervisor, whose shipped policy allows a connection only when `data.yaml`
names the destination host, port, and the binary making the call; a denied
call fails with `EACCES` inside the sandbox and the broker logs it. Then
Substrate: the supervisor's allowed connection leaves the actor as an HTTP
`CONNECT` to atenet egress, which allows only the hosts and ports in the
actor's `EgressPolicy` (DNS names, never addresses) and answers 403 otherwise.
Without both allowances the model is unreachable, which is the point: neither
the workload nor the supervisor can widen its own reach, but for an endpoint
with `tls: skip` ([`shortcomings.md`](shortcomings.md), Security 9). The
driver writes
the `EgressPolicy` at the create and at no other time. Its rules are those
of the driver's configuration, and with `network.egress_from_policy` also
the hosts of the policy that the gateway admitted for the sandbox. The
author of that policy then gives both allowances, also for a Service of the
cluster. With `network.host_gateway_ip` an actor whose sandbox's policy
has an endpoint that matches `host.openshell.internal` also has a rule for
the name, plain HTTP on the ports of those endpoints, and the runtime
descriptor of each launch has the address: the supervisor dials it for the
name when the sandbox's policy allows the name.

### Suspend and resume

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant OP as kubectl-ate or gateway
  participant API as ate-api-server
  participant AT as atelet
  participant AM as ateworker-microvm
  participant S as object store

  OP->>API: SuspendActor(alice)
  Note over OP,API: RUNNING → SUSPENDING
  API->>AT: Checkpoint
  AT->>AM: CheckpointWorkload
  Note over AT,S: pause the VM, tar the rootfs upper of each container. No guest memory is written
  AM->>AM: write rootfs-upper-*.tar to a directory of the node
  AM->>AM: tear the VM down, "Actor checkpointed"
  AT->>S: upload the snapshot files
  Note over OP,AT: SUSPENDED, the worker assignment cleared, the worker shows 0/1000
  Note over OP,S: --mode sync returns after the upload, the default once the node holds the snapshot
  OP->>API: ResumeActor(alice)
  Note over OP,AT: SUSPENDED → RESUMING, a free Worker, maybe another pod
  API->>AT: Restore
  AT->>S: fetch the snapshot files
  AT->>AM: RestoreWorkload
  Note over AT,S: a cold boot of a new micro-VM with the rootfs uppers back in place, "Actor restored"
  AM->>AM: wakeup probes until each answers 200
  Note over AM,S: the agents of the boot ask the driver. In a gateway start each gets its part of the new launch and starts its child, and the probes pass
  Note over AM,S: in a resume that is no start of the driver they get 404, and the probes time out
  API->>API: RUNNING
```

A checkpoint pauses the VM, writes the rootfs upper layer of each container
to the object store, and tears the VM down. It writes no guest memory. The
worker is free at once. A resume picks any free worker, possibly on a
different pod, fetches the snapshot, and boots a new micro-VM with the upper
layers in place. No process is in a snapshot: the two agents, the two
OpenShell processes and the workload are new, and the helpdesk agent's chat
history and its `booted` timestamp start again. The agents of the boot ask
the driver before their probes pass. In a gateway `start` they get the
launch of the new generation; see [Lifecycle](#lifecycle).

### A host dies

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant OP as operator
  participant K8S as kube-apiserver
  participant CTL as ate-controller syncer
  participant API as ate-api-server
  participant DEP as worker Deployment
  participant AM as new ateworker-microvm

  OP->>K8S: delete pod --grace-period=0 --force
  Note over OP,CTL: a plain delete gives 3600 s of grace and ateworker waits for the guest, so the actor stays RUNNING on a DRAINING worker
  K8S-->>CTL: pod gone
  CTL->>API: DeleteWorker(worker)
  Note over CTL,API: drain, then release the bound actors: "Releasing actor from a worker whose pod is gone"
  Note over CTL,API: alice RUNNING → CRASHED, assignment cleared. bob on the other worker is untouched
  K8S->>DEP: replica count short
  DEP->>AM: create the replacement pod
  AM->>CTL: register
  CTL->>API: new Worker ACTIVE, about a second
  OP->>API: openshell sandbox stop, which the driver turns into RevertActor(alice)
  Note over API,DEP: CRASHED → REVERTING → SUSPENDED, holding the last external snapshot
  OP->>API: openshell sandbox start, which the driver turns into ResumeActor(alice)
  Note over OP,API: the driver waits for room if the start beats the registration
  API->>AM: boot on the new worker, with the files of the last snapshot
  API-->>OP: RUNNING, a new workload
```

A worker pod that vanishes takes its actor to `CRASHED`, and the Deployment
replaces the pod within seconds. A plain `kubectl delete pod` does not model
this: the pool's grace period is an hour and ateworker waits for the guest
workloads, so the actor stays `RUNNING` on a `DRAINING` worker. Recovery
through the gateway is Error, `stop`, `start`: the driver sends
`RevertActor`, then `ResumeActor`. What the containers wrote since the last
stop is lost, and a sandbox that had no stop boots from its images. The
workload is a new one, as after each start.

## Credentials

OpenShell's sandbox and supervisor authenticate to each other with a pair of
Ed25519-signed JWTs and TLS material bound to one session id, and the
supervisor authenticates to the gateway with a token from the same launch.
The gateway mints the launch authentication per sandbox and per start
(`launch_authentication` on `CreateSandbox` and `StartSandbox`), with a new
runtime generation and auth epoch each time. The driver makes a launch from
it (`src/plan.rs`): a manifest for each container, with the files, the
environment and the command of its OpenShell process, and a new TLS pair for
the boundary. A template is shared, so none of this is in a template or in an
image. The driver holds the launch in memory for the time of the start
(`src/tickets.rs`), and the agents get it at their boot:

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant GW as openshell-gateway
  participant D as driver
  participant EG as atenet egress
  participant SU as agent, supervisor container
  participant SB as agent, sandbox container

  GW->>D: CreateSandbox or StartSandbox: the launch authentication, the generation
  Note over GW,D: the launch: auth.json, runtime-descriptor.json and the gateway CA for the supervisor, bootstrap.json and a new TLS pair for the sandbox, the main-process spec, the actor uid as a resource claim. In memory, as the ticket of this start
  Note over D,EG: CreateActorEgressPolicy on the first create, then ResumeActor
  Note over SU,SB: the boot: each agent asks the driver for its part, and again 1 s after a question that failed
  SU->>EG: POST /v1/agent, a box from the key of the supervisor container: ask, the actor uid, a key for the question
  Note over EG,SU: TLS to the host and port of network.launch_host. The egress answers with a certificate of its own CA, which the agent verifies with /run/ate/egress-ca.pem
  EG->>D: the same request with Authorization: Bearer <actor JWT>, over TLS
  Note over D,EG: the https rule of the EgressPolicy replaces the header with the actor JWT, audience = the driver, 600 s. The egress verifies the driver's certificate against the roots of the install
  Note over GW,EG: the driver verifies the JWT against the IdP's JWKS: signature, issuer, audience, expiry, sub = actor/<atespace>/<name>. The uid of the token must be the uid of the ticket and the uid in the box
  SB->>D: ask, in a box from the key of the sandbox container, with the directory that the workload starts in
  D-->>SB: the sandbox's manifest, in a box for the key of that question. It names the address 169.254.17.2:17777
  D-->>SU: the supervisor's manifest, in a box from the driver's key to the key of the question. The box names the actor uid and the supervisor container, and the command names the working directory
  SU->>SU: open the box, check the actor uid and the container, write the files with mode 0600, start openshell-supervisor
  Note over EG,SU: the supervisor's probe gets 200 while openshell-supervisor runs
  SU->>GW: ConnectSupervisor through the egress (tlsPassthrough rule), "supervisor session: accepted"
  SB->>SB: wait until 169.254.17.2:17777 listens, write the files, start openshell-sandbox, which checks the claim against /run/ate/actor-uid
  Note over SU,SB: the sandbox's probe gets 200 while openshell-sandbox runs
  Note over GW,D: ResumeActor returns. The driver checks that it handed out both parts of the launch, and drops the ticket
  SB->>SU: dial 169.254.17.2:17777, serve TLS, "Isolation boundary attached"
  SU->>GW: configuration report, Ready
```

Seven things make this safe:

1. The egress mints the actor JWT only for that actor's own request, so the
   driver knows which actor asks without a shared secret in any image. The
   token goes to the driver over TLS, and the egress verifies the driver's
   certificate first.
2. The driver takes a request only in a box from the key of a container. The
   agent of the container has that key from its environment, and its child
   and the workload do not. So another process of the actor gets nothing from
   the driver and tells it nothing.
3. The key of a container is the same in each sandbox, so the box names the
   uid of its actor next to its version, and the driver refuses a box with
   the token of another actor on it before it reads more. A request of one
   actor, sent again for another one, changes nothing.
4. The driver hands out a launch only while a start of that actor is under
   way, and each part in a box from its own key to the key of the question.
   That key is the agent's alone, and it makes a new one for each question.
   So the egress, which ends the TLS of the hop, gets the box and not the
   launch, and the
   agent takes a reply from the driver's key only, which the template gives
   it, and only as the answer to a question that it sent.
5. The box of a reply names the uid of the actor and the container that the
   driver made it for, and the agent takes no reply for another one. A
   reader of the template has the keys of the containers and can
   make a question in the place of an agent's. The reply to it names the
   actor of its token and the container of its key.
6. The launch is bound to the actor's uid: the endpoint refuses a token whose
   `actor.ate.dev` uid is not the ticket's, and the sandbox refuses a
   bootstrap whose `substrate.actor_uid` claim does not match
   `/run/ate/actor-uid`, so material for an earlier actor of the same name is
   never accepted.
7. The driver keeps no credential of a sandbox on disk: its state directory
   has the names of the sandboxes only.

A boot that is no start of the driver, such as a Substrate-side resume, gets
nothing. The driver answers 404 to each question while no start of the actor
is under way (`src/endpoint.rs`).

The endpoint checks the token, the atespace and the registry before it reads
the body of a request. It reads 64 KiB at most, for 10 s at most.

The limits of this, the one bundle of roots that the egress verifies the
driver against, the keys of the
agents in each template, one uid for the agent and the workload, and the
TLS key of the boundary inside each snapshot, are in
[shortcomings.md](shortcomings.md).

## What a snapshot is, and what it is not

A snapshot is the rootfs upper layer of each container: the files that the
container wrote. It holds no memory and no process, so the two agents, the
two OpenShell processes and the workload are not in it, and each resume boots
new ones. It is not a health check either: Substrate
reports an actor `RUNNING` whatever runs inside it. Two things cover that
here. An agent tells the driver when its child ends, and the gateway shows
Error. And the probe of a container passes only while the child of its agent
runs or when the driver has a report, so a boot whose agents get no launch
fails at the probe timeout.
Read the worker pod's log after a start: `Runtime-initiated Sandbox
Protocol listener ready`, `Isolation boundary attached` and `PROC:LAUNCH` are
the signs of a healthy actor.

Templates are never garbage-collected. The driver's content-hash naming keeps
their number equal to the number of distinct sets of image, size and
configuration.
