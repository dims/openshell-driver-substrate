# Architecture

This page describes the parts of the driver, its record, the lifecycle,
the sequences, the network policies and the credentials.
[Words](handoff.md#words) gives the meaning of each word. The limits of
the design are in [shortcomings.md](shortcomings.md), by number.

## In one paragraph

The driver serves OpenShell's `ComputeDriver` calls in the gateway process
and turns them into calls on Agent Substrate. One sandbox is one actor:
one microVM with one container. The container holds the agent,
`openshell-sandbox` and the workload. The supervisor of the sandbox is an
instance in a member of the supervisor pool, outside the actor.
`openshell-sandbox` reaches its instance through the relay, Substrate's
egress and a front. The driver keeps a record of each sandbox with the
launch of its current boot. Each create and each start is a boot, because
a snapshot holds files and no memory.

## The big picture

![The parts and the path of a boot. One actor is one microVM with one container: openshell-sandbox with the workload, and the agent with its relay. Arrow 1, the launch: the agent asks the driver in the gateway pod through atenet-egress, which adds an actor JWT. Arrow 2, the tunnel: the relay reaches a front through atenet-egress. The front asks the driver and connects to a member. The member has a session with the gateway, mounts the Secret of the supervisor token and dials the hosts that a policy allows.](img/overview.svg)

| Part | Code | What it does | Who runs it |
|---|---|---|---|
| Gateway | `gateway/`, with OpenShell at the pin | Serves the CLI, keeps the sandboxes in its database, signs each launch and hosts the pool | The operator: Deployment `openshell-gateway`, one pod, in the namespace of the atespace |
| Driver | `src/` | Serves the `ComputeDriver` calls, the endpoint of the agents and the API for the front. Keeps the records | The gateway process |
| Agent with the relay | `agent/`, `wire/` | The first process of the container. Gets the manifest, starts `openshell-sandbox` and carries its connection out of the actor | Substrate, in each actor, from an image volume |
| `openshell-sandbox` | OpenShell | Isolates the workload and sends its network calls to the instance | The agent, as its one child |
| Member | OpenShell: `openshell-supervisor --mode=shared` | Holds the instance of each sandbox whose route it owns | The operator: Deployment `openshell-supervisor`, 2 pods, namespace `openshell-supervisor` |
| Front | `front/` | Admits the connection of a relay and splices it to the owner of its route | The operator: Deployment `openshell-front`, 2 pods, namespace `openshell-supervisor` |
| Substrate | Agent Substrate at the commit in `substrate.rev` | The control API, the IdP, the egress, and the workers that boot the microVMs | The operator: namespace `ate-system`, and the worker pool `openshell-microvm` |

Three statements about trust matter most:

1. **What the actor does not hold.** The manifest has the bootstrap file
   of `openshell-sandbox` and the TLS pair of the boundary. It also has
   the client certificate of the boot. The tokens of the supervisor and
   the key of the proxy CA go to the pool only (`src/plan.rs`,
   `src/launches.rs`). The actor gets no member address.
2. **What the front admits.** A connection needs a client certificate
   that the CA of the agents signed. The driver then admits it only for
   a `launched` route whose record has the SHA-256 of that certificate
   (`src/frontapi.rs`).
3. **Where workload traffic leaves.** A member makes each connection that
   the policy of a sandbox allows, from its own pod. The `EgressPolicy`
   of an actor has two rules only: the endpoint of the agents and the
   front (`egress_rules` in `src/shape.rs`).

## Components

### The gateway process

`gateway/` builds the binary `openshell-gateway-substrate`: OpenShell's
gateway with the driver registered as `substrate`
(`gateway/src/main.rs`). The gateway selects the driver with
`compute_driver = "substrate"`. Its table `[openshell.drivers.substrate]`
names `config_file`, `supervisor_namespace` and
`supervisor_token_secret`.

- `build` refuses a gateway that does not sign its launches. The gateway
  signs with `gateway_jwt`, or with the local signing keys of an OpenShell
  package.
- `uses_shared_supervision` returns true. So the gateway hosts the pool,
  and each launch of the driver puts an instance into it.
- `startup::start` opens the two listeners of the driver in the gateway
  process. Both show the certificate of `network.launch_tls_cert_file`.
- A task writes each supervisor token of the gateway into the Secret that
  the members mount (`gateway/src/token.rs`). After a write that failed,
  it tries again 5 s later.
- The gateway process ends when the server of the two listeners ends. It
  also ends when the delivery of the token ends with no shutdown.

| Listener | Setting | Port in the harness | Who connects | How the peer is known |
|---|---|---|---|---|
| Gateway | `bind_address` in the file of the gateway | 17670 | The CLI and the members | OpenShell's rules |
| Endpoint of the agents | `network.launch_listen` | 17790 | Substrate's egress, for an agent | The actor JWT and the box of the agent ([Credentials](#credentials)) |
| API for the front | `relay.api_listen` | 8444 | A front | TLS 1.3 with a client certificate of `relay.front_ca_file` whose only name is `relay.front_client_name` ([Security 11](shortcomings.md#security)) |

The harness runs one gateway pod (`harness/gateway/deployment.yaml.tmpl`).
The database of the gateway is on the volume `openshell-gateway-data`, and
the records are on the volume `openshell-driver-state`.

### The driver

`SubstrateComputeDriver` in `src/driver.rs` serves the calls. Each module
of `src/` has one job:

| Module | What it holds |
|---|---|
| `lib.rs` | The list of the modules, and `ateapi`, the client code from Substrate's proto at the pin |
| `startup.rs` | The start of the driver: one list of the atespace, the records, the keys, the two listeners, the recovery |
| `config.rs` | The configuration file as typed values, and its checks |
| `driver.rs`, `driver/stop.rs` | Each `ComputeDriver` call as `ateapi.Control` calls, and the calls of a stop |
| `lifecycle.rs` | Which calls a start and a stop send, by the state of the actor |
| `order.rs` | One turn at a time for the calls that change one sandbox |
| `shape.rs` | The template, its name, the egress rules, and the refusals of a request |
| `limits.rs` | Kubernetes quantity strings as millicores and bytes, and the size of a microVM |
| `plan.rs` | The launch of one generation: the manifest and the registration. No other module names OpenShell's boundary types |
| `layout.rs` | The paths, the ports and the addresses inside the actor |
| `keys.rs` | The key of the agent, made from the key of the driver |
| `tickets.rs` | The launch of a start that is under way, and the report of its agent, in memory |
| `endpoint.rs` | The endpoint of the agents: `POST /v1/agent` |
| `jwt.rs` | The check of an actor JWT against the keys of the IdP |
| `leaf.rs` | The client certificate of a relay, signed with the CA of the agents |
| `launches.rs` | The instance of each sandbox in the pool: the launch, the withdrawal, the stop of a boot, the recovery |
| `supervision.rs` | What the pool says about an instance, as one reading |
| `verdict.rs` | The watcher of a boot, the cause of a failure, and the call that the driver owes for it |
| `frontapi.rs` | The API for the front: `/v1/admit` and `/v1/terms` |
| `registry.rs` | The records |
| `conditions.rs` | The conditions that the gateway derives a phase from |
| `watch.rs` | `watch_sandboxes` as a poll of `ListActors`, and the platform events |
| `substrate.rs` | The client of `ateapi.Control`: the reads, the writes, the deadlines |
| `fake.rs`, `driver/sequences/` | An in-memory `ateapi.Control` for tests, and the tests of each sequence |

A create, a start, a stop and a delete of one name run one at a time
(`src/order.rs`). A question of an agent, a question of a front, a get and
a list take no turn.

### The record of the driver

The driver keeps one file for each sandbox:
`<state_dir>/sandboxes/<actor>.json` (`src/registry.rs`). A write goes to
a temporary file. Then the driver syncs it, renames it and syncs the
directory, before the call that made the change returns.

| Field | Content |
|---|---|
| `name` | The gateway's name of the sandbox |
| `actor_uid` | The uid of the actor of the sandbox, while the record has no launch |
| `workdir` | The working directory of the first boot. Each later boot must name the same one |
| `launch` | The launch of the current boot: `sandbox_id`, `actor_uid`, `generation`, `route`, `leaf_sha256`, `tls_spki`, `workdir`, `state`, `activation_uid`, `cut_resume` |
| `failed` | The cause: `actor_uid`, `route`, `generation`, `text`, `source` (`supervisor` or `agent`), `activation`, `owes` (`suspend` or `revert`: the call that the driver must still send for that boot), `superseded` (a later launch took the place of the launch of this cause) |
| `stop` | The explicit stop: `actor_uid`, `target`, `confirmed` |

A launch has one of four states:

| State | Meaning | What moves a launch there |
|---|---|---|
| `launching` | The record is on the disk, and the pool did not answer yet | The first question of the agent of a boot |
| `launched` | The pool has the instance. The driver admits the route | The pool took the registration. Also a stop that failed, when a read shows the same boot running |
| `stopping` | A stop of the boot is under way. The driver admits no connection for the route, and the front keeps the open ones | A stop of the gateway, and the stop that a start makes of the boot before it. A `launching` launch stays `launching` |
| `retired` | The boot is over, and the route is withdrawn | The list below this table |

A launch becomes `retired` with one of these:

- A confirmed stop, and the stop that a start makes of the boot before it.
- A verdict, a report of an agent, or a delete.
- A start that failed, when a read shows the boot over.
- A poll of the watch that shows the boot over.
- A registration that the pool did not take.
- A stop that reads the actor `CRASHED`, or on another activation than its
  target.
- A read that shows a later actor of the name, or no actor at a create.
- The start of the driver, for a launch that it finds `launching`.

The start of an actor that is `RESUMING` sends no stop. Its launch takes the
place of the earlier one in the record with no `retired` write, and the
driver withdraws the earlier route.

A record holds no token and no private key. Of the client certificate it
has the SHA-256 (`leaf_sha256`) and the public key (`tls_spki`). The
launch of a start that is under way is a ticket, in memory only
(`src/tickets.rs`). So a restart of the gateway process ends each start
that is under way. The first row of
[Loss and recovery](#loss-and-recovery) says what the driver does with its
records when it starts. A record file that the driver cannot read fails
the start of the driver ([State and recovery 9](shortcomings.md#state-and-recovery)).

### Template synthesis

`template` in `src/shape.rs` builds the `ActorTemplate` of a sandbox from
the configuration, the image and the size. `name` calls it `oshs-` and 8
bytes of the SHA-256 of its encoding. So each create with the same inputs
gets the same template, and `ensure_template` in `src/driver.rs` takes
`AlreadyExists` as a pass. Nothing of one sandbox is in a template.

| Part of the template | Value |
|---|---|
| Worker selector | `substrate.worker_selector` |
| Container | One, named `sandbox`, from the image of the request. `request` refuses an image with no digest |
| Command | `/opt/openshell-substrate/agent` with its arguments: the endpoint, the public key of the driver, the paths and the ports of `src/layout.rs`, and the uid and gid of the workload |
| Environment | `OPENSHELL_SUBSTRATE_AGENT_KEY`: the key of the agent (`src/keys.rs`) |
| Wakeup probe | `GET /healthz` on port 17902, with a timeout of 120 s |
| Security context | uid 0 and gid 0. The capabilities `CHOWN`, `DAC_OVERRIDE`, `SETGID`, `SETPCAP` and `SETUID`, and no other |
| Volumes | `agent`, the image `images.agent`, at `/opt/openshell-substrate`. `runtime`, the image `images.sandbox`, at `/.openshell/runtime`. `identity`, at `/run/ate`, with the files `actor-uid` and `egress-ca.pem` |
| Snapshot | `preferred_fidelity` is `ROOTFS`, and the golden snapshot is `DISABLED` |
| Resources | The CPU and memory limits of the request, or `size.default`. `request` refuses a limit above `size.largest` |

`request` also refuses a GPU and a user namespace. It refuses a resource
request, `agent_socket_path` and `platform_config`. It refuses a policy
that names another uid or gid than `workload.uid` and `workload.gid`. The
table of [What a gateway user loses](shortcomings.md#what-a-gateway-user-loses)
has a row for each.

### The supervisor pool

The driver has one mode: the supervisor of each sandbox is in the pool. No
setting selects another mode: `uses_shared_supervision` in
`gateway/src/main.rs` answers true each time, and the configuration of the
driver has no key for a mode.

The pool is OpenShell's. The gateway hosts it, and each member is stock
`openshell-supervisor` in shared mode. The driver gets the pool from the
gateway as a `SharedSupervision`, and uses these calls of it
(`src/launches.rs`, `src/verdict.rs`, `src/frontapi.rs`):

| Call | What the driver uses it for |
|---|---|
| `launch` | Registers the instance of one boot under its route. The pool gives the route to a member, which is its owner |
| `withdraw` | The pool stops the instance of the route |
| `supervision` | Whether the pool supervises the instance of a route, for the watcher of a boot |
| `controller().observed` | What the member reports about the instance, for the first reading of a launch and for the watcher |
| `controller().pool_view` | The desired routes, the expired routes, the owner and the epoch of each route, and the runtime address of each member |

A registration is a `SandboxInstanceRegistration` (`src/plan.rs`). It has
the route, the id and the name of the sandbox, and the runtime descriptor.
It has the credentials of the supervisor for this generation, and the
proxy CA with its key. It also has the main process spec, the working
directory and the name of the image. Each launch gets a route of its own
from `new_route_handle`.

The harness runs two members (`harness/gateway/supervisor.yaml.tmpl`). A
member dials the gateway with the supervisor token of its token file, and it
listens for the fronts on the runtime port 5500. It has no ServiceAccount
token. It runs as uid 65534 with a read-only root file system, and its
session files are in a memory volume.

Which member gets an instance, and when a route gets another owner, are
OpenShell's rules: see [(Experimental) Multi-tenant supervisor][openshell-ha].

### The front

`front/` is a TLS server between Substrate's egress and the members. It
has no dependency on OpenShell or on Substrate. Before it splices a
connection, it does these checks in order (`front/src/front.rs`):

1. The limit of 256 handshakes at one time. A connection above it gets a
   close before TLS.
2. The TLS 1.3 handshake, with a client certificate that a CA of
   `--client-ca` signed (`front/src/tls.rs`). A handshake has 5 s.
3. The limits of the opens in progress: 4 for one client certificate,
   then 64 in all.
4. OpenShell's routing preface: the bytes `OSRP`, version 1 or 2, and a
   route of 16 to 64 bytes of `a-z`, `0-9` and `-` (`front/src/preface.rs`).
5. `POST /v1/admit` to the driver, with the route and the SHA-256 of the
   client certificate. The driver answers `403` unless the route is
   `launched` and the hash is the one of the record. The pool must have
   the route as desired and not expired, with an owner that is a member
   and does not leave (`decide` in `src/frontapi.rs`).
6. The address of the answer has the member port. The front dials no
   other port.
7. The member accepts the route. After a redirect the front asks the
   driver again, and it dials only an address that both name. It dials
   two members at most.
8. The table of the front takes the pair under the epoch of the answer. A
   pair is the connection of one client with its connection to a member. The
   table refuses a route that an answer to `/v1/terms` called gone, and an
   epoch below one that it knows (`front/src/table.rs`).

Then the front answers a version 2 client with an accept that has no member
address. A version 1 client gets no answer. The front then copies the bytes
both ways. From the end of the handshake to that point it has 1500 ms
(`--open-deadline-ms`).

The front does not read the pool. The driver names the owner in each answer
to `/v1/admit`: the runtime address of the member, the epoch, and a tag of
the owner. Each 2 s the front sends the routes that it has in use to
`POST /v1/terms`. The driver answers `gone` for a route with no record, and for a
`retired` or `launching` launch. That answer closes each pair of the route.
A greater epoch closes the pairs of a lower one. A `stopping` route is
`live` with no epoch, which closes nothing. A call that fails closes
nothing. A front is ready after the first answer to its terms call.

`front/contract/` has the body of each request and of each reply. The
tests of the front read these files.

| File | Fields |
|---|---|
| `admit-request.json` | `route`, `leaf_sha256` |
| `admit-200.json` | `address`, `epoch`, `owner` |
| `admit-403.json` | `reason` |
| `terms-request.json` | `routes` |
| `terms-200.json` | `boot`, `revision`, and `routes`: for each route `state` (`live` or `gone`), `epoch`, `owner` |
| `terms-500.json` | `reason`: the driver cannot read its records |

### Substrate control plane

The driver uses Substrate through `ateapi.Control` of `ate-api-server`
(`src/substrate.rs`). In the harness the address is
`api.ate-system.svc:443`, over TLS, with a ServiceAccount token as the
bearer token. The AccessPolicy `default` of the atespace gives that
ServiceAccount the role `editor`
(`harness/gateway/access-policy.yaml.tmpl`).

| Calls | The driver uses them for | Deadline |
|---|---|---|
| `GetAtespace`, `CreateAtespace` | `ensure_workspace` | 30 s |
| `CreateActorTemplate` | The template of a create | 30 s |
| `CreateActor`, `GetActor`, `ListActors` | The actor of a sandbox, each read, and the watch | 30 s |
| `CreateActorEgressPolicy`, `GetActorEgressPolicy`, `UpdateActorEgressPolicy` | The two egress rules of an actor | 30 s |
| `ResumeActor`, `SuspendActor`, `RevertActor`, `DeleteActor` | A boot, a stop, the way back from `CRASHED`, and a delete | 360 s |

Each call that changes an actor names the uid of the actor: the one of a
read, or for a delete the one of the record. A suspend and a revert also
name the version of that read. Substrate refuses a call whose guard does not
match the actor.

The design depends on these parts of Substrate. Its
[architecture][substrate-arch] and its [API][ateapi] describe them.

| Part of Substrate | What the driver depends on |
|---|---|
| IdP | The JWKS that verifies an actor JWT (`tokens.jwks_url`). The driver keeps a set of keys for 300 s at most |
| `atenet-egress` | The only way out of an actor. It applies the `EgressPolicy` named `default`, with an `https` rule and a `tls_passthrough` rule |
| Worker pool | `WorkerPool` `openshell-microvm` with the sandbox class `microvm` (`harness/manifests/openshell-microvm-pool.yaml.tmpl`) |
| Actor network | The actor has the address `169.254.17.2`. Substrate's resolver is at `169.254.17.1:53` |
| Identity volume | Substrate writes `/run/ate/actor-uid` and `/run/ate/egress-ca.pem`, from the trust bundle `egress-mitm.ate.dev` |
| Wakeup probe | `ResumeActor` returns after the probe answers 200. A probe with no 200 in its timeout crashes the actor |

### Inside the microVM

An actor has one container. Its first process is the agent, a static
binary from the image volume `agent`. `openshell-sandbox` is in the image
volume `runtime`. So the image of a sandbox needs no file of OpenShell and
no file of this driver.

| Step | What the agent does | Code |
|---|---|---|
| 1. Start | Reads the uid of the actor from `/run/ate/actor-uid`, and binds the probe port | `run` in `agent/src/run.rs` |
| 2. Root phase | Points `/etc/resolv.conf` at `127.0.0.53`. Makes `/dev/shm/openshell-substrate`, mode 0700, in a tmpfs that is not the file system of `/`. Makes `/run/openshell-supervisor-ca`. Makes `/sandbox` for an image that starts in `/`. Then it becomes the uid and gid of the workload, with no group, no capability and `no_new_privs` | `agent/src/rootphase.rs` |
| 3. Keys | Makes itself not dumpable. Makes the TLS key of the relay, ECDSA P-256, in memory | `boot`, `relay::Key::generate` |
| 4. Question | Sends `POST /v1/agent` to the endpoint, again after 1 s, until it has a manifest. A `409` ends the questions | `part`, `ask`, `post` |
| 5. Child | Binds the relay, writes the files of the manifest into the private directory, and starts `openshell-sandbox`. The child does not get the key of the agent | `start`, `child::start` |
| 6. Probe | Answers 200 while the child runs, after the driver took a report, and after a `409` ended the questions. At each other time it holds the request for 100 ms and answers 503 | `Passes::wait` |
| 7. End of the child | Ends each other process of the container, stops the relay and removes the files. It reports the generation, a text and the exit code to the driver. The report goes again each 30 s, or after 1 s when the driver gave no answer or a 5xx | `part`, `boot` |

A container that can start no child reports that too. So its probe answers
200, `ResumeActor` returns, and the driver fails the start with the report.
An agent whose drop from root fails ends with no report ([Lifecycle
5](shortcomings.md#lifecycle)).

Two more parts are in the container:

- **The relay** (`agent/src/relay.rs`) runs in the process of the agent.
  It listens on `169.254.17.2:17777` and takes a connection from the
  address of the actor only. For each connection it asks Substrate's
  resolver for the front and opens one TLS 1.3 connection to the front
  through the egress. It verifies the front with the CA of the manifest,
  shows the client certificate of the boot, and copies the bytes both
  ways. A connect and a handshake have 10 s each.
- **`openshell-sandbox`** runs with the bootstrap file of the manifest.
  The bootstrap names a listener of the kind `RuntimeInitiatedTlsTcp`. So
  `openshell-sandbox` dials `169.254.17.2:17777` with the route of the
  boot and serves TLS over that connection. It refuses a bootstrap whose
  claim `substrate.actor_uid` is not the content of `/run/ate/actor-uid`.
  What it does for the workload is in OpenShell's
  [architecture][openshell-arch].

## Lifecycle

![The phases of a sandbox and the states of its launch. Phases: a create or a start boots the actor, and the sandbox is Ready. A stop suspends the actor, and the sandbox is Stopped. A verdict of the watcher, a report of an agent or a crashed actor gives Error. A stop, then a start, is the way back. A delete removes the actor. Launch states: launching, then launched when the pool took the registration. Then stopping when a stop begins, and retired when the boot is over.](img/lifecycle.svg)

| `ComputeDriver` call | In Substrate | In the pool and in the record |
|---|---|---|
| `get_capabilities` | No call | Names the driver `substrate`, and requires the capability `openshell.compute.launch-authentication` of the gateway |
| `validate_sandbox_create` | No call | `shape::request` accepts or refuses the spec |
| `create_sandbox` | `CreateActorTemplate`, `CreateActor`, `GetActor`, `CreateActorEgressPolicy`, then `ResumeActor`. For a record that names an actor, a `GetActor` takes the place of `CreateActor`. After `AlreadyExists` for the policy, `GetActorEgressPolicy` and `UpdateActorEgressPolicy` follow | Writes the record and keeps the uid of the actor. Puts the ticket. The boot registers the instance. A create does not wait for a worker with room |
| `start_sandbox` | `GetActor` and `GetActorEgressPolicy`, then `ResumeActor`. `SuspendActor` goes first for a `RUNNING` or `SUSPENDING` actor, and `RevertActor` for a `CRASHED` or `REVERTING` one. The driver refuses an actor whose egress policy has a plain `http` rule for the endpoint | Puts the ticket. Makes the launch of the boot before it `stopping`, and withdraws its route after the stop calls, before `ResumeActor`. Waits up to 120 s for a worker with room |
| `stop_sandbox` | `GetActor`, then `SuspendActor` with synchronous durability, or `RevertActor` for a `CRASHED` or `REVERTING` actor | [An explicit stop](#an-explicit-stop) |
| `delete_sandbox` | `DeleteActor` with the uid of the record. For a record that names no actor, one `GetActor` gives the uid | Retires the launch, withdraws the route, and removes the record and the ticket |
| `get_sandbox`, `list_sandboxes` | `GetActor`, `ListActors` | Reads the record before and after the read of Substrate. When the record changed, the driver reads again: 3 reads at most |
| `watch_sandboxes` | `ListActors` each 2 s | Sends what changed, and the platform events. Retires the launch of a boot that Substrate ended |
| `ensure_workspace` | `GetAtespace`, then `CreateAtespace` when the atespace is not there | Nothing |
| `delete_workspace` | No call | Nothing: one atespace serves each workspace |
| `suspend_sandbox`, `authenticate_sandbox` | No call | `Unimplemented` |

`resume` in `src/driver.rs` sends `ResumeActor` again after an `ABORTED`
that says that the resume lost the claim of a worker, with the event
`ClaimLost`. The fourth lost claim in a row fails the call. While a start
waits for room, it sends the call again each 2 s, and the first wait sends
the event `WaitingForRoom`. An answer of no room sets the count of lost
claims to 0.

The gateway can send the start of a sandbox in Starting again, with the
generation of the first call. For that start the driver reads the actor and
its egress policy. It sends no call that changes the actor, and it makes no
launch (`Launches::started`). The conditions are: the launch is `launched`
and has that generation, the actor runs with the activation of that launch,
and the record has no stop. The costs of each other start of an actor that
runs are in [Lifecycle 2](shortcomings.md#lifecycle).

The driver reports conditions, and `derive_phase` in OpenShell makes the
phase from them. The first row that matches counts
(`actor_state_conditions` in `src/conditions.rs`):

| State of the actor, and the record | Conditions | Phase by `derive_phase` |
|---|---|---|
| `DELETING` | `Ready=False` with `ActorDeleting`, and the flag `deleting` | Deleting |
| No state | `Ready=Unknown` | Provisioning |
| A stop that is not confirmed, or `RUNNING` with a `stopping` launch | `Suspended=False` with `PodNotTerminated` or `PodTerminating`. The row of the cause follows when the record has one | Provisioning, or Error with a cause |
| A cause of this actor that no stop acknowledged and no later launch superseded | `Ready=False` with `SupervisorFailed`, `NoChild` or `WorkspaceValidationFailed`, and the text of the cause | Error |
| `RUNNING` with no `launched` or `stopping` launch of its boot | `Ready=False` with `NoLaunch` | Error |
| `RUNNING` | `Ready=True` with `ContainerRunning` | Ready |
| `SUSPENDING` | `Suspended=False` with `PodTerminating` | Provisioning |
| `SUSPENDED` with a confirmed stop or with a snapshot | `Suspended=True`, and `Ready=False` with `ContainerStopped` | Stopped |
| `SUSPENDED` with neither | `Ready=False` with `DependenciesNotReady` | Provisioning |
| `RESUMING`, `REVERTING` | `Ready=False` with `ContainerStarting` | Provisioning |
| `CRASHED` | `Ready=False` with `ActorCrashed` | Error |

The gateway then applies rules of its own
(`crates/openshell-server/src/compute/mod.rs` in OpenShell). It sets
Starting and Stopping for a start and a stop that it sent. It keeps a
Stopped sandbox Stopped until its next start, whatever the driver reports.
It keeps Error and Completed too, until a stop or a start that it takes. It
refuses the start of a sandbox in Error: the way out is `stop`, then
`start`. Two kinds of Error are exceptions: one of the main process, and one
of a provisioning timeout whose cleanup is complete. It answers the start of
a Ready sandbox with no call on the driver.
`driver_reports_runtime_readiness` is false, so the gateway shows Ready only
with the session of the supervisor.

### An explicit stop

A `stop_sandbox` is an explicit stop (`src/driver/stop.rs`). The record
has it as `stop`, with a target and the flag `confirmed`.

1. The driver writes the mark of the stop, not confirmed, before its first
   read. It does so only for a record that names an actor and has no
   `launching` or `launched` launch.
2. It reads the actor (`GetActor`). It refuses the stop of an actor that is
   `RESUMING`, `DELETING` or of no state. For `RESUMING` and `DELETING` it
   removes the mark. After a read of no state the mark stays.
3. One write makes a `launched` launch `stopping`, and puts the mark into a
   record that has none. That write comes before `SuspendActor` and
   `RevertActor`.
4. It decides by the read (`stop` in `src/lifecycle.rs`). The first row that
   matches counts. A row that sends a call needs a read with a version: with
   none, the stop sends no call and fails with `Unavailable`:

   | Read of the actor | Step |
   |---|---|
   | Another activation than the one of the target | No call. The launch of the target is retired, and the stop fails with `FailedPrecondition` |
   | `SUSPENDED` | No call. The stop is confirmed |
   | `CRASHED` | The driver retires the launch and withdraws its route. Then `RevertActor`. The target is a revert from then on, and the stop suspends nothing after it |
   | `REVERTING` with an activation, after this stop began a revert with none | No call. The stop fails with `FailedPrecondition` |
   | `REVERTING` | `RevertActor`, with the same change of the target |
   | `RUNNING` or `SUSPENDING`, after this stop sent `RevertActor` | No call. The stop fails with `FailedPrecondition`: it ends no later boot |
   | `RUNNING` or `SUSPENDING`, with an activation | `SuspendActor`. That activation is the target from then on |
   | `RUNNING` or `SUSPENDING` with no activation | No call. The stop fails with `Unavailable` |

5. Each call names the uid and the version of its read. After `ABORTED`
   from Substrate the driver reads and decides one more time.
6. When the actor stopped, one write confirms the stop, retires the launch
   and ends a call that the driver owes for this actor. Then the driver
   withdraws the route.

A confirmed stop acknowledges the cause of the sandbox. The sandbox then
shows Stopped, with the text of the cause as its message.

A stop whose call fails reads the actor one more time (`Stop::failed` in
`src/launches.rs`). The first case that matches counts:

- A read that shows the actor stopped confirms the stop.
- A read that shows the boot over retires the launch: the actor is gone,
  `SUSPENDED`, `CRASHED`, or a later one of the name.
- A read that shows another activation than the one of the target retires
  the launch and removes the mark.
- A read that shows the boot of the target running makes the launch
  `launched` again. The launch must name its activation.
- Each other read leaves the launch `stopping`.

In each case but the first and the third, the mark stays not confirmed
([Lifecycle 12](shortcomings.md#lifecycle)).

## Sequences

### A boot: create or start

![A boot in numbered steps, by component: gateway, driver, ate-api-server, the agent in the actor, atenet-egress, the pool and a member. The gateway calls the driver. The driver puts the ticket and sends ResumeActor. The agent asks through the egress. The driver signs the client certificate, writes the record, registers the instance and answers with the sealed manifest. The agent starts openshell-sandbox, and the probe answers 200. ResumeActor returns. openshell-sandbox then dials its instance through the relay and a front.](img/boot.svg)

1. The gateway calls `create_sandbox` or `start_sandbox` with the launch
   authentication of one generation (`src/driver.rs`).
2. A create makes the template, the actor and the egress policy
   (`ensure_template`, `create_sandbox`, `shape::egress_rules`).
3. `plan::launch` makes the launch: a route, the TLS pair of the boundary
   and a proxy CA. `Tickets::put` keeps it as the ticket of this start.
4. A start of an actor that has a boot ends that boot first
   (`lifecycle::start`).
5. The driver sends `ResumeActor` with the uid of the actor (`resume`).
   Substrate boots the microVM and asks the wakeup probe.
6. The agent does its root phase and asks: `POST /v1/agent`
   (`agent/src/run.rs`). The question names the working directory, the
   public key of the relay and the key of the question.
7. Substrate's egress ends the TLS of the agent and puts the actor JWT on
   the request. It sends the request to the driver over TLS (the `https`
   rule).
8. The endpoint checks the request (`Endpoint::answer`). The first
   question of a boot starts `Launches::launch` in a task of its own.
9. `Launches::launch` signs the client certificate (`src/leaf.rs`),
   writes the record as `launching`, and registers the instance with the
   pool.
10. The driver waits up to 3 s for the first reading of the instance. It
    writes the record as `launched` and starts the watcher of the boot.
11. The endpoint seals the manifest for the key of the question
    (`Manifest::seal` in `wire/src/lib.rs`). A question waits up to 6 s
    for it, then gets `503` and comes again.
12. The agent opens the manifest, binds the relay, writes the files and
    starts `openshell-sandbox`. Its probe answers 200.
13. `ResumeActor` returns. The driver keeps the activation uid of the boot
    in the record and drops the ticket (`Start::end`).
14. `openshell-sandbox` dials its instance through the relay, the egress
    and a front. The gateway has the session of the supervisor, and the
    sandbox is Ready.

When the pool does not take the registration, the driver retires the
launch. The start fails with `the supervisor pool did not take the
sandbox:` and the cause. A start is one try ([Lifecycle 5](shortcomings.md#lifecycle)).

### Reaching the workload, and its egress

![How an exec reaches the workload, and how the traffic of the workload leaves. The CLI calls the gateway on port 17670. A member has a session with the gateway. openshell-sandbox connects to the relay at 169.254.17.2:17777. The relay opens TLS through atenet-egress to a front on port 8443, with the client certificate of the boot. The front asks the driver on port 8444 and connects to the runtime port 5500 of the owner. The TLS of the boundary runs from the member to openshell-sandbox inside that path. The member dials the hosts that the policy allows, under the NetworkPolicy supervisor-egress.](img/data-path.svg)

- **In.** `openshell sandbox exec` goes to the gateway. The gateway sends
  it to the member that owns the route, and the instance sends it to
  `openshell-sandbox` over the connection of the boundary. That connection
  is the one that `openshell-sandbox` opened through the relay, the egress
  and a front. The TLS of the boundary is inside it: the relay, the egress
  and the front copy its bytes and cannot read them. The workload has no
  other way in (the row Ingress of
  [What a gateway user loses](shortcomings.md#what-a-gateway-user-loses)).
- **Out.** `openshell-sandbox` sends each network call of the workload to
  its instance. The instance decides by the policy of the sandbox, and the
  member makes an allowed connection from its own pod. Such a connection
  does not pass Substrate's egress. The NetworkPolicy `supervisor-egress`
  limits what a member can dial ([Network policies](#network-policies)).
  With `network.host_gateway_ip`, the registration has the address of
  `host.openshell.internal`. `supervisor-egress` does not let a member dial
  that address (the row `host.openshell.internal` of [What a gateway user
  loses](shortcomings.md#what-a-gateway-user-loses)).

### Suspend and resume

A stop sends `SuspendActor` with synchronous durability. Substrate
answers after the snapshot is in durable storage. A `CRASHED` actor gets
`RevertActor`, which makes it `SUSPENDED` at its durable snapshot.

A start sends `ResumeActor`. Substrate boots a microVM on a worker with
room, with the root file system changes of the snapshot in place. The
steps are the ones of [A boot](#a-boot-create-or-start). The agent, the
relay, `openshell-sandbox`, the workload, the route and the instance are
not the ones of the boot before.

A resume that the driver did not send boots the microVM too. No ticket has
a launch for it. So each question of its agent gets `404` with `no start
of the actor is under way`, and its probe answers 503. Substrate crashes
an actor whose probe gives no 200 in 120 s. A `start` after that reverts
the actor and boots it ([Lifecycle 3](shortcomings.md#lifecycle)).

When Substrate suspends an actor with no call of the driver, the next poll
of the watch retires the launch and withdraws the route. The sandbox then
shows Stopped.

### Loss and recovery

![Loss and recovery: which part can fail, and what takes over. The gateway process: the records stay on the disk, and the driver recovers from them at its start. A member: the pool gives the route another owner, or the watcher of the boot writes a verdict. A front: the relay connects again through another front. A worker: the actor is CRASHED, and a stop, then a start, makes a new boot. openshell-sandbox: the agent reports, and the driver suspends the actor.](img/recovery.svg)

The checks that the table names are the fault and security checks of
[handoff.md](handoff.md#fault-and-security-checks).

| Event | What the driver or the pool does | End state |
|---|---|---|
| The gateway process starts again | `startup::start_with` lists the atespace, then opens the records. `recover` withdraws each `retired` route again and removes the record of each actor that is gone. It starts a watcher for each `launched` or `stopping` launch with no cause, and goes on with each call that the driver owes | A sandbox that runs keeps its boot and its route (check N7). The fronts close nothing while the driver does not answer |
| The gateway process ended during a start, after the first question of the agent and before the write of `launched` | The launch is `launching`. `recover` retires it with `cut_resume` and withdraws its route. A task sends `ResumeActor`, with the uid and the version of a read, while a read shows the actor `RESUMING`. A start of that actor gets `Unavailable` until the task ends. A process that ended before the first question leaves no launch of that boot, and the driver sends no call for it | No agent gets the manifest of that boot. Its probe times out, and the actor is `CRASHED` (check N7). After a crash during a create, the gateway keeps the sandbox in Error and takes no delete for it ([State and recovery 10](shortcomings.md#state-and-recovery)) |
| The start of the driver finds actors of the driver mode with a supervisor in each actor (a template `oshl-*`, the tag `dedicated-supervisor`), or its list fails | The start fails before it reads a record or binds a port ([Branches and tags](handoff.md#branches-and-tags), check N16) | The gateway does not start |
| A member ends, and another one gets the route | The pool gives the route an owner with a greater epoch ([Recover from a Supervisor Failure][openshell-ha]). The driver names that owner and that epoch to the front, and the front closes the pairs of a lower epoch. `openshell-sandbox` connects again through the relay | The route has another owner (check N5) |
| The instance of a boot failed, or no member hosts it | The watcher reads the pool each second. A failure needs two equal readings. An instance that no member hosts needs 30 s of such readings. One more reading, with the turn of the actor, makes the verdict. One write retires the launch and keeps the cause. The driver withdraws the route, sends the event `SupervisorFailed`, and suspends the actor of a launch that names its activation | Error, with the actor `SUSPENDED` (check N10). A `stop`, then a `start`, makes a boot ([Lifecycle 4](shortcomings.md#lifecycle)) |
| The instance of a boot exited | Two equal readings and one more with the turn. The driver sends the event `InstanceExited` with the exit code, and the watcher ends | No record changes ([Lifecycle 4](shortcomings.md#lifecycle)) |
| `openshell-sandbox` ends in a boot that runs | The agent reports it. One write retires the launch and keeps the cause, with the source `agent`. The driver withdraws the route, sends the event `NoChild`, and suspends the actor of a launch that names its activation. For a `stopping` launch the report gets `503`, and the agent sends it again | Error, with the actor `SUSPENDED` |
| A container of a start has no child | The agent reports it, and the start fails with the report. The driver reverts the boot that this start made: `RevertActor`, for an actor that is `RUNNING` or `REVERTING` with the activation of that boot | The call fails with `FailedPrecondition` and the report. After a failed create the gateway deletes the sandbox ([Lifecycle 5](shortcomings.md#lifecycle)). The actor is `SUSPENDED` at its durable snapshot when the revert passes |
| A call that the driver owes fails | The driver tries again with the turn of the actor, after a wait that doubles from 1 s to 60 s. It also goes on after its next start. A read that shows the actor gone, `SUSPENDED`, `CRASHED`, on another boot, or a later actor of the name ends the debt with no call | The actor holds its worker until the call passes ([Lifecycle 11](shortcomings.md#lifecycle)) |
| A worker is lost | The driver reports the `CRASHED` actor as Error (check N8). A poll of the watch retires the launch and withdraws the route. A `stop` sends `RevertActor`. The next `start` sends `ResumeActor` | Error, until a `stop` and a `start` |
| A front ends | The driver does nothing. The relay opens one connection to the front for each connection of `openshell-sandbox` | The sandbox stays live (check N4) |
| The name has a later actor than the one of the record | A start and a stop compare the uid of each read with the record. They retire the launch and fail with `FailedPrecondition`. The stop that a start makes of the boot before it fails with `Aborted` | No call goes to the later actor |
| The record changed after a call took what it saw | A call acts only on the boot that it saw before its read. A start or a stop that finds another launch fails with `Aborted` and ends no boot | The later launch stays as it is |
| The gateway cannot write the supervisor token | The write fails with a text that names the cause: no such Secret, no right to patch it, or no answer in 30 s. The gateway writes again 5 s later | No member gets a later token. In the control of check N2 the write was denied for 20 minutes: the sandbox went to Error and did not come back by itself |
| The CA of the agents ends within 24 h | `can_launch` refuses each create and each start | Each boot that runs keeps its certificate until the CA ends ([Security 12](shortcomings.md#security)) |

## Network policies

![The seven NetworkPolicies of the harness. In the namespace openshell-supervisor, no-ingress and no-egress deny all traffic of each pod. atenet-egress reaches the gateway pod on port 17790 (openshell-gateway) and a front on port 8443 (front-from-egress). A front reaches the gateway pod on port 8444 (front-egress) and a member on port 5500 (supervisor-from-front). A member reaches the gateway pod on port 17670, the cluster DNS, public addresses by TCP and the model endpoint of the harness (supervisor-egress). A member has no rule for the Kubernetes API, the Substrate API, a node or a private address.](img/network-policies.svg)

The harness applies seven NetworkPolicies. They hold only with a network
plugin that enforces NetworkPolicy ([Security 13](shortcomings.md#security)).

| Policy | File in `harness/gateway/` | Selects | Allows |
|---|---|---|---|
| `no-ingress` | `supervisor.yaml.tmpl` | Each pod of `openshell-supervisor` | No ingress |
| `no-egress` | `supervisor.yaml.tmpl` | Each pod of `openshell-supervisor` | No egress |
| `supervisor-egress` | `supervisor.yaml.tmpl` | The members (`app: openshell-supervisor`) | Egress to the DNS of the cluster on port 53. To the gateway pod on port 17670. To the pods `app: ollama` of the atespace on port 11434. By TCP to each IPv4 address outside 14 special-purpose blocks |
| `front-egress` | `supervisor.yaml.tmpl` | The fronts (`app: openshell-front`) | Egress to the DNS of the cluster on port 53. To the gateway pod on port 8444. To the members on port 5500 |
| `front-from-egress` | `front.yaml.tmpl` | The fronts | Ingress from the pods `app: atenet-egress` of `ate-system`, on port 8443 |
| `supervisor-from-front` | `front.yaml.tmpl` | The members | Ingress from the fronts, on port 5500 |
| `openshell-gateway` | `deployment.yaml.tmpl` | The gateway pod (`app: openshell-gateway`), in the namespace of the atespace | Ingress from the members on port 17670, from the fronts on port 8444, and from the pods `app: atenet-egress` of `ate-system` on port 17790 |

`harness/manifests/` has no NetworkPolicy. A conformance run adds an
eighth one for its time: `supervisor-to-test-host`
(`harness/conformance/host-servers.yaml.tmpl`) lets the members dial the
address of the test host by TCP.

`no-ingress` and `no-egress` select each pod of the namespace. Each other
pod selector is a label, so a rule covers each member or each front. The
rule for public addresses is an `ipBlock`. No rule lets a member reach
another member or a front, and none lets a front reach another front. Check
N11 of [handoff.md](handoff.md#fault-and-security-checks) has the result of
the path checks under these policies.

## What a tenant can and cannot reach

A tenant is the workload of a sandbox. OpenShell isolates it in the actor,
and each network call of it goes to its instance. Where a row says "a
process of the actor", it is about code outside that isolation.

| Target | Reachable | Through what | What stops it |
|---|---|---|---|
| A host that the policy of its sandbox allows | Yes | Its instance, then the member | `supervisor-egress`, for an address in one of its excepted blocks, for each IPv6 address, and for a protocol that is not TCP |
| A host that the policy does not allow | No | | OpenShell: the instance refuses the call |
| An address of the cluster, of a node or of a private network | No, also when the policy allows it. The exceptions are the DNS of the cluster, the gateway (the next row) and the model endpoint | | `supervisor-egress`, when the pod, Service and node ranges of the cluster are in its 14 excepted blocks ([Security 13](shortcomings.md#security), [the first cost of the design](shortcomings.md#the-four-costs-of-the-design)) |
| The gateway, on port 17670 | Yes, when the policy names its host and port | Its instance, then the member | Nothing ([Security 9](shortcomings.md#security)) |
| The Kubernetes API and the Substrate API | No | | `supervisor-egress` has no rule for them, when their addresses are in its excepted blocks as in the harness (check N11). A member and a front mount no ServiceAccount token |
| The endpoint of the agents | Not through a member | | `supervisor-egress` has no rule for port 17790. A process of the actor reaches it through the `https` rule. The driver answers `403` to a request that is in no box from the key of the agent |
| The key of the agent | No | | The agent is not dumpable, so no other process of its uid reads its environment or its memory. The agent does not give the key to its child ([Security 3](shortcomings.md#security)) |
| The TLS key of the relay | No | | It is in the memory of the agent only |
| The files of `openshell-sandbox` | Only until `openshell-sandbox` reads them and removes them, and only when the policy grants their directory | The file system of the container | The directory has mode 0700 and the uid of the workload. Only OpenShell's rules for the policy keep the workload out ([Security 4](shortcomings.md#security), [Security 5](shortcomings.md#security)) |
| The relay, at `169.254.17.2:17777` | For a process of the actor that can connect to it | The address of the actor | The relay asks for nothing more. It shows the certificate of the boot, and the front admits it for the route of that boot only ([Security 6](shortcomings.md#security)) |
| The route of another sandbox | No | | `/v1/admit` answers `403` for another client certificate (check N12) |
| A member, by its address | No | | The front gives no member address, and the `EgressPolicy` of the actor has no rule for a member |
| The API for the front | No | | It takes only the client certificate of a front. No egress rule of the actor and no rule of `supervisor-egress` names port 8444 |
| The launch of another actor | No | | The actor JWT and the box must name one actor uid, and the driver seals the answer with that uid |
| Another sandbox of the same member | No | | OpenShell only: one `openshell-supervisor` process has the material of each sandbox of the member ([Security 10](shortcomings.md#security), check N12) |

## Credentials

![Where each secret is, and which part never gets it. The gateway has its launch signing key. The driver has its key, the key of the CA of the agents and its token for Substrate. The pool and the owner of a route have the credentials of the supervisor and the key of the proxy CA. The members mount the supervisor token from a Secret. The agent has its key in its environment and the key of the relay in memory. openshell-sandbox reads the TLS pair of the boundary from a tmpfs and removes the files. atenet-egress gets the actor JWT from ate-api-server and sends it to the driver only. A front has its own TLS keys and no secret of a sandbox.](img/credentials.svg)

The gateway makes the launch authentication of each create and each
start. The driver makes a launch from it (`src/plan.rs`). No template and
no image has a secret of one sandbox.

| Secret | Who makes it | Where it lives | How long | Who never gets it |
|---|---|---|---|---|
| Launch signing key of the gateway (`gateway_jwt`) | The operator | A file of the gateway pod. In the harness: the Secret `openshell-gateway-jwt` | Until the operator changes it | Each part outside the gateway process |
| Credentials of the supervisor for one generation | The gateway, in the launch authentication | The ticket, in memory. Then the registration, at the pool and at the owner | One generation | The actor, the fronts, the records |
| Supervisor token | The gateway, from its signing key | The Secret `openshell-supervisor-token`, key `token`. Each member mounts it | 15 minutes in the harness. The gateway makes the next one at half that time | The actors, the fronts |
| Key of the driver (`network.launch_key_file`) | The operator | A file of the gateway pod. In the harness: the Secret `openshell-driver-key` | Until the operator changes it ([Security 3](shortcomings.md#security)) | An actor gets its public half only, in the template |
| Key of the agent | The driver: a SHA-256 of a label, the name of the container and the key of the driver | The template, then the environment of the agent | As long as the key of the driver. It is the same in each sandbox | The child of the agent and the workload |
| Key of a question | The agent, for each question | The memory of the agent | One question | Each other part |
| Sealed manifest | The driver: a NaCl box from its key to the key of the question, with the uid of the actor | The answer to a question | One answer | The egress ends the TLS of the hop, and it cannot open the box |
| Actor JWT | `ate-api-server` (`MintActorJwt`), on a call of Substrate's egress for a request under the `https` rule | The memory of the egress, which uses one token for more than one request, and the `Authorization` header from the egress to the driver | 600 s | The agent and the workload |
| TLS key of the relay | The agent, at each boot | The memory of the agent | One boot | Each other part. The driver gets the public half |
| Client certificate of a boot | The driver, with the CA of the agents (`src/leaf.rs`) | The manifest. The record has its SHA-256 | It ends when the CA ends. The driver admits it only while its route is `launched` | No secret: it is of no use without the key of the relay |
| Key of the CA of the agents (`relay.client_ca_key_file`) | The operator | A file of the gateway pod. In the harness: the Secret `openshell-relay-client-ca` | Until the operator changes it ([Security 12](shortcomings.md#security)) | The fronts have the certificate only |
| TLS pair of the boundary | The driver, for each launch | The manifest. Then files of mode 0600 in `/dev/shm/openshell-substrate`, until `openshell-sandbox` reads and removes them. Then the memory of `openshell-sandbox` | One boot | The members and the fronts never get the key. No record and no snapshot has it |
| Key of the proxy CA | The driver, for each launch (`proxy_ca`) | The registration, at the pool and at the owner | One boot | The actor, the fronts, the records |
| The driver's token for Substrate | Kubernetes: a ServiceAccount token for the audience `api.ate-system.svc` | A file of the gateway pod. The driver reads it for each call | 3600 s | The actors, the members, the fronts |
| Kubernetes token of the gateway pod | Kubernetes, for the ServiceAccount `openshell-driver` | A file of the gateway pod. The gateway patches the Secret `openshell-supervisor-token` with it (`gateway/src/token.rs`) | Kubernetes' rules | The actors, the members, the fronts |
| TLS key of the two listeners of the driver (`network.launch_tls_key_file`) | The operator | A file of the gateway pod. In the harness: the Secret `openshell-driver-tls` | Until the operator changes it. The driver reads it at its start only | Each part outside the gateway process |
| TLS keys of a front (`--tls-key`, `--driver-key`) | The operator | Files of each front pod. In the harness: the Secrets `openshell-front-tls` and `openshell-front-client` | Until the operator changes them | The actors and the members |
| TLS key of the gateway, and the key of its credential store | OpenShell's rules | Files of the gateway pod. In the harness: the Secret `openshell-gateway-tls`, and a file on the volume `openshell-gateway-data` | OpenShell's rules | Each part outside the gateway process |
| Provider credentials | A user, with OpenShell's providers | OpenShell keeps them. The driver has no code for them | OpenShell's rules | The sandbox runtime, as OpenShell's [architecture][openshell-arch] says |

The endpoint of the agents does these checks in order
(`Endpoint::answer` in `src/endpoint.rs`). It reads the body only after
the first four.

| Check | Answer when it fails |
|---|---|
| The request has a bearer token | `401` |
| The actor JWT: an ES256 or RS256 signature of a key of the IdP, the issuer, the audience, the expiry, a `sub` that starts with `actor/`, and an actor uid | `401`, or `503` when the driver cannot get the keys of the IdP |
| The `sub` of the token names an actor of the atespace of the driver | `403` |
| The driver has a record for the name | `404` |
| The body has 64 KiB at most and comes in 10 s | `413`, `408` |
| The body is a box from the key of the agent to the key of the driver | `403` |
| The uid in the box is the uid of the token | `403` |
| The message is of wire version 13 | `400`. The driver keeps that report, and the agent asks again: the start fails with it at the probe time |
| The question names a working directory and the public key of the relay | `409`, and the start fails with that report |
| The key is a P-256 SubjectPublicKeyInfo | `409`, and the start fails with that report. `503` when the driver cannot check the key |
| The working directory passes OpenShell's rule for a workspace root, and is not in or around a directory of OpenShell or of the driver, or `/run/ate` | `409`, and the start fails with that report |
| A start of that actor is under way, with the same uid | `404`, or `403` for another uid |
| The start has no report of a container yet | `409` |
| The working directory is the one of the first boot | `409`, and the start fails with that report |
| The question names the directory and the key of the first question of the boot | `409`, and the start fails with that report |
| The launch has an answer within 6 s | `503`, and the agent asks again |
| The launch has a manifest | `409`: the pool did not take the registration |

The `409` of a check before the one of the start needs a start that is
under way: with none, the answer is `404`. A report of an agent passes the
first eight checks. Then it gets `200`, or `503` when the driver cannot
keep it yet or its launch is `stopping`. It gets `404` when it is of no
start and of no boot, and `403` for another actor.

The agent has checks too. It opens an answer only as a box from the key
of the driver to the key of its question. The box must have its own actor
uid. The key of the agent is the same in each sandbox, so the uid in each
box matters ([Security 3](shortcomings.md#security)). `openshell-sandbox` compares the
claim of its bootstrap with `/run/ate/actor-uid`. So it refuses the
material of an earlier actor of the same name.

## What a snapshot is, and what it is not

The template asks for `ROOTFS` snapshots and has no durable volume
(`src/shape.rs`). In Substrate's [API][ateapi] that level means the changes
of the root file system since the boot, with no memory. The level is a
best-effort ceiling: Substrate keeps no more than it, and its API lets it
keep less. So a snapshot holds at most the files that the container wrote.
It holds no process: each resume boots an agent, `openshell-sandbox` and a
workload. The driver depends on that ([Lifecycle
10](shortcomings.md#lifecycle)). The golden snapshot is `DISABLED`, so a
create boots from the images ([Lifecycle 1](shortcomings.md#lifecycle)).

The agent writes the files of `openshell-sandbox` into
`/dev/shm/openshell-substrate`, and `openshell-sandbox` removes each file
after it reads it. The agent makes that directory only in a tmpfs that is
not the file system of `/` (`agent/src/rootphase.rs`). The key of the relay
is in memory. So a snapshot holds no token and no private key (check N13 of
[handoff.md](handoff.md#fault-and-security-checks)).

[openshell-arch]: https://github.com/ai-openshell/openshell/blob/2b9b535669d7348d109ca3193a8114eb30d53435/docs/about/architecture.mdx
[openshell-ha]: https://github.com/ai-openshell/openshell/blob/2b9b535669d7348d109ca3193a8114eb30d53435/docs/kubernetes/high-availability.mdx
[substrate-arch]: https://github.com/agent-substrate/substrate/blob/58e8ad21e910d72ab620ece28ee9721487d00ac4/docs/concepts/architecture.md
[ateapi]: https://github.com/agent-substrate/substrate/blob/58e8ad21e910d72ab620ece28ee9721487d00ac4/api/ateapi/v1/ateapi.proto
