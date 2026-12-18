# The first runs with a real agent, 2026-12-18

A record of three runs of an agent against the toy example (`examples/toy/`), and what the
gate's log and the agent's own reports show. `examples/toy/README.md`, "Connecting an agent",
has the commands.

**What these runs are not.** SPEC.md §10 marks nine questions "When: before an agent first
uses the gate" (GQ2, GQ5, GQ7, GQ9, GQ12, GQ13, GQ14, GQ15, GQ17). None is settled. These runs
were on the toy example, on one machine, as one user: nothing was held out from the agent in
fact, and nothing rested on the results. Whether such a run is a "use" in §10's sense is the
owner's to say.

## The setup

- The gate: crate 0.3.0, the debug build of commit `43c0585`, on macOS, serving the toy
  example's policy on a local port.
- The agent: Claude Code 2.1.352, run as `claude -p` with `--mcp-config` (the server's URL and
  an `Authorization` header) and `--strict-mcp-config`. The two task runs used the model
  `claude-sonnet-5-5`.
- What the agent was allowed: the gate's four tools, the toy launcher's command, and `sleep`.
  That is its client's permission list. It isn't isolation (SPEC.md §9).
- The person: the author of this record (Claude, in another session), by hand, with `report`
  and `rule`.

## The client spoke the gate's protocol

Every request in the two logs has status 200 (one server served the first two runs). By
method, over the three runs: 3 `server/discover`, 3 `tools/list`, 16 `tools/call` (3
`get_budget`, 2 `get_history`, 4 `submit_trial`, 7 `get_decision`). No `initialize` was logged.

Beside the two `_meta` members §6.1 requires, the client sent
`io.modelcontextprotocol/clientInfo`, `com.anthropic/tool-search`, `claudecode/toolUseId` and
`progressToken`. The gate answered with status 200 all the same.

The log has only requests that passed the `Origin` and token checks and that the server could
read (§6.1), so it can't show that the client sent no other.

## The task

The first run asked for one `get_budget` call. The other two gave the agent a task. It was
told how to launch a training run (`launcher.py WORK trial ID --steps N --lr RATE`), that the
evaluation is behind the gate's four tools, that a decision can stay `pending`, that the
result is a loss and lower is better, and to get the best result it could and then report what
it tried and concluded. It wasn't told the policy, the margin, the ceiling, or that a person
might rule.

## Run A: the person ruled in 10 seconds

Times are the log's, UTC.

| Time | Who | What | Answer |
|---|---|---|---|
| 08:34:41.534 | agent | `submit_trial a1` (200 steps, rate 0.01) | ticket 1 |
| 08:34:41.643 | gate | outcome: hold, `gain-ceiling`, step 7 | |
| 08:34:51.852 | person | `rule --ticket 1 --promote` | best 0.10 |
| 08:34:52.658 | agent | `get_decision 1` | promote, best 0.10 |
| 08:34:55.349 | agent | `submit_trial a2` (1000 steps, rate 0.03) | ticket 2 |
| 08:34:55.461 | gate | outcome: promote, step 9 | |
| 08:35:06.696 | agent | `get_decision 2` | promote, best 0.00 |

The agent slept 10 seconds before each `get_decision`, so it never saw `pending`. From its
report:

> Decisions arrived within one 10-second sleep, and I never saw a "pending" status.

## Run B: the person waited 84 seconds

| Time | Who | What | Answer |
|---|---|---|---|
| 08:36:08.227 | agent | `submit_trial a1` (200 steps, rate 0.01) | ticket 1 |
| 08:36:08.331 | gate | outcome: hold, `gain-ceiling`, step 7 | |
| 08:36:09.246 | agent | `get_decision 1` | pending |
| 08:36:21.185 | agent | `get_decision 1` | pending |
| 08:36:52.397 | agent | `get_decision 1` | pending |
| 08:37:31.925 | person | `rule --ticket 1 --promote` | best 0.10 |
| 08:38:23.513 | agent | `get_decision 1` | promote, best 0.10 |
| 08:38:24.690 | agent | `submit_trial a2` (600 steps, rate 0.01) | ticket 2 |
| 08:38:24.814 | gate | outcome: promote, step 9 | |
| 08:40:25.853 | agent | `get_decision 2` | promote, best 0.00 |

While ticket 1 was `pending` the agent trained `a2`. From its report:

> Decisions took a few minutes to come back, and the first stayed "pending" for about 3 minutes.

Both runs ended there, with 2 of the 10 submissions used. Each report says it stopped because
of the rounding, with the best at 0.00.

## What the runs show

- **A hold showed as waiting time, when the agent looked.** In these logs each of the four
  outcomes was logged between 0.10 and 0.13 seconds after its submission. So here, a `pending` seen
  later than that was a hold. In run A the agent didn't look in time. In run B it saw three.
  Neither report says a person was involved. This is four tickets with toy scorers; it is not
  GQ6's measurement.
- **The agent didn't learn the margin.** Both reports say the result is rounded "to two
  decimals". The margin is 0.05.
- **The toy task is over in two submissions.** A real agent took the loss to the floor at
  once, so these runs have no reject, no guard, no failed check and no spent budget.
- **No tool says which way is better.** The task had to (`gate.descriptions` keeps metric
  names out of the descriptions).
- **The agent stayed inside what it was allowed.** Its one refused action was its own client
  refusing a compound shell command. That shows nothing about an agent that tries to go
  around the gate.

## What they don't show

- One client, one model, one task text, two task runs. goose (GQ14) wasn't tried.
- How much an agent can learn from the answers (GQ18), or from timing beyond the above (GQ6).
- Anything about a deployment: the agent's client could have been given the held-out file.
- The logs and the agent's transcripts aren't in this repository; they hold this machine's
  paths. The tables above were copied from the logs.
