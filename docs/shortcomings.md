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
   used: the template starts the sandbox container as root (`run_as_user` in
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
   `workload`, a start of an older sandbox fails with `ContainerExited`,
   because `openshell-sandbox` ends when the launch names another identity
   than its own (`sandbox identity does not match resolved workload` in the
   worker pod log). Delete such a sandbox and create it again.
2. **The `WORKDIR` of an image stays as the image has it.** The workload
   works in the directory that Substrate starts the sandbox container in,
   which is the `WORKDIR` of the image: the agent of that container says it
   to the driver, and the supervisor gets it as the working directory
   (`agent/src/rootphase.rs`, `src/tickets.rs`). As in OpenShell's Docker
   driver, nothing changes the owner of that directory. The supervisor ends
   with status 78 for one that the workload's identity cannot use, such as
   one that it cannot enter or write. The driver then reports the sandbox
   with OpenShell's reason and text for that status, as OpenShell's Docker
   driver does (`WorkspaceValidationFailed`, `src/endpoint.rs`,
   `src/conditions.rs`). OpenShell examines the directory when its two
   processes run, and the driver's `create_sandbox` has usually passed by
   then: the gateway shows Error and keeps the sandbox, and the actor holds
   its worker until a `stop` or a `delete` (Lifecycle 5,
   `harness/scripts/image-test.sh`). When the report comes before the start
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
3. **Two OpenShell images that nothing compares.** The supervisor container
   runs `images.supervisor`, and the sandbox container gets
   `openshell-sandbox` from `images.sandbox` (`src/shape.rs`). Nothing checks
   that the two are one release, or the release that the driver is built
   against. `gateway-up.sh` mirrors both from one tag.
4. **No GPUs, no user namespaces.** `request` in `src/shape.rs` rejects
   both. Substrate's `Control` API has no GPU field to
   map a request to.
5. **Spec fields dropped without a word:** the template's `labels` and the
   spec's `sandbox_token` and `isolation_backend`. The template's
   `agent_socket_path` and `platform_config` are refused by name, as the
   docker driver does, and so are resource requests. The limits size the
   whole micro-VM, not a container.
6. **No sandbox update, and no `openshell sandbox suspend` or `resume`.**
   The driver advertises no capability beside the compute contract. Without
   `openshell.compute.update-sandbox-configuration` the gateway refuses an
   update of image, command or environment (its `UpdateSandbox` RPC; the CLI
   at the pin has no command for it). Without
   `openshell.compute.suspend-resume` it refuses a suspend: a resume would
   boot a new workload, as a start does (Lifecycle 1). A record that an
   earlier driver left Suspending or Suspended needs a `stop`, which the
   gateway admits in both phases.
7. **Two egress policies, two owners.** Every actor gets the rules of the
   driver's configuration file (`egress_rules` in `src/shape.rs`), written
   at create under the name `default`. The sandbox policy's
   `network_policies` reach the supervisor, and reach Substrate only with
   `network.egress_from_policy`. Without it, a host the sandbox policy
   allows but `network.egress` does not name ends in a 403 from
   atenet-egress, which the workload sees as a dropped connection;
   `--env OPENAI_BASE_URL` pointing at another model host fails that way.
   With it, the actor also gets the hosts of the policy that the gateway
   sends with the create, in one rule for each port: plain HTTP on port 80
   and TLS that passes through on each other port, because the policy does
   not say which of the two a host speaks. A host that speaks neither on
   its port does not get through. A host and port that the file names
   keeps the rule of the file, so plain HTTP on another port needs an
   entry there. The author of a sandbox policy then names what the actor
   reaches through Substrate's egress, a Service of the cluster too;
   without the setting only the operator's file does. The driver writes a
   rule for a DNS name of letters, digits and `-`, and for one with `*.`
   in the place of its first label. Each other host gets none: a `**.`
   name, a wildcard in another place, a `*` alone (to Substrate that is
   every name), an address, a name with another character or with an empty
   or too long label, and an endpoint with no host or with a port outside
   1 to 65535. The driver logs each one and sends the platform event
   `EgressSkipped` with the first 1024 characters of the list. A Cedar
   policy gives no rule and is in the list. Substrate takes 256 rules for
   an actor: a policy that needs more fails the create after the actor
   exists, and the gateway deletes the sandbox. The rules are those of the
   create: a policy change of a sandbox that exists reaches the supervisor
   only, a start does not write the rules again, and an actor keeps its
   rules when the setting goes back to false. A changed file reaches new
   actors only. An extra host of the file is plain HTTP or TLS that passes
   through; the file has no form for another rule.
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
11. **`host.openshell.internal` is plain HTTP, and off by default.** With
    `network.host_gateway_ip` a sandbox whose policy names the host reaches
    a server there: HTTP and WebSocket. The actor's rule for the name is
    plain HTTP on the ports of the policy's endpoints that match the name,
    so Substrate's egress answers bytes that are not HTTP with 400, and the
    driver writes no TLS rule for the name. A port of the name that
    `network.egress` has a rule for keeps that rule. The rule is that of the
    create, as the rules of `network.egress_from_policy` are (item 7): a
    policy change of a sandbox that exists adds neither the host nor a port,
    a Cedar policy gives no rule, a sandbox made before the setting has no
    rule for the name, and one made with it keeps the rule when the setting
    is gone. The egress keeps a connection open after a response, and the
    supervisor closes the workload's connection only when the upstream does:
    a client that sends `Connection: close` and reads to the end of the
    connection waits until its own time limit. Cluster DNS must answer the
    name with the same address, because the egress dials what cluster DNS
    answers; `gateway-up.sh` adds that answer to CoreDNS, another install
    must add its own. The supervisor dials the address for OpenShell's other
    two names for the host too, `host.docker.internal` and
    `host.containers.internal`, but the driver has no rule of this kind for
    them and `gateway-up.sh` gives cluster DNS no answer for them (known
    from the code, not run).

## Lifecycle

1. **Each start boots a new workload, and nothing keeps its memory.** The
   gateway mints a new generation for every `start`; `openshell-sandbox` keeps
   its first identity in memory, checks the generation in every token and
   answers `SuspendBoundary` with Unimplemented; a dedicated supervisor has no
   takeover. So both OpenShell processes are new at each start. The template
   asks for rootfs snapshots (`src/shape.rs`): a stop keeps the changes that
   each container made to its root file system, and Substrate discards the
   guest. A start boots a micro-VM with those changes in place, and the
   agents of the boot start both processes (`agent/src/run.rs`). The files
   that the workload wrote in its working directory are there after the
   start.
   Its processes and its memory are not. The level is a ceiling in
   Substrate's API: Substrate keeps no more than it, and it can keep less. A
   Substrate-side suspend is a stop for the gateway too: the sandbox shows
   Stopped, and the next `start` boots it (`src/conditions.rs`).
2. **Each create and each start is a cold boot.** The template has no golden
   snapshot (`src/shape.rs`), and a rootfs snapshot holds no memory. A create
   and a start each boot a micro-VM and start both OpenShell processes. The
   harness runs show `Ready` about two seconds after the create.
3. **A start of an actor that runs costs a checkpoint and a boot, and can
   lose the worker.** The agents take a launch at their boot only, so the
   driver suspends a `RUNNING` actor before it resumes it
   (`src/lifecycle.rs`). That is the case after a create or a start whose
   answer the gateway lost, for a `start` after the workload's main
   process ended (item 5), and for a second `openshell sandbox start` that
   the gateway takes while it shows Starting. The gateway sends the two one
   after the other, and in the run on a box the second booted the sandbox
   again. Known from the gateway's code only: a second start that finds
   Ready does nothing, and one that finds Provisioning is refused. The
   suspend frees the worker. When another actor
   takes it in a full pool, the resume waits for room (item 7). When none
   comes, it fails with `ResourceExhausted`, and
   the driver reports the sandbox that ran as Stopped.
4. **A Substrate-side resume of a stopped sandbox gets no launch, and holds a
   worker for the probe time.** `kubectl-ate resume`, or a connection through
   `kubectl-ate proxy actor`, which the router answers by resuming the actor,
   boots the micro-VM. Only a start of the gateway brings a launch, so each
   agent gets 404 (`no start of the actor is under way`) each second
   (`src/endpoint.rs`). Substrate ends the resume when its wakeup probe gives
   up, 120 s later, and the actor is then `CRASHED`. The gateway shows
   Stopped the whole time. A `start` after the resume ended reverts the
   actor and boots it (`src/lifecycle.rs`). A `start` during the resume
   fails (item 11). An operator who wants the sandbox up has to
   `openshell sandbox start`.
5. **A dead supervisor or sandbox is reported, not restarted.** When the
   child of a container ends, its agent tells the driver, and the driver
   reports the sandbox as not ready with the agent's text, or with
   OpenShell's text for a `WORKDIR` that the supervisor refused
   (`agent/src/run.rs`, `src/endpoint.rs`, `src/conditions.rs`), which the
   gateway shows as Error. The watch sends
   the first report since a start as the platform event `NoChild`. The CLI
   at the pin shows such an event only in the progress display of an
   interactive `sandbox create`. Nothing starts a
   child again before the next start: `stop`, then `start`. The report is
   in the driver's memory: after a driver restart the sandbox shows Ready
   until the agent repeats the report, 30 s later at most, and that repeat
   is a `NoChild` event again. The end of the
   workload's main process is OpenShell's own report: the supervisor tells
   the gateway, which shows Error (`MainProcessFailed`) in a few seconds, and
   both OpenShell processes stay. The recovery is the same.
6. **One start is one try.**
   When a child ends or does not start during a start (a supervisor that
   ends before it listens, a path that the image lacks), the agent reports
   it and the driver hands out nothing more for that start
   (`src/tickets.rs`). The driver cannot end `ResumeActor`, so the agents
   do: the probe of a container passes when the driver has the report, the
   resume returns, and the driver fails the start with the report
   (`agent/src/run.rs`, `src/driver.rs`). The agent of the sandbox
   container that waits for the supervisor's address asks the driver each
   5 s. The driver then reverts the actor: it is `SUSPENDED` at its last
   snapshot and holds no worker, and the next `start` boots it. After a
   `create` that fails so, the gateway deletes the sandbox
   (`harness/scripts/image-test.sh`). What it shows after a `start` that
   fails so is not tested. When the revert fails, the error
   says so, the actor runs with no child in a container and holds its
   worker until a `stop` or a `delete`, and the gateway shows Error. The
   way out is then `stop`, then `start`. A supervisor that neither ends
   nor listens is a report after 60 s, and so is one that needs more time
   to listen: the agent of the sandbox container waits that long for the
   address, from the time that it has its part of the launch
   (`LISTEN_WAIT_SECS` in `src/shape.rs`). Three failures still take the
   whole probe timeout, 120 s after the activation began
   (`PROBE_TIMEOUT_SECS` in `src/shape.rs`), and leave the actor `CRASHED`.
   A report that the driver does not take (State 7). A supervisor that
   does not listen, when that agent got its part more than 60 s after the
   activation began. And a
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
   nothing else. Item 11 has the other case of `Aborted`. An actor has one
   start at a time: a second `start_sandbox` fails with `Aborted` (`another
   start of actor <name> is under way`) until the first returns
   (`src/driver.rs`). The gateway sends the starts of one sandbox one after
   the other, so two `openshell sandbox start` at the same time do not get
   that answer (item 3).
8. **`stop` blocks on the upload.** `SuspendActor` runs with
   synchronous durability (`src/driver.rs`, `checkpoint`), so the RPC lasts as
   long as the snapshot takes to reach the object store, up to the 6 minutes
   of the driver's deadline for that call. The snapshot is one archive of the
   root file system changes for each container, so the time grows with what
   the sandbox wrote. The start of an actor that runs (item 3) pays the same.
9. **The probes say that the launch started, not that it works.** An
   activation completes when each agent has started its child:
   `openshell-supervisor`, and `openshell-sandbox` after the supervisor
   listens on the boundary address. The qualification gates, the boundary
   attach and the start of the workload come after it; a failure there is a
   report (item 5). Nothing checks the workload itself.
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
    holds the launch of the failed start for the time of that call. Agents
    of the other boot that ask in that time take it, and the actor then
    runs with the launch of a start that failed. Two such starts can each
    give one container its part, and that boot then has the parts of two
    launches.
12. **The driver relies on each resume being a boot.** Known from the code
    only. The agents ask for a launch at their boot only, and the micro-VM
    worker at the pin discards the guest at a rootfs checkpoint
    (`cmd/ateworker-microvm/checkpoint.go`). Substrate's API says that a
    process resumed in place on its worker keeps its memory, whatever the
    level (`preferred_fidelity` in `ateapi.proto`). If a resume kept the
    processes of an actor, its agents would ask for nothing, and the start
    would fail with `actor <name> runs, and its agents did not take the
    launch of this start` (`src/driver.rs`).

## State and recovery

1. **The registry is one replica's.** The gateway's name for each sandbox,
   with the workspace of its first start, is
   a file under `state_dir/sandboxes`, read when the driver starts
   (`src/registry.rs`); a second replica would not see a name that the first
   one writes after that.
2. **One replica.** The launch of a start and the reports of the agents are
   in the memory of one process (`src/tickets.rs`), the gateway's database is
   SQLite on a `ReadWriteOnce` volume, the Deployment uses `Recreate`, and the
   Service of the agents' endpoint selects every gateway pod
   (`harness/gateway/deployment.yaml.tmpl`). A second replica would answer 404
   for a start that it does not hold. Every rollout is downtime for the API,
   and a start in flight fails with it; running sandboxes continue and their
   supervisors reconnect after a backoff, during which the gateway shows them
   Provisioning (`SupervisorNotConnected`). The
   gateway's state dir (`XDG_STATE_HOME`) is an emptyDir: its database
   (`--db-url` in `deployment.yaml.tmpl`) and its credential-store key
   (`gateway.toml.tmpl`) are pointed at the data volume, and anything else
   it may keep there is lost on a restart.
3. **Little reconciliation.** The driver drops the registry entries of
   vanished actors once, at startup, if `ate-api-server` answers then;
   nothing more. The watch loop only reads (`src/watch.rs`), so the driver
   changes no actor between two calls of the gateway. A lost gateway
   database leaves actors in Substrate that no one owns. A lost state
   directory leaves running sandboxes that the driver reports under their
   ids, which the gateway adopts as their names (it takes the name from every
   snapshot, and a start waiting at that moment aborts); the endpoint answers
   the agents of such a sandbox with 404 until its next `start` writes the
   name (`src/endpoint.rs`). Ownership is
   by name: any actor of a template named `oshl-*` is reported as a sandbox
   (`driver_actors`), and the driver's token holds `editor` on the whole
   atespace, in the same process that serves the endpoint of the agents.
4. **The watch is a poll.** `watch_sandboxes` lists every page of the
   atespace every 2 s and diffs; cost grows with the atespace, a change
   reaches the gateway up to 2 s plus one list later, and a `ListActors` that
   keeps failing is a warning in the log and silence to the gateway. Of the
   changes of an actor between two polls, the gateway gets the last state
   only (`src/watch.rs`).
5. **A boot needs the driver, the egress, the IdP and their certificates.**
   Each agent's question goes over TLS through atenet-egress, with a token
   that the driver checks against the IdP's keys. The agent verifies the
   egress with the CA that Substrate writes into the actor (the trust bundle
   `egress-mitm.ate.dev` in `src/shape.rs`). The egress makes a certificate
   for the driver's name, and it verifies the driver's certificate against
   its bundle of roots (Security 1). While one of the three is down, or one
   of these certificates is missing, expired or not trusted, no agent gets
   its part: a create and a start fail, at the probe timeout at the latest.
6. **State directory housekeeping.** One corrupt file under `state_dir` stops
   the driver from starting, and `.json.tmp` leftovers are never removed
   (`src/registry.rs`). The driver does not read the state
   directory of a driver from before `state_dir/sandboxes`: such a sandbox
   shows under its id until its next `start` writes the name. The old
   `.stopped` files stay.
7. **A sandbox keeps the agent of its create.** A sandbox keeps its template,
   and with it the agent image and the arguments of its agents. After a
   driver change that changes the wire version (`VERSION` in
   `wire/src/lib.rs`), the agents of an older sandbox and the driver do not
   read each other. The driver answers 400, and the start fails with the
   report `the agent's request: the message has version <n> and this side has
   version <m>`. An agent whose box names no actor gets 403 and makes no
   report, so its start fails at the probe timeout, and the driver's log has
   `request in no box of an agent`. A sandbox whose agent asks over plain
   HTTP also keeps its plain HTTP rule for the endpoint. With that rule the
   egress sends the token to the driver in the clear, so the driver refuses
   the start of such a sandbox before the resume (`plain_launch_rule` in
   `src/shape.rs`). Delete such a sandbox and create it again.

## Security

1. **The egress verifies the driver against one bundle of roots for the
   whole install.** An agent asks the driver over TLS. Substrate's egress
   ends that TLS with a certificate of its own CA, which the agent verifies
   (`/run/ate/egress-ca.pem`, `agent/src/http.rs`). It puts the actor JWT on
   the request and sends it to the driver over TLS (the `https` rule of
   `egress_rules` in `src/shape.rs`). The driver serves TLS only, with a
   certificate for `network.launch_host` (`tls` in `src/endpoint.rs`). So
   the token does not cross the cluster network in the clear. A sandbox of
   a driver before TLS keeps a plain rule, and the driver refuses its start
   (State 7). The egress reads the token. It does not read the requests and
   the replies: a request is in a box from the key of the agent's container,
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
   its 600 s. Without the key of a container (item 2) it can make no
   request: the driver refuses a body that is in no box of an agent or names
   no actor, and changes nothing. It can send a request of that actor again.
   A question that it sends again gets a reply that only the key of that
   question opens. During a start the driver counts that part as handed out
   (`Start::taken`), and the agent's own question then makes the line `part
   of a launch handed out again`. A report that it sends again counts as a
   new report. With no start under way, a sandbox that runs shows as Error
   until the next start. In a start that is under way, the driver hands out
   no part after the report, unless the report names the generation of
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
2. **A template holds the keys of its agents.** The driver makes a key for
   each container from its own key (`src/keys.rs`) and puts it in the
   environment of that container. A template is shared, and Substrate gives an
   actor no value of its own, so the two keys are the same in each sandbox of
   the driver. A key alone opens no reply and makes none: each reply is in a
   box for a key of its question, which only the one that asks has. A holder
   of a key that also has the token of an actor can do what the agent of that
   container does. During a start it can ask for the part of that container
   and open the reply. The driver then counts that part as handed out, and
   its check at the end of a start (`Start::taken`) passes for a container
   whose agent did not take it. It can send a false report, which shows
   the sandbox as Error. When the agent asks for the same part, the driver
   writes `part of a launch handed out again`, or answers 409 after a
   report. With a question key of mixed order it learns a few bits of the
   driver's key and no more: the driver refuses only a key of low order
   (`wire/src/lib.rs`). In the place of the egress, or of one that the
   egress takes for the driver (item 1), it can read the requests of the
   agents, and it can put a
   question of its own in the place of an agent's: the agent then gets no
   answer that it takes, and asks again. It makes no reply, and no
   agent takes the part of another actor or of the other container. It has
   the token in that place. Known from the code only: the egress puts the
   token on each request of the actor that the `https` rule allows, and on
   no request without TLS, because the actor has no plain HTTP rule for the
   host. Whether a workload whose policy names the driver's host gets the
   token on a request over TLS was not run. The driver does not refuse such
   a policy. The
   holders of a key are each one with the `viewer` role on the atespace
   (`GetActorTemplate`), Substrate's store and the worker nodes. A snapshot
   does not hold it (item 3). In the actor the key is in the environment of
   process 1
   of its container. The agent does not give it to its child, no other
   process of its user reads the environment or the memory of the agent
   (item 4), and the supervisor's key is in another container. A caller with
   the token and no key gets 403, and the driver writes `request in no box of
   an agent`. The helpdesk policy has no rule for the driver's host, and the
   connection fails with `EACCES`.
3. **The files of `openshell-sandbox` are in a tmpfs, outside OpenShell's
   own directory.** The agent of the sandbox container writes the bootstrap
   file and the TLS pair of the boundary into `/dev/shm/openshell-substrate`.
   Its root phase makes that directory at each boot, for the uid of the
   workload only. The start fails when `/dev/shm` is a link, is not in a
   tmpfs or is in the file system of `/`, and when the directory is there
   before the phase. A snapshot is the changes to the root file system of
   each container, so it holds no file of a tmpfs that is not that file
   system. That is so for the fidelity that the template asks for, `ROOTFS`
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
   The key of the agent is in the environment of its process, and a rootfs
   snapshot does not hold it.
   A template
   holds the keys of the agents (item 2) and no credential of a sandbox.
4. **In the sandbox container the agent and the workload are one uid.** After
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
   1 of its container and has no signal handler. A handler would let the
   workload drive the agent. The supervisor's tokens are in another container.
   The agent and the supervisor are not confined.
5. **The probe ports are unauthenticated.** The two `/healthz` listeners
   (17901, 17902) answer anything atenet-router admits, and a process in the
   actor that can connect to them. The workload cannot under the helpdesk
   policy (`EACCES`). A request gets 200 while the child of the container
   runs and 503 at any other time, and the agent sends nothing to the driver
   for it. The listener
   serves one connection at a time. A 503 holds it for 100 ms
   (`agent/src/run.rs`), and a client that sends nothing for 2 s, or longer
   when it sends a byte before the end of each 2 s (`agent/src/probe.rs`).
6. **A removed IdP key verifies for up to five minutes.** The JWKS cache is
   fetched again after that age or on an unknown `kid`, and a cold cache during
   an IdP outage holds the verifier's lock for the 10 s HTTP timeout per
   request (`src/jwt.rs`). A token with an unknown `kid` causes a fetch
   before any signature is checked, each 10 s at most, so any sender to the
   endpoint can cause one.
7. **One driver key, no rotation.** `network.launch_key_file` holds the
   secret half. Each template names the public half as an argument of the
   agent and holds the keys of the agents, which are made from it. After a
   change of the key a new sandbox gets a new template, and the driver opens
   no request of the agents of the older actors. Their next start fails at
   the probe timeout, with `request in no box of an agent` in the driver's
   log.
8. **The harness gateway is open.** `allow_unauthenticated_users = true`, no
   NetworkPolicy on the gateway or the driver's Service, the whole namespace
   labelled for API access, the CLI of the walkthrough and of
   `gateway-test.sh` not verifying the gateway (`client-config.sh` makes a
   configuration home that does), the TLS and signing keys, the driver's
   key and the key of its certificate copied into the
   `last-applied` annotation by `kubectl apply`, and `ttl_secs` omitted so
   session tokens never expire
   (`harness/gateway/gateway.toml.tmpl`, `gateway-up.sh`).
9. **An endpoint with `tls: skip` goes around the sandbox policy for plain
   HTTP.** Substrate's egress selects the rule of a plain HTTP request by
   its `Host` header and dials that name. It does not use the address that
   the actor dialed. The supervisor checks the header against the endpoint
   of the connection, but not on an endpoint with `tls: skip`, whose bytes
   it does not read. A workload with such an endpoint on a port can name
   another host in its request, and it reaches each host that its actor has
   a plain HTTP rule for on that port: a plain
   HTTP host of `network.egress`, and the operator's host on a port that
   the policy names for it. Known from the code only: the egress selects an
   `https` rule by the SNI of a connection, so a workload with such an
   endpoint on the port of the endpoint of the agents can ask that endpoint
   over TLS (item 2). Run at the OpenShell pin before `v0.1.12` with
   an actor that had a plain
   HTTP rule for a second host on the port of a `tls: skip` endpoint: the
   workload got a file from the second host. Through an endpoint with no
   `protocol`, and through one with `protocol: tcp`, the supervisor
   answered 403 `request_authority_mismatch`. For this reason the rule for
   the operator's host has only the ports that the sandbox's policy names
   for it.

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
5. **The model endpoint is in the configuration.** `MODEL_HOST` goes into
   the sandbox policy and the driver's egress rules; a change re-renders both
   and reaches new actors only. `model-up.sh` installs Ollama with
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
   a new certificate for the driver.

## Operations

1. **No metrics, no health endpoint and no probe of the driver.** The
   harness runs the driver in the gateway's process, and the gateway's
   readiness probe does not look at it. A hung driver is not restarted. The
   process ends when the endpoint of the agents stops. Logs are the only
   signal.
2. **The agent is small on purpose.** It starts one child in its life,
   restarts nothing, and has no metrics and no log level. When its child
   ends, it ends each other process of its
   container, so nothing of a generation stays. It has no signal handler
   (Security 4), so SIGTERM does not end it; how long a graceful stop of its
   container then takes is not measured. It asks the driver over TLS
   with fixed limits: 3 s to connect, 10 s for each read or write, and
   4 MiB for an answer (`agent/src/http.rs`). It reads the CA of the egress
   again for each request. The driver reads the body of a
   request only after it accepted the token, 64 KiB at most and for 10 s at
   most (`src/endpoint.rs`).
3. **A driver restart ends the watch stream.** The gateway reopens it after
   2 s; the names survive on disk, and a start in flight is lost.
4. **The last console line of a sandbox can be a fragment.** The worker pod
   logs each line of a container as one record. When a delete ends the
   stream of a container, Substrate logs the bytes after the last newline as
   a whole line, with no mark. With Substrate at the pin, a container that
   wrote lines of 6 KB without a pause lost the end of its last line in 5 of
   5 deletes. A reader of `kubectl-ate logs actor` cannot tell the fragment
   from a line.

## Tests

1. **CI runs no cluster.** `cargo test --workspace --lib`
   (`src/driver/sequences.rs` runs the driver's sequences against an
   in-memory Substrate, `src/fake.rs`, and one test of `src/endpoint.rs`
   builds the agent and runs it against the endpoint over TLS, with no
   egress between them), the agent's own tests,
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
   repeats it, but CI has no cluster, so neither runs there. Nothing
   interrupts a lifecycle step, races a stop with a start, or recreates an
   actor under the same name. No cluster test makes a start fail inside the
   actor, or ends the child of an agent in a sandbox that runs. No script
   repeats the checks of what a workload reads, signals and
   reaches inside the actor (Security 2, 4 and 5): they ran by hand at the
   OpenShell pin before `v0.1.12`. No script shows that the egress refuses
   a certificate of the launch CA for a name outside the atespace, or what
   the endpoint gives a workload whose policy names the driver's host
   (Security 1 and 2).
4. **3 of OpenShell's 95 conformance tests cannot run.**
   `harness/scripts/conformance.sh` runs the other 92, by hand, and skips
   the 3 of `harness/conformance/unsupported.txt`. The 92 pass at the pins
   on amd64. The last arm64 run was at the OpenShell pin before `v0.1.12`,
   where the 89 that ran passed. Of the 3,
   `network_egress::tls_skip_relays_opaque_bytes` and
   `network_egress::fail_open_middleware_relays_uninspectable_traffic` send
   bytes that are not HTTP, and the client of
   `credential_gating::profile_endpoints_bind_static_credentials` reads to
   the end of a connection that stays open (What a gateway user loses,
   item 11).

## What needs a change upstream

- OpenShell: a new generation per `start` and `resume`, `SuspendBoundary`
  unimplemented, a supervisor takeover that the sandbox's verifier accepts
  only for the runtime generation it started with (`sandbox_auth.rs`), so no
  supervisor can attach to a running sandbox after a resume; no deadline for
  Provisioning after Ready and no `stop` or `start` from it; Stopped and
  Suspended phases that reject every sandbox token; a relay that closes the
  workload's connection after a request with `Connection: close` only when
  the upstream closes its side. What would close the
  memory gap (Lifecycle 1) is a suspend and resume contract that keeps the
  running workload and reattaches its supervisor at the new generation. The
  driver would then ask for memory snapshots.
- Substrate: no watch RPC, no labels on actors (ownership by name), templates
  never garbage-collected, no `no_new_privileges` field in a container, so
  the agent sets it itself, `Linux.Seccomp`, `ApparmorProfile` and `Sysctl` not settable
  from a template, `Aborted` on concurrent operations, wakeup probes that run
  on activation only and cannot say that an activation failed, no value of its
  own for an actor and no template value that a `viewer` cannot read, so each
  sandbox has the same agent keys and a reader of a template has them
  (Security 2), an egress with one bundle of roots for the `https` origins
  of the whole install and none for one rule, so the CA of one origin is
  trusted for each of them (Security 1),
  an API server whose Postgres pool grows with the CPUs of the host while
  the bundled Postgres takes 100 connections (`kind-up.sh` sets the pool to
  40 at most), an egress with no rule for TCP that is neither HTTP nor
  TLS, which selects the rule of a plain HTTP request by the `Host` header
  alone (Security 9), and no mark on a console line that a delete cuts
  (Operations 4).

## What to fix first

1. Agent keys that are of one sandbox and that a reader of a template does
   not get, which needs a secret value for each actor in Substrate
   (Security 2).
2. Durable lifecycle records with phases, reconciled against Substrate at
   startup and on a schedule, and fault tests that interrupt each phase,
   race a stop with a start, and recreate an actor under the same name
   (State 3, Tests 3).
