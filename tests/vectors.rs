//! Runs every conformance vector in `vectors/` through this crate and compares the result with
//! the vector's `expected` value. `scripts/check.py`, an independent reference
//! in Python, runs the same files; a vector counts only when both agree (GQ8, owner
//! 2026-12-11).
//!
//! A vector file is `{"op": <name>, "vectors": [{"id", "rules", "input", "expected"}, ...]}`,
//! with an optional `note` per vector. Bytes in an input or output are `{"text": <string>}`, or
//! `{"hex": <lowercase hex>}` for bytes that aren't UTF-8 or that a string can't carry. An input
//! may add `"pad_to": n`: the bytes followed by spaces up to n bytes in all, for inputs near a
//! size limit.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use goodhart_gate::decide::{self, CheckResult, Hold, Outcome, Results, ScorerResult, Standing};
use goodhart_gate::decimal::{self, Direction, OverK};
use goodhart_gate::json::{self, Value};
use goodhart_gate::{chain, policy, release, runner, syntax, tally, tools};

fn vectors_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors")
}

pub fn vector_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(vectors_dir())
        .expect("vectors/ exists")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files
}

fn bytes(v: &Value) -> Vec<u8> {
    let pad_to = v
        .get("pad_to")
        .map(|p| p.as_integer().expect("pad_to") as usize);
    let form = if pad_to.is_some() { 2 } else { 1 };
    let mut out = if let Some(t) = v.get("text").and_then(Value::as_str) {
        t.as_bytes().to_vec()
    } else {
        let h = v
            .get("hex")
            .and_then(Value::as_str)
            .expect("bytes are {text} or {hex}");
        (0..h.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&h[i..i + 2], 16).expect("hex"))
            .collect()
    };
    assert_eq!(
        v.as_object().unwrap().len(),
        form,
        "bytes are {{text}} or {{hex}}, and an optional pad_to"
    );
    if let Some(n) = pad_to {
        assert!(n >= out.len(), "pad_to is at least the length");
        out.resize(n, b' ');
    }
    out
}

fn bytes_value(b: &[u8]) -> Value {
    match std::str::from_utf8(b) {
        Ok(t) => Value::obj([("text", Value::str(t))]),
        Err(_) => Value::obj([("hex", Value::str(policy::hex(b)))]),
    }
}

fn s(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{k} is a string"))
        .to_owned()
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k)
        .and_then(Value::as_integer)
        .unwrap_or_else(|| panic!("{k} is an integer"))
}

fn b(x: bool) -> Value {
    Value::Bool(x)
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|i| i.as_str().unwrap().to_owned())
        .collect()
}

/// A decimal as B is written: up to 13 integer digits (rule `gate.result-form`).
fn written(text: &str) -> i128 {
    decimal::parse_written(text).unwrap_or_else(|| panic!("{text:?} is a written result"))
}

fn run(op: &str, input: &Value) -> Value {
    match op {
        "decimal.parse" => match decimal::parse(&s(input, "text")) {
            Some(d) => Value::obj([
                ("outcome", Value::str("accept")),
                ("value", Value::str(OverK::of(d.scaled, 1).fraction())),
                ("digits", Value::int(d.digits as u64)),
            ]),
            None => Value::obj([("outcome", Value::str("reject"))]),
        },
        "decimal.mean-round" => {
            let values: Vec<_> = strings(input.get("values").unwrap())
                .iter()
                .map(|t| decimal::parse(t).unwrap())
                .collect();
            let margin = decimal::parse(&s(input, "margin")).unwrap();
            let dir = Direction::parse(&s(input, "direction")).unwrap();
            let mean = OverK::mean(&values);
            Value::obj([
                ("mean", Value::str(mean.fraction())),
                (
                    "best",
                    Value::str(decimal::write(
                        decimal::round(mean, margin, dir),
                        margin.digits,
                    )),
                ),
            ])
        }
        "policy.check" => {
            let raw = bytes(input.get("bytes").unwrap());
            match policy::parse(&raw) {
                Ok(_) => Value::obj([
                    ("outcome", Value::str("accept")),
                    ("sha256", Value::str(policy::hash(&raw))),
                ]),
                Err(_) => Value::obj([("outcome", Value::str("reject"))]),
            }
        }
        "submit" => {
            let records: BTreeMap<String, Vec<u8>> = input
                .get("records")
                .unwrap()
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), bytes(v)))
                .collect();
            let accepted: BTreeSet<String> = strings(input.get("accepted").unwrap())
                .into_iter()
                .collect();
            let bud = input.get("budget").unwrap();
            let ctx = tools::SubmitContext {
                available: input.get("available") == Some(&Value::Bool(true)),
                accepted: &accepted,
                seeds: n(input, "seeds") as u32,
                budget: tally::budget(
                    tally::Limits {
                        total: n(bud, "total"),
                        per_day: n(bud, "per_day"),
                        promotions: n(bud, "promotions"),
                    },
                    n(bud, "in_epoch"),
                    n(bud, "today"),
                    n(bud, "promotes"),
                ),
                token: input.get("token").and_then(Value::as_str).unwrap_or(""),
            };
            match tools::submit(&ctx, input.get("arguments").unwrap(), |id| {
                records.get(id).cloned()
            }) {
                tools::Submit::Refused(r) => Value::obj([("answer", tools::refused(r))]),
                tools::Submit::Accepted { .. } => Value::obj([("answer", Value::str("accepted"))]),
            }
        }
        "arguments" => {
            let args = input.get("arguments").unwrap();
            match s(input, "tool").as_str() {
                "get_decision" => match tools::ticket_argument(args) {
                    Some(t) => Value::obj([("ticket", Value::int(t))]),
                    None => tools::refused("input"),
                },
                "get_budget" | "get_history" => {
                    if tools::empty_argument(args) {
                        Value::obj([("outcome", Value::str("accept"))])
                    } else {
                        tools::refused("input")
                    }
                }
                other => panic!("no tool {other}"),
            }
        }
        "budget" => {
            let epoch = n(input, "epoch");
            let now = s(input, "now");
            let calls = input.get("accepted").unwrap().as_array().unwrap();
            let in_epoch = calls.iter().filter(|c| n(c, "epoch") == epoch).count() as u64;
            let today = calls
                .iter()
                .filter(|c| tally::utc_day(&s(c, "time")) == tally::utc_day(&now))
                .count() as u64;
            let limits = tally::Limits {
                total: n(input, "total"),
                per_day: n(input, "per_day"),
                promotions: n(input, "promotions"),
            };
            // `promotes` holds the release time of each of the epoch's promoted tickets.
            let promotes = strings(input.get("promotes").unwrap());
            let released = release::promotes(&now, promotes.iter().map(String::as_str));
            let r = tally::budget(limits, in_epoch, today, released);
            Value::obj([
                ("accept", b(r.accept)),
                ("total_left", Value::int(r.total_left)),
                ("today_left", Value::int(r.today_left)),
            ])
        }
        "release.time" => {
            let previous = input.get("previous").and_then(Value::as_str);
            let r = release::time(
                &s(input, "submitted"),
                previous,
                n(input, "release_seconds"),
            );
            Value::obj([("release", r.map(Value::str).unwrap_or(Value::Null))])
        }
        "release.status" => {
            let outcome = match s(input, "outcome").as_str() {
                "undecided" => None,
                "held" => Some(Outcome::Hold(Hold::parse("gain-ceiling").unwrap())),
                "promote" => Some(Outcome::Promote),
                "reject" => Some(Outcome::Reject),
                "inconclusive" => Some(Outcome::Inconclusive),
                other => panic!("outcome {other}"),
            };
            let status = release::status(&s(input, "now"), &s(input, "release"), outcome);
            Value::obj([("status", Value::str(status))])
        }
        "count" => {
            let promoted: Vec<bool> = input
                .get("promoted")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| *v == Value::Bool(true))
                .collect();
            Value::obj([(
                "counts",
                Value::Array(
                    tally::counts(&promoted)
                        .into_iter()
                        .map(|(a, c)| Value::Array(vec![Value::int(a), Value::int(c)]))
                        .collect(),
                ),
            )])
        }
        "decide" => decide_vector(input),
        "scorer-output" => {
            let metrics = strings(input.get("metrics").unwrap());
            let exit = input.get("exit").unwrap().as_integer().map(|e| e as i32);
            let timed_out = input.get("timed_out") == Some(&Value::Bool(true));
            let out = bytes(input.get("stdout").unwrap());
            // No policy here, so no metric has a range (rule `gate.range`).
            scorer_value(runner::scorer_values(
                &metrics,
                &BTreeMap::new(),
                exit,
                timed_out,
                &out,
            ))
        }
        "scorer-range" => {
            let p = policy::parse(&bytes(input.get("policy").unwrap())).expect("a valid policy");
            let metrics = &p.scorers[n(input, "scorer") as usize].metrics;
            let ranges = p.ranges();
            let runs = input.get("runs").unwrap().as_array().unwrap();
            let results = runs.iter().map(|run| {
                assert!(run.has_exactly(&["exit", "timed_out", "stdout"]));
                let exit = run.get("exit").unwrap().as_integer().map(|e| e as i32);
                let timed_out = run.get("timed_out") == Some(&Value::Bool(true));
                let out = bytes(run.get("stdout").unwrap());
                scorer_value(runner::scorer_values(
                    metrics, &ranges, exit, timed_out, &out,
                ))
            });
            Value::obj([("results", Value::Array(results.collect()))])
        }
        "check-status" => {
            let exit = input.get("exit").unwrap().as_integer().map(|e| e as i32);
            let timed_out = input.get("timed_out") == Some(&Value::Bool(true));
            let r = match runner::check_result(exit, timed_out) {
                CheckResult::Pass => "pass",
                CheckResult::Fail => "fail",
                CheckResult::Error => "error",
                CheckResult::HashMismatch => unreachable!(),
            };
            Value::obj([("result", Value::str(r))])
        }
        "log.verify" => match chain::verify_against(
            &bytes(input.get("bytes").unwrap()),
            input.get("head").map(|h| {
                (
                    h.get("seq").unwrap().as_integer().unwrap(),
                    h.get("sha256").unwrap().as_str().unwrap(),
                )
            }),
        ) {
            Ok(v) => Value::obj([
                ("outcome", Value::str("ok")),
                ("entries", Value::int(v.entries.len() as u64)),
                (
                    "head",
                    match v.head {
                        Some((seq, h)) => {
                            Value::obj([("seq", Value::int(seq)), ("sha256", Value::str(h))])
                        }
                        None => Value::Null,
                    },
                ),
            ]),
            Err(e) => Value::obj([
                ("outcome", Value::str("broken")),
                ("line", Value::int(e.line as u64)),
                ("reason", Value::str(e.reason)),
            ]),
        },
        "log.head" => Value::obj([(
            "head",
            match chain::recorded_head(&s(input, "text")) {
                Some((seq, h)) => Value::obj([("seq", Value::int(seq)), ("sha256", Value::str(h))]),
                None => Value::Null,
            },
        )]),
        "log.redact" => {
            let env: Vec<(String, String)> = input
                .get("env")
                .unwrap()
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect();
            let out = chain::redact(&bytes(input.get("bytes").unwrap()), &env);
            Value::obj([("bytes", bytes_value(&out))])
        }
        "path.under" => {
            let p = s(input, "path");
            let q = s(input, "entry");
            let (pv, qv) = (syntax::relative_path(&p), syntax::relative_path(&q));
            Value::obj([
                ("path_valid", b(pv)),
                ("entry_valid", b(qv)),
                (
                    "under",
                    if pv && qv {
                        b(syntax::under(&p, &q))
                    } else {
                        Value::Null
                    },
                ),
            ])
        }
        other => panic!("no operation {other}"),
    }
}

/// A scorer run's result, as the `scorer-output` and `scorer-range` operations give it.
fn scorer_value(values: Option<BTreeMap<String, String>>) -> Value {
    match values {
        Some(values) => Value::obj([
            ("outcome", Value::str("values")),
            (
                "values",
                Value::Object(
                    values
                        .into_iter()
                        .map(|(k, t)| (k, Value::str(t)))
                        .collect(),
                ),
            ),
        ]),
        None => Value::obj([("outcome", Value::str("error"))]),
    }
}

fn decide_vector(input: &Value) -> Value {
    let p = policy::parse(&bytes(input.get("policy").unwrap())).expect("a valid policy");
    let k = p.seeds as i128;
    let guard_baselines = input
        .get("guard_baselines")
        .unwrap()
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, vals)| {
            let vals: Vec<_> = strings(vals)
                .iter()
                .map(|t| decimal::parse(t).unwrap())
                .collect();
            assert_eq!(vals.len() as i128, k, "a baseline has k values");
            (name.clone(), OverK::mean(&vals))
        })
        .collect();
    let standing = Standing {
        best: written(&s(input, "best")),
        guard_baselines,
        promotes: n(input, "promotes"),
    };
    let checks = strings(input.get("checks").unwrap())
        .iter()
        .map(|c| match c.as_str() {
            "pass" => CheckResult::Pass,
            "fail" => CheckResult::Fail,
            "error" => CheckResult::Error,
            "hash-mismatch" => CheckResult::HashMismatch,
            other => panic!("check result {other}"),
        })
        .collect();
    let scorers = input
        .get("scorers")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|runs| {
            runs.as_array()
                .unwrap()
                .iter()
                .map(|r| match r {
                    Value::String(t) if t == "error" => ScorerResult::Error,
                    Value::String(t) if t == "hash-mismatch" => ScorerResult::HashMismatch,
                    Value::Object(m) => ScorerResult::Values(
                        m.iter()
                            .map(|(k, v)| (k.clone(), decimal::parse(v.as_str().unwrap()).unwrap()))
                            .collect(),
                    ),
                    other => panic!("scorer result {other:?}"),
                })
                .collect()
        })
        .collect();
    let results = Results { checks, scorers };
    let touched = strings(input.get("touched_paths").unwrap());
    let d = decide::decide(&p, &standing, &touched, &results);
    let hold = match d.outcome {
        decide::Outcome::Hold(h) => Value::str(h.name()),
        _ => Value::Null,
    };
    Value::obj([
        ("outcome", Value::str(d.outcome.name())),
        ("hold", hold),
        ("step", Value::int(d.step as u64)),
        ("best", Value::str(decimal::write(d.best, p.margin.digits))),
        ("status", Value::str(d.outcome.agent_status())),
        (
            "may_rule_promote",
            b(decide::may_rule_promote(&p, &standing, &results)),
        ),
    ])
}

/// Objects compared without regard to member order.
fn normal(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut m: Vec<_> = m.iter().map(|(k, v)| (k.clone(), normal(v))).collect();
            m.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(m)
        }
        Value::Array(items) => Value::Array(items.iter().map(normal).collect()),
        other => other.clone(),
    }
}

#[test]
fn every_vector_matches_its_expected_value() {
    let mut failures = Vec::new();
    let mut total = 0;
    for path in vector_files() {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let doc = json::parse(&fs::read(&path).unwrap()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            doc.has_exactly(&["op", "vectors"]),
            "{name}: op and vectors"
        );
        let op = s(&doc, "op");
        let mut ids = BTreeSet::new();
        for v in doc.get("vectors").unwrap().as_array().unwrap() {
            total += 1;
            let id = s(v, "id");
            assert!(ids.insert(id.clone()), "{name}: {id} twice");
            let keys_ok = v.has_exactly(&["id", "rules", "input", "expected"])
                || v.has_exactly(&["id", "rules", "input", "expected", "note"]);
            assert!(
                keys_ok,
                "{name}/{id}: id, rules, input, expected and an optional note"
            );
            let actual = run(&op, v.get("input").unwrap());
            let expected = v.get("expected").unwrap();
            if normal(&actual) != normal(expected) {
                failures.push(format!(
                    "{name}/{id}:\n  expected {}\n  actual   {}",
                    expected.to_json(),
                    actual.to_json()
                ));
            }
        }
    }
    assert!(total > 0, "no vectors found");
    assert!(
        failures.is_empty(),
        "{} of {total} vectors failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
    println!("{total} vectors matched");
}
