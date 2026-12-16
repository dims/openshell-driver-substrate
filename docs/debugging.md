# Debugging

This page says where the output of each part is, and what a failure
means. Each step that it names is a step of
[the walkthrough](walkthrough.md).

## Where the output is

The name of an actor is the id of its sandbox. The `openshell` line needs
the port-forward and the two variables of step 3:

```sh
ATESPACE=ate-openshell-microvm
id=$(openshell sandbox get alice -o json | grep -v 'TLS certificate verification' | jq -r .id)
kubectl-ate logs actor "$id" -a "$ATESPACE"            # the agent, its relay and openshell-sandbox
kubectl -n "$ATESPACE" logs deploy/openshell-gateway   # the gateway and the driver
kubectl -n openshell-supervisor logs -l app=openshell-supervisor --prefix --tail=-1   # the members, with their instances
kubectl -n openshell-supervisor logs -l app=openshell-front --prefix --tail=-1        # the fronts
kubectl -n "$ATESPACE" exec deploy/openshell-gateway -c gateway -- cat "/var/lib/openshell-driver/sandboxes/$id.json"   # the record
kubectl-ate get actors -a "$ATESPACE"; kubectl-ate get workers
kubectl-ate get egress-policy "$id" -a "$ATESPACE" -o json
```

The agent writes its lines as `agent:`, and its relay as `agent: relay:`. A
front writes one line for each event: `t=<seconds> event=<name> key=value`.
The record has the launch of the boot and the cause. `kind-up.sh`,
`soak.sh`, `conformance.sh` and `rerun-all.sh` write logs to `$WORK/logs`,
and the builds of `gateway-up.sh` to `$WORK/gateway`. Each other script
writes to the terminal only.

## A boot that does not get Ready

| Part | Lines | Meaning |
|---|---|---|
| The agent | `the lookup of <host> at <resolver>`, `the request to <host>:<port>`, `<host>:<port> answered <status>` | The question for the manifest failed. The agent asks again after 1 s, and stops after a `409` |
| The agent | `generation <id>: process <pid>`, then `the child ended (<status>)` | `openshell-sandbox` started and then ended, for example at a check of its `qualify_runtime()`. Its own lines come before |
| The driver | `agent request with a token that is refused`, `request in no box of an agent`, `request of an agent of another actor` | The driver refused the question of an agent |
| The driver | `launch`, `launch result`, `manifest of a launch handed out` | The launch of a boot, and the answer to its agent |
| The driver | A start error: `the supervisor pool did not take the sandbox: <cause>`, or `actor <name> runs, and its agent did not take the launch of this start` | The pool refused the registration, or no agent asked for the launch |
| The relay | `relay: c<n> upstream failed in dns`, `tcp` or `tls` | The relay did not reach a front through the egress |
| The front | `event=refused` with `reason=<reason>` | A connection got no member. The next table has the reasons |
| The front | `event=tls_failed` with `cause=<text>` | The TLS handshake of a relay with the front failed |
| The member | No line `gateway accepted the supervisor host` | The member has no session with the gateway. The gateway log has the error of its write to the Secret of the supervisor token |

| `reason` | Meaning |
|---|---|
| `bad_preface` | The bytes after the handshake are not OpenShell's routing preface |
| `limit`, `deadline` | The front has too many handshakes or opens in progress (`scope=` says which limit), or the open did not end in the time of `--open-deadline-ms` (`step=` names the step) |
| `admit_403:<reason>`, `admit_error` | The driver refused the route for this certificate and says why, or gave no answer that the front can use |
| `dial_error` | The front did not reach the member at the address of the driver's answer |
| `member_port` | That address has another port than `--member-port`, so the front does not dial it |
| `member_unknown`, `member_error` | The member does not have the route, or gave no reply that the front can read |
| `redirect_denied` | A member named another member for the route, and the driver did not name that address, or the front dialed two members already |
| `retired`, `term`, `shutdown` | The driver called the route gone, the driver named a greater epoch for the route, or the front shuts down |
| `client_error` | The front could not write its accept to the client |

## The supervisor of a sandbox

The supervisor of a sandbox is an instance in a member, so its lines are
in the log of that member. The driver reads the state of each instance one
time each second.

| What the gateway shows | Why |
|---|---|
| Error, `WorkspaceValidationFailed` | The workload cannot use the working directory of the image |
| Error, `SupervisorFailed`, with the text `the supervisor of the sandbox failed` | The instance failed. The log of its member has the text of the failure |
| Error, `SupervisorFailed`, with the text `the supervisor pool does not host the sandbox` | No member had the instance for 30 s |
| Error, `NoChild` | `openshell-sandbox` ended or did not start, and the agent reported it |
| Error, `NoLaunch` | The actor runs with no launch of its boot. Stop the sandbox, then start it |
| The event `InstanceExited` | The instance exited. The driver changes no record |

After a failed instance the driver withdraws the route and suspends the
actor ([Lifecycle 4](shortcomings.md#lifecycle) has the exception).
Nothing starts the instance again: stop the sandbox, then start it. The
actor of a sandbox whose main process ended runs on, and holds its worker
until a stop or a delete ([Lifecycle 13](shortcomings.md#lifecycle)).
OpenShell refuses an `exec` in such a sandbox.

## DNS

The workload asks `127.0.0.53`. The agent writes that address to
`/etc/resolv.conf` at each start of the container: check it with
`openshell sandbox exec alice -- cat /etc/resolv.conf`. The agent asks
Substrate's resolver at `169.254.17.1` for the driver and for the front.
A failure shows as `the lookup of <host>` or `upstream failed in dns`.
The NetworkPolicy `supervisor-egress` lets a member ask the DNS of the cluster.

## The gates of the scripts

| Message after `FAILED:` | What to do |
|---|---|
| `the kind node has no egress` | Open the host firewall (step 0) |
| `this checkout is <commit>: kind delete cluster to reinstall` | Delete the cluster and the registry, as the teardown of step 4 does. Then run steps 1 to 3 again: the images of step 2 were in that registry |
| `no image for a sandbox that names none` | Run `examples/helpdesk/build.sh` or `harness/conformance/build.sh` |
| `OPENSHELL_VERSION=<value> is not the commit <commit> that Cargo.toml pins` | Leave `OPENSHELL_VERSION` unset |
| `the gateway's default image is not <image>` | Run `gateway-up.sh` after `harness/conformance/build.sh` |
| `a sandbox does not reach this host as host.openshell.internal` | Add the third firewall rule of step 0 |
| `the <CA> in <file> ends within two days` | Delete the cluster, `$WORK/gateway/pki` and `$WORK/egress-roots`. Then run steps 1 and 3 |
