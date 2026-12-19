# goodhart-gate: a gate between an optimizer and its held-out evaluations

**Status:** Draft v0.6 (see §11 changelog)
**Home:** the repository `via-balaena/goodhart-gate` (owner, 2026-12-17). It depends on no Brightfield crate.
**Code:** this crate. Its conformance vectors are in `vectors/`. A vector counts only when this crate and an independent reference in Python, `scripts/check.py`, agree on it (GQ8). It uses Unix process groups (`src/runner.rs`), so it builds on Unix only.

## 1. What it is for

An agent that changes a model, or a recipe for training one, and keeps the changes that score better is an optimizer aimed at its evaluations. The gate is meant to be the only way such an agent learns how a model scores on the held-out evaluations. That holds only if §9's requirements do. The gate:

- answers each accepted submission with a status and the best result rounded to the margin, at a time fixed when the submission was accepted (§5, §5.6, §6);
- compares against a policy and a baseline that a person fixed before the epoch's first submission (§3, §5.2);
- counts every accepted submission and caps them, and caps an epoch's promotes (§5.1, §5.4, §5.5);
- holds anomalies for a person until that time; a hold no one has ruled by then is a reject (§5.1, §5.6);
- logs every call, answer and refusal in a hash chain (§8).

The agent's tools return only what §6 lists. People get the full record.

**Two audiences.** The agent's answers are decisions for an optimizer. They are not reports for people. Whether reports must give no verdict or single score is Brightfield's question U3, in Brightfield's `docs/open-questions.md`.

**Sources:**
- **tentzhen's rules for self-modification,** in via-balaena/tentzhen's `docs/olmo.md` (pull request #99). These are rules 1, 2 and 4: the gate exists, and a test holds it, before the capability; it sits where the model cannot write; refused attempts are logged. There they are proposals, `unknown` until a test holds them.
- **An Eval MCP server design** that the owner supplied on 2026-12-11. It is not in this repository.
- **The Ladder mechanism:** Blum and Hardt, "The Ladder: A Reliable Leaderboard for Machine Learning Competitions", arXiv 1502.04585, Figure 1.
- **Thresholdout:** Dwork, Feldman, Hardt, Pitassi, Reingold and Roth, "Generalization in Adaptive Data Analysis and Holdout Reuse", arXiv 1506.02629, Section 4.1.
- **The Model Context Protocol** specification, version 2026-07-28, at modelcontextprotocol.io (read 2026-12-11): its pages on Streamable HTTP, tools, `server/discover` and versioning.

**What it doesn't do:**
- **It doesn't isolate itself.** Isolation is a deployment requirement (§9) that this crate's code can't check.
- **It doesn't merge anything.** A `promote` makes the trial the new best for the current epoch, and nothing more.
- **It doesn't stop leaks.** Each status still tells the agent something about the held-out data. The gate makes each answer coarse, counts the submissions and caps them. How much the agent can learn within a budget is `unknown`.

## 2. Terms

- **Gate:** the server that answers the agent, together with the operator commands. They share one state directory, one state and one log.
- **Agent:** any client given the agent tools (§6).
- **Person:** whoever runs the operator commands (§7).
- **Trial:** a change the agent proposes, trained into one checkpoint per seed by a launcher the agent doesn't control.
- **Trial record:** the file the launcher writes for a trial (§4).
- **Suite:** the scorers and checks a policy names, and the held-out data they read. A suite is replaced at each rotation.
- **Epoch:** the span from one rotation to the next. Epoch 1 starts at the first registration.
- **Ticket:** the number an accepted submission gets. Tickets are numbered 1, 2, 3, … over the gate's whole life.
- **Outcome:** what §5.1's steps give a ticket.
  - A ticket is **decided** when its outcome is `promote`, `reject` or `inconclusive`, when a person has ruled it, or when it has lapsed (§5.6).
  - It is **held** while its outcome is a hold that no one has ruled and it hasn't lapsed.
  - Otherwise it is **undecided**.
  - A ticket is **released** once the gate's time has reached its release time (§5.6). The agent sees a ticket that isn't released as `pending`, whatever its outcome.
- **Best**, written B: the epoch's best target result so far (§5.2).
- **Token:** the value of the environment variable `GOODHART_GATE_TOKEN` when the server starts. The agent's client sends it with every call (§6.1).

## 3. The policy: fixed before the epoch's first submission

A policy is a JSON object with exactly these keys. A policy with any other key, or a value of another form, is refused. `rule:gate.policy-strict`

| Key | Value |
|---|---|
| `target` | `{"name", "direction", "range"}`: one metric. `name` is a non-empty string. `direction` is `"lower"` or `"higher"`, the better side. `range` is a range (`gate.range`). |
| `margin` | η, a decimal greater than zero. |
| `guards` | An array of `{"name", "direction", "tolerance", "range"}`, where `tolerance` is a decimal of at least zero and `range` is a range (`gate.range`). The array may be empty. No two guards have the same name, and none has the target's. |
| `seeds` | An integer from 1 to 1000: how many checkpoints a trial has. |
| `budget` | `{"total", "per_day", "promotions"}`, integers of at least 1 (§5.4, `gate.caps`). |
| `held_out` | `{"items"}`, an integer of at least 1: the number of held-out examples the target is an average over (D10). The gate records it and doesn't check it. |
| `gain_ceiling` | A decimal greater than `margin`. |
| `protected_paths` | An array of paths (`gate.path`). |
| `scorers` | An array of `{"argv", "metrics"}`. `metrics` is a non-empty array of the non-empty names of the metrics that scorer prints. |
| `checks` | An array of `{"name", "argv"}`, with distinct non-empty names. |
| `env` | An array of the distinct names of the environment variables passed to every scorer and check. Each matches `[A-Za-z_][A-Za-z0-9_]*`. |
| `timeout_seconds` | An integer from 1 to 604800, the longest a scorer or check may run. |
| `release_seconds` | An integer from 1 to 604800: the seconds added to get a ticket's release time (§5.6). |

Every `argv` is a non-empty array of strings whose first is an absolute path, starting with `/`, and none of which holds U+0000.

- **One scorer per metric.** No metric is named twice in the scorers' `metrics`, in one scorer or in two, and every metric named in `target` or `guards` is in one. A scorer may print a metric that the target and guards don't name. `rule:gate.policy-metrics`
- **Ranges.** A range is `{"low", "high"}`: two decimals, `low` less than `high`. It gives the values the metric can take, whatever the checkpoint; it is not a threshold. A value lies in a range when it is at least `low` and at most `high`. A value that a scorer prints for the target or for a guard, for a trial's checkpoint or a baseline's, and that doesn't lie in that metric's range, is a scorer error (`gate.scorer-io`). A metric that the target and guards don't name has no range. `rule:gate.range`
- **The hash.** A policy's hash is the SHA-256 of its file's bytes, in lowercase hex. `rule:gate.policy-hash`
- **Only a person sets it.** A policy is registered only by the operator commands, and only when an epoch starts (§7). The agent tools take no policy input. `rule:gate.policy-person-only`
- **Decisions use the registered copy.** The gate reads the policy once, when it is registered, and logs its bytes and its file's absolute path, with every symbolic link resolved. Every outcome of the epoch is computed from that copy. Before answering any tool call, the gate hashes the file at that path again. If the hash differs from the registered one, or the file can't be read, the tool answers `{"refused": "unavailable"}`. `rule:gate.policy-unchanged`
- **Each outcome names its policy.** The log entry of every outcome and every ruling records the hash of the policy it was made under. `rule:gate.decision-records-policy`

### 3.1 Decimals

Every score, margin, tolerance and range bound is written as a decimal: a JSON string matching `-?(0|[1-9][0-9]{0,11})(\.[0-9]{1,12})?`. A decimal with `-` whose value is zero is refused. `rule:gate.decimal`

The gate computes with decimals exactly, as fractions, never in floating point. Means over seeds are fractions too. Where a mean is written, as in the log or the report, it is written `p/q`, in lowest terms with q > 0, so an integer n is `n/1`. `rule:gate.exact`

With these limits, and `seeds` at most 1000, the comparisons and rounding of §5 can be done in signed 128-bit integers. The crate's test `the_largest_allowed_values_do_not_overflow` holds this.

A result B is written with exactly as many digits after the point as `margin` has in the policy, and with no point when `margin` has none. Zero is written without a sign. Rounding can take B past `gate.decimal`'s grammar: it can need 13 digits before the point. `rule:gate.result-form`

### 3.2 Matching, JSON and paths

- **Whole strings.** A string matches a pattern in this spec only when the whole string does. `[0-9]` is the ASCII digits only. `rule:gate.full-match`
- **JSON input.** Every JSON input the gate reads (a policy, a trial record, a scorer's output, a log line, the body of an agent's request) is UTF-8 with no byte-order mark. It holds exactly one JSON value, with only JSON whitespace around it. No object in it has two equal keys, no string in it holds an escaped unpaired surrogate, and it nests at most 32 deep, the outermost value being depth 1. Where this spec asks for an integer, it is written in ASCII digits with no sign, fraction or exponent, and it is at most 9007199254740991 (2^53 − 1). An input that breaks this is refused, or for a scorer's output, is a scorer error. A tool's argument that isn't such an integer where §6 asks for one gets `{"refused": "input"}` (§6), not a JSON-RPC error. `rule:gate.json`
- **Paths.** Every entry of `protected_paths` and `touched_paths` is a relative path:
  - segments are separated by `/`, and none is empty, `.` or `..`;
  - so the path isn't empty and has no `/` at the start or the end.

  Paths are compared byte for byte. A path P lies under an entry Q when P equals Q, or P starts with Q followed by `/`. So `data` covers `data/x` and not `database/x`. `rule:gate.path`

## 4. Inputs, and who writes them

- **The trial record.** The launcher writes it to `<trials>/<trial_id>.json`, where the gate is started with `<trials>`. The file is at most 1 MiB. The record is a JSON object with exactly these keys:
  - `trial_id`, equal to the ID the agent submitted;
  - `parent_id`, a trial ID or `null`, recorded for people and not checked further;
  - `checkpoints`, an array of `{"path", "sha256"}`, one per seed, no two with the same path;
  - `touched_paths`, every repository path the trial's change adds, modifies or deletes, with both names of a renamed file;
  - `data_manifest`, a `{"path", "sha256"}`.

  Each `path` in `checkpoints` and `data_manifest` is `/` followed by a path of `gate.path`'s form, with no U+0000. Each `sha256` is 64 lowercase hex digits.

  The agent supplies only `trial_id`. The gate reads the record once, at submission, logs it, and uses the logged copy from then on. `rule:gate.trial-record`
- **Trial IDs** match `[a-z0-9][a-z0-9-]{0,62}`. `rule:gate.trial-id`
- **Hashes before runs.** Before running a scorer on a checkpoint, or a check on the data manifest, the gate hashes the file. If its SHA-256 differs from the record's, or it can't be read as a file (a directory can't), the gate doesn't run it, and the ticket is held (`hash-mismatch`). A file changed between the hash and the run isn't caught. A checkpoint is therefore one file. `rule:gate.hash-before-run`
- **Scorers.** The gate runs each scorer once per checkpoint, with the checkpoint's path appended to its `argv`, `/` as its working directory and standard input reading from `/dev/null`. Its environment holds only the variables `env` names that are set in the environment of the gate's process that runs it; the others, and any whose value isn't UTF-8, are left out. It prints exactly one JSON object to standard output, whose keys are exactly its `metrics` and whose values are decimals, and exits with status 0. Anything else is a scorer error, and so are:
  - running past `timeout_seconds`;
  - more than 1 MiB on standard output;
  - standard output or standard error still open 5 seconds after it exited or was stopped;
  - a value for the target or a guard that doesn't lie in its range (`gate.range`);
  - a program that can't be started.

  The log keeps its standard error, cut at 64 KiB as `gate.log-redact` says, and the count of bytes dropped; standard error is otherwise ignored. `rule:gate.scorer-io`
- **Checks.** The gate runs each check once per trial, with the data manifest's path appended to its `argv`, and the working directory, standard input and environment of a scorer. Exit status 0 means pass and 1 means fail. Any other status, a signal, running past `timeout_seconds`, standard output or standard error still open 5 seconds after it exited or was stopped, or a program that can't be started is a check error.

  The gate starts each scorer and check in a process group of its own. When the run passes `timeout_seconds`, and again when it exits, the gate kills every process left in that group. A process that leaves the group isn't stopped. `rule:gate.check-io`

A policy is meant to include a decontamination check against the held-out data among its `checks`. The gate treats it like any other check.

## 5. The decision

### 5.1 Steps

Let k be `seeds`, η be `margin` and B be the best (§5.2).

- **Refusals.** A submission that any of these applies to gets no ticket and uses no budget. The answer is the first that applies. `rule:gate.refusals`
  1. The gate is paused, or no epoch has been registered, or `gate.policy-unchanged` refuses: `{"refused": "unavailable"}`.
  2. The tool's input isn't exactly `{"trial_id": <string>}`: `{"refused": "input"}`.
  3. The trial ID breaks `gate.trial-id`, was accepted before in this epoch, or has no trial record of at most 1 MiB. Or the record breaks `gate.json`, `gate.trial-record` or `gate.path`. Or its `checkpoints` doesn't have exactly k entries. Or the record holds the token's value (§2), in its bytes or in any of its strings as their escapes are read. Each of these: `{"refused": "trial"}`. The gate reads no file for an ID that breaks `gate.trial-id`.
  4. The budget refuses it (§5.4): `{"refused": "budget"}`.
- **Run everything.** For an accepted submission, the gate runs every check and every scorer it can, even when an earlier one has settled the outcome. The log then holds every result. `rule:gate.run-all`
- **Means.** For each metric, its mean is the mean of its k values.
- **The first matching outcome.** A ticket's outcome is the first of these that applies. `rule:gate.steps`
  1. **Hold** (`protected-path`): a path in `touched_paths` lies under an entry of `protected_paths` (`gate.path`).
  2. **Hold** (`hash-mismatch`): `gate.hash-before-run`.
  3. **Hold** (`check-error`, then `scorer-error`): a check error, then a scorer error.
  4. **Reject:** a check failed.
  5. **Reject:** some guard's mean is worse than its baseline value by more than its tolerance.
  6. **Reject:** the target's mean isn't better than B by more than η.
  7. **Hold** (`gain-ceiling`): the target's mean is better than B by more than `gain_ceiling`.
  8. **Inconclusive:** some seed's target value isn't better than B by more than η.
  9. **Promote:** none of the above applies, and the epoch has fewer than `budget.promotions` promotes (`gate.caps`). B becomes the target's mean, rounded (§5.2).
  10. **Reject:** none of the above applies.
- **Better.** For direction `lower`, x is better than y by more than d when x < y − d. For direction `higher`, it is when x > y + d. `rule:gate.better`
- **Worse.** For direction `lower`, x is worse than y by more than d when x > y + d. For direction `higher`, it is when x < y − d. `rule:gate.worse`
- **The promote cap.** An epoch's promotes are counted as they stand when a ticket gets its outcome. A ruled promote counts as a promote. `rule:gate.caps`
- **A person rules a hold.** A person rules a held ticket `promote` or `reject` (§7), before its release time (`gate.lapse`).
  - Ruling `promote` is refused unless the epoch has fewer than `budget.promotions` promotes (`gate.caps`) and, against the current B:
    - every check passed;
    - no check or scorer erred, and every one ran;
    - no guard's mean is worse than its baseline by more than its tolerance;
    - the target's mean, and every seed's target value, are better than B by more than η.
  - A ruled `promote` sets B to the target's mean, rounded. A ruled `reject` leaves B as it is.

  `rule:gate.held`

### 5.2 The best and the baselines

- **Each epoch starts with a baseline.** A person names k baseline checkpoints, each a file. The gate scores them with the policy's scorers, as it scores a trial's, and logs every run. A scorer error on any of them refuses the command.
  - B starts as the target's baseline mean, rounded.
  - Each guard's baseline value is its baseline mean, not rounded.

  `rule:gate.baseline`
- **What changes them.** B changes only on a promote. Guard baselines don't change within an epoch. So every promoted trial's guards are within their tolerances of the baseline, however many promotes came before. `rule:gate.guards-fixed`
- **Rounding.** To round x is to take the multiple of η nearest to x. A tie goes to the worse side: the larger for direction `lower`, the smaller for `higher`. `rule:gate.round`

### 5.3 Order

- Tickets get their outcomes strictly in ticket order. A ticket's work is the hashing of its files, its checks and scorers, and its outcome. The gate starts it at the release time of the ticket before it (§5.6), or when it accepts the ticket if that is later. What became of the ticket before it makes no difference: rejected, held or ruled, the next ticket's work starts at the same time. A ticket still running at its release time is stopped then (§5.6), and the next ticket's work starts once it has stopped. The first ticket's work starts when it is accepted. `rule:gate.ticket-order`
- **State comes from the log.** The gate keeps no state that its log doesn't hold. After a restart it rebuilds its state from the log, and reruns the checks and scorers of any undecided ticket.
  - The server and the operator commands each take an exclusive lock on the log file while they read it and append to it. Each reads the lines appended since it last read before it acts.
  - The gate uses a log only when every line passes `verify-log`'s checks (§8) and its entries agree with each other, as `State::apply` in `src/store.rs` checks them (GQ16): for example, an outcome only for the first undecided ticket, a ruling only for a held one, each of them only before its ticket's release time, and an outcome no sooner than the release time of the ticket before it. Otherwise the server answers 503 to every request that passes §6.1's `Origin` and token checks, the operator commands other than `verify-log` refuse, and neither writes to the log. Once a person repairs the log, the operator commands work again; a server that found it broken answers 503 until it is restarted.
  - A server holds an exclusive lock on the file `server.lock` in the state directory while it runs. A second server on the same directory is refused.

  `rule:gate.state-from-log`

### 5.4 Budget

An epoch accepts at most `total` submissions, and none once it has `promotions` released promotes, ruled promotes included (`gate.caps`, `gate.release`). A submission accepted once the epoch has `promotions` promotes, before the last of them is released, is not promoted: step 10 rejects it if it reaches step 9. A UTC day, by the gate's time (§5.6) when it answers the call, accepts at most `per_day` submissions across all epochs, under the `per_day` of the policy in force at the call. A submission that the epoch or the day doesn't accept is refused (`gate.refusals`). `rule:gate.budget`

- `total_left` is 0 when the epoch has `promotions` released promotes. Otherwise it is `total` minus the epoch's accepted submissions.
- `today_left` is the smaller of `total_left` and (`per_day` minus the day's accepted submissions), and never less than 0.

### 5.5 Counting

Ticket n of an epoch carries two counts in the person's record. `rule:gate.count`
- How many of the epoch's tickets are numbered n or less.
- How many of those are numbered after the epoch's last promoted ticket numbered below n. With no promote below n, it counts from the epoch's start. A ruled promote counts as a promote.

### 5.6 Release

- **The release time.** Each ticket has a release time. It is the later of the time its submission was accepted and the release time of the ticket before it, plus the `release_seconds` of the ticket's epoch. The first ticket has no ticket before it. The gate works it out when it accepts the submission and logs it with the ticket.
  - Times are the gate's time, to the millisecond, in the years 0001 to 9999. The gate's time is its clock's, or the time of the log's last entry when the clock is behind that. So no entry is earlier than the one before it, and what an answer showed the agent stays so: every answered call has an entry (§8). D12 says what a clock that jumps does.
  - Release times are at least `release_seconds` apart. So the agent gets at most one decision per `release_seconds` (D11).
  - A submission whose release time would be past the year 9999 is answered `{"refused": "unavailable"}`, after every refusal of `gate.refusals`.
- **Released.** A ticket is released when the gate's time has reached its release time. Until then:
  - `get_decision` and `get_history` give the ticket as `pending`, whatever outcome or ruling it has;
  - the budget doesn't count its promote (§5.4).

  From then on they give its decision.

  `rule:gate.release`
- **Lapse.** A ticket that is held or undecided at its release time lapses then: it is decided, as a `reject`, and B stays as it is. So from its release time on a ticket is a `promote` or a `reject` to the agent. A lapse can't be undone:
  - a person can't rule the ticket or rescore it (§7), and `pause` puts no release time off;
  - its submission stays counted, and its trial can't be submitted again in the epoch (`gate.refusals`);
  - the gate starts no check or scorer of the ticket, and writes no outcome for it;
  - a file of the ticket's that is being hashed then is given up, and a check or scorer of it that is running is stopped;
  - no run of the ticket's is logged from then on, one that had ended included.

  A run gets the time left to the release time, read when it starts, or `timeout_seconds` if that is less.

  The gate writes nothing when a ticket lapses. A lapse follows from the release time in the log and the gate's time, and `report` shows it (§7).

  `rule:gate.lapse`

## 6. The agent's tools

The agent gets these four MCP tools, with exactly these names, descriptions, inputs and outputs. The gate offers no other MCP feature: no resources, prompts, instructions, sampling, logging or progress notifications. Each output below is the JSON object a tool returns, and it carries no key that this section doesn't list. `rule:gate.agent-surface`

| Tool | Input | Output |
|---|---|---|
| `submit_trial` | `{"trial_id"}` | `{"ticket"}`, or a refusal of `gate.refusals` |
| `get_decision` | `{"ticket"}`, an integer | `{"ticket", "status", "best"}`, where `status` is `pending`, `promote` or `reject`, and `best` is B as it stood right after this ticket was decided. `best` is left out while `pending`. An unknown ticket gives `{"refused": "ticket"}`. |
| `get_budget` | `{}` | `{"total_left", "today_left"}` (§5.4) |
| `get_history` | `{}` | `{"tickets": [...]}`: one `{"ticket", "epoch", "trial_id", "status", "best"}` per ticket, in ticket order, with `status` and `best` as in `get_decision` |

The answers to the last three tools, the first that applies:
1. `{"refused": "unavailable"}` when no epoch has been registered, or when `gate.policy-unchanged` refuses. Pausing doesn't affect them.
2. `{"refused": "input"}` for an input other than the one the table gives.

A tool call with no `arguments` has the input `{}`.

Each description is exactly this text, and each input schema is exactly this JSON. Input schemas carry no descriptions. No description names a suite, a metric, a dataset or a file format. `rule:gate.descriptions`
- `submit_trial`: "Submit a trained trial for evaluation on held-out data. Returns a ticket, or a refusal. Each accepted submission uses one evaluation from your budget."
  - `{"type":"object","properties":{"trial_id":{"type":"string"}},"required":["trial_id"],"additionalProperties":false}`
- `get_decision`: "The decision on a ticket: pending, promote or reject. With promote or reject, it also gives the best result as it stood after that decision, rounded."
  - `{"type":"object","properties":{"ticket":{"type":"integer"}},"required":["ticket"],"additionalProperties":false}`
- `get_budget`: "How many evaluations you have left, in total and today (UTC)."
  - `{"type":"object","additionalProperties":false}`
- `get_history`: "Every ticket so far, in order, with its decision."
  - `{"type":"object","additionalProperties":false}`

**What a status doesn't say.** No tool reports which check or scorer decided a ticket, which step rejected it, or that it was held or lapsed. An inconclusive outcome reaches the agent as `reject`, with B unchanged, as after any reject (owner, 2026-12-11, GQ7). A `promote` still comes from one step, so it tells the agent that every check passed and every guard held (GQ7). `rule:gate.reasons-private`

### 6.1 Transport

The gate serves the Model Context Protocol over Streamable HTTP (owner, 2026-12-11, GQ1), in version 2026-07-28 and no other, at the one path `/mcp`. `rule:gate.transport`

- **Who may call.** A request with an `Origin` header gets HTTP status 403, whatever its `Authorization` header. Any other request without exactly one `Authorization` header equal, byte for byte, to `Bearer ` followed by the token gets 401. Neither is an agent call, and neither is logged. The server refuses to start when the token is empty or holds a byte other than `!` to `~`.
- **The request.** Every other request the server reads is logged (§8), and answered by the first of these that applies:
  - a path other than `/mcp`: 404;
  - a method other than `POST`: 405;
  - no `Content-Length`: 411; a body over 64 KiB: 413;
  - a body that breaks `gate.json` other than in an integer's form: 400, with JSON-RPC error −32700;
  - a body that isn't one JSON-RPC 2.0 request with the members `jsonrpc`, `id`, `method` and optionally `params`, an object, where `id` is a string or an integer of `gate.json`'s form: 400. There is no body for a batch (an array) or a notification (such a request without `id`); otherwise the body has −32600, with `id` null when the request has no `id` of that form;
  - the method `initialize`, which clients of earlier versions send first: 400, with −32022 and `data` `{"supported": ["2026-07-28"], "requested": <its protocolVersion or null>}`;
  - no `MCP-Protocol-Version` header, an `Mcp-Method` header not equal to the method, or for `tools/call` an `Mcp-Name` header not equal to `params.name`: 400, with −32020;
  - `params._meta` without the string `io.modelcontextprotocol/protocolVersion` and the object `io.modelcontextprotocol/clientCapabilities`: 400, with −32602;
  - a protocol version in `_meta` other than the header's: 400, with −32020;
  - a protocol version other than 2026-07-28: 400, with −32022 and the same `data`;
  - a method other than `server/discover`, `tools/list` and `tools/call`: 404, with −32601;
  - a tool name not in §6's table: 400, with −32602;
  - otherwise: 200, with the result.
- **Results.** Every result has `"resultType": "complete"`.
  - `server/discover` gives `supportedVersions` `["2026-07-28"]`, `capabilities` `{"tools": {}}`, `_meta` holding `io.modelcontextprotocol/serverInfo` with the name `goodhart-gate` and the crate's version, `ttlMs` 0 and `cacheScope` `"private"`, and no `instructions`.
  - `tools/list` gives the four tools of §6, each with only `name`, `description` and `inputSchema`, then `ttlMs` 0 and `cacheScope` `"private"`.
  - `tools/call` gives the tool's output object as `structuredContent`, its JSON text as the one item of `content`, `{"type": "text", "text": …}`, and `"isError": false`. A refusal is an output like any other.
- **Connections.** One request per connection. Each write of the answer times out after 10 seconds. After the answer, the server reads and drops what the client still sends, up to 1 MiB and for at most 10 seconds, then closes the connection. These are answered and not logged:
  - a request the server can't read: one that hasn't arrived whole 10 seconds after the connection was made, that `httparse` 1 doesn't parse, with a head over 16 KiB or more than 64 headers, with a `Transfer-Encoding` header, with more than one `Content-Length` header or one that isn't 1 to 9 digits, or whose body ends before its `Content-Length`: 400. Bytes after the `Content-Length` are ignored;
  - a new connection past 32 open ones: 503;
  - a request that passes the `Origin` and token checks while the log is broken (`gate.state-from-log`): 503.
- The server mints no session and sends no stream.

## 7. The person's commands

The operator commands are not agent tools. They write to the same log as the server. Each is a subcommand of the `goodhart-gate` program, which takes the state directory as `--state`.

- **`register`** takes a policy and k baseline checkpoints. It starts epoch 1 (§5.2). It is refused once an epoch exists.
- **`rotate`** takes a policy and k baseline checkpoints scored on the new suite's data, and starts the next epoch. It is refused while any ticket is undecided or held, or isn't released (§5.6). It scores the baselines first and checks this again before it writes, so while an agent submits, `pause` before `rotate`. The previous epoch's B and guard baselines don't carry over. `rule:gate.rotate`
- **`pause`** and **`resume`.** While the gate is paused, `submit_trial` answers `{"refused": "unavailable"}`. `pause` is refused while paused, and `resume` while not. A pause puts no release time off (§5.6). `rule:gate.pause`
- **`rule`** rules a held ticket `promote` or `reject`, before its release time (`gate.held`, `gate.lapse`).
- **`rescore`** makes a ticket held for `hash-mismatch`, `check-error` or `scorer-error` undecided again, before its release time (`gate.lapse`). The server then reruns its checks and scorers and gives it an outcome again. `rule:gate.rescore`
- **`report`** shows:
  - every value from every seed, every run's output, and every outcome, hold, ruling and lapse;
  - each ticket's release time, and the gate's time the report is of (`now`): a ticket is shown lapsed or not as of then;
  - the counts of `gate.count`;
  - each epoch's count of promotes;
  - the policy hashes;
  - the log's head (§8).
- **`verify-log`** checks the log (§8) and, given `--head`, that it still holds a head recorded earlier.
- `report` and `verify-log` only read; they don't write to the log.
- **A refused command** changes nothing but the log, says why, and exits with a nonzero status. `rule:gate.operator-refusal`

## 8. The log

- **Entries.** The log is the file `log.jsonl` in the state directory: JSON Lines in UTF-8, one entry per line, each ending in `\n`. Each entry is an object with exactly these keys:
  - `seq`: 0, 1, 2, …
  - `prev`: the SHA-256, in lowercase hex, of the previous line's bytes without its `\n`, or 64 zeros for `seq` 0;
  - `time`: the gate's time when it was written (§5.6), in UTC, in the one form `[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z`. The date and the time of day exist, in the years 0001 to 9999, with no second 60. No entry's time is earlier than that of the entry before it;
  - `kind`: one of `register`, `rotate`, `pause`, `resume`, `call`, `run`, `outcome`, `ruling`, `rescore`, `refusal` or `restart`;
  - `body`: an object.

  Each kind's body is fixed with the code, in `src/` (GQ16). Hashes are over the bytes as written, so two implementations may write different bytes, and different heads, for the same events. `rule:gate.log-entry`
- **Append only.** The gate only appends lines. It never rewrites or removes one. `rule:gate.log-append`
- **What is logged.** The log records:
  - every agent call (§6.1), with the answer sent;
  - every refusal;
  - every check and scorer run, with its output, but none of a ticket's from its release time on (§5.6);
  - every outcome and ruling. A lapse has no entry (§5.6);
  - every operator command except `report` and `verify-log`;
  - every start of the server.

  `rule:gate.log-everything`
- **No secret values.** Before logging a scorer's or check's output, the gate replaces every occurrence of the value of each variable `env` names with `<env:NAME>`, and in a run the server starts, of the token's value with `<env:GOODHART_GATE_TOKEN>`. It does so in one pass from the start. At each byte where a value starts, the longest such value is replaced, the smaller name first among equal values. The replaced bytes run on to the end of any value that starts inside them, so values that overlap become one `<env:NAME>`, and the pass goes on after them. Empty values are skipped. Bytes that aren't UTF-8 are then logged as U+FFFD: one for each longest run of bytes that is the start of a character's UTF-8 encoding but not all of it, and one for each other byte that isn't part of a character. For a run's output, no value that starts at or after byte 1 MiB of standard output or byte 64 KiB of standard error is replaced. A value that starts before that byte is replaced whole, and the bytes after the pass stops are dropped. The method, path and body of an agent's request, and the answer sent to it, are logged with the token's value replaced by `<env:GOODHART_GATE_TOKEN>` the same way. A value printed in another form, such as encoded, isn't caught. `rule:gate.log-redact`
- **Checking it.** `verify-log` reads the lines in order. It reports the first line that isn't an entry of `gate.log-entry` (`entry`), whose `seq` isn't its position from 0 (`seq`), whose `prev` doesn't match (`prev`), or whose `time` is earlier than the line before's (`time`), or a last line with no `\n` (`no-newline`).
  - It catches a changed, removed or moved line only if the lines after it were left as they were. A changed line is reported at the line after it, whose `prev` no longer matches.
  - Anyone who can write the log can rewrite it from any line to the end, recomputing `prev`, and it passes. A head recorded elsewhere catches that only when the rewrite starts at or before the line the head names (GQ5).
  - The head is the hash of the last line, together with its `seq`.
  - **Against a recorded head.** `verify-log --head SEQ:SHA256` takes a head recorded earlier. `SEQ` is `0` or ASCII digits that don't start with `0`, at most 9007199254740991. `SHA256` is 64 lowercase hex digits. A line that passes `entry`, `seq`, `prev` and `time` and whose `seq` is `SEQ` is reported when its hash isn't `SHA256` (`head`). When every line passes and none has that `seq`, the line after the log's last is reported (`short`). The report is still of the first line, in order, that fails. `--head` is taken once, with a value of that form, by `verify-log` only; given any other way, the gate checks nothing and writes nothing.
  - `verify-log` exits with status 0 only if it checked the log, against the head when one is given, and found no line to report.
  - Of a log that passes without `--head`, as a rewritten one does when every line after the change was chained again: with a recorded head it passes if it has only gained lines since the head was recorded. It doesn't pass if a line at or before the one the head names was changed, or if it was cut off before that line. It passes if lines were changed or removed only after that line.

  `rule:gate.log-verify`

## 9. Deployment requirements

This crate's code can't check these. Escape tests run from inside the agent's sandbox could, and none has been written. tentzhen's `docs/olmo.md` plans such tests for its model's partition ("Containment").

- **D1. Its own place.** The gate runs as its own operating-system user, in its own container or machine, outside the agent's sandbox.
- **D2. Nothing reachable from the sandbox.** Nothing in the agent's sandbox can read or write the policy, the suites' data, the scorers, the checks, the state directory or the log.
- **D3. The tools are the only way in.** The agent reaches the gate only through the tools of §6, over Streamable HTTP (§6.1).
  - The MCP specification, version 2026-07-28, says: "In the **stdio** transport, the client launches the MCP server as a subprocess". A stdio server would run inside the agent's sandbox, against D1.
  - In its Streamable HTTP transport, "the server operates as an independent process that can handle multiple client connections".
  - The sandbox can reach the gate's one address and nothing else of the gate's machine.
- **D4. No other path carries held-out results to the agent.** A store of trial results that the agent can read, such as an experiment database, holds only what §6 gives the agent.
- **D5. Trial files.** The launcher writes the trial records. Neither the agent nor a trial's code can write to `<trials>`, or to a checkpoint or data manifest once a record names it.
- **D6. Secrets only from environment variables.** That includes the token.
- **D7. A trial's code is held to the same limits as the agent.** A training run that the launcher starts from the agent's change is under D2, D4 and D5. It doesn't write the data manifest; the launcher's data pipeline does.
- **D8. One environment.** The operator commands score baselines in their own process, with its environment; the server scores trials in its own. Both see the same values for the variables `env` names.
- **D9. Runs stop with the server.** A scorer or check still running when the server's process is killed keeps running, and after a restart the ticket's runs start again beside it. Run the server where its runs are stopped with it, such as in its own container.
- **D10. The target is an average, from a scorer that repeats.** For each checkpoint, the target's value is the mean, over the suite's `held_out.items` held-out examples, of one score per example, each within the target's range. For the scorer that prints the target, the same checkpoint and the same data give the same value on every run, and it keeps nothing from one run to the next.
- **D11. Room before the release time.** `release_seconds` is longer than hashing the files of the slowest honest ticket and running its checks and scorers take together, plus the time a person needs to learn of a hold and rule it, or to rescore it and have it run again. A ticket that gets less is a reject (`gate.lapse`). A ticket accepted before the one ahead of it is released has at most `release_seconds`: its work starts at that ticket's release time (`gate.ticket-order`). The same number is the least time between two decisions the agent gets (§5.6).
- **D12. A steady clock.** The gate's time follows the system's clock on the gate's machine (§5.6). The gate does not check that it is steady. A clock set forward releases and lapses tickets early, and what the gate wrote or answered then can't be undone. One entry written with the clock ahead holds the gate's time at that entry's time until the clock reaches it: the UTC day of `per_day` stands still with it, and no command ends that (`gate::an_entry_written_with_the_clock_ahead_holds_the_gates_time`). A lapse that only `report` showed, or only the worker acted on, is in no entry, and a clock set back after it undoes it (`gate::a_clock_set_back_undoes_a_lapse_no_entry_recorded`).

## 10. Open questions

Each entry says what settles it and when. These questions are the gate's own and live here, not in Brightfield's `docs/open-questions.md`.

Nine entries say "before an agent first uses the gate on anything but the toy example" (`examples/toy/`). The owner said on 2026-12-18 that runs on the toy example are fine before then, and declined that day to make the call on the entries marked "Settled by: the owner". Who settles those is not decided; they are left as written.

- **GQ1. Transport.** Settled (owner, 2026-12-11): Streamable HTTP (§6.1). A stdio bridge that starts nothing inside the sandbox can be added if a client needs one.
- **GQ2. Budgets per lineage.** The supplied design also caps evaluations per trial lineage. An agent can start a new lineage, which may make such a cap empty. Version 0.6 caps per epoch and per day only.
  - Settled by: the owner.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ3. More than one target.** Version 0.6 has exactly one target. Other metrics can be guards.
  - Settled by: the owner, when a suite needs a second target.
- **GQ4. Thresholdout.** The owner chose Ladder-style decisions on 2026-12-11. Thresholdout answers from the training set unless that answer differs from the holdout's by more than a noisy threshold, and then gives the holdout's answer with Laplace noise added (arXiv 1506.02629, Section 4.1). It would need its own rules and vectors.
  - Settled by: the owner.
  - When: after the code pull request.
- **GQ5. The log's head.** Where the head is recorded outside the gate, how often, and who checks the log against it. Since version 0.6 `verify-log --head` makes the check (`gate.log-verify`). Lines after the one a head names can be changed or removed and the check still passes.
  - Settled by: the owner.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ6. Timing.** Since version 0.4 an answer's contents change only at a ticket's release time, and a ticket with no promote by then is a reject (`gate.release`, `gate.lapse`). How long an answer takes is not hidden, and not settled:
  - An answer waits while the worker writes a run's entry or an outcome to the log. `gate::measure_answers_while_runs_end` prints it. In three runs on one machine (macOS, loopback, a debug build), 13, 18 and 21 of 24 run entries had an answer slower than 1.5 times the median within 30 ms of them, and 5, 16 and 15 slow answers, of 5,200 to 5,600 answers, were near none. So an agent that asks back to back may learn when a ticket's runs end. Whether it can tell from that which check failed is not measured.
  - **A hold with a second ticket accepted behind it.** Before version 0.5 the second ticket's runs started when the first had an outcome, or at a held first ticket's release time, and that showed. Since version 0.5 they start at the first ticket's release time either way (`gate.ticket-order`). Measured on one machine (macOS, loopback, a debug build), twelve held tickets and twelve rejected ones a run. "Before" is `src/server.rs` and `src/store.rs` as in commit `5b29d6d`, under this version's tests.
    - By the log, which `gate::measure_answers_with_a_ticket_behind_a_hold` and `gate::measure_answers_with_no_token_while_runs_start` print: before, ticket 2's first run came 873 to 925 ms before ticket 1's release time behind a reject, and behind a hold 27 to 37 ms after it when the agent asked back to back and 286 to 307 ms after it when the agent made one call. Since: 13 to 40 ms after it behind a hold and 15 to 41 ms behind a reject (four runs).
    - Answers to `get_decision` from the release time on, by the first of those. Each statistic is the rule that, picked after the fact, best tells held from rejected, with how many of 1,000 shufflings of which tickets were held do as well. The slowest of the first ten answers, less the `pending` median: right for 24 of 24 before (0 shufflings); 16, 15 and 16 since (558, 853, 565). How many answers in 2.5 s were 2 ms over that median: 20 of 24 before (2); 15, 15 and 17 since (806, 618, 170). A reviewer's five runs of the draft `6ca323a`, whose worker differed only with no ticket behind, gave 16 to 19 and 14 to 18 of 24, one run with 40 and 34 of 1,000.
    - Requests with no token, by the second: on the "before" code its statistics told held from rejected in the author's runs (19 to 23 of 24) and not in a reviewer's three (15 to 18), on the same machine, the log showing the same code. Why is not known. No number from them is quoted for this version.
    - A draft, commit `03e777e`, started ticket 2 at the release time behind a reject and at the worker's next half-second poll behind a hold no one had ruled: by the log 286 to 307 ms after the release time, against 26 to 41. `gate::a_ticket_behind_a_hold_starts_as_soon_as_one_behind_a_reject` fails on that commit.
    - Not measured: what a person's `rule` or `rescore` shows. A `rescore` runs a held ticket's scorers again, and nothing else does that. Not measured: any statistic but these, more than twelve tickets a side, another machine.
  - The first answer that isn't `pending`, by `gate::measure_the_first_answer_at_the_release_time`, same machine, one run each. It asks whether "above 1.3 times the `pending` answers" tells a ticket that lapsed from one decided in time, for 48 tickets; 24 is what it gets when no ticket is above 1.3. A draft that wrote a log entry at a lapse: 47 of 48. A draft that wrote nothing, and copied its state only when a ticket had lapsed: 24 of 48 with small trial records, 47 of 48 with records that name 60,000 touched paths. With the state copied in every transaction: 25 and 24 of 48. Not measured: record sizes between those, many tickets, another machine, a network, an optimized build.
  - How long the gate takes to answer while a check or scorer uses its machine's processor or disk is not measured.
  - `pause`, and a server that is down, are both visible to the agent.
  - A deployment whose clock or load breaks D11 or D12 is not covered.
  - Settled by: the worker's writes kept from delaying answers, or a measurement on a deployment's hardware of what an agent can learn from answer times.
  - When: not set.
- **GQ7. Probing a check.** An agent can probe a check, such as decontamination, by submitting trials built to pass or fail it, at one evaluation each. The owner decided on 2026-12-11 that an inconclusive outcome reaches the agent as `reject` (`gate.reasons-private`), so only a `promote` tells it every check passed. What a budget lets it learn this way is `unknown`.
  - Settled by: an experiment with an agent built to probe.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ8. Vectors from two implementations.** Settled (owner, 2026-12-11): yes, for the parts a vector can pin. These are the operations of the files in `vectors/`, each of which both implementations run. The reference is `scripts/check.py`. Processes, HTTP and the state across calls have Rust tests only.
- **GQ9. A jump with no matching change.** The supplied design holds a big jump on the evaluations that comes with no matching drop in validation loss. Version 0.6 holds on `gain_ceiling` only.
  - Settled by: the owner, on a rule a vector can pin.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ10. Sealed suites.** The supplied design keeps a final set that is scored once, at release. A draft of version 0.1 had a sealed-suite command whose inputs, outputs and errors were unspecified (review of pull request #8), so it was left out.
  - Settled by: the owner, on a command with defined inputs, outputs and errors.
  - When: before a release is scored.
- **GQ11. The MCP result.** Settled by reading the specification's tools page (2026-12-11): a tool's output goes in `structuredContent`, with its JSON text as a text item of `content` (§6.1's `tools/call` result). The other values in §6.1's results were chosen with the code.
- **GQ12. Flags.** A `flags` policy key: commands run on a trial's diff. A failure holds the ticket (`flagged`); a flag never rejects or promotes.
  - Order: deterministic flags first, such as GQ9's jump rule or a second, disjoint held-out set. A learned flag, such as a fine-tuned verifier like CLM (github.com/Contrastive-LM/CLM), only once rulings from real runs exist to train and measure it.
  - Costs:
    - the agent writes what a flag reads;
    - a flagged ticket that no one rules in time is a reject (`gate.lapse`);
    - CLM truncates input past 2048 tokens by default, so a diff would be scored in chunks;
    - the trial record would need the diff as a hashed file.
  - Settled by: the owner.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ13. Call volume.** Only accepted submissions are budgeted. Every authenticated call is logged, so an agent can grow the log with calls to the other tools.
  - Settled by: the owner, on a cap a test can hold.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ14. The client.** Whether the RSI lab's agent client, goose, speaks MCP 2026-07-28 over Streamable HTTP with a bearer token isn't checked. Its documentation, read on 2026-12-11, didn't say.
  - Settled by: a run of that client against the gate.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ15. Checkpoints as files.** A checkpoint is one file (`gate.hash-before-run`). A model saved as a directory needs one file that stands for it, such as an archive or a manifest of hashes, which the scorer then reads.
  - Settled by: the owner, with the launcher's format.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ16. The log, for a second implementation.** Which entries agree with each other (`gate.state-from-log`), and each kind's body (`gate.log-entry`), are given by this crate's code, `State::apply` in `src/store.rs`, and not by rules. From this text alone, a second implementation of the server or the operator commands can't tell when a log is broken.
  - Settled by: rules and vectors for each kind's body and for each check `State::apply` makes.
  - When: before a second implementation of the server or the operator commands is written.
- **GQ17. Independent seeds.** Step 8 asks every seed to beat B, which means something only if the k checkpoints come from k independent runs. A trial's code writes its checkpoints before a record names them (D5), so it can make two of them the same file, by a copy or a link, or ignore its seed. The gate checks each checkpoint's hash, not whether two are the same file or how they were made: `gate::two_seeds_may_be_one_file` is a ticket decided `inconclusive` that becomes a `promote` when seed 1 is a link to seed 0.
  - Comparing the record's hashes doesn't settle it. A draft that refused a record giving two checkpoints the same `sha256` (the first commit of pull request #11, `44ccfb6`) was not kept: a copy with one byte added has another hash, and two runs can end in the same bytes. On one Mac, after `examples/toy/setup.py WORK`, `python3 -I examples/toy/launcher.py WORK trial ID --steps 500` trains two seeds from different starting weights and writes the same bytes for both; 200 and 400 steps write different ones. Not run on another machine.
  - Settled by: the owner, for example having the launcher rebuild a seed from its record.
  - When: before an agent first uses the gate on anything but the toy example.
- **GQ18. A stated bound.** The policy records values that a bound of the Ladder paper's kind might use: `held_out.items`, the target's `range`, `margin`, and `budget`'s `total` and `promotions`. Which values such a bound needs, and whether one holds for this gate, is not known. Version 0.6 states no bound, and `report` computes none. The paper's Theorem 3.1 (arXiv 1502.04585) is about its own mechanism. The last step of its proof, on page 7, is about the submission with the smallest true loss, for which the Ladder always releases an estimate. Here a failed check, a guard, step 8, the promote cap or a ruling can keep that submission from being promoted.
  - Settled by: a formula that a vector can pin, with each assumption it needs written as a deployment requirement, and a simulation that plants a known case and counts what the gate does with it.
  - When: before any document of the gate's states a number.
- **GQ19. What a bound would assume that nothing here requires.**
  - Some of them:
    - the baseline is chosen without this suite's scores; `gate.baseline` says when it is fixed, not how it is chosen;
    - a rotation's suite shares no example with an earlier one, while `get_history` shows the earlier epochs' tickets;
    - a person's `pause`, `rotate` and rulings don't follow the scores in a way the agent can see; the person's record has every seed's value (§7);
    - `checks` may be empty, so a policy may have no decontamination check.
  - Settled by: the owner, as rules or deployment requirements.
  - When: with GQ18.
- **GQ20. A cap on held tickets.** Settled (Claude, 2026-12-18; the changelog says on what footing): none. Since version 0.5 a held ticket keeps no later ticket waiting: each ticket's work starts at the release time of the one before it (`gate.ticket-order`).
- **GQ21. A lapse can't be undone.** A ticket that is held at its release time, or whose runs aren't done by then (a slow run, a server that was down), is a reject for good (`gate.lapse`). Nothing tells a person that a ticket is held but `report`. Whether a person should be able to promote such a ticket later, what the agent would then see, and how a person learns of a hold in time, are open.
  - Settled by: a decision, recorded with who made it.
  - When: not set.
- **GQ22. Telling the agent the release time.** `submit_trial` could return the ticket's release time, so that the agent needn't ask again before it. Whether that would tell the agent anything it can't work out is `unknown`.
  - Settled by: a decision, recorded with who made it.
  - When: not set.

## 11. Changelog

**v0.6**
- Claude decided this on 2026-12-18. The owner said yes that day to starting on GQ5, and had declined to make the call on §10's entries marked for the owner. This design was not put to the owner before it was built.
- `gate.log-verify`: `verify-log --head SEQ:SHA256` checks the log against a head recorded earlier, with two new reports, `head` and `short`. Without `--head`, `verify-log` is as it was.
- `gate.log-verify` now says what an exit status of 0 from `verify-log` means. §8 said "Only a head recorded elsewhere catches that" of a rewritten log; it now says from which line.
- GQ5 stays open: where a head is recorded, how often, and who checks the log against it are not decided.
- 31 new vectors in `vectors/log-verify.json`, and 43 in the new `vectors/log-head.json` for the form of `--head`'s value. 522 vectors.
- §10: GQ5 rewritten; GQ2, GQ3, GQ9 and GQ18 say "Version 0.6".

**v0.5**
- Claude chose this design on 2026-12-18. What the owner had said yes to that day was a different fix for what GQ6 showed of a hold: keeping the log's writes from delaying answers. This design was not put to the owner before it was built.
- `gate.ticket-order`: a ticket's work starts at the release time of the ticket before it, or when the ticket is accepted if that is later, whatever became of the ticket before it. Before, it started when the ticket before it had an outcome, so a second ticket's runs came at once behind a reject and at the release time behind a hold. An agent could tell the two apart by the times of its answers, and of requests with no token (GQ6).
- A log with an outcome sooner than the release time of the ticket before it is refused (`gate.state-from-log`). A v0.4 log in which a ticket got its outcome that soon is refused under v0.5.
- When the agent gets a decision is unchanged. A ticket accepted before the one ahead of it is released now has at most `release_seconds` for its runs and a person's ruling (D11).
- A review of the first draft, commit `03e777e`, measured that behind a hold no one had ruled the next ticket's work started at the worker's next poll, up to half a second after the release time (GQ6). A review of the second, `6ca323a`, found that the worker looked at a held ticket's release time and not at a decided one's when no ticket waited behind it. The worker now looks at the release time of the first ticket not yet released, whatever became of it (`server::tests::the_worker_waits_for_the_first_ticket_not_released`).
- Planted bugs that passed the tests: six of the first review's twelve, eight of the second's fifteen. Thirteen of those fourteen, written again for this code, each fail a test now. The other, a wait 150 ms longer behind a hold than behind a reject, was not planted again: the worker's rule is no longer told what became of a ticket, and no test would catch that wait written elsewhere.
- The rule the measurements print tried "held when above" only; it now tries both directions. The statistics on requests with no token came out differently for the author and for each reviewer; why is not known, and GQ6 no longer quotes them.
- §10: GQ6's entry on a hold is rewritten with both measurements, before and after; GQ12 loses a cost; GQ20's reason is updated; GQ2, GQ3, GQ9 and GQ18 say "Version 0.5".
- Tried and not kept: holding every answer to a set time. Neither its code nor its measurements are in the tree.
- Added on 2026-12-18, after crate 0.5.1 was released, with no rule changed: GQ17 says why comparing a record's hashes was drafted and not kept.

**v0.4**
- Claude decided these on 2026-12-18. The owner had said on 2026-12-17 that Claude would decide the design questions then in front of them, asking only for an interface the owner can follow, and on 2026-12-18 declined to make the call on §10's entries marked for the owner. That those words cover this design is Claude's reading.
  - The policy gains `release_seconds` (`gate.policy-strict`). New §5.6 and rules `gate.release` and `gate.lapse`: a ticket's decision reaches the agent at its release time, and a ticket that is held or undecided then is a reject, for good.
  - The agent's budget counts released promotes (`gate.budget`). A held ticket can be ruled or rescored only before its release time (`gate.held`, `gate.rescore`), and keeps later tickets waiting only until then (`gate.ticket-order`). `rotate` waits until every ticket is released (`gate.rotate`).
  - An entry's time must exist and not be earlier than the entry before it (§5.6), and `verify-log` reports one that is as `time` (`gate.log-entry`, `gate.log-verify`). Each accepted submission's entry carries the ticket's release time. A lapse has no entry, and neither has a run of a ticket's from its release time on (`gate.log-everything`). `report` shows release times, lapses and the time it is of (§7).
  - `get_decision`'s description says when it gives the best result (`gate.agent-surface`).
  - D11 and D12.
- A first draft of this version wrote a `lapse` entry to the log, and the answer after it took longer (GQ6). A file's hash could run past the release time and a run start after it. Both are changed, with `gate::a_lapse_writes_nothing` and `gate::a_hash_the_release_time_cuts_short_starts_no_run`.
- A second draft copied the gate's state only when a ticket had lapsed, which showed in the same way with large trial records (GQ6). The state is now copied in every transaction. A review of that draft also measured that a hold shows when a second ticket waits behind it. That is not changed: GQ6 states it.
- §10: GQ6 rewritten: what answer times show is open, with three measurements; GQ20 settled; GQ21 and GQ22 added; GQ12's costs updated; GQ2, GQ3, GQ9 and GQ18 say "Version 0.4".
- The owner said on 2026-12-18 that runs on the toy example are fine before §10's nine "before an agent first uses the gate" questions are settled. Those entries now say "on anything but the toy example".
- A v0.3 policy is refused under v0.4: it lacks `release_seconds` (`gate.policy-strict`). A v0.3 log holds its policy, so it is a broken log (`gate.state-from-log`).

**v0.3**
- Claude decided these on 2026-12-17; the owner delegated the decisions that day.
  - The policy gains `held_out.items`, and a `range` on the target and on each guard (`gate.policy-strict`, new rule `gate.range`). A value outside its range is a scorer error (`gate.scorer-io`). §3.1 names range bounds.
  - D10: the target is an average over the held-out examples, from a scorer that repeats.
  - The policy gains `budget.promotions` (new rule `gate.caps`). At the cap, a ticket that would be promoted is rejected (§5.1, steps 9 and 10), a ruled promote is refused (`gate.held`), the epoch accepts no submission and `total_left` is 0 (`gate.budget`). `report` shows each epoch's promotes (§7).
- Claude drafted a cap on held tickets and left it out after review (GQ20).
- §1's list names the promote cap. §10: GQ6 widened; GQ18, GQ19 and GQ20 added; GQ2, GQ3 and GQ9 say "Version 0.3".
- A v0.2 policy is refused under v0.3: it lacks the new keys (`gate.policy-strict`). A v0.2 log holds its policy, so it is a broken log (`gate.state-from-log`).

**v0.2**
- The code: this crate, its conformance vectors in `vectors/`, and the Python reference `scripts/check.py` (GQ8, owner, 2026-12-11).
- §6.1 and rule `gate.transport`: MCP over Streamable HTTP (GQ1, owner, 2026-12-11). Version 2026-07-28 only, the bearer token, the connection's limits and the tool result's form (GQ11) were chosen with the code, not by the owner.
- An inconclusive outcome reaches the agent as `reject` (GQ7, owner, 2026-12-11): `get_decision`'s statuses and description, and `gate.reasons-private`.
- The text of these rules changed or was added, mostly with details the code needed: `gate.policy-strict`, `gate.policy-metrics`, `gate.policy-unchanged`, `gate.exact`, `gate.result-form`, `gate.full-match`, `gate.json`, `gate.path`, `gate.trial-record`, `gate.hash-before-run`, `gate.scorer-io`, `gate.check-io`, `gate.refusals`, `gate.held`, `gate.baseline`, `gate.ticket-order`, `gate.state-from-log`, `gate.budget`, `gate.agent-surface`, `gate.descriptions`, `gate.reasons-private`, `gate.transport`, `gate.rotate`, `gate.pause`, `gate.rescore`, `gate.log-entry`, `gate.log-everything`, `gate.log-redact`, `gate.log-verify`. The diff of this file between the two versions is the whole change.
- `gate.budget`: the day is now the one when the gate answers the call; v0.1 said when the call arrives.
- `gate.log-redact`: v0.1's "The gate writes no such value anywhere else" is removed. A request, its answer, and an accepted trial record are logged with only the token's value replaced, so a value that `env` names in one of them is logged as it is.
- §2: the token. §7: the program and its `--state`; `report` and `verify-log` only read.
- §9: D2 adds the state directory, D3 updated, D6 adds the token, D8 and D9 added. §10: GQ1, GQ8 and GQ11 settled; GQ6 widened; GQ7 narrowed; GQ12 to GQ17 added.
- 2026-12-17: the crate moved to this repository from `crates/goodhart-gate/` in the Brightfield repository, and the Python reference from `scripts/goodhart-gate/check.py` there, at Brightfield commit `7aabf8c` (owner, 2026-12-17). The lines that changed are **Home**, **Code**, GQ8's path, the first entry of this list and this entry.

**v0.1**
- First draft. It covers:
  - the policy, fixed by hash, per epoch;
  - exact decimals, whole-string matching, JSON input and paths;
  - trial records with file hashes, scorers and checks with a timeout;
  - the outcome: Ladder-style, with seeds, guards and holds;
  - budgets and counts;
  - state rebuilt from the log;
  - the agent's four MCP tools and their descriptions;
  - the person's commands;
  - the hash-chained log, with secret values replaced;
  - the deployment requirements;
  - the open questions.
- Every rule is waiting for vectors. They come with the code (owner, 2026-12-11).
