# Shortcomings

What this implementation does not do, does only in the harness, or does
because OpenShell (`main` of 2026-12-03) or Substrate leaves it no other way. Each item names
the file that decides it. The last two sections say what needs a change
upstream and what to fix first here.

## What a gateway user loses

1. **Only an image built on the runtime image runs.** The sandbox container
   must carry what `runtime/README.md` lists: both OpenShell binaries,
   `python3`, `setpriv`, the launcher at its path, uid and gid 65532, `/etc`
   owned by that user, the channel directory, and a `--policy` that names the
   workload's paths and binary, because the gateway's default policy allows no
   egress and knows no `/opt` (`runtime/Dockerfile`, `src/shape.rs`,
   `examples/helpdesk/data.yaml.tmpl`).
   OpenShell's docker driver injects the sandbox binary into any image; this
   driver cannot. A stock OpenShell sandbox image passes
   `validate_sandbox_create`; its activation then fails the wakeup probe after
   30 s, because nothing in it answers `/healthz`.
2. **The workload identity is fixed.** `src/bundle.rs` writes uid and gid
   65532 into every bundle and never reads the image's `USER`. A policy
   whose `run_as_user` or `run_as_group` is another number is refused at
   validate (`request` in `src/shape.rs`), the sandbox's
   own policy and a global policy alike. The name `sandbox` passes: it is
   the one name the gateway accepts. An image with another user fails the
   sandbox's identity check inside the VM, after `create` returned Ok.
3. **The supervisor container runs the operator's runtime image.** The
   template names `images.runtime` of the configuration file for the
   supervisor and the request's image for the sandbox (`src/shape.rs`).
   Nothing checks
   that the request image's `openshell-sandbox` and the runtime image's
   `openshell-supervisor` are the same release, or that the two launchers
   are the same version. The supervisor's launcher waits 30 s for the working
   directory that the sandbox's launcher publishes and then exits, so a
   workload image built on an older runtime image ends in the gateway's
   provisioning timeout. `gateway-test.sh` checks this for the helpdesk
   image only.
4. **No GPUs, no user namespaces.** `request` in `src/shape.rs` rejects
   both. Substrate's `Control` API has no GPU field to
   map a request to.
5. **Spec fields dropped without a word:** the template's `labels`, the
   spec's `sandbox_token`, `isolation_backend`, `tty` and
   `await_main_process_attachment`. The template's `agent_socket_path` and
   `platform_config` are refused by name, as the docker driver does, and
   so are resource requests. The limits size the whole micro-VM, not a
   container.
6. **No `openshell sandbox update`, `suspend` or `resume`.** The driver
   advertises no capability beside the compute contract. Without
   `openshell.compute.update-sandbox-configuration` the gateway refuses an
   update of image, command or environment. Without
   `openshell.compute.suspend-resume` it refuses a suspend: a resume would
   restart the workload as a start does (Lifecycle 1). A record that an
   earlier driver left Suspending or Suspended needs a `stop`, which the
   gateway admits in both phases.
7. **Two egress policies, two owners.** Every actor gets the rules of the
   driver's configuration file (`egress_rules` in `src/shape.rs`), written
   at create under the name `default`. The sandbox policy's
   `network_policies` reach the supervisor only. A host the sandbox policy
   allows but `network.egress` does not name ends in a 403 from
   atenet-egress, which the workload sees as a dropped connection;
   `--env OPENAI_BASE_URL` pointing at another model host fails that way. A
   changed file reaches new actors only. An extra host is plain HTTP or TLS
   that passes through; the file has no form for another rule.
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
11. **No `host.openshell.internal`.** `src/bundle.rs` sets no
    `host_gateway_ip`, and Substrate's egress rules take DNS names only, with
    no IP address and no port, so a sandbox cannot reach a server on the
    machine that runs the CLI.

## Lifecycle

1. **A start through the gateway restarts the workload.** The gateway mints
   a new generation for every `start`; `openshell-sandbox` keeps
   its first identity in memory, checks the generation in every token and
   answers `SuspendBoundary` with Unimplemented; a dedicated supervisor has no
   takeover. The launcher therefore replaces both processes
   (`runtime/launcher.py`). Only a Substrate-side suspend keeps the
   workload's memory.
2. **A Substrate-side resume of a gateway-stopped sandbox is undone, not
   prevented.** `kubectl-ate resume`, or a connection through `kubectl-ate
   proxy actor`, which the router answers by resuming the actor, restores the
   VM; the driver reports Stopped throughout and suspends it again from the
   watch loop, within a tick plus one checkpoint (`suspend_again` in
   `src/driver.rs`). In between the supervisor retries a denied logon. A client
   that keeps connecting through the router makes the actor flap between a
   restore and a checkpoint every few seconds. An operator who wants the
   actor up has to `openshell sandbox start`.
3. **A stop cut in flight settles as Stopped.** The mark goes on before
   `SuspendActor`, so the gateway's recovery after a driver restart, a
   gateway restart or a transport error sees `PodTerminating` while the
   checkpoint runs and Stopped after it. If the RPC was lost before Substrate
   acted, the watch loop suspends the still-running actor as in item 2.
4. **`start` restores, it does not boot.** The gateway sends `resume=false`
   after a stop and expects a fresh boot. The driver restores the last
   checkpoint (`start_sandbox`), so guest state from before a stop comes back.
5. **A Substrate-side suspend parks the sandbox in Provisioning.** The driver
   reports `Ready=False (DependenciesNotReady)` so the gateway keeps the
   credentials, but the gateway admits only `delete` in that phase and has no
   deadline for it. Recovery is `kubectl-ate resume`, outside the gateway.
6. **Nothing restarts a dead supervisor or sandbox.** The supervisor's
   launcher notices a dead child only after its current poll returns, up to
   25 s later, the sandbox's within a second; both then exit, and
   `openshell-sandbox` kills the workload after its own 30 s recovery timeout.
   The container is gone, the actor stays `RUNNING`, Substrate reports it so,
   and the gateway waits in Provisioning on `SupervisorNotConnected`: 1800 s
   before the supervisor's first report, no deadline after it. The wakeup
   probes run only on an activation, so the next resume fails after 30 s
   instead; until then nothing but the worker pod log names the cause. The
   fix is `delete`.
7. **No capacity handling, one retry.** `ResumeActor` returns
   `ResourceExhausted` when no worker has room; `Aborted` comes back for a
   concurrent operation or a guard that does not match. A `stop` reads the
   actor and tries one more time after `Aborted`. The
   driver retries nothing else and does not queue. A `create` fails and the
   gateway compensates with `delete_sandbox`; a `start` fails with that
   error. The silent 180 s wait on a missing or full pool applies to the
   first create of a template only.
8. **`stop` blocks on the upload.** `SuspendActor` runs with
   synchronous durability (`src/driver.rs`, `checkpoint`), so the RPC lasts as
   long as the checkpoint of the whole guest memory takes to reach the object
   store, up to the 6 minutes of the driver's deadline for that call. The
   watch loop's suspend of a resumed actor pays the same.
9. **The first `create` of a new image shape blocks on the golden snapshot.**
   `ensure_template` in `src/driver.rs` waits for the boot, the wakeup probes
   and the checkpoint, up to `substrate.template_ready_timeout_secs`, inside the
   gateway's `CreateSandbox` call. A golden failure deletes the template
   while other creates may be polling the same name, which then see
   `NotFound`; a timeout leaves the template and its golden actor behind.
10. **Every activation waits for the probes, and the probes say little.** An
    activation completes only when the two launchers answer `/healthz`, and
    fails after 30 s if one does not. The answer means the launchers are
    polling, not that OpenShell works: the golden actor has no egress policy,
    its launchers get 403 every 5 s and never start OpenShell, and the
    qualification gates and the boundary attach run per actor after every
    restore. Nothing checks the workload itself.

## State and recovery

1. **The registry is one replica's.** The name and the stopped mark of each
   sandbox are a file under `state_dir/sandboxes`, read when the driver
   starts (`src/registry.rs`); a second replica would not see the first
   one's marks.
2. **One replica.** Bundles are files on a `ReadWriteOnce` volume plus a
   per-process map, the gateway's database is SQLite on another, the
   Deployment uses `Recreate`, and the launch Service selects every gateway
   pod (`harness/gateway/deployment.yaml.tmpl`). A second replica would answer
   204 or 403 for bundles it does not hold. Every rollout is downtime for the
   API; running sandboxes continue and their supervisors reconnect after a
   backoff, about 30 s in the runs, during which the gateway shows them
   Provisioning (`SupervisorNotConnected`). The
   gateway's state dir (`XDG_STATE_HOME`) is an emptyDir: its database and
   its credential-store key are pointed at the data volume by name
   (`gateway.toml.tmpl`), and anything else it may keep there is lost on a
   restart.
3. **Little reconciliation.** The driver drops the bundles and registry
   entries of vanished actors once, at startup, if `ate-api-server` answers then, and
   suspends a resumed actor the gateway stopped; nothing more. A lost gateway
   database leaves actors in Substrate that no one owns. A lost state
   directory leaves running sandboxes whose launchers get 204 until the next `start`
   mints a bundle, and the driver reports them under their ids, which the
   gateway adopts as their names (it takes the name from every snapshot, and
   a start waiting at that moment aborts). Ownership is
   by name: any actor of a template named `oshl-*` is reported as a sandbox
   (`driver_actors`), and the driver's token holds `editor` on the whole
   atespace, in the same process that serves the launch endpoint.
4. **The watch is a poll.** `watch_sandboxes` lists every page of the
   atespace every 2 s and diffs; cost grows with the atespace, a change
   reaches the gateway up to 2 s plus one list later, and a `ListActors` that
   keeps failing is a warning in the log and silence to the gateway.
5. **Long polls fan out.** One open connection per running sandbox, renewed
   every 20 s; every bundle write wakes every poller; the golden actor of
   every template polls too. A launcher restored in the middle of a poll can
   wait up to 25 s on the dead connection before it asks again (`fetch` in
   `launcher.py`); the lifecycle runs measured 2 to 4 s. A golden snapshot
   taken after a launcher read its name and before its poll reached the
   egress makes every sandbox of that template ask one time under the golden
   actor's name. The endpoint answers 403, the launcher reads its name
   again, and it asks again with no wait when the name changed.
6. **State directory housekeeping.** One corrupt file under `state_dir` stops
   the driver from starting, `.json.tmp` leftovers are never removed, bundle
   writes are not fsynced (registry writes are), and a bundle left by a crash
   between `DeleteActor` and `remove` keeps its live secrets until the next
   driver start reaps it (`src/launch.rs`, `src/registry.rs`,
   `delete_sandbox`, `reap_orphans`). The driver does not read the state
   directory of a driver from before `state_dir/sandboxes`: such a sandbox
   shows under its id, and a stopped one reads as a wait, until its next
   `start` writes the name. The old `.stopped` files stay.

## Security

1. **The launch hop is plain HTTP** from atenet-egress to the driver's
   Service (`egress_rules` in `src/shape.rs`), so the actor JWT and
   the bundle cross the cluster network in the clear. Closing it takes two
   changes: the driver must serve TLS on the launch endpoint (it serves only
   HTTP, `src/main.rs`), and the egress must trust an in-cluster origin, which
   it does not today: an `https` rule re-originates against the public roots
   only (`/etc/ssl/certs/ca-certificates.crt` in Substrate's agentgateway
   egress config), so a servicedns or harness-CA certificate would not verify.
   The second part is an upstream change.
2. **A bundle is a bearer secret for the sandbox's lifetime.** The endpoint
   checks the actor JWT, its uid against the bundle's, and the generation;
   there is no one-shot delivery, and the bundle stays until `delete`. The
   driver cannot tell the egress from a direct caller, so anyone who captures
   the clear-text actor JWT can fetch the supervisor's gateway token, the
   sandbox token and the boundary private key from any pod for the token's
   600 s. A token of another incarnation of the actor, the same name after a
   delete and a recreate, is refused, and the sandbox checks the bundle's uid
   claim against `/run/ate/actor-uid`. Inside the actor, any process in any
   container that can open a TCP connection to the launch host gets the same;
   the workload is kept out by OpenShell's policy, not by the driver.
3. **Bundles hold live secrets at rest.** Each file under the driver's state
   directory carries those secrets, mode 0600, unencrypted, until the sandbox
   is deleted (`src/launch.rs`, `BundleStore`).
4. **Every per-actor snapshot carries the generation's credentials.** The
   supervisor's files sit on its container's `/tmp`, a tmpfs in guest memory;
   the sandbox's key sits on the sandbox container's writable rootfs, and
   after a failed qualification gate its bootstrap stays there too. All of it
   is in every checkpoint in the object store. The golden snapshot holds none.
5. **The next generation's sandbox files wait on a shared durable dir while
   the old workload still runs.** `apply_bundle` writes `bootstrap.json`,
   `server.crt` and `server.key` under `/run/openshell/bundle` before it starts
   the new supervisor, publishes the generation once that one listens, up to
   30 s later, and the sandbox role copies and removes the files on its next
   1 s tick. Until then the previous `openshell-sandbox` and its workload run
   as the same uid in a mount namespace that holds the directory. A checkpoint
   in that window captures the files in the durable-dir tar.
6. **Both containers run as uid 65532, and the barrier is the user's.** What
   keeps the supervisor's tokens and the pending sandbox files from the
   workload is separate container filesystems, the sandbox's unlink-on-read
   and the Landlock ruleset built from the `--policy` the user passes; a
   policy that grants `/run` or `/` hands them over. The image gives `/etc` to
   that user so the launcher can rewrite `resolv.conf`; the launcher and the
   supervisor are not confined.
7. **The health ports are unauthenticated.** The two `/healthz` listeners
   (17901, 17902) answer anything atenet-router admits; they reveal only that
   a launcher is up.
8. **A removed IdP key verifies for up to five minutes.** The JWKS cache is
   fetched again after that age or on an unknown `kid`, and a cold cache during
   an IdP outage holds the verifier's lock for the 10 s HTTP timeout per
   request.
9. **The harness gateway is open.** `allow_unauthenticated_users = true`, no
   NetworkPolicy on the gateway or launch Services, the whole namespace
   labelled for API access, the CLI running with `--gateway-insecure` because
   verified TLS in this CLI needs a client certificate the harness does not
   mint, the TLS and signing keys copied into the `last-applied` annotation
   by `kubectl apply`, and `ttl_secs` omitted so session tokens never expire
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
3. **Build on the target architecture.** `runtime/build.sh` mirrors one
   platform's manifests and `gateway-up.sh` wraps a host-built glibc binary in
   an Ubuntu 24.04 image, so a host with a newer glibc yields a driver that
   does not start. No image is published.
4. **The OpenShell pin is expensive to move.** `src/bundle.rs` builds
   `BoundaryConfig` and `SandboxRuntimeDescriptor` by hand and reads the
   gateway's `SandboxLaunchAuthentication`, all against rev a043bc5bb.
5. **The paths and ports inside the actor are written twice.**
   `169.254.17.2:17777` lives in `src/layout.rs` and, as a hex pattern for
   `/proc/net/tcp`, in `launcher.py`; the health ports 17901 and 17902 and
   the mount paths in both too; the `policy-dns-transparent-tcp` capability
   is the launcher's constant. A change in one place is a 120 s wait and
   `exit 1` with no hint.
6. **The model endpoint is in the configuration.** `MODEL_HOST` goes into
   the sandbox policy and the driver's egress rules; a change re-renders both
   and reaches new actors only. `model-up.sh` installs Ollama with
   `qwen2.5:1.5b` as that endpoint, on an emptyDir.
7. **Reruns drift.** `kind-up.sh` moves the Substrate checkout and rebuilds
   `kubectl-ate` while the cluster stays on the installed revision, treats one
   existing Deployment as a finished install and never re-renders the pool;
   `gateway-up.sh` accepts any `openshell` on `PATH` whatever its version.
8. **Small fixed points.** One sandbox per actor on fixed ports; no search
   domains in the sandbox's `resolv.conf`, so workloads need fully qualified
   names; `prep-host.sh` pipes remote installers into a root shell and sets
   host sysctls.

## Operations

1. **No metrics, no health endpoint, no probe on the driver container.** A
   hung driver is not restarted; a crashed one is. Logs are the only signal.
2. **The launcher is brittle.** It reads the identity files and indexes the
   bundle JSON without guards, so a missing file or key ends the container.
   When the new supervisor never listens it exits without stopping that
   supervisor and leaves no current generation. If a newer generation arrives
   while the sandbox role is still terminating the old sandbox, the bundle
   directory it copies from is already gone. It gives `openshell-sandbox`
   10 s before SIGKILL while the sandbox gives its workload the same 10 s and
   then a forced kill and a flush, so a workload that ignores SIGTERM may
   outlive its broker and keep port 8080 from the next generation; not
   reproduced here. It reaps only its direct child.
3. **A driver restart ends the watch stream.** The gateway reopens it after
   2 s; bundles and stopped marks survive on disk.

## Tests

1. **CI runs no cluster.** `cargo test --lib` (`src/driver/sequences.rs` runs
   the driver's sequences against an in-memory Substrate, `src/fake.rs`), fmt,
   clippy, shellcheck and `py_compile`
   (`.github/workflows/ci.yml`).
2. **Untested in the unit tests:** the verifier's later fetches of the key
   set (for an unknown key after 10 s, for any key after 300 s), the
   per-actor lock, and all of `launcher.py`. The sequence tests build
   bundles through `src/bundle.rs` but read only the generation and the uid.
3. **The gateway path runs only by hand.** `harness/scripts/gateway-test.sh`
   drives two sandboxes start to finish, a resume behind a stop, a gateway
   pod restart and a worker's death included, and `harness/scripts/soak.sh`
   repeats it, but CI has no cluster, so neither runs there. Nothing
   interrupts a lifecycle step, races a stop with a start, or recreates an
   actor under the same name.
4. **26 of OpenShell's 92 conformance tests cannot run.**
   `harness/scripts/conformance.sh` runs the other 66, by hand, and skips
   the 26 of `harness/conformance/unsupported.txt`. They pass at the pins
   on amd64; arm64 is not run. The others need `host.openshell.internal`
   (What a gateway user loses, item 11): all of `network_egress` and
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
  never garbage-collected, no `no_new_privileges` field, `Linux.Seccomp`,
  `ApparmorProfile` and `Sysctl` not settable from a template, `Aborted` on
  concurrent operations, wakeup probes that run on activation only, and an
  egress that verifies an `https` origin against the public roots only, so no
  in-cluster service can sit behind an `https` rule.

## What to fix first

1. Harden the launcher: guard the reads, stop what it started before it
   exits, tolerate a vanished bundle directory, and give the sandbox longer
   than it gives the workload (Operations 2).
2. A static launcher on a digest-pinned image volume, so the
   workload image needs neither Python nor the runtime image (What a gateway
   user loses, item 1). It also needs a uid and gid strategy instead of the
   fixed 65532, and a way to point the sandbox's resolver at its relay that
   does not need a workload-owned `/etc`.
3. Durable lifecycle records with phases, reconciled against Substrate at
   startup and on a schedule, and fault tests that interrupt each phase,
   race a stop with a start, and recreate an actor under the same name
   (State 3, Tests 3).
