# Shortcomings

What this implementation does not do, does only in the harness, or does
because OpenShell (`main` of 2026-12-03) or Substrate leaves it no other way.
Each item names the file that decides it. The last two sections say what
needs a change upstream and what to fix first here.

## What a gateway user loses

1. **An image with a `USER` does not run.** The sandbox container must start
   as root: the agent needs root for the resolver file, the workload's
   directories and the drop to the workload's identity
   (`agent/src/rootphase.rs`). Substrate starts a container as the `USER` of
   its image and has no field for another one. The driver cannot read the
   user of an image, so `validate_sandbox_create` passes such an image. Its
   start then fails when the wakeup probes time out, 120 s later, and the
   error carries the agent's report: `the image must not name a USER`.
   OpenShell's own test image names a user;
   `harness/conformance/Dockerfile` is that image without the line. The image
   needs nothing else: no file of OpenShell, no Python, no user with a given
   id. It does need a `--policy` that names the workload's paths and binary,
   because the gateway's default policy allows no egress and knows no `/opt`
   (`examples/helpdesk/data.yaml.tmpl`).
2. **The workload identity is fixed.** Every launch names uid and gid 1000,
   OpenShell's default (`src/layout.rs`, `src/plan.rs`), and the driver never
   reads the users of an image. A policy whose `run_as_user` or
   `run_as_group` is another number is refused at validate (`request` in
   `src/shape.rs`), the sandbox's own policy and a global policy alike. The
   name `sandbox` passes: it is the one name the gateway accepts.
3. **The workload always works in `/sandbox`.** The agent makes that
   directory for the workload, and the supervisor gets it as the working
   directory (`src/plan.rs`). The image's `WORKDIR` is not used.
4. **Two OpenShell images that nothing compares.** The supervisor container
   runs `images.supervisor`, and the sandbox container gets
   `openshell-sandbox` from `images.sandbox` (`src/shape.rs`). Nothing checks
   that the two are one release, or the release that the driver is built
   against. `gateway-up.sh` mirrors both from one tag.
5. **No GPUs, no user namespaces.** `request` in `src/shape.rs` rejects
   both. Substrate's `Control` API has no GPU field to
   map a request to.
6. **Spec fields dropped without a word:** the template's `labels` and the
   spec's `sandbox_token` and `isolation_backend`. The template's
   `agent_socket_path` and `platform_config` are refused by name, as the
   docker driver does, and so are resource requests. The limits size the
   whole micro-VM, not a container.
7. **No sandbox update, and no `openshell sandbox suspend` or `resume`.**
   The driver advertises no capability beside the compute contract. Without
   `openshell.compute.update-sandbox-configuration` the gateway refuses an
   update of image, command or environment (its `UpdateSandbox` RPC; the CLI
   at the pin has no command for it). Without
   `openshell.compute.suspend-resume` it refuses a suspend: a resume would
   restart the workload as a start does (Lifecycle 1). A record that an
   earlier driver left Suspending or Suspended needs a `stop`, which the
   gateway admits in both phases.
8. **Two egress policies, two owners.** Every actor gets the rules of the
   driver's configuration file (`egress_rules` in `src/shape.rs`), written
   at create under the name `default`. The sandbox policy's
   `network_policies` reach the supervisor only. A host the sandbox policy
   allows but `network.egress` does not name ends in a 403 from
   atenet-egress, which the workload sees as a dropped connection;
   `--env OPENAI_BASE_URL` pointing at another model host fails that way. A
   changed file reaches new actors only. An extra host is plain HTTP or TLS
   that passes through; the file has no form for another rule.
9. **One atespace for every workspace.** `ensure_workspace` creates one
   configured atespace and `delete_workspace` does nothing, because the trait
   carries workspace identity only on create. Gateway workspaces give no
   isolation on the Substrate side, and two gateways on one atespace see each
   other's actors in every list and watch.
10. **`authenticate_sandbox` is unimplemented** and
    `supports_sandbox_authentication` is false, so the gateway's compute-driver
    sandbox bootstrap authenticator stays off. `rootfs_tar_staging_dir` is
    empty, so the gateway's rootfs-tar path is off too.
11. **No ingress but the gateway's.** The workload is reached with `openshell
    sandbox exec` and `connect` over the supervisor's SSH relay, and
    `openshell forward start <port>` uses the same relay. Substrate's router
    cannot reach it: the sandbox's network broker refuses `accept(2)` from a
    non-loopback peer, and the gateway's loopback service endpoint, which
    would publish a port, is not wired up.
12. **No `host.openshell.internal`.** `src/plan.rs` sets no
    `host_gateway_ip`, and Substrate's egress rules name a host by DNS name
    only, never by IP address, so a sandbox cannot reach a server on the
    machine that runs the CLI.

## Lifecycle

1. **A start through the gateway restarts the workload.** The gateway mints
   a new generation for every `start`; `openshell-sandbox` keeps
   its first identity in memory, checks the generation in every token and
   answers `SuspendBoundary` with Unimplemented; a dedicated supervisor has no
   takeover. The agents therefore replace both processes at each start
   (`agent/src/run.rs`). Only a Substrate-side suspend keeps the
   workload's memory.
2. **Each create is a cold boot.** The template has no golden snapshot
   (`src/shape.rs`): one would give every actor of the template the memory of
   one agent. A create boots a micro-VM and starts both
   OpenShell processes. The harness runs show `Ready` about two seconds after
   the create.
3. **A start of an actor that runs costs a checkpoint and a restore, and can
   lose the worker.** The agents take a launch at a wakeup only, so the driver
   suspends a `RUNNING` actor before it resumes it (`src/lifecycle.rs`). That
   is the case after a create or a start whose answer the gateway lost, after
   a Substrate-side resume of a stopped sandbox, and for a `start` after the
   workload's main process ended (item 8). The suspend frees the worker. When
   another actor takes it in a full pool, the resume fails with
   `ResourceExhausted`, and the sandbox that ran is Stopped.
4. **A Substrate-side resume of a gateway-stopped sandbox is undone, not
   prevented.** `kubectl-ate resume`, or a connection through `kubectl-ate
   proxy actor`, which the router answers by resuming the actor, restores the
   VM; the driver reports Stopped throughout and suspends it again from the
   watch loop, within a tick plus one checkpoint (`suspend_again` in
   `src/driver.rs`). In between the supervisor retries a denied logon. A client
   that keeps connecting through the router makes the actor flap between a
   restore and a checkpoint every few seconds. An operator who wants the
   actor up has to `openshell sandbox start`.
5. **A stop cut in flight settles as Stopped.** The mark goes on before
   `SuspendActor`, so the gateway's recovery after a driver restart, a
   gateway restart or a transport error sees `PodTerminating` while the
   checkpoint runs and Stopped after it. If the RPC was lost before Substrate
   acted, the watch loop suspends the still-running actor as in item 4.
6. **`start` restores, it does not boot.** The gateway sends `resume=false`
   after a stop and expects a fresh boot. The driver restores the last
   checkpoint (`start_sandbox`), so guest state from before a stop comes
   back: the files that the workload wrote, and the two agents. The OpenShell
   processes and the workload are new.
7. **A Substrate-side suspend parks the sandbox in Provisioning.** The driver
   reports `Ready=False (DependenciesNotReady)` so the gateway keeps the
   credentials, but the gateway admits only `delete` in that phase and has no
   deadline for it. Recovery is `kubectl-ate resume`, outside the gateway.
8. **A dead supervisor or sandbox is reported, not restarted.** When the
   child of a container ends, its agent tells the driver, and the watch shows
   the sandbox as Error with the agent's text (`agent/src/run.rs`,
   `src/conditions.rs`). Nothing starts a child again before the next start:
   `stop`, then `start`. A Substrate-side resume of such an actor fails at
   the probe timeout, because its container runs no generation. The report is
   in the driver's memory: after a driver restart the sandbox shows Ready
   until the agent repeats the report, 30 s later at most. The end of the
   workload's main process is OpenShell's own report: the supervisor tells
   the gateway, which shows Error (`MainProcessFailed`) in a few seconds, and
   both OpenShell processes stay. The recovery is the same.
9. **One start is one try, and a failed one takes the whole probe timeout.**
   When a child ends during a start (a failed qualification gate, a
   supervisor that does not reach its listener), the agent reports it and the
   driver hands out nothing more for that start (`src/tickets.rs`). The driver
   cannot end `ResumeActor` early, so the start fails when the wakeup probes
   time out, 120 s after the activation began (`PROBE_TIMEOUT_SECS` in
   `src/shape.rs`). The error carries the report. Two failures give no
   report. A supervisor that neither ends nor listens: the agent waits for
   its address with no deadline. And a root phase that fails as root: the
   agent ends, with its reason in the worker pod log only
   (`agent/src/run.rs`).
10. **No capacity handling, one retry.** `ResumeActor` returns
    `ResourceExhausted` when no worker has room; `Aborted` comes back for a
    concurrent operation or a guard that does not match. A `stop` reads the
    actor and tries one more time after `Aborted`. The
    driver retries nothing else and does not queue. A `create` fails and the
    gateway compensates with `delete_sandbox`; a `start` fails with that
    error, and the sandbox stays Stopped.
11. **`stop` blocks on the upload.** `SuspendActor` runs with
    synchronous durability (`src/driver.rs`, `checkpoint`), so the RPC lasts as
    long as the checkpoint of the whole guest memory takes to reach the object
    store, up to the 6 minutes of the driver's deadline for that call. The
    watch loop's suspend of a resumed actor and the start of an actor that
    runs (item 3) pay the same.
12. **The probes say that the launch started, not that it works.** An
    activation completes when the supervisor listens on the boundary address
    and `openshell-sandbox` is started, both on the launch that the driver
    holds. The qualification gates, the boundary attach and the start of the
    workload come after it; a failure there is a report (item 8). Nothing
    checks the workload itself.
13. **A failed start can leave the actor `RESUMING` behind a Stopped
    sandbox.** When `ResumeActor` fails with `Unavailable` from the node, or
    at the driver's deadline of 6 minutes, Substrate keeps the actor
    `RESUMING` on its worker. The driver puts the stopped mark back, and the
    gateway shows Stopped. The watch loop suspends only an actor that runs
    (`hold` in `src/lifecycle.rs`), and Substrate refuses the suspend of a
    `stop` (`FailedPrecondition`). So the actor holds its worker until the
    next `start` or `delete`.
14. **A start that the gateway's connection drops leaves the stopped mark
    cleared.** The mark goes back only when the start returns an error
    (`start_sandbox` in `src/driver.rs`). After a dropped call the actor can
    be `SUSPENDED` with no mark, which the driver reports as a wait (item 7).
    Known from the code only: when the drop comes after the supervisor's
    agent took its part and before the sandbox's agent asked, the sandbox's
    agent keeps the launch of the last start beside the new supervisor. A
    `stop` and a `start` repair it.
15. **A gateway start during a Substrate-side wakeup can fail.** Known from
    the code only. Substrate resumes a stopped actor, the supervisor's agent
    asks while no start is under way and gets `keep`, and the gateway's
    `start` then puts its launch. The sandbox's agent gets `wait` and stops
    its child, the supervisor's agent does not ask again, and the activation
    fails at the probe timeout.

## State and recovery

1. **The registry is one replica's.** The name, the stopped mark and the
   generation of each sandbox are a file under `state_dir/sandboxes`, read
   when the driver starts (`src/registry.rs`); a second replica would not see
   the first one's marks.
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
   vanished actors once, at startup, if `ate-api-server` answers then, and
   suspends a resumed actor the gateway stopped; nothing more. A lost gateway
   database leaves actors in Substrate that no one owns. A lost state
   directory leaves running sandboxes that the driver reports under their
   ids, which the gateway adopts as their names (it takes the name from every
   snapshot, and a start waiting at that moment aborts); their agents get 404
   at a Substrate-side resume until the next `start`. Ownership is
   by name: any actor of a template named `oshl-*` is reported as a sandbox
   (`driver_actors`), and the driver's token holds `editor` on the whole
   atespace, in the same process that serves the endpoint of the agents.
4. **The watch is a poll.** `watch_sandboxes` lists every page of the
   atespace every 2 s and diffs; cost grows with the atespace, a change
   reaches the gateway up to 2 s plus one list later, and a `ListActors` that
   keeps failing is a warning in the log and silence to the gateway.
5. **A wakeup needs the driver, the egress and the IdP.** Each agent's
   question goes through atenet-egress with a token that the driver checks
   against the IdP's keys. While one of the three is down, no activation of a
   sandbox completes: a create and a start fail at the probe timeout, and so
   does a Substrate-side resume.
6. **State directory housekeeping.** One corrupt file under `state_dir` stops
   the driver from starting, and `.json.tmp` leftovers are never removed
   (`src/registry.rs`). The driver does not read the state
   directory of a driver from before `state_dir/sandboxes`: such a sandbox
   shows under its id, and a stopped one reads as a wait, until its next
   `start` writes the name. The old `.stopped` files stay.
7. **A sandbox keeps the agent of its create.** A sandbox keeps its template,
   and with it the agent image and the arguments of its agents. After a
   driver change that changes the wire version (`VERSION` in
   `wire/src/lib.rs`), the agents of an older sandbox and the driver do not
   read each other. The driver answers 400, and the start fails with the
   report `the agent's request: the message has version <n> and this side has
   version <m>`. An agent from before wire version 6 sends no box that names
   its actor: it gets 403 and makes no report, so its start fails at the
   probe timeout, and the driver's log has `request in no box of an agent`.
   Delete such a sandbox and create it again.

## Security

1. **The hop to the driver is plain HTTP** from atenet-egress to the driver's
   Service (`egress_rules` in `src/shape.rs`), so the actor JWT crosses the
   cluster network in the clear. The requests and the replies do not: a
   request is in a box from the key of the agent's container, and a reply is
   in a box for a key of its question (`wire/src/lib.rs`). A reader of the hop
   can use the token for its 600 s, from any pod. Without the key of a
   container (item 2) it can make no request: the driver refuses a body that
   is in no box of an agent or names no actor, and changes nothing. It can
   send a request of that actor again. A question that it sends again gets a
   reply that only the key of that question opens; during a start it can make
   the driver's line `part of a launch handed out again`. A report that it
   sends again counts as a new report. With no start under way, the sandbox
   shows as Error until the next start. A start that is under way fails when
   the report names no generation.
   One who can change the traffic of the hop can also put the token of
   another actor on a request. The driver refuses it, because the box names
   the uid of its actor, and the driver reads that uid before the rest of the
   box. No one on the hop can make a reply. Closing the rest
   takes two changes: the driver must serve TLS on the
   endpoint (it serves only HTTP, `src/main.rs`), and the egress must trust an
   in-cluster origin, which it does not today: an `https` rule re-originates
   against the public roots only
   (`/etc/ssl/certs/ca-certificates.crt` in Substrate's agentgateway egress
   config), so a servicedns or harness-CA certificate would not verify. The
   second part is an upstream change.
2. **A template holds the keys of its agents.** The driver makes a key for
   each container from its own key (`src/keys.rs`) and puts it in the
   environment of that container. A template is shared, and Substrate gives an
   actor no value of its own, so the two keys are the same in each sandbox of
   the driver. A key alone opens no reply and makes none: each reply is in a
   box for a key of its question, which only the one that asks has. A holder
   of a key that also has the token of an actor can do what the agent of that
   container does. During a start it can ask for the part of that container
   and open the reply. It can say that the container runs the launch, and the
   driver's check at the end of a start (`Start::taken`) then passes for a
   container that did not take it. It can send a false report, which shows
   the sandbox as Error. When the agent asks for the same part, the driver
   writes `part of a launch handed out again`, or `agent refused` after a
   report. With a question key of mixed order it learns a few bits of the
   driver's key and no more: the driver refuses only a key of low order
   (`wire/src/lib.rs`). On the hop it can read the requests of the agents,
   and one that changes the traffic there can put a
   question of its own in the place of an agent's: the agent then starts its
   child again, or gets no answer that it takes. It makes no reply, and no
   agent takes the part of another actor or of the other container. It has
   the token as a reader of the hop (item 1), or as a workload whose policy
   names the
   driver's host: the supervisor then carries its request to the egress, which
   puts the actor's token on it. The driver does not refuse such a policy. The
   holders of a key are each one with the `viewer` role on the atespace
   (`GetActorTemplate`), Substrate's store, the worker nodes, and each
   snapshot (item 3). In the actor the key is in the environment of process 1
   of its container. The agent does not give it to its child, no other
   process of its user reads the environment or the memory of the agent
   (item 4), and the supervisor's key is in another container. A caller with
   the token and no key gets 403, and the driver writes `request in no box of
   an agent`. The helpdesk policy has no rule for the driver's host, and the
   connection fails with `EACCES`.
3. **Every per-actor snapshot carries the generation's credentials and the
   keys of both agents.** The supervisor's files sit on its container's
   `/tmp`, a tmpfs in guest memory; the TLS key of the boundary sits on the
   sandbox container's writable rootfs; each agent's key is in its memory. All
   of it is in every checkpoint in the object store. A template holds the
   keys of the agents (item 2) and no credential of a sandbox.
4. **In the sandbox container the agent and the workload are one uid.** After
   its root phase the agent is uid 1000 with no capability, as the workload
   is. What keeps the workload from the agent, from `openshell-sandbox` and
   from the files in `/.openshell/channel/sandbox` is OpenShell's confinement
   of the workload: the Landlock ruleset built from the `--policy` the user
   passes, seccomp, and the brokered network. Under the helpdesk policy the
   workload reads no environment, memory or descriptor of either process, and
   neither that directory nor `/run/ate/actor-uid`. The kernel refuses the
   read of the agent's environment and memory for one more reason: after its
   root phase the agent sets itself not dumpable (`PR_SET_DUMPABLE`), in both
   containers. A policy that grants `/.openshell` or `/` hands those files
   over.
   OpenShell refuses a signal of the workload to `openshell-sandbox` and
   delivers one to the agent, where the kernel drops it: the agent is process
   1 of its container and has no signal handler. A handler would let the
   workload drive the agent. The supervisor's tokens are in another container.
   The agent and the supervisor are not confined.
5. **The probe ports are unauthenticated.** The two `/healthz` listeners
   (17901, 17902) answer anything atenet-router admits, and a process in the
   actor that can connect to them. The workload cannot under the helpdesk
   policy (`EACCES`). A request makes the agent ask the driver one time, and
   gets 200 only when the driver's `keep` comes while it waits. The listener
   serves one connection at a time, and a client that sends nothing holds it
   for 2 s (`agent/src/probe.rs`).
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
   labelled for API access, the CLI running with `--gateway-insecure` because
   verified TLS in this CLI needs a client certificate the harness does not
   mint, the TLS and signing keys and the driver's key copied into the
   `last-applied` annotation by `kubectl apply`, and `ttl_secs` omitted so
   session tokens never expire
   (`harness/gateway/gateway.toml.tmpl`, `gateway-up.sh`). The last one
   matters: with expiring tokens, a Substrate-side suspend longer than the TTL
   ends in a locked-out supervisor and a sandbox only `delete` can clear.

## Harness and portability

1. **kind only.** `kind-up.sh` makes a single-node cluster with rustfs. GKE
   and multi-node clusters are untested in this version.
2. **Two sandboxes at a time.** The pool has two workers of two cores unless
   `POOL_REPLICAS` asks `kind-up.sh` for more, and the default size is two
   cores (`harness/manifests`, `harness/gateway/driver.toml.tmpl`). The soak
   runs are sequential; there is no load test.
3. **Build on the target architecture.** `gateway-up.sh` mirrors one
   platform's manifests of OpenShell's images, builds the agent image for the
   host's architecture, and wraps a host-built glibc binary of the driver in
   an Ubuntu 24.04 image, so a host with a newer glibc yields a driver that
   does not start. No image is published.
4. **The OpenShell pin is expensive to move.** `src/plan.rs` builds
   `BoundaryConfig` and `SandboxRuntimeDescriptor` by hand and reads the
   gateway's `SandboxLaunchAuthentication`, all against rev a043bc5bb.
5. **The model endpoint is in the configuration.** `MODEL_HOST` goes into
   the sandbox policy and the driver's egress rules; a change re-renders both
   and reaches new actors only. `model-up.sh` installs Ollama with
   `qwen2.5:1.5b` as that endpoint, on an emptyDir.
6. **Reruns drift.** `kind-up.sh` moves the Substrate checkout and rebuilds
   `kubectl-ate` while the cluster stays on the installed revision, treats one
   existing Deployment as a finished install and never re-renders the pool.
7. **Small fixed points.** One sandbox per actor on fixed ports; no search
   domains in the sandbox's `resolv.conf`, so workloads need fully qualified
   names; `prep-host.sh` pipes remote installers into a root shell and sets
   host sysctls.

## Operations

1. **No metrics, no health endpoint, no probe on the driver container.** A
   hung driver is not restarted; a crashed one is. Logs are the only signal.
2. **The agent is small on purpose.** It keeps one child, restarts nothing,
   and has no metrics and no log level. It gives a child 10 s between SIGTERM
   and SIGKILL (`STOP_GRACE_SECS` in `src/layout.rs`). At each end of a
   child, a stop or the child's own, it ends each other process of its
   container, so nothing of a generation stays. It has no signal handler
   (Security 4), so SIGTERM does not end it; how long a graceful stop of its
   container then takes is not measured. It asks the driver over plain HTTP
   with fixed limits: 3 s to connect, 10 s for each read or write, and
   4 MiB for an answer (`agent/src/http.rs`). The driver reads the body of a
   request only after it accepted the token, 64 KiB at most and for 10 s at
   most (`src/endpoint.rs`).
3. **A driver restart ends the watch stream.** The gateway reopens it after
   2 s; names, stopped marks and generations survive on disk, and a start in
   flight is lost.

## Tests

1. **CI runs no cluster.** `cargo test --workspace --lib`
   (`src/driver/sequences.rs` runs the driver's sequences against an
   in-memory Substrate, `src/fake.rs`, and one test of `src/endpoint.rs`
   builds the agent and runs it against the endpoint), the agent's own tests,
   fmt, clippy, shellcheck and `py_compile` (`.github/workflows/ci.yml`).
2. **Untested in the repository:** the verifier's later fetches of the key
   set (for an unknown key after 10 s, for any key after 300 s), the
   per-actor lock, and the agent as process 1 of a real container: the drop
   of the root phase, which needs root, the collection of processes that
   lost their parent, and the end of the processes that a child leaves.
3. **The gateway path runs only by hand.** `harness/scripts/gateway-test.sh`
   drives two sandboxes start to finish, a resume behind a stop, a gateway
   pod restart and a worker's death included, and `harness/scripts/soak.sh`
   repeats it, but CI has no cluster, so neither runs there. Nothing
   interrupts a lifecycle step, races a stop with a start, or recreates an
   actor under the same name. No cluster test makes a start fail inside the
   actor. No script repeats the checks of what a workload reads, signals and
   reaches inside the actor (Security 2, 4 and 5): they ran by hand at the
   pins.
4. **26 of OpenShell's 92 conformance tests cannot run.**
   `harness/scripts/conformance.sh` runs the other 66, by hand, and skips
   the 26 of `harness/conformance/unsupported.txt`. They pass at the pins
   on amd64 and on arm64. The others need `host.openshell.internal`
   (What a gateway user loses, item 12): all of `network_egress` and
   `network_l7`, 7 of `credential_gating` and 3 of `provider_credentials`.

## What needs a change upstream

- OpenShell: a new generation per `start` and `resume`, `SuspendBoundary`
  unimplemented, a supervisor takeover that the sandbox's verifier accepts
  only for the runtime generation it started with (`sandbox_auth.rs`), so no
  supervisor can attach to a running sandbox after a resume; no deadline for
  Provisioning after Ready and no `stop` or `start` from it; Stopped and
  Suspended phases that reject every sandbox token. What would close the
  memory gap is a suspend and resume contract that keeps the running workload
  and reattaches its supervisor at the new generation.
- Substrate: no watch RPC, no labels on actors (ownership by name), templates
  never garbage-collected, no `no_new_privileges` field and no user field in a
  container, so the agent drops privileges itself and an image with a `USER`
  cannot run, `Linux.Seccomp`, `ApparmorProfile` and `Sysctl` not settable
  from a template, `Aborted` on concurrent operations, wakeup probes that run
  on activation only and cannot say that an activation failed, no value of its
  own for an actor and no template value that a `viewer` cannot read, so each
  sandbox has the same agent keys and a reader of a template has them
  (Security 2), and an egress that verifies an `https` origin against the
  public roots only, so no in-cluster service can sit behind an `https` rule.

## What to fix first

1. A way to run an image with a `USER`, which needs a user field in
   Substrate's container (What a gateway user loses, item 1).
2. TLS on the hop from the egress to the driver, which needs an egress that
   trusts an in-cluster origin (Security 1).
3. Agent keys that are of one sandbox and that a reader of a template does
   not get, which needs a secret value for each actor in Substrate
   (Security 2).
4. A failed start that ends when the agent reports it, in place of the wait
   for the probe timeout (Lifecycle 9).
5. Durable lifecycle records with phases, reconciled against Substrate at
   startup and on a schedule, and fault tests that interrupt each phase,
   race a stop with a start, and recreate an actor under the same name
   (State 3, Tests 3).
