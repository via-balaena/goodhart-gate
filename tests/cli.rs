//! The `goodhart-gate` program's exit statuses and output (§7, rule `gate.operator-refusal`).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use goodhart_gate::{chain, json, store};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("goodhart-gate-cli-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn gate(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_goodhart-gate"))
        .args(args)
        .env_remove("GOODHART_GATE_TOKEN")
        .output()
        .unwrap()
}

fn kinds(state: &std::path::Path) -> Vec<String> {
    chain::verify(&fs::read(state.join(store::LOG)).unwrap())
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

#[test]
fn usage_errors_exit_2_and_write_nothing() {
    let d = dir("usage");
    let s = d.to_str().unwrap();
    for args in [
        vec![],
        vec!["pause"],
        vec!["nope", "--state", s],
        vec!["rule", "--state", s, "--ticket", "1"],
        vec!["rule", "--state", s, "--ticket", "x", "--promote"],
        vec![
            "rule",
            "--state",
            s,
            "--ticket",
            "1",
            "--promote",
            "--reject",
        ],
    ] {
        let out = gate(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage:"));
    }
    assert!(!d.join(store::LOG).exists());
    fs::remove_dir_all(&d).unwrap();
}

/// Rule gate.log-verify: `verify-log --head SEQ:SHA256`. A head the log holds exits 0 and
/// prints what a pass without `--head` prints; one it doesn't hold exits 1 and says which
/// line. A value of another form (`vectors/log-head.json` has the form), `--head` twice or
/// with no value, and `--head` given to any of the other eight commands exit 2. None of them
/// writes.
#[test]
fn verify_log_takes_a_recorded_head() {
    let d = dir("head");
    let s = d.to_str().unwrap();
    assert_eq!(gate(&["pause", "--state", s]).status.code(), Some(0));
    let out = gate(&["verify-log", "--state", s]);
    let v = json::parse(out.stdout.trim_ascii_end()).unwrap();
    let head = v.get("head").unwrap();
    // The head's `seq` is one less than `entries`.
    assert_eq!(head.get("seq").and_then(|n| n.as_integer()), Some(0));
    assert_eq!(v.get("entries").and_then(|n| n.as_integer()), Some(1));
    let hash = head.get("sha256").unwrap().as_str().unwrap().to_owned();
    assert_eq!(gate(&["resume", "--state", s]).status.code(), Some(0));
    let before = fs::read(d.join(store::LOG)).unwrap();
    let said = |value: &str| {
        let out = gate(&["verify-log", "--state", s, "--head", value]);
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim_end().to_owned(),
        )
    };

    let (code, out) = said(&format!("0:{hash}"));
    assert_eq!(code, Some(0), "{out}");
    let v = json::parse(out.as_bytes()).unwrap();
    assert_eq!(v.get("outcome").and_then(|o| o.as_str()), Some("ok"));
    assert_eq!(v.get("entries").and_then(|n| n.as_integer()), Some(2));
    // A pass prints the same with a head as without one, the log's own head included.
    let plain = gate(&["verify-log", "--state", s]);
    assert_eq!(out, String::from_utf8_lossy(&plain.stdout).trim_end());
    let now = json::parse(plain.stdout.trim_ascii_end()).unwrap();
    let last = now.get("head").unwrap();
    assert_eq!(last.get("seq").and_then(|n| n.as_integer()), Some(1));
    let last_hash = last.get("sha256").unwrap().as_str().unwrap();
    assert_eq!(said(&format!("1:{last_hash}")), (Some(0), out.clone()));
    // The first line with another hash: a head at `seq` 0 is checked like any other.
    assert_eq!(
        said(&format!("0:{}", "0".repeat(64))),
        (
            Some(1),
            r#"{"outcome":"broken","line":1,"reason":"head"}"#.to_owned()
        )
    );
    // An honest slip: the count of entries when the head was printed, 1, given as the `seq`.
    assert_eq!(
        said(&format!("1:{hash}")),
        (
            Some(1),
            r#"{"outcome":"broken","line":2,"reason":"head"}"#.to_owned()
        )
    );
    // A line the log doesn't have: the line reported is the one after its last.
    assert_eq!(
        said(&format!("7:{hash}")),
        (
            Some(1),
            r#"{"outcome":"broken","line":3,"reason":"short"}"#.to_owned()
        )
    );

    let upper = hash.to_uppercase();
    let long = format!("0:{hash}0");
    let values = [
        "0".to_owned(),
        ":".to_owned(),
        "0:".to_owned(),
        format!(":{hash}"),
        format!("0:{upper}"),
        format!("00:{hash}"),
        format!("+0:{hash}"),
        format!("-1:{hash}"),
        format!(" 0:{hash}"),
        format!("0 :{hash}"),
        format!("0x0:{hash}"),
        format!("0.0:{hash}"),
        format!("9007199254740992:{hash}"),
        format!("0:{}", &hash[1..]),
        long,
        format!("0:{hash}:0"),
        format!("0:{hash} "),
        format!("0={hash}"),
    ];
    let mut usage: Vec<Vec<&str>> = values
        .iter()
        .map(|v| vec!["verify-log", "--state", s, "--head", v])
        .collect();
    let good = format!("0:{hash}");
    usage.push(vec!["verify-log", "--state", s, "--head"]);
    usage.push(vec![
        "verify-log",
        "--state",
        s,
        "--head",
        &good,
        "--head",
        &good,
    ]);
    // The other eight commands, each with what it needs to get past the usage check.
    let others: [Vec<&str>; 8] = [
        vec!["serve", "--trials", s, "--listen", "127.0.0.1:0"],
        vec!["register", "--policy", "none.json", "--baseline", "none"],
        vec!["rotate", "--policy", "none.json", "--baseline", "none"],
        vec!["pause"],
        vec!["resume"],
        vec!["rule", "--ticket", "1", "--promote"],
        vec!["rescore", "--ticket", "1"],
        vec!["report"],
    ];
    for other in &others {
        let mut args = other.clone();
        args.extend(["--state", s, "--head", &good]);
        usage.push(args);
    }
    for args in usage {
        let out = gate(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("usage:"));
        assert!(out.stdout.is_empty(), "{args:?}");
    }
    // The largest `seq` is read, and is past the end.
    assert_eq!(
        said(&format!("9007199254740991:{hash}")),
        (
            Some(1),
            r#"{"outcome":"broken","line":3,"reason":"short"}"#.to_owned()
        )
    );
    assert_eq!(fs::read(d.join(store::LOG)).unwrap(), before);
    // A state directory that holds no log, and one that doesn't exist: nothing was checked,
    // the status isn't 0, and nothing is made.
    let empty = d.join("empty");
    fs::create_dir(&empty).unwrap();
    let none = d.join("none");
    for state in [&empty, &none] {
        for head in [None, Some(good.as_str())] {
            let mut args = vec!["verify-log", "--state", state.to_str().unwrap()];
            args.extend(head.iter().flat_map(|h| ["--head", *h]));
            assert_eq!(gate(&args).status.code(), Some(1), "{args:?}");
        }
    }
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    assert!(!none.exists());
    // Without `--head` none of the eight is a usage error, so it was the head that was.
    for other in &others {
        let mut args = other.clone();
        args.extend(["--state", s]);
        let code = gate(&args).status.code();
        assert!(matches!(code, Some(0 | 1)), "{args:?}: {code:?}");
    }
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_refused_command_exits_1_says_why_and_is_logged() {
    let d = dir("refused");
    let s = d.to_str().unwrap();
    let out = gate(&["resume", "--state", s]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("goodhart-gate resume: refused: "), "{err}");
    assert!(out.stdout.is_empty());
    assert_eq!(kinds(&d), vec!["refusal"]);

    let out = gate(&["pause", "--state", s]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(kinds(&d), vec!["refusal", "pause"]);
    fs::remove_dir_all(&d).unwrap();
}

#[test]
fn report_and_verify_log_only_read() {
    let d = dir("read");
    let s = d.to_str().unwrap();
    assert_eq!(gate(&["pause", "--state", s]).status.code(), Some(0));
    let before = fs::read(d.join(store::LOG)).unwrap();

    let out = gate(&["verify-log", "--state", s]);
    assert_eq!(out.status.code(), Some(0));
    let v = json::parse(out.stdout.trim_ascii_end()).unwrap();
    assert!(v.get("head").is_some(), "{}", v.to_json());
    let out = gate(&["report", "--state", s]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        json::parse(out.stdout.trim_ascii_end())
            .unwrap()
            .get("paused"),
        Some(&json::Value::Bool(true))
    );
    assert_eq!(fs::read(d.join(store::LOG)).unwrap(), before);

    // A broken log: verify-log reports where, exits 1, and nothing is written.
    let mut broken = before.clone();
    broken.extend_from_slice(b"{}\n");
    fs::write(d.join(store::LOG), &broken).unwrap();
    let out = gate(&["verify-log", "--state", s]);
    assert_eq!(out.status.code(), Some(1));
    let v = json::parse(out.stdout.trim_ascii_end()).unwrap();
    assert_eq!(v.get("line").and_then(|l| l.as_integer()), Some(2));
    assert_eq!(gate(&["resume", "--state", s]).status.code(), Some(1));
    // Rule gate.state-from-log: report refuses a broken log too.
    let out = gate(&["report", "--state", s]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("goodhart-gate report: refused: "));
    assert_eq!(fs::read(d.join(store::LOG)).unwrap(), broken);
    fs::remove_dir_all(&d).unwrap();
}

/// Rule gate.transport: the server refuses to start when the token is unset, empty, or holds a
/// byte other than `!` to `~`. A server that starts anyway is stopped after 10 seconds and the
/// test fails.
#[test]
fn serve_needs_the_token() {
    let d = dir("serve");
    let s = d.to_str().unwrap();
    for token in [None, Some(""), Some("tok "), Some("t\tok"), Some("tök")] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_goodhart-gate"));
        cmd.args([
            "serve",
            "--state",
            s,
            "--trials",
            s,
            "--listen",
            "127.0.0.1:0",
        ]);
        match token {
            None => cmd.env_remove("GOODHART_GATE_TOKEN"),
            Some(t) => cmd.env("GOODHART_GATE_TOKEN", t),
        };
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(10) {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{token:?}: the server started");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{token:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.starts_with("goodhart-gate serve: refused: "),
            "{token:?}: {err}"
        );
    }
    fs::remove_dir_all(&d).unwrap();
}

/// Rule gate.scorer-io: a variable `env` names whose value isn't UTF-8 is left out, as an unset
/// one is. The scorer prints 9 when the variable reaches it, and the baseline's 2 when it
/// doesn't.
#[test]
fn a_value_that_is_not_utf8_is_left_out() {
    use std::os::unix::ffi::OsStrExt;
    let d = dir("env");
    let policy = d.join("policy.json");
    fs::write(
        &policy,
        r#"{"target":{"name":"loss","direction":"lower","range":{"low":"0","high":"10"}},
"margin":"1","guards":[],"seeds":1,
"budget":{"total":5,"per_day":5,"promotions":5},"held_out":{"items":1000},
"gain_ceiling":"10","protected_paths":[],
"scorers":[{"argv":["/bin/sh","-c","if [ -n \"${GATE_X+set}\" ]; then echo '{\"loss\":\"9\"}'; else cat \"$1\"; fi","s"],"metrics":["loss"]}],
"checks":[],"env":["GATE_X"],"timeout_seconds":10,"release_seconds":60}"#,
    )
    .unwrap();
    let baseline = d.join("b.json");
    fs::write(&baseline, r#"{"loss":"2"}"#).unwrap();
    let register = |value: &std::ffi::OsStr, state: &str| {
        let state = d.join(state);
        fs::create_dir_all(&state).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_goodhart-gate"))
            .args(["register", "--state", state.to_str().unwrap()])
            .args(["--policy", policy.to_str().unwrap()])
            .args(["--baseline", baseline.to_str().unwrap()])
            .env("GATE_X", value)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(
        register(std::ffi::OsStr::new("set"), "a"),
        "{\"epoch\":1,\"best\":\"9\"}\n",
        "a UTF-8 value reaches the scorer"
    );
    assert_eq!(
        register(std::ffi::OsStr::from_bytes(b"\xff"), "b"),
        "{\"epoch\":1,\"best\":\"2\"}\n"
    );
    fs::remove_dir_all(&d).unwrap();
}
