# goodhart-gate

A gate between an optimizer and its held-out evaluations.

An agent that changes a model, and keeps the changes that score better, is an optimizer aimed
at its evaluations. The gate is meant to be the only way such an agent learns how a model
scores on held-out data. The agent reaches it as an MCP server. A person runs it from the
command line.

```
agent ──MCP──▶ gate ──runs──▶ scorers and checks on held-out data
                ▲
person ─────────┘ command line
```

The agent names a trial. It doesn't hand over the model: a launcher that the agent doesn't
control trains each trial and writes its record where the gate reads it (§2, §4). The only
launcher in this repository is the toy one in `examples/toy/`.

**Status:** contract Draft v0.6, crate 0.6.0, on crates.io. An agent has been run against
the toy example only, under v0.3 (`docs/first-agent-run.md`). SPEC.md §10 lists what is still
open, with nine questions marked for before an agent first uses the gate on anything but the
toy example.

`SPEC.md` is the contract and the source of truth: the rules (`rule:gate.*`), what a
deployment must provide, and the open questions (GQ-numbered). Its §2 defines the terms used
below.

## What it does

- Answers each accepted submission with `pending`, and from the ticket's release time on
  with `promote` or `reject` and the best result, rounded. The release time is fixed when
  the submission is accepted, so it doesn't move with what the gate found (§5.6). No tool
  says which check or scorer decided, or that a ticket was held (§6). A ticket's work starts
  at the release time of the ticket before it, whatever became of that ticket (§5.3). How
  long an answer takes is not hidden, and what an agent can learn from it is open (GQ6).
- Compares against a policy and a baseline that a person registered first (§3, §5.2).
- Counts accepted submissions and caps them, for each epoch and each day, and caps an
  epoch's promotes (§5.1, §5.4, §5.5).
- Holds a ticket for a person when it touches a protected path, a file's hash doesn't match,
  a check or scorer errs, or the gain is past a ceiling (§5.1). A hold that no one rules by
  the release time is a reject, for good (§5.6).
- Keeps a hash-chained log (§8).

## What it doesn't do

- It doesn't isolate itself. §9 lists what a deployment must provide, and this code can't
  check it.
- It doesn't stop leaks. Each answer still tells the agent something about the held-out
  data. How much an agent can learn within a budget is not known (§1, GQ18).
- It doesn't merge anything. A `promote` makes the trial the epoch's new best (§1).

## The agent's side

Four MCP tools, over Streamable HTTP at the path `/mcp`, in protocol version 2026-07-28 only,
with a bearer token (§6, §6.1):

| Tool | What it returns |
|---|---|
| `submit_trial` | a ticket |
| `get_decision` | `pending` until the ticket's release time, then `promote` or `reject` and the best result |
| `get_budget` | evaluations left, in total and today |
| `get_history` | every ticket so far, with its decision |

Each can answer with a refusal instead (§6).

## The person's side

```
goodhart-gate serve      --state DIR --trials DIR --listen ADDR   (token from GOODHART_GATE_TOKEN)
goodhart-gate register   --state DIR --policy FILE --baseline FILE [--baseline FILE]...
goodhart-gate rotate     --state DIR --policy FILE --baseline FILE [--baseline FILE]...
goodhart-gate pause      --state DIR
goodhart-gate resume     --state DIR
goodhart-gate rule       --state DIR --ticket N (--promote | --reject)
goodhart-gate rescore    --state DIR --ticket N
goodhart-gate report     --state DIR
goodhart-gate verify-log --state DIR [--head SEQ:SHA256]
```

`serve` is the server (§6.1); §7 says what the other eight do. §3 gives the policy file and §4
the trial record.

`verify-log` prints the log's head: `seq`, the number of its last entry counted from 0 (one
less than `entries`), and `sha256`, that line's hash. Keep the two where no one who can write
the log can change them, and give them back later as `--head SEQ:SHA256`. A log rewritten at
or before that entry, or cut off before it, then fails the check (§8). What was written after
the head you give isn't covered. A pass with `--head` also prints `recorded`, the head it was
checked against.

## Installing it

From crates.io:

```sh
cargo install --locked goodhart-gate
```

Or from this repository, at the tag of this version:

```sh
cargo install --locked --git https://github.com/via-balaena/goodhart-gate --tag v0.6.0
```

This puts `goodhart-gate` in Cargo's bin directory. Cargo asks for Rust 1.96 or newer; the
gate is tested on 1.96.0 only.

## Building it

```sh
cargo build --release --locked
```

The binary is `target/release/goodhart-gate`. It builds on Unix only (SPEC.md, "Code").

## Trying it

```sh
cargo build --locked
python3 -I examples/toy/demo.py
```

This runs one pass through the gate on one machine, with a toy model, and prints the agent's
answers and parts of the person's record. `examples/toy/README.md` walks through it. It isn't
a deployment: nothing there keeps an agent from the held-out data, the scorer or the check
(§9).

`docs/plan.md` has the first end-to-end test with a real model that is planned.

## Where it came from

Until 2026-12-17 this was `crates/goodhart-gate/` and `scripts/goodhart-gate/` in
[via-balaena/brightfield](https://github.com/via-balaena/brightfield). The first commit here
is those files as of Brightfield commit `7aabf8c`. Their earlier history, with each review
finding and its referent, is in Brightfield's pull requests
[#8](https://github.com/via-balaena/brightfield/pull/8) (the contract) and
[#10](https://github.com/via-balaena/brightfield/pull/10) (the code).

## Checks

`.github/workflows/quality-gate.yml` runs these on the compiler `rust-toolchain.toml` pins:

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo build --all-targets --locked
cargo test --locked
python3 -I scripts/check.py vectors
python3 -I examples/toy/demo.py
scripts/package-check.sh
```

A conformance vector counts only when the crate and `scripts/check.py`, an independent
reference in Python, agree on it (SPEC.md, GQ8).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
