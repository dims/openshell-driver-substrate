# Shortcomings

This file lists what does not work, what no test proves and what a gateway
user loses. Each item has a number inside its section, and the other docs
name an item as "Lifecycle 4". Each item says what is wrong, what a user or
an operator sees, and what would fix it. "At the pin" means OpenShell
`v0.1.12` and Agent Substrate at the commit in `substrate.rev`.
[handoff.md](handoff.md#words) has the words, and its table [Fault and
security checks](handoff.md#fault-and-security-checks) has the checks N1 to
N16.

## What a gateway user loses

The comparison is with a stock OpenShell deployment that has a supervisor
for each sandbox.

| The thing | What the user sees |
|---|---|
| The memory of a workload across a stop | A `start` boots a new workload. The files of its root file system are there. Its processes and its memory are not (Lifecycle 1) |
| `openshell sandbox suspend` and `resume` | The gateway refuses both, because the driver does not advertise `openshell.compute.suspend-resume` |
| An update of the image, the command or the environment | The gateway refuses it, because the driver does not advertise `openshell.compute.update-sandbox-configuration` |
| GPUs and user namespaces | The driver refuses the create (`request` in `src/shape.rs`). Substrate's `Control` API has no GPU field |
| Resource requests, `agent_socket_path` and `platform_config` | The driver refuses the create by the name of the field. The limits size the whole microVM |
| The `labels` of the template, and `sandbox_token` and `isolation_backend` of the spec | The driver reads none of them and gives no message |
| The `USER` of an image | Each sandbox of a driver runs as the uid and gid of `workload` in the driver configuration, 1000 when it names none. The driver refuses a policy with another number in `run_as_user` or `run_as_group`. A sandbox keeps the identity of its create: after a change of `workload` its start fails, and it must be made again |
| The `WORKDIR` of an image | The workload works in it. Nothing changes the owner of a `WORKDIR` other than `/sandbox`. A directory that the identity cannot use gives Error with `WorkspaceValidationFailed`. An image with no `WORKDIR`, or with `/`, gets `/sandbox` |
| A `WORKDIR` in or around a directory of OpenShell or of the driver | The start fails with the reason (`workspace_root` in `src/plan.rs`). A sandbox keeps the directory of its first boot, and a boot in another one fails |
| Workspaces | Each workspace of the gateway is in one atespace, and `delete_workspace` does nothing. Substrate gives no isolation between two workspaces |
| Ingress | Only the gateway's: `openshell sandbox exec`, `connect` and `openshell forward`. The driver sets up no path from Substrate's router to a workload |
| `host.openshell.internal` | The name works only with `network.host_gateway_ip` and a NetworkPolicy for that address. The harness sets the address, and `supervisor-egress` does not let a member dial it. `conformance.sh` adds such a NetworkPolicy for the time of its run, for each TCP port of the host |
| The sandbox authentication of a compute driver, and the rootfs tar path | Both are off: `supports_sandbox_authentication` is false, and `rootfs_tar_staging_dir` is empty |
| A source address for each sandbox | The peer of a workload connection sees the address of a member. `supervisor-egress` has no IPv6 block, so a member dials no IPv6 address |

### The four costs of the design

The supervisor of a sandbox is outside its actor, in a member of the pool.
That has four costs.

1. **Workload traffic leaves from the member pods.** A member dials each
   host that the policy of a sandbox allows. The `EgressPolicy` of an actor
   has two rules, for the driver and for the front (`egress_rules` in
   `src/shape.rs`). No connection of a workload passes Substrate's egress,
   so Substrate gives no limit, no credential and no log for it. The
   controls are the OpenShell policy of the sandbox and one NetworkPolicy
   for all members, `supervisor-egress`
   (`harness/gateway/supervisor.yaml.tmpl`). The harness allows the DNS of
   the cluster, the gateway, the pods `app: ollama` and the public IPv4
   addresses by TCP. A change opens a host for each sandbox whose policy
   allows it.
2. **Each sandbox depends on one tunnel through `atenet-egress`.** The
   connection from `openshell-sandbox` to its instance goes through the
   relay, Substrate's egress and a front. Each `exec` and each connection of
   the workload needs it. After a cut, `openshell-sandbox` dials again. A
   member waits 30 s at the pin for the next connection, from the time at
   which it sees the loss. When none comes, the sandbox ends in Error. Then
   `stop` and `start` make a new workload. Operations 5 and 6 have the cases
   and the results.
3. **A member is one trust domain for its sandboxes.** One
   `openshell-supervisor` process holds the policy, the tokens and the key
   of the proxy CA of each sandbox that it supervises. It makes their
   connections from one pod. At the pin each member dials the gateway with
   the same supervisor token, from the Secret `openshell-supervisor-token`.
   A fault in a member, or a workload that breaks into it, reaches the
   material and the traffic of its other sandboxes. The pool decides which
   member supervises a sandbox. Security 10 has what is tested.
4. **The gateway process holds more.** The driver runs in the gateway
   process (`gateway/src/main.rs`). So one process holds the store of the
   gateway and six keys. Three are the gateway's: its TLS key, the key that
   signs each launch, and the key of its credential store. Three are the
   driver's: the driver key, the key of its TLS certificate, and the key of
   the CA of the agents. It has a Substrate identity with `editor` on the
   whole atespace, and the right to patch the Secret of the supervisor
   token. It serves the endpoint of the agents and the API for the fronts. A
   fault in that process reaches each of these. The harness runs one replica
   (State and recovery 1).

### When this design is the wrong choice

- **Tenants that do not trust each other, on one gateway.** A member holds
  the material of each sandbox that it supervises (item 3). Such tenants
  need a gateway and a pool each.
- **A workload that must live through an outage of the tunnel of about a
  minute.** A member waits 30 s for the next connection after it sees the
  loss, and then the sandbox ends in Error (item 2). In the checks a gap of
  45 s ended no sandbox, and a gap of 70 s ended each one. The next start
  boots a new workload.
- **A deployment where the `EgressPolicy` of each actor is a required
  control.** That policy sees no traffic of a workload (item 1).
- **A need for a stop that keeps the memory of the workload.** Each start
  boots a new workload (Lifecycle 1).

## Lifecycle

1. **Each start boots a new workload, cold.** The gateway makes a new
   generation for each `start`, and `openshell-sandbox` answers
   `SuspendBoundary` with Unimplemented. The template asks for rootfs
   snapshots and has no golden snapshot (`src/shape.rs`). So a stop keeps
   the changes to the root file system of the container, and no process and
   no memory. Each create and each start boots a microVM. A Substrate-side
   suspend shows as Stopped too (`src/conditions.rs`). The fix is a suspend
   and resume contract in OpenShell.
2. **A start of an actor that runs costs a checkpoint and a boot.** The
   agent takes a launch at its boot only, so the driver suspends a `RUNNING`
   actor before it resumes it (`src/lifecycle.rs`). The suspend frees the
   worker. In a full worker pool the resume waits for room (item 6), and
   when none comes, the sandbox that ran shows Stopped. The gateway takes
   such a start from Completed and from an Error of the main process (item
   13). Only a second start of the same generation keeps its boot
   (`Launches::started`).
3. **A Substrate-side resume of a stopped sandbox gets no launch.**
   `kubectl-ate resume actor`, or a connection through `kubectl-ate proxy
   actor`, boots the microVM. Only a start of the gateway makes a launch, so
   the agent gets 404 each second (`src/endpoint.rs`). After 120 s
   Substrate's wakeup probe gives up, and the actor is `CRASHED`. In that
   time the actor holds a worker, and the gateway shows Stopped. With no
   `start` in that time, the gateway then shows Stopped with the reason
   `ActorCrashed`, and a `start` reverts the actor and boots it
   (`gateway-test.sh`). A `start` during the resume gets `ABORTED`, and the
   driver does not repeat it. The gateway then shows Starting, and Error
   when the resume ends: `stop`, then `start`. Known from the code only: the
   agent of the Substrate-side boot can take the launch of that `start`, and
   the actor then runs with the launch of a failed start.
4. **A failed instance or `openshell-sandbox` is reported, and nothing
   starts it again.** The agent reports the end of `openshell-sandbox`, and
   the watcher of a boot reads a failed instance from the pool
   (`src/verdict.rs`). The record gets the cause, the gateway shows Error,
   and the driver withdraws the route and suspends the actor. It owes that
   suspend only for a boot that the record names by its activation uid, so
   the actor of another boot holds its worker. The way out is `stop`, then
   `start`. An instance that exited is the event `InstanceExited` only.
5. **One start is one try.** When `openshell-sandbox` ends or does not start
   during a start, the start fails with the report of the agent
   (`src/tickets.rs`). The driver then reverts that boot (`src/driver.rs`).
   Until the revert passes, the actor can hold its worker (item 11). After a
   failed `create` the gateway deletes the sandbox. After a `start` that
   found no room it shows Stopped (`pool-test.sh`). No test shows what it
   shows after a `start` that fails with the report of an agent. Two
   failures take the whole probe time of 120 s: an agent of another wire
   version or with a request that the driver cannot open (State and recovery
   6), and a root phase whose drop fails.
6. **A start waits for room, a create does not, and nothing queues.** While
   each worker has an actor, `ResumeActor` returns `ResourceExhausted`. A
   `start` calls again each 2 s for 120 s and then fails (`resume` in
   `src/driver.rs`). Starts that wait get a worker in no order. A `create`
   with no room fails at once, and the gateway deletes the sandbox. The
   driver repeats a resume that lost its worker to another actor, four calls
   at most, and a stop after `Aborted`, one time. A delete can get `Aborted`
   while an earlier `DeleteActor` still runs: send it again.
7. **`stop` blocks on the upload.** `SuspendActor` runs with synchronous
   durability (`send` in `src/driver.rs`). The call lasts until the snapshot
   is in the object store, up to the driver's deadline of 6 minutes
   (`WORKER_DEADLINE` in `src/substrate.rs`). The time grows with what the
   sandbox wrote to its root file system. A start of an actor that runs
   (item 2) pays the same.
8. **The probe says only that `openshell-sandbox` started.** A resume passes
   its wakeup probe when the agent has started `openshell-sandbox`
   (`agent/src/run.rs`). The connection to the instance and the start of the
   workload come after it, and a failure there is a report (item 4). Nothing
   checks the workload itself.
9. **A failed start can leave the actor `RESUMING`.** When `ResumeActor`
   fails with `Unavailable`, or at the driver's deadline of 6 minutes, the
   actor can stay `RESUMING` on its worker. The driver reports it as
   starting and refuses a `stop` (`stop_is_refused` in `src/lifecycle.rs`).
   The actor holds its worker until a `start` goes on with the resume or a
   `delete` removes the actor. No test shows which phase the gateway shows.
10. **The driver relies on each resume being a boot.** Known from the code
    only. The agent asks for a launch at its boot only, and the microVM
    worker at the pin discards the guest at a rootfs checkpoint. If a resume
    kept the processes of an actor, its agent would ask for nothing. The
    start would then fail with `actor <name> runs, and its agent did not
    take the launch of this start` (`src/driver.rs`).
11. **The verdict for a lost supervisor takes time, and an owed call has no
    time limit.** The watcher of a boot reads the pool each second
    (`src/verdict.rs`). A failed instance needs two equal readings, and an
    absent one needs 30 s of them. A route with no owner starts both counts
    again: in that time the sandbox shows Ready, and an `exec` can fail. In
    check N10 the Error came after 33 s. The driver tries the suspend or the
    revert that it owes again, with a wait from 1 s to 60 s and no last try.
    The actor holds its worker in that time.
12. **A stop that fails can leave the sandbox in Stopping.** The record has
    the stop as pending before the first call (`src/driver/stop.rs`). When
    the calls fail and no read shows the state of the actor, the driver
    reports `Suspended=False` with no time limit (`src/conditions.rs`). A
    restart of the driver keeps the pending stop (`recover` in
    `src/launches.rs`). Only the next `stop` or `start` of the sandbox goes
    on. The fix is a stop that the driver finishes after its restart.
13. **A sandbox whose main process ended keeps its worker.** The end of the
    main process is OpenShell's own report. With the restart policy `never`,
    and with `on-failure` after exit code 0, the gateway shows Completed or
    Error and starts nothing. The driver suspends no actor for it, so the
    actor holds its worker until a `stop` or a `delete`. OpenShell refuses
    an `exec` of such a sandbox. `exit-test.sh` tests these with the exit
    codes 0 and 3. No script tests a `start` from Completed.
14. **A late request of an earlier boot can fail the next start.** A
    question of an agent names its actor and not its boot, and so does a
    failure report with no generation (`src/tickets.rs`). When the driver
    handles such a question of an earlier boot after the next start armed
    its ticket, it counts for that start. Such a report counts only before
    the first question of the new boot, and it fails the start at once. A
    late question that got the manifest fails it after the probe time of
    120 s. This needs a request that was on its way at the stop, for example
    one that waited for a key of the IdP (Security 7).
15. **A start right after a stop, and a create right after a delete, can
    take about 20 s more.** The driver withdraws the route of a boot only
    after Substrate confirms the stop or the delete. A stop can fail while
    the boot still runs. At the pin a member can then wait up to 20 s for
    the withdrawn instance to end (`INSTANCE_REMOVAL_GRACE`). That wait
    delays the assignments of later views of the pool. An OpenShell commit
    after the pin (`a176d8455`) begins the stop of an instance without the
    wait for a workload that is gone. In the traces of 12 and of 6 cycles, a
    transition is a create or a start, and the two of the first cycle do not
    count.

    | Trace | OpenShell | Result |
    |---|---|---|
    | 50 cycles of create, stop, start and delete of one sandbox, two members | `v0.1.12` | 33 starts and 30 creates took about 16 to 22 s. Each other one took about 2 s |
    | Two traces of 12 cycles each, two members, with the log lines of each member | `v0.1.12` | Each of the 28 transitions of 10 s or more was admitted 20.0 s after its member began to remove a withdrawn instance. Each of the 16 other ones was admitted more than 20 s after the last such removal began |
    | 6 cycles, one member | `v0.1.12` | Each of the 10 transitions took about 22 s |
    | 12 cycles, two members | `d8707611f` | 1 transition of 22 took 10 s or more |
    | 6 cycles, one member | `d8707611f` | No transition took 10 s or more |
    | The same two traces on arm64 | `d8707611f` | 3 of 22 and 3 of 10, each about 21 s |

## State and recovery

1. **One replica.** The tickets, the watchers and the pool are in the memory
   of one process. The records are files that the driver reads at its start
   (`src/registry.rs`). The database of the gateway is SQLite on a
   `ReadWriteOnce` volume, and the Deployment uses `Recreate`
   (`harness/gateway/deployment.yaml.tmpl`). So each rollout is downtime for
   the API, and a start in flight fails. A sandbox that runs keeps its boot
   and its route (`gateway-test.sh`). `XDG_STATE_HOME` of the gateway is an
   emptyDir. No run tried a second replica.
2. **Little reconciliation.** The driver brings its records in line with
   Substrate and the pool at its start. It does not start while
   `ate-api-server` gives no list of the atespace (`src/startup.rs`). After
   that, only a poll of the watch ends the launch of a boot that Substrate
   ended (`reconcile` in `src/launches.rs`). The poll runs only while the
   gateway reads a watch stream. A lost database of the gateway leaves
   actors that no sandbox names. A lost state directory cuts the tunnel of
   each sandbox that runs, at the next start of the gateway process. The
   driver then has no record of its route and calls the route gone (`terms`
   in `src/frontapi.rs`), so the front closes its connections. The driver
   refuses a `stop` of such a sandbox: the way out is a `start` or a
   `delete`.
3. **Ownership is by name.** The driver reports each actor of a template
   named `oshs-*` as a sandbox (`driver_actors` in `src/watch.rs`). Its
   Substrate identity holds `editor` on the whole atespace, so two gateways
   on one atespace see and change the actors of each other. One atespace has
   one driver mode ([Branches and tags](handoff.md#branches-and-tags)): the
   driver does not start in an atespace with an actor of a template named
   `oshl-*` (`live_actors` in `src/startup.rs`). It checks that at its start
   only. The fix is labels on actors in Substrate.
4. **The watch is a poll.** `watch_sandboxes` lists each page of the
   atespace each 2 s and compares (`src/watch.rs`). The cost grows with the
   atespace. A change reaches the gateway up to 2 s plus one list later, and
   of the changes between two polls only the last state. A `ListActors` that
   keeps failing is a warning in the log, and the gateway then gets no
   change of a sandbox. The fix is a watch RPC in Substrate.
5. **A boot needs the driver, the egress, the IdP, the pool, a front and
   their certificates.** The question of the agent goes over TLS through
   `atenet-egress`, with a token that the driver checks against the keys of
   the IdP. While one of them is down, or a certificate is missing, expired
   or not trusted, no agent gets its manifest. A create and a start then
   fail, at the probe time at the latest. With no member, or no room in one,
   they fail with the text of the pool (`src/launches.rs`). While no front
   works, a sandbox does not reach Ready.
6. **A sandbox keeps the agent of its create.** A sandbox keeps its
   template, with the image and the arguments of its agent. After a change
   of the wire version (`VERSION` in `wire/src/lib.rs`) the driver answers
   the agent of an older sandbox with 400 and keeps the report. That agent
   asks again, so its start fails with the report at the probe time. An
   agent whose request the driver cannot open gets 403 and makes no report:
   its start fails at the probe time (`request in no box of an agent`). The
   driver refuses the start of a sandbox whose `EgressPolicy` sends the
   token with no TLS. Make such a sandbox again.
7. **A withdrawal can be lost.** A record has the route of one boot, and the
   pool keeps a withdrawal in memory only. At its start the driver sends the
   withdrawal of each `retired` launch again (`withdraw_retired` in
   `src/launches.rs`). The driver can end after it removed a record or wrote
   a later launch, and before the gateway removed the instance. Then no
   record names the route. The instance then stays in its member until the
   pool ends it. The fix is a record of each route that is owed a
   withdrawal.
8. **The driver assumes that it is the only writer of its names.** The
   record names the uid of its actor, and a stop, a start and a delete name
   that uid. An answer of `CreateActor` or `DeleteActor` that does not come
   can leave three states. An actor with an `oshs-` template that no record
   names shows as one more sandbox. A record can name no actor: its create
   then fails with a text that names the way out, a delete and a new create.
   A record can name an earlier actor of the name: a stop and a start then
   fail with a text that names the two uids and no way out.
   `CreateActorEgressPolicy` takes no uid as a precondition. No test has
   these cases against a real Substrate.
9. **The records and the templates have no housekeeping.** One corrupt file
   under `<state_dir>/sandboxes` stops the driver from starting. A
   `.json.tmp` leftover stays until the next write of its record
   (`src/registry.rs`). When it opens the records, the driver converts a
   record that has the cause of a failure on its launch (`converted`). It
   does that before it checks its key and its TLS files (`src/startup.rs`).
   A start that fails after that leaves the converted records, and no code
   converts them back. The driver deletes no template.
10. **A gateway crash during a create leaves a sandbox that the gateway
    cannot delete.** OpenShell keeps its entry of such a sandbox with a
    pending driver operation, and the gateway then takes no delete and no
    retry for it. At its start the driver goes on with the resume of a boot
    whose launch it finds `launching` (`end_resume` in `src/launches.rs`).
    It writes that launch when the agent of the boot asks. When the process
    ended before that question, or after it wrote `launched` and before the
    agent had its manifest, the driver sends no call for the boot, and the
    actor can stay `RESUMING` on its worker (Lifecycle 9). Check N7 killed
    the gateway while a worker is chosen. After it the actor was `CRASHED`,
    its route was withdrawn, and the worker was free after about 120 s. The
    gateway kept the sandbox in Error. The fix is in OpenShell.

## Security

1. **The egress verifies the driver against one bundle of roots for the
   whole install.** The bundle of the ConfigMap that the install names
   (`--egress-upstream-ca-bundle-configmap`) replaces the public roots of
   the egress, for each actor and each `https` origin. A holder of the key
   of a CA in the bundle can make a certificate that the egress accepts for
   each such origin. The launch CA of the harness has a name constraint for
   one atespace, and no test shows that the egress enforces it. Its key is a
   file under `$WORK/egress-roots`. The fix is a bundle for one rule.
2. **The endpoint of the agents takes each sender.** The driver asks a
   client for no certificate (`src/endpoint.rs`). Each pod that reaches its
   Service can send a request, and the token and the key of the agent
   decide. The egress holds the token of an actor, which lasts 600 s. The
   driver reads its certificate at its start only. It checks the names and
   the key of the certificate and not its dates, and nothing warns before
   the certificate ends. The endpoint has no limit on connections: a peer
   that sends nothing after its handshake keeps its connection.
3. **A template holds the key of its agent, and the driver key has no
   rotation.** The driver makes the key of the agent from its own key
   (`src/keys.rs`) and puts it in the environment of the container. So each
   sandbox of a driver has the same key, and each reader of a template has
   it (`GetActorTemplate`). A holder that also has the token of an actor can
   take the manifest of a start, or end a boot with a false report. After a
   change of `network.launch_key_file`, each older sandbox fails its next
   start at the probe time. The fix is a secret value for each actor.
4. **The files of `openshell-sandbox` are in a tmpfs outside OpenShell's own
   directory.** The agent writes the bootstrap file and the TLS pair of the
   boundary into `/dev/shm/openshell-substrate`, for the uid of the workload
   (`agent/src/rootphase.rs`, `agent/src/run.rs`). OpenShell keeps a
   workload out of `/.openshell` whatever its policy grants, and `/dev/shm`
   is outside it. A policy that grants `/dev/shm`, `/dev` or `/` lets the
   workload read the directory. After a start that went well the directory
   has no file. In check N13 the files of a stop snapshot held no token and
   no private key.
5. **The agent and the workload are one uid.** After its root phase the
   agent has the uid of the workload and no capability. What keeps the
   workload from the agent and from `openshell-sandbox` is OpenShell's
   confinement of the workload: Landlock from the policy, seccomp and the
   brokered network. A policy that grants `/` gives the workload
   `/run/ate/actor-uid` and the directory of item 4. The agent is not
   confined, and its memory has the TLS key of the relay. A template has no
   field for seccomp, AppArmor or `no_new_privileges`.
6. **The probe port and the relay take each peer that reaches them.** The
   probe port 17902 answers each path, for each peer that Substrate's router
   admits and each process of the actor. A silent client holds its one
   connection for 2 s (`agent/src/probe.rs`). The relay takes each
   connection from the actor's address (`agent/src/relay.rs`). So each
   process of the actor that reaches `169.254.17.2:17777` gets a connection
   to the front with the client certificate of the boot. No test shows that
   OpenShell keeps a workload whose policy names that address from the
   relay.
7. **A removed IdP key verifies for up to five minutes.** The driver fetches
   the key set again after 300 s, or for an unknown `kid` after 10 s
   (`src/jwt.rs`). A token with an unknown `kid` causes a fetch before a
   check of its signature. So each sender to the endpoint can cause one
   fetch each 10 s. While the driver has no key set, or one older than
   300 s, and the IdP does not answer, each request holds the lock of the
   verifier for up to 10 s and then fails.
8. **The harness gateway is open.** It asks a user for no authentication:
   `allow_unauthenticated_users = true`
   (`harness/gateway/gateway.toml.tmpl`). The file has no `ttl_secs`, so the
   session token of a sandbox does not expire. The CLI calls of the test
   scripts use `--gateway-insecure` and do not verify the gateway. Only
   `conformance.sh`, and the upload and the download of `gateway-test.sh`,
   verify it (`client-config.sh`). `kubectl apply` copies the keys of the
   gateway, of the driver, of the CA of the agents and of the fronts into
   the `last-applied` annotation of their Secrets (`gateway-up.sh`). The
   namespace of the atespace has the label `ate.dev/api-access=true`.
9. **A workload reaches the harness gateway when its sandbox policy names
   it.** `supervisor-egress` and the NetworkPolicy `openshell-gateway` let a
   member dial the gateway on its port. At the pin OpenShell allows a
   private address for a host that a policy names exactly, and does not
   block port 17670. So a workload whose policy names the host and port of
   the gateway reaches it through a member, with no authentication (item 8).
   One probe by hand finished a TLS handshake that way and sent no request.
   No script tests it. Use only trusted sandbox policies in the harness.
10. **A member keeps the material of each sandbox, and nothing shows that it
    erases it.** The third cost of the design describes the trust domain.
    After a stop and after a delete the driver withdraws the route
    (`src/launches.rs`). No word from the member says that the tokens and
    the key of the proxy CA of that instance are gone. A member keeps the
    files of a session in a memory volume, which ends with the pod. In check
    N12 two sandboxes on one member were each denied what only the other may
    reach. No test breaks into a member.
11. **The API for the fronts trusts by CA and by one name.** The API answers
    each client whose certificate a CA of `relay.front_ca_file` signed and
    whose only name is `relay.front_client_name` (`src/frontapi.rs`). So
    each CA in that file must give the name to the fronts only. A holder of
    such a certificate learns which routes are live. It learns the member
    address of a route only with the SHA-256 of the client certificate of
    that boot. The front takes each client certificate of the CA of the
    agents, and the answer of the driver decides the route.
12. **The CA of the agents has no rotation.** The client certificate of a
    boot is valid until the end of the CA (`src/leaf.rs`). It reads the CA
    at its start only, and the front reads its trust at its start only. The
    CA of the harness lasts 365 days, and nothing renews it. After its end
    the front refuses each connection of a boot with such a certificate. The
    driver refuses a create and a start when the CA ends within 24 h. A
    change of the CA needs a restart of the fronts and of the gateway, and a
    `stop` and a `start` of each sandbox.
13. **The limits of the network are NetworkPolicies of the harness.** They
    hold only with a network plugin that enforces NetworkPolicy. The blocks
    that `supervisor-egress` excepts are IANA's special-purpose IPv4 ranges.
    A cluster whose pod, Service or node range is outside them needs that
    range there. Without it, a workload whose policy allows such an address
    reaches it through a member. Check N11 passed 71 path checks under the 7
    NetworkPolicies, with no proof for the cloud metadata address. No script
    of the repository tests that a NetworkPolicy blocks a path.

## Harness and portability

1. **kind only, with one node.** `kind-up.sh` installs Substrate on a kind
   cluster with one node (`ate-setup --kind`). The loss of that node takes
   the gateway, both members and both fronts. No run tried a cluster with
   more than one node, or a cluster that is not kind.
2. **Two sandboxes at a time.** The worker pool has two workers unless
   `POOL_REPLICAS` asks `kind-up.sh` for more, and one worker holds one
   sandbox of the default size (`harness/gateway/driver.toml.tmpl`). A
   sandbox gets 1Gi at most unless `LARGEST_MEMORY` and `WORKER_MEMORY` ask
   for more. `soak.sh` runs its cycles one after the other. The repository
   has no load test, and no check ran 16 sandboxes at one time.
3. **Build on the target architecture.** `gateway-up.sh` mirrors the images
   of OpenShell for one platform and builds the agent image for the
   architecture of the host. It puts a gateway binary that the host built
   into an Ubuntu 24.04 image (`harness/gateway/gateway.Dockerfile`). A host
   with another glibc can give a gateway that does not start. No image is
   published.
4. **Only the harness ties the three OpenShell builds.** The members run
   OpenShell's supervisor image, an actor gets `openshell-sandbox` from
   `images.sandbox`, and the gateway is a build of the crates that
   `Cargo.toml` pins. `gateway-up.sh` refuses an `OPENSHELL_VERSION` that is
   not the pin, and mirrors both images at that version. The driver compares
   no version when it runs. OpenShell's handshakes compare protocol versions
   and capabilities, and no release. So a deployment without the harness has
   no check that the three builds are one release.
5. **The OpenShell pin is expensive to move.** `src/plan.rs` builds
   `BoundaryConfig` and `SandboxRuntimeDescriptor` by hand and reads the
   gateway's `SandboxLaunchAuthentication`, all against the pin. The first
   item of the [open work](handoff.md#open-work-in-order) lists the files
   that a move touches.
6. **The model endpoint is in the sandbox policy and in a NetworkPolicy.**
   `MODEL_HOST` of the test scripts goes into the sandbox policy
   (`examples/helpdesk/data.yaml.tmpl`). `supervisor-egress` lets a member
   dial the pods `app: ollama` of the atespace on port 11434. A model
   endpoint with another label, namespace or port needs a change of that
   policy. `model-up.sh` installs Ollama with `qwen2.5:1.5b`, on an
   emptyDir.
7. **A rerun keeps parts of the cluster.** `kind-up.sh` refuses a cluster
   with another Substrate commit. Before that check it moves the Substrate
   clone and builds `kubectl-ate`. It takes an existing Deployment
   `ate-api-server` as a finished install, and a worker pool that exists
   keeps its worker image. For a clean state, delete the cluster and the
   registry, then run steps 1 to 3 of [the walkthrough](walkthrough.md) again.
8. **Small fixed points.** The ports of the harness are fixed. The
   `resolv.conf` of a sandbox has one `nameserver` line and no search
   domain, so a workload needs fully qualified names. `prep-host.sh` pipes
   remote installers into a root shell and sets host sysctls. `kind-up.sh`
   sets the Postgres pool of `ate-api-server` to 40 connections at most,
   because that pool follows the CPUs of the host.
9. **The roots of the egress and the CAs are the harness's.** The bundle of
   the egress (Security 1) is the ConfigMap `openshell-egress-roots`: the
   launch CA and a copy of the public roots of the egress image.
   `kind-up.sh` reads those roots from the `envoy` container, so it does not
   work with another data plane of the egress. The launch CA signs for the
   names of one atespace, so one `$WORK` serves one atespace. Each CA of the
   harness lasts 365 days, and nothing renews it. `gateway-up.sh` fails when
   a CA ends within two days, and its text names the way out.
10. **Two members and two fronts, on one node.** The Deployments
    `openshell-supervisor` and `openshell-front` have two replicas and a
    PodDisruptionBudget each. A member is Ready when its health port is
    open, which does not show that it attached to the gateway. So a rollout
    can replace both members with members that did not attach.
    `gateway-up.sh` reads the attach in the log of each member and fails
    without it. The limits of a front are of one process, so two fronts take
    twice the opens of one.
11. **The teardown leaves things on the host.** Docker's images, build cache
    and `kind` network stay. So do the caches of Go, Cargo and `ate-setup`
    under `$HOME`, `$HOME/.kube/config`, the `target` directories of the
    checkout, the rules of a `POST_KIND_HOOK` script, and the tools and
    settings of `prep-host.sh`. The mode 666 of the host's `/dev/kvm` also
    stays until a reboot: Substrate's kind setup sets it through the bind
    mount of the node.

## Operations

1. **No metrics, no health endpoint and no probe of the driver.** The driver
   runs in the gateway process, and the readiness probe of the gateway does
   not look at it. Nothing restarts a driver that hangs. The process ends
   when the server of the driver's listeners stops, and when the delivery of
   the supervisor token stops with no shutdown (`gateway/src/main.rs`). The
   front has a readiness port (`--ready-listen`) and no metrics. Logs are
   the only signal.
2. **The agent is small on purpose.** It starts one child in its life,
   starts nothing again, and has no metrics and no log level. When its child
   ends, it ends each other process of its container. It has no handler for
   SIGTERM, and nobody measured the time of a graceful stop of its
   container. Its limits are fixed: 3 s to connect, 10 s for each read or
   write, and 4 MiB for an answer (`agent/src/http.rs`).
3. **The supervisor token has one writer.** The gateway process patches the
   Secret `openshell-supervisor-token` (`gateway/src/token.rs`), and each
   member reads its token from that Secret. After a write that fails, the
   gateway tries again after 5 s. In the control of check N2 the write was
   denied for 20 minutes: the sandbox went to Error and did not come back by
   itself. No test shows how such a sandbox comes back.
4. **The loss of a member moves its sandboxes.** When a member ends, each
   instance in it ends with its sessions. In check N5 the owner was killed,
   left, dropped its packets, or lost only its stream to the gateway: the
   route had its next owner in 1.8 s, 3.1 s, 19.5 s and 16.0 s. In check N6
   the longest stall of a rollout was 9.0 s against a bound of 30 s. A
   member that the kernel kills for memory gives no Error: another member
   takes the sandbox (N8, amd64 only). A sandbox that loses its member for
   longer than the 30 s that the driver waits (`ABSENT_LIMIT` in
   `src/verdict.rs`) shows Error after 33 s (N10).
5. **A sandbox ends when the path to its member is cut for too long.** After
   a cut, `openshell-sandbox` connects again through a front that is ready.
   At the pin a member waits 30 s for the next connection of a route. When
   none comes, the gateway shows Error, and `stop`, then `start`, makes a
   new boot. A pod of Substrate's egress that ends closes each connection
   that it carries. In check N3 a rollout of the egress and a gap of 45 s
   ended no sandbox. A gap of 70 s or 100 s ended each one in Error. In
   check N4 the loss of a front ended none.
6. **The egress closes an idle connection after 300 s.** Substrate's egress
   closes a connection of a sandbox to a front that carried no byte for the
   idle time of its stream. That time is 300 s at the pin.
   `openshell-sandbox` then dials again. In a run with an idle sandbox each
   such dial passed, and the sandbox went on. In check N2 an `exec` after 77
   idle minutes took 94 ms on amd64.
7. **A create right after a delete can be refused at a full pool.** When
   each member has as many sandboxes as the pool lets it have, a create is
   refused with `sandbox capacity reached` and leaves no actor. The place is
   free when the pool removes the owner entry of the deleted sandbox. The
   pool looks each 2 s at the pin, at 64 such entries in one pass. In check
   N9 the place was free 0.6 s after a delete. For a sandbox in Error the
   owner entry of a withdrawn route stays for 2 minutes
   (`WITHDRAWN_OWNER_RETENTION`) and counts against its member.
8. **The last console line of a sandbox can be a fragment.** The worker pod
   logs each line of a container as one entry. When a delete ends the stream
   of a container, Substrate logs the bytes after the last newline as a
   whole line, with no mark. At the pin a container wrote lines of 6 KB
   without a pause. It lost the end of its last line in 5 of 5 deletes. A
   reader of `kubectl-ate logs actor` cannot tell the fragment from a line.

## Tests

1. **CI runs no cluster, and no test of the gateway crate.** CI runs `cargo
   test --workspace --lib`, the tests of the agent and of the front, fmt,
   clippy, shellcheck and `py_compile` (`.github/workflows/ci.yml`). For
   `gateway/` it runs fmt and clippy only: the harness alone builds and runs
   that crate. No workflow makes a cluster. A cluster in CI is item 3 of the
   [open work](handoff.md#open-work-in-order).
2. **The cluster scripts run by hand.** `gateway-test.sh`, `soak.sh`,
   `pool-test.sh`, `image-test.sh`, `exit-test.sh` and `conformance.sh` need
   a cluster, and `rerun-all.sh` makes one, so CI runs none of them. No
   script interrupts a step of the lifecycle, races a stop with a start, or
   makes an actor again under the same name. No script ends the child of an
   agent in a sandbox that runs, or removes a record of the driver. Of the
   checks of Security 4, 5 and 6, `gateway-test.sh` has two: a workload
   reads no environment of the agent and lists no bootstrap file.
3. **The fault checks N1 to N16 have no script in the repository.** The
   table of [handoff.md](handoff.md#fault-and-security-checks) says what
   each check did, and each result of a check in this file is from that
   table. Nobody can run a check again from this repository alone. Some
   checks ran smaller than intended: N3 had no hard cut of the egress and 4
   sandboxes, and N6 had 3 sandboxes. Some results are from before the last
   commit of driver code. [Not proven](handoff.md#not-proven) has the list.
4. **Untested in the repository.** The later fetches of the key set by the
   verifier (Security 7). The agent as process 1 of a real container: the
   drop of the root phase, which needs root. Also the collection of
   processes that lost their parent, and the end of the processes that a
   child leaves. That the egress refuses a certificate of the launch CA for
   a name outside the atespace (Security 1).

## What needs a change upstream

| The change | Where | The items that it closes |
|---|---|---|
| A suspend and resume contract that keeps the running workload and attaches its supervisor at the next generation. At the pin `SuspendBoundary` is unimplemented, and the verifier of a sandbox takes a takeover only for the generation that it started with (`sandbox_auth.rs`) | OpenShell | Lifecycle 1 and 2, and the first two rows of the table of What a gateway user loses |
| A member that does not delay later views of the pool while it waits for a withdrawn instance. A commit after the pin (`a176d8455`) removes most of that wait | OpenShell | Lifecycle 15 |
| Isolation between the sandboxes of one member, with a word from the member that it erased the material of a withdrawn instance | OpenShell | The third cost of the design, Security 10 |
| A delete or a retry for a sandbox with a pending driver operation | OpenShell | State and recovery 10 |
| A watch RPC for actors | Substrate | State and recovery 4 |
| Labels on actors | Substrate | State and recovery 3 |
| A uid of the actor as a precondition of `CreateActorEgressPolicy` | Substrate | State and recovery 8 |
| Garbage collection of templates | Substrate | State and recovery 9 |
| A wait in place of `Aborted` for a concurrent operation | Substrate | Lifecycle 3 and 6 |
| A wakeup probe that can say that an activation failed | Substrate | Lifecycle 5 and 8 |
| A GPU field in the `Control` API | Substrate | The row of the GPUs in the table of What a gateway user loses |
| A secret value for one actor, which a reader of the template does not get | Substrate | Security 3 |
| A bundle of roots for one `https` rule of an `EgressPolicy` | Substrate | Security 1 |
| Template fields for `no_new_privileges`, seccomp, AppArmor and sysctls | Substrate | Security 5 |
| An egress rule for TCP that is neither HTTP nor TLS. Without it the relay puts the connection of a sandbox into TLS of its own | Substrate | None. It removes one layer of the tunnel |
| A Postgres pool of `ate-api-server` that does not follow the CPUs of the host | Substrate | Harness and portability 8 |
| A mark on a console line that a delete cuts | Substrate | Operations 8 |

## What to fix first

These items need no change upstream. [Open
work](handoff.md#open-work-in-order) of handoff.md has the order of the
whole work. It puts four things first: the move of the pin (Lifecycle 15),
scripts for the fault checks (Tests 3), a cluster in CI (Tests 1) and the
checks that ran smaller than intended (Tests 3). After them, in order:

1. A stop that the driver finishes after its restart (Lifecycle 12). A
   record of each route that is owed a withdrawal (State and recovery 7).
2. A test of how a sandbox comes back after the supervisor token had no
   writer for a long time (Operations 3).
3. Fault tests that interrupt each lifecycle step, race a stop with a start,
   and make an actor again under the same name (Tests 2).
4. A test with a request of what a workload can do at the gateway through a
   member (Security 9).
5. The tests of the gateway crate in CI (Tests 1).
6. A check in the gateway that the images of the members and of
   `openshell-sandbox` are of the pin (Harness and portability 4).
