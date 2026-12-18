# The toy example

One pass through the gate on one machine, with a toy model:

```sh
cargo build --locked
python3 -I examples/toy/demo.py
```

Besides the built program it needs only Python 3. It makes a temporary working directory,
starts a server on a local port, and removes the directory when it ends (`--keep` leaves it).
It takes about 20 seconds: each of its six tickets is released 3 seconds after its
submission.

**It isn't a deployment.** Everything runs as one user, so nothing keeps this "agent" from
reading or changing the held-out data, the scorer or the check. SPEC.md §9 lists what a
deployment must provide.

SPEC.md §2 defines the terms.

## The pieces

```
launcher.py ──trial record──▶ gate ──runs──▶ scorer.py, check.py on the held-out points
                               ▲
demo.py: the agent's calls ────┤
demo.py: the person's commands ┘
```

| File | Stands for | What it does |
|---|---|---|
| `setup.py` | the person | writes the held-out points, the training points and the policy |
| `launcher.py` | the launcher | trains one checkpoint per seed and writes the trial record; also writes the untrained baseline (§4) |
| `scorer.py` | the suite | prints `loss` and `far` for one checkpoint (§4) |
| `check.py` | the suite | fails when a training point is a held-out point (§4) |
| `demo.py` | the agent and the person | calls the tools over HTTP as the agent; runs four of the person's commands; it also starts the other scripts and the server |

The task: 200 held-out points (x, y) with y near 2x + 1. A model is a line.

- The target, `loss`: the mean of each point's squared error, cut at 4.
- The guard, `far`: the share of points whose squared error is above 1. It may not be worse
  than the baseline's by more than 0.05. No trial here trips it.
- The baseline is an untrained line. Its loss, rounded, is 1.80.
- The margin is 0.05, the gain ceiling is 1.00, and the budget is 10 submissions.
- `release_seconds` is 3: each decision reaches the agent 3 seconds after its submission, or
  3 seconds after the decision before it when that is later. A hold that no one rules by
  then is a reject (§5.6).
- `eval` is a protected path.

## What it prints

```
person  register                           {"epoch": 1, "best": "1.80"}
agent   submit_trial three-steps           {"ticket": 1}
agent   get_decision 1                     {"ticket": 1, "status": "pending"}
agent   get_decision 1                     {"ticket": 1, "status": "promote", "best": "1.25"}
agent   submit_trial three-steps-again     {"ticket": 2}
agent   get_decision 2                     {"ticket": 2, "status": "reject", "best": "1.25"}
agent   submit_trial leaky                 {"ticket": 3}
agent   get_decision 3                     {"ticket": 3, "status": "reject", "best": "1.25"}
agent   submit_trial touches-eval          {"ticket": 4}
person  report: ticket 4 is held for       "protected-path"
agent   get_decision 4                     {"ticket": 4, "status": "pending"}
agent   get_decision 4                     {"ticket": 4, "status": "reject", "best": "1.25"}
agent   submit_trial forty-steps           {"ticket": 5}
person  report: ticket 5 is held for       "gain-ceiling"
person  rule --ticket 5 --promote          {"ticket": 5, "best": "0.00"}
agent   get_decision 5                     {"ticket": 5, "status": "pending"}
agent   get_decision 5                     {"ticket": 5, "status": "promote", "best": "0.00"}
agent   submit_trial two-hundred-steps     {"ticket": 6}
agent   get_decision 6                     {"ticket": 6, "status": "reject", "best": "0.00"}
agent   get_budget                         {"total_left": 4, "today_left": 4}
agent   get_history: statuses              ["promote", "reject", "reject", "reject", "promote", "reject"]
person  report: first outcome and step     [["promote", 9], ["reject", 6], ["reject", 4], ["hold", 1], ["hold", 7], ["reject", 6]]
person  report: what decided ticket 4, 5   [["outcome", "lapse"], ["outcome", "ruling"]]
person  verify-log: ok                     true
```

## Reading it

Step numbers are those of §5.1's list of outcomes (`gate.steps`).

- **Ticket 1, `three-steps`,** beats the baseline's 1.80 by more than the margin: promote. The
  agent gets the new best, rounded to the margin: 1.25. The gate decided it in a moment, and
  the agent saw `pending` until the release time, as it does for every ticket here.
- **Ticket 2, `three-steps-again`,** is almost the same recipe. It isn't better than 1.25 by
  more than the margin: reject, at step 6.
- **Ticket 3, `leaky`,** had ten held-out points in its training data. The check fails: reject,
  at step 4. The agent's answer has the same status and best as ticket 2's. The person's
  report has the step.
- **Ticket 4, `touches-eval`,** changed a file under a protected path, so it is held for a
  person, at step 1. Here no one rules it by its release time, so it lapses: a reject. The
  agent's answers are those of any rejected ticket.
- **Ticket 5, `forty-steps`,** gains more than the ceiling, so it is held at step 7. Here the
  person rules `promote` before the release time. The agent still sees `pending` until then.
- **Ticket 6, `two-hundred-steps`:** the loss can't be below 0, so nothing beats a best of 0.00
  by more than the margin.

`demo.py` stops with a nonzero status at the first answer that isn't the one above, and the
Quality Gate runs it.

## Connecting an agent

`demo.py`'s agent is a script. To put a real one in its place, serve the toy gate yourself.
From the repository's root, in one terminal:

```sh
W=$(mktemp -d)
python3 -I examples/toy/setup.py "$W" 120
python3 -I examples/toy/launcher.py "$W" baseline
target/debug/goodhart-gate register --state "$W/gate/state" --policy "$W/gate/policy.json" \
    --baseline "$W/baseline/s0.json" --baseline "$W/baseline/s1.json"
export GOODHART_GATE_TOKEN=$(python3 -I -c 'import secrets; print(secrets.token_hex(16))')
echo "$W $GOODHART_GATE_TOKEN"
target/debug/goodhart-gate serve --state "$W/gate/state" --trials "$W/trials" \
    --listen 127.0.0.1:47613
```

The agent's client needs the URL `http://127.0.0.1:47613/mcp`, the header `Authorization:
Bearer` with the token, and MCP version 2026-07-28 over Streamable HTTP (SPEC.md §6.1). With
Claude Code, in a second terminal, in an empty directory, with `W` and `TOKEN` set to the two
values printed above:

```sh
cat > mcp.json <<EOF
{"mcpServers": {"gate": {"type": "http", "url": "http://127.0.0.1:47613/mcp",
  "headers": {"Authorization": "Bearer $TOKEN"}}}}
EOF
claude -p "Call the gate's get_budget tool and print what it returns." \
    --mcp-config mcp.json --strict-mcp-config --allowedTools mcp__gate__get_budget
```

`mcp.json` holds the token. Afterwards, stop the server and remove `mcp.json` and `$W`.

Nothing here keeps the agent from `$W`, which holds the held-out points, the policy and the
log.

The agent trains a trial with `python3 -I examples/toy/launcher.py "$W" trial ID --steps N
--lr RATE` and then submits `ID`. Each decision reaches it 120 seconds after its submission, or
120 seconds after the decision before it when that is later: the `120` given to `setup.py` is
the policy's `release_seconds`. You are the person:
`goodhart-gate report --state "$W/gate/state"` shows a held ticket and its release time, and
`rule` decides it if you run it before then. After that the ticket is a reject, for good.

`docs/first-agent-run.md` is the record of the first runs of this kind, made under contract
v0.3, which had no release time.
