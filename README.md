# goodhart-gate

A gate between an optimizing agent and its held-out evaluations.

An agent that changes a model, and keeps the changes that score better, is an optimizer aimed
at its evaluations. The gate is meant to be the only way such an agent learns how a model
scores on held-out data. The agent reaches it as an MCP server. A person runs it from the
command line.

```
agent ──MCP──▶ gate ──runs──▶ scorers and checks on held-out data
                ▲
person ─────────┘ command line
```

**Status:** contract Draft v0.3, crate 0.3.0, unpublished. No agent has used it yet. SPEC.md
§10 lists what is still open before one does.

`SPEC.md` is the contract and the source of truth: the rules (`rule:gate.*`), what a
deployment must provide, and the open questions (GQ-numbered). Each line below names the
section it comes from.

## What it does

- Answers each submission with `promote` or `reject`, and the best result so far, rounded.
  It doesn't say which check or scorer decided, or that a ticket was held (§6).
- Compares against a policy and a baseline that a person registered first (§3, §5.2).
- Counts submissions and caps them, for each epoch and each day, and caps an epoch's
  promotes (§5.1, §5.4).
- Holds a ticket for a person when it touches a protected path, a file's hash doesn't match,
  a check or scorer errs, or the gain is past a ceiling (§5.1).
- Keeps a hash-chained log (§8).

## What it doesn't do

- It doesn't isolate itself. Running it where the agent can't reach its files is the
  deployment's job, and this code can't check it (§9).
- It doesn't stop leaks. Each answer still tells the agent something about the held-out
  data. How much an agent can learn within a budget is not known (§1, GQ18).
- It doesn't merge anything. A `promote` makes the trial the epoch's new best (§1).

## The agent's side

Four MCP tools, over Streamable HTTP at the path `/mcp`, in protocol version 2026-07-28, with
a bearer token (§6, §6.1):

| Tool | What it returns |
|---|---|
| `submit_trial` | a ticket, or a refusal |
| `get_decision` | `pending`, `promote` or `reject`, and the best result once decided |
| `get_budget` | evaluations left, in total and today |
| `get_history` | every ticket so far, with its decision |

## The person's side

```
goodhart-gate serve      --state DIR --trials DIR --listen ADDR   (token from GOODHART_GATE_TOKEN)
goodhart-gate register   --state DIR --policy FILE --baseline FILE...
goodhart-gate rotate     --state DIR --policy FILE --baseline FILE...
goodhart-gate pause      --state DIR
goodhart-gate resume     --state DIR
goodhart-gate rule       --state DIR --ticket N (--promote | --reject)
goodhart-gate rescore    --state DIR --ticket N
goodhart-gate report     --state DIR
goodhart-gate verify-log --state DIR
```

§7 says what each does. The policy file is §3's table, and a trial's record is §4's.

## Building it

```sh
cargo build --release --locked
```

The binary is `target/release/goodhart-gate`. It builds on Unix only (SPEC.md, "Code").

There is no worked example yet. `docs/plan.md` has the first end-to-end test that is planned.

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
```

A conformance vector counts only when the crate and `scripts/check.py`, an independent
reference in Python, agree on it (SPEC.md, GQ8).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
