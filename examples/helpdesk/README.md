# Helpdesk example

A Python helpdesk agent inside a real OpenShell sandbox, on a Substrate
microVM actor, driven by OpenShell's gateway with the driver linked in.
OpenShell's isolation holds (Landlock, seccomp-mediated egress, a policy DNS
that answers for one host). The chat history is a Python list in process
memory, and the `turns` count in every reply is its length: each start of
the sandbox boots a new workload, so the count is 0 after a start.

`harness/scripts/gateway-test.sh` runs this workload through every lifecycle
step; [`docs/walkthrough.md`](../../docs/walkthrough.md) has the walkthrough.

## The agent

`agent.py` serves `/status`, `/chat` and `/egress?url=` on `:8080`. With
`OPENAI_BASE_URL` and `HELPDESK_MODEL` in its environment it forwards each
chat to that OpenAI-compatible endpoint; without them it answers on its own,
deterministically, so the lifecycle checks need no model. Run with an
argument it is a client for the server on loopback, which is how
`openshell sandbox exec` reaches it:

```sh
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py status
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py chat "my database is timing out"
openshell sandbox exec alice -- python3 /opt/helpdesk/agent.py egress https://example.com/
```

```
{"turns": 0, "uptime_seconds": 41.2, "model": "", "inference_base": ""}
{"reply": "turn 1: you said 'my database is timing out'", "turns": 1}
{"url": "https://example.com/", "reached": false, "error": "URLError: <urlopen error [Errno 13] Permission denied>"}
```

`uptime_seconds` counts from the start of the workload. `turns` counts the
chats of this workload. A start of the sandbox boots a new workload, so
`turns` is 0 again.

## Build

```sh
examples/helpdesk/build.sh
```

Builds `helpdesk-sandbox`, a stock Python image plus `agent.py`, pushes it
and writes its digest to `out/helpdesk.env` as `SANDBOX_IMAGE`. The image
holds no file of OpenShell, and its `USER` is not root: the driver starts the
container as root, puts the agent and `openshell-sandbox` into the
actor, and the workload runs as uid and gid 1000.
Knob: `REGISTRY` (default `localhost:5001`).

## The model, optional

```sh
examples/helpdesk/model-up.sh                 # Ollama with qwen2.5:1.5b in the atespace
WITH_MODEL=1 harness/scripts/gateway-test.sh  # the chats go to it
```

The model runs in the cluster, behind the Service `ollama` of the atespace:
a sandbox reaches it as `ollama.<atespace>.svc.cluster.local`. The sandbox
policy (`data.yaml.tmpl`) allows that one host, from python only. A member
of the supervisor pool makes the connection, and the NetworkPolicy
`supervisor-egress` (`harness/gateway/supervisor.yaml.tmpl`) lets a member
dial the pods `app: ollama` of the atespace on port 11434. A create with
the model passes
`--env OPENAI_BASE_URL=http://<host>:<port>/v1 --env HELPDESK_MODEL=<name>`.
Knobs: `ATESPACE`, `MODEL_NAME` (`qwen2.5:1.5b`), `MODEL_PORT` (`11434`).

## What's in this folder

| File | Purpose |
|---|---|
| `agent.py` | The workload, and its own client. History in a Python list. Reads `OPENAI_BASE_URL` and `HELPDESK_MODEL` from its environment. |
| `Dockerfile` | The image: a stock Python image plus the agent, with a `USER` that is not root. |
| `build.sh` | Builds the image, writes `out/helpdesk.env`. |
| `data.yaml.tmpl` | The `--policy` for `openshell sandbox create`: filesystem rules, Landlock as a hard requirement, uid 1000, one network policy for the model host from python. |
| `ollama.yaml.tmpl`, `model-up.sh` | The model endpoint in the atespace: a Deployment that pulls the model and a Service. |

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| A create fails on the pull of an image | A template names a digest the registry does not have. | `build.sh` asks the registry for every digest; do not take digests from `docker inspect`. |
| `chat` returns 502 with the model | A member of the supervisor pool cannot dial the model: `supervisor-egress` allows the pods `app: ollama` of the atespace on port 11434 only. | Keep the label and the port of `ollama.yaml.tmpl`, or change `supervisor-egress` in `harness/gateway/supervisor.yaml.tmpl`. |
| `egress` to the model host says `reached: false` | The host is not in the policy, or the binary path is not `/usr/local/bin/python3.12`. | `data.yaml.tmpl`, then a new create. |
| `egress` says `Temporary failure in name resolution` for every host | The workload's resolver is not `127.0.0.53`. | The agent writes it at the start of the container; `openshell sandbox exec <name> -- cat /etc/resolv.conf` shows it. |
| The workload exits with `Permission denied` | No `--policy`: the gateway's default Landlock rules do not cover `/opt/helpdesk`. | Pass the rendered `data.yaml.tmpl`. |
| A create fails, and the error says `the sandbox container: the child ended (<status>)` | `openshell-sandbox` ended during the start. | The lines of the container in the worker pod log. |
| A sandbox shows Error with the reason `SupervisorFailed` | The supervisor instance of the sandbox failed in its member of the pool, or no member hosts it. | `kubectl -n openshell-supervisor logs -l app=openshell-supervisor --prefix`, then `openshell sandbox stop` and `start`. |
| `model-up.sh` waits for the rollout | The Ollama pod is still pulling the model. | `kubectl -n "${ATESPACE}" get pods`; the probe passes once the model is listed. |
