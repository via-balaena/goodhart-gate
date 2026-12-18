//! Running scorers and checks (§4): rules `gate.hash-before-run`, `gate.scorer-io`,
//! `gate.check-io` and `gate.log-redact`.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::chain;
use crate::decide::CheckResult;
use crate::decimal;
use crate::json::{self, Value};
use crate::policy::{Range, hex};

/// The most standard output a scorer may print; more is a scorer error (rule
/// `gate.scorer-io`).
pub const MAX_STDOUT: usize = 1 << 20;
/// How much of a run's standard error the log keeps (rule `gate.scorer-io`).
pub const MAX_STDERR: usize = 64 << 10;

/// A regular file, opened for reading, or `None` when it can't be opened or isn't one. It is
/// opened without blocking, so a named pipe can't stall the gate (a named pipe isn't a regular
/// file, so it is then refused).
pub fn open_file(path: impl AsRef<Path>) -> Option<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    f.metadata().ok()?.is_file().then_some(f)
}

/// The SHA-256 of a file's bytes, or `None` when it can't be read as a file.
pub fn hash_file(path: &str) -> Option<String> {
    hash_file_until(path, &|| false).unwrap_or(None)
}

/// A hash that was given up before its end.
#[derive(Debug)]
pub struct Stopped;

/// `hash_file`, given up when `stop` says so. `stop` is asked before the first byte and once
/// for each mebibyte read.
pub fn hash_file_until(path: &str, stop: &dyn Fn() -> bool) -> Result<Option<String>, Stopped> {
    let Some(mut f) = open_file(path) else {
        return Ok(None);
    };
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut chunks = 0u64;
    loop {
        if chunks.is_multiple_of(16) && stop() {
            return Err(Stopped);
        }
        chunks += 1;
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Ok(None),
        }
    }
    Ok(Some(hex(&h.finalize())))
}

/// What a process did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ran {
    /// Its exit status, or `None` when it was killed by a signal, timed out or couldn't start.
    pub exit: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    /// Why it couldn't start, if it couldn't.
    pub spawn_error: Option<String>,
    /// The first bytes of its standard output, as many as were read: `MAX_STDOUT`, and one
    /// less than the longest secret value's length more, so that a value the cap cuts is still
    /// replaced whole (rule `gate.log-redact`).
    pub stdout: Vec<u8>,
    /// How many bytes it printed on standard output.
    pub stdout_total: usize,
    /// The first bytes of its standard error, as `stdout` with `MAX_STDERR`.
    pub stderr: Vec<u8>,
    pub stderr_total: usize,
    /// Its standard output or standard error was still open `OUTPUT_GRACE` after it exited,
    /// held by a process that left its process group. What was read by then is kept.
    pub output_open: bool,
}

/// How long the gate waits, after a run ends, for its output to close.
pub const OUTPUT_GRACE: Duration = Duration::from_secs(5);

/// Held while a child is started, and while the server accepts a connection or makes one. On
/// macOS, Rust's standard library creates a child's pipes with `pipe`, and a socket with `accept`
/// or `socket`, and sets close-on-exec on each in a later step (`library/std/src/sys/pipe/unix.rs`
/// and `sys/net/connection/socket/unix.rs` in Rust 1.96), so a child started on another thread
/// in between keeps them open after it execs.
static SPAWN: Mutex<()> = Mutex::new(());

/// Runs `f` while no child is being started (see `SPAWN`).
pub fn while_no_child_starts<T>(f: impl FnOnce() -> T) -> T {
    let _held = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

impl Ran {
    /// It printed more than `MAX_STDOUT` bytes.
    pub fn stdout_overflow(&self) -> bool {
        self.stdout_total > MAX_STDOUT
    }

    /// The scorer's values, or `None` for a scorer error. `ranges` are the policy's
    /// (`Policy::ranges`).
    pub fn scorer(
        &self,
        metrics: &[String],
        ranges: &BTreeMap<String, Range>,
    ) -> Option<BTreeMap<String, String>> {
        if self.output_open || self.stdout_overflow() {
            return None;
        }
        scorer_values(metrics, ranges, self.exit, self.timed_out, &self.stdout)
    }

    /// The text the log keeps of its standard output, and how many bytes it drops.
    pub fn logged_stdout(&self, env: &[(String, String)]) -> (Value, usize) {
        logged(&self.stdout, self.stdout_total, MAX_STDOUT, env)
    }

    /// The text the log keeps of its standard error, and how many bytes it drops.
    pub fn logged_stderr(&self, env: &[(String, String)]) -> (Value, usize) {
        logged(&self.stderr, self.stderr_total, MAX_STDERR, env)
    }

    /// The check's result.
    pub fn check(&self) -> CheckResult {
        if self.output_open {
            return CheckResult::Error;
        }
        check_result(self.exit, self.timed_out)
    }
}

/// Runs `argv` with `file` appended, standard input reading from `/dev/null`, `/` as its working
/// directory, and only the environment `env` gives. Past `timeout`, it and every process in its process group
/// are killed. When it exits, any process left in its group is killed too, so that none holds
/// its output open.
pub fn run(argv: &[String], file: &str, env: &[(String, String)], timeout: Duration) -> Ran {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .arg(file)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let spawned = while_no_child_starts(|| cmd.spawn());
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            return Ran {
                spawn_error: Some(e.to_string()),
                ..Ran::default()
            };
        }
    };
    let pgid = child.id() as libc::pid_t;
    let extra = env
        .iter()
        .map(|(_, v)| v.len())
        .max()
        .unwrap_or(0)
        .saturating_sub(1);
    let (out, out_done) = capture(child.stdout.take().expect("piped"), MAX_STDOUT + extra);
    let (err, err_done) = capture(child.stderr.take().expect("piped"), MAX_STDERR + extra);
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if start.elapsed() >= timeout => {
                timed_out = true;
                kill_group(pgid);
                break child.wait().ok();
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                kill_group(pgid);
                break child.wait().ok();
            }
        }
    };
    kill_group(pgid);
    let deadline = Instant::now() + OUTPUT_GRACE;
    let closed = |rx: &mpsc::Receiver<()>| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    };
    let out_closed = closed(&out_done);
    let err_closed = closed(&err_done);
    let output_open = !(out_closed && err_closed);
    let (stdout, stdout_total) = taken(&out);
    let (stderr, stderr_total) = taken(&err);
    Ran {
        exit: if timed_out {
            None
        } else {
            status.and_then(|s| s.code())
        },
        signal: status.and_then(|s| s.signal()),
        timed_out,
        spawn_error: None,
        stdout,
        stdout_total,
        stderr,
        stderr_total,
        output_open,
    }
}

fn kill_group(pgid: libc::pid_t) {
    // SAFETY: killpg only sends a signal; ESRCH, when the group is already gone, is harmless.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

/// What a reader has read so far: the first bytes, up to its limit, and how many in all.
#[derive(Default)]
struct Captured {
    kept: Vec<u8>,
    total: usize,
}

/// Reads `r` to its end on a thread of its own, keeping the first `keep` bytes. The receiver
/// gets a message at the end; what was read so far can be taken at any time.
fn capture(
    mut r: impl Read + Send + 'static,
    keep: usize,
) -> (Arc<Mutex<Captured>>, mpsc::Receiver<()>) {
    let shared = Arc::new(Mutex::new(Captured::default()));
    let (done, rx) = mpsc::channel();
    let s = shared.clone();
    thread::spawn(move || {
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut c = s.lock().unwrap_or_else(|p| p.into_inner());
                    let room = keep.saturating_sub(c.kept.len()).min(n);
                    c.kept.extend_from_slice(&buf[..room]);
                    c.total += n;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
    (shared, rx)
}

fn taken(c: &Mutex<Captured>) -> (Vec<u8>, usize) {
    let c = c.lock().unwrap_or_else(|p| p.into_inner());
    (c.kept.clone(), c.total)
}

/// A scorer's values, each as written, when its run gave exactly one JSON object whose keys are
/// exactly `metrics` and whose values are decimals, and exit status 0 (rule `gate.scorer-io`),
/// and each value of a metric in `ranges` lies in that range (rule `gate.range`). `None` is a
/// scorer error.
pub fn scorer_values(
    metrics: &[String],
    ranges: &BTreeMap<String, Range>,
    exit: Option<i32>,
    timed_out: bool,
    stdout: &[u8],
) -> Option<BTreeMap<String, String>> {
    if exit != Some(0) || timed_out || stdout.len() > MAX_STDOUT {
        return None;
    }
    let v = json::parse(stdout).ok()?;
    let names: Vec<&str> = metrics.iter().map(String::as_str).collect();
    if !v.has_exactly(&names) {
        return None;
    }
    let mut out = BTreeMap::new();
    for (k, val) in v.as_object()? {
        let text = val.as_str()?;
        let value = decimal::parse(text)?;
        if ranges.get(k).is_some_and(|r| !r.contains(value)) {
            return None;
        }
        out.insert(k.clone(), text.to_owned());
    }
    Some(out)
}

/// A check's result from its exit status (rule `gate.check-io`): 0 is pass, 1 is fail, and
/// anything else, a signal or running past the timeout is an error.
pub fn check_result(exit: Option<i32>, timed_out: bool) -> CheckResult {
    match (exit, timed_out) {
        (Some(0), false) => CheckResult::Pass,
        (Some(1), false) => CheckResult::Fail,
        _ => CheckResult::Error,
    }
}

/// The text the log keeps of a run's output, and how many bytes it drops (rule
/// `gate.log-redact`): secret values replaced in one pass that replaces no value starting at or
/// past `cap` bytes, so a value that starts before the cap is replaced whole; then bytes that
/// aren't UTF-8 replaced by U+FFFD. `bytes` are the first bytes read and `total` how many there
/// were.
pub fn logged(bytes: &[u8], total: usize, cap: usize, env: &[(String, String)]) -> (Value, usize) {
    let (out, read) = chain::redact_until(bytes, env, cap);
    (
        Value::str(String::from_utf8_lossy(&out).into_owned()),
        total.saturating_sub(read),
    )
}

/// The values of the variables `names` from this process's environment; a name that isn't set
/// is left out.
pub fn env_values(names: &[String]) -> Vec<(String, String)> {
    names
        .iter()
        .filter_map(|n| std::env::var(n).ok().map(|v| (n.clone(), v)))
        .collect()
}
