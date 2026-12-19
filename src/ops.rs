//! The person's commands (§7). Each refused command logs why, changes nothing else, and
//! returns `Err` (rule `gate.operator-refusal`). `report` and `verify-log` only read.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::chain;
use crate::decide::{self, Outcome};
use crate::decimal::{self, OverK};
use crate::json::Value;
use crate::policy::{self, Policy};
use crate::release;
use crate::runner;
use crate::server::ran_fields;
use crate::store::{self, State, Status, Store, Txn};
use crate::tally;

fn refuse(t: &mut Txn<'_>, command: &str, reason: String) -> Result<Value, String> {
    t.append(
        "refusal",
        Value::obj([
            ("command", Value::str(command)),
            ("reason", Value::str(&reason)),
        ]),
    )?;
    Err(reason)
}

/// Runs `f` under the log's lock; an `Err` from it is logged as the command's refusal.
fn command(
    state_dir: &Path,
    name: &str,
    f: impl FnOnce(&mut Txn<'_>) -> Result<Value, String>,
) -> Result<Value, String> {
    let mut store = Store::open(state_dir)?;
    store.transact(|t| match f(t) {
        Ok(v) => Ok(v),
        Err(reason) => refuse(t, name, reason),
    })?
}

/// `register`: starts epoch 1 (rule `gate.baseline`).
pub fn register(
    state_dir: &Path,
    policy_path: &Path,
    baseline: &[PathBuf],
) -> Result<Value, String> {
    start_epoch(state_dir, "register", policy_path, baseline)
}

/// `rotate`: starts the next epoch (rule `gate.rotate`).
pub fn rotate(state_dir: &Path, policy_path: &Path, baseline: &[PathBuf]) -> Result<Value, String> {
    start_epoch(state_dir, "rotate", policy_path, baseline)
}

fn may_start(s: &State, kind: &str, now: &str) -> Result<u64, String> {
    match kind {
        "register" if !s.epochs.is_empty() => Err("an epoch exists; use rotate".into()),
        "rotate" if s.epochs.is_empty() => Err("no epoch exists; use register".into()),
        "rotate" if s.first_open().is_some() => {
            Err("a ticket is undecided or held; rotate waits until every ticket is decided".into())
        }
        // Rule gate.release: an epoch ends once every ticket is released. Release times rise
        // with the ticket number, so the last ticket's is the latest.
        "rotate"
            if s.tickets
                .last()
                .is_some_and(|t| !release::released(now, &t.release)) =>
        {
            let t = s.tickets.last().expect("checked");
            Err(format!(
                "ticket {} is not released until {}; rotate waits until every ticket is released",
                t.number, t.release
            ))
        }
        _ => Ok(s.epochs.len() as u64 + 1),
    }
}

fn start_epoch(
    state_dir: &Path,
    kind: &str,
    policy_path: &Path,
    baseline: &[PathBuf],
) -> Result<Value, String> {
    let mut store = Store::open(state_dir)?;
    let fail = |store: &mut Store, reason: String| -> Result<Value, String> {
        store.transact(|t| refuse(t, kind, reason))?
    };
    let (bytes, path) =
        match fs::read(policy_path).and_then(|b| Ok((b, fs::canonicalize(policy_path)?))) {
            Ok(x) => x,
            Err(e) => return fail(&mut store, format!("reading the policy: {e}")),
        };
    let path = path.display().to_string();
    let policy = match policy::parse(&bytes) {
        Ok(p) => p,
        Err(e) => return fail(&mut store, format!("the policy is refused: {e}")),
    };
    let epoch = match store.transact(|t| may_start(t.state(), kind, t.now()))? {
        Ok(n) => n,
        Err(e) => return fail(&mut store, e),
    };
    if baseline.len() != policy.seeds as usize {
        return fail(
            &mut store,
            format!(
                "{} baseline checkpoints for seeds = {}",
                baseline.len(),
                policy.seeds
            ),
        );
    }
    let mut files = Vec::new();
    for b in baseline {
        let Some(p) = fs::canonicalize(b).ok().map(|p| p.display().to_string()) else {
            return fail(&mut store, format!("{}: not found", b.display()));
        };
        let Some(sha) = runner::hash_file(&p) else {
            return fail(&mut store, format!("{p}: not a readable file"));
        };
        files.push((p, sha));
    }

    // Score the baseline checkpoints with the policy's scorers, logging every run.
    let env = runner::env_values(&policy.env);
    let timeout = Duration::from_secs(policy.timeout_seconds);
    // Rule gate.range: a baseline's value outside its metric's range is a scorer error too.
    let ranges = policy.ranges();
    let mut values: BTreeMap<String, Vec<decimal::Decimal>> = BTreeMap::new();
    let mut erred = false;
    for (i, scorer) in policy.scorers.iter().enumerate() {
        for (seed, (path, sha)) in files.iter().enumerate() {
            let ran = runner::run(&scorer.argv, path, &env, timeout);
            let got = ran.scorer(&scorer.metrics, &ranges);
            let mut body = vec![
                ("ticket".to_owned(), Value::Null),
                ("epoch".to_owned(), Value::int(epoch)),
                ("what".to_owned(), Value::str("scorer")),
                ("index".to_owned(), Value::int(i as u64)),
                ("seed".to_owned(), Value::int(seed as u64)),
                (
                    "argv".to_owned(),
                    Value::Array(scorer.argv.iter().map(Value::str).collect()),
                ),
                ("file".to_owned(), Value::str(path)),
                ("sha256".to_owned(), Value::str(sha)),
                (
                    "result".to_owned(),
                    Value::str(if got.is_some() { "values" } else { "error" }),
                ),
            ];
            body.extend(ran_fields(&ran, &env));
            store.transact(|t| t.append("run", Value::Object(body)))??;
            match got {
                Some(v) => {
                    for (k, t) in v {
                        values
                            .entry(k)
                            .or_default()
                            .push(decimal::parse(&t).expect("checked"));
                    }
                }
                None => erred = true,
            }
        }
    }
    if erred {
        return fail(&mut store, "a scorer erred on a baseline checkpoint".into());
    }
    let target = OverK::mean(&values[&policy.target.name]);
    let best = decimal::round(target, policy.margin, policy.target.direction);
    let guard_baselines: Vec<(String, Value)> = policy
        .guards
        .iter()
        .map(|g| {
            (
                g.name.clone(),
                Value::str(OverK::mean(&values[&g.name]).fraction()),
            )
        })
        .collect();
    let policy_text = String::from_utf8(bytes.clone()).expect("gate.json");
    let body = Value::obj([
        ("epoch", Value::int(epoch)),
        ("policy_path", Value::str(&path)),
        ("policy_sha256", Value::str(policy::hash(&bytes))),
        ("policy", Value::str(policy_text)),
        (
            "baseline",
            Value::Array(
                files
                    .iter()
                    .map(|(p, h)| Value::obj([("path", Value::str(p)), ("sha256", Value::str(h))]))
                    .collect(),
            ),
        ),
        (
            "best",
            Value::str(decimal::write(best, policy.margin.digits)),
        ),
        ("guard_baselines", Value::Object(guard_baselines)),
    ]);
    store.transact(|t| match may_start(t.state(), kind, t.now()) {
        Ok(n) if n == epoch => {
            if let Err(e) = t.append(kind, body.clone()) {
                return refuse(t, kind, e);
            }
            Ok(Value::obj([
                ("epoch", Value::int(epoch)),
                (
                    "best",
                    Value::str(decimal::write(best, policy.margin.digits)),
                ),
            ]))
        }
        Ok(_) => refuse(t, kind, "another epoch started meanwhile".into()),
        Err(e) => refuse(t, kind, e),
    })?
}

pub fn pause(state_dir: &Path) -> Result<Value, String> {
    command(state_dir, "pause", |t| {
        if t.state().paused {
            return Err("already paused".into());
        }
        t.append("pause", Value::obj([]))?;
        Ok(Value::obj([("paused", Value::Bool(true))]))
    })
}

pub fn resume(state_dir: &Path) -> Result<Value, String> {
    command(state_dir, "resume", |t| {
        if !t.state().paused {
            return Err("not paused".into());
        }
        t.append("resume", Value::obj([]))?;
        Ok(Value::obj([("paused", Value::Bool(false))]))
    })
}

/// Why a ticket can't be ruled or rescored: it lapsed (rule `gate.lapse`), or `otherwise`.
fn not_held(tk: &store::Ticket, otherwise: &str) -> String {
    match tk.status {
        Status::Decided { lapsed: true, .. } => format!(
            "ticket {} lapsed at its release time, {}",
            tk.number, tk.release
        ),
        _ => format!("ticket {} {otherwise}", tk.number),
    }
}

/// `rule`: rules a held ticket `promote` or `reject` (rule `gate.held`).
pub fn rule(state_dir: &Path, ticket: u64, promote: bool) -> Result<Value, String> {
    command(state_dir, "rule", |t| {
        let s = t.state();
        let tk = s.ticket(ticket).ok_or(format!("no ticket {ticket}"))?;
        let Status::Held { hold, results } = &tk.status else {
            return Err(not_held(tk, "isn't held"));
        };
        let e = &s.epochs[tk.epoch as usize - 1];
        let standing = s.standing(tk.epoch).expect("its epoch");
        let best = if promote {
            if standing.promotes >= e.policy.promotions {
                return Err("the epoch has its budget.promotions promotes".into());
            }
            if !decide::may_rule_promote(&e.policy, &standing, results) {
                return Err(
                    "a ruled promote needs every check passed, no error, no guard regression, and the mean and every seed better than B by more than the margin".into(),
                );
            }
            decide::ruled_best(&e.policy, results).expect("values exist")
        } else {
            e.best
        };
        let digits = e.policy.margin.digits;
        let body = Value::obj([
            ("ticket", Value::int(ticket)),
            ("epoch", Value::int(tk.epoch)),
            ("policy_sha256", Value::str(&e.policy_sha256)),
            ("hold", Value::str(hold.name())),
            (
                "ruling",
                Value::str(if promote { "promote" } else { "reject" }),
            ),
            ("best", Value::str(decimal::write(best, digits))),
        ]);
        t.append("ruling", body)?;
        Ok(Value::obj([
            ("ticket", Value::int(ticket)),
            ("best", Value::str(decimal::write(best, digits))),
        ]))
    })
}

/// `rescore`: makes a ticket held for `hash-mismatch`, `check-error` or `scorer-error`
/// undecided again; the server reruns its checks and scorers (rule `gate.rescore`).
pub fn rescore(state_dir: &Path, ticket: u64) -> Result<Value, String> {
    command(state_dir, "rescore", |t| {
        let tk = t
            .state()
            .ticket(ticket)
            .ok_or(format!("no ticket {ticket}"))?;
        match tk.status {
            Status::Held { hold, .. } if hold.rescorable() => {}
            _ => {
                return Err(not_held(
                    tk,
                    "isn't held for hash-mismatch, check-error or scorer-error",
                ));
            }
        }
        t.append("rescore", Value::obj([("ticket", Value::int(ticket))]))?;
        Ok(Value::obj([("ticket", Value::int(ticket))]))
    })
}

/// `verify-log` (rule `gate.log-verify`): `Ok` with the head, or `Err` with the first broken
/// line.
pub fn verify_log(state_dir: &Path) -> Result<Value, Value> {
    verify_log_against(state_dir, None)
}

/// `verify-log --head`: `verify_log`, against a head recorded earlier when one is given. A
/// pass then also carries `recorded`, the head it was checked against.
pub fn verify_log_against(state_dir: &Path, recorded: Option<(u64, &str)>) -> Result<Value, Value> {
    let bytes = store::read_log(state_dir)
        .map_err(|e| Value::obj([("error", Value::str(e.to_string()))]))?;
    match chain::verify_against(&bytes, recorded) {
        Ok(v) => {
            let mut members = vec![
                ("outcome".to_owned(), Value::str("ok")),
                ("entries".to_owned(), Value::int(v.entries.len() as u64)),
                ("head".to_owned(), head(v.head)),
            ];
            if let Some((seq, hash)) = recorded {
                members.push(("recorded".to_owned(), head(Some((seq, hash.to_owned())))));
            }
            Ok(Value::Object(members))
        }
        Err(b) => Err(Value::obj([
            ("outcome", Value::str("broken")),
            ("line", Value::int(b.line as u64)),
            ("reason", Value::str(b.reason)),
        ])),
    }
}

fn head(h: Option<(u64, String)>) -> Value {
    match h {
        Some((seq, sha)) => Value::obj([("seq", Value::int(seq)), ("sha256", Value::str(sha))]),
        None => Value::Null,
    }
}

/// `report`: everything the log holds, for people (§7).
pub fn report(state_dir: &Path) -> Result<Value, String> {
    let bytes = store::read_log(state_dir).map_err(|e| e.to_string())?;
    let v = chain::verify(&bytes).map_err(|b| format!("log line {}: {}", b.line, b.reason))?;
    let mut state = State::default();
    let mut runs: BTreeMap<Option<u64>, Vec<Value>> = BTreeMap::new();
    let mut baseline_runs: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    // Baseline runs belong to the `register` or `rotate` logged after them or, when that command
    // was refused, to its refusal.
    let mut pending: Vec<Value> = Vec::new();
    let mut decisions: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut refusals = Vec::new();
    let mut calls = 0u64;
    for e in &v.entries {
        state
            .apply(e)
            .map_err(|why| format!("log line {}: {why}", e.seq + 1))?;
        let ticket = e.body.get("ticket").and_then(Value::as_integer);
        match e.kind.as_str() {
            "run" => match ticket {
                Some(_) => runs.entry(ticket).or_default().push(e.body.clone()),
                None => pending.push(e.body.clone()),
            },
            "register" | "rotate" => {
                let epoch = e.body.get("epoch").and_then(Value::as_integer).unwrap_or(0);
                baseline_runs.insert(epoch, std::mem::take(&mut pending));
            }
            "outcome" | "ruling" | "rescore" => {
                let mut b = e.body.clone();
                if let Value::Object(m) = &mut b {
                    m.insert(0, ("kind".to_owned(), Value::str(&e.kind)));
                    m.insert(1, ("time".to_owned(), Value::str(&e.time)));
                }
                decisions.entry(ticket.unwrap_or(0)).or_default().push(b);
            }
            "refusal" => {
                let mut b = e.body.clone();
                let command = b.get("command").and_then(Value::as_str);
                if matches!(command, Some("register" | "rotate"))
                    && let Value::Object(m) = &mut b
                {
                    m.push((
                        "runs".to_owned(),
                        Value::Array(std::mem::take(&mut pending)),
                    ));
                }
                refusals.push(b);
            }
            "call" => calls += 1,
            _ => {}
        }
    }
    // Rule gate.lapse: a ticket open at its release time lapsed then. The log has no entry for
    // it, so the report reads the clock (or the last entry's time, when the clock is behind).
    let clock = crate::clock::of(state_dir).now();
    let now = if clock < state.last {
        state.last.clone()
    } else {
        clock
    };
    state.lapse_to(&now);
    for t in &state.tickets {
        if matches!(t.status, Status::Decided { lapsed: true, .. }) {
            decisions.entry(t.number).or_default().push(Value::obj([
                ("kind", Value::str("lapse")),
                ("time", Value::str(&t.release)),
            ]));
        }
    }
    let mut counts = BTreeMap::new();
    for epoch in &state.epochs {
        let tickets: Vec<_> = state
            .tickets
            .iter()
            .filter(|t| t.epoch == epoch.number)
            .collect();
        let promoted: Vec<bool> = tickets
            .iter()
            .map(|t| {
                matches!(
                    t.status,
                    Status::Decided {
                        outcome: Outcome::Promote,
                        ..
                    }
                )
            })
            .collect();
        for (t, c) in tickets.iter().zip(tally::counts(&promoted)) {
            counts.insert(t.number, c);
        }
    }
    let epochs = state
        .epochs
        .iter()
        .map(|e| {
            Value::obj([
                ("epoch", Value::int(e.number)),
                ("policy_path", Value::str(&e.policy_path)),
                ("policy_sha256", Value::str(&e.policy_sha256)),
                (
                    "best",
                    Value::str(decimal::write(e.best, e.policy.margin.digits)),
                ),
                (
                    "guard_baselines",
                    Value::Object(
                        e.guard_baselines
                            .iter()
                            .map(|(k, m)| (k.clone(), Value::str(m.fraction())))
                            .collect(),
                    ),
                ),
                ("accepted", Value::int(e.accepted)),
                // The epoch's promotes, ruled ones included (§7, rule gate.caps).
                ("promotes", Value::int(e.promotes)),
                (
                    "baseline_runs",
                    Value::Array(baseline_runs.remove(&e.number).unwrap_or_default()),
                ),
            ])
        })
        .collect();
    let tickets = state
        .tickets
        .iter()
        .map(|t| {
            let policy: &Policy = &state.epochs[t.epoch as usize - 1].policy;
            let (screened, since) = counts.get(&t.number).copied().unwrap_or((0, 0));
            let (status, best) = match &t.status {
                Status::Undecided => ("undecided", Value::Null),
                Status::Held { .. } => ("held", Value::Null),
                Status::Decided { best, .. } => (
                    "decided",
                    Value::str(decimal::write(*best, policy.margin.digits)),
                ),
            };
            Value::obj([
                ("ticket", Value::int(t.number)),
                ("epoch", Value::int(t.epoch)),
                ("trial_id", Value::str(&t.trial_id)),
                (
                    "parent_id",
                    t.record
                        .parent_id
                        .clone()
                        .map(Value::str)
                        .unwrap_or(Value::Null),
                ),
                (
                    "touched_paths",
                    Value::Array(t.record.touched_paths.iter().map(Value::str).collect()),
                ),
                ("state", Value::str(status)),
                // Rule gate.release: when the agent sees its decision, and until when a
                // person may rule it.
                ("release", Value::str(&t.release)),
                ("best", best),
                ("screened", Value::int(screened)),
                ("since_promote", Value::int(since)),
                (
                    "decisions",
                    Value::Array(decisions.remove(&t.number).unwrap_or_default()),
                ),
                (
                    "runs",
                    Value::Array(runs.remove(&Some(t.number)).unwrap_or_default()),
                ),
            ])
        })
        .collect();
    Ok(Value::obj([
        ("head", head(v.head)),
        // The time the report is of: tickets are lapsed or not as of it.
        ("now", Value::str(&now)),
        ("paused", Value::Bool(state.paused)),
        ("calls", Value::int(calls)),
        ("epochs", Value::Array(epochs)),
        ("tickets", Value::Array(tickets)),
        ("refusals", Value::Array(refusals)),
        // Baseline runs that no command logged after them, as when it stopped before the end.
        ("other_runs", Value::Array(pending)),
    ]))
}
