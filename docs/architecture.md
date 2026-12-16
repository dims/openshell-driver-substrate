# Architecture

How an OpenShell sandbox becomes an Agent Substrate actor, what runs where,
and what each piece trusts.

## In one paragraph

OpenShell's gateway creates and drives sandboxes through a `ComputeDriver`
gRPC contract. This repository is one such driver, linked into the gateway's
binary. It maps each gateway call onto Substrate's `Control` API
(`substrate.ateapi.v1`): a sandbox is an `Actor`, a workload is one
`ActorTemplate`, and each start of a sandbox boots a microVM: the first one
from the images, each later one with the root file system changes of the
actor's own snapshot in place. The actor has one container. In it, stock
`openshell-sandbox` holds the workload. The supervisor of the sandbox,
which enforces policy and audits, is an instance in a member of OpenShell's
pool of shared supervisors: stock `openshell-supervisor` Pods outside the
actor, which the gateway hosts. The first process of the container is a
small agent of this repository, on an image volume. At each boot it gets
the sandbox's gateway-minted credentials from the driver and starts
`openshell-sandbox` on them. Its relay carries the connection of
`openshell-sandbox` to its supervisor out of the actor, through Substrate's
egress, to a front of this repository, which hands it to the member. No
image and no template holds a credential.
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

  subgraph gwpod["gateway pod, in the atespace"]
    gw["OpenShell gateway<br/>catalog, launch credentials,<br/>the supervisor pool"]
    driver["driver<br/>ComputeDriver, the endpoint of the agents,<br/>the API for the front, the records"]
  end

  subgraph ns["namespace openshell-supervisor"]
    secret[("Secret<br/>openshell-supervisor-token")]
    member["member<br/>openshell-supervisor, shared mode"]
    front["front<br/>openshell-front"]
  end

  api["ate-api-server"]

  subgraph vm["one actor, one microVM, 169.254.17.2"]
    sbx["sandbox container<br/>agent with the relay → openshell-sandbox → workload"]
  end

  egress["atenet-egress<br/>the actor's EgressPolicy only"]
  out["the hosts that a policy allows"]

  cli --> gw
  gw -- "compute_driver.proto, in process" --> driver
  driver -- "Control RPCs" --> api
  api -- "Run, Restore, Checkpoint" --> vm
  gw -- "patch the token" --> secret
  secret -. "mounted" .-> member
  member -- "supervisor session" --> gw
  sbx -- "POST /v1/agent" --> egress
  egress -- "https rule: TLS, actor JWT" --> driver
  sbx -- "relay: mTLS" --> egress
  egress -- "tls_passthrough rule" --> front
  front -- "admit, terms" --> driver
  front -- "splice" --> member
  member --> out

  class gw,member stock
  class driver,front ours
  class api sub
  class egress edge
  class sbx guest
  class secret,out store
```

Colors: green is stock OpenShell, blue is this repository, orange is
Substrate, purple is inside the guest, light green is Substrate's network edge.
The diagram leaves out the worker pod, atelet and the object store, which
[Substrate control plane](#substrate-control-plane) names. It shows one
member and one front: the harness runs two of each.

Five trust domains meet here:

| Domain | Runs | Trusts |
|---|---|---|
| OpenShell gateway and this driver | one process in a pod of the atespace (`harness/scripts/gateway-up.sh`) | `ate-api-server` over TLS with a bearer token whose audience is `api.ate-system.svc`; the IdP's JWKS for the actor JWTs on the endpoint of the agents; on the API for the front, a client certificate of the CA of the front whose only name is `relay.front_client_name`; the Kubernetes API with the pod's ServiceAccount token, to patch one Secret |
| A member of the supervisor pool | a pod in the namespace `openshell-supervisor` (`harness/gateway/supervisor.yaml.tmpl`), with no Kubernetes credential | the gateway's CA; it dials the gateway with the supervisor token from its Secret. It holds the policy, the tokens and the key of the proxy CA of each sandbox that it supervises |
| The front | a pod in the same namespace (`harness/gateway/front.yaml.tmpl`), with no Kubernetes credential | the CA of the agents for the client certificate of a relay; the launch CA for the driver's certificate; the driver's answer for the member of a route |
| Substrate control plane and node agents | namespace `ate-system`, one atelet per node, one ateworker per worker pod | Kubernetes RBAC, image digests, the object store; for an `https` origin such as the endpoint of the agents, the roots of the install |
| The guest | one microVM per actor | its own kernel and cloud-hypervisor; inside it, the agent trusts the driver's key in its arguments, the actor uid and the CA of the egress that Substrate writes under `/run/ate`, and the CA of the front in its manifest. It seals each request with the key in its environment and opens a reply with the key of its question. The sandbox trusts only the gateway keys in its bootstrap and the same actor uid |

## Components

### The gateway process

A gateway binary calls a driver that it registers under a name in process.
`gateway/src/main.rs` registers this driver as `substrate` and runs
OpenShell's gateway, with no change to its code. The process has three
parts.

**OpenShell's gateway.** The gateway keeps
the sandbox catalog, mints the per-sandbox launch credentials, and derives a
sandbox's phase from the conditions the driver reports (`derive_phase`):
`Ready=True` is Ready, `Suspended=True` without `Ready=True` is Stopped, a
`Ready=False` with a reason on its transient allowlist is Provisioning, and
one with any other reason is a sticky Error. Provisioning has 1800 s to
reach the supervisor's first report and 300 s after it to reach Ready
(`ProvisioningTimedOut`); after Ready there is no deadline. The driver
answers `uses_shared_supervision` with true, so the gateway also hosts the
supervisor pool: it takes the session of each member, places each sandbox
that the driver registers on a member, and tells the driver what a member
reports about it.

**The driver.** `src/startup.rs` builds it when the gateway builds its
driver, from the file that `[openshell.drivers.substrate] config_file`
names. It has two listeners of its own, the endpoint of the agents and the
API for the front. The driver refuses a gateway whose launch signing is
off.

**The token delivery.** The gateway makes a supervisor token, and
`gateway/src/token.rs` patches each one into the Secret that
`supervisor_namespace` and `supervisor_token_secret` of that table name:
the key `token`, and the annotation
`openshell.ai/supervisor-token-expires-at`. A member mounts the Secret and
gives the file to `openshell-supervisor` as `--token-file`. The gateway
patches with the ServiceAccount token of its pod, so it starts only in a
pod. A write that fails goes again after 5 s. The error names a Secret that
does not exist and a Role that lacks the verb `patch`.

The gateway ends when the server of the driver's listeners stops, and when
the delivery of the token stops with no shutdown of the gateway.

### The driver

`src/startup.rs` reads the configuration file (one TOML file of typed values,
`src/config.rs`). Its first step after the file is one list of the whole
atespace. The start fails when the list fails. It also fails when the list
has an actor of an `oshl-` template, which is of the driver mode with a
supervisor in each actor: one atespace has one mode. The error names the
atespace, the count of such actors and three of them at most. A start that
fails there read no record and bound no port. Then the start opens the
records (`src/registry.rs`), reads the driver's key, the CA of the agents
with its key and the CA of the front, binds the two listeners over TLS, and
builds the driver. It fails on the first error of the file, and when the
certificate of the endpoint does not name `network.launch_host`. Then the
driver brings its records in line with that list and the pool
([what a restart does](#what-a-restart-of-the-driver-does)).

The two listeners have a router each:

| Listener | Configuration | TLS | Serves |
|---|---|---|---|
| The endpoint of the agents | `network.launch_listen` | TLS with the chain of `network.launch_tls_cert_file`, no client certificate | `POST /v1/agent`: the questions and the reports of the agents, each with an actor JWT that Substrate's egress put on it |
| The API for the front | `relay.api_listen` | TLS 1.3 only, no session resumption, and a client certificate of `relay.front_ca_file` whose only name is the DNS name `relay.front_client_name` | `POST /v1/admit` and `POST /v1/terms` |

A client with no certificate gets the TLS alert `certificate required` on
the API for the front. A path of one listener is a 404 on the other.

The modules, each with one job. A module of rules does no I/O:

| Module | Job | Kind |
|---|---|---|
| `config` | Parse and check the configuration file | Rules |
| `layout` | Paths, ports and addresses inside the actor | Constants |
| `limits` | Quantity strings to millicores and bytes; the size rule | Rules |
| `shape` | The `ActorTemplate`, its hash name, the egress rules, and what a spec may ask | Rules |
| `keys` | The key of the agent in the container of a template, from the driver's key | Rules |
| `plan` | The launch of one generation: the manifest for the agent and the registration for the pool, from the gateway's launch authentication | Rules |
| `conditions` | Actor state and the record of the sandbox to gateway conditions | Rules |
| `lifecycle` | Which calls a start and a stop send, by actor state | Rules |
| `supervision` | What the pool says about an instance, in the driver's words | Rules |
| `leaf` | The client certificate of a relay, signed with the CA of the agents | Rules |
| `tickets` | The launch of each start under way, and the report of an agent that fails that start. The record has that cause first | State, in memory |
| `order` | One call at a time for a sandbox: a create, a start, a stop and a delete of one name wait for their turn | State, in memory |
| `registry` | The record of each sandbox, on disk | Effects |
| `launches` | The instance of each boot in the pool: the launch, the stop, the end of a boot, and the start of the driver | Effects |
| `verdict` | Why the sandbox of a boot failed: the watcher of the boot reads its instance, and an agent reports a container with no child. The driver then owes a suspend of a boot that ran, or the revert of the boot of a start that failed | Effects |
| `jwt` | The actor that a token names, against the IdP's keys | Effects |
| `endpoint` | The endpoint of the agents | Effects |
| `frontapi` | The API for the front | Effects |
| `substrate` | The `Control` client: `ActorReader` and `ActorWriter` | Effects |
| `driver` | The `ComputeDriver` service | Effects |
| `startup` | The start from the configuration file: one list of the atespace, the listeners, the driver, and the records of actors that are gone | Effects |
| `watch` | The poll loop, which holds `ActorReader` only, and the notices of the driver and the endpoint to it | Effects |

`wire/` is a crate of its own: the messages between the driver and the agent,
and the box around each of them. `agent/` is a workspace of its own and depends on
`wire` only. `front/` is a workspace of its own and depends on neither.

`src/driver.rs` implements the trait:

| ComputeDriver call | What the driver does |
|---|---|
| `get_capabilities` | Checks the gateway's extension metadata, names itself `substrate`, and requires the gateway's launch authentication (`COMPUTE_LAUNCH_AUTHENTICATION`). It advertises no capability beside the compute contract, so the gateway refuses `openshell sandbox suspend` and `resume`; `gateway_manages_lifecycle`, `supports_sandbox_authentication` and `driver_reports_runtime_readiness` are false; CPU and memory limits are supported, GPUs are not. |
| `validate_sandbox_create` | Requires `spec.template.image` with an `@sha256:` digest (ate-api-server rejects an unpinned image; the check saves a round trip) and resource limits that parse as Kubernetes quantities and are not above the operator's largest size; rejects GPU requests, `user_namespaces`, `agent_socket_path`, `platform_config`, resource requests and a policy whose `run_as_user` or `run_as_group` is a number other than the uid or the gid of the configuration, each by name. |
| `create_sandbox` | Takes the turn of the name. Refuses with `FailedPrecondition` while the CA of the agents signs no certificate. Names the template, `CreateActorTemplate` (an `AlreadyExists` is fine: the same name means the same template), and the sandbox's name into the record (before the actor exists: the gateway takes the name from every snapshot). For a record of that name that names no actor this is a write of the whole record again, and a write that fails ends the create before `CreateActor`. A record that names an actor gets one `GetActor` first. When the name has an actor, the create sends no `CreateActor`, and the check of a read (below) decides. After `NotFound` that actor is gone: the create ends the launch of the record, so the pool has the withdrawal of its route before the launch record goes, makes the record one of no actor in one write that drops its launch, its cause and its stop (`Registry::unbind`), and drops what `tickets` holds for the name. When `Registry::unbind` fails, the create ends before `CreateActor`, and the launch stays `retired` in this process. Another error of that read is the answer of the create. The gateway can send a create with the same id when it recovers from a provisioning timeout, after its start of the sandbox got `NotFound`. `CreateActor` goes only for a record that names no actor, and the uid of the actor that the call made goes into the record (`Registry::bind`). That actor is the one of the record from then on. When that write fails, the task deletes the actor that it made, by its uid, and the create fails with the error of the record. When that delete fails too, the error ends with `, and the actor that the create made stays: <text>`. These two run in a task that keeps the turn of the name when the gateway drops the create: a delete of the sandbox waits until `CreateActor` answered. After an `AlreadyExists` of `CreateActor` the record names no actor, and the check of the next read refuses the actor of the name. Then one `GetActor` for the actor's template and uid. `NotFound` there ends the launch of the record and is the answer of the create. Each read that returned Ok goes through one check (`is_sandbox_of`): the actor of the read must be the one that the record names, which this create or a create before it made. A uid that is not empty and is not the one of the record ends the launch of the record, in the memory of the process also when the registry takes no write (`Registry::fence`). Then the check fails the create, in this order. An actor of another template gets `AlreadyExists`, and that alone ends no launch. A record that names no actor gets `FailedPrecondition` (`the actor <name> exists, and no create of the sandbox got it from Substrate: delete the sandbox and create it again`): the same template does not show that the actor is the one of the sandbox. A read with no uid gets `Unavailable`. Another uid than the one of the record gets `FailedPrecondition` with the text of a stop. A create that fails there sends no policy call and no resume. Then `CreateActorEgressPolicy` with the two rules (before the first resume: the egress caches a missing policy; on a retried create, `GetActorEgressPolicy` and `UpdateActorEgressPolicy` put these rules into the policy that exists), then a start (below) with the launch from `spec.launch_authentication`. Refused without launch authentication. |
| `start_sandbox` | Takes the turn of the name. The same refusal for the CA of the agents. `GetActor` for the uid. A read that names no uid fails the start with `Unavailable` and changes no record. When the record names another uid, the start fails with `FailedPrecondition` and the text of a stop, retires the launch of the record and sends no other call. When the registry cannot write that, the launch is `retired` in the memory of the process (`Registry::fence`), and the file can still show the old launch until the next write. A record that names no actor, and a name with no record, do not stop the start. Then the name into the record again, and the launch of the generation of the request's launch authentication. For a second `openshell sandbox start` of a sandbox that it shows as Starting, the gateway sends a start with the generation that the sandbox has (Lifecycle 3 of [shortcomings.md](shortcomings.md)). Such a start answers Ok, sends no suspend and no resume, and gives no launch, when the launch of the record is `launched` and of that generation of the gateway, the record has no explicit stop, and the read shows the actor `RUNNING` with the activation uid that the launch names (`Launches::started`). Each other start goes on: the launch into `tickets` for the agent of the actor, and `ResumeActor` with that uid as its guard, which boots the actor. A resume that lost each claim of a worker to another actor (`Aborted`, `concurrent update conflict`) goes again, four calls at most. One that finds no worker with room (`ResourceExhausted`) goes again each 2 s for 120 s; the resume of a create does not. A `RUNNING` or `SUSPENDING` actor gets `SuspendActor` first and a `CRASHED` or `REVERTING` one `RevertActor`: the agent takes a launch at its boot only, and each call finishes what an earlier one left under way. The driver ends the launch of the boot before it and withdraws its route. When `ResumeActor` fails, the error is the one of that call, and the driver sends no revert. When the driver has the report of an agent at its check after that failed resume, the error names it. After a `ResumeActor` that returned Ok, a report of an agent that comes before the end of the start fails it: the error is `FailedPrecondition` with the report, and the driver owes the revert of the boot that the resume of this start made, and of no other boot of the actor. The record has that revert before the driver sends it ([Loss and recovery](#loss-and-recovery)). The driver sends none when, for example, the answer of the resume names no activation of that boot. The start fails with `Unavailable` when the agent did not take the launch of this start. A start that worked clears the cause and the explicit stop of the record. When that write fails, the driver logs a warning. A cause of the boot before it that is still in the file is superseded, and has no effect on the new boot. |
| `stop_sandbox` | Takes the turn of the name. Writes the stop to the record, then `GetActor`, then `SuspendActor` with synchronous durability: checkpoint, upload, free the worker, keep the snapshot. A `CRASHED` actor gets `RevertActor` instead, back to its last external snapshot, and so does a `REVERTING` one, whose revert an earlier call left under way. Each write carries the uid and the version that the read saw, so Substrate refuses a call for an actor that changed. After `Aborted` the driver reads and decides one more time. Then it confirms the stop in the record and withdraws the route of the boot. See [An explicit stop](#an-explicit-stop). |
| `suspend_sandbox` | Unimplemented. |
| `delete_sandbox` | Takes the turn of the name. `DeleteActor` with the uid that the record names (`DeleteOptions.uid`): the one of its launch, else of its cause, else of its stop, else the uid of the record itself. Substrate deletes from any state. With a uid from the record it removes no later actor of the name: it answers `Aborted` when the name has an actor of another uid. That answer goes to the gateway as it is, and the record and the later actor stay. Substrate also answers `Aborted` (`another operation is in progress for this actor`) while a `DeleteActor` before it still holds the lease of the actor: a delete that is sent again can get it with no later actor. For a record that names no actor, and with no record, one `GetActor` gives the uid, and only for an actor of an `oshs-` template: an actor of another template stays, and the answer is `deleted: false`. A read with no uid is an `Internal` error. Each retry of such a delete reads the name again, so a retry can remove the actor that the name has then, also a later one. With one writer that actor is of a `CreateActor` of the sandbox. With a second writer of the names of the driver's sandboxes, which the driver does not support, it can be an actor of that writer. When the call ends with no error, the driver ends the launch, withdraws its route, removes the record, and drops what `tickets` holds for the actor. The template stays; other actors may share it. |
| `get_sandbox`, `list_sandboxes` | `GetActor`; `ListActors` walked to the last page (1000 per page), keeping the actors of `oshs-` templates. The gateway's name for a sandbox comes from the record; the actor is named by the sandbox id. The driver reads the record before and after the read of the actor, and reads again when the record changed in between: `Unavailable` after three such reads. |
| `watch_sandboxes` | Substrate has no watch RPC. The driver polls `ListActors` every 2 s, diffs against the last snapshot, and emits changed and deleted sandboxes. A sandbox whose actor has a new version is a changed one. A poll reads its notices before its list. A platform event goes out then, so a list that fails loses none. A delete notice counts for a list that began after it, and a notice that comes during a list waits for the next poll. A poll also ends the launch of each boot that Substrate ended with no call of the driver, and withdraws its route. It sends the platform events of the resumes under way, with the source `substrate`: `WaitingForRoom` when a start begins to wait for a worker with room, and `ClaimLost` when a resume lost the claim of a worker and goes again. The first report of an agent that the driver keeps for a start or for a boot is a platform event too, of type `Warning`, with the reason `NoChild` and the text of the report. So is the verdict of the watcher of a boot, with the reason `SupervisorFailed`. An instance that exited is an event of type `Normal`, with the reason `InstanceExited` and the exit code. The poll stops when the gateway drops the stream. |
| `ensure_workspace` | `GetAtespace`, then `CreateAtespace` when it is missing, for the one configured atespace. The trait carries workspace identity only on create, so one atespace serves every workspace. |
| `delete_workspace` | No-op. |
| `authenticate_sandbox` | Unimplemented. |

One `Control` channel connects at the first call, which is the list of the
start, and again after a lost
connection; the TLS files are read once, at startup. A TCP connect has 10 s.
While a call waits, the channel sends an HTTP/2 ping every minute, as
Substrate's own client does. A connection that does not answer in 10 s is
closed, and the next call connects again.
Each call has a deadline, 30 s when it reads or writes ate-api-server's
store and 6 minutes for a resume, a suspend, a revert and a delete, and ends
with `DeadlineExceeded` when it passes (`src/substrate.rs`). An interceptor adds
`Authorization: Bearer` from a token file read for every call, so a
rotated projected token needs no restart. TLS is on when a CA bundle is
configured; a client certificate is optional and must come as a pair.

Conditions are the driver's only voice to the gateway, so `actor_state_conditions`
is written against the gateway's phase rules and pinned by a table test.
The conditions of a sandbox come from one read of the actor and from the
record of the sandbox at that read. They read no ticket.
The first row that matches counts:

| Actor state, and the record | Conditions reported | Gateway phase |
|---|---|---|
| DELETING | `Ready=False` (ActorDeleting); the status `deleting` flag is set | Deleting |
| UNSPECIFIED | `Ready=Unknown` (Unspecified) | No change of phase |
| A stop that is not confirmed in the record, in each other state; or a RUNNING actor whose launch is `stopping` | `Suspended=False` (PodNotTerminated for a RUNNING, CRASHED or RESUMING actor, else PodTerminating), and the row of the cause beside it when the record has one | Stopping while a gateway `stop` is under way. No row says Stopped before the record has the stop as confirmed |
| A cause in the record, in each other state, until a stop acknowledges it | `Ready=False`, the message with the cause. The reason is `WorkspaceValidationFailed` for OpenShell's fixed text for a working directory that the workload cannot use, `SupervisorFailed` for another verdict of the watcher, and `NoChild` for a report of the agent: a container of the actor has no child | Error. Substrate's state does not show a dead OpenShell process. A `stop` and a `start` run a new boot |
| RUNNING, with no launch of its boot that is `launched` or `stopping` | `Ready=False` (NoLaunch), the message `the actor runs with no launch of its boot; stop the sandbox and start it again` | The driver has no matching launch for this boot. OpenShell normally shows Error. A Stopped sandbox stays Stopped, and an automatic restart keeps Starting |
| RUNNING | `Ready=True` (ContainerRunning) | Ready |
| SUSPENDING | `Suspended=False` (PodTerminating, the reason the gateway reads as a stop in flight) | Stopping while a gateway `stop` is under way, else Provisioning |
| SUSPENDED, with a confirmed stop or with a snapshot | `Suspended=True`, `Ready=False` (ContainerStopped). The message is the text of the cause that the stop acknowledged, when there is one | Stopped, whoever suspended the actor: its next resume is a boot, and only a start of the gateway brings a launch |
| SUSPENDED, with no snapshot and no stop: in a create before its resume, and after the revert of a crash before the first stop | `Ready=False` (DependenciesNotReady) | Provisioning in a create |
| RESUMING, REVERTING | `Ready=False` (ContainerStarting) | Starting while a gateway `start` is under way, else Provisioning. The gateway writes Starting before it calls `start_sandbox`, so no condition has to move a Stopped record |
| CRASHED | `Ready=False` (ActorCrashed), the message with Substrate's crash reason | Error, on purpose: it needs `RevertActor` |

The gateway holds a record Stopped after its own stop, whatever the driver
reports, until its next start. So a `RESUMING` or `CRASHED` actor behind a
stop shows as Stopped.

### The record of the driver

The registry (`src/registry.rs`) keeps one file for each actor,
`<state_dir>/sandboxes/<actor>.json`. A write goes to a temporary file,
which the driver syncs and renames, and the directory is synced too, before
the call goes on. No file holds a secret. A record has:

| Part | What it is |
|---|---|
| The name and the workspace | The gateway's name for the sandbox, and the working directory of its first start |
| The launch of the current boot | The sandbox id, the uid of the actor, the generation, the route, the SHA-256 of the client certificate of the boot, the public key of that certificate, the working directory, Substrate's name for the boot (the activation uid), and a state |
| The cause | Why the sandbox failed, and who said it: the watcher of the boot (`supervisor`) or the agent (`agent`). It names the boot, and the call that the driver owes for it (`owes`): the suspend of a boot whose instance failed or whose agent reported after its start, or the revert of the boot of a start that failed with a report |
| The explicit stop | The uid of the actor, the target of the stop, and whether the stop is confirmed |
| The uid of the actor | From the create that made the actor, or from an explicit stop of a record with no launch. A launch ends it: the launch names the uid then |

The states of a launch:

```mermaid
stateDiagram-v2
  direction LR
  [*] --> launching: the first question of the agent of a boot
  launching --> launched: the pool took the registration
  launching --> retired: the pool refused it, or the boot ended
  launched --> stopping: a stop or a later start begins
  stopping --> launched: the stop failed, and the actor runs the same boot
  stopping --> retired: the stop ended the boot
  launched --> retired: the boot ended, or its instance failed
```

The driver writes `launching` before it registers the sandbox with the
pool, so the record of a route is on the disk before the pool has its
instance. The front gets a member for a route only while its launch is
`launched`. A route is
of one boot: the next boot of the actor has a new one.

The driver reads one corrupt file as an error of `Registry::open`, and does
not start. A record of an older form is converted one time, at the first
open.

#### What a restart of the driver does

The tickets, the watchers and the turns are in memory, and a restart of the
gateway pod ends them. The start lists the atespace before it opens the
records, and it fails with no list ([The driver](#the-driver)). With the
names of that list the driver does three things with the records, in this
order (`SubstrateComputeDriver::recover`):

1. It withdraws the route of each `retired` launch from the pool again. A
   withdrawal that the process before it did not send goes now.
2. It gives the pool the withdrawal of the route of each actor that is
   not in the list, when the launch of its record is not `retired`. Then it
   tries to remove the record of each such actor, each on its own. After a
   removal that fails, the driver logs a warning and goes on. The next
   start tries again for a record that is still there and whose actor is
   still not in the list, and that try can fail too. A removal can fail
   after its file is gone: the sync of the directory comes after the
   unlink. The launch of a record that stays is `retired` in the memory
   of this process, with no write (`Registry::fence`), before the driver
   serves a call. So the driver calls its route gone, and the record and
   its uid stay for the removal at the next start. `Launches::retire`
   calls `Registry::fence` too, for each launch that it ends: that launch
   is `retired` in this process also when the registry takes no write.
3. It looks at each record that stays. Each call that the driver owes for
   a failed boot goes on: a suspend, or the revert of the boot of a start
   that failed with a report. A `launching` launch is `retired`: no
   agent gets its manifest from this process. The same write sets
   `cut_resume` on that launch, and a task goes on with the resume of its
   boot (the text after this list). A `retired` launch that has
   `cut_resume` from a process before this one gets that task too. A
   `launched` or `stopping`
   one gets a watcher again, unless the cause of the record is of its
   boot. A `stopping` one stays so, and
   so does a stop that is not confirmed: the next `stop_sandbox` or
   `start_sandbox` of the sandbox goes on from the record.

A start that was under way at the restart has no ticket in the new process.
An agent that had its manifest runs on, and the launch of its boot is
`launched` in the record. The new process holds no start, and takes a
report of that boot by the generation that the report names.

An agent that had no manifest yet gets `404` from the new process.
Substrate runs a resume in the call of its caller. When the process that
sent `ResumeActor` ends, the actor stays `RESUMING` with its worker, and
no timer of Substrate ends that: only a new `ResumeActor` goes on with the
resume. So the driver goes on with an interrupted resume itself
(`Launches::end_resume`), in two cases only: it found a `launching` launch
when it started, or it found the `cut_resume` that a process before it
kept on a `retired` launch. The start of the driver sends no call for it.
A task does, with the turn of the actor for each try, and with a wait
between the tries that doubles from 1 s to 60 s.

Each try reads the actor first:

- The actor is gone, the name has a later actor, or the state is not
  `RESUMING`: one write takes `cut_resume` from the launch, and the task
  ends. It sends no call.
- The read proves nothing (it failed, or it names no uid, no state or no
  version): nothing changes, and the next try reads again.
- The actor is `RESUMING`: the task sends `ResumeActor` with the uid and
  the version of that read, so Substrate refuses the call for an actor
  that changed after the read. The answer ends nothing. Only the read of
  a later try does.

The agent of that boot gets no manifest, so the probe of the resume fails.
When Substrate writes `CRASHED` for a failed probe, it frees the worker in
the same write. A resume that ends with a retryable error can leave the
worker assignment, and the task tries again. A read that
shows `RUNNING` ends the task, and proves no release of a worker. When the
actor is `CRASHED` after the task, a `stop` and a `start` boot it.

While the task goes on, the start of a `start_sandbox` or of a create gets
`UNAVAILABLE`: it gets no ticket and sends no lifecycle call. Only the task
takes `cut_resume` away. A stop and a delete are as before: they wait
while a call of the task has the turn of the actor. A record that is gone
ends the task. When the write at the start of the driver
fails, the pool still gets the withdrawal of the route, and the launch
stays `launching` in the record. The task then tries that write again
before each read, and sends no `ResumeActor` before the write is on the
disk.

The uid and the version protect one read and its call. Substrate names no
activation before `RUNNING`, so two `RESUMING` reads do not prove the same
resume. The rule holds when no other writer of the lifecycle acts on the
actor while the task goes on. A process that ends before it writes the
`launching` launch, or after it writes `launched` and before the agent has
its manifest, is outside this rule. The driver promises no `SUSPENDED`
actor, and no sandbox that the gateway can delete
([shortcomings.md](shortcomings.md), State and recovery 11).

### Template synthesis, `src/shape.rs`

What every actor of a workload has in common goes into the template, and
nothing else: the request's image, the operator's values (the agent image,
OpenShell's sandbox image, the address of the agents'
endpoint, the public half of the driver's key, the worker selector), the key
of the container's agent, and the resource limits (the sandbox template's
`cpu_limit` and `memory_limit` as Kubernetes quantities, or the operator's
default size). The template is encoded with prost, its metadata blanked, and
hashed; the name is `oshs-` plus the first eight bytes of the SHA-256. Two
sandboxes with the same inputs share one template. Any change to what the
template contains gets a new one.

Nothing of one sandbox is in a template. The sandbox id, the gateway-minted
tokens and the request's environment come to the agent with the launch of
each start; see [Credentials](#credentials). The golden file of the template
shows what is in it (`src/golden/template.txt`).

A template holds one secret: the key of the agent, in the
environment of the container's first process. The driver makes it from its
own key (`src/keys.rs`), so it keeps no state for it, and a driver that
starts again makes the same template. A template is shared, and Substrate
gives an actor no value of its own. So the key is the same in each sandbox
of the driver. The key is in the
environment because each process of a container can read the arguments of
the first one. The agent does not give it to its child.

The shape is code, and a change to a template field needs a driver build:

| Part | What it is |
|---|---|
| `sandbox` container | The only container. The request's image, unchanged. Its command is the agent. It starts as root, whatever `USER` the image names (`run_as_user` 0), with `CHOWN`, `DAC_OVERRIDE`, `SETGID`, `SETPCAP` and `SETUID` and no other capability; the agent uses them for its root phase and drops them. |
| Environment | One variable, `OPENSHELL_SUBSTRATE_AGENT_KEY`: the key of the agent. |
| `agent` volume | The agent image (`images.agent`): one static binary, at `/opt/openshell-substrate`. |
| `runtime` volume | OpenShell's sandbox image (`images.sandbox`), at `/.openshell/runtime`, for `openshell-sandbox`. |
| `identity` volume | The actor's uid and the CA of Substrate's egress, from Substrate, as `/run/ate/actor-uid` and `/run/ate/egress-ca.pem`. |
| Wakeup probe | `GET /healthz` on port 17902, which the agent answers. An activation has 120 s for it. |
| Snapshots | Rootfs fidelity, and no golden snapshot: a snapshot holds files and no memory, and each actor boots its own container. |
| Limits | The size of the microVM. |

The agent's arguments are in the template too, so the agent holds no path and
no address of its own: the driver's endpoint and public key, the file with
the CA of the egress, Substrate's resolver in the actor, the probe port, the workload's
uid and gid (`workload` in the configuration file), the resolver file and the
directories of the root phase (`src/layout.rs`). A worker selector names the pool that decides the sandbox
class (microVM in the harness).

The egress rules are code too (`egress_rules`). Each actor gets the same
two, and no part of a spec or of a policy changes them:

| Rule | For | Effect |
|---|---|---|
| `https` | `network.launch_host` on `network.launch_port` | Substrate's egress ends the TLS of the agent, puts the actor's JWT on the request (audience `tokens.audience`, 600 s) and asks the driver over TLS |
| `tls_passthrough` | `relay.front_host` on `relay.front_port` | Substrate's egress carries the TLS bytes of the relay to the front and reads none of them |

`ensure_template` in `src/driver.rs` creates the template and tolerates
`AlreadyExists`. Nothing waits for it: with no golden snapshot a template is
ready when it exists.

### The supervisor pool

The pool is OpenShell's, and the gateway hosts it. A member is a Pod of
OpenShell's supervisor image with `--mode=shared`
(`harness/gateway/supervisor.yaml.tmpl`). It dials the gateway with the
supervisor token and keeps a session there. It listens on a runtime port
(5500 in the harness) for the connections of the sandboxes that it
supervises.

For each boot the driver registers one instance with the pool
(`SandboxInstanceRegistration`, `src/plan.rs`), under the route of the
boot. The registration holds what a supervisor of one sandbox needs: the
tokens of the launch, the runtime descriptor, the main-process spec, the
working directory, the image, and the certificate and the key of a proxy
CA that the driver makes for this launch. The gateway places the instance
on a member, which the driver calls the owner of the route, with an epoch.
The driver withdraws the route when the boot is over, so that the owner
of the route can stop the instance. A withdrawal that returns does not say
that the instance stopped, and a route can have no owner then.

The instance does for its sandbox what OpenShell's supervisor does: it
authenticates the sandbox's token pair on the boundary, fetches the policy
from the gateway, answers the workload's DNS for the hosts that the policy
names, starts the workload through the sandbox, decides every connection,
proxies the allowed ones, serves `exec` and `connect`, and writes audit
lines. The connections that a policy allows leave from the member's Pod.

The harness runs two members: the Deployment has two replicas. A rollout
starts a new member before an old one stops, and a PodDisruptionBudget lets
a node drain evict one member at a time. The budget does not limit a
rollout. A member is Ready when its health port is open, which does not
show that it attached to the gateway. So `gateway-up.sh` reads the attach
in the log of each member. A member has no ServiceAccount token, runs as a
user that is not root with a read-only root file system, and keeps the
files of its sessions in a memory volume.

### The front, `front/`

The front is the only way from an actor to a member. It is a TLS server
(`openshell-front`) that keeps no state on disk, and the harness runs two
replicas behind the Service `openshell-front`. The Service gives each
connection of an actor to one front, and that front does each step for the
connection. A rollout starts a new front before an old one stops, and a
PodDisruptionBudget lets a node drain evict one front at a time.

For each connection of a relay the front does these steps:

1. It ends the TLS, version 1.3 only, with no session resumption. The
   client must show a certificate of the CA of the agents.
2. It reads OpenShell's routing preface, which names a route
   (`front/src/preface.rs`).
3. It asks the driver for the route, with the SHA-256 of the client
   certificate: `POST /v1/admit`. The driver answers with the address of
   the owner, its epoch and a tag of the owner, or with `403` and a reason.
   The driver admits a route only when its launch is `launched`, the
   certificate is the one that the driver signed for that boot, and the
   pool names an owner that is a member and is not leaving.
4. It dials the member at that address, and sends the preface. It refuses
   an address whose port is not `--member-port`. When the member answers
   that another member has the route, the front asks the driver again. It
   dials that member only when the driver names the same address, and it
   dials two members at most for one connection.
5. It answers the relay with an accept that carries no member address, and
   copies the bytes both ways.

The inner TLS of OpenShell's boundary runs between `openshell-sandbox` and
the member, and the front cannot read it.

Every 2 s the front asks the driver for the state of the routes that it
carries: `POST /v1/terms`. The answer names the process of the driver
(`boot`), a revision, and for each route `live` with its epoch and owner,
or `gone`. A front closes pairs of its own connections only: the pairs of a
route that is gone, and the pairs of a route whose epoch is greater than
the one of the pair. A route
that the driver does not know is gone. A route whose stop is under way is
live with no owner. A call that fails closes nothing, so the pairs stay
through a restart of the driver.

A front bounds its work: 256 handshakes and 64 opens in progress for all
clients together, 4 opens in progress for one client certificate, and
`--open-deadline-ms` (1500) for an open. The limits are of one front
process, so each front counts its own opens. The readiness port of a front
opens after its first answer of the driver, and the harness sets the
period of its probe to 1 s.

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
  rule on the request and asks the origin over TLS. For a `tls_passthrough`
  rule it takes a TLS connection by its server name and carries its bytes.
  The router, Substrate's mTLS ingress,
  has no way into a sandbox: the sandbox's network broker refuses `accept(2)`
  from a non-loopback peer, so the workload is reached through the gateway.

### Inside the microVM

One guest, one network namespace with the address `169.254.17.2`, one
container from the template (`src/shape.rs`), with the request's image. The
agent (`agent/`) is its first process. It is one static binary with
no knowledge of OpenShell: it gets its arguments from the template and
everything else from the driver.

**The root phase.** At its start the agent runs its root
phase (`agent/src/rootphase.rs`), from its arguments and the directory that
it starts in, and before it takes any input from the network. It points
`/etc/resolv.conf` at the sandbox's DNS relay, makes two directories for the
workload's identity (`/dev/shm/openshell-substrate` for the files of
`openshell-sandbox`, and `/run/openshell-supervisor-ca`, where
`openshell-sandbox` puts the supervisor's CA for the workload), empties the
capability bounding set, becomes the workload's uid and gid with no group
and no capability, sets `no_new_privs`, and enters the working directory of the
workload. That is the directory that Substrate starts the container in: the
`WORKDIR` of the image, which the agent leaves as the image has it. An image
with no `WORKDIR` starts in `/`: the agent makes `/sandbox` for the
workload's identity then. The
template asks Substrate to start the container as root. One that
does not start as root cannot do this: the agent starts no
child there and reports it. It does the same when a step before the drop
fails, after the drop. When the drop fails, the agent ends.

**The boot.** The life of an agent is one boot of its container
(`agent/src/run.rs`):

- The agent makes itself not dumpable, and then makes the TLS key of its
  relay, an ECDSA P-256 key. The key stays in the memory of the agent. No
  file and no snapshot has it, and the next boot makes a new one.
- The agent listens on its probe port. A request of the wakeup probe gets 200
  while the child of the agent runs, and 503 before it. A container with no
  child gets 503 until the driver has the agent's report, then 200: the
  activation ends, and the driver fails the start with the report and
  owes the revert of the boot of that start. Substrate
  asks again 1 ms later. So the agent holds a request for 100 ms before a
  503, and answers 200 when the child starts in that time. The agent sends
  nothing to the driver for a probe request.
- The agent asks the driver for its manifest, until it gets it. After a
  question that failed, it asks again 1 s later. A
  question fails while no start of the actor is under way. A `409` says
  that the driver has a report for this start, so the container has no child:
  the agent asks no more, and its probe gets 200.
- A question is `POST /v1/agent` to the driver, over TLS through the egress,
  which the agent verifies with `/run/ate/egress-ca.pem`. It names the uid
  of the actor, which the agent reads from `/run/ate/actor-uid` at its
  start, the directory where the workload starts, the public half of the
  TLS key of the relay, and the public half of a key that the agent makes
  for the question. It is in a box to the driver's key from
  the key of the container, which the agent reads from its environment at its
  start. The answer is the manifest, in a box from the
  driver's key to the key of the
  question. The box names the uid of the actor, and the
  agent takes no answer for another one.
- The driver takes the directory of the question by OpenShell's rule for
  the `WORKDIR` of an image (`workspace_root` in `src/plan.rs`). A directory
  that the rule refuses, such as `/etc` or one under `/proc`, is a report.
  So is a directory of the driver in the container, such as `/.openshell`,
  and another directory than the one of the sandbox's first start, which
  the record keeps: OpenShell lets the workload write its workspace, and
  the workload can put a link in the place of its working directory.
  A question that the driver refuses is the report of its start only
  before the manifest of the boot. After the manifest it is no report:
  the driver answers `404` and changes nothing.
- A manifest carries files, an environment, a command and the settings of
  the relay: the address where it listens, the host and the port of the
  front, the CA of the front, and the client certificate that the driver
  signed for the TLS key of this boot. The agent binds the relay, writes
  the files with mode 0600 into `/dev/shm/openshell-substrate`, a tmpfs,
  and starts the command. Then it asks no more.
- From then on the agent collects ended processes, as process 1 does. When
  its child ends, it ends each other process of its container, stops the
  relay, removes the child's files and tells the driver which generation
  ended and the exit code of the child, again each
  30 s, and 1 s after a report that got no answer or a 5xx. The driver
  writes the report to the record as the cause of the sandbox, ends the
  launch of the boot, withdraws its route and suspends the actor of a boot
  that the record names by its activation uid
  ([Loss and recovery](#loss-and-recovery)), and the gateway shows the
  sandbox as Error. The agent starts no child again: the next
  start of the sandbox is a boot, with a new agent.

**The relay** (`agent/src/relay.rs`). OpenShell refuses a boundary listener
on a loopback address, and the only way out of the actor is Substrate's
egress, which takes a TLS connection by its server name. So the relay
listens on the actor's address, `169.254.17.2:17777`, and takes a
connection from that address only. For each connection it asks Substrate's
resolver for the front, dials the front through the egress over TLS 1.3,
verifies the front with the CA of the manifest, shows the client
certificate of the boot, and copies the bytes both ways. It reads the
meaning of none of them. A connection to the front has 10 s to connect and
10 s for its handshake.

**The client certificate** (`src/leaf.rs`). The driver signs it for the
public key that the agent named, with the CA of the agents
(`relay.client_ca_cert_file`). Its subject is `CN=openshell-substrate-agent`
and it has no name of a host. It ends when the CA ends. The driver keeps
its SHA-256 in the record of the boot, and the front gets a route only for
that certificate. The driver signs no certificate while the CA ends within
24 h, and refuses a create and a start then.

**`openshell-sandbox`** runs on its bootstrap file and a TLS pair, mode
0600 in `/dev/shm/openshell-substrate`. It reads its bootstrap and unlinks
it, checks the `substrate.actor_uid` claim against `/run/ate/actor-uid`,
refuses to run unless it is non-root, capability-free and `no_new_privs`
and has the uid and gid that the launch names, and probes the kernel for
Landlock, seccomp user notification, socket virtualization, loopback
confinement and a DNS relay bind. Then it dials its supervisor at
`169.254.17.2:17777` with the route of its boot (`RuntimeInitiatedTlsTcp`),
which is the relay, and serves TLS over that connection. It forks the
workload under seccomp and Landlock, as its own uid and gid in the working
directory, and brokers the workload's network calls. It refuses a working
directory of an image that this identity cannot enter and write.

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant SB as openshell-sandbox
  participant R as relay, in the agent
  participant EG as atenet-egress
  participant F as front
  participant D as driver
  participant M as member

  SB->>R: connect to 169.254.17.2:17777
  R->>EG: TLS 1.3 to the front, by its server name
  EG->>F: the same bytes, tls_passthrough
  Note over R,F: mTLS: the front shows a certificate of the CA of the front, the relay the client certificate of the boot
  SB->>F: the routing preface with the route of the boot
  F->>D: POST /v1/admit: the route, the SHA-256 of the client certificate
  D-->>F: the address of the owner, the epoch, the owner
  F->>M: dial the runtime port, send the preface
  M-->>F: accept
  F-->>SB: accept, with no member address
  Note over SB,M: the TLS of the boundary, end to end. The relay and the front copy bytes
```

## Lifecycle

```mermaid
stateDiagram-v2
  direction TB
  [*] --> SUSPENDED: CreateActor
  SUSPENDED --> RESUMING: ResumeActor (create_sandbox, start_sandbox)
  RESUMING --> RUNNING: booted, the probe answered
  RESUMING --> CRASHED: the wakeup probe timed out
  RUNNING --> SUSPENDING: SuspendActor (stop_sandbox, a failed boot)
  SUSPENDING --> SUSPENDED: checkpointed, worker freed
  RUNNING --> CRASHED: worker pod gone
  RUNNING --> REVERTING: RevertActor (a start with a report)
  CRASHED --> REVERTING: RevertActor (stop_sandbox, start_sandbox)
  REVERTING --> SUSPENDED: last external snapshot
  RUNNING --> DELETING: DeleteActor (delete_sandbox)
  SUSPENDED --> DELETING: DeleteActor
  CRASHED --> DELETING: DeleteActor
  DELETING --> [*]

  note right of RUNNING
    gateway phase Ready
    Ready=True (ContainerRunning)
    with a cause in the record: Error
    with no matching launch of its boot: normally Error (NoLaunch)
  end note
  note left of SUSPENDED
    with a confirmed stop or a snapshot: Stopped
    Suspended=True, Ready=False (ContainerStopped)
    with neither: Ready=False (DependenciesNotReady)
  end note
  note left of RESUMING
    gateway phase Provisioning
    Ready=False (ContainerStarting)
  end note
  note right of CRASHED
    gateway phase Error
    Ready=False (ActorCrashed)
    revert or delete only
  end note
```

An actor is born `SUSPENDED`, with no snapshot. Each resume boots a microVM
and starts the container. A suspend checkpoints the changes that the
container made to its root file system and discards the guest, and the
next resume boots the actor with those changes in place. If its worker pod
disappears, or the wakeup probe of a resume times out, it is `CRASHED`; from
there only `RevertActor`, which
puts it back at its last external snapshot, or delete are allowed. The gateway
sees `CRASHED` as Error; its `stop` makes the driver revert the actor, and the
next `start` boots it.

The gateway refuses its own suspend (`openshell sandbox suspend`): the
driver does not advertise the capability, and `suspend_sandbox` answers
Unimplemented. A `start` mints a new generation and boots the actor.
Inside, the agent asks the driver at its boot, gets the manifest of the new
launch, and starts its child, so each start has a new workload, a new
route and a new instance in the pool. The files that
the workload wrote in its working directory are there after the start.
Nothing keeps the memory of a workload.

The agent takes a launch at its boot only, and `ResumeActor` does nothing on
an actor that runs. So a `start` of a `RUNNING` actor suspends it first. A
start with the generation of the boot that runs suspends nothing (the row
of `start_sandbox` above). After
a `ResumeActor` that returned Ok the driver ends the start in one section
of the lock of the tickets (`Start::end` in `src/tickets.rs`). A report of
an agent that comes before that section fails the start. The start fails
too when its launch has no manifest then: no agent took the launch of this
start. A start with no report closes its ticket in that section. A launch
that comes back after it gets no manifest: the driver retires the record
of that launch and withdraws its route. A report that comes after it is of
the boot that runs. A start that worked also clears the cause and the
explicit stop of the record (`Launches::replaced`). When that write fails,
the driver logs a warning. A cause of the boot before it that is still in
the file is superseded, and has no effect on the new boot. After a
`ResumeActor` that failed the driver has no such section. It checks one
time for a report. When the driver has the report at its check after a
failed resume, the error names it. A report can come after that check and
before the ticket of the start closes, and the error does not name it.
The calls of one sandbox run one at a time, in the order in which they
began to wait (`src/order.rs`), so a second `start_sandbox` waits for the
first.

A suspend from the Substrate side (`kubectl-ate suspend`) is a stop for the
gateway. The driver reports a `SUSPENDED` actor that has a snapshot as
Stopped, whoever suspended it, and a `start` boots it with a new workload. A
poll of the watch ends the launch of that boot and withdraws its route. A
resume from the Substrate side of a stopped sandbox boots the microVM, and
its agent gets no launch: the driver answers 404 while no start of the actor
is under way. Substrate ends that resume when its wakeup probe times out,
120 s later, and the actor is `CRASHED`. The gateway shows Stopped the whole
time, and its next `start` reverts the actor and boots it.

### An explicit stop

An explicit stop is a `stop_sandbox` call of the gateway. A suspend from
the Substrate side, the suspend inside a `start` and the suspend of a
failed boot are not explicit stops: they write no stop to the record.

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant GW as gateway
  participant D as driver
  participant REC as record
  participant API as ate-api-server
  participant P as pool

  GW->>D: StopSandbox
  D->>REC: the stop as pending, for a sandbox with no live launch
  D->>API: GetActor
  D->>REC: the launch as stopping, with the pending stop
  D->>REC: the target of the stop: the boot that the read names, or a revert
  D->>API: SuspendActor or RevertActor, with the uid and the version of the read
  API-->>D: Ok
  D->>REC: one write: the stop confirmed, the launch retired, the cause acknowledged
  D->>P: withdraw the route
  D-->>GW: Ok
```

The record has the stop before the driver sends a call that changes the
actor: a pending mark with the uid of the actor, and the state `stopping`
on the launch of the boot. That write ends a revert that the driver owes
for the cause. While the mark is pending the driver reports
`Suspended=False`, in each state of the actor but `DELETING` and
`UNSPECIFIED`, whose rows come first. The front keeps the
connections of a `stopping` route and gets no member for a new one, and the
watcher of the boot counts no reading.

The mark has a target (`src/lifecycle.rs`). A new mark names the boot of
the cause of the actor, else the boot of its `launched` or `stopping`
launch, when the record has the activation uid of that boot (`target` in
`src/launches.rs`). Else it starts with none, and a read
that shows the actor running gives it the boot of that read, by Substrate's
activation uid. A read that shows a `CRASHED` or `REVERTING` actor makes it
a revert. Each call names the version of its read. A read with no version,
and a read of a running actor that names no activation, send no call, and
the stop answers `Unavailable`.

The driver confirms the stop only on evidence: a call of the stop returned
Ok, or a read shows the actor `SUSPENDED`. One write confirms the stop,
retires the launch and acknowledges the cause of the sandbox. It also ends
the call that the driver owes for the cause. The driver
withdraws the route after that write. The call answers Ok only when the
record has the stop as confirmed.

A stop that fails ends in one of these ways:

- A read after the failure shows the actor stopped: the driver confirms the
  stop.
- A read shows the actor running the boot of the launch: the launch is
  `launched` again. The pending mark of the stop stays in the record.
- A read shows the actor running another boot than the one of the target:
  one write ends the launch and the pending stop, and the driver withdraws
  the route of the old boot (`Launches::fence`).
- A read says nothing, for example because it failed: the mark stays
  pending and the launch stays `stopping`, until the next `stop_sandbox` or
  `start_sandbox` of the sandbox.

The driver refuses a stop with `FailedPrecondition` when it has no record
of the sandbox, or the record is of another actor of the name. It also
refuses a stop of an actor that is `RESUMING` or `DELETING`: Substrate
refuses the call of a stop for these states.

## Sequences

### A boot: create or start

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant GW as gateway
  participant D as driver
  participant API as ate-api-server
  participant AG as agent, in the actor
  participant P as pool
  participant M as member

  GW->>D: CreateSandbox or StartSandbox, with the launch authentication
  Note over D,API: a create: CreateActorTemplate, CreateActor, GetActor, CreateActorEgressPolicy with the two rules
  Note over GW,D: the launch goes to tickets, in memory
  D->>API: ResumeActor
  API->>AG: boot the microVM, start the container, wakeup probe again and again
  AG->>D: the first question: the actor uid, the working directory, the public key of the relay
  D->>D: sign the client certificate, write the record as launching
  D->>P: register the instance under a new route
  P->>M: place the instance
  D->>D: write the record as launched, start the watcher
  D-->>AG: the manifest, in a box for the key of the question
  AG->>AG: bind the relay, write the files, start openshell-sandbox
  AG-->>API: 200 for the probe, the actor is RUNNING
  API-->>D: ResumeActor returns
  D->>D: keep the activation uid in the record, drop the ticket
  D-->>GW: the response
  Note over AG,M: openshell-sandbox dials its supervisor through the relay and the front
  M->>GW: the report of the instance, and the sandbox is Ready
```

Every `create_sandbox` is a boot of a microVM, and so is every
`start_sandbox`: there is no golden snapshot, and a snapshot holds no
memory. The first question of a boot starts the launch in a task of its
own. An agent that asks while that task runs waits up to 6 s for its
answer, gets a `503` after that, and asks again. After the pool took the
registration, the driver waits up to 3 s for the first report of the
instance from its member before it answers the agent.

When the pool does not take the registration, the driver retires the
launch, and the start fails with `the supervisor pool did not take the
sandbox:` and the cause, for example that no member has room.

### Reaching the workload, and its egress

Ingress is the gateway: `openshell sandbox exec` runs a command
inside the sandbox, through the gateway and the instance of the sandbox in
its member. Substrate's router has no path in; see atenet above.

Egress is decided by OpenShell, in the member. The sandbox intercepts the
workload's `connect(2)` with seccomp user notification and asks its
supervisor, which allows a connection only when the policy names the
destination host, the port, and the binary that makes the call. A denied
call fails with `EACCES` inside the sandbox. The member then makes the
allowed connection from its own Pod. So an allowed connection does not pass
Substrate's egress, and the `EgressPolicy` of the actor has no rule for it.
What a member can dial is the second limit, and the NetworkPolicy
`supervisor-egress` sets it ([Network policies](#network-policies)). With
`network.host_gateway_ip`, the registration of each launch has the address
of `host.openshell.internal`, and the member dials it for the name when the
sandbox's policy allows the name.

### Suspend and resume

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant OP as kubectl-ate or the driver
  participant API as ate-api-server
  participant AT as atelet
  participant AM as ateworker-microvm
  participant S as object store

  OP->>API: SuspendActor(alice)
  Note over OP,API: RUNNING → SUSPENDING
  API->>AT: Checkpoint
  AT->>AM: CheckpointWorkload
  Note over AT,S: pause the VM, tar the rootfs upper of the container. No guest memory is written
  AM->>AM: tear the VM down
  AT->>S: upload the snapshot files
  Note over OP,AT: SUSPENDED, the worker assignment cleared
  OP->>API: ResumeActor(alice)
  Note over OP,AT: SUSPENDED → RESUMING, a free Worker, maybe another pod
  API->>AT: Restore
  AT->>S: fetch the snapshot files
  AT->>AM: RestoreWorkload
  Note over AT,S: a cold boot of a new microVM with the rootfs upper back in place
  AM->>AM: wakeup probe until it answers 200
  Note over AM,S: the agent of the boot asks the driver. In a gateway start it gets the manifest of the new launch and starts its child, and the probe passes
  Note over AM,S: in a resume that is no start of the driver it gets 404, and the probe times out
  API->>API: RUNNING
```

A checkpoint pauses the VM, writes the rootfs upper layer of the container
to the object store, and tears the VM down. It writes no guest memory. A
resume picks any free worker, possibly on a
different pod, fetches the snapshot, and boots a new microVM with the upper
layer in place. No process is in a snapshot: the agent, its relay,
`openshell-sandbox` and the workload are new, and the helpdesk agent's chat
history and its `booted` timestamp start again. The instance in the pool is
new too, under a new route.

### Loss and recovery

Each row says what a loss takes, what stays, and what brings the sandbox
back. The mechanism is in the code; the harness tests the rows that name a
test.

| Loss | What is lost | What stays | What recovers |
|---|---|---|---|
| The gateway pod restarts | The tickets, the watchers and the pool view in memory. A start that is under way fails. The API for the front answers `the pool view is not loaded` until the gateway has the view again | The records, the gateway's database, the actors. The front closes nothing while the driver does not answer. A sandbox that runs keeps its boot and its route (`gateway-test.sh`) | The gateway patches a new token, the members attach again, and the driver does [what a restart does](#what-a-restart-of-the-driver-does), which needs one list of the atespace |
| A member ends | The instance of each sandbox that it supervises, with its sessions and the files of its session directory. The connections of those sandboxes end | The actors, which run until the driver suspends them or a `stop` does. The records. The instances of the other member | The watcher of each boot reads the pool once a second. An instance that failed in two readings, or that the watcher reads as absent for 30 s without a break, becomes the cause of the sandbox when one more reading, with the turn of the actor, says the same: the driver ends the launch and withdraws the route, and the gateway shows Error. The watcher reads an instance as absent when the pool calls the route expired, or when the owner of the route reports no instance of this sandbox under it. A route with no owner gives a reading that is neither and starts both counts again, so the end of a member gives no verdict while the pool has no owner for the route (Lifecycle 13 of [shortcomings.md](shortcomings.md)). The driver suspends the actor of a boot that the record names by its activation uid (the text after the diagram below). `stop`, then `start`, makes a new boot with a new instance. Whether the pool places an instance on the other member before that is OpenShell's rule, and the harness has no test of it. How long OpenShell keeps the owner record of the withdrawn route is in Lifecycle 5 of [shortcomings.md](shortcomings.md) |
| A front ends | Each connection that it carried | The actors, the instances, the records, the connections of the other front | The relay makes a new connection for each new connection of `openshell-sandbox`, and the Service gives it to a front that is ready. Whether a sandbox goes on after the cut is OpenShell's rule for a lost boundary: at the pin a member waits up to 30 s for a new connection of the route. When each front is gone, the Service needs a ready front in time for the sandbox to connect again through it. When the sandbox does not go on, the row of a member that ends applies |
| A worker pod is gone | The microVM and its memory. What the container wrote since the last stop | The snapshot of the last stop. The record | The actor is `CRASHED` and the gateway shows Error. A poll of the watch ends the launch and withdraws its route. `stop` reverts the actor, and `start` boots it on another worker (`gateway-test.sh`) |
| `openshell-sandbox` ends in the actor | The workload. The driver withdraws the route of the boot, so that its owner can stop the instance | The actor, which runs until the driver suspends it or a `stop` does. The record | The agent reports it. The driver writes the cause to the record, ends the launch and withdraws the route, and the gateway shows Error. It suspends the actor by the rule of the row of a member that ends. `stop`, then `start`, makes a new boot |
| A record of the driver is gone while its actor exists | The driver's name for the sandbox, the route of its boot and the hash of its certificate. The driver calls the route gone, so the front closes its connections | The actor. The gateway's own catalog | `start_sandbox` writes a new record and makes a new boot. The driver refuses `stop_sandbox` for a sandbox with no record. The driver does not withdraw the route of the lost record |
| The Secret of the token is gone | The delivery of each later token to the members | The actors and the records | A write of the gateway fails with the text that the Secret does not exist, and goes again each 5 s. Create the Secret empty |
| The CA of the agents ends | Each client certificate that it signed ends with it: the front refuses each new connection of a relay with such a certificate | The actors | A new CA in the trust of the front and in the driver's file, and a `stop` and a `start` of each sandbox of the old CA. The driver refuses a create and a start from 24 h before the end |

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant M as member
  participant P as pool, in the gateway
  participant D as driver, watcher of the boot
  participant API as ate-api-server
  participant GW as gateway
  participant U as user

  M--xP: the member ends
  loop once a second
    D->>P: what does the pool say about the instance of this route?
  end
  Note over D,P: the instance failed in two readings, or each reading for 30 s says that it is absent
  D->>P: with the turn of the actor, one more reading, which says the same
  Note over D: one write: the launch retired, the cause, the suspend that the driver owes
  D->>P: withdraw the route
  D-->>GW: the event SupervisorFailed, and Ready=False with the cause
  D->>API: GetActor, then SuspendActor with the uid and the version of the read
  API-->>D: Ok
  Note over D: one write: the driver owes no suspend
  GW-->>U: the sandbox shows Error
  U->>GW: stop, then start
  Note over GW,D: the stop acknowledges the cause. The start makes a new boot, a new route and a new instance
```

The watcher takes the turn of the actor and reads the instance one more
time before it writes (`src/verdict.rs`). One write retires the launch and
keeps the cause. Then the driver withdraws the route, so that its owner can
stop the instance, and sends the event. It suspends the actor of a boot that the
record names by Substrate's activation uid: a `GetActor`, then
`SuspendActor` with synchronous durability, the uid and the version of
that read. After `Aborted` it reads and sends one more time. A read that
shows no actor, a later actor of the name, a `SUSPENDED` or `CRASHED`
actor, or another boot ends the debt with no call. A try that does not end
the debt goes again with the turn of the actor, after a wait that starts at
1 s and doubles to 60 s at most, and at a restart of the driver. A stop that is
not confirmed holds the suspend back unless its target is the failed boot.
A boot that the record does not name by an activation uid gets no suspend:
its actor holds its worker until the `stop`.

The report of an agent for a boot that runs ends that boot in the same
way (`Launches::keep` in `src/verdict.rs`). The endpoint of the agents
writes it with the lock of the tickets, so no start of the actor begins or
ends during the write. One write retires the launch and keeps the cause,
with the agent as its source. Then the driver withdraws the route, sends
the event `NoChild`, and a task suspends the actor with the turn of the
actor, by the rules of the paragraph before. The agent gets 200 only when
the record has the cause. A report of the boot whose cause the record has
gets 200 and changes nothing, while no later start of the actor holds the
ticket. With such a start, the report of another boot gets 503 until that
start ended the boot before its own, and 404 after it. A report for a
launch that is `stopping` gets 503, and so does a report whose cause the
driver cannot write: the agent sends it again 1 s later. A report whose
box and whose token name two actors gets 403. So does a report of another
actor of the name, while the tickets have an entry of the name with
another uid. The tickets are empty after a restart of the driver. Then
such a report comes to the check of the record, and gets 404 for a record
of another actor. A report that is of no start under way and of no boot
that runs gets 404, and so does a report for a name that has no sandbox.
The driver keeps no cause for these.

The record names the call that the driver owes for a cause (`owes`). It is
a suspend for a boot whose instance failed, and for a boot whose agent
reported after its start. It is a revert for the boot of a start that
failed with a report. The record has that revert before the driver sends
it. The start makes the first try, and a task makes the later ones, with
the same waits: a `GetActor`, then `RevertActor` with the uid and the
version of that read, for an actor that is `RUNNING` or `REVERTING` and
whose read names that boot. The write of an explicit stop and the launch
of a later start end an owed revert. The status of a `RevertActor` that
failed is in the log of the driver only.

An instance that exited, in two readings and one more with the turn, is no
failure. The driver sends the event `InstanceExited` with the exit code,
changes no record, and the watcher of the boot ends.

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant OP as operator
  participant CTL as ate-controller syncer
  participant API as ate-api-server
  participant D as driver
  participant P as pool

  OP->>CTL: the worker pod is gone
  CTL->>API: DeleteWorker(worker)
  Note over CTL,API: alice RUNNING → CRASHED, assignment cleared. bob on the other worker is untouched
  D->>API: ListActors, in a poll of the watch
  D->>P: the boot is over: retire the launch, withdraw the route
  OP->>D: openshell sandbox stop, which the driver turns into RevertActor(alice)
  Note over API,D: CRASHED → REVERTING → SUSPENDED, holding the last external snapshot
  OP->>D: openshell sandbox start, which the driver turns into ResumeActor(alice)
  Note over OP,API: the driver waits for room if the start beats the registration of the new worker
  API-->>OP: RUNNING, a new workload, a new route
```

A worker pod that vanishes takes its actor to `CRASHED`, and the Deployment
replaces the pod. A plain `kubectl delete pod` does not model
this: the pool's grace period is an hour and ateworker waits for the guest
workloads, so the actor stays `RUNNING` on a `DRAINING` worker. Recovery
through the gateway is Error, `stop`, `start`: the driver sends
`RevertActor`, then `ResumeActor`. What the container wrote since the last
stop is lost, and a sandbox that had no stop boots from its images. The
workload is a new one, as after each start.

## Network policies

The harness applies these NetworkPolicies
(`harness/gateway/supervisor.yaml.tmpl`, `front.yaml.tmpl`,
`deployment.yaml.tmpl`). They need a network plugin that enforces
NetworkPolicy.

| Policy | Namespace | Selects | Allows |
|---|---|---|---|
| `no-ingress` | `openshell-supervisor` | each pod | no ingress, but for what the two ingress policies below allow |
| `no-egress` | `openshell-supervisor` | each pod | no egress, but for what the two egress policies below allow |
| `supervisor-egress` | `openshell-supervisor` | the members | egress to the DNS of the cluster, to the gateway pod on the gateway's port, to the model endpoint of the harness (pods `app: ollama` of the atespace, port 11434), and by TCP to each address outside IANA's special-purpose IPv4 ranges. No other address of the cluster, of a node or of a private network is left |
| `front-egress` | `openshell-supervisor` | the front | egress to the DNS of the cluster, to the gateway pod on the port of the API for the front, and to the members on port 5500 |
| `front-from-egress` | `openshell-supervisor` | the front | ingress from the pods `app: atenet-egress` of `ate-system`, on port 8443 |
| `supervisor-from-front` | `openshell-supervisor` | the members | ingress from the front, on port 5500 |
| `openshell-gateway` | the atespace | the gateway pod | ingress from the members on the gateway's port, from the front on the port of the API for the front, and from the pods `app: atenet-egress` of `ate-system` on the port of the endpoint of the agents |

```mermaid
flowchart LR
  egress["atenet-egress<br/>ate-system"]
  front["front"]
  member["member"]
  gw["gateway pod<br/>atespace"]
  dns["cluster DNS"]
  pub["public addresses, TCP"]
  model["model endpoint<br/>atespace, 11434"]

  egress -- "8443" --> front
  egress -- "endpoint of the agents" --> gw
  front -- "API for the front" --> gw
  front -- "5500" --> member
  member -- "gateway port" --> gw
  front --> dns
  member --> dns
  member --> pub
  member --> model
```

The CLI of the harness reaches the gateway through a port-forward, which no
policy sees. `conformance.sh` adds one more policy for the time of its run:
`supervisor-to-test-host` lets the members dial the address of the test
host by TCP.

Each selector is a label, so a rule covers both members or both fronts. No
rule lets a member reach the other member or a front, and none lets a front
reach the other front.

## What a tenant can and cannot reach

A tenant is the workload of a sandbox, and whoever controls it.

What it can reach:

- The hosts that the policy of its sandbox allows, from the binaries that
  the policy names, when `supervisor-egress` also lets a member dial them.
- The gateway, when the policy of its sandbox names the host and the port
  of the gateway. The text after the table says why.
- Loopback inside its sandbox.

Two limits hold two kinds of connection. A connection that a process of
the actor makes itself passes Substrate's egress, and the `EgressPolicy`
of the actor holds it: two rules, for the endpoint of the agents and for
the front. A connection of the workload is of another kind. OpenShell
decides it by the policy of the sandbox, and a member then makes it from
its own Pod. There `supervisor-egress` decides what the member can dial:
the DNS of the cluster, the gateway on its port, the model endpoint of the
harness, and by TCP each address outside its excepted blocks.

What it cannot reach, and what holds it back:

| Target | What holds it back |
|---|---|
| A host that its policy does not allow | OpenShell: the sandbox brokers each `connect(2)`, and its supervisor refuses it |
| An address of the cluster, of a node or of a private network that `supervisor-egress` does not name, also when the policy of the sandbox allows it | `supervisor-egress`: a member cannot dial it. The rule names the DNS of the cluster, the gateway on its port and the model endpoint of the harness, and a member can dial those |
| The key of the agent, which seals a question to the driver | It is in the environment of the agent, which is not dumpable, so the workload cannot read it through `/proc`. The agent does not give it to its child |
| The TLS key of the relay | It is in the memory of the agent only |
| The bootstrap files of its sandbox | They are in a directory of mode 0700, and OpenShell's Landlock rules keep the workload out of it. `openshell-sandbox` unlinks its bootstrap after it read it. The agent and the workload have the same uid, so this rests on Landlock ([shortcomings.md](shortcomings.md), Security) |
| The route of another sandbox | The front gets a member for a route only with the client certificate that the driver signed for the boot of that route. Another certificate gets `403` |
| A member, by its address | The front gives a relay no member address. `supervisor-from-front` lets the front only reach the runtime port. The `EgressPolicy` of the actor has no rule for a member |
| The gateway and the Kubernetes API, by a connection of the actor itself | The `EgressPolicy` of the actor has two rules, and neither names them |
| The Kubernetes API, through a member | `supervisor-egress` has no rule for the API, so a member cannot dial it at an address in the excepted blocks ([shortcomings.md](shortcomings.md), Security 13). A member and the front have no ServiceAccount token |
| The driver's API for the front | It asks for a client certificate of the front, and the actor has no egress rule for it |
| The launch of another actor | The driver answers a question only when its box and its actor JWT name the same actor, and seals the answer for that actor |

The relay takes each connection from the actor's own address. So a process
of the actor that is outside OpenShell's isolation can use the relay, and
the relay shows the client certificate of the boot for it. With the route
of the boot it reaches the member of its own route, and no other.

The gateway is not in this table. `supervisor-egress` lets a member dial
the gateway on its port, because a member has its session there, and the
NetworkPolicy of the gateway takes that port from each member. OpenShell
allows a private address for a host that the policy of a sandbox names
exactly, and the port of the gateway is not one of the ports that it
blocks. So a sandbox policy that names the host and the port of the
gateway lets the workload reach the gateway through a member. The gateway
of the harness asks a user for no authentication. So the harness is for
sandbox policies that the operator trusts
([shortcomings.md](shortcomings.md), Security 14). This is from the code.
One probe by hand on a kind cluster of the harness agreed: a workload
with such a policy finished a TLS handshake with the gateway, and one
without it got a refusal. The harness has no test of it.

One limit is not in this table. A member supervises many sandboxes in one
process, so it is one trust domain for all of them
([shortcomings.md](shortcomings.md), Security).

## Credentials

OpenShell's sandbox and supervisor authenticate to each other with a pair of
Ed25519-signed JWTs and TLS material bound to one session id, and the
supervisor authenticates to the gateway with a token from the same launch.
The gateway mints the launch authentication per sandbox and per start
(`launch_authentication` on `CreateSandbox` and `StartSandbox`), with a new
runtime generation and auth epoch each time. The driver makes a launch from
it (`src/plan.rs`): the manifest for the agent, with the files, the
environment and the command of `openshell-sandbox` and a new TLS pair for
the boundary, and the registration for the pool, with the tokens of the
supervisor and a new proxy CA. A template is shared, so none of this is in
a template or in an image. The driver holds the launch in memory for the
time of the start (`src/tickets.rs`), and the agent gets its manifest at
its boot:

```mermaid
%%{init: {"sequence": {"wrap": true}}}%%
sequenceDiagram
  autonumber
  participant GW as gateway
  participant D as driver
  participant EG as atenet-egress
  participant AG as agent
  participant P as pool

  GW->>D: CreateSandbox or StartSandbox: the launch authentication, the generation
  Note over GW,D: the launch, in memory, as the ticket of this start
  Note over D,EG: CreateActorEgressPolicy on the first create, then ResumeActor
  AG->>AG: make the TLS key of the relay, in memory
  AG->>EG: POST /v1/agent, a box from the key of the container: the actor uid, the working directory, the public key of the relay, a key for the question
  Note over EG,AG: TLS to network.launch_host. The egress answers with a certificate of its own CA, which the agent verifies with /run/ate/egress-ca.pem
  EG->>D: the same request with Authorization: Bearer <actor JWT>, over TLS
  Note over D,EG: the https rule replaces the header with the actor JWT, audience = the driver, 600 s. The egress verifies the driver's certificate against the roots of the install
  Note over GW,EG: the driver verifies the JWT against the IdP's JWKS: signature, issuer, audience, expiry, sub = actor/<atespace>/<name>. The uid of the token must be the uid of the ticket and the uid in the box
  D->>D: sign the client certificate for the public key of the relay
  D->>P: the registration: the tokens of the supervisor, the runtime descriptor, the proxy CA with its key
  D-->>AG: the manifest, in a box from the driver's key to the key of the question: bootstrap.json, the TLS pair of the boundary, the client certificate, the CA of the front
  AG->>AG: open the box, check the actor uid, write the files with mode 0600, start openshell-sandbox, which checks the claim against /run/ate/actor-uid
  Note over GW,D: ResumeActor returns. The driver checks that an agent took the launch, and drops the ticket
```

Eight things make this safe:

1. The egress mints the actor JWT only for that actor's own request, so the
   driver knows which actor asks without a shared secret in any image. The
   token goes to the driver over TLS, and the egress verifies the driver's
   certificate first.
2. The driver takes a request only in a box from the key of the container. The
   agent has that key from its environment, and its child
   and the workload do not. So another process of the actor gets nothing from
   the driver and tells it nothing.
3. The key of the container is the same in each sandbox, so the box names the
   uid of its actor next to its version, and the driver refuses a box with
   the token of another actor on it before it reads more. A request of one
   actor, sent again for another one, changes nothing.
4. The driver hands out a launch only while a start of that actor is under
   way, and in a box from its own key to the key of the question.
   That key is the agent's alone, and it makes a new one for each question.
   So the egress, which ends the TLS of the hop, gets the box and not the
   launch, and the
   agent takes a reply from the driver's key only, which the template gives
   it, and only as the answer to a question that it sent.
5. The box of a reply names the uid of the actor that the
   driver made it for, and the agent takes no reply for another one. A
   reader of the template has the key of the container and can
   make a question in the place of an agent's. The reply to it names the
   actor of its token.
6. The launch is bound to the actor's uid: the endpoint refuses a token whose
   `actor.ate.dev` uid is not the ticket's, and the sandbox refuses a
   bootstrap whose `substrate.actor_uid` claim does not match
   `/run/ate/actor-uid`, so material for an earlier actor of the same name is
   never accepted.
7. The private key of the relay never leaves the agent. The driver signs a
   certificate for its public half, and the front gets a route only for the
   certificate of the boot of that route. So a copy of the manifest does
   not open the route.
8. The driver keeps no credential of a sandbox on disk. A record has the
   SHA-256 and the public key of a certificate, and no private key and no
   token.

A boot that is no start of the driver, such as a Substrate-side resume, gets
nothing. The driver answers 404 to each question while no start of the actor
is under way (`src/endpoint.rs`).

The endpoint checks the token, the atespace and the record before it reads
the body of a request. It reads 64 KiB at most, for 10 s at most.

The limits of this, the one bundle of roots that the egress verifies the
driver against, the key of the agent in each template, one uid for the
agent and the workload, and one member for many sandboxes, are in
[shortcomings.md](shortcomings.md).

## What a snapshot is, and what it is not

A snapshot is the rootfs upper layer of the container: the files that the
container wrote. It holds no memory and no process, so the agent,
`openshell-sandbox` and the workload are not in it, and each resume boots
new ones. The bootstrap files and the TLS pair of the boundary are in
`/dev/shm`, a tmpfs, and the key of the relay is in memory, so a snapshot
holds none of them. A snapshot is not a health check either: Substrate
reports an actor `RUNNING` whatever runs inside it. Three things cover that
here. The agent tells the driver when its child ends. The watcher of a
boot reads when the supervisor instance of the boot failed. In both cases
the gateway shows Error, and the driver suspends the actor of a boot that
the record names by its activation uid
([Loss and recovery](#loss-and-recovery)). And the probe of the
container passes only while the child of the agent runs or when the driver
has a report, so a boot whose agent gets no launch fails at the probe
timeout.

Templates are never garbage-collected. The driver's content-hash naming keeps
their number equal to the number of distinct sets of image, size and
configuration.
