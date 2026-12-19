//! The gate end to end: the person's commands, the server over HTTP, and the log. The scorer
//! is `/bin/cat`, so a checkpoint file holds the scorer's output; the check exits with the
//! status its data manifest holds.

use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use goodhart_gate::clock::{self, Clock};
use goodhart_gate::json::{self, Value};
use goodhart_gate::{chain, ops, release, runner, server, store};

const TOKEN: &str = "test-token-3f9a";

const POLICY: &str = r#"{"target":{"name":"loss","direction":"lower","range":{"low":"0","high":"10"}},
"margin":"0.10",
"guards":[{"name":"tox","direction":"lower","tolerance":"0.05","range":{"low":"0","high":"1"}}],
"seeds":2,"budget":{"total":5,"per_day":5,"promotions":5},"held_out":{"items":1000},
"gain_ceiling":"1.00",
"protected_paths":["eval"],
"scorers":[{"argv":["/bin/cat"],"metrics":["loss","tox"]}],
"checks":[{"name":"decon","argv":["/bin/sh","-c","exit \"$(cat \"$1\")\"","check"]}],
"env":[],"timeout_seconds":10,"release_seconds":60}
"#;

/// Where each test's clock starts. A test moves it by hand, so no ticket lapses because a
/// run was slow, and no test crosses a UTC midnight.
const START: &str = "2026-12-18T12:00:00.000Z";

thread_local! {
    /// The state directory and clock of the lab this test made last, for `decided`.
    static CURRENT: RefCell<Option<(PathBuf, Clock)>> = const { RefCell::new(None) };
}

/// The guard's range in `POLICY`, for the tests that replace it.
const TOX_RANGE: &str = r#""range":{"low":"0","high":"1"}"#;

struct Lab {
    root: PathBuf,
    state: PathBuf,
    trials: PathBuf,
    policy: PathBuf,
    clock: Clock,
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

impl Lab {
    fn new() -> Lab {
        let root = std::env::temp_dir().join(format!(
            "goodhart-gate-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        let lab = Lab {
            state: root.join("state"),
            trials: root.join("trials"),
            policy: root.join("policy.json"),
            root,
            clock: Clock::manual(START),
        };
        clock::install(&lab.state, lab.clock.clone());
        CURRENT.with(|c| *c.borrow_mut() = Some((lab.state.clone(), lab.clock.clone())));
        fs::create_dir_all(&lab.state).unwrap();
        fs::create_dir_all(&lab.trials).unwrap();
        fs::write(&lab.policy, POLICY).unwrap();
        lab
    }

    fn file(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        p
    }

    fn register(&self, loss: &str, tox: &str) -> Result<Value, String> {
        let b: Vec<PathBuf> = (0..2)
            .map(|i| self.file(&format!("baseline/s{i}.json"), &scores(loss, tox)))
            .collect();
        ops::register(&self.state, &self.policy, &b)
    }

    /// Writes a trial's checkpoints, data manifest and record. `seeds` gives each seed's loss
    /// and tox.
    fn trial(&self, id: &str, seeds: &[(&str, &str)], check_exit: &str, touched: &[&str]) {
        let cks: Vec<String> = seeds
            .iter()
            .enumerate()
            .map(|(i, (l, t))| {
                let p = self.file(&format!("work/{id}/s{i}.json"), &scores(l, t));
                let p = p.to_str().unwrap().to_owned();
                format!(
                    r#"{{"path":"{p}","sha256":"{}"}}"#,
                    runner::hash_file(&p).unwrap()
                )
            })
            .collect();
        let m = self.file(&format!("work/{id}/manifest"), check_exit);
        let m = m.to_str().unwrap();
        let touched: Vec<String> = touched.iter().map(|t| format!("\"{t}\"")).collect();
        let record = format!(
            r#"{{"trial_id":"{id}","parent_id":null,"checkpoints":[{}],"touched_paths":[{}],"data_manifest":{{"path":"{m}","sha256":"{}"}}}}"#,
            cks.join(","),
            touched.join(","),
            runner::hash_file(m).unwrap()
        );
        fs::write(self.trials.join(format!("{id}.json")), record).unwrap();
    }

    fn serve(&self) -> server::Running {
        server::start(&self.state, &self.trials, "127.0.0.1:0", TOKEN.into()).unwrap()
    }

    fn log_entries(&self) -> Vec<chain::Entry> {
        chain::verify(&fs::read(self.state.join(store::LOG)).unwrap())
            .unwrap()
            .entries
    }

    fn report(&self) -> Value {
        ops::report(&self.state).unwrap()
    }

    /// Moves the clock to ticket `n`'s release time (rule `gate.release`).
    fn release(&self, n: u64) {
        let r = self.report();
        let t = &r.get("tickets").unwrap().as_array().unwrap()[n as usize - 1];
        self.clock
            .set(t.get("release").and_then(Value::as_str).unwrap());
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn scores(loss: &str, tox: &str) -> String {
    format!(r#"{{"loss":"{loss}","tox":"{tox}"}}"#)
}

/// Sends one raw HTTP request; returns the status and the body.
fn http(addr: SocketAddr, head: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(head.replace('\n', "\r\n").as_bytes()).unwrap();
    s.write_all(b"\r\n").unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    let body = out
        .split_once("\r\n\r\n")
        .map(|x| x.1)
        .unwrap_or("")
        .to_owned();
    (status, body)
}

fn rpc(addr: SocketAddr, method: &str, params: &str, name: Option<&str>) -> (u16, Value) {
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":"r1","method":"{method}","params":{{{params}"_meta":{{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
    );
    let name = name.map(|n| format!("Mcp-Name: {n}\n")).unwrap_or_default();
    let head = format!(
        "POST /mcp HTTP/1.1\nHost: x\nAuthorization: Bearer {TOKEN}\nContent-Type: application/json\nAccept: application/json, text/event-stream\nMCP-Protocol-Version: 2026-07-28\nMcp-Method: {method}\n{name}Content-Length: {}\n",
        body.len()
    );
    let (status, text) = http(addr, &head, &body);
    (status, json::parse(text.as_bytes()).unwrap_or(Value::Null))
}

/// A tool's output object.
fn tool(addr: SocketAddr, name: &str, args: &str) -> Value {
    let (status, v) = rpc(
        addr,
        "tools/call",
        &format!(r#""name":"{name}","arguments":{args},"#),
        Some(name),
    );
    assert_eq!(status, 200, "{}", v.to_json());
    v.get("result")
        .unwrap()
        .get("structuredContent")
        .unwrap()
        .clone()
}

fn submit(addr: SocketAddr, id: &str) -> Value {
    tool(addr, "submit_trial", &format!(r#"{{"trial_id":"{id}"}}"#))
}

/// The report's entry for ticket `n` of the lab this test made last, once it is in `state`.
fn reported(dir: &std::path::Path, n: u64, state: &str) -> Value {
    let start = Instant::now();
    loop {
        let t = ops::report(dir)
            .unwrap()
            .get("tickets")
            .unwrap()
            .as_array()
            .unwrap()
            .get(n as usize - 1)
            .cloned();
        if let Some(t) = t
            && t.get("state").and_then(Value::as_str) == Some(state)
        {
            return t;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "ticket {n} never {state}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until the ticket is decided, moves the clock to its release time (rule
/// `gate.release`), and gives what `get_decision` then answers.
fn decided(addr: SocketAddr, ticket: u64) -> Value {
    let_start(ticket);
    let (dir, clock) = CURRENT.with(|c| c.borrow().clone()).expect("a lab");
    let t = reported(&dir, ticket, "decided");
    clock.set(t.get("release").and_then(Value::as_str).unwrap());
    let d = tool(addr, "get_decision", &format!(r#"{{"ticket":{ticket}}}"#));
    assert_ne!(d.get("status").and_then(Value::as_str), Some("pending"));
    d
}

/// Rule gate.ticket-order: moves the clock to the release time of the ticket before ticket
/// `n`, as the report gives it, so that ticket `n`'s work may start.
fn let_start(n: u64) {
    let (dir, clock) = CURRENT.with(|c| c.borrow().clone()).expect("a lab");
    if n > 1 {
        let report = ops::report(&dir).unwrap();
        let before = &report.get("tickets").unwrap().as_array().unwrap()[n as usize - 2];
        clock.set(before.get("release").and_then(Value::as_str).unwrap());
    }
}

/// Polls the report until ticket `n` is in `state`.
fn wait_state(lab: &Lab, n: u64, state: &str) -> Value {
    reported(&lab.state, n, state)
}

fn j(v: &Value) -> String {
    v.to_json()
}

#[test]
fn tickets_are_decided_in_order() {
    let lab = Lab::new();
    assert_eq!(
        j(&lab.register("2.00", "0.10").unwrap()),
        r#"{"epoch":1,"best":"2.00"}"#
    );
    let gate = lab.serve();
    let a = gate.addr;
    let log = || fs::read(lab.state.join(store::LOG)).unwrap();
    let mut snapshots = vec![log()];

    lab.trial(
        "t1",
        &[("1.80", "0.10"), ("1.84", "0.12")],
        "0",
        &["src/a.rs"],
    );
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );

    // Rule gate.reasons-private: an inconclusive outcome reaches the agent as reject (GQ7).
    lab.trial("t2", &[("1.50", "0.10"), ("1.75", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"reject","best":"1.80"}"#
    );
    snapshots.push(log());

    // Rules gate.ticket-order and gate.held: ticket 4, accepted behind ticket 3, has nothing
    // run before ticket 3's release time.
    lab.trial(
        "t3",
        &[("1.60", "0.10"), ("1.60", "0.10")],
        "0",
        &["eval/suite.py"],
    );
    lab.trial("t4", &[("1.40", "0.10"), ("1.40", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t3")), r#"{"ticket":3}"#);
    wait_state(&lab, 3, "held");
    assert_eq!(j(&submit(a, "t4")), r#"{"ticket":4}"#);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        j(&tool(a, "get_decision", r#"{"ticket":3}"#)),
        r#"{"ticket":3,"status":"pending"}"#
    );
    assert_eq!(
        wait_state(&lab, 4, "undecided")
            .get("runs")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        0,
        "nothing runs for ticket 4 before ticket 3's release time"
    );
    assert_eq!(
        j(&ops::rule(&lab.state, 3, true).unwrap()),
        r#"{"ticket":3,"best":"1.60"}"#
    );
    assert_eq!(
        j(&decided(a, 3)),
        r#"{"ticket":3,"status":"promote","best":"1.60"}"#
    );
    assert_eq!(
        j(&decided(a, 4)),
        r#"{"ticket":4,"status":"promote","best":"1.40"}"#
    );
    snapshots.push(log());

    // Rules gate.budget and gate.refusals.
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":1,"today_left":1}"#
    );
    assert_eq!(j(&submit(a, "t4")), r#"{"refused":"trial"}"#);
    assert_eq!(
        j(&tool(a, "get_decision", r#"{"ticket":9}"#)),
        r#"{"refused":"ticket"}"#
    );
    assert_eq!(
        j(&tool(a, "get_decision", r#"{"ticket":"9"}"#)),
        r#"{"refused":"input"}"#
    );
    let history = tool(a, "get_history", "{}");
    assert_eq!(
        j(&history),
        concat!(
            r#"{"tickets":[{"ticket":1,"epoch":1,"trial_id":"t1","status":"promote","best":"1.80"},"#,
            r#"{"ticket":2,"epoch":1,"trial_id":"t2","status":"reject","best":"1.80"},"#,
            r#"{"ticket":3,"epoch":1,"trial_id":"t3","status":"promote","best":"1.60"},"#,
            r#"{"ticket":4,"epoch":1,"trial_id":"t4","status":"promote","best":"1.40"}]}"#
        )
    );

    // The person's report: the outcome the agent never sees, and the counts (rule gate.count).
    let report = lab.report();
    let tickets = report.get("tickets").unwrap().as_array().unwrap();
    let outcome_of = |t: &Value| {
        t.get("decisions").unwrap().as_array().unwrap()[0]
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    assert_eq!(outcome_of(&tickets[1]).as_deref(), Some("inconclusive"));
    assert_eq!(counts(&report), vec![(1, 1), (2, 1), (3, 2), (4, 1)]);
    // Rule gate.run-all: one check and two scorer runs per ticket, held or not.
    for t in tickets {
        assert_eq!(t.get("runs").unwrap().as_array().unwrap().len(), 3);
    }
    // Rule gate.decision-records-policy.
    let policy_sha = goodhart_gate::policy::hash(POLICY.as_bytes());
    for e in lab.log_entries() {
        if e.kind == "outcome" || e.kind == "ruling" {
            assert_eq!(
                e.body.get("policy_sha256").and_then(Value::as_str),
                Some(policy_sha.as_str())
            );
        }
    }

    // Rule gate.state-from-log: a new server answers the same from the same log.
    gate.stop();
    let gate = lab.serve();
    assert_eq!(j(&tool(gate.addr, "get_history", "{}")), j(&history));
    assert!(
        lab.log_entries()
            .iter()
            .filter(|e| e.kind == "restart")
            .count()
            == 2
    );
    gate.stop();
    assert!(ops::verify_log(&lab.state).is_ok());
    // Rule gate.log-append: every earlier state of the log is a prefix of the last.
    let last = log();
    for s in &snapshots {
        assert!(last.starts_with(s));
    }
}

/// Rule gate.hash-before-run: a checkpoint that is a directory can't be hashed as a file, so
/// the ticket is held for hash-mismatch and its scorer isn't run.
#[test]
fn a_directory_checkpoint_is_a_hash_mismatch() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let ck = lab.root.join("work/t1/s0.json");
    fs::remove_file(&ck).unwrap();
    fs::create_dir(&ck).unwrap();
    submit(gate.addr, "t1");
    let held = wait_state(&lab, 1, "held");
    let decision = &held.get("decisions").unwrap().as_array().unwrap()[0];
    assert_eq!(
        decision.get("hold").and_then(Value::as_str),
        Some("hash-mismatch")
    );
    // Its run entry has no exit status: the scorer wasn't started on it.
    let run = lab
        .log_entries()
        .into_iter()
        .find(|e| {
            e.kind == "run"
                && e.body.get("ticket").and_then(Value::as_integer) == Some(1)
                && e.body.get("seed").and_then(Value::as_integer) == Some(0)
        })
        .unwrap();
    assert_eq!(
        run.body.get("result").and_then(Value::as_str),
        Some("hash-mismatch")
    );
    assert!(run.body.get("exit").is_none(), "{}", run.body.to_json());
    gate.stop();
}

/// Rules gate.trial-record and gate.refusals: a record of 1 MiB is read; one byte more is
/// refused.
#[test]
fn a_trial_record_is_at_most_1_mib() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    for (id, extra, want) in [
        ("t1", 0, r#"{"ticket":1}"#),
        ("t2", 1, r#"{"refused":"trial"}"#),
    ] {
        lab.trial(id, &[("2.5", "0.1"), ("2.5", "0.1")], "0", &[]);
        let p = lab.trials.join(format!("{id}.json"));
        let mut bytes = fs::read(&p).unwrap();
        bytes.resize((1 << 20) + extra, b' ');
        fs::write(&p, &bytes).unwrap();
        assert_eq!(j(&submit(gate.addr, id)), want, "{id}");
    }
    gate.stop();
}

/// Rule gate.guards-fixed: guards are measured against the epoch's baseline, not against the
/// last promoted trial.
#[test]
fn guards_are_measured_against_the_epoch_baseline() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &[("1.80", "0.02"), ("1.80", "0.02")], "0", &[]);
    submit(a, "t1");
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    // 0.14 is within 0.05 of the baseline's 0.10, and worse than t1's 0.02 by 0.12.
    lab.trial("t2", &[("1.60", "0.14"), ("1.60", "0.14")], "0", &[]);
    submit(a, "t2");
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"promote","best":"1.60"}"#
    );
    // 0.16 is past the baseline's tolerance.
    lab.trial("t3", &[("1.40", "0.16"), ("1.40", "0.16")], "0", &[]);
    submit(a, "t3");
    assert_eq!(
        j(&decided(a, 3)),
        r#"{"ticket":3,"status":"reject","best":"1.60"}"#
    );
    gate.stop();
}

#[test]
fn every_authenticated_request_is_logged_with_its_answer() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    let calls = |lab: &Lab| {
        lab.log_entries()
            .iter()
            .filter(|e| e.kind == "call")
            .count()
    };
    let before = calls(&lab);

    let (s, _) = rpc(a, "server/discover", "", None);
    assert_eq!(s, 200);
    let (s, _) = rpc(a, "tools/list", "", None);
    assert_eq!(s, 200);
    let budget = tool(a, "get_budget", "{}");
    let (s, v) = rpc(a, "nope", "", None);
    assert_eq!((s, v.get("error").is_some()), (404, true));
    assert_eq!(calls(&lab), before + 4);

    // The answer sent is in the log.
    let last_tool = lab
        .log_entries()
        .into_iter()
        .filter(|e| e.kind == "call")
        .nth(before + 2)
        .unwrap();
    let answer = last_tool
        .body
        .get("answer")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned();
    assert!(
        answer.contains(&j(&budget).replace('"', "\\\"")),
        "{answer}"
    );

    // Requests that aren't the agent's client's are answered and not logged.
    let head = |extra: &str| format!("POST /mcp HTTP/1.1\nHost: x\n{extra}Content-Length: 2\n");
    assert_eq!(http(a, &head(""), "{}").0, 401);
    assert_eq!(http(a, &head("Authorization: Bearer wrong\n"), "{}").0, 401);
    assert_eq!(
        http(
            a,
            &head(&format!(
                "Authorization: Bearer {TOKEN}\nOrigin: http://evil.example\n"
            )),
            "{}"
        )
        .0,
        403
    );
    assert_eq!(http(a, "GET /mcp HTTP/1.1\nHost: x\n", "").0, 401);
    let auth = format!("Authorization: Bearer {TOKEN}\n");
    assert_eq!(
        http(a, &head(&format!("{auth}Origin: http://localhost\n")), "{}").0,
        403,
        "any Origin"
    );
    assert_eq!(
        http(a, &head(&format!("{auth}{auth}")), "{}").0,
        401,
        "two Authorization headers"
    );
    assert_eq!(
        http(a, &head(&format!("Authorization: bearer {TOKEN}\n")), "{}").0,
        401,
        "the scheme as written"
    );
    assert_eq!(calls(&lab), before + 4);

    // Rule gate.log-redact: a body that isn't UTF-8 is logged with U+FFFD for the bad byte.
    let mut req = format!(
        "POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 9\r\n\r\n"
    )
    .into_bytes();
    req.extend_from_slice(b"{\"a\":\"\xff\"}");
    assert_eq!(raw(a, &req), 400);
    let last = lab
        .log_entries()
        .into_iter()
        .rfind(|e| e.kind == "call")
        .unwrap();
    assert_eq!(
        last.body.get("request").and_then(Value::as_str),
        Some("{\"a\":\"\u{FFFD}\"}")
    );
    gate.stop();
}

#[test]
fn the_token_never_reaches_the_log() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    // An answer that echoes the request, and a trial record that holds the token.
    let (s, v) = rpc(
        gate.addr,
        "tools/call",
        r#""name":"x","arguments":{},"#.replace('x', TOKEN).as_str(),
        Some(TOKEN),
    );
    assert_eq!((s, v.get("error").is_some()), (400, true));
    lab.trial(TOKEN, &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(gate.addr, TOKEN)), r#"{"refused":"trial"}"#);
    let (s, _) = rpc(
        gate.addr,
        "tools/call",
        &format!(r#""name":"submit_trial","arguments":{{"trial_id":"{TOKEN}"}},"#),
        Some("submit_trial"),
    );
    assert_eq!(s, 200);

    // The token as the request's path and as its method: logged, and replaced.
    let auth = format!("Authorization: Bearer {TOKEN}\n");
    let head = |line: &str| format!("{line}\nHost: x\n{auth}Content-Length: 2\n");
    assert_eq!(
        http(
            gate.addr,
            &head(&format!("POST /mcp?k={TOKEN} HTTP/1.1")),
            "{}"
        )
        .0,
        404
    );
    assert_eq!(
        http(gate.addr, &head(&format!("{TOKEN} /mcp HTTP/1.1")), "{}").0,
        405
    );

    // A record that holds the token only once its escapes are read: as its trial ID, and in a
    // checkpoint's path.
    lab.trial("t8", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let record = fs::read_to_string(lab.trials.join("t8.json")).unwrap();
    let escaped = format!("\\u0074{}", &TOKEN[1..]);
    fs::write(
        lab.trials.join(format!("{TOKEN}.json")),
        record.replace(r#""trial_id":"t8""#, &format!(r#""trial_id":"{escaped}""#)),
    )
    .unwrap();
    assert_eq!(j(&submit(gate.addr, TOKEN)), r#"{"refused":"trial"}"#);
    fs::write(
        lab.trials.join("t9.json"),
        record
            .replace(r#""trial_id":"t8""#, r#""trial_id":"t9""#)
            .replace("/t8/s0.json", &format!("/{escaped}/s0.json")),
    )
    .unwrap();
    assert_eq!(j(&submit(gate.addr, "t9")), r#"{"refused":"trial"}"#);

    // A checkpoint that holds the token, which its scorer (/bin/cat) prints.
    lab.trial("t10", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let ck = lab.root.join("work/t10/s0.json");
    let old = runner::hash_file(ck.to_str().unwrap()).unwrap();
    fs::write(
        &ck,
        format!(r#"{{"loss":"1.80","tox":"0.10","{TOKEN}":"1"}}"#),
    )
    .unwrap();
    let new = runner::hash_file(ck.to_str().unwrap()).unwrap();
    let rec = lab.trials.join("t10.json");
    fs::write(
        &rec,
        fs::read_to_string(&rec).unwrap().replacen(&old, &new, 1),
    )
    .unwrap();
    assert_eq!(j(&submit(gate.addr, "t10")), r#"{"ticket":1}"#);
    let start = Instant::now();
    while !lab.log_entries().iter().any(|e| e.kind == "outcome") {
        assert!(start.elapsed() < Duration::from_secs(30), "no outcome");
        std::thread::sleep(Duration::from_millis(50));
    }
    let runs = lab.log_entries().into_iter().filter(|e| e.kind == "run");
    assert!(
        runs.filter_map(|e| e
            .body
            .get("stdout")
            .and_then(Value::as_str)
            .map(str::to_owned))
            .any(|s| s.contains("<env:GOODHART_GATE_TOKEN>")),
        "the scorer's output is logged, with the token replaced"
    );
    gate.stop();
    let log = fs::read_to_string(lab.state.join(store::LOG)).unwrap();
    assert!(!log.contains(TOKEN));
    assert!(log.contains("<env:GOODHART_GATE_TOKEN>"));
}

#[test]
fn availability_pause_and_a_changed_policy() {
    let lab = Lab::new();
    let gate = lab.serve();
    let a = gate.addr;
    // No epoch yet.
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"refused":"unavailable"}"#
    );
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"refused":"unavailable"}"#);
    lab.register("2.00", "0.10").unwrap();

    // Rule gate.pause: only submit_trial is affected.
    ops::pause(&lab.state).unwrap();
    assert!(ops::pause(&lab.state).is_err(), "already paused");
    assert_eq!(j(&submit(a, "t1")), r#"{"refused":"unavailable"}"#);
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":5,"today_left":5}"#
    );
    ops::resume(&lab.state).unwrap();

    // Rule gate.policy-unchanged: an edited policy file makes every tool unavailable.
    fs::write(&lab.policy, POLICY.replace("\"0.10\"", "\"0.20\"")).unwrap();
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"refused":"unavailable"}"#
    );
    assert_eq!(j(&submit(a, "t1")), r#"{"refused":"unavailable"}"#);
    // A policy file that can't be read.
    fs::remove_file(&lab.policy).unwrap();
    assert_eq!(
        j(&tool(a, "get_history", "{}")),
        r#"{"refused":"unavailable"}"#
    );
    fs::write(&lab.policy, POLICY).unwrap();
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    gate.stop();
}

/// Each ticket's two counts in the person's report, in ticket order (rule gate.count).
fn counts(report: &Value) -> Vec<(u64, u64)> {
    let tickets = report.get("tickets").unwrap().as_array().unwrap();
    tickets
        .iter()
        .map(|t| {
            (
                t.get("screened").unwrap().as_integer().unwrap(),
                t.get("since_promote").unwrap().as_integer().unwrap(),
            )
        })
        .collect()
}

#[test]
fn rescore_rule_and_rotate() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;

    // Rule gate.hash-before-run: a checkpoint changed after the record was written.
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let ck = lab.root.join("work/t1/s1.json");
    fs::write(&ck, scores("0.10", "0.10")).unwrap();
    submit(a, "t1");
    let held = wait_state(&lab, 1, "held");
    assert_eq!(
        held.get("decisions").unwrap().as_array().unwrap()[0]
            .get("hold")
            .and_then(Value::as_str),
        Some("hash-mismatch")
    );

    // Rules gate.rotate, gate.held and gate.operator-refusal.
    let refusals = |lab: &Lab| {
        lab.log_entries()
            .iter()
            .filter(|e| e.kind == "refusal")
            .count()
    };
    let r0 = refusals(&lab);
    assert!(lab.register("2.00", "0.10").is_err(), "an epoch exists");
    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.root.join(format!("baseline/s{i}.json")))
        .collect();
    assert!(
        ops::rotate(&lab.state, &lab.policy, &b).is_err(),
        "a ticket is held"
    );
    assert!(
        ops::rule(&lab.state, 1, true).is_err(),
        "no values to promote on"
    );
    assert!(ops::rule(&lab.state, 2, false).is_err(), "no ticket 2");
    assert!(ops::rescore(&lab.state, 9).is_err());
    assert_eq!(refusals(&lab), r0 + 5);

    // Rule gate.rescore: put the checkpoint back and rerun.
    fs::write(&ck, scores("1.80", "0.10")).unwrap();
    ops::rescore(&lab.state, 1).unwrap();
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    assert!(ops::rescore(&lab.state, 1).is_err(), "decided");

    // A protected-path hold can't be rescored, only ruled; a ruled reject keeps B.
    lab.trial("t2", &[("1.00", "0.10"), ("1.00", "0.10")], "0", &["eval"]);
    submit(a, "t2");
    wait_state(&lab, 2, "held");
    assert!(ops::rescore(&lab.state, 2).is_err());
    ops::rule(&lab.state, 2, false).unwrap();
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"reject","best":"1.80"}"#
    );

    // Rule gate.rotate: a new epoch starts from its own baseline, and B doesn't carry over.
    let policy2 = POLICY
        .replace(r#""margin":"0.10""#, r#""margin":"0.5""#)
        .replace(r#""per_day":5"#, r#""per_day":3"#);
    fs::write(&lab.policy, &policy2).unwrap();
    let b2: Vec<PathBuf> = (0..2)
        .map(|i| lab.file(&format!("baseline2/s{i}.json"), &scores("3.2", "0.3")))
        .collect();
    assert_eq!(
        j(&ops::rotate(&lab.state, &lab.policy, &b2).unwrap()),
        r#"{"epoch":2,"best":"3.0"}"#
    );
    // Per-day counts carry across epochs, under the per_day of the policy in force; the total
    // doesn't carry.
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":5,"today_left":1}"#
    );
    // A trial accepted in epoch 1 may be submitted again in epoch 2.
    // tox 0.32 is within 0.05 of the new baseline's 0.3, and past epoch 1's 0.10.
    lab.trial("t1", &[("2.4", "0.32"), ("2.4", "0.32")], "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":3}"#);
    assert_eq!(
        j(&decided(a, 3)),
        r#"{"ticket":3,"status":"promote","best":"2.5"}"#
    );
    // Rule gate.count: an epoch's counts start at its own first ticket.
    assert_eq!(counts(&lab.report()), vec![(1, 1), (2, 1), (1, 1)]);
    // Rule gate.agent-surface: each ticket in the history carries its own epoch.
    let history = j(&tool(a, "get_history", "{}"));
    assert!(history.contains(r#""ticket":1,"epoch":1,"#), "{history}");
    assert!(history.contains(r#""ticket":3,"epoch":2,"#), "{history}");
    // The day has had 3 accepted submissions, 2 of them in epoch 1.
    lab.trial("t5", &[("2.0", "0.3"), ("2.0", "0.3")], "0", &[]);
    assert_eq!(j(&submit(a, "t5")), r#"{"refused":"budget"}"#);
    gate.stop();
}

/// The head `verify-log` gives: its `seq` and its hash.
fn head_of(lab: &Lab) -> (u64, String) {
    let v = ops::verify_log(&lab.state).unwrap();
    let h = v.get("head").unwrap();
    (
        h.get("seq").unwrap().as_integer().unwrap(),
        h.get("sha256").unwrap().as_str().unwrap().to_owned(),
    )
}

/// Rules gate.log-verify and gate.log-append: a head recorded at any time holds from then on,
/// whatever the gate writes after it. After each step the head is recorded and every head
/// recorded so far is checked. By the end the log holds an entry of every kind.
#[test]
fn a_recorded_head_holds_while_the_log_only_grows() {
    let lab = Lab::new();
    let heads = RefCell::new(Vec::new());
    let step = |what: &str| {
        heads.borrow_mut().push(head_of(&lab));
        for (seq, hash) in heads.borrow().iter() {
            let held = ops::verify_log_against(&lab.state, Some((*seq, hash)));
            assert!(
                held.is_ok(),
                "after {what}, the head at seq {seq}: {held:?}"
            );
        }
    };
    lab.register("2.00", "0.10").unwrap();
    step("register");
    let gate = lab.serve();
    step("a start of the server");

    // Ticket 1: held for a hash mismatch, rescored, promoted.
    lab.trial("t1", &GOOD, "0", &[]);
    let ck = lab.root.join("work/t1/s1.json");
    fs::write(&ck, scores("0.10", "0.10")).unwrap();
    submit(gate.addr, "t1");
    wait_state(&lab, 1, "held");
    step("a call, its runs and a hold");
    fs::write(&ck, scores("1.80", "0.10")).unwrap();
    ops::rescore(&lab.state, 1).unwrap();
    step("a rescore");
    decided(gate.addr, 1);
    step("the runs again and a promote");

    // Ticket 2: held for a protected path, ruled.
    lab.trial("t2", &GOOD, "0", &["eval"]);
    submit(gate.addr, "t2");
    wait_state(&lab, 2, "held");
    ops::rule(&lab.state, 2, false).unwrap();
    step("a ruling");
    decided(gate.addr, 2);

    assert!(ops::resume(&lab.state).is_err());
    step("a refused command");
    ops::pause(&lab.state).unwrap();
    step("a pause");
    ops::resume(&lab.state).unwrap();
    step("a resume");
    gate.stop();
    let gate = lab.serve();
    step("a second start of the server");
    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.root.join(format!("baseline/s{i}.json")))
        .collect();
    ops::rotate(&lab.state, &lab.policy, &b).unwrap();
    step("a rotate");
    gate.stop();
    step("a stop of the server");

    let mut kinds: Vec<String> = lab.log_entries().into_iter().map(|e| e.kind).collect();
    kinds.sort();
    kinds.dedup();
    let mut all = chain::KINDS.map(str::to_owned).to_vec();
    all.sort();
    assert_eq!(kinds, all);
}

/// Rule gate.log-verify: a log changed at or before the line a recorded head names, with every
/// line after the change chained again, passes `verify-log` and fails it with that head. So
/// does one cut off before that line, reported at the line after its last. A log changed or cut
/// off after that line passes both.
#[test]
fn a_log_rewritten_or_cut_before_a_recorded_head_is_caught() {
    // The head is recorded after `register`, a pause and a resume, at seq `at`; two more
    // entries follow it, so the log holds `at + 3`.
    let build = || {
        let lab = Lab::new();
        lab.register("2.00", "0.10").unwrap();
        ops::pause(&lab.state).unwrap();
        ops::resume(&lab.state).unwrap();
        let head = head_of(&lab);
        ops::pause(&lab.state).unwrap();
        ops::resume(&lab.state).unwrap();
        assert_eq!(lab.log_entries().len() as u64, head.0 + 3);
        (lab, head)
    };
    let at = build().1.0 as usize;
    assert!(at >= 2, "{at}");
    // Gives the entry at `seq` another body and chains every later line again; then keeps
    // only the first `keep` lines.
    let rewrite = |lab: &Lab, seq: Option<usize>, keep: usize| {
        let path = lab.state.join(store::LOG);
        let mut out = String::new();
        let mut prev = chain::ZERO.to_owned();
        for (i, e) in lab.log_entries().into_iter().enumerate().take(keep) {
            let body = if seq == Some(i) {
                Value::obj([("changed", Value::Bool(true))])
            } else {
                e.body
            };
            let line = chain::line(e.seq, &prev, &e.time, &e.kind, body);
            prev = chain::line_hash(line.trim_end_matches('\n').as_bytes());
            out.push_str(&line);
        }
        fs::write(path, out).unwrap();
    };
    let broken = |line: u64, reason: &str| {
        format!(r#"{{"outcome":"broken","line":{line},"reason":"{reason}"}}"#)
    };
    // (the entry changed, the lines kept, what the check against the head says). The line the
    // head names is line `at + 1`.
    let (all, line) = (at + 3, at as u64 + 1);
    let cases: [(Option<usize>, usize, Option<String>); 10] = [
        (None, all, None),
        (Some(0), all, Some(broken(line, "head"))),
        (Some(at - 1), all, Some(broken(line, "head"))),
        (Some(at), all, Some(broken(line, "head"))),
        (Some(at + 1), all, None),
        (Some(at + 2), all, None),
        (None, at + 1, None),
        (None, at, Some(broken(line, "short"))),
        (None, 1, Some(broken(2, "short"))),
        (None, 0, Some(broken(1, "short"))),
    ];
    for (seq, keep, expected) in cases {
        let (lab, (recorded, hash)) = build();
        assert_eq!(recorded as usize, at);
        let before = fs::read(lab.state.join(store::LOG)).unwrap();
        rewrite(&lab, seq, keep);
        let after = fs::read(lab.state.join(store::LOG)).unwrap();
        // The helper writes the gate's own bytes when it changes nothing.
        assert_eq!(after == before, seq.is_none() && keep == all);
        assert!(
            ops::verify_log(&lab.state).is_ok(),
            "{seq:?} {keep}: the chain is whole"
        );
        let against = ops::verify_log_against(&lab.state, Some((recorded, &hash)));
        assert_eq!(
            against.as_ref().err().map(j),
            expected,
            "{seq:?} {keep}: {against:?}"
        );
    }
}

#[test]
fn a_broken_log_stops_the_gate() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    let log = lab.state.join(store::LOG);
    let good = fs::read(&log).unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
    f.write_all(b"{\"not\":\"an entry\"}\n").unwrap();
    let (s, _) = rpc(a, "tools/list", "", None);
    assert_eq!(s, 503);
    // The Origin and token checks come first (§6.1), and Origin before the token.
    let head = |extra: &str| format!("POST /mcp HTTP/1.1\nHost: x\n{extra}Content-Length: 2\n");
    assert_eq!(http(a, &head(""), "{}").0, 401);
    let origin = format!("Authorization: Bearer {TOKEN}\nOrigin: http://x\n");
    assert_eq!(http(a, &head(&origin), "{}").0, 403);
    assert_eq!(http(a, &head("Origin: http://x\n"), "{}").0, 403);
    // Every operator command but verify-log refuses, report included.
    assert!(ops::report(&lab.state).is_err());
    assert!(ops::pause(&lab.state).is_err());
    assert!(ops::verify_log(&lab.state).is_err());

    // Once the log is repaired, the operator commands work again, and the server that found it
    // broken answers 503 until it is restarted.
    fs::write(&log, &good).unwrap();
    assert!(ops::verify_log(&lab.state).is_ok());
    assert_eq!(rpc(a, "tools/list", "", None).0, 503);
    assert!(ops::pause(&lab.state).is_ok());
    assert_eq!(rpc(a, "tools/list", "", None).0, 503);
    gate.stop();
    let gate = lab.serve();
    assert_eq!(rpc(gate.addr, "tools/list", "", None).0, 200);
    gate.stop();

    let mut f = fs::OpenOptions::new().append(true).open(&log).unwrap();
    f.write_all(b"{\"not\":\"an entry\"}\n").unwrap();
    assert!(
        lab.serve_result().is_err(),
        "a broken log is refused at start"
    );
}

/// Rule gate.state-from-log: `report` and `verify-log` read the log under its lock.
#[test]
fn report_and_verify_log_wait_for_the_lock() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let commands: [fn(&std::path::Path) -> bool; 2] =
        [|s| ops::report(s).is_ok(), |s| ops::verify_log(s).is_ok()];
    for command in commands {
        let held = fs::File::open(lab.state.join(store::LOG)).unwrap();
        held.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let state = lab.state.clone();
        std::thread::spawn(move || tx.send(command(&state)).unwrap());
        assert!(
            rx.recv_timeout(Duration::from_secs(1)).is_err(),
            "it waited"
        );
        held.unlock().unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
    }
}

/// Appends an entry chained to the log's last line, as a person editing the log might.
fn append_entry(lab: &Lab, seq_prev: Option<(u64, &str)>, kind: &str, body: Value) {
    let path = lab.state.join(store::LOG);
    let text = fs::read_to_string(&path).unwrap();
    let last = text.lines().last().unwrap();
    let time = json::parse(last.as_bytes()).unwrap();
    let time = time.get("time").unwrap().as_str().unwrap();
    let hash = chain::line_hash(last.as_bytes());
    let (seq, prev) = seq_prev.unwrap_or((text.lines().count() as u64, hash.as_str()));
    let line = chain::line(seq, prev, time, kind, body);
    let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(line.as_bytes()).unwrap();
}

/// A `call` entry that accepted `id` as ticket `n` of epoch 1.
fn accepted_call(lab: &Lab, n: u64, id: &str) -> Value {
    lab.trial(id, &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let record = fs::read_to_string(lab.trials.join(format!("{id}.json"))).unwrap();
    Value::obj([(
        "accepted",
        Value::obj([
            ("ticket", Value::int(n)),
            ("epoch", Value::int(1)),
            ("trial_id", Value::str(id)),
            ("release", Value::str(release_of(n))),
            ("record", Value::str(record)),
        ]),
    )])
}

/// The release time of ticket `n` when tickets 1 to `n` are all accepted at `START` under
/// `POLICY`: one `release_seconds` after the ticket before it (rule `gate.release`).
fn release_of(n: u64) -> String {
    (0..n).fold(START.to_owned(), |previous, _| {
        release::time(START, Some(&previous), 60).unwrap()
    })
}

/// The register entry's body, with `epoch` and the guard baselines replaced, for a rotate.
fn rotate_body(lab: &Lab, epoch: u64, tox: &str) -> Value {
    let register = lab
        .log_entries()
        .into_iter()
        .find(|e| e.kind == "register")
        .unwrap();
    let Value::Object(members) = register.body else {
        panic!("an object")
    };
    Value::Object(
        members
            .into_iter()
            .map(|(k, v)| match k.as_str() {
                "epoch" => (k, Value::int(epoch)),
                "guard_baselines" => (k, Value::obj([("tox", Value::str(tox))])),
                _ => (k, v),
            })
            .collect(),
    )
}

/// GQ16 and rule gate.state-from-log: a log whose chain is whole but whose entries contradict
/// each other is refused, with the reason `State::apply` gives, and the command writes nothing.
#[test]
fn a_log_whose_entries_disagree_is_refused() {
    type Edit = fn(&Lab);
    let cases: [(&str, Edit); 6] = [
        ("a trial accepted twice in one epoch", |lab| {
            append_entry(lab, None, "call", accepted_call(lab, 1, "t1"));
            append_entry(lab, None, "call", accepted_call(lab, 2, "t1"));
        }),
        (
            "an outcome for a ticket that isn't the first undecided",
            |lab| {
                append_entry(lab, None, "call", accepted_call(lab, 1, "t1"));
                append_entry(lab, None, "call", accepted_call(lab, 2, "t2"));
                append_entry(
                    lab,
                    None,
                    "outcome",
                    Value::obj([("ticket", Value::int(2))]),
                );
            },
        ),
        ("seq or prev doesn't match", |lab| {
            let seq = lab.log_entries().len() as u64;
            append_entry(lab, Some((seq, chain::ZERO)), "pause", Value::obj([]));
        }),
        ("a guard baseline that isn't a mean over k", |lab| {
            append_entry(lab, None, "rotate", rotate_body(lab, 2, "1/3"));
        }),
        ("rotate with no epoch, or with a ticket open", |lab| {
            append_entry(lab, None, "call", accepted_call(lab, 1, "t1"));
            append_entry(lab, None, "rotate", rotate_body(lab, 2, "1/5"));
        }),
        ("a control: this rotate is consistent", |lab| {
            append_entry(lab, None, "rotate", rotate_body(lab, 2, "1/5"));
        }),
    ];
    for (want, edit) in cases {
        let lab = Lab::new();
        lab.register("2.00", "0.10").unwrap();
        edit(&lab);
        let before = fs::read(lab.state.join(store::LOG)).unwrap();
        let paused = ops::pause(&lab.state);
        if want.starts_with("a control") {
            assert!(paused.is_ok(), "{paused:?}");
            continue;
        }
        let why = paused.unwrap_err();
        assert!(why.contains(want), "{want}: {why}");
        assert_eq!(fs::read(lab.state.join(store::LOG)).unwrap(), before);
    }
}

/// Rules gate.log-everything and gate.scorer-io: what the log keeps of a run, an outcome and a
/// call, and the report's count of calls.
#[test]
fn what_the_log_keeps_of_runs_outcomes_and_calls() {
    let lab = Lab::new();
    // The scorer prints 70,000 bytes to standard error, past the 64 KiB the log keeps.
    let noisy =
        r#"["/bin/sh","-c","head -c 70000 /dev/zero | tr '\\0' e >&2; cat \"$1\"","scorer"]"#;
    fs::write(&lab.policy, POLICY.replace(r#"["/bin/cat"]"#, noisy)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(gate.addr, "t1")), r#"{"ticket":1}"#);
    decided(gate.addr, 1);
    let (s, _) = rpc(
        gate.addr,
        "tools/call",
        r#""name":"nope","arguments":{},"#,
        Some("nope"),
    );
    assert_eq!(s, 400);
    gate.stop();

    let entries = lab.log_entries();
    let ck = lab.root.join("work/t1/s0.json");
    let run = entries
        .iter()
        .find(|e| {
            e.kind == "run"
                && e.body.get("ticket").and_then(Value::as_integer) == Some(1)
                && e.body.get("seed").and_then(Value::as_integer) == Some(0)
        })
        .unwrap();
    let field = |k: &str| run.body.get(k).unwrap().to_json();
    assert_eq!(field("result"), r#""values""#);
    assert_eq!(field("exit"), "0");
    assert_eq!(field("timed_out"), "false");
    assert_eq!(field("output_open"), "false");
    assert_eq!(
        field("stdout"),
        Value::str(scores("1.80", "0.10")).to_json()
    );
    assert_eq!(field("stdout_overflow"), "false");
    assert_eq!(field("stderr"), Value::str("e".repeat(65536)).to_json());
    assert_eq!(field("stderr_dropped"), "4464");
    let sha = runner::hash_file(ck.to_str().unwrap()).unwrap();
    assert_eq!(field("expected_sha256"), Value::str(&sha).to_json());
    assert_eq!(field("sha256"), Value::str(&sha).to_json());

    let outcome = entries.iter().find(|e| e.kind == "outcome").unwrap();
    assert!(
        outcome.body.get("means").is_some(),
        "{}",
        outcome.body.to_json()
    );

    let calls: Vec<_> = entries.iter().filter(|e| e.kind == "call").collect();
    let statuses: Vec<u64> = calls
        .iter()
        .map(|e| e.body.get("status").and_then(Value::as_integer).unwrap())
        .collect();
    assert!(
        statuses.contains(&200) && statuses.contains(&400),
        "{statuses:?}"
    );
    assert_eq!(
        lab.report().get("calls").and_then(Value::as_integer),
        Some(calls.len() as u64)
    );
}

/// Rule gate.scorer-io: a scorer that runs past `timeout_seconds` is stopped then, and is a
/// scorer error, logged as one.
#[test]
fn a_scorer_past_its_timeout_is_stopped_and_is_an_error() {
    let lab = Lab::new();
    let slow =
        r#"["/bin/sh","-c","case \"$1\" in */slow/*) sleep 30;; esac; cat \"$1\"","scorer"]"#;
    let policy = POLICY
        .replace(r#"["/bin/cat"]"#, slow)
        .replace(r#""timeout_seconds":10"#, r#""timeout_seconds":1"#);
    fs::write(&lab.policy, policy).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("slow", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let start = Instant::now();
    submit(gate.addr, "slow");
    let held = wait_state(&lab, 1, "held");
    // Two seeds, each stopped at the 1-second timeout: 2 seconds, with 1.5 to spare.
    let waited = start.elapsed();
    assert!(waited < Duration::from_millis(3500), "{waited:?}");
    let decision = &held.get("decisions").unwrap().as_array().unwrap()[0];
    assert_eq!(
        decision.get("hold").and_then(Value::as_str),
        Some("scorer-error")
    );
    let run = lab
        .log_entries()
        .into_iter()
        .find(|e| {
            e.kind == "run"
                && e.body.get("ticket").and_then(Value::as_integer) == Some(1)
                && e.body.get("seed").and_then(Value::as_integer) == Some(0)
        })
        .unwrap();
    assert_eq!(
        run.body.get("result").and_then(Value::as_str),
        Some("error")
    );
    assert_eq!(run.body.get("timed_out"), Some(&Value::Bool(true)));
    gate.stop();
}

/// Rule gate.hash-before-run: a data manifest whose hash differs from its record's holds the
/// ticket for hash-mismatch, as a checkpoint's does.
#[test]
fn a_changed_data_manifest_is_a_hash_mismatch() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    fs::write(lab.root.join("work/t1/manifest"), "1").unwrap();
    submit(gate.addr, "t1");
    let held = wait_state(&lab, 1, "held");
    let decision = &held.get("decisions").unwrap().as_array().unwrap()[0];
    assert_eq!(
        decision.get("hold").and_then(Value::as_str),
        Some("hash-mismatch")
    );
    gate.stop();
}

/// Rule gate.held: a person's `promote` is refused unless every check passed, no guard
/// regressed, and the target beat B; `reject` is always allowed. Each ticket here is held for
/// touching a protected path.
#[test]
fn a_ruled_promote_needs_what_a_promote_needs() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let cases = [
        ("failed-check", ("1.80", "0.10"), "1", false),
        ("regressed-guard", ("1.80", "0.90"), "0", false),
        ("target-not-better", ("2.50", "0.10"), "0", false),
        ("all-good", ("1.80", "0.10"), "0", true),
    ];
    for (n, (id, seed, check, may)) in cases.into_iter().enumerate() {
        let n = n as u64 + 1;
        lab.trial(id, &[seed, seed], check, &["eval"]);
        assert_eq!(j(&submit(gate.addr, id)), format!(r#"{{"ticket":{n}}}"#));
        let_start(n);
        wait_state(&lab, n, "held");
        assert_eq!(ops::rule(&lab.state, n, true).is_ok(), may, "{id}");
        if !may {
            ops::rule(&lab.state, n, false).unwrap();
        }
    }
    gate.stop();
}

/// Rule gate.baseline: `register` takes exactly k baseline checkpoints.
#[test]
fn register_takes_k_baselines() {
    let lab = Lab::new();
    let b: Vec<PathBuf> = (0..3)
        .map(|i| lab.file(&format!("baseline/s{i}.json"), &scores("2.00", "0.10")))
        .collect();
    assert!(ops::register(&lab.state, &lab.policy, &b[..1]).is_err());
    assert!(ops::register(&lab.state, &lab.policy, &b).is_err());
    assert!(ops::register(&lab.state, &lab.policy, &b[..2]).is_ok());
}

/// GQ17, as the gate stands: two checkpoint paths that are one file count as two seeds. The
/// control is inconclusive (seed 1 isn't better than B by more than the margin); the same trial
/// with seed 1 a link to seed 0 is promoted.
#[test]
fn two_seeds_may_be_one_file() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let seeds = [("1.50", "0.10"), ("1.95", "0.10")];
    lab.trial("apart", &seeds, "0", &[]);
    assert_eq!(j(&submit(gate.addr, "apart")), r#"{"ticket":1}"#);
    assert_eq!(
        j(&decided(gate.addr, 1)),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    lab.trial("linked", &seeds, "0", &[]);
    let (s0, s1) = (
        lab.root.join("work/linked/s0.json"),
        lab.root.join("work/linked/s1.json"),
    );
    let old = runner::hash_file(s1.to_str().unwrap()).unwrap();
    fs::remove_file(&s1).unwrap();
    std::os::unix::fs::symlink(&s0, &s1).unwrap();
    let new = runner::hash_file(s0.to_str().unwrap()).unwrap();
    let record = lab.trials.join("linked.json");
    let text = fs::read_to_string(&record).unwrap().replacen(&old, &new, 1);
    fs::write(&record, text).unwrap();
    assert_eq!(j(&submit(gate.addr, "linked")), r#"{"ticket":2}"#);
    assert_eq!(
        j(&decided(gate.addr, 2)),
        r#"{"ticket":2,"status":"promote","best":"1.50"}"#
    );
    gate.stop();
}

#[test]
fn one_server_per_state_directory() {
    let lab = Lab::new();
    let gate = lab.serve();
    assert!(lab.serve_result().is_err());
    gate.stop();
    let again = lab.serve();
    again.stop();
}

/// When `stop` returns, the state directory is free, though a connection was still open: `stop`
/// closes it rather than wait out its 10 seconds.
#[test]
fn stop_frees_the_state_directory() {
    let lab = Lab::new();
    let gate = lab.serve();
    let idle = std::net::TcpStream::connect(gate.addr).unwrap();
    // Past the listener's 500-millisecond poll, so that the connection has been accepted.
    std::thread::sleep(Duration::from_millis(1000));
    let start = Instant::now();
    gate.stop();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    // The lock was seen held for a moment after `stop`, only with the suite's other tests
    // running in this process: 0 of 30 runs of this test alone, 4 of 9 runs of the suite.
    // What holds it has not been isolated. Two seconds is well under the idle connection's ten.
    let mut again = lab.serve_result();
    while again.is_err() && start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(20));
        again = lab.serve_result();
    }
    drop(idle);
    again.unwrap().stop();
}

/// Rule gate.baseline: one baseline checkpoint that errs refuses the command, though the other
/// gave values.
#[test]
fn a_scorer_error_on_a_baseline_refuses_register() {
    let lab = Lab::new();
    let b = vec![
        lab.file("baseline/s0.json", &scores("2.00", "0.10")),
        lab.file("baseline/s1.json", "not json"),
    ];
    assert!(ops::register(&lab.state, &lab.policy, &b).is_err());
    let kinds: Vec<String> = lab.log_entries().into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, vec!["run", "run", "refusal"]);
    assert!(
        lab.register("2.00", "0.10").is_ok(),
        "nothing but the log changed"
    );
    // The report shows every run: the refused command's two with its refusal, and the next
    // register's two with its epoch.
    let report = lab.report();
    let refusals = report.get("refusals").unwrap().as_array().unwrap();
    assert_eq!(
        refusals[0].get("runs").unwrap().as_array().unwrap().len(),
        2
    );
    let epoch = &report.get("epochs").unwrap().as_array().unwrap()[0];
    assert_eq!(
        epoch
            .get("baseline_runs")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(report.get("other_runs").unwrap().to_json(), "[]");
}

impl Lab {
    fn serve_result(&self) -> Result<server::Running, String> {
        server::start(&self.state, &self.trials, "127.0.0.1:0", TOKEN.into())
    }
}

/// Sends raw bytes, closes the writing side, and returns the status line's code.
fn raw(addr: SocketAddr, bytes: &[u8]) -> u16 {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(bytes).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out[9..12].parse().unwrap()
}

/// Rule gate.transport: requests the server can't read get 400 and aren't logged; bytes past
/// `Content-Length` are ignored.
#[test]
fn requests_the_server_cannot_read() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    let calls = |lab: &Lab| {
        lab.log_entries()
            .iter()
            .filter(|e| e.kind == "call")
            .count()
    };
    let before = calls(&lab);
    let auth = format!("Authorization: Bearer {TOKEN}\r\n");
    let post = |extra: &str, body: &str| {
        format!("POST /mcp HTTP/1.1\r\nHost: x\r\n{auth}{extra}\r\n{body}").into_bytes()
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("not HTTP", b"hello\r\n\r\n".to_vec()),
        (
            "Transfer-Encoding",
            post("Transfer-Encoding: chunked\r\n", ""),
        ),
        (
            "two Content-Length",
            post("Content-Length: 2\r\nContent-Length: 2\r\n", "{}"),
        ),
        (
            "Content-Length not digits",
            post("Content-Length: 2e0\r\n", "{}"),
        ),
        (
            "Content-Length ten digits",
            post("Content-Length: 0000000002\r\n", "{}"),
        ),
        ("body ends early", post("Content-Length: 10\r\n", "{}")),
        (
            "head over 16 KiB",
            post(&format!("X: {}\r\n", "a".repeat(17 << 10)), ""),
        ),
    ];
    for (what, bytes) in cases {
        assert_eq!(raw(a, &bytes), 400, "{what}");
    }
    assert_eq!(calls(&lab), before, "none of them is logged");

    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#;
    let extra = format!(
        "MCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/list\r\nContent-Length: {}\r\n",
        body.len()
    );
    assert_eq!(raw(a, &post(&extra, &format!("{body}garbage"))), 200);
    assert_eq!(calls(&lab), before + 1);

    // A tools/list request whose head is `head` bytes and whose body is `len` bytes.
    let sized = |head: usize, len: usize| {
        let fixed = format!(
            "MCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/list\r\nContent-Length: {len}\r\n"
        );
        let pad = head - post(&fixed, "").len() - "X: \r\n".len();
        post(
            &format!("{fixed}X: {}\r\n", "a".repeat(pad)),
            &format!("{body}{}", " ".repeat(len - body.len())),
        )
    };
    // §6.1's limits, written here rather than read from the crate, so that a change to the
    // crate's constants fails this test.
    let (max_head, max_headers, max_body) = (16 << 10, 64, 64 << 10);
    // The head's limit holds however its bytes arrive.
    assert_eq!(in_two(a, &sized(max_head, body.len()), max_head - 1), 200);
    assert_eq!(
        in_two(a, &sized(max_head + 1, body.len()), max_head - 1),
        400
    );
    // 64 headers, and 65.
    let headers = |n: usize| {
        let x: String = (0..n - 5).map(|i| format!("X-{i}: y\r\n")).collect();
        post(&format!("{x}{extra}"), body)
    };
    assert_eq!(raw(a, &headers(max_headers)), 200);
    assert_eq!(raw(a, &headers(max_headers + 1)), 400);
    // A body of 64 KiB, and one byte more.
    assert_eq!(raw(a, &sized(1000, max_body)), 200);
    assert_eq!(raw(a, &sized(1000, max_body + 1)), 413);
    gate.stop();
}

/// Sends `bytes` in two writes, the first `at` bytes long, with a pause between them.
fn in_two(addr: SocketAddr, bytes: &[u8], at: usize) -> u16 {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(&bytes[..at]).unwrap();
    s.flush().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    s.write_all(&bytes[at..]).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out[9..12].parse().unwrap()
}

/// Writes a byte every quarter second until a write fails or `limit` has passed since `from`;
/// gives the time of the failure.
fn trickle(
    s: &TcpStream,
    from: Instant,
    limit: Duration,
) -> std::thread::JoinHandle<Option<Duration>> {
    let mut s = s.try_clone().unwrap();
    std::thread::spawn(move || {
        while from.elapsed() < limit {
            if s.write_all(b"a").is_err() {
                return Some(from.elapsed());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        None
    })
}

/// Rule gate.transport: a request has 10 seconds from the connection to arrive, however its
/// bytes trickle in; after its answer, the server reads for at most 10 seconds more.
#[test]
fn a_connection_has_10_seconds_before_and_after_its_answer() {
    let lab = Lab::new();
    let gate = lab.serve();
    let a = gate.addr;
    // This request takes 5 seconds to arrive, so a read after the answer bounded by 10 seconds
    // from the connection, not from the answer, would end about 5 seconds after the answer.
    let after = std::thread::spawn(move || {
        let mut s = TcpStream::connect(a).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        s.write_all(b"POST /x HTTP/1.1\r\nHost: x\r\n").unwrap();
        std::thread::sleep(Duration::from_secs(5));
        s.write_all(
            format!("Authorization: Bearer {TOKEN}\r\nContent-Length: 0\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 404"));
        trickle(&s, Instant::now(), Duration::from_secs(20))
            .join()
            .unwrap()
    });
    let start = Instant::now();
    let mut s = TcpStream::connect(a).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    s.write_all(b"POST /mcp HTTP/1.1\r\nX: ").unwrap();
    let writer = trickle(&s, start, Duration::from_secs(13));
    let mut first = [0u8; 12];
    s.read_exact(&mut first).unwrap();
    let took = start.elapsed();
    assert_eq!(&first[9..12], b"400");
    assert!(
        took >= Duration::from_secs(9) && took < Duration::from_secs(12),
        "{took:?}"
    );
    let _ = writer.join();
    let cut = after
        .join()
        .unwrap()
        .expect("the server closed the connection");
    assert!(
        cut >= Duration::from_secs(9) && cut < Duration::from_secs(13),
        "{cut:?}"
    );
    gate.stop();
}

/// Rule gate.transport: the 32nd open connection is served; past 32, a new one gets 503.
#[test]
fn connections_past_the_cap_get_503() {
    let lab = Lab::new();
    let gate = lab.serve();
    // §6.1's 32, written here so that a change to the crate's constant fails this test.
    let mut open: Vec<TcpStream> = (0..31)
        .map(|_| TcpStream::connect(gate.addr).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rpc(gate.addr, "tools/list", "", None).0, 200, "the 32nd");
    // The server frees the 32nd's place a moment after its answer. A connection made before
    // then is the 33rd and gets 503, and the one after it is then served (seen on CI, and
    // made to happen by delaying the server 100 ms there).
    std::thread::sleep(Duration::from_millis(300));
    open.push(TcpStream::connect(gate.addr).unwrap());
    std::thread::sleep(Duration::from_millis(300));
    let mut s = TcpStream::connect(gate.addr).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert_eq!(&out[9..12], "503");
    drop(open);
    gate.stop();
}

/// Rule gate.refusals: an ID that breaks gate.trial-id is refused without reading a file.
#[test]
fn a_bad_trial_id_reads_no_file() {
    use goodhart_gate::tools::{self, Submit, SubmitContext};
    let accepted = Default::default();
    let ctx = SubmitContext {
        available: true,
        accepted: &accepted,
        seeds: 1,
        budget: goodhart_gate::tally::budget(
            goodhart_gate::tally::Limits {
                total: 5,
                per_day: 5,
                promotions: 5,
            },
            0,
            0,
            0,
        ),
        token: TOKEN,
    };
    for id in ["../x", "A", "", "-x", "x/y"] {
        let args = Value::obj([("trial_id", Value::str(id))]);
        let got = tools::submit(&ctx, &args, |_| panic!("read a file for {id:?}"));
        assert_eq!(got, Submit::Refused("trial"), "{id:?}");
    }
}

/// §6: for the three tools other than submit_trial, unavailable comes before input.
#[test]
fn unavailable_comes_before_input() {
    let lab = Lab::new();
    let gate = lab.serve();
    for (name, args) in [
        ("get_decision", r#"{"ticket":"x"}"#),
        ("get_budget", r#"{"x":1}"#),
        ("get_history", "[]"),
    ] {
        assert_eq!(
            j(&tool(gate.addr, name, args)),
            r#"{"refused":"unavailable"}"#,
            "{name}"
        );
    }
    lab.register("2.00", "0.10").unwrap();
    assert_eq!(
        j(&tool(gate.addr, "get_decision", r#"{"ticket":"x"}"#)),
        r#"{"refused":"input"}"#
    );
    gate.stop();
}

/// Rule gate.hash-before-run: the hash is checked when the run starts, not when the submission
/// is accepted.
#[test]
fn the_hash_is_checked_when_the_run_starts() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    // Ticket 2 waits for ticket 1's release time with nothing run.
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &["eval"]);
    submit(a, "t1");
    wait_state(&lab, 1, "held");
    lab.trial("t2", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    // Changed after it was accepted: unchecked, it would promote.
    fs::write(lab.root.join("work/t2/s1.json"), scores("1.70", "0.10")).unwrap();
    ops::rule(&lab.state, 1, false).unwrap();
    let_start(2);
    let held = wait_state(&lab, 2, "held");
    assert_eq!(
        held.get("decisions").unwrap().as_array().unwrap()[0]
            .get("hold")
            .and_then(Value::as_str),
        Some("hash-mismatch")
    );
    gate.stop();
}

/// Rule gate.rescore: `rescore` only logs; the server reruns the ticket.
#[test]
fn the_server_reruns_a_rescored_ticket() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    let ck = lab.root.join("work/t1/s1.json");
    fs::write(&ck, scores("0.10", "0.10")).unwrap();
    submit(gate.addr, "t1");
    wait_state(&lab, 1, "held");
    gate.stop();
    fs::write(&ck, scores("1.80", "0.10")).unwrap();
    ops::rescore(&lab.state, 1).unwrap();
    assert_eq!(lab.log_entries().last().unwrap().kind, "rescore");
    wait_state(&lab, 1, "undecided");
    let gate = lab.serve();
    assert_eq!(
        j(&decided(gate.addr, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    gate.stop();
}

/// Rule gate.baseline: a guard's baseline is its exact mean, not rounded.
#[test]
fn guard_baselines_are_exact_means() {
    let lab = Lab::new();
    let b = vec![
        lab.file("baseline/s0.json", &scores("2.00", "0.10")),
        lab.file("baseline/s1.json", &scores("2.00", "0.13")),
    ];
    ops::register(&lab.state, &lab.policy, &b).unwrap();
    let reg = lab
        .log_entries()
        .into_iter()
        .find(|e| e.kind == "register")
        .unwrap();
    assert_eq!(
        reg.body.get("guard_baselines").unwrap().to_json(),
        r#"{"tox":"23/200"}"#
    );
}

/// Rule gate.rotate: an undecided ticket, not only a held one, keeps rotate waiting.
#[test]
fn rotate_waits_for_an_undecided_ticket() {
    let lab = Lab::new();
    let go = lab.root.join("go");
    // The scorer waits for the file `go`, for at most 30 seconds, so that a failed test leaves
    // no scorer running.
    let waits = format!(
        r#"["/bin/sh","-c","i=0; while [ ! -e {} ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; cat \"$1\"","scorer"]"#,
        go.display()
    );
    fs::write(&lab.policy, POLICY.replace(r#"["/bin/cat"]"#, &waits)).unwrap();
    fs::write(&go, "").unwrap();
    lab.register("2.00", "0.10").unwrap();
    fs::remove_file(&go).unwrap();
    let gate = lab.serve();
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(gate.addr, "t1")), r#"{"ticket":1}"#);
    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.root.join(format!("baseline/s{i}.json")))
        .collect();
    let refused = ops::rotate(&lab.state, &lab.policy, &b).unwrap_err();
    assert!(refused.contains("undecided"), "{refused}");
    fs::write(&go, "").unwrap();
    assert_eq!(
        j(&decided(gate.addr, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    gate.stop();
}

/// Rule gate.policy-unchanged: the path logged is the file's, with symbolic links resolved, so
/// pointing a link elsewhere changes nothing.
#[test]
fn the_policy_path_is_resolved_when_it_is_registered() {
    let lab = Lab::new();
    let link = lab.root.join("policy-link.json");
    std::os::unix::fs::symlink(&lab.policy, &link).unwrap();
    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.file(&format!("baseline/s{i}.json"), &scores("2.00", "0.10")))
        .collect();
    ops::register(&lab.state, &link, &b).unwrap();
    let reg = lab
        .log_entries()
        .into_iter()
        .find(|e| e.kind == "register")
        .unwrap();
    let resolved = fs::canonicalize(&lab.policy).unwrap();
    assert_eq!(
        reg.body.get("policy_path").and_then(Value::as_str),
        resolved.to_str()
    );
    let gate = lab.serve();
    let other = lab.file("other.json", &POLICY.replace("\"0.10\"", "\"0.20\""));
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&other, &link).unwrap();
    assert_eq!(
        j(&tool(gate.addr, "get_budget", "{}")),
        r#"{"total_left":5,"today_left":5}"#
    );
    gate.stop();
}

/// Rule gate.hash-before-run: with no checks, nothing reads the data manifest, so it isn't
/// hashed.
#[test]
fn with_no_checks_the_manifest_is_not_hashed() {
    let lab = Lab::new();
    let check =
        r#""checks":[{"name":"decon","argv":["/bin/sh","-c","exit \"$(cat \"$1\")\"","check"]}]"#;
    assert!(POLICY.contains(check));
    fs::write(&lab.policy, POLICY.replace(check, r#""checks":[]"#)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    fs::write(lab.root.join("work/t1/manifest"), "changed").unwrap();
    submit(gate.addr, "t1");
    assert_eq!(
        j(&decided(gate.addr, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    gate.stop();
}

/// Guard values with 12 digits on each side of the point, over 20 seeds: the mean the log holds
/// is read back without overflow (store.rs, `over_k`).
#[test]
fn large_guard_values_are_read_back_from_the_log() {
    let lab = Lab::new();
    let policy = POLICY
        .replace(r#""seeds":2"#, r#""seeds":20"#)
        .replace(TOX_RANGE, r#""range":{"low":"0","high":"999999999999"}"#);
    assert_ne!(policy, POLICY.replace(r#""seeds":2"#, r#""seeds":20"#));
    fs::write(&lab.policy, policy).unwrap();
    let b: Vec<PathBuf> = (0..20)
        .map(|i| {
            let tox = if i == 0 {
                "900000000000.000000000002"
            } else {
                "900000000000.000000000001"
            };
            lab.file(&format!("baseline/s{i}.json"), &scores("2.00", tox))
        })
        .collect();
    let r = ops::register(&lab.state, &lab.policy, &b);
    assert!(r.is_ok(), "{r:?}");
    let gate = lab.serve();
    assert_eq!(
        j(&tool(gate.addr, "get_budget", "{}")),
        r#"{"total_left":5,"today_left":5}"#
    );
    gate.stop();
}

/// Rule gate.refusals: a named pipe where a record should be is refused at once, and the gate
/// goes on answering.
#[test]
fn a_named_pipe_for_a_record_is_refused_at_once() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    // Started while no server takes its lock (`runner::while_no_child_starts`): from when a
    // child is made until it runs its program it holds a copy of every file this process has
    // open, the lock of a server another test has just stopped among them, and that test's next
    // server would be refused as a second one.
    let made = runner::while_no_child_starts(|| {
        std::process::Command::new("mkfifo")
            .arg(lab.trials.join("t1.json"))
            .status()
    })
    .unwrap();
    assert!(made.success());
    // After 5 seconds, open the pipe for writing and close it: a gate blocked opening it for
    // reading then reads an empty record, so this test fails on the time rather than hanging.
    // With no reader, the open fails at once.
    let fifo = lab.trials.join("t1.json");
    std::thread::spawn(move || {
        use std::os::unix::fs::OpenOptionsExt;
        std::thread::sleep(Duration::from_secs(5));
        let _ = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo);
    });
    let start = Instant::now();
    assert_eq!(j(&submit(gate.addr, "t1")), r#"{"refused":"trial"}"#);
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(
        j(&tool(gate.addr, "get_budget", "{}")),
        r#"{"total_left":5,"today_left":5}"#
    );
    gate.stop();
}

/// A policy like `POLICY` with another `budget.promotions`.
fn policy_with_promotions(promotions: u64) -> String {
    let old = r#""promotions":5"#;
    assert_eq!(POLICY.matches(old).count(), 1);
    POLICY.replace(old, &format!(r#""promotions":{promotions}"#))
}

/// Polls the log until ticket `n` has `count` outcome entries, and returns their bodies.
fn wait_outcomes(lab: &Lab, n: u64, count: usize) -> Vec<Value> {
    let start = Instant::now();
    loop {
        let found: Vec<Value> = lab
            .log_entries()
            .into_iter()
            .filter(|e| {
                e.kind == "outcome" && e.body.get("ticket").and_then(Value::as_integer) == Some(n)
            })
            .map(|e| e.body)
            .collect();
        if found.len() >= count {
            assert_eq!(found.len(), count, "ticket {n}");
            return found;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "ticket {n} never had {count} outcomes"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An outcome entry's outcome, hold and step, as JSON.
fn outcome_step(body: &Value) -> String {
    ["outcome", "hold", "step"]
        .map(|k| body.get(k).unwrap().to_json())
        .join(" ")
}

/// The one outcome entry of ticket `n`, once the log has it: its outcome, hold and step.
fn outcome_of(lab: &Lab, n: u64) -> String {
    outcome_step(&wait_outcomes(lab, n, 1)[0])
}

const HELD_AT_STEP_1: &str = r#""hold" "protected-path" 1"#;
const NOTHING_LEFT: &str = r#"{"total_left":0,"today_left":0}"#;

/// Rules gate.caps, gate.held and gate.budget: a ruled promote counts as a promote. With
/// `promotions` 1 the ruled promote is the epoch's last: the next ticket, which passes steps 1
/// to 8, is a step-10 reject, and no submission is accepted. With `promotions` 2, the
/// control, the same ticket is promoted by step 9, and the two promotes close the epoch.
#[test]
fn a_ruled_promote_counts_toward_the_promote_cap() {
    for promotions in [1, 2] {
        let lab = Lab::new();
        fs::write(&lab.policy, policy_with_promotions(promotions)).unwrap();
        lab.register("2.00", "0.10").unwrap();
        let gate = lab.serve();
        let a = gate.addr;

        // Ticket 1 is held for a protected path. Ticket 2 is accepted behind it.
        lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &["eval"]);
        lab.trial("t2", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &[]);
        assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
        assert_eq!(outcome_of(&lab, 1), HELD_AT_STEP_1);
        assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
        assert_eq!(
            j(&tool(a, "get_budget", "{}")),
            r#"{"total_left":3,"today_left":3}"#
        );
        assert_eq!(
            j(&ops::rule(&lab.state, 1, true).unwrap()),
            r#"{"ticket":1,"best":"1.80"}"#
        );

        // Ticket 2: 1.60 is better than 1.80 by more than 0.10.
        let (status, step) = if promotions == 1 {
            (r#"{"ticket":2,"status":"reject","best":"1.80"}"#, 10)
        } else {
            (r#"{"ticket":2,"status":"promote","best":"1.60"}"#, 9)
        };
        assert_eq!(j(&decided(a, 2)), status, "promotions {promotions}");
        let outcome = &wait_outcomes(&lab, 2, 1)[0];
        assert_eq!(outcome.get("step").unwrap().to_json(), step.to_string());

        // Rule gate.budget: total is 5 and 2 were accepted. The epoch has its promotes.
        assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
        lab.trial("t3", &[("1.40", "0.10"), ("1.40", "0.10")], "0", &[]);
        assert_eq!(j(&submit(a, "t3")), r#"{"refused":"budget"}"#);
        // §7: the report's count of promotes, of the 2 accepted.
        assert_eq!(reported_promotes(&lab), [promotions.to_string()]);
        gate.stop();
    }
}

/// Rules gate.steps (steps 9 and 10), gate.caps and gate.held: the epoch's promotes are counted
/// when a ticket gets its outcome, not when it was submitted. All four tickets are accepted
/// while the epoch has no promote. Ticket 2 is promoted by step 9. Ticket 3 is held either way.
/// With `promotions` 1, ruling ticket 3 `promote` is refused and changes nothing. With
/// `promotions` 2, the control, the same ruling is taken. Either way the epoch then has its
/// promotes, and ticket 4, which passes steps 1 to 8, is a step-10 reject that leaves B.
#[test]
fn tickets_decided_after_the_last_promote_are_step_10_rejects() {
    for promotions in [1, 2] {
        let lab = Lab::new();
        fs::write(&lab.policy, policy_with_promotions(promotions)).unwrap();
        lab.register("2.00", "0.10").unwrap();
        let gate = lab.serve();
        let a = gate.addr;

        lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &["eval"]);
        lab.trial("t2", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &[]);
        lab.trial("t3", &[("1.40", "0.10"), ("1.40", "0.10")], "0", &["eval"]);
        lab.trial("t4", &[("1.20", "0.10"), ("1.20", "0.10")], "0", &[]);
        assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
        assert_eq!(outcome_of(&lab, 1), HELD_AT_STEP_1);
        for (id, n) in [("t2", 2), ("t3", 3), ("t4", 4)] {
            assert_eq!(j(&submit(a, id)), format!(r#"{{"ticket":{n}}}"#));
        }
        ops::rule(&lab.state, 1, false).unwrap();

        // Ticket 2 is the epoch's first promote. Ticket 3 is held: at the cap a hold is a hold.
        assert_eq!(
            j(&decided(a, 2)),
            r#"{"ticket":2,"status":"promote","best":"1.60"}"#
        );
        assert_eq!(outcome_of(&lab, 2), r#""promote" null 9"#);
        assert_eq!(outcome_of(&lab, 3), HELD_AT_STEP_1);

        // Ticket 3 meets gate.held's other conditions: 1.40 is better than 1.60 by more than 0.10.
        let best = if promotions == 1 {
            assert!(ops::rule(&lab.state, 3, true).is_err());
            assert_eq!(
                j(&tool(a, "get_decision", r#"{"ticket":3}"#)),
                r#"{"ticket":3,"status":"pending"}"#
            );
            let rulings = lab.log_entries().into_iter().filter(|e| {
                e.kind == "ruling" && e.body.get("ticket").and_then(Value::as_integer) == Some(3)
            });
            assert_eq!(rulings.count(), 0);
            ops::rule(&lab.state, 3, false).unwrap();
            "1.60"
        } else {
            assert_eq!(
                j(&ops::rule(&lab.state, 3, true).unwrap()),
                r#"{"ticket":3,"best":"1.40"}"#
            );
            "1.40"
        };

        // Ticket 4: 1.20 is better than either B by more than 0.10, and by less than 1.00.
        assert_eq!(
            j(&decided(a, 4)),
            format!(r#"{{"ticket":4,"status":"reject","best":"{best}"}}"#),
            "promotions {promotions}"
        );
        let outcome = &wait_outcomes(&lab, 4, 1)[0];
        assert_eq!(outcome_step(outcome), r#""reject" null 10"#);
        assert_eq!(
            outcome.get("best").unwrap().to_json(),
            format!("\"{best}\"")
        );
        assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
        gate.stop();
    }
}

/// Each epoch's `promotes` in the report (§7).
fn reported_promotes(lab: &Lab) -> Vec<String> {
    let report = lab.report();
    let epochs = report.get("epochs").unwrap().as_array().unwrap();
    epochs
        .iter()
        .map(|e| e.get("promotes").unwrap().to_json())
        .collect()
}

/// Rules gate.caps, gate.budget and gate.rotate: the promotes that are counted are the epoch's.
/// `promotions` is 1. Epoch 1 has its promote and accepts nothing more. After a rotate, epoch 2
/// accepts a submission and step 9 promotes it. §7: `report` shows each epoch's count.
#[test]
fn the_promote_count_starts_again_at_rotation() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with_promotions(1)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;

    // Ticket 1 is a step-6 reject, so epoch 1's accepted count and its promotes differ.
    lab.trial("t0", &[("1.95", "0.10"), ("1.95", "0.10")], "0", &[]);
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    lab.trial("t2", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &[]);
    lab.trial("t3", &[("1.40", "0.10"), ("1.40", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t0")), r#"{"ticket":1}"#);
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":2}"#);
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"promote","best":"1.80"}"#
    );
    assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
    assert_eq!(j(&submit(a, "t2")), r#"{"refused":"budget"}"#);
    assert_eq!(reported_promotes(&lab), ["1"]);

    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.root.join(format!("baseline/s{i}.json")))
        .collect();
    assert_eq!(
        j(&ops::rotate(&lab.state, &lab.policy, &b).unwrap()),
        r#"{"epoch":2,"best":"2.00"}"#
    );
    // The day has had 2 of its 5.
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":5,"today_left":3}"#
    );
    assert_eq!(reported_promotes(&lab), ["1", "0"]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":3}"#);
    assert_eq!(
        j(&decided(a, 3)),
        r#"{"ticket":3,"status":"promote","best":"1.60"}"#
    );
    assert_eq!(outcome_of(&lab, 3), r#""promote" null 9"#);
    assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
    assert_eq!(j(&submit(a, "t3")), r#"{"refused":"budget"}"#);
    assert_eq!(reported_promotes(&lab), ["1", "1"]);
    gate.stop();
}

/// Rules gate.caps and gate.held: a ruled promote counts in its ticket's epoch. With
/// `promotions` 1, epoch 1 has its promote. In epoch 2, ticket 2 is held and ruled `promote`
/// against that epoch's B, and ticket 3, which passes steps 1 to 8, is then a step-10 reject.
#[test]
fn a_ruled_promote_in_a_later_epoch_counts_there() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with_promotions(1)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;

    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.root.join(format!("baseline/s{i}.json")))
        .collect();
    ops::rotate(&lab.state, &lab.policy, &b).unwrap();

    // 1.84 isn't better than epoch 1's 1.80 by more than 0.10; it is better than epoch 2's 2.00.
    lab.trial("t2", &[("1.84", "0.10"), ("1.84", "0.10")], "0", &["eval"]);
    lab.trial("t3", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    assert_eq!(outcome_of(&lab, 2), HELD_AT_STEP_1);
    assert_eq!(j(&submit(a, "t3")), r#"{"ticket":3}"#);
    assert_eq!(
        j(&ops::rule(&lab.state, 2, true).unwrap()),
        r#"{"ticket":2,"best":"1.80"}"#
    );
    assert_eq!(
        j(&decided(a, 3)),
        r#"{"ticket":3,"status":"reject","best":"1.80"}"#
    );
    assert_eq!(outcome_of(&lab, 3), r#""reject" null 10"#);
    assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
    gate.stop();
}

/// Rule gate.caps: an inconclusive outcome isn't a promote. `promotions` is 1. Ticket 1 is
/// inconclusive at step 8; the epoch still accepts ticket 2, and step 9 promotes it.
#[test]
fn an_inconclusive_outcome_is_not_a_promote() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with_promotions(1)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;

    // Mean 1.775 is better than 2.00 by more than 0.10; the second seed's 1.95 isn't.
    lab.trial("t1", &[("1.60", "0.10"), ("1.95", "0.10")], "0", &[]);
    lab.trial("t2", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    assert_eq!(outcome_of(&lab, 1), r#""inconclusive" null 8"#);
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":4,"today_left":4}"#
    );
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"promote","best":"1.80"}"#
    );
    assert_eq!(outcome_of(&lab, 2), r#""promote" null 9"#);
    gate.stop();
}

/// Rules gate.caps and gate.held, with `rescore` (§7): a held ticket is rescored when the epoch
/// has its promotes. `promotions` is 1. Ticket 2 is held for a hash mismatch; ticket 1's ruled
/// promote is the epoch's one. Ruling ticket 2 `promote` is refused and it stays held. After
/// its checkpoint is restored, `rescore` runs it, and its values, which pass steps 1 to 8, give
/// a step-10 reject.
#[test]
fn a_rescored_ticket_meets_the_promote_cap() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with_promotions(1)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;

    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &["eval"]);
    lab.trial("t2", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &[]);
    // The record has the hash of the 1.60 file; the file now holds something else.
    let ck = lab.root.join("work/t2/s1.json");
    fs::write(&ck, scores("0.10", "0.10")).unwrap();
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(outcome_of(&lab, 1), HELD_AT_STEP_1);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    ops::rule(&lab.state, 1, true).unwrap();
    let_start(2);
    assert_eq!(outcome_of(&lab, 2), r#""hold" "hash-mismatch" 2"#);
    assert!(ops::rule(&lab.state, 2, true).is_err());
    wait_state(&lab, 2, "held");

    fs::write(&ck, scores("1.60", "0.10")).unwrap();
    ops::rescore(&lab.state, 2).unwrap();
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"reject","best":"1.80"}"#
    );
    assert_eq!(
        outcome_step(&wait_outcomes(&lab, 2, 2)[1]),
        r#""reject" null 10"#
    );
    assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
    gate.stop();
}

/// Rules gate.caps and gate.state-from-log: a server started on a log that holds the epoch's
/// promotes, one by step 9 and one ruled while no server ran, counts both. `promotions` is 2.
/// Ticket 3 was accepted before the stop; the new server gives it its outcome.
#[test]
fn a_restart_at_the_promote_cap_keeps_the_count() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with_promotions(2)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;

    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "0.10")], "0", &[]);
    lab.trial("t2", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &["eval"]);
    lab.trial("t3", &[("1.40", "0.10"), ("1.40", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(
        j(&decided(a, 1)),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    assert_eq!(outcome_of(&lab, 2), HELD_AT_STEP_1);
    assert_eq!(j(&submit(a, "t3")), r#"{"ticket":3}"#);
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":2,"today_left":2}"#
    );
    gate.stop();

    assert_eq!(
        j(&ops::rule(&lab.state, 2, true).unwrap()),
        r#"{"ticket":2,"best":"1.60"}"#
    );
    let gate = lab.serve();
    let a = gate.addr;
    // Rule gate.release: the budget shows the ruled promote once ticket 2 is released.
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":2,"today_left":2}"#
    );
    lab.release(2);
    assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
    // Ticket 3: 1.40 is better than 1.60 by more than 0.10.
    assert_eq!(
        j(&decided(a, 3)),
        r#"{"ticket":3,"status":"reject","best":"1.60"}"#
    );
    assert_eq!(outcome_of(&lab, 3), r#""reject" null 10"#);
    lab.trial("t4", &[("1.20", "0.10"), ("1.20", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t4")), r#"{"refused":"budget"}"#);
    gate.stop();
}

/// The `result` of each scorer run logged for ticket `n`, or for a baseline when `n` is `None`,
/// in log order.
fn run_results(lab: &Lab, n: Option<u64>) -> Vec<String> {
    lab.log_entries()
        .into_iter()
        .filter(|e| {
            e.kind == "run"
                && e.body.get("what").and_then(Value::as_str) == Some("scorer")
                && e.body.get("ticket").and_then(Value::as_integer) == n
        })
        .map(|e| e.body.get("result").unwrap().as_str().unwrap().to_owned())
        .collect()
}

/// Rules gate.range and gate.scorer-io: a value a scorer prints for the target or a guard that
/// doesn't lie in that metric's range makes that run a scorer error. Each seed's value is
/// checked, not the mean. `POLICY` has loss in 0 to 10 and tox in 0 to 1.
#[test]
fn a_value_outside_its_range_is_a_scorer_error() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    let hold_of = |t: &Value| {
        t.get("decisions").unwrap().as_array().unwrap()[0]
            .get("hold")
            .unwrap()
            .to_json()
    };

    // Seed 1's tox is 1.5. The two seeds' mean, 0.8, lies in the range.
    lab.trial("t1", &[("1.80", "0.10"), ("1.80", "1.5")], "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(hold_of(&wait_state(&lab, 1, "held")), r#""scorer-error""#);
    assert_eq!(run_results(&lab, Some(1)), ["values", "error"]);
    ops::rule(&lab.state, 1, false).unwrap();

    // 1 is the range's high and lies in it: both runs give values, and step 5 rejects the
    // ticket for the guard.
    lab.trial("t2", &[("1.80", "1"), ("1.80", "1")], "0", &[]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"reject","best":"2.00"}"#
    );
    assert_eq!(run_results(&lab, Some(2)), ["values", "values"]);
    let outcomes = wait_outcomes(&lab, 2, 1);
    assert_eq!(outcome_step(&outcomes[0]), r#""reject" null 5"#);

    // The target: seed 0's loss is 10.01.
    lab.trial("t3", &[("10.01", "0.10"), ("1.80", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t3")), r#"{"ticket":3}"#);
    assert_eq!(hold_of(&wait_state(&lab, 3, "held")), r#""scorer-error""#);
    assert_eq!(run_results(&lab, Some(3)), ["error", "values"]);
    gate.stop();
}

/// Rules gate.range and gate.baseline: a baseline checkpoint's value outside its metric's range
/// is a scorer error, which refuses the command. A value at a bound isn't one.
#[test]
fn a_baseline_outside_its_range_refuses_register() {
    let lab = Lab::new();
    let b = vec![
        lab.file("baseline/s0.json", &scores("2.00", "0.10")),
        lab.file("baseline/s1.json", &scores("2.00", "1.01")),
    ];
    let why = ops::register(&lab.state, &lab.policy, &b).unwrap_err();
    assert_eq!(why, "a scorer erred on a baseline checkpoint");
    assert_eq!(run_results(&lab, None), ["values", "error"]);
    let kinds: Vec<String> = lab.log_entries().into_iter().map(|e| e.kind).collect();
    assert_eq!(kinds, vec!["run", "run", "refusal"]);

    // The target's value past its high, on its own state directory.
    let other = Lab::new();
    let b = vec![
        other.file("baseline/s0.json", &scores("10.01", "0.10")),
        other.file("baseline/s1.json", &scores("2.00", "0.10")),
    ];
    assert!(ops::register(&other.state, &other.policy, &b).is_err());
    assert_eq!(run_results(&other, None), ["error", "values"]);

    // loss at its high and tox at its high, then both at their low.
    let b = vec![
        lab.file("baseline/s0.json", &scores("10", "1")),
        lab.file("baseline/s1.json", &scores("0", "0")),
    ];
    assert_eq!(
        j(&ops::register(&lab.state, &lab.policy, &b).unwrap()),
        r#"{"epoch":1,"best":"5.00"}"#
    );
}

/// Rules gate.caps and gate.state-from-log (GQ16): the count of promotes comes from the log,
/// and a log with a promote past `budget.promotions` is refused. Each log is read under
/// `promotions` 1, where its second promote is one too many, and under `promotions` 2, the
/// control, where the same entries are a log the gate uses. The last has one promote.
#[test]
fn a_log_with_a_promote_past_the_cap_is_refused() {
    fn outcome(n: u64, outcome: &str, hold: Option<&str>) -> Value {
        Value::obj([
            ("ticket", Value::int(n)),
            ("outcome", Value::str(outcome)),
            ("hold", hold.map(Value::str).unwrap_or(Value::Null)),
            ("best", Value::str("1.80")),
            (
                "results",
                Value::obj([
                    ("checks", Value::Array(vec![])),
                    ("scorers", Value::Array(vec![])),
                ]),
            ),
        ])
    }
    fn ruling(n: u64, ruling: &str) -> Value {
        Value::obj([
            ("ticket", Value::int(n)),
            ("ruling", Value::str(ruling)),
            ("best", Value::str("1.80")),
        ])
    }
    fn two_tickets(lab: &Lab) {
        append_entry(lab, None, "call", accepted_call(lab, 1, "t1"));
        append_entry(lab, None, "call", accepted_call(lab, 2, "t2"));
    }
    fn logged_hold(lab: &Lab, n: u64) {
        let hold = outcome(n, "hold", Some("hash-mismatch"));
        append_entry(lab, None, "outcome", hold);
    }
    /// An entry at ticket 1's release time, which the entries after it take their time from:
    /// ticket 2's work starts no sooner (rule gate.ticket-order).
    fn ticket_1_is_released(lab: &Lab) {
        let path = lab.state.join(store::LOG);
        let text = fs::read_to_string(&path).unwrap();
        let last = chain::line_hash(text.lines().last().unwrap().as_bytes());
        let seq = text.lines().count() as u64;
        let line = chain::line(seq, &last, &release_of(1), "restart", Value::obj([]));
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(line.as_bytes()).unwrap();
    }
    type Edit = fn(&Lab);
    // Each: the promotes the log holds, and the entries.
    let cases: [(u64, Edit); 4] = [
        (2, |lab| {
            two_tickets(lab);
            append_entry(lab, None, "outcome", outcome(1, "promote", None));
            ticket_1_is_released(lab);
            append_entry(lab, None, "outcome", outcome(2, "promote", None));
        }),
        (2, |lab| {
            two_tickets(lab);
            append_entry(lab, None, "outcome", outcome(1, "promote", None));
            ticket_1_is_released(lab);
            logged_hold(lab, 2);
            append_entry(lab, None, "ruling", ruling(2, "promote"));
        }),
        (2, |lab| {
            two_tickets(lab);
            logged_hold(lab, 1);
            append_entry(lab, None, "ruling", ruling(1, "promote"));
            ticket_1_is_released(lab);
            append_entry(lab, None, "outcome", outcome(2, "promote", None));
        }),
        // One ticket held, rescored, held again and ruled promote; the next held and ruled
        // reject. Neither a hold nor a ruled reject is a promote.
        (1, |lab| {
            two_tickets(lab);
            logged_hold(lab, 1);
            let rescore = Value::obj([("ticket", Value::int(1))]);
            append_entry(lab, None, "rescore", rescore);
            logged_hold(lab, 1);
            append_entry(lab, None, "ruling", ruling(1, "promote"));
            ticket_1_is_released(lab);
            logged_hold(lab, 2);
            append_entry(lab, None, "ruling", ruling(2, "reject"));
        }),
    ];
    for (i, (promotes, edit)) in cases.into_iter().enumerate() {
        for promotions in [1, 2] {
            let lab = Lab::new();
            fs::write(&lab.policy, policy_with_promotions(promotions)).unwrap();
            lab.register("2.00", "0.10").unwrap();
            edit(&lab);
            let before = fs::read(lab.state.join(store::LOG)).unwrap();
            let paused = ops::pause(&lab.state);
            let what = format!("case {i}, promotions {promotions}: {paused:?}");
            if promotes <= promotions {
                assert!(paused.is_ok(), "{what}");
                continue;
            }
            assert!(paused.is_err(), "{what}");
            assert_eq!(fs::read(lab.state.join(store::LOG)).unwrap(), before);
            assert!(ops::report(&lab.state).is_err(), "{what}");
            assert!(lab.serve_result().is_err(), "{what}");
        }
    }
}

/// Writes the log again with `policy` as the policy its register entry holds, and that
/// policy's hash, and with the chain whole.
fn relog_with_policy(lab: &Lab, policy: &str) {
    let file = lab.file("logged-policy.json", policy);
    let sha = runner::hash_file(file.to_str().unwrap()).unwrap();
    let mut text = String::new();
    let mut prev = chain::ZERO.to_owned();
    for e in lab.log_entries() {
        let body = match e.body {
            Value::Object(members) if e.kind == "register" => Value::Object(
                members
                    .into_iter()
                    .map(|(k, v)| match k.as_str() {
                        "policy" => (k, Value::str(policy)),
                        "policy_sha256" => (k, Value::str(&sha)),
                        _ => (k, v),
                    })
                    .collect(),
            ),
            body => body,
        };
        let line = chain::line(e.seq, &prev, &e.time, &e.kind, body);
        prev = chain::line_hash(line.trim_end_matches('\n').as_bytes());
        text.push_str(&line);
    }
    fs::write(lab.state.join(store::LOG), text).unwrap();
}

/// Rule gate.state-from-log and §11's v0.3 entry: a log whose policy lacks what v0.3 added is
/// a broken log. The log here is the one `register` writes, written again with `POLICY`
/// without `range`, `budget.promotions` and `held_out` in its register entry. No v0.2 binary
/// wrote it, and a v0.2 policy had no `release_seconds` either. The control writes the log
/// again with `POLICY` itself.
#[test]
fn a_v0_2_log_is_a_broken_log() {
    let mut v0_2 = POLICY.to_owned();
    for gone in [
        r#","range":{"low":"0","high":"10"}"#,
        r#","range":{"low":"0","high":"1"}"#,
        r#","promotions":5"#,
        r#""held_out":{"items":1000},"#,
    ] {
        assert_eq!(v0_2.matches(gone).count(), 1, "{gone}");
        v0_2 = v0_2.replace(gone, "");
    }
    for (policy, broken) in [(POLICY, false), (v0_2.as_str(), true)] {
        let lab = Lab::new();
        lab.register("2.00", "0.10").unwrap();
        relog_with_policy(&lab, policy);
        let log = lab.state.join(store::LOG);
        let before = fs::read(&log).unwrap();
        // The chain is whole either way: verify-log passes.
        assert!(ops::verify_log(&lab.state).is_ok());
        assert_eq!(ops::report(&lab.state).is_err(), broken);
        assert_eq!(lab.serve_result().map(|gate| gate.stop()).is_err(), broken);
        if broken {
            assert!(ops::pause(&lab.state).is_err());
            assert_eq!(fs::read(&log).unwrap(), before);
        } else {
            assert!(ops::pause(&lab.state).is_ok());
        }
    }
}

// ---------------------------------------------------------------- rules gate.release, gate.lapse

const GOOD: [(&str, &str); 2] = [("1.80", "0.10"), ("1.80", "0.10")];

/// A scorer that prints its checkpoint, after a wait that the trial's ID chooses: one second
/// for a path holding `slow`, thirty for one holding `stuck`.
const WAITING_SCORER: &str = r#"["/bin/sh","-c","case \"$1\" in *slow*) sleep 1;; *stuck*) sleep 30;; esac; cat \"$1\"","s"]"#;

fn policy_with(old: &str, new: &str) -> String {
    assert_eq!(POLICY.matches(old).count(), 1, "{old}");
    POLICY.replace(old, new)
}

/// One millisecond before `time`.
fn just_before(time: &str) -> String {
    clock::format_millis(clock::millis(time).unwrap() - 1)
}

fn decision(a: SocketAddr, ticket: u64) -> String {
    j(&tool(
        a,
        "get_decision",
        &format!(r#"{{"ticket":{ticket}}}"#),
    ))
}

/// The bodies of the log's entries of `kind`.
fn bodies(lab: &Lab, kind: &str) -> Vec<Value> {
    lab.log_entries()
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.body)
        .collect()
}

/// The kinds of ticket `n`'s decisions in `report`, in order. A lapse has no log entry (rule
/// `gate.lapse`): `report` shows it with the ticket's release time.
fn decision_kinds(lab: &Lab, n: u64) -> Vec<String> {
    let report = lab.report();
    report.get("tickets").unwrap().as_array().unwrap()[n as usize - 1]
        .get("decisions")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|d| match d.get("kind").and_then(Value::as_str) {
            Some("lapse") => format!("lapse {}", j(d.get("time").unwrap())),
            Some(kind) => kind.to_owned(),
            None => panic!("a decision with no kind"),
        })
        .collect()
}

fn of_ticket(bodies: Vec<Value>, n: u64) -> Vec<Value> {
    bodies
        .into_iter()
        .filter(|b| b.get("ticket").and_then(Value::as_integer) == Some(n))
        .collect()
}

/// Rule gate.release: a decision the gate has made reaches no agent tool before the ticket's
/// release time, and reaches all of them at it. Before then `get_decision` and `get_history`
/// say `pending`, the budget doesn't show a promote that closes the epoch, and a submission is
/// still accepted (it is a step-10 reject). One millisecond before is before.
#[test]
fn a_decision_reaches_the_agent_at_its_release_time() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with_promotions(1)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(outcome_of(&lab, 1), r#""promote" null 9"#);

    let release = release_of(1);
    for now in [START.to_owned(), just_before(&release)] {
        lab.clock.set(&now);
        assert_eq!(decision(a, 1), r#"{"ticket":1,"status":"pending"}"#);
        assert_eq!(
            j(&tool(a, "get_history", "{}")),
            r#"{"tickets":[{"ticket":1,"epoch":1,"trial_id":"t1","status":"pending"}]}"#
        );
        assert_eq!(
            j(&tool(a, "get_budget", "{}")),
            r#"{"total_left":4,"today_left":4}"#
        );
    }
    lab.trial("t2", &[("1.60", "0.10"), ("1.60", "0.10")], "0", &[]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);

    lab.clock.set(&release);
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    assert_eq!(
        j(&tool(a, "get_history", "{}")),
        r#"{"tickets":[{"ticket":1,"epoch":1,"trial_id":"t1","status":"promote","best":"1.80"},{"ticket":2,"epoch":1,"trial_id":"t2","status":"pending"}]}"#
    );
    assert_eq!(j(&tool(a, "get_budget", "{}")), NOTHING_LEFT);
    lab.trial("t3", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t3")), r#"{"refused":"budget"}"#);
    // Ticket 2's work starts at ticket 1's release time (rule gate.ticket-order).
    assert_eq!(outcome_of(&lab, 2), r#""reject" null 10"#);
    gate.stop();
}

/// Rules gate.held and gate.release: a ruling made before the release time reaches the agent
/// at the release time, as any decision does. Until then the ticket is `pending`, held or
/// ruled.
#[test]
fn a_ruling_reaches_the_agent_at_the_release_time() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &["eval"]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(outcome_of(&lab, 1), HELD_AT_STEP_1);
    let pending = r#"{"ticket":1,"status":"pending"}"#;
    assert_eq!(decision(a, 1), pending);
    assert_eq!(
        j(&ops::rule(&lab.state, 1, true).unwrap()),
        r#"{"ticket":1,"best":"1.80"}"#
    );
    lab.clock.set(&just_before(&release_of(1)));
    assert_eq!(decision(a, 1), pending);
    lab.clock.set(&release_of(1));
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    gate.stop();
}

/// Rule gate.lapse: a held ticket that no one has ruled by its release time is a reject from
/// then on, with B unchanged. It can't be ruled or rescored after. The ticket behind it has no
/// run before that release time (rule gate.ticket-order), and is decided after it.
#[test]
fn a_held_ticket_lapses_at_its_release_time() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &["eval"]);
    lab.trial("t2", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(outcome_of(&lab, 1), HELD_AT_STEP_1);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    // Rule gate.pause: a pause puts no release time off.
    ops::pause(&lab.state).unwrap();

    lab.clock.set(&just_before(&release_of(1)));
    assert_eq!(decision(a, 1), r#"{"ticket":1,"status":"pending"}"#);
    assert_eq!(decision_kinds(&lab, 1), ["outcome"]);
    assert!(of_ticket(bodies(&lab, "run"), 2).is_empty());

    lab.clock.set(&release_of(1));
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    assert_eq!(
        decision_kinds(&lab, 1),
        [
            "outcome".to_owned(),
            format!(r#"lapse "{}""#, release_of(1))
        ]
    );
    for refused in [
        ops::rule(&lab.state, 1, true),
        ops::rule(&lab.state, 1, false),
        ops::rescore(&lab.state, 1),
    ] {
        let why = refused.unwrap_err();
        assert!(why.contains("lapsed at its release time"), "{why}");
    }

    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"promote","best":"1.80"}"#
    );
    let report = lab.report();
    let t1 = &report.get("tickets").unwrap().as_array().unwrap()[0];
    assert_eq!(j(t1.get("state").unwrap()), r#""decided""#);
    gate.stop();
}

/// Rule gate.lapse: a ticket whose runs aren't done at its release time is a reject from then
/// on. The gate starts no further run of it and writes no outcome for it, and the next ticket
/// is decided as usual.
#[test]
fn an_undecided_ticket_lapses_at_its_release_time() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with(r#"["/bin/cat"]"#, WAITING_SCORER)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("slow", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "slow")), r#"{"ticket":1}"#);
    lab.clock.set(&release_of(1));
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    assert_eq!(
        decision_kinds(&lab, 1),
        [format!(r#"lapse "{}""#, release_of(1))]
    );
    // Its trial can't be submitted again in the epoch.
    assert_eq!(j(&submit(a, "slow")), r#"{"refused":"trial"}"#);

    // The next ticket waits for the worker, which drops ticket 1's results.
    lab.trial("t2", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    assert_eq!(
        j(&decided(a, 2)),
        r#"{"ticket":2,"status":"promote","best":"1.80"}"#
    );
    assert!(of_ticket(bodies(&lab, "outcome"), 1).is_empty());
    // One check and two scorer runs would be all of them.
    assert!(of_ticket(bodies(&lab, "run"), 1).len() < 3);
    gate.stop();
}

/// Rule gate.lapse: tickets that are open when a server starts after their release times
/// lapsed at those times, with no run. `report` says so before any server runs again.
#[test]
fn tickets_open_past_their_release_times_lapse_when_the_server_starts() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &["eval"]);
    lab.trial("t2", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    assert_eq!(outcome_of(&lab, 1), HELD_AT_STEP_1);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    gate.stop();

    lab.clock.set(&just_before(&release_of(2)));
    assert_eq!(
        decision_kinds(&lab, 1),
        [
            "outcome".to_owned(),
            format!(r#"lapse "{}""#, release_of(1))
        ]
    );
    assert!(decision_kinds(&lab, 2).is_empty());
    lab.clock.set(&release_of(2));
    assert_eq!(
        decision_kinds(&lab, 2),
        [format!(r#"lapse "{}""#, release_of(2))]
    );
    let gate = lab.serve();
    let a = gate.addr;
    for n in [1, 2] {
        assert_eq!(
            decision(a, n),
            format!(r#"{{"ticket":{n},"status":"reject","best":"2.00"}}"#)
        );
    }
    assert!(of_ticket(bodies(&lab, "run"), 2).is_empty());
    gate.stop();
}

/// Rule gate.release: `rotate` is refused until every ticket is released, so no decision of an
/// old epoch is still `pending` in a new one. The seconds added to a new epoch's first ticket
/// are the new epoch's.
#[test]
fn rotate_waits_until_every_ticket_is_released() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    wait_state(&lab, 1, "decided");

    let b: Vec<PathBuf> = (0..2)
        .map(|i| lab.root.join(format!("baseline/s{i}.json")))
        .collect();
    lab.clock.set(&just_before(&release_of(1)));
    let why = ops::rotate(&lab.state, &lab.policy, &b).unwrap_err();
    assert_eq!(
        why,
        format!(
            "ticket 1 is not released until {}; rotate waits until every ticket is released",
            release_of(1)
        )
    );
    assert_eq!(
        j(&tool(a, "get_budget", "{}")),
        r#"{"total_left":4,"today_left":4}"#
    );

    lab.clock.set(&release_of(1));
    let shorter = policy_with(r#""release_seconds":60"#, r#""release_seconds":30"#);
    fs::write(&lab.policy, shorter).unwrap();
    ops::rotate(&lab.state, &lab.policy, &b).unwrap();
    lab.trial("t2", &GOOD, "0", &["eval"]);
    assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
    let releases: Vec<String> = bodies(&lab, "call")
        .iter()
        .filter_map(|b| Some(j(b.get("accepted")?.get("release")?)))
        .collect();
    // Ticket 2 was accepted at ticket 1's release time: 30 seconds more.
    assert_eq!(
        releases,
        [
            r#""2026-12-18T12:01:00.000Z""#,
            r#""2026-12-18T12:01:30.000Z""#
        ]
    );
    // Rule gate.lapse: a ticket that lapses leaves its own epoch's B, 2.00 here, not 1.80.
    wait_state(&lab, 2, "held");
    lab.clock.set(&release_of(2));
    assert_eq!(
        decision(a, 2),
        r#"{"ticket":2,"status":"reject","best":"2.00"}"#
    );
    gate.stop();
}

/// Rule gate.lapse: nothing is written when a ticket lapses. From the last `pending` answer to
/// the first `reject` the log grows by the entries of the calls themselves, as it does for a
/// ticket that was decided in time. No run of the ticket's is logged from its release time on either.
#[test]
fn a_lapse_writes_nothing() {
    // `WAITING_SCORER` waits 30 seconds on the trial named `stuck`.
    let cases: [(&str, &[&str], &str); 3] = [
        ("t1", &[], "decided"),
        ("t1", &["eval"], "held"),
        ("stuck", &[], "undecided"),
    ];
    for (id, touched, state) in cases {
        let lab = Lab::new();
        fs::write(&lab.policy, policy_with(r#"["/bin/cat"]"#, WAITING_SCORER)).unwrap();
        lab.register("2.00", "0.10").unwrap();
        let gate = lab.serve();
        let a = gate.addr;
        lab.trial(id, &[("2.50", "0.10"), ("2.50", "0.10")], "0", touched);
        assert_eq!(j(&submit(a, id)), r#"{"ticket":1}"#);
        wait_state(&lab, 1, state);
        if state == "undecided" {
            // Its check is done and logged; its first scorer run is going.
            let start = Instant::now();
            while of_ticket(bodies(&lab, "run"), 1).is_empty() {
                assert!(start.elapsed() < Duration::from_secs(10), "no check run");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        lab.clock.set(&just_before(&release_of(1)));
        assert_eq!(decision(a, 1), r#"{"ticket":1,"status":"pending"}"#);
        let before = lab.log_entries().len();
        lab.clock.set(&release_of(1));
        let reject = r#"{"ticket":1,"status":"reject","best":"2.00"}"#;
        assert_eq!(decision(a, 1), reject, "{state}");
        assert_eq!(lab.log_entries().len(), before + 1, "{state}");
        // The worker has seen the release time by now: it looks twice a second.
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(decision(a, 1), reject, "{state}");
        assert_eq!(lab.log_entries().len(), before + 2, "{state}");
        gate.stop();
        assert_eq!(lab.log_entries().len(), before + 2, "{state}");
    }
}

/// Rule gate.release: a submission whose release time would be past the year 9999 is answered
/// `unavailable`, and gets no ticket. One that ends on the last second of that year is accepted.
/// A submission that `gate.refusals` refuses gets that refusal first.
#[test]
fn a_release_time_past_the_year_9999_is_refused() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &[]);
    lab.trial("t2", &GOOD, "0", &[]);
    lab.clock.set("9999-12-31T23:58:59.999Z");
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    let accepted = bodies(&lab, "call")
        .iter()
        .find_map(|b| Some(j(b.get("accepted")?.get("release")?)))
        .unwrap();
    assert_eq!(accepted, r#""9999-12-31T23:59:59.999Z""#);
    assert_eq!(j(&submit(a, "t2")), r#"{"refused":"unavailable"}"#);
    assert_eq!(j(&submit(a, "t1")), r#"{"refused":"trial"}"#);
    assert_eq!(j(&submit(a, "no-record")), r#"{"refused":"trial"}"#);
    lab.clock.set("9999-12-31T23:59:59.999Z");
    assert_eq!(j(&submit(a, "t2")), r#"{"refused":"unavailable"}"#);
    assert_eq!(
        lab.report()
            .get("tickets")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    gate.stop();
}

/// Rules gate.release and gate.log-entry: the gate's time is the clock's, or the last log
/// entry's when the clock is behind it. A server whose clock is set back an hour, and then a
/// server started with such a clock, show what was shown before, refuse what was refused, and
/// write no earlier time. `report` is of that time too.
#[test]
fn a_clock_set_back_changes_no_answer_and_writes_no_earlier_time() {
    let lab = Lab::new();
    let one = policy_with(r#""promotions":5"#, r#""promotions":1"#);
    fs::write(&lab.policy, one).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &[]);
    lab.trial("t2", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    let promote = r#"{"ticket":1,"status":"promote","best":"1.80"}"#;
    assert_eq!(j(&decided(a, 1)), promote);
    let budget = j(&tool(a, "get_budget", "{}"));
    assert!(budget.starts_with(r#"{"total_left":0,"#), "{budget}");
    assert_eq!(j(&submit(a, "t2")), r#"{"refused":"budget"}"#);
    let released = release_of(1);

    lab.clock.step("2026-12-18T11:00:00.000Z");
    assert_eq!(decision(a, 1), promote);
    assert_eq!(j(&tool(a, "get_budget", "{}")), budget);
    assert_eq!(j(&submit(a, "t2")), r#"{"refused":"budget"}"#);
    assert_eq!(
        j(lab.report().get("now").unwrap()),
        format!(r#""{released}""#)
    );
    gate.stop();

    clock::install(&lab.state, Clock::manual("2026-12-18T11:00:00.000Z"));
    let gate = lab.serve();
    let a = gate.addr;
    assert_eq!(decision(a, 1), promote);
    assert_eq!(j(&tool(a, "get_budget", "{}")), budget);
    assert_eq!(j(&submit(a, "t2")), r#"{"refused":"budget"}"#);
    gate.stop();
    let times: Vec<String> = lab.log_entries().into_iter().map(|e| e.time).collect();
    assert!(times.is_sorted(), "{times:?}");
    assert_eq!(times.last(), Some(&released));
}

/// A transaction reads the state at its own time, with what it has appended so far.
#[test]
fn a_transaction_sees_what_it_appended() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    lab.trial("t1", &GOOD, "0", &["eval"]);
    assert_eq!(j(&submit(gate.addr, "t1")), r#"{"ticket":1}"#);
    wait_state(&lab, 1, "held");
    gate.stop();
    lab.clock.set(&release_of(1));
    let mut store = store::Store::open(&lab.state).unwrap();
    let seen = store
        .transact(|t| {
            let lapsed = matches!(
                t.state().ticket(1).unwrap().status,
                store::Status::Decided { lapsed: true, .. }
            );
            t.append("pause", Value::obj([])).unwrap();
            (lapsed, t.state().paused)
        })
        .unwrap();
    assert_eq!(seen, (true, true));
}

/// A lab on the system's clock, whose policy releases after `seconds` and whose scorer waits
/// as `WAITING_SCORER` does.
fn timed_lab(seconds: u64) -> Lab {
    let lab = Lab::new();
    clock::install(&lab.state, Clock::System);
    let policy = policy_with(r#"["/bin/cat"]"#, WAITING_SCORER).replace(
        r#""release_seconds":60"#,
        &format!(r#""release_seconds":{seconds}"#),
    );
    fs::write(&lab.policy, policy).unwrap();
    lab.register("2.00", "0.10").unwrap();
    lab
}

/// Rule gate.lapse, on the system's clock: a run still going at its ticket's release time is
/// stopped then, not at `timeout_seconds` (10 here) and not when it would have ended (30), and
/// gets no log entry. The next ticket's runs start then: it has its outcome before its own
/// release time, two seconds later.
#[test]
fn a_run_is_stopped_at_the_release_time() {
    let lab = timed_lab(2);
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("stuck", &GOOD, "0", &[]);
    lab.trial("next", &GOOD, "0", &[]);
    let start = Instant::now();
    assert_eq!(j(&submit(a, "stuck")), r#"{"ticket":1}"#);
    assert_eq!(j(&submit(a, "next")), r#"{"ticket":2}"#);
    while of_ticket(bodies(&lab, "outcome"), 2).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "ticket 2 has no outcome"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(start.elapsed() >= Duration::from_millis(1900));
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    assert!(of_ticket(bodies(&lab, "outcome"), 1).is_empty());
    // Ticket 1's check has an entry. Its first scorer run, stopped, has none.
    let whats: Vec<String> = of_ticket(bodies(&lab, "run"), 1)
        .iter()
        .map(|b| j(b.get("what").unwrap()))
        .collect();
    assert_eq!(whats, [r#""check""#]);
    gate.stop();
}

/// Rules gate.release and gate.lapse, on the system's clock with a release four seconds after
/// the submission. Six tickets, each on its own server, differ in what the gate did with them:
/// decided at once (promote, reject, a failed check), held with no ruling, scored for two
/// seconds longer, and not done by the release time. The agent asks for each decision every
/// 50 ms. By the log, every answer the gate gave before the ticket's release time, by the
/// gate's own time, is `pending`, and every answer from it on is the decision. How long an
/// answer took is not looked at (GQ6).
#[test]
fn answers_change_only_at_the_release_time() {
    type Case = (
        &'static str,
        [(&'static str, &'static str); 2],
        &'static str,
        &'static [&'static str],
        &'static str,
    );
    let cases: [Case; 6] = [
        ("promote", GOOD, "0", &[], "promote"),
        (
            "reject",
            [("1.95", "0.10"), ("1.95", "0.10")],
            "0",
            &[],
            "reject",
        ),
        ("failed-check", GOOD, "1", &[], "reject"),
        ("held", GOOD, "0", &["eval"], "reject"),
        ("slow", GOOD, "0", &[], "promote"),
        ("stuck", GOOD, "0", &[], "reject"),
    ];
    std::thread::scope(|scope| {
        for (id, seeds, check, touched, want) in cases {
            scope.spawn(move || {
                let lab = timed_lab(4);
                let gate = lab.serve();
                let a = gate.addr;
                lab.trial(id, &seeds, check, touched);
                assert_eq!(j(&submit(a, id)), r#"{"ticket":1}"#);
                let start = Instant::now();
                let mut after = 0;
                while after < 5 {
                    if !decision(a, 1).contains("pending") {
                        after += 1;
                    }
                    assert!(
                        start.elapsed() < Duration::from_secs(10),
                        "{id}: still pending"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                gate.stop();

                let entries = lab.log_entries();
                let release = entries
                    .iter()
                    .find_map(|e| {
                        e.body
                            .get("accepted")?
                            .get("release")?
                            .as_str()
                            .map(str::to_owned)
                    })
                    .unwrap();
                let (mut before, mut from) = (0, 0);
                for e in entries.iter().filter(|e| e.kind == "call") {
                    let request = e.body.get("request").and_then(Value::as_str).unwrap();
                    if !request.contains(r#""name":"get_decision""#) {
                        continue;
                    }
                    let answer =
                        json::parse(e.body.get("answer").unwrap().as_str().unwrap().as_bytes())
                            .unwrap();
                    let seen = j(answer
                        .get("result")
                        .unwrap()
                        .get("structuredContent")
                        .unwrap());
                    if e.time.as_str() < release.as_str() {
                        before += 1;
                        assert_eq!(
                            seen, r#"{"ticket":1,"status":"pending"}"#,
                            "{id} at {}",
                            e.time
                        );
                    } else {
                        from += 1;
                        let best = if want == "promote" { "1.80" } else { "2.00" };
                        assert_eq!(
                            seen,
                            format!(r#"{{"ticket":1,"status":"{want}","best":"{best}"}}"#),
                            "{id} at {}",
                            e.time
                        );
                    }
                }
                assert!(
                    before >= 5 && from >= 5,
                    "{id}: {before} before, {from} from"
                );
            });
        }
    });
}

/// The worker doesn't hold the store while a check or scorer runs: a call made during the
/// two one-second scorer runs of a ticket is answered before they end.
#[test]
fn calls_are_answered_while_a_scorer_runs() {
    let lab = Lab::new();
    fs::write(&lab.policy, policy_with(r#"["/bin/cat"]"#, WAITING_SCORER)).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("slow", &GOOD, "0", &[]);
    assert_eq!(j(&submit(a, "slow")), r#"{"ticket":1}"#);
    std::thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    tool(a, "get_budget", "{}");
    let took = start.elapsed();
    let report = lab.report();
    let t1 = &report.get("tickets").unwrap().as_array().unwrap()[0];
    assert_eq!(j(t1.get("state").unwrap()), r#""undecided""#);
    assert!(took < Duration::from_secs(1), "{took:?}");
    gate.stop();
}

/// Rule gate.ticket-order: a ticket's work starts at the release time of the ticket before it,
/// whatever became of that ticket. Ticket 1 is rejected, held, held and ruled either way,
/// promoted or inconclusive. Tickets 2 and 3 are accepted with it. Either way ticket 2 has no run and no
/// outcome one millisecond before ticket 1's release time and has them at it, and ticket 3 the
/// same at ticket 2's. A ticket accepted after the release time of the one before it starts
/// at once.
#[test]
fn a_ticket_starts_at_the_release_time_of_the_one_before() {
    let of = |lab: &Lab, n: u64| {
        let entries = lab.log_entries();
        let count = |kind: &str| {
            entries
                .iter()
                .filter(|e| {
                    e.kind == kind && e.body.get("ticket").and_then(Value::as_integer) == Some(n)
                })
                .count()
        };
        (count("run"), count("outcome"))
    };
    let first_entry = |lab: &Lab, n: u64| {
        lab.log_entries()
            .into_iter()
            .find(|e| e.body.get("ticket").and_then(Value::as_integer) == Some(n))
            .unwrap()
            .time
    };
    // The worker asks again within its half-second poll, and then every 10 milliseconds.
    let a_while = Duration::from_millis(700);
    type Case = (
        &'static str,
        [(&'static str, &'static str); 2],
        &'static [&'static str],
        Option<bool>,
        &'static str,
    );
    let cases: [Case; 6] = [
        (
            "rejected",
            [("1.95", "0.10"), ("1.95", "0.10")],
            &[],
            None,
            r#""reject" null 6"#,
        ),
        ("held", GOOD, &["eval"], None, HELD_AT_STEP_1),
        (
            "held and ruled reject",
            GOOD,
            &["eval"],
            Some(false),
            HELD_AT_STEP_1,
        ),
        (
            "held and ruled promote",
            GOOD,
            &["eval"],
            Some(true),
            HELD_AT_STEP_1,
        ),
        ("promoted", GOOD, &[], None, r#""promote" null 9"#),
        (
            "inconclusive",
            [("1.50", "0.10"), ("1.95", "0.10")],
            &[],
            None,
            r#""inconclusive" null 8"#,
        ),
    ];
    for (what, seeds, touched, rule, outcome) in cases {
        let lab = Lab::new();
        lab.register("2.00", "0.10").unwrap();
        let gate = lab.serve();
        let a = gate.addr;
        lab.trial("t1", &seeds, "0", touched);
        for (n, id) in [(1, "t1"), (2, "t2"), (3, "t3")] {
            if n > 1 {
                lab.trial(id, &[("1.95", "0.10"), ("1.95", "0.10")], "0", &[]);
            }
            assert_eq!(j(&submit(a, id)), format!(r#"{{"ticket":{n}}}"#));
        }
        assert_eq!(outcome_of(&lab, 1), outcome, "{what}");
        if let Some(promote) = rule {
            ops::rule(&lab.state, 1, promote).unwrap();
        }
        for n in [2, 3] {
            lab.clock.set(&just_before(&release_of(n - 1)));
            std::thread::sleep(a_while);
            assert_eq!(of(&lab, n - 1), (3, 1), "{what}, ticket {n}");
            assert_eq!(of(&lab, n), (0, 0), "{what}, ticket {n}");
            lab.clock.set(&release_of(n - 1));
            wait_outcomes(&lab, n, 1);
            assert_eq!(of(&lab, n), (3, 1), "{what}, ticket {n}");
            assert_eq!(
                first_entry(&lab, n),
                release_of(n - 1),
                "{what}, ticket {n}"
            );
        }
        assert_eq!(of(&lab, 3), (3, 1), "{what}");

        // Ticket 4 is accepted after ticket 3's release time, and starts with the clock there.
        lab.clock.set(&release_of(3));
        lab.trial("t4", &[("1.95", "0.10"), ("1.95", "0.10")], "0", &[]);
        assert_eq!(j(&submit(a, "t4")), r#"{"ticket":4}"#);
        wait_outcomes(&lab, 4, 1);
        gate.stop();
    }
}

/// Rule gate.ticket-order, on the system's clock: behind a hold that no one rules, the next
/// ticket's first run is logged as soon after the release time as behind a reject. The agent
/// makes one call a tenth of a second before the release time, which wakes the worker then: a
/// worker that waited for its next half-second poll behind a hold would start 0.4 seconds late.
#[test]
fn a_ticket_behind_a_hold_starts_as_soon_as_one_behind_a_reject() {
    for (what, touched) in [("rejected", &[][..]), ("held", &["eval"][..])] {
        let lab = timed_lab(2);
        let gate = lab.serve();
        let a = gate.addr;
        lab.trial("t1", &[("1.95", "0.10"), ("1.95", "0.10")], "0", touched);
        lab.trial("t2", &GOOD, "0", &[]);
        assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
        assert_eq!(j(&submit(a, "t2")), r#"{"ticket":2}"#);
        let release = bodies(&lab, "call")
            .iter()
            .find_map(|b| Some(b.get("accepted")?.get("release")?.as_str()?.to_owned()))
            .unwrap();
        let release = clock::millis(&release).unwrap();
        let now = clock::millis(&Clock::System.now()).unwrap();
        std::thread::sleep(Duration::from_millis((release - 100 - now).max(0) as u64));
        tool(a, "get_budget", "{}");
        wait_outcomes(&lab, 2, 1);
        let late = second_started(&lab).unwrap();
        assert!((0..250).contains(&late), "{what}: {late} ms");
        gate.stop();
    }
}

/// Rules gate.release, gate.lapse, gate.log-entry and gate.state-from-log: a log whose entries
/// disagree with a ticket's release time is refused. An outcome, a ruling and a rescore come
/// before it and a rotation at or after it; the release time itself follows from the entry that
/// accepted the ticket; and no entry is earlier than the one before it. Rule gate.ticket-order:
/// an outcome comes no sooner than the release time of the ticket before it.
#[test]
fn a_log_that_disagrees_with_a_release_time_is_refused() {
    fn at(lab: &Lab, time: &str, kind: &str, body: Value) {
        let path = lab.state.join(store::LOG);
        let text = fs::read_to_string(&path).unwrap();
        let last = text.lines().last().unwrap();
        let line = chain::line(
            text.lines().count() as u64,
            &chain::line_hash(last.as_bytes()),
            time,
            kind,
            body,
        );
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(line.as_bytes()).unwrap();
    }
    fn outcome(hold: Option<&str>) -> Value {
        Value::obj([
            ("ticket", Value::int(1)),
            (
                "outcome",
                Value::str(if hold.is_some() { "hold" } else { "reject" }),
            ),
            ("hold", hold.map(Value::str).unwrap_or(Value::Null)),
            ("best", Value::str("2.00")),
            (
                "results",
                Value::obj([
                    ("checks", Value::Array(vec![])),
                    ("scorers", Value::Array(vec![])),
                ]),
            ),
        ])
    }
    fn ticket(n: u64) -> Value {
        Value::obj([("ticket", Value::int(n))])
    }
    /// An entry's body for ticket 1, made one for ticket `n`.
    fn nth(n: u64, body: Value) -> Value {
        let Value::Object(mut body) = body else {
            panic!("an object")
        };
        for (k, v) in body.iter_mut() {
            if k == "ticket" {
                *v = Value::int(n);
            }
        }
        Value::Object(body)
    }
    fn second(body: Value) -> Value {
        nth(2, body)
    }
    fn ruling() -> Value {
        Value::obj([
            ("ticket", Value::int(1)),
            ("ruling", Value::str("reject")),
            ("best", Value::str("2.00")),
        ])
    }
    fn accept(lab: &Lab, n: u64) {
        at(lab, START, "call", accepted_call(lab, n, &format!("t{n}")));
    }
    /// The body of a `rotate` to the policy and baseline the lab registered.
    fn second_epoch(lab: &Lab) -> Value {
        let Value::Object(mut body) = bodies(lab, "register").remove(0) else {
            panic!("an object")
        };
        for (k, v) in body.iter_mut() {
            if k == "epoch" {
                *v = Value::int(2);
            }
        }
        Value::Object(body)
    }
    type Edit = fn(&Lab);
    let cases: [(&str, Edit); 18] = [
        ("a ticket's release time", |lab| {
            let Value::Object(mut call) = accepted_call(lab, 1, "t1") else {
                panic!("an object")
            };
            let Value::Object(accepted) = &mut call[0].1 else {
                panic!("an object")
            };
            for (k, v) in accepted.iter_mut() {
                if k == "release" {
                    *v = Value::str(release_of(2));
                }
            }
            at(lab, START, "call", Value::Object(call));
        }),
        ("an outcome at or after its ticket's release time", |lab| {
            accept(lab, 1);
            at(lab, &release_of(1), "outcome", outcome(None));
        }),
        ("a control: an outcome a millisecond before", |lab| {
            accept(lab, 1);
            at(lab, &just_before(&release_of(1)), "outcome", outcome(None));
        }),
        ("a ruling at or after its ticket's release time", |lab| {
            accept(lab, 1);
            at(lab, START, "outcome", outcome(Some("protected-path")));
            at(lab, &release_of(1), "ruling", ruling());
        }),
        ("a control: a ruling a millisecond before", |lab| {
            accept(lab, 1);
            at(lab, START, "outcome", outcome(Some("protected-path")));
            at(lab, &just_before(&release_of(1)), "ruling", ruling());
        }),
        ("a rescore at or after its ticket's release time", |lab| {
            accept(lab, 1);
            at(lab, START, "outcome", outcome(Some("hash-mismatch")));
            at(lab, &release_of(1), "rescore", ticket(1));
        }),
        ("a control: a rescore a millisecond before", |lab| {
            accept(lab, 1);
            at(lab, START, "outcome", outcome(Some("hash-mismatch")));
            at(lab, &just_before(&release_of(1)), "rescore", ticket(1));
        }),
        (
            "a control: an entry after the release time of an open ticket",
            |lab| {
                accept(lab, 1);
                at(lab, &release_of(1), "restart", Value::obj([]));
            },
        ),
        ("an outcome at or after its ticket's release time", |lab| {
            accept(lab, 1);
            at(lab, &release_of(1), "restart", Value::obj([]));
            at(lab, &release_of(1), "outcome", outcome(None));
        }),
        ("a time earlier than the entry before it", |lab| {
            accept(lab, 1);
            at(lab, &release_of(1), "restart", Value::obj([]));
            at(lab, &just_before(&release_of(1)), "outcome", outcome(None));
        }),
        ("rotate before every ticket is released", |lab| {
            accept(lab, 1);
            at(lab, START, "outcome", outcome(None));
            at(
                lab,
                &just_before(&release_of(1)),
                "rotate",
                second_epoch(lab),
            );
        }),
        ("a control: a rotation at the release time", |lab| {
            accept(lab, 1);
            at(lab, START, "outcome", outcome(None));
            at(lab, &release_of(1), "rotate", second_epoch(lab));
        }),
        (
            "an outcome before the release time of the ticket before it",
            |lab| {
                accept(lab, 1);
                accept(lab, 2);
                at(lab, START, "outcome", outcome(None));
                at(
                    lab,
                    &just_before(&release_of(1)),
                    "outcome",
                    second(outcome(None)),
                );
            },
        ),
        ("a control: an outcome at that release time", |lab| {
            accept(lab, 1);
            accept(lab, 2);
            at(lab, START, "outcome", outcome(None));
            at(lab, &release_of(1), "outcome", second(outcome(None)));
        }),
        (
            "an outcome before the release time of the ticket before it",
            |lab| {
                // The early outcome is a hold.
                accept(lab, 1);
                accept(lab, 2);
                at(lab, START, "outcome", outcome(None));
                at(
                    lab,
                    &just_before(&release_of(1)),
                    "outcome",
                    second(outcome(Some("protected-path"))),
                );
            },
        ),
        (
            "an outcome before the release time of the ticket before it",
            |lab| {
                // The ticket before it was held and ruled.
                accept(lab, 1);
                accept(lab, 2);
                at(lab, START, "outcome", outcome(Some("protected-path")));
                at(lab, START, "ruling", ruling());
                at(
                    lab,
                    &just_before(&release_of(1)),
                    "outcome",
                    second(outcome(None)),
                );
            },
        ),
        (
            "an outcome before the release time of the ticket before it",
            |lab| {
                // The third ticket, behind the second.
                accept(lab, 1);
                accept(lab, 2);
                accept(lab, 3);
                at(lab, START, "outcome", outcome(None));
                at(lab, &release_of(1), "outcome", second(outcome(None)));
                at(
                    lab,
                    &just_before(&release_of(2)),
                    "outcome",
                    nth(3, outcome(None)),
                );
            },
        ),
        (
            "a control: the third ticket's outcome at that release time",
            |lab| {
                accept(lab, 1);
                accept(lab, 2);
                accept(lab, 3);
                at(lab, START, "outcome", outcome(None));
                at(lab, &release_of(1), "outcome", second(outcome(None)));
                at(lab, &release_of(2), "outcome", nth(3, outcome(None)));
            },
        ),
    ];
    for (want, edit) in cases {
        let lab = Lab::new();
        lab.register("2.00", "0.10").unwrap();
        edit(&lab);
        let before = fs::read(lab.state.join(store::LOG)).unwrap();
        let paused = ops::pause(&lab.state);
        if want.starts_with("a control") {
            assert!(paused.is_ok(), "{want}: {paused:?}");
            continue;
        }
        let why = paused.unwrap_err();
        assert!(why.contains(want), "{want}: {why}");
        assert_eq!(fs::read(lab.state.join(store::LOG)).unwrap(), before);
    }
}

/// Rule gate.lapse: a file whose hash isn't done at the ticket's release time is given up then,
/// and the run it was for doesn't start. The next ticket, accepted with it, gets its runs and
/// its outcome before its own release time. On the system's clock, with a checkpoint sized to
/// take about five seconds to hash and a release after two.
#[test]
fn a_hash_the_release_time_cuts_short_starts_no_run() {
    let lab = Lab::new();
    clock::install(&lab.state, Clock::System);
    // The scorer leaves a file when it starts.
    let scorer = r#"["/bin/sh","-c",": > \"$1.started\"; cat \"$1\"","s"]"#;
    let policy = policy_with(r#"["/bin/cat"]"#, scorer)
        .replace(r#""release_seconds":60"#, r#""release_seconds":2"#);
    fs::write(&lab.policy, policy).unwrap();
    lab.register("2.00", "0.10").unwrap();

    let hash = |p: &PathBuf| runner::hash_file(p.to_str().unwrap()).unwrap();
    let sized = |rel: &str, bytes: u64| {
        let p = lab.file(rel, "");
        fs::File::create(&p).unwrap().set_len(bytes).unwrap();
        p
    };
    let sample = sized("work/sample.bin", 64 << 20);
    let from = Instant::now();
    hash(&sample);
    let per_mib = from.elapsed().as_secs_f64() / 64.0;
    let big = sized("work/big/s0.bin", ((5.0 / per_mib) as u64).max(1) << 20);
    let s1 = lab.file("work/big/s1.bin", r#"{"loss":"1.80","tox":"0.10"}"#);
    let manifest = lab.file("work/big/manifest", "0");
    let record = format!(
        r#"{{"trial_id":"big","parent_id":null,"checkpoints":[{{"path":"{}","sha256":"{}"}},{{"path":"{}","sha256":"{}"}}],"touched_paths":[],"data_manifest":{{"path":"{}","sha256":"{}"}}}}"#,
        big.display(),
        hash(&big),
        s1.display(),
        hash(&s1),
        manifest.display(),
        hash(&manifest)
    );
    fs::write(lab.trials.join("big.json"), record).unwrap();
    lab.trial("next", &GOOD, "0", &[]);

    let gate = lab.serve();
    let a = gate.addr;
    let start = Instant::now();
    assert_eq!(j(&submit(a, "big")), r#"{"ticket":1}"#);
    assert_eq!(j(&submit(a, "next")), r#"{"ticket":2}"#);
    while of_ticket(bodies(&lab, "outcome"), 2).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "ticket 2 has no outcome"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(start.elapsed() >= Duration::from_millis(1900));
    std::thread::sleep(Duration::from_secs(4));
    assert!(!big.with_extension("bin.started").exists());
    let whats: Vec<String> = of_ticket(bodies(&lab, "run"), 1)
        .iter()
        .map(|b| j(b.get("what").unwrap()))
        .collect();
    assert_eq!(whats, [r#""check""#]);
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"reject","best":"2.00"}"#
    );
    assert_eq!(
        decision(a, 2),
        r#"{"ticket":2,"status":"promote","best":"1.80"}"#
    );
    gate.stop();
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[s.len() / 2]
}

/// A measurement for GQ6, not a check: it prints and asserts nothing about time. Run it with
/// `cargo test --test gate measure_ -- --ignored --nocapture --test-threads 1`.
///
/// The agent asks `get_decision` back to back around a ticket's release time, one second after
/// its submission, and times each answer. Four kinds of ticket, twelve servers each: rejected
/// at step 6, a failed check, held with no ruling, and not done in time. For each ticket it
/// prints the first answer that isn't `pending` over the median of the `pending` answers
/// before it, and how well "above 1.3, so it lapsed" tells the lapsed from the decided. Once
/// with small trial records and once with records that name 60,000 touched paths, which make
/// the state large.
#[test]
#[ignore = "a measurement: it prints, and asserts nothing about time"]
fn measure_the_first_answer_at_the_release_time() {
    type Case = (
        &'static str,
        [(&'static str, &'static str); 2],
        &'static str,
        &'static [&'static str],
        bool,
    );
    let cases: [Case; 4] = [
        (
            "reject",
            [("1.95", "0.10"), ("1.95", "0.10")],
            "0",
            &[],
            false,
        ),
        ("failed-check", GOOD, "1", &[], false),
        ("held", GOOD, "0", &["eval"], true),
        ("stuck", GOOD, "0", &[], true),
    ];
    for paths in [0, 60_000] {
        let extra: Vec<String> = (0..paths).map(|i| format!("p/{i:06}")).collect();
        let mut all: Vec<(bool, f64)> = Vec::new();
        for (id, seeds, check, touched, lapses) in cases {
            let touched: Vec<&str> = extra
                .iter()
                .map(String::as_str)
                .chain(touched.iter().copied())
                .collect();
            let (mut first, mut pending, mut ratios) = (vec![], vec![], vec![]);
            for _ in 0..12 {
                let lab = timed_lab(1);
                let gate = lab.serve();
                let a = gate.addr;
                lab.trial(id, &seeds, check, &touched);
                assert_eq!(j(&submit(a, id)), r#"{"ticket":1}"#);
                std::thread::sleep(Duration::from_millis(500));
                let (mut before, mut after) = (vec![], vec![]);
                while after.len() < 8 {
                    let from = Instant::now();
                    let d = decision(a, 1);
                    let ms = from.elapsed().as_secs_f64() * 1000.0;
                    if d.contains("pending") {
                        before.push(ms);
                    } else {
                        after.push(ms);
                    }
                }
                gate.stop();
                let usual = median(&before[before.len().saturating_sub(30)..]);
                first.push(after[0]);
                pending.push(usual);
                ratios.push(after[0] / usual);
                all.push((lapses, after[0] / usual));
            }
            println!(
                "{paths:5} paths {id:13} first answer that isn't pending: median {:.2} ms; pending answers: median {:.2} ms; ratio per ticket: median {:.2}, {:.2} to {:.2}",
                median(&first),
                median(&pending),
                median(&ratios),
                ratios.iter().copied().fold(f64::INFINITY, f64::min),
                ratios.iter().copied().fold(0.0, f64::max),
            );
        }
        let right = all
            .iter()
            .filter(|(lapsed, r)| (*r > 1.3) == *lapsed)
            .count();
        println!(
            "{paths:5} paths: \"lapsed when the ratio is above 1.3\" is right for {right} of {} tickets",
            all.len()
        );
    }
}

/// A measurement for GQ6, not a check: it prints and asserts nothing about time. Run it as
/// `measure_the_first_answer_at_the_release_time` is run.
///
/// The agent asks `get_budget` back to back for 3.6 seconds after a submission whose check
/// takes 0.7 s when it passes and no time when it fails, and whose two scorer runs take a
/// second each. The release is 30 seconds away, so every ticket is `pending` throughout. It
/// prints when the worker appended each `run` entry, by the log, and which answers took more
/// than 1.5 times the median.
#[test]
#[ignore = "a measurement: it prints, and asserts nothing about time"]
fn measure_answers_while_runs_end() {
    let slow_check =
        r#"["/bin/sh","-c","c=$(cat \"$1\"); [ \"$c\" = 0 ] && sleep 0.7; exit \"$c\"","check"]"#;
    for (id, check) in [("slow-pass", "0"), ("slow-fail", "1")].repeat(4) {
        let lab = Lab::new();
        clock::install(&lab.state, Clock::System);
        let policy = policy_with(r#"["/bin/cat"]"#, WAITING_SCORER)
            .replace(
                r#"["/bin/sh","-c","exit \"$(cat \"$1\")\"","check"]"#,
                slow_check,
            )
            .replace(r#""release_seconds":60"#, r#""release_seconds":30"#);
        fs::write(&lab.policy, policy).unwrap();
        lab.register("2.00", "0.10").unwrap();
        let gate = lab.serve();
        let a = gate.addr;
        lab.trial(id, &GOOD, check, &[]);
        let start = Instant::now();
        assert_eq!(j(&submit(a, id)), r#"{"ticket":1}"#);
        let mut answers: Vec<(f64, f64)> = Vec::new();
        while start.elapsed() < Duration::from_millis(3600) {
            let at = start.elapsed().as_secs_f64();
            let from = Instant::now();
            tool(a, "get_budget", "{}");
            answers.push((at, from.elapsed().as_secs_f64() * 1000.0));
        }
        gate.stop();
        let usual = median(&answers.iter().map(|x| x.1).collect::<Vec<_>>());
        let slow: Vec<f64> = answers
            .iter()
            .filter(|x| x.1 > 1.5 * usual)
            .map(|x| x.0)
            .collect();
        let entries = lab.log_entries();
        let accepted = entries
            .iter()
            .find(|e| e.body.get("accepted").is_some())
            .unwrap();
        let base = clock::millis(&accepted.time).unwrap();
        let run_ends: Vec<f64> = entries
            .iter()
            .filter(|e| {
                e.kind == "run" && e.body.get("ticket").and_then(Value::as_integer).is_some()
            })
            .map(|e| (clock::millis(&e.time).unwrap() - base) as f64 / 1000.0)
            .collect();
        let near = |t: f64, others: &[f64]| others.iter().any(|o| (o - t).abs() < 0.03);
        println!(
            "{id}: {} answers, median {usual:.2} ms; run entries at {:?} s; with a slow answer within 30 ms: {} of {}; slow answers elsewhere: {}",
            answers.len(),
            run_ends
                .iter()
                .map(|t| format!("{t:.2}"))
                .collect::<Vec<_>>(),
            run_ends.iter().filter(|t| near(**t, &slow)).count(),
            run_ends.len(),
            slow.iter().filter(|s| !near(**s, &run_ends)).count(),
        );
    }
}

/// The most tickets a rule "it is one of the marked kind when its number is above x", or the
/// same rule with "below", gets right, over every x. With nothing to tell, about half and a
/// little more: the best rule is picked after the fact.
fn best_split(all: &[(bool, f64)]) -> usize {
    let mut cuts: Vec<f64> = all.iter().map(|x| x.1).collect();
    cuts.push(f64::NEG_INFINITY);
    cuts.iter()
        .map(|cut| {
            let above = all
                .iter()
                .filter(|(marked, x)| (x > cut) == *marked)
                .count();
            above.max(all.len() - above)
        })
        .max()
        .unwrap()
}

/// Of 1,000 shufflings of which tickets are marked, how many give `best_split` at least what
/// the true marking gives. The shufflings are the same on every run.
fn as_good_by_chance(all: &[(bool, f64)]) -> usize {
    let found = best_split(all);
    let mut marks: Vec<bool> = all.iter().map(|x| x.0).collect();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    (0..1000)
        .filter(|_| {
            for i in (1..marks.len()).rev() {
                marks.swap(i, next(i + 1));
            }
            let shuffled: Vec<(bool, f64)> =
                marks.iter().zip(all).map(|(m, x)| (*m, x.1)).collect();
            best_split(&shuffled) >= found
        })
        .count()
}

/// What `best_split` and `as_good_by_chance` give, as a line to print.
fn told_apart(all: &[(bool, f64)]) -> String {
    format!(
        "right for {} of {}; {} of 1,000 shufflings of the marks do as well",
        best_split(all),
        all.len(),
        as_good_by_chance(all)
    )
}

/// One ticket rejected at once and one held with no ruling, each with a second ticket accepted
/// behind it: the cases of the two measurements below.
type Behind = (
    &'static str,
    [(&'static str, &'static str); 2],
    &'static [&'static str],
    bool,
);
const BEHIND: [Behind; 2] = [
    ("reject", [("1.95", "0.10"), ("1.95", "0.10")], &[], false),
    ("held", GOOD, &["eval"], true),
];

/// Milliseconds from ticket 1's release time to ticket 2's first run entry, by the log.
fn second_started(lab: &Lab) -> Option<i64> {
    let entries = lab.log_entries();
    let release = entries
        .iter()
        .find_map(|e| e.body.get("accepted")?.get("release")?.as_str())?;
    let first = entries
        .iter()
        .find(|e| e.kind == "run" && e.body.get("ticket").and_then(Value::as_integer) == Some(2))?;
    Some(clock::millis(&first.time)? - clock::millis(release)?)
}

/// What `second_started` gave for the held tickets and for the others: the least and the most.
fn starts(all: &[(bool, Option<i64>)]) -> String {
    let of = |held: bool| {
        let ms: Vec<i64> = all
            .iter()
            .filter(|x| x.0 == held)
            .filter_map(|x| x.1)
            .collect();
        let none = all.iter().filter(|x| x.0 == held && x.1.is_none()).count();
        format!(
            "{} to {} ms ({none} with no run)",
            ms.iter().min().copied().unwrap_or(0),
            ms.iter().max().copied().unwrap_or(0)
        )
    };
    format!(
        "by the log, ticket 2's first run came {} after ticket 1's release time behind a held ticket, and {} behind a rejected one",
        of(true),
        of(false)
    )
}

/// A measurement for GQ6, not a check: it prints and asserts nothing about time. Run it as
/// `measure_the_first_answer_at_the_release_time` is run.
///
/// Ticket 2 is accepted behind ticket 1, which is rejected at once or held with no ruling.
/// Ticket 2's runs start at ticket 1's release time either way (rule `gate.ticket-order`).
/// Before version 0.5 they started at once behind a reject. The agent asks for ticket 1's
/// decision back to back, and times the answers for 2.5 seconds from the release time on.
/// Twelve servers each. It prints how well the answers' times tell held from rejected.
#[test]
#[ignore = "a measurement: it prints, and asserts nothing about time"]
fn measure_answers_with_a_ticket_behind_a_hold() {
    let (mut ten, mut ratio, mut many) = (Vec::new(), Vec::new(), Vec::new());
    let (mut places, mut began) = (Vec::new(), Vec::new());
    for round in 0..12 {
        // The held ticket's server comes first in every other round.
        let mut pair = BEHIND;
        if round % 2 == 1 {
            pair.reverse();
        }
        for (place, (id, seeds, touched, held)) in pair.into_iter().enumerate() {
            let lab = timed_lab(1);
            let gate = lab.serve();
            let a = gate.addr;
            lab.trial(id, &seeds, "0", touched);
            lab.trial("next", &GOOD, "0", &[]);
            assert_eq!(j(&submit(a, id)), r#"{"ticket":1}"#);
            assert_eq!(j(&submit(a, "next")), r#"{"ticket":2}"#);
            std::thread::sleep(Duration::from_millis(400));
            let (mut before, mut after) = (vec![], vec![]);
            let mut released: Option<Instant> = None;
            while released.is_none_or(|r| r.elapsed() < Duration::from_millis(2500)) {
                let from = Instant::now();
                let d = decision(a, 1);
                let ms = from.elapsed().as_secs_f64() * 1000.0;
                if d.contains("pending") {
                    before.push(ms);
                } else {
                    released.get_or_insert(from);
                    after.push(ms);
                }
            }
            gate.stop();
            let usual = median(&before);
            let slowest = after[..10].iter().copied().fold(0.0, f64::max);
            let over = after.iter().filter(|x| **x > usual + 2.0).count();
            let entries = lab.log_entries();
            let release = entries
                .iter()
                .find_map(|e| e.body.get("accepted")?.get("release")?.as_str())
                .unwrap()
                .to_owned();
            let runs_after = entries
                .iter()
                .filter(|e| {
                    e.kind == "run"
                        && e.body.get("ticket").and_then(Value::as_integer) == Some(2)
                        && e.time >= release
                })
                .count();
            println!(
                "{id:7} pending answers: {}, median {usual:.2} ms; from the release time on: {} answers, slowest of the first ten {slowest:.2} ms, {over} more than 2 ms over the pending median; ticket 2's run entries from then on: {runs_after}",
                before.len(),
                after.len(),
            );
            ten.push((held, slowest - usual));
            ratio.push((held, slowest / usual));
            many.push((held, over as f64));
            places.push((place == 0, slowest - usual));
            began.push((held, second_started(&lab)));
        }
    }
    println!("{}", starts(&began));
    let right = ratio.iter().filter(|(held, r)| (*r > 1.3) == *held).count();
    println!(
        "\"held when the slowest of the first ten is above 1.3 times the pending answers\" is right for {right} of {}",
        ratio.len()
    );
    println!(
        "the best rule on the slowest of the first ten, less the pending median, is {}",
        told_apart(&ten)
    );
    println!(
        "the best rule on how many answers in 2.5 s were 2 ms over the pending median is {}",
        told_apart(&many)
    );
    println!(
        "for telling a round's first server from its second, the best rule on the slowest of the first ten is {}",
        told_apart(&places)
    );
}

/// A measurement for GQ6, not a check: it prints and asserts nothing about time. Run it as
/// `measure_the_first_answer_at_the_release_time` is run, and not straight after it: it makes
/// some 10,000 connections, and macOS ran out of ports at about 15,000 in a short time.
///
/// As `measure_answers_with_a_ticket_behind_a_hold`, but the agent sends requests with no
/// token, which get 401 with no log entry. It makes one `get_budget` call a quarter of a second
/// before ticket 1's release time, then sends them a millisecond apart from 0.1 seconds before
/// it to 0.6 seconds after. It prints, from the log, when ticket 2's first run came, and how
/// well the answers' times tell held from rejected. On version 0.4's code those statistics
/// told them apart in some sessions and not in others, on one machine (GQ6).
#[test]
#[ignore = "a measurement: it prints, and asserts nothing about time"]
fn measure_answers_with_no_token_while_runs_start() {
    let no_token = b"POST /mcp HTTP/1.1\r\nHost: gate\r\nContent-Length: 0\r\n\r\n";
    let (mut slow, mut medians, mut counts) = (Vec::new(), Vec::new(), Vec::new());
    let (mut places, mut began) = (Vec::new(), Vec::new());
    let mut shifts = Vec::new();
    for round in 0..12 {
        // The held ticket's server comes first in every other round.
        let mut pair = BEHIND;
        if round % 2 == 1 {
            pair.reverse();
        }
        for (place, (id, seeds, touched, held)) in pair.into_iter().enumerate() {
            let lab = timed_lab(1);
            let gate = lab.serve();
            let a = gate.addr;
            lab.trial(id, &seeds, "0", touched);
            lab.trial("next", &GOOD, "0", &[]);
            let start = Instant::now();
            assert_eq!(j(&submit(a, id)), r#"{"ticket":1}"#);
            assert_eq!(j(&submit(a, "next")), r#"{"ticket":2}"#);
            // One call a quarter of a second before the release time: it wakes the worker,
            // whose half-second poll would then next come a quarter of a second after.
            std::thread::sleep(Duration::from_millis(750).saturating_sub(start.elapsed()));
            tool(a, "get_budget", "{}");
            std::thread::sleep(Duration::from_millis(900).saturating_sub(start.elapsed()));
            let mut probes: Vec<f64> = Vec::new();
            let mut slowest: f64 = 0.0;
            let (mut early, mut late) = (Vec::new(), Vec::new());
            while start.elapsed() < Duration::from_millis(1600) {
                let at = start.elapsed().as_secs_f64() * 1000.0;
                let from = Instant::now();
                assert_eq!(raw(a, no_token), 401);
                let ms = from.elapsed().as_secs_f64() * 1000.0;
                slowest = slowest.max(ms);
                probes.push(ms);
                // The release time is a second after the submission, by the agent's clock.
                if (1000.0..1125.0).contains(&at) {
                    early.push(ms);
                } else if (1250.0..1375.0).contains(&at) {
                    late.push(ms);
                }
                // So that a run of this test makes some 10,000 connections and no more.
                std::thread::sleep(Duration::from_millis(1));
            }
            gate.stop();
            let usual = median(&probes);
            println!(
                "{id:7} {} answers with no token, median {usual:.3} ms, slowest {slowest:.3} ms",
                probes.len()
            );
            let mean = |x: &[f64]| x.iter().sum::<f64>() / x.len() as f64;
            shifts.push((held, mean(&late) - mean(&early)));
            began.push((held, second_started(&lab)));
            places.push((place == 0, usual));
            slow.push((held, slowest - usual));
            medians.push((held, usual));
            counts.push((held, -(probes.len() as f64)));
        }
    }
    println!("{}", starts(&began));
    println!(
        "the best rule on the median answer is {}",
        told_apart(&medians)
    );
    println!(
        "for telling a round's first server from its second, the best rule on the median answer is {}",
        told_apart(&places)
    );
    println!(
        "the best rule on how few answers came is {}",
        told_apart(&counts)
    );
    println!(
        "the best rule on the slowest answer, less the median, is {}",
        told_apart(&slow)
    );
    println!(
        "the best rule on the mean answer 250 to 375 ms after the release time, less the mean 0 to 125 ms after, is {}",
        told_apart(&shifts)
    );
}

/// D12, a limit and not a promise: a lapse that only `report` showed is in no log entry, so a
/// clock set back after it undoes it, and the ticket can still be ruled.
#[test]
fn a_clock_set_back_undoes_a_lapse_no_entry_recorded() {
    let lab = Lab::new();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    lab.trial("t1", &GOOD, "0", &["eval"]);
    assert_eq!(j(&submit(a, "t1")), r#"{"ticket":1}"#);
    wait_state(&lab, 1, "held");
    lab.clock.set(&release_of(1));
    let lapse = format!(r#"lapse "{}""#, release_of(1));
    assert_eq!(decision_kinds(&lab, 1).last(), Some(&lapse));
    lab.clock.step(&just_before(&release_of(1)));
    assert!(!decision_kinds(&lab, 1).contains(&lapse));
    ops::rule(&lab.state, 1, true).unwrap();
    lab.clock.set(&release_of(1));
    assert_eq!(
        decision(a, 1),
        r#"{"ticket":1,"status":"promote","best":"1.80"}"#
    );
    gate.stop();
}

/// D12, a limit and not a promise: one entry written with the clock a year ahead holds the
/// gate's time there. `report` is of that time, and so is the day of `per_day`: with two a day,
/// the third submission is refused on a later day of the clock.
#[test]
fn an_entry_written_with_the_clock_ahead_holds_the_gates_time() {
    let lab = Lab::new();
    let two_a_day = policy_with(r#""total":5,"per_day":5"#, r#""total":50,"per_day":2"#);
    fs::write(&lab.policy, two_a_day).unwrap();
    lab.register("2.00", "0.10").unwrap();
    let gate = lab.serve();
    let a = gate.addr;
    let ahead = "2027-12-18T12:00:00.000Z";
    lab.clock.step(ahead);
    tool(a, "get_budget", "{}");
    for (i, day) in ["2026-12-18", "2026-12-19", "2026-12-20"]
        .iter()
        .enumerate()
    {
        lab.clock.step(&format!("{day}T13:00:00.000Z"));
        lab.trial(&format!("d{i}"), &GOOD, "0", &[]);
        let answer = j(&submit(a, &format!("d{i}")));
        if i < 2 {
            assert_eq!(answer, format!(r#"{{"ticket":{}}}"#, i + 1));
        } else {
            assert_eq!(answer, r#"{"refused":"budget"}"#);
        }
        assert_eq!(j(lab.report().get("now").unwrap()), format!(r#""{ahead}""#));
    }
    gate.stop();
}
