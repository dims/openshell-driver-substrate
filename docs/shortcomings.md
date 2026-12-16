# Shortcomings

What this implementation does not do, does only in the harness, or does
because OpenShell (`v0.1.12`) or Substrate leaves it no other way.
Each item names the file that decides it. The last two sections say what
needs a change upstream and what to fix first here.

## What a gateway user loses

1. **One workload identity for each sandbox of a driver.** Every launch
   names the uid and gid of the configuration file (`workload` in
   `src/config.rs`), 1000 for both when the file names none, which is
   OpenShell's default. The driver never reads the users of an image, so
   images of two users need two gateways. The `USER` of an image is not
   used: the template starts the container as root (`run_as_user` in
   `src/shape.rs`), and the agent drops to that identity
   (`agent/src/rootphase.rs`). The image needs no file of OpenShell, no
   Python and no user with a given id. It does need a `--policy` that names
   the workload's paths and binary, because the gateway's default policy
   allows no egress and knows no `/opt`
   (`examples/helpdesk/data.yaml.tmpl`). A policy whose `run_as_user` or
   `run_as_group` is another number is refused at validate (`request` in
   `src/shape.rs`), the sandbox's own policy and a global policy alike. The
   name `sandbox` passes: it is the one name the gateway accepts. A sandbox
   keeps the identity of its create in its template. After a change of
   `workload`, a start of an older sandbox fails with the report of its agent,
   because `openshell-sandbox` ends when the launch names another identity
   than its own (`sandbox identity does not match resolved workload` in the
   worker pod log). Delete such a sandbox and create it again.
2. **The `WORKDIR` of an image stays as the image has it.** The workload
   works in the directory that Substrate starts the container in,
   which is the `WORKDIR` of the image: the agent says it
   to the driver, and the registration of the supervisor instance has it as
   the working directory
   (`agent/src/rootphase.rs`, `src/plan.rs`). As in OpenShell's Docker
   driver, nothing changes the owner of that directory. The supervisor
   instance fails for one that the workload's identity cannot use, such as
   one that it cannot enter or write. The driver then reports the sandbox
   with OpenShell's reason and text for it, as OpenShell's Docker
   driver does (`WorkspaceValidationFailed`, `src/supervision.rs`,
   `src/conditions.rs`). OpenShell examines the directory when its two
   processes run, and the driver's `create_sandbox` has usually passed by
   then: the gateway shows Error and keeps the sandbox, and the driver
   suspends the actor (Lifecycle 5; `harness/scripts/image-test.sh` checks
   the reason). When the report comes before the start
   ends, the start fails with that text (Lifecycle 6). The
   driver takes the directory by OpenShell's rule
   (`resolve_oci_workspace_root`), which
   refuses a directory under `/proc`, `/sys`, `/dev` or a directory of
   OpenShell such as `/opt/openshell`, and one that holds such a directory
   (`/opt`, `/etc`, `/run`, `/var`): the start fails with the reason. A
   `WORKDIR` that is a link counts as
   the directory behind the link. The driver also refuses OpenShell's
   directory `/.openshell` with each directory in it, its own directories
   in the container (`/opt/openshell-substrate`, `/run/ate`,
   `/run/openshell-supervisor-ca`) and a directory around one. OpenShell's
   rule for `/dev` refuses the directory of the sandbox's files,
   `/dev/shm/openshell-substrate`. It keeps the
   directory of a sandbox's first start, and a later start in another one
   fails with the reason: the workload can put a link in the place of its
   working directory. Only an image with no `WORKDIR`, or with
   `/`, gets `/sandbox`, which the agent makes for the workload.
3. **Three OpenShell builds that nothing compares.** The members run
   OpenShell's supervisor image (`harness/gateway/supervisor.yaml.tmpl`),
   the container of an actor gets `openshell-sandbox` from `images.sandbox`
   (`src/shape.rs`), and the gateway is a build of the crates that
   `Cargo.toml` pins. Nothing checks that the three are one release.
   `gateway-up.sh` mirrors both images from one tag.
4. **No GPUs, no user namespaces.** `request` in `src/shape.rs` rejects
   both. Substrate's `Control` API has no GPU field to
   map a request to.
5. **Spec fields dropped without a word:** the template's `labels` and the
   spec's `sandbox_token` and `isolation_backend`. The template's
   `agent_socket_path` and `platform_config` are refused by name, as the
   docker driver does, and so are resource requests. The limits size the
   whole microVM. They are not the limits of one container.
6. **No sandbox update, and no `openshell sandbox suspend` or `resume`.**
   The driver advertises no capability beside the compute contract. Without
   `openshell.compute.update-sandbox-configuration` the gateway refuses an
   update of image, command or environment (its `UpdateSandbox` RPC; the CLI
   at the pin has no command for it). Without
   `openshell.compute.suspend-resume` it refuses a suspend: a resume would
   boot a new workload, as a start does (Lifecycle 1). A record that an
   earlier driver left Suspending or Suspended needs a `stop`, which the
   gateway admits in both phases.
7. **The connections of each workload leave from the members, under one
   NetworkPolicy.** A member of the supervisor pool dials each host that
   the policy of a sandbox allows. The `EgressPolicy` of an actor has two
   rules, for the driver and for the front (`egress_rules` in
   `src/shape.rs`), and no connection of a workload passes Substrate's
   egress. So Substrate gives no limit, no credential and no log for the
   connections of one sandbox. What a member can dial is one list for each
   sandbox of the pool: the NetworkPolicy `supervisor-egress`
   (`harness/gateway/supervisor.yaml.tmpl`). The list of the harness has
   the public IPv4 addresses by TCP, the DNS of the cluster, the gateway on
   its port (Security 14) and the model endpoint of the harness. Another
   host of the cluster, of a node or of a private network that a sandbox
   policy allows is not reached, and the workload sees a connection that
   fails: `--env OPENAI_BASE_URL` with another model host of the cluster
   fails that way. An operator adds such a host to the NetworkPolicy, and
   each sandbox of the pool whose policy allows the host then reaches it.
   The list has no IPv6 block, so a member dials no IPv6 address. The peer
   of a workload's connection sees the address of the member.
8. **One atespace for every workspace.** `ensure_workspace` creates one
   configured atespace and `delete_workspace` does nothing, because the trait
   carries workspace identity only on create. Gateway workspaces give no
   isolation on the Substrate side, and two gateways on one atespace see each
   other's actors in every list and watch.
9. **`authenticate_sandbox` is unimplemented** and
   `supports_sandbox_authentication` is false, so the gateway's compute-driver
   sandbox bootstrap authenticator stays off. `rootfs_tar_staging_dir` is
   empty, so the gateway's rootfs-tar path is off too.
10. **No ingress but the gateway's.** The workload is reached with `openshell
    sandbox exec` and `connect` over the supervisor's SSH relay, and
    `openshell forward start <port>` uses the same relay. Substrate's router
    cannot reach it: the sandbox's network broker refuses `accept(2)` from a
    non-loopback peer, and the gateway's loopback service endpoint, which
    would publish a port, is not wired up.
11. **`host.openshell.internal` is off by default, and needs a
    NetworkPolicy.** With `network.host_gateway_ip` the registration of
    each launch has the address, and a member dials it for the name when
    the policy of the sandbox allows the name (`src/plan.rs`). The driver
    refuses an address in network 0, a loopback address and a link-local
    address (`src/config.rs`). The address of the harness is the gateway of
    the Docker network `kind`, which `supervisor-egress` does not let a
    member dial. So the name reaches nothing until an operator adds a
    NetworkPolicy for the address. `conformance.sh` adds one for the time
    of its run (`harness/conformance/host-servers.yaml.tmpl`), for each TCP
    port, and each sandbox whose policy allows the name reaches the host in
    that time.

## Lifecycle

1. **Each start boots a new workload, and nothing keeps its memory.** The
   gateway mints a new generation for every `start`; `openshell-sandbox` keeps
   its first identity in memory, checks the generation in every token and
   answers `SuspendBoundary` with Unimplemented. So `openshell-sandbox` and
   the supervisor instance are new at each start. The template
   asks for rootfs snapshots (`src/shape.rs`): a stop keeps the changes that
   the container made to its root file system, and Substrate discards the
   guest. A start boots a microVM with those changes in place, the
   agent of the boot starts `openshell-sandbox`, and the driver registers a
   new instance with the pool (`agent/src/run.rs`, `src/launches.rs`). The files
   that the workload wrote in its working directory are there after the
   start.
   Its processes and its memory are not. The level is a ceiling in
   Substrate's API: Substrate keeps no more than it, and it can keep less. A
   Substrate-side suspend is a stop for the gateway too: the sandbox shows
   Stopped, and the next `start` boots it (`src/conditions.rs`).
2. **Each create and each start is a cold boot.** The template has no golden
   snapshot (`src/shape.rs`), and a rootfs snapshot holds no memory. A create
   and a start each boot a microVM, start `openshell-sandbox` and register
   a new supervisor instance.
3. **A start of an actor that runs costs a checkpoint and a boot, and can
   lose the worker.** The agent takes a launch at its boot only, so the
   driver suspends a `RUNNING` actor before it resumes it
   (`src/lifecycle.rs`). The driver keeps the boot for one start: a start
   with the gateway's generation of the `launched` launch of a record with
   no explicit stop, for an actor that runs with the activation of that
   launch, sends no suspend and no resume (`Launches::started`). The
   gateway sends such a start for a second `openshell sandbox start` of a
   sandbox that it shows as Starting, after the driver answered the first
   start: the boot of the first start goes on. The same holds while the
   gateway waits to start the sandbox again after the end of its main
   process (item 15), and the gateway's own restart then replaces the boot
   with one of the next generation. A gateway that starts again with a
   sandbox in Starting sends this driver a start with no launch
   authentication. The driver refuses it before its first call
   (`require_launch_authentication`), so the boot goes on. A launch that a
   restart of the driver left `launching` is the case of State and
   recovery 11. Each other start of an actor that runs pays, for example
   the start of a new generation that the gateway takes from Completed or
   from an Error of the main process (item 15), and a start of the same
   generation whose launch names no activation, as after a resume whose
   answer the driver lost. The second start was seen on a cluster. Known
   from the gateway's code only: the second start during the wait of item
   15, the start of a gateway that starts again, that a second start that
   finds Ready does nothing, and that one that finds Provisioning is
   refused. The
   suspend frees the worker. When another actor
   takes it in a full pool, the resume waits for room (item 7). When none
   comes, it fails with `ResourceExhausted`, and
   the driver reports the sandbox that ran as Stopped.
4. **A Substrate-side resume of a stopped sandbox gets no launch, and holds a
   worker for the probe time.** `kubectl-ate resume`, or a connection through
   `kubectl-ate proxy actor`, which the router answers by resuming the actor,
   boots the microVM. Only a start of the gateway brings a launch, so the
   agent gets 404 (`no start of the actor is under way`) each second
   (`src/endpoint.rs`). Substrate ends the resume when its wakeup probe gives
   up, 120 s later, and the actor is then `CRASHED`. The gateway shows
   Stopped the whole time. A `start` after the resume ended reverts the
   actor and boots it (`src/lifecycle.rs`). A `start` during the resume
   fails (item 11). An operator who wants the sandbox up has to
   `openshell sandbox start`.
5. **A sandbox whose supervisor instance or `openshell-sandbox` ended is
   reported, and nothing starts it again.** When `openshell-sandbox` ends,
   the agent tells the driver (`agent/src/run.rs`, `src/endpoint.rs`). When
   the supervisor instance of a boot failed, the watcher of the boot reads
   it from the pool. In both cases one write retires the launch and puts
   the cause in the record (`src/verdict.rs`). The driver then reports the
   sandbox as not ready with that text, or with OpenShell's text for a
   `WORKDIR` that the supervisor refused (`src/conditions.rs`), which the
   gateway shows as Error. The watch sends the first report of an agent
   that the driver keeps for a start or for a boot as the platform event
   `NoChild`, and a verdict of the watcher as `SupervisorFailed`. An
   instance that exited is the event
   `InstanceExited` only: the driver changes no record, the watcher of the
   boot ends, and the driver reports the sandbox by the state of its
   actor. The CLI
   at the pin shows such an event only in the progress display of an
   interactive `sandbox create`. Nothing starts a child or an instance
   again before the next start: `stop`, then `start`. After the write
   of a cause the driver withdraws the route and suspends the actor. It
   owes that
   suspend only for a boot that the record names by Substrate's activation
   uid. The actor of another boot holds its worker until that `stop`.
   OpenShell at the pin removes the owner record of a withdrawn route
   when the generation of its sandbox ended: the sandbox is gone, is
   Stopped or Deleting, or has another generation. A sandbox in Error has
   not ended its generation. For it a gateway removes the owner record
   when its pool has seen the route with no assignment for at least 2
   minutes (`WITHDRAWN_OWNER_RETENTION` in
   `crates/openshell-server/src/supervisor_pool.rs`). That time is in
   the memory of the gateway process: a restart of the gateway starts
   it again. The route counts against the instance limit of its member
   until that record goes. A
   report that comes before the end of a start fails that start (item 6).
   The cause is in the record and stays through a restart of the driver.
   An agent gets 200 for its report only when the record has the cause. A
   report that the agent repeats for that boot changes nothing and is no
   new event. While the driver cannot write the record, the agent gets
   503 and sends the report again each second. The end of the
   workload's main process is OpenShell's own report, and the driver
   suspends no actor for it (item 15).
6. **One start is one try.**
   When the child ends or does not start during a start (a path that the
   image lacks, a pool that does not take the sandbox), the driver has a
   report and hands out nothing more for that start
   (`src/tickets.rs`). The driver cannot end `ResumeActor`, so the agent
   does: its probe passes when the driver has the report, the
   resume returns, and the driver fails the start with the report
   (`agent/src/run.rs`, `src/driver.rs`). The driver then owes the revert
   of the boot that the resume of that start made, and of no other boot of
   the actor: after that revert the actor is `SUSPENDED` at its last
   external snapshot and holds no worker, and the next `start` boots it.
   When `ResumeActor` fails, the driver sends no revert, and the error
   of that call names the report when the driver has it at its check
   after the failed resume. After a
   `create` that fails so, the gateway deletes the sandbox
   (`harness/scripts/image-test.sh`). What it shows after a `start` that
   fails so is not tested. The record has the revert as a call that the
   driver owes before the driver sends it (`revert_owed` in
   `src/verdict.rs`). When the first try does not end that debt, the error
   says `the driver did not revert it, and tries again`, and a task tries
   again with no time limit (item 13). Until a try ends the debt, the
   actor can run with no child and hold its worker. An explicit stop and
   the launch of a later start end the debt. When the driver owes no
   revert, the error says `the driver reverts no boot` and why: the answer
   of the resume names no boot, the record has an explicit stop or no
   cause of that start, or the write failed. While the record has the
   cause of that start, the driver reports the sandbox as not ready with
   the report. The
   way out is then `stop`, then `start`. Two failures still take the
   whole probe timeout, 120 s after the activation began
   (`PROBE_TIMEOUT_SECS` in `src/shape.rs`), and leave the actor `CRASHED`.
   A report that the driver does not take (State 7). And a
   root phase whose drop fails: the agent ends as root, with its reason in
   the worker pod log only. Another step of the root phase that fails is a
   report, which the agent sends after the drop (`agent/src/rootphase.rs`).
7. **A start waits for room, a create does not, and nothing queues.**
   `ResumeActor` returns `ResourceExhausted` (`no worker has room for the
   actor`) while each worker has an actor. A `start` calls it again each
   2 s for 120 s, then fails with that text, the time and the count
   (`resume` in `src/driver.rs`). Starts that wait get a worker in no
   order. The watch sends the platform event `WaitingForRoom` one time for
   such a start. The gateway shows the sandbox as Starting in that time
   (`harness/scripts/pool-test.sh`). A `create` that finds no room fails at
   once, and the gateway compensates with `delete_sandbox`. After
   `ResourceExhausted` a sandbox whose actor has a snapshot stays Stopped.
   Known from the code only: one
   whose actor has none (it crashed before the first `stop`, and a `stop`
   reverted it) shows Starting, and the gateway then takes a `start` and
   refuses a `stop`. `Aborted` comes back for a concurrent operation or a
   guard that does not match. A `stop` reads the actor and tries one more
   time after `Aborted`. A resume that lost each claim of a worker to
   another actor (`Aborted`, `concurrent update conflict`) goes again, four
   calls at most, and the failure then says the count. The driver retries
   nothing else. Item 11 has the other case of `Aborted`. The calls of one
   sandbox run one at a time: a create, a start, a stop and a delete of one
   name wait for their turn (`src/order.rs`). A turn orders the calls of
   this driver process only. A `DeleteActor` that Substrate still runs
   after its caller ended holds the lease of the actor, so a delete that
   is sent again can get `Aborted` (`another operation is in progress for
   this actor`) until that call ends. Send the delete again.
8. **`stop` blocks on the upload.** `SuspendActor` runs with
   synchronous durability (`src/driver.rs`, `send`), so the RPC lasts as
   long as the snapshot takes to reach the object store, up to the 6 minutes
   of the driver's deadline for that call. The snapshot is one archive of the
   root file system changes of the container, so the time grows with what
   the sandbox wrote. The start of an actor that runs (item 3) pays the same.
9. **The probe says only that `openshell-sandbox` started.** An
   activation completes when the agent has started `openshell-sandbox`.
   The qualification gates, the connection to the supervisor instance
   through the relay and the front, and the start of the workload come
   after it; a failure there is a report (item 5). Nothing checks the
   workload itself.
10. **A failed start can leave the actor `RESUMING`.** When `ResumeActor`
    fails with `Unavailable` from the node, or at the driver's deadline of
    6 minutes, Substrate keeps the actor `RESUMING` on its worker. The driver
    reports such an actor as starting (`src/conditions.rs`), and Substrate
    refuses the suspend of a `stop` (`FailedPrecondition`). So the actor
    holds its worker until a `start` goes on with the resume or a `delete`
    removes the actor. Which phase the gateway shows for it is not tested.
11. **A gateway start during a Substrate-side resume fails, and the sandbox
    then needs a stop.** While a resume that the driver did not start is in
    flight, Substrate holds the lease of the actor, and the `ResumeActor` of
    a `start` gets `ABORTED` (`another operation is in progress for this
    actor`, `acquireLease` in `cmd/ateapi/internal/controlapi/workflow.go`).
    The driver does not repeat a start. The gateway then shows Starting
    until the resume ends, and Error after that, because the actor is
    `CRASHED` (item 4). It refuses a `start` of a sandbox in Error, so the
    way out is `stop`, then `start`. Known from the code only: the driver
    holds the launch of the failed start for the time of that call. The
    agent of the other boot that asks in that time takes it, and the actor
    then runs with the launch of a start that failed.
12. **The driver relies on each resume being a boot.** Known from the code
    only. The agent asks for a launch at its boot only, and the microVM
    worker at the pin discards the guest at a rootfs checkpoint
    (`cmd/ateworker-microvm/checkpoint.go`). Substrate's API says that a
    process resumed in place on its worker keeps its memory, whatever the
    level (`preferred_fidelity` in `ateapi.proto`). If a resume kept the
    processes of an actor, its agent would ask for nothing, and the start
    would fail with `actor <name> runs, and its agent did not take the
    launch of this start` (`src/driver.rs`).
13. **The verdict for a lost supervisor takes time, and has no time
    limit.** The watcher of a boot reads the pool once a second
    (`src/verdict.rs`). An instance that failed needs two equal readings.
    An instance that the watcher reads as absent needs 30 s of such
    readings without a break. Each needs one more reading, with the turn
    of the actor, that says the same. A reading that says neither starts
    both counts again, and a route with no owner in the pool gives such a
    reading. So the watcher has no last
    time: while the pool gives such readings, the driver reports the
    sandbox as Ready, and an `exec` can fail. A start that keeps the boot
    (item 3) does not read the pool. Before the verdict it keeps a boot
    whose instance failed, and the gateway shows Error when the watcher
    writes the cause. It also keeps a boot whose instance exited, which
    has no watcher (item 5). After a verdict the user
    must `stop` and `start` the sandbox (item 5). A call that the driver
    owes has no time limit either: the suspend after a verdict or after
    the report of an agent for a boot that runs (item 5), and the revert
    after a start that failed with a report (item 6). While the call
    fails, the actor holds its worker, and the driver tries
    again after a wait that doubles from 1 s to 60 s. A stop that is not
    confirmed, and whose target is not the failed boot, holds an owed
    suspend back (item 14). The write of an explicit stop ends an owed
    revert.
14. **A stop that fails can leave the sandbox in Stopping.** The record has
    the stop as pending and the launch as `stopping` before the first call
    (`src/driver/stop.rs`). When the calls fail and no read shows what
    became of the actor, both stay, and the driver reports
    `Suspended=False` with no time limit (`src/conditions.rs`). Only the
    next `stop` or `start` of the sandbox goes on. A restart of the driver
    does not: it keeps a pending stop as it is (`recover` in
    `src/launches.rs`). A `stop` of a sandbox in Error can also fail one
    time with `Aborted`, when the launch of the sandbox changes during the
    call. The second `stop` passes.
15. **A sandbox whose main process ended keeps its worker.** The end of
    the main process of a workload is OpenShell's own report: the
    supervisor tells the gateway. A gateway that does not start it again
    shows Completed after exit code 0 (`MainProcessCompleted`) and Error
    after another exit code (`MainProcessFailed`). That is the rule of the
    restart policy `never`, and of `on-failure` after exit code 0. With
    `always`, and with `on-failure` after another exit code, the gateway
    starts the sandbox again: a new boot of the same sandbox, with a new
    route. Until it does, it shows Starting with the generation of the
    boot that runs, and the driver keeps that boot for a start that the
    gateway sends in that time (item 3). The driver suspends no actor for
    the end of a main process.
    The actor runs and holds its worker until a `stop` or a `delete` of
    the sandbox. The CLI refuses an `exec` of a sandbox that is not
    Ready: `sandbox '<name>' is not ready (phase: Completed); wait for it
    to reach Ready state`. `harness/scripts/exit-test.sh` tests these,
    with the exit codes 0 and 3. The gateway takes a
    `start` directly from Completed and from an Error of the main process,
    with no `stop` before it, and that start suspends the actor and boots
    it again (item 3). No script tests that start.
16. **A late request of an earlier boot can fail the next start.** A
    question of an agent names its actor and not its boot, and so does a
    failure report with no generation (`src/tickets.rs`). When the driver
    handles one of an earlier boot after the next start armed its ticket
    and before the first question of the new boot, it counts for that
    start, and the start fails. A start of an actor that runs stops that
    boot first (item 3), so this needs a request that was on its way then,
    for example one that waited for a key of the IdP (Security 6). When the
    late question got the manifest, the start fails only when the wakeup
    probe gives up, 120 s after the activation began. A late failure report
    fails it at once.
17. **A start right after a stop, and a create right after a delete, can
    take about 20 s more.** On a normal stop or delete of a running actor,
    the driver withdraws the route after Substrate confirms the operation
    (`src/launches.rs`, `src/driver.rs`). The old runtime can already be
    unreachable then. At the pin the member admits the assignments of the
    current snapshot of the pool first. It can then wait up to 20 s for a
    withdrawn instance to reach a terminal phase
    (`INSTANCE_REMOVAL_GRACE`), which delays the assignments of later
    snapshots (`shared_host.rs`). If the new
    `openshell-sandbox` dials before the member knows its route, it
    retries with a delay that doubles from 100 ms up to 2 s. In one series
    of 50 cycles of create, stop, start and delete with one sandbox and
    two members, 33 starts and 30 creates took about 16 to 22 s, and each
    other one took about 2 s. Two traces of 12 cycles each, with two
    members, joined each sample to the log lines of its member. Each of the
    28 transitions that took 10 s or more was admitted 20.0 s after its
    member began to remove a withdrawn instance. Each of the 16 other ones
    was admitted more than 20 s after the last such removal began. In a
    trace of 6 cycles with one member, each of the 10 transitions took about
    22 s. A later OpenShell commit (`a176d8455`, after the pin) begins the
    stop of an instance without the wait for a reconnect to a workload that
    is gone. With OpenShell at `d8707611f`, a trace of 12 cycles with two
    members had one transition of 22 that took 10 s or more, and a trace of
    6 cycles with one member had none. The same two traces on arm64 had
    three of 22 and three of 10, each about 21 s. A stop can fail while the same boot
    is still running, so an earlier withdrawal could remove the supervisor
    instance that the boot still needs.

## State and recovery

1. **The records are one replica's.** The record of each sandbox (its
   name, the launch of its boot, its cause and its stop) is
   a file under `state_dir/sandboxes`, read when the driver starts
   (`src/registry.rs`); a second replica would not see what the first
   one writes after that.
2. **One replica.** The launch of a start, the report that fails it, the
   watchers and the pool of the gateway are
   in the memory of one process (`src/tickets.rs`), the gateway's database is
   SQLite on a `ReadWriteOnce` volume, the Deployment uses `Recreate`, and the
   Service of the agents' endpoint selects every gateway pod
   (`harness/gateway/deployment.yaml.tmpl`). A second replica would answer 404
   for a start that it does not hold. Every rollout is downtime for the API,
   and a start in flight fails with it. A sandbox that runs keeps its boot
   and its route, and is Ready again after the members attach to the new
   gateway (`harness/scripts/gateway-test.sh`). The
   gateway's state dir (`XDG_STATE_HOME`) is an emptyDir: its database
   (`--db-url` in `deployment.yaml.tmpl`) and its credential-store key
   (`gateway.toml.tmpl`) are pointed at the data volume, and anything else
   it may keep there is lost on a restart.
3. **Little reconciliation.** The driver brings its records in line with
   Substrate and the pool at its start: it lists the atespace, withdraws
   the routes of `retired` launches again, gives the pool the withdrawal of
   the route of each vanished actor and then removes its record, goes on
   with each call that it owes for a failed boot, retires a `launching`
   launch, goes on with the resume of that boot (item 11) and
   starts the watchers again (`src/startup.rs`, `recover` in
   `src/driver.rs`). It tries to remove the records of vanished actors at
   its start only. After a removal that fails, the next start tries again
   for a record that is still there, and that try can fail too. Until
   then the launch of such a record is `retired` in the memory of the
   process (`Registry::fence`), so the driver calls its route gone.
   A driver whose `ate-api-server` does not answer the
   list of the atespace does not start, and the gateway does not start
   with it. After the start, one thing
   more: a poll of the watch ends the launch of a boot that Substrate ended
   with no call of the driver, and withdraws its route (`reconcile` in
   `src/launches.rs`). That runs only while the gateway reads a watch
   stream. With no stream, and with a stream that the gateway does not
   read, such a launch stays `launched` and its instance stays in the pool
   until the next call for the sandbox. Between two calls of the gateway
   the driver changes an actor only with a call that it owes: the suspend
   of a boot whose supervisor instance failed or whose agent reported
   (Lifecycle 5), and the revert of the boot of a start that failed with a
   report (Lifecycle 6). A lost gateway
   database leaves actors in Substrate that no one owns. A lost state
   directory leaves running sandboxes that the driver reports under their
   ids, which the gateway adopts as their names (it takes the name from every
   snapshot, and a start waiting at that moment aborts). The endpoint answers
   the agent of such a sandbox with 404 until its next `start` writes the
   name (`src/endpoint.rs`). The driver calls the route of such a sandbox
   gone, so the front closes its connections (`src/frontapi.rs`), and it
   refuses a `stop` of it: the way out is a `start` or a `delete`. Ownership is
   by name: any actor of a template named `oshs-*` is reported as a sandbox
   (`driver_actors`), and the driver's token holds `editor` on the whole
   atespace, in the same process that serves the endpoint of the agents.
   The driver mode with a supervisor in each actor names its templates
   `oshl-*`. This driver reports no actor of such a template, and its start
   fails in an atespace that has one (`live_actors` in `src/startup.rs`).
   That check is at the start only: an actor of an `oshl-` template that
   comes into the atespace while the driver runs is not refused before the
   next start.
4. **The watch is a poll.** `watch_sandboxes` lists every page of the
   atespace every 2 s and diffs; cost grows with the atespace, a change
   reaches the gateway up to 2 s plus one list later, and a `ListActors` that
   keeps failing is a warning in the log: the gateway then gets the
   platform events of the driver and no change of a sandbox. Of the
   changes of an actor between two polls, the gateway gets the last state
   only (`src/watch.rs`).
5. **A boot needs the driver, the egress, the IdP, the pool, the front and
   their certificates.**
   The agent's question goes over TLS through atenet-egress, with a token
   that the driver checks against the IdP's keys. The agent verifies the
   egress with the CA that Substrate writes into the actor (the trust bundle
   `egress-mitm.ate.dev` in `src/shape.rs`). The egress makes a certificate
   for the driver's name, and it verifies the driver's certificate against
   its bundle of roots (Security 1). While one of the three is down, or one
   of these certificates is missing, expired or not trusted, no agent gets
   its manifest: a create and a start fail, at the probe timeout at the latest.
   A launch also needs a member that takes the instance: with no member, or
   with no room in one, a create and a start fail with the text of the pool
   (`src/launches.rs`). And `openshell-sandbox` reaches its supervisor only
   through the front, which asks the driver for each connection: while the
   front is down, cannot reach the driver, or has a certificate that does
   not verify, a sandbox does not reach Ready.
6. **State directory housekeeping.** One corrupt file under `state_dir` stops
   the driver from starting, and `.json.tmp` leftovers are never removed
   (`src/registry.rs`). The driver does not read the state
   directory of a driver from before `state_dir/sandboxes`: such a sandbox
   shows under its id until its next `start` writes the name. The old
   `.stopped` files stay.
7. **A sandbox keeps the agent of its create.** A sandbox keeps its template,
   and with it the agent image and the arguments of its agent. After a
   driver change that changes the wire version (`VERSION` in
   `wire/src/lib.rs`), the agent of an older sandbox and the driver do not
   read each other. The driver answers 400, and the start fails with the
   report `the agent's request: the message has version <n> and this side has
   version <m>`. An agent whose box names no actor gets 403 and makes no
   report, so its start fails at the probe timeout, and the driver's log has
   `request in no box of an agent`. A sandbox whose agent asks over plain
   HTTP also keeps its plain HTTP rule for the endpoint. With that rule the
   egress sends the token to the driver in the clear, so the driver refuses
   the start of such a sandbox before the resume (`plain_launch_rule` in
   `src/shape.rs`). Delete such a sandbox and create it again.
8. **A record has the route of one boot, and the pool keeps a withdrawal
   in memory only, so a withdrawal can be lost.**
   The driver withdraws the route of a boot after the write that ends its
   launch. At its start it sends the withdrawal of each `retired` launch
   again (`withdraw_retired` in `src/launches.rs`), and the withdrawal of
   the route of each actor that is gone before it removes a record
   (`reap_orphans` in `src/driver.rs`). The pool keeps a withdrawal in its
   memory only. When the driver ends after it removed a record, and before
   the gateway removed the record of the instance, no record names the
   route, and the driver never withdraws it again. That can happen in three
   places: in the pass of the start for actors that are gone, in a delete,
   and at a later boot. The launch of a later boot takes the place of the
   one before it in the record, and the driver withdraws the old route
   after that write (`launch` in `src/launches.rs`). The instance of the old
   boot then stays in its member until the pool ends it. When the write that
   ends a launch fails, the driver still withdraws the route in that process
   (`retire_route` in `src/launches.rs`), and the record keeps its state. A
   later process does not send that withdrawal again at its start. It
   withdraws the route when the actor is gone (`reap_orphans`), at a later
   boot (`launch`), or when a list of the actors shows that the boot is over
   and the write of that end works (`reconcile`).
9. **An actor that no sandbox names can stay, and the driver
   assumes that it is the only writer of its names.**
   The record names the uid of the actor that a `CreateActor` of the
   sandbox made (`Registry::bind`), and a create sends `CreateActor` only
   for a record that names no actor. The gateway can send a create
   with the same id when it recovers from a provisioning timeout, after
   its start of the sandbox got `NotFound`. For a
   record that names an actor, that create reads the name first. When the
   actor is gone, it ends the launch of the record and makes the record
   one of no actor (`Registry::unbind`).
   When the record names a uid, `delete_sandbox` names that uid.
   Substrate then answers `Aborted` for
   a later actor of the name and removes none (`src/driver.rs`,
   `src/driver/sequences/delete.rs`). `Aborted` is also the answer while a
   `DeleteActor` before it still runs (Lifecycle 7), so that answer alone
   does not prove a later actor. When the record names no uid, a
   delete reads the name and names the uid of that read. Each retry of
   that delete reads the name again, so a retry can remove the actor that
   the name has then, also a later one of an `oshs-` template. With one
   writer that actor is of a `CreateActor` of the sandbox. With a second
   writer of the names of the driver's sandboxes, which the driver does
   not support, it can be an actor of that writer. Substrate's
   `CreateActorEgressPolicy` takes no uid of
   the actor as a precondition either: an actor that takes the place of
   the one of a create, between the read of that create and its policy
   write, gets the policy. With one writer, a `CreateActor` that gives
   the driver no answer, and that Substrate runs late, can leave such
   an actor. In one case
   Substrate makes the actor after the read of a delete of the sandbox.
   The delete found no actor and removed the record. The actor is
   `SUSPENDED`, has an `oshs-` template and has no sandbox. The watch
   reports it under its name, as a new sandbox and again when its actor
   changes, and a delete of that name through
   the driver removes it. What the gateway does with such a sandbox is not
   tested. Two calls of the driver whose answers do not come leave a
   record that names no actor. The `DeleteActor` of a `delete_sandbox`
   removes the actor of the record, and its answer does not come. Then a
   `create_sandbox` with the same id finds that actor gone and makes the
   record one of no actor. Its `CreateActor` makes the new actor, and the
   answer of that call does not come either. The next create gets
   `AlreadyExists` from `CreateActor` and fails with `FailedPrecondition`
   (`the actor <name> exists, and no create of the sandbox got it from
   Substrate: delete the sandbox and create it again`). The delete of the
   sandbox reads the name, removes the new actor by the uid of that read,
   and removes the record. A record can also name one actor while the
   name has a later one. A second writer gives that. One writer gives
   it in a second case of a late `CreateActor`: the call gets no
   answer, the next create makes an actor and the record names it, a
   `DeleteActor` removes that actor and its answer does not come, and
   only then Substrate makes the actor of the first call.
   A stop and a start then fail with `FailedPrecondition`: each compares the
   uid that the record keeps with the uid of its first read (`the sandbox
   of <name> is of the actor with the uid <kept>, and the name has the
   actor with the uid <uid>`), retires the launch of the record and sends
   no call to the later actor. When the registry cannot write, the launch
   is `retired` in the memory of the process, and the file can still
   show the old launch until the next write. A create reads the name,
   sends no `CreateActor`, ends the launch of the record in the same way
   and fails, with `AlreadyExists` for a
   later actor of another template, and with `FailedPrecondition` for one
   of the same template. An operator deletes the
   later actor in Substrate by its name, and the delete of the sandbox
   then removes the record. No test has this case against a real
   Substrate.
10. **The first open of the records converts them, one way.** The driver
    converts a record of an older form when it opens the records, before it
    checks its key, its TLS files and its listeners (`src/startup.rs`,
    `src/registry.rs`). A start of the driver that fails after that leaves
    the converted records. An older driver reads no cause from a converted
    record, so it does not report that failure. Going back to an older
    driver across such a change is not supported.
11. **A gateway crash during a create leaves the sandbox record blocked.**
    OpenShell keeps the record of a sandbox whose create was in flight
    when the gateway ended with a pending driver operation. The gateway
    then takes no delete and no retry for it, and OpenShell's docs say so.
    The driver cannot change that. What the driver does is for the actor
    and its worker. When it starts and finds the launch of that boot
    `launching`, it goes on with the resume until a read shows the actor
    not `RESUMING` (`Launches::end_resume`,
    [architecture.md](architecture.md#what-a-restart-of-the-driver-does)).
    The agent of that boot gets no manifest, so the resume fails. Substrate
    frees the worker in the write that makes the actor `CRASHED`. The
    actor stays under the name of the blocked sandbox. The driver does not
    go on with a resume when the process ended before it wrote the
    `launching` launch, or after it wrote `launched` and before the agent
    had its manifest: such an actor can stay `RESUMING` with its worker
    (Lifecycle 10). A read that shows the actor `RUNNING` ends the work of
    the driver, and proves no release of the worker. No script tests this
    work of the driver against a real Substrate.

## Security

1. **The egress verifies the driver against one bundle of roots for the
   whole install.** An agent asks the driver over TLS. Substrate's egress
   ends that TLS with a certificate of its own CA, which the agent verifies
   (`/run/ate/egress-ca.pem`, `agent/src/http.rs`). It puts the actor JWT on
   the request and sends it to the driver over TLS (the `https` rule of
   `egress_rules` in `src/shape.rs`). The driver serves TLS only, with a
   certificate for `network.launch_host` (`tls` in `src/endpoint.rs`). So
   the token does not cross the cluster network in the clear. A sandbox
   with a plain rule for the endpoint does not start: the driver refuses it
   (State 7). The egress reads the token. It does not read the requests and
   the replies: a request is in a box from the key of the container,
   and a reply is in a box for a key of its question (`wire/src/lib.rs`).
   The egress verifies the driver's certificate against the bundle of a
   ConfigMap that the install names
   (`ate-setup --egress-upstream-ca-bundle-configmap`). The bundle takes the
   place of the public roots of the egress, for each actor and each `https`
   origin of the install. When actors of the install reach public origins
   through `https` rules, the bundle must hold the public roots too
   (Harness 8). A holder of the key of a CA in the bundle can make a
   certificate that the egress accepts for any `https` origin of the
   install. The CA of the harness has a name constraint for the names under
   `<atespace>.svc.cluster.local`, and no test shows that the egress
   enforces it. Its key is a file on the harness host
   (`$WORK/egress-roots`, `kind-up.sh`).
   The driver asks a client for no certificate: each pod that reaches its
   Service can send it a request, and the token decides. The token is with
   the egress, and with one that the egress takes for the driver: a holder
   of the key of the driver's certificate, or of a CA in the bundle, that
   also gets the traffic of the Service. Such a one can use the token for
   its 600 s. Without the key of the container (item 2) it can make no
   request: the driver refuses a body that is in no box of an agent or names
   no actor, and changes nothing. It can send a request of that actor again.
   A question that it sends again gets a reply that only the key of that
   question opens. During a start the driver counts the launch as taken
   (`Start::end`). A report that it sends again changes nothing when
   the record has the cause of that boot, and when the record has no
   `launched` launch of its generation (`src/verdict.rs`). In
   a start that is under way, the driver hands out
   no manifest after the report, unless the report names the generation of
   another start (`src/tickets.rs`). It can also put the token of another
   actor on a request. The driver refuses it, because the box names the uid
   of its actor, and the driver reads that uid before the rest of the box.
   It can make no reply.
   The driver reads its certificate at its start only. A new one needs a
   restart of the driver, and nothing warns before one expires (State 5).
   The driver checks the names and the key of the certificate, not its
   dates. The endpoint has no limit on connections: a handshake that does
   not end is closed after 10 s, and a peer that sends nothing after its
   handshake keeps its connection.
2. **A template holds the key of its agent.** The driver makes the key of
   the container from its own key (`src/keys.rs`) and puts it in the
   environment of the container. A template is shared, and Substrate gives an
   actor no value of its own, so the key is the same in each sandbox of
   the driver. The key alone opens no reply and makes none: each reply is in a
   box for a key of its question, which only the one that asks has. A holder
   of the key that also has the token of an actor can do what the agent of
   that actor does. During a start it can ask for the manifest
   and open the reply. The driver then counts the launch as taken, and
   its check at the end of a start (`Start::end`) passes for a boot
   whose agent did not take it. The first question of a boot names the TLS
   key of the relay, and the driver signs the client certificate for that
   key. So a holder that asks first gets the certificate of the boot, and
   the driver refuses the agent's own question (`the first question of this
   boot named another working directory or key`, `src/tickets.rs`). Before
   the manifest of the boot that refusal is the report of the start, and
   the start fails. After the manifest it is no report: the agent gets
   `404`, and nothing changes. It can
   send a false report. One that names the generation of the boot that
   runs ends that boot: the driver shows the sandbox as Error, withdraws
   the route and suspends the actor by the rule of Lifecycle 5. One that
   is of a start under way
   fails the start, and after a `ResumeActor` that returned Ok the driver
   owes the revert of the boot of that start. With
   a question key of mixed order it learns a few bits of the
   driver's key and no more: the driver refuses only a key of low order
   (`wire/src/lib.rs`). In the place of the egress, or of one that the
   egress takes for the driver (item 1), it can read the requests of the
   agents, and it can put a
   question of its own in the place of an agent's: the agent then gets no
   answer that it takes, and asks again. It makes no reply, and no
   agent takes the manifest of another actor. It has
   the token in that place. Known from the code only: the egress puts the
   token on each request of the actor that the `https` rule allows, and on
   no request without TLS, because the actor has no plain HTTP rule for the
   host. The connections of a workload do not pass that egress (What a
   gateway user loses, item 7). The
   holders of the key are each one with the `viewer` role on the atespace
   (`GetActorTemplate`), Substrate's store and the worker nodes. A snapshot
   does not hold it (item 3). In the actor the key is in the environment of
   process 1
   of the container. The agent does not give it to its child, and no other
   process of its user reads the environment or the memory of the agent
   (item 4). A caller with
   the token and no key gets 403, and the driver writes `request in no box of
   an agent`.
3. **The files of `openshell-sandbox` are in a tmpfs, outside OpenShell's
   own directory.** The agent writes the bootstrap
   file and the TLS pair of the boundary into `/dev/shm/openshell-substrate`.
   Its root phase makes that directory at each boot, for the uid of the
   workload only. The start fails when `/dev/shm` is a link, is not in a
   tmpfs or is in the file system of `/`, and when the directory is there
   before the phase. A snapshot is the changes to the root file system of
   the container, so it holds no file of a tmpfs that is not that file
   system: the TLS pair of the boundary is in no snapshot of a stop. That is so for the fidelity that the template asks for, `ROOTFS`
   (`src/shape.rs`): a snapshot with memory keeps a tmpfs.
   `openshell-sandbox` reads the three files and removes them before it
   starts a workload. When its child ends, the agent removes each name that
   it reserved for a file, also with a file that it did not write. A boot
   that stops before that has the files in the tmpfs only.
   OpenShell keeps each workload out of `/.openshell`, whatever its policy
   grants: the Landlock rules that it applies to each workload leave that
   directory out, and the runtime does not start on a kernel with no
   Landlock ABI 3. `/dev/shm` is outside that directory. The workload has
   the uid of `/dev/shm/openshell-substrate`, and it reads the directory
   when the rules that OpenShell applies for the policy allow it: with a
   grant of `/dev/shm`, `/dev` or `/`, and under `best_effort` with rules
   that OpenShell could not apply. After a start that went well the
   directory has no file.
   This is so for a sandbox that this driver made. A sandbox of an older
   driver keeps the agent and the arguments of its create, and the driver
   refuses that agent for its wire version (State and recovery, item 7):
   it does not start, and must be made again.
   The key of the agent is in the environment of its process, and the TLS
   key of the relay is in its memory: a rootfs snapshot holds neither.
   A template
   holds the key of the agent (item 2) and no credential of a sandbox.
4. **The agent and the workload are one uid.** After
   its root phase the agent has the uid of the workload and no capability.
   What keeps the workload from the agent, from `openshell-sandbox` and
   from the directory `/dev/shm/openshell-substrate` (item 3) is OpenShell's
   confinement of the workload: the Landlock ruleset built from the
   `--policy` the user
   passes, seccomp, and the brokered network. Under the helpdesk policy the
   workload reads no environment, memory or descriptor of either process, and
   not `/run/ate/actor-uid`. That policy grants `/dev/null` and nothing
   else in `/dev`, and OpenShell adds `/dev/urandom` to its rules. The
   kernel refuses the
   read of the agent's environment and memory for one more reason: after its
   root phase the agent sets itself not dumpable (`PR_SET_DUMPABLE`), in the
   container. A policy that grants `/` hands over that directory and
   `/run/ate/actor-uid`. OpenShell keeps the workload out of `/.openshell`
   then too.
   OpenShell refuses a signal of the workload to `openshell-sandbox` and
   delivers one to the agent, where the kernel drops it: the agent is process
   1 of its container and has no signal handler of its own. The Rust runtime
   has a handler for SIGSEGV and SIGBUS. For a signal that is no stack
   overflow it sets the default action again and returns, and the kernel
   drops the next one. A handler of the agent would let the
   workload drive the agent. The tokens of the supervisor are in its
   member, outside the actor. The agent is not confined. Its memory has the
   TLS key of the relay, which opens the route of the boot at the front.
5. **The probe port and the relay take each peer that reaches them.** The
   `/healthz` listener (17902) answers anything atenet-router admits, and a
   process in the actor that can connect to it. The workload cannot under
   the helpdesk policy (`EACCES`). A request gets 200 while the child of
   the agent runs and 503 at any other time, and the agent sends nothing to
   the driver for it. The listener
   serves one connection at a time. A 503 holds it for 100 ms
   (`agent/src/run.rs`), and a client that sends nothing for 2 s, or longer
   when it sends a byte before the end of each 2 s (`agent/src/probe.rs`).
   The relay takes a connection from the actor's own address and asks for
   nothing more (`agent/src/relay.rs`). Each process of the actor that can
   connect to `169.254.17.2:17777` gets a connection to the front with the
   client certificate of the boot, and each such connection is a thread of
   the agent. OpenShell brokers the connections of the workload. No test
   shows that a workload whose policy names that address is kept from the
   relay.
6. **A removed IdP key verifies for up to five minutes.** The JWKS cache is
   fetched again after that age or on an unknown `kid`, and a cold cache during
   an IdP outage holds the verifier's lock for the 10 s HTTP timeout per
   request (`src/jwt.rs`). A token with an unknown `kid` causes a fetch
   before any signature is checked, each 10 s at most, so any sender to the
   endpoint can cause one.
7. **One driver key, no rotation.** `network.launch_key_file` holds the
   secret half. Each template names the public half as an argument of the
   agent and holds the key of the agent, which is made from it. After a
   change of the key a new sandbox gets a new template, and the driver opens
   no request of the agents of the older actors. Their next start fails at
   the probe timeout, with `request in no box of an agent` in the driver's
   log.
8. **The harness gateway is open.** `allow_unauthenticated_users = true`,
   the whole namespace
   labelled for API access, the CLI of the walkthrough and of
   `gateway-test.sh` not verifying the gateway (`client-config.sh` makes a
   configuration home that does), the TLS and signing keys, the driver's
   key and the key of its certificate copied into the
   `last-applied` annotation by `kubectl apply`, and `ttl_secs` omitted so
   session tokens never expire
   (`harness/gateway/gateway.toml.tmpl`, `gateway-up.sh`).
9. **A member is one trust domain for the sandboxes that it supervises.**
   One `openshell-supervisor` process holds the policy, the session tokens
   and the key of the proxy CA of each sandbox that it supervises, and it
   makes the connections of all of them from one Pod
   (`harness/gateway/supervisor.yaml.tmpl`). A fault in that process, or a
   workload that breaks into it, reaches the material and the traffic of
   each other sandbox of the member. The harness runs two members, and the
   pool decides which one supervises a sandbox. Two tenants that must not
   share a trust domain need two gateways with a pool each.
10. **The driver's API for the front trusts by CA and by one name.** The
    API answers each client whose certificate a CA of `relay.front_ca_file`
    signed and whose only name is `relay.front_client_name`
    (`src/frontapi.rs`). So each CA in that file must give the name to the
    front only. A holder of such a certificate learns the address of the
    member of each route that it names and which routes are live. The
    front takes each client certificate of the CA of the agents for the
    handshake, and the driver's answer decides the route.
11. **The CA of the agents has no rotation, and a certificate lasts as long
    as its CA.** The driver signs the client certificate of a boot until
    the end of the CA (`src/leaf.rs`), and reads the CA at its start only.
    The CA of the harness lasts 365 days, and nothing renews it. The front
    reads its trust at its start too. For a new CA: add it beside the old
    one in the trust of the front, restart the front, then give the driver
    the new CA and restart the gateway. A new CA does not make a
    certificate last longer: each sandbox whose boot has a certificate of
    the old CA needs a `stop` and a `start` before the old CA ends. After
    that end the front refuses each new connection of such a boot. The
    driver refuses a create and a start when the CA ends within 24 h. It
    checks that at the beginning of the call only, and a start that waits
    for room can pass that line.
12. **A withdrawal does not show that a member erased the material of a
    sandbox.** After a stop and after a delete the driver withdraws the
    route, and the pool then gives the route to no member
    (`src/launches.rs`). The driver gets no word from the member that the
    tokens and the key of the proxy CA of that instance are gone. The
    member keeps the files of a session in a memory volume, which ends
    with the Pod.
13. **The limits of the network are NetworkPolicies of the harness.** They
    hold only with a network plugin that enforces NetworkPolicy. The
    excepted blocks of `supervisor-egress` are IANA's special-purpose IPv4
    ranges: a cluster whose pod, Service or node range is outside them
    needs its range there, or a workload whose policy allows such an
    address reaches it through a member
    (`harness/gateway/supervisor.yaml.tmpl`). No script tests one of these
    policies.
14. **A workload reaches the gateway of the harness when its sandbox
    policy names it.** A member makes each connection that OpenShell
    allows for a workload, from its own Pod. `supervisor-egress` lets a
    member dial the gateway on its port, because a member has its session
    there (`harness/gateway/supervisor.yaml.tmpl`), and the NetworkPolicy
    of the gateway takes that port from each member
    (`harness/gateway/deployment.yaml.tmpl`). OpenShell at the pin allows
    a private address for a host that the sandbox policy names exactly,
    and the port of the gateway, 17670 in the harness, is not one of the
    ports that it blocks. So a sandbox policy that names the host and the
    port of the gateway lets the workload open a connection to the gateway
    through its member. The `EgressPolicy` of the actor does not see that
    connection, and a member needs no ServiceAccount token for it. The
    gateway of the harness asks a user for no authentication (item 8). So
    the harness is for sandbox policies that the operator trusts. This is
    from the code of the harness and of OpenShell at the pin. One probe
    by hand on a kind cluster of the harness agreed: a workload with
    such a policy finished a TLS handshake with the gateway, and one
    without it got a refusal. The probe sent no request, so what a
    workload can do at the gateway over that connection was not tried.
    The harness has no test of it. A test with a request is a next
    step.

## Harness and portability

1. **kind only.** `kind-up.sh` makes a single-node cluster with rustfs. GKE
   and multi-node clusters are untested in this version.
2. **Two sandboxes at a time.** The pool has two workers of two cores unless
   `POOL_REPLICAS` asks `kind-up.sh` for more, and the default size is two
   cores (`harness/manifests`, `harness/gateway/driver.toml.tmpl`). A sandbox
   gets 1Gi at most unless `LARGEST_MEMORY` and `WORKER_MEMORY` ask for
   more. The soak
   runs are sequential; there is no load test.
3. **Build on the target architecture.** `gateway-up.sh` mirrors one
   platform's manifests of OpenShell's images, builds the agent image for the
   host's architecture, and wraps a host-built glibc binary of the driver in
   an Ubuntu 24.04 image, so a host with a newer glibc yields a driver that
   does not start. No image is published.
4. **The OpenShell pin is expensive to move.** `src/plan.rs` builds
   `BoundaryConfig` and `SandboxRuntimeDescriptor` by hand and reads the
   gateway's `SandboxLaunchAuthentication`, all against rev 2b9b53566.
5. **The model endpoint is in the sandbox policy and in a NetworkPolicy.**
   `MODEL_HOST` of the test scripts goes into the sandbox policy
   (`examples/helpdesk/data.yaml.tmpl`). `supervisor-egress` lets a member
   dial the pods `app: ollama` of the atespace on port 11434, so a model
   endpoint with another label, namespace or port needs a change of that
   policy. `model-up.sh` installs Ollama with
   `qwen2.5:1.5b` as that endpoint, on an emptyDir.
6. **Reruns drift.** `kind-up.sh` moves the Substrate checkout and rebuilds
   `kubectl-ate` while the cluster stays on the installed revision, and treats
   one existing Deployment as a finished install. A pool that exists keeps
   its worker image.
7. **Small fixed points.** One sandbox per actor on fixed ports; no search
   domains in the sandbox's `resolv.conf`, so workloads need fully qualified
   names; `prep-host.sh` pipes remote installers into a root shell and sets
   host sysctls.
8. **The roots of the egress are the harness's.** `kind-up.sh` installs
   Substrate with the ConfigMap `openshell-egress-roots` as the bundle of
   the egress (Security 1): the launch CA, and a copy of the public roots of
   the egress image. Each run of `kind-up.sh` makes the copy again, so
   after a change of that image the copy is old until the next run. The
   script reads the roots from the `envoy` container, so it does not work
   with another data plane of the egress. It refuses a cluster whose
   install does not mount the ConfigMap: delete the cluster and install
   again. The launch CA signs for the names of one atespace, the
   `ATESPACE` of the run of `kind-up.sh` that made it, so one `$WORK`
   serves one atespace. The launch CA is valid for 365 days and nothing
   renews it. For a new CA, remove `$WORK/egress-roots`, then run
   `kind-up.sh` and `gateway-up.sh` again. Each run of `gateway-up.sh` makes
   a new certificate for the driver. The harness CA, the CA of the front
   and the CA of the agents last 365 days too, and `gateway-up.sh` makes
   each one time. It fails when a CA ends within two days, and its text
   names the way out: a new cluster and new CAs.
9. **Two members and two fronts, and no test of a loss.** The Deployments
   `openshell-supervisor` and `openshell-front` have two replicas
   (`harness/gateway/supervisor.yaml.tmpl`, `front.yaml.tmpl`). The kind
   cluster has one node, so the loss of that node takes both pods of each.
   A rollout starts a new pod before an old one stops. A PodDisruptionBudget
   for each Deployment lets a node drain evict one pod at a time, and does
   not limit a rollout. A member is Ready when its health port is open,
   which does not show that it attached to the gateway. So a rollout can
   replace both members with members that did not attach. `gateway-up.sh`
   reads the attach in the log of each member and fails then. When a member
   ends, each sandbox that it supervises loses its supervisor instance.
   Unless the pool places the instance on the other member, which is
   OpenShell's rule, the sandbox shows Error after the verdict of its
   watcher (Lifecycle 13), the driver suspends its actor by the rule of
   Lifecycle 5, and the sandbox needs a `stop` and a `start`. When a front
   ends, each connection that it carried ends. The limits of a front are of
   one process, so two fronts take twice the opens of one. No test ends a
   member or a front.

## Operations

1. **No metrics, no health endpoint and no probe of the driver.** The
   harness runs the driver in the gateway's process, and the gateway's
   readiness probe does not look at it. A hung driver is not restarted. The
   process ends when the server of the driver's listeners stops, and when
   the delivery of the supervisor token stops with no shutdown
   (`gateway/src/main.rs`). The front has a readiness port, which opens
   after its first answer from the driver, and no metrics. Logs are the
   only signal.
2. **The agent is small on purpose.** It starts one child in its life,
   restarts nothing, and has no metrics and no log level. When its child
   ends, it ends each other process of its
   container, so nothing of a generation stays. It has no signal handler
   of its own
   (Security 4), so SIGTERM does not end it; how long a graceful stop of its
   container then takes is not measured. It asks the driver over TLS
   with fixed limits: 3 s to connect, 10 s for each read or write, and
   4 MiB for an answer (`agent/src/http.rs`). It reads the CA of the egress
   again for each request. The driver reads the body of a
   request only after it accepted the token, 64 KiB at most and for 10 s at
   most (`src/endpoint.rs`).
3. **A driver restart is a gateway restart.** The driver runs in the
   gateway's process. The records survive on disk. A start in flight is
   lost, and a stop that was not confirmed stays pending until the next
   `stop` or `start` of the sandbox (Lifecycle 14). The start of the driver
   needs `ate-api-server`: with no list of the atespace the gateway does
   not start (State 3).
4. **The last console line of a sandbox can be a fragment.** The worker pod
   logs each line of a container as one record. When a delete ends the
   stream of a container, Substrate logs the bytes after the last newline as
   a whole line, with no mark. With Substrate at the pin, a container that
   wrote lines of 6 KB without a pause lost the end of its last line in 5 of
   5 deletes. A reader of `kubectl-ate logs actor` cannot tell the fragment
   from a line.
5. **A sandbox ends when no front is ready in time.** After a cut,
   `openshell-sandbox` connects again through a front that is ready. At the
   pin a member waits 30 s, from the failure of the connection of a route,
   for a new one (the row of a front that ends in
   [architecture.md](architecture.md)). When none comes in that time, the
   sandbox ends as in the row of a member that ends there, and the gateway
   shows Error. `stop`, then `start`, makes a new boot.
6. **The connections to a front go through Substrate's egress, and end
   with it.** A scale-down or a rollout of the egress drains a pod before
   it ends. A connection of that pod can go on during the drain, and one
   that is still open when the pod ends closes then. `openshell-sandbox`
   connects again through another pod. When no new connection comes
   inside the 30 s of item 5, from the failure that the member sees, the
   sandbox ends in the same way.
7. **The egress closes an idle connection after 300 s.** Substrate's egress
   closes a connection of a sandbox to a front that carried no byte for
   the idle timeout of its stream, 300 s with Substrate at the pin.
   `openshell-sandbox` then dials again. In a run with an idle sandbox each
   new dial passed, and the sandbox went on.
8. **A create right after a delete can be refused at a full pool.** When
   each member has as many sandboxes as the pool lets it have, a create is
   refused with `sandbox capacity reached` until OpenShell's pool removes
   the owner record of the deleted sandbox and frees its place. The pool
   looks each 2 s at the pin, at 64 such records in one pass, so this can
   take more than one pass.

## Tests

1. **CI runs no cluster.** `cargo test --workspace --lib`
   (`src/driver/sequences.rs` runs the driver's sequences against an
   in-memory Substrate, `src/fake.rs`, and one test of `src/endpoint.rs`
   builds the agent and runs it against the endpoint over TLS, with no
   egress between them), the agent's own tests, the tests of the front
   with and without its feature `test-control`,
   fmt, clippy, shellcheck and `py_compile` (`.github/workflows/ci.yml`).
   The tests run with the lock file of the root workspace. The linked
   gateway has OpenShell's lock file (`gateway/Cargo.lock`), and CI only
   formats and lints that crate: the harness alone builds and runs it.
2. **Untested in the repository:** the verifier's later fetches of the key
   set (for an unknown key after 10 s, for any key after 300 s), and the
   agent as process 1 of a real container: the drop
   of the root phase, which needs root, the collection of processes that
   lost their parent, and the end of the processes that a child leaves.
3. **The gateway path runs only by hand.** `harness/scripts/gateway-test.sh`
   drives two sandboxes start to finish, a Substrate-side resume behind a
   stop, a gateway pod restart, a Substrate-side suspend and a worker's death
   included, and `harness/scripts/soak.sh`
   repeats it. `pool-test.sh`, `image-test.sh`, `exit-test.sh` and
   `rerun-all.sh` run by hand too. CI has no cluster, so none of them runs
   there. Nothing
   interrupts a lifecycle step, races a stop with a start, or recreates an
   actor under the same name. No cluster test ends the child of an agent
   in a sandbox that runs, ends a member or a front, or removes a record of
   the driver. No cluster test starts the driver in an atespace with an
   actor of an `oshl-` template.
   `gateway-test.sh` checks
   that the workload cannot read the environment of the agent and cannot
   list the directory of the bootstrap files. No script repeats the other
   checks of what a workload reads, signals and reaches inside the actor
   (Security 2, 4 and 5). No script shows that the egress refuses
   a certificate of the launch CA for a name outside the atespace
   (Security 1).
4. **The conformance tests run by hand.**
   `harness/scripts/conformance.sh` runs OpenShell's suite against the
   harness gateway, and CI has no cluster for it.
   `harness/conformance/unsupported.txt` is empty, so the script skips no
   test. For the time of its run the script lets the members dial the test
   host (What a gateway user loses, item 11).

## What needs a change upstream

- OpenShell: a new generation per `start` and `resume`, `SuspendBoundary`
  unimplemented, a supervisor takeover that the sandbox's verifier accepts
  only for the runtime generation it started with (`sandbox_auth.rs`), so no
  supervisor can attach to a running sandbox after a resume; no deadline for
  Provisioning after Ready and no `stop` or `start` from it; Stopped and
  Suspended phases that reject every sandbox token; a shared supervisor
  that holds the sandboxes of its pool in one process (Security 9). What
  would close the
  memory gap (Lifecycle 1) is a suspend and resume contract that keeps the
  running workload and reattaches its supervisor at the new generation. The
  driver would then ask for memory snapshots. A member that can delay
  later pool snapshots while it waits for a withdrawn instance to reach a
  terminal phase (Lifecycle 17).
- Substrate: no watch RPC, no labels on actors (ownership by name), templates
  never garbage-collected, no `no_new_privileges` field in a container, so
  the agent sets it itself, `Linux.Seccomp`, `ApparmorProfile` and `Sysctl` not settable
  from a template, `Aborted` on concurrent operations, wakeup probes that run
  on activation only and cannot say that an activation failed, no value of its
  own for an actor and no template value that a `viewer` cannot read, so each
  sandbox has the same agent key and a reader of a template has it
  (Security 2), an egress with one bundle of roots for the `https` origins
  of the whole install and none for one rule, so the CA of one origin is
  trusted for each of them (Security 1),
  an API server whose Postgres pool grows with the CPUs of the host while
  the bundled Postgres takes 100 connections (`kind-up.sh` sets the pool to
  40 at most), an egress with no rule for TCP that is neither HTTP nor
  TLS, so the relay puts the connection of a sandbox into TLS, and no mark
  on a console line that a delete cuts (Operations 4).

## What to fix first

1. An agent key that is of one sandbox and that a reader of a template does
   not get, which needs a secret value for each actor in Substrate
   (Security 2).
2. A test that ends a member, and a test that ends a front (Harness 9).
3. A stop that the driver finishes after its restart, and a record of each
   route that is owed a withdrawal (Lifecycle 14, State 8).
4. Fault tests that interrupt each phase, race a stop with a start, and
   recreate an actor under the same name (Tests 3).
5. A test of what a workload can do at the gateway through a member
   (Security 14).
