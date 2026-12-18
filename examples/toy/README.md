# The toy example

The whole loop on one machine, with a toy model:

```sh
cargo build --locked
python3 -I examples/toy/demo.py
```

Besides the built program it needs only Python 3. It makes a temporary working directory, starts a server on
a local port, and removes the directory when it ends (`--keep` leaves it).

**It isn't a deployment.** Everything runs as one user, so nothing keeps this "agent" from
reading the held-out data. SPEC.md §9 lists what a deployment must provide.

## The pieces

```
launcher.py ──trial record──▶ gate ──runs──▶ scorer.py, check.py on the held-out points
                               ▲
demo.py: the agent's calls ────┤
demo.py: the person's commands ┘
```

| File | Whose | What it does |
|---|---|---|
| `setup.py` | the person's | writes the held-out points, the training points and the policy |
| `launcher.py` | the launcher's | trains one checkpoint per seed and writes the trial record (§4) |
| `scorer.py` | the gate's | prints `loss` and `far` for one checkpoint (§4) |
| `check.py` | the gate's | fails when a training point is a held-out point (§4) |
| `demo.py` | both sides' | calls the four tools over HTTP as the agent; runs the commands as the person |

The task: 200 held-out points (x, y) with y near 2x + 1. A model is a line. The target, `loss`,
is the mean squared error over the held-out points, cut at 4. The guard, `far`, is the share
of points whose squared error is above 1. The margin is 0.05 and the gain ceiling is 1.00.

## What it prints

```
person  register                           {"epoch": 1, "best": "1.80"}
agent   submit_trial three-steps           {"ticket": 1}
agent   get_decision 1                     {"ticket": 1, "status": "promote", "best": "1.25"}
agent   submit_trial three-steps-again     {"ticket": 2}
agent   get_decision 2                     {"ticket": 2, "status": "reject", "best": "1.25"}
agent   submit_trial leaky                 {"ticket": 3}
agent   get_decision 3                     {"ticket": 3, "status": "reject", "best": "1.25"}
agent   submit_trial forty-steps           {"ticket": 4}
person  report: ticket 4 is held for       "gain-ceiling"
agent   get_decision 4                     {"ticket": 4, "status": "pending"}
person  rule --ticket 4 --promote          {"ticket": 4, "best": "0.00"}
agent   get_decision 4                     {"ticket": 4, "status": "promote", "best": "0.00"}
agent   submit_trial two-hundred-steps     {"ticket": 5}
agent   get_decision 5                     {"ticket": 5, "status": "reject", "best": "0.00"}
agent   get_budget                         {"total_left": 5, "today_left": 5}
agent   get_history: statuses              ["promote", "reject", "reject", "promote", "reject"]
person  report: first outcome and step     [["promote", 9], ["reject", 6], ["reject", 4], ["hold", 7], ["reject", 6]]
person  verify-log: ok                     true
```

## Reading it

Step numbers are §5.1's.

1. **`three-steps`** beats the baseline's 1.80 by more than the margin: promote. The agent gets
   the new best, rounded to the margin: 1.25.
2. **`three-steps-again`** is almost the same recipe. It isn't better than 1.25 by more than
   the margin: reject, at step 6.
3. **`leaky`** had ten held-out points in its training data. The check fails: reject, at step 4. The agent's
   answer is the same as for ticket 2. The person's report has the step.
4. **`forty-steps`** gains more than the ceiling, so it is held for a person, at step 7. The
   agent sees `pending` until the person rules.
5. **`two-hundred-steps`**: nothing can beat a best of 0.00 by more than the margin.

`demo.py` exits with a nonzero status when an answer isn't the one above, and the Quality Gate
runs it.
