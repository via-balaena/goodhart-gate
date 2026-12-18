//! Running scorers and checks (rules `gate.scorer-io`, `gate.check-io`, `gate.log-redact`,
//! `gate.hash-before-run`), with /bin/sh and standard Unix tools.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use goodhart_gate::decide::CheckResult;
use goodhart_gate::runner;

/// These runs have no policy, so no metric has a range (rule `gate.range`).
const NO_RANGES: BTreeMap<String, goodhart_gate::policy::Range> = BTreeMap::new();

/// The caps `gate.scorer-io` gives, written here rather than read from the crate, so that a
/// change to the crate's constants fails these tests.
const STDOUT_CAP: usize = 1 << 20;
const STDERR_CAP: usize = 64 << 10;

fn sh(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-c".into(), script.into(), "sh".into()]
}

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn only_the_named_variables_reach_the_process() {
    assert!(
        std::env::var_os("HOME").is_some(),
        "this test needs HOME set"
    );
    let ran = runner::run(
        &sh("/usr/bin/env >&2; echo '{}'"),
        "/dev/null",
        &env(&[("GATE_NAMED", "1")]),
        Duration::from_secs(10),
    );
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert!(stderr.lines().any(|l| l == "GATE_NAMED=1"), "{stderr}");
    assert!(!stderr.lines().any(|l| l.starts_with("HOME=")), "{stderr}");
}

#[test]
fn the_file_is_the_last_argument_and_the_directory_is_root() {
    let ran = runner::run(
        &sh(r#"printf '%s|%s' "$1" "$(pwd)""#),
        "/tmp/ckpt.bin",
        &[],
        Duration::from_secs(10),
    );
    assert_eq!(ran.stdout, b"/tmp/ckpt.bin|/");
}

/// Standard input reads from /dev/null: open and at its end. With it closed, `cat` exits 1.
#[test]
fn standard_input_is_dev_null() {
    let start = Instant::now();
    let ran = runner::run(
        &sh("[ /dev/fd/0 -ef /dev/null ] && cat && echo done"),
        "x",
        &[],
        Duration::from_secs(10),
    );
    assert_eq!(ran.stdout, b"done\n");
    assert!(start.elapsed() < Duration::from_secs(5));
}

/// A script that starts a process which leaves the scorer's process group, keeps `fds` open
/// for `secs` seconds, then exits; the script waits until it has left, prints `out` and exits.
fn leaves_the_group(fds: &str, secs: u32, out: &str) -> Vec<String> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let marker = std::env::temp_dir().join(format!(
        "gate-left-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let m = marker.to_str().unwrap();
    let redirect = match fds {
        "stdout" => "2>/dev/null",
        "stderr" => ">/dev/null",
        other => panic!("{other}"),
    };
    sh(&format!(
        r#"perl -e 'setpgrp(0,0); open(M,">","{m}"); close(M); sleep {secs}' {redirect} &
while [ ! -e {m} ]; do sleep 0.05; done; rm -f {m}; printf '%s' '{out}'"#
    ))
}

/// Rule gate.scorer-io: standard error still open past the grace is a scorer error, as standard
/// output is.
#[test]
fn standard_error_held_open_is_a_scorer_error() {
    let ran = runner::run(
        &leaves_the_group("stderr", 8, r#"{"loss":"1"}"#),
        "x",
        &[],
        Duration::from_secs(30),
    );
    assert!(ran.output_open);
    assert_eq!(ran.exit, Some(0));
    assert_eq!(ran.scorer(&["loss".into()], &NO_RANGES), None);
    assert_eq!(
        ran.check(),
        CheckResult::Error,
        "and for a check, a check error"
    );
}

/// Standard output held open: a scorer error, and what was printed before is kept for the log.
/// The run ends 5 seconds after the scorer exits (`gate.scorer-io`'s grace).
#[test]
fn output_held_open_keeps_what_was_read() {
    let start = Instant::now();
    let ran = runner::run(
        &leaves_the_group("stdout", 8, r#"{"loss":"1.50"}"#),
        "x",
        &[],
        Duration::from_secs(30),
    );
    assert!(ran.output_open);
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(4500) && waited < Duration::from_millis(6500),
        "{waited:?}"
    );
    assert_eq!(ran.stdout, br#"{"loss":"1.50"}"#);
    assert_eq!(
        ran.logged_stdout(&[]).0.as_str(),
        Some(r#"{"loss":"1.50"}"#)
    );
    assert_eq!(ran.scorer(&["loss".into()], &NO_RANGES), None);
}

/// Output that closes 4 seconds after the scorer exits, within the 5-second grace, isn't held
/// open.
#[test]
fn output_closed_within_the_grace_is_not_open() {
    let start = Instant::now();
    let ran = runner::run(
        &leaves_the_group("stdout", 4, r#"{"loss":"1"}"#),
        "x",
        &[],
        Duration::from_secs(30),
    );
    assert!(!ran.output_open, "{:?}", start.elapsed());
    assert!(ran.scorer(&["loss".into()], &NO_RANGES).is_some());
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_timeout_kills_the_process_and_everything_it_started() {
    let start = Instant::now();
    let ran = runner::run(
        &sh("sleep 30 & sleep 30; echo late"),
        "x",
        &[],
        Duration::from_secs(1),
    );
    assert!(ran.timed_out);
    assert_eq!(ran.exit, None);
    assert!(
        !ran.output_open,
        "the backgrounded sleep was killed with its group"
    );
    // Stopped at the 1-second timeout, and its output closed with its group.
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_secs(1) && waited < Duration::from_millis(1900),
        "{waited:?}"
    );
    assert_eq!(ran.check(), CheckResult::Error);
    assert_eq!(ran.scorer(&["loss".into()], &NO_RANGES), None);
}

#[test]
fn a_process_left_running_after_the_scorer_exits_is_killed() {
    let start = Instant::now();
    let ran = runner::run(
        &sh(r#"sleep 30 & echo '{"loss":"1"}'"#),
        "x",
        &[],
        Duration::from_secs(20),
    );
    assert!(!ran.timed_out);
    assert!(!ran.output_open);
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    assert!(ran.scorer(&["loss".into()], &NO_RANGES).is_some());
}

#[test]
fn exit_statuses_of_checks() {
    let status = |code: &str| {
        runner::run(
            &sh(&format!("exit {code}")),
            "x",
            &[],
            Duration::from_secs(10),
        )
        .check()
    };
    assert_eq!(status("0"), CheckResult::Pass);
    assert_eq!(status("1"), CheckResult::Fail);
    assert_eq!(status("2"), CheckResult::Error);
    let killed = runner::run(&sh("kill -9 $$"), "x", &[], Duration::from_secs(10));
    assert_eq!(killed.exit, None);
    assert_eq!(killed.signal, Some(9));
    assert_eq!(killed.check(), CheckResult::Error);
}

#[test]
fn a_program_that_does_not_exist_is_an_error() {
    let ran = runner::run(
        &["/nonexistent/scorer".into()],
        "x",
        &[],
        Duration::from_secs(10),
    );
    assert!(ran.spawn_error.is_some());
    assert_eq!(ran.check(), CheckResult::Error);
    assert_eq!(ran.scorer(&["loss".into()], &NO_RANGES), None);
}

#[test]
fn standard_output_past_the_cap_is_a_scorer_error() {
    let n = STDOUT_CAP + 1;
    let ran = runner::run(
        &sh(&format!("head -c {n} /dev/zero")),
        "x",
        &[],
        Duration::from_secs(20),
    );
    assert!(ran.stdout_overflow());
    assert_eq!(ran.stdout.len(), STDOUT_CAP);
    assert_eq!(ran.stdout_total, n);
    assert_eq!(ran.scorer(&["loss".into()], &NO_RANGES), None);
}

#[test]
fn standard_output_of_exactly_the_cap_is_read() {
    let n = STDOUT_CAP;
    let ran = runner::run(
        &sh(&format!("head -c {n} /dev/zero")),
        "x",
        &[],
        Duration::from_secs(20),
    );
    assert!(!ran.stdout_overflow());
    assert_eq!(ran.stdout.len(), n);
}

/// A name `env` lists that isn't set where the gate runs is left out, not passed empty.
#[test]
fn unset_names_are_left_out() {
    let name = "GOODHART_GATE_TEST_SURELY_UNSET";
    assert!(std::env::var_os(name).is_none());
    assert_eq!(runner::env_values(&[name.to_owned()]), vec![]);
    let ran = runner::run(
        &sh(&format!("[ -z \"${{{name}+set}}\" ] && echo unset")),
        "x",
        &runner::env_values(&[name.to_owned()]),
        Duration::from_secs(10),
    );
    assert_eq!(ran.stdout, b"unset\n");
}

#[test]
fn standard_error_past_its_cap_is_dropped_and_counted() {
    let n = STDERR_CAP + 10;
    let ran = runner::run(
        &sh(&format!(
            "head -c {n} /dev/zero >&2; echo '{{\"loss\":\"1\"}}'"
        )),
        "x",
        &[],
        Duration::from_secs(20),
    );
    assert_eq!(ran.stderr.len(), STDERR_CAP);
    assert_eq!(ran.logged_stderr(&[]).1, 10);
    assert!(
        ran.scorer(&["loss".into()], &NO_RANGES).is_some(),
        "standard error doesn't matter"
    );
}

#[test]
fn logged_output_has_secret_values_replaced() {
    let e = env(&[("GATE_SECRET", "hunter2")]);
    let ran = runner::run(
        &sh(r#"echo "token $GATE_SECRET" >&2"#),
        "x",
        &e,
        Duration::from_secs(10),
    );
    assert_eq!(
        ran.logged_stderr(&e).0.as_str(),
        Some("token <env:GATE_SECRET>\n")
    );
}

/// Rule gate.log-redact: output is redacted before it is cut. A value that starts before the cap
/// is replaced whole; one that starts at the cap is dropped with the rest.
#[test]
fn a_secret_value_across_the_cap_is_replaced_whole() {
    let secret = "s3cr3t-value-XYZ";
    let e = env(&[("GATE_SECRET", secret)]);
    for (before, ends, dropped) in [
        (STDERR_CAP - 6, "a<env:GATE_SECRET>", 0),
        (STDERR_CAP, "aaa", secret.len()),
    ] {
        let ran = runner::run(
            &sh(&format!(
                r#"head -c {before} /dev/zero | tr '\0' a >&2; printf '%s' "$GATE_SECRET" >&2"#
            )),
            "x",
            &e,
            Duration::from_secs(20),
        );
        let (text, n) = ran.logged_stderr(&e);
        let text = text.as_str().unwrap().to_owned();
        assert!(
            text.ends_with(ends),
            "{before}: …{}",
            &text[text.len() - 20..]
        );
        assert!(!text.contains("s3cr3t"), "{before}");
        assert_eq!(n, dropped, "{before}");
    }
}

#[test]
fn hashes_are_of_files_only() {
    let dir = std::env::temp_dir().join(format!("gate-hash-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("x");
    std::fs::write(&f, b"abc").unwrap();
    assert_eq!(
        runner::hash_file(f.to_str().unwrap()).as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert_eq!(
        runner::hash_file(dir.to_str().unwrap()),
        None,
        "a directory"
    );
    assert_eq!(runner::hash_file("/nonexistent/x"), None);
    // A named pipe with no writer: refused at once, not waited on.
    let fifo = dir.join("fifo");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    // After 5 seconds, open the pipe for writing and close it: a hash blocked opening it for
    // reading then reads nothing, so this test fails on the time rather than hanging. With no
    // reader, the open fails at once.
    let writer = fifo.clone();
    std::thread::spawn(move || {
        use std::os::unix::fs::OpenOptionsExt;
        std::thread::sleep(Duration::from_secs(5));
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(writer);
    });
    let start = Instant::now();
    assert_eq!(
        runner::hash_file(fifo.to_str().unwrap()),
        None,
        "a named pipe"
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn no_byte_of_an_overlapping_value_is_logged() {
    let e = env(&[("A_SECRET", "s3cr3t-value"), ("B", "xs")]);
    // B starts first; A starts inside it, so the replaced bytes run on to A's end.
    let out = b"token=xs3cr3t-value\n";
    let (text, dropped) = runner::logged(out, out.len(), STDOUT_CAP, &e);
    assert_eq!(text.as_str(), Some("token=<env:B>\n"));
    assert_eq!(dropped, 0);
    // With a cap of 4 bytes, B starts before the cap and A at it, so A doesn't extend B's
    // replacement: the pass stops where B ends, and the 11 bytes after it are dropped.
    let out = b"aaaxs3cr3t-value";
    let (text, dropped) = runner::logged(out, out.len(), 4, &e);
    assert_eq!(text.as_str(), Some("aaa<env:B>"));
    assert_eq!(dropped, 11);
}

#[test]
fn the_count_of_u_fffd_for_bytes_that_are_not_utf8() {
    // One U+FFFD for each longest run of bytes that starts a character's UTF-8 encoding but
    // isn't all of it, and one for each other byte that isn't part of a character.
    for (bytes, n) in [
        (&b"a\xe2\x82b"[..], 1),
        (b"a\xff\xfeb", 2),
        (b"a\xf0\x9f\x98b", 1),
        (b"\xed\xa0\x80", 3),
        (b"\xe0\x80", 2),
        (b"\xc0\x80", 2),
        (b"\xf4\x90\x80\x80", 4),
    ] {
        let (text, _) = runner::logged(bytes, bytes.len(), STDOUT_CAP, &[]);
        let text = text.as_str().unwrap().to_owned();
        assert_eq!(text.matches('\u{FFFD}').count(), n, "{bytes:x?}");
    }
}
