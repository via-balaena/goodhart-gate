//! The server the agent calls (§6) and the worker that decides tickets in order (§5).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::chain;
use crate::clock::{self, Clock};
use crate::decide::{self, CheckResult, Results, ScorerResult};
use crate::decimal;
use crate::http::{self, Body, Request, Response};
use crate::json::Value;
use crate::mcp::{self, Tools};
use crate::policy;
use crate::record::FileRef;
use crate::release;
use crate::runner;
use crate::store::{self, Epoch, Status, Store, Txn};
use crate::tally;
use crate::tools::{self, Submit, SubmitContext};

/// The environment variable that holds the bearer token the agent's client sends.
pub const TOKEN_VAR: &str = "GOODHART_GATE_TOKEN";
/// The most connections served at once; more are answered 503.
pub const MAX_CONNECTIONS: usize = 32;
pub use crate::tools::MAX_RECORD;
/// How long a connection may take to send its request, how long the answer may take to write,
/// and how long the server then reads what the client still sends (rule `gate.transport`).
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// The most the server reads from a connection after its answer.
const MAX_DRAIN: u64 = 1 << 20;
const POLL: Duration = Duration::from_millis(500);
/// The least the worker waits, in milliseconds, before it asks again whether a release time
/// has come: the gate's time can stand still just short of one (D12).
const SOONEST: i64 = 10;

pub struct Gate {
    store: Mutex<Store>,
    /// The store's clock, for the worker (rule `gate.lapse`).
    clock: Clock,
    trials: PathBuf,
    token: String,
    wake: Condvar,
    stop: AtomicBool,
    _server_lock: File,
}

/// The connections being answered, each by its number with a handle to close it by, so that
/// `stop` can close them and wait until their threads no longer hold the gate.
#[derive(Default)]
struct Open {
    streams: Mutex<BTreeMap<u64, Option<TcpStream>>>,
    closed: Condvar,
}

/// A running server.
pub struct Running {
    pub addr: SocketAddr,
    gate: Arc<Gate>,
    open: Arc<Open>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Running {
    /// Stops accepting calls, stops the worker after its current run, and closes the connections
    /// still open. When it returns, the state directory is free for another server.
    pub fn stop(mut self) {
        self.gate.stop.store(true, Ordering::SeqCst);
        self.gate.wake.notify_all();
        let _ = runner::while_no_child_starts(|| TcpStream::connect(self.addr));
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        let mut streams = self.open.streams.lock().unwrap_or_else(|e| e.into_inner());
        for s in streams.values().flatten() {
            let _ = s.shutdown(Shutdown::Both);
        }
        while !streams.is_empty() {
            streams = self
                .open
                .closed
                .wait(streams)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Blocks until the server stops.
    pub fn wait(mut self) {
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Starts the server on `listen`, with the state in `state` and trial records in `trials`.
/// Refused when another server holds the state directory, when the log is broken, or when the
/// token is empty or holds a byte other than `!` to `~` (rule `gate.transport`).
pub fn start(state: &Path, trials: &Path, listen: &str, token: String) -> Result<Running, String> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{TOKEN_VAR} is not set, is empty, or holds a byte other than ! to ~"
        ));
    }
    let lock_path = state.join("server.lock");
    let server_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("opening {}: {e}", lock_path.display()))?;
    // Asked for while no child is being started: a child holds a copy of a stopped server's
    // lock from when it is made until it runs its program.
    runner::while_no_child_starts(|| server_lock.try_lock())
        .map_err(|_| "another server is running on this state directory".to_owned())?;
    let mut store = Store::open(state)?;
    let listener = TcpListener::bind(listen).map_err(|e| format!("listening on {listen}: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let trials = fs::canonicalize(trials).map_err(|e| format!("{}: {e}", trials.display()))?;
    store.transact(|t| {
        t.append(
            "restart",
            Value::obj([
                ("version", Value::str(env!("CARGO_PKG_VERSION"))),
                ("listen", Value::str(addr.to_string())),
                ("trials", Value::str(trials.display().to_string())),
            ]),
        )
    })??;
    let clock = store.clock();
    let gate = Arc::new(Gate {
        store: Mutex::new(store),
        clock,
        trials,
        token,
        wake: Condvar::new(),
        stop: AtomicBool::new(false),
        _server_lock: server_lock,
    });
    let worker = {
        let gate = gate.clone();
        thread::spawn(move || worker(&gate))
    };
    let open = Arc::new(Open::default());
    let acceptor = {
        let (gate, open) = (gate.clone(), open.clone());
        thread::spawn(move || accept(gate, &open, listener))
    };
    Ok(Running {
        addr,
        gate,
        open,
        threads: vec![acceptor, worker],
    })
}

fn accept(gate: Arc<Gate>, open: &Arc<Open>, listener: TcpListener) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut number = 0u64;
    // The listener waits in `poll` and accepts without blocking, so that a connection is accepted
    // only while no child is being started (`runner::while_no_child_starts`).
    let _ = listener.set_nonblocking(true);
    let mut ready = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `ready` is one valid pollfd, and the listener outlives the call.
        unsafe { libc::poll(&mut ready, 1, POLL.as_millis() as libc::c_int) };
        if gate.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok((mut stream, _)) = runner::while_no_child_starts(|| listener.accept()) else {
            continue;
        };
        // An accepted socket keeps the listener's non-blocking mode on macOS.
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            let _ = Response::empty(503).write_to(&mut stream);
            continue;
        }
        number += 1;
        let n = number;
        open.streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(n, stream.try_clone().ok());
        let gate = gate.clone();
        let (active, open) = (active.clone(), open.clone());
        thread::spawn(move || {
            let mut request = Within::new(&stream);
            let response = match http::read_request(&mut request) {
                Ok(req) => gate.handle(&req),
                Err(http::BadRequest) => Response::empty(400),
            };
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            let _ = response.write_to(&mut stream);
            // Read what the client still sends, up to 1 MiB and for at most IO_TIMEOUT, before
            // closing. Measured: without this, a client that sent a head over 16 KiB got a
            // connection reset instead of the 400 (test `requests_the_server_cannot_read`).
            let _ = stream.shutdown(Shutdown::Write);
            let _ = io::copy(&mut Within::new(&stream).take(MAX_DRAIN), &mut io::sink());
            active.fetch_sub(1, Ordering::SeqCst);
            // The gate is let go before `stop` can see this connection closed.
            drop(gate);
            let mut streams = open.streams.lock().unwrap_or_else(|e| e.into_inner());
            streams.remove(&n);
            open.closed.notify_all();
        });
    }
}

/// A connection read until a deadline `IO_TIMEOUT` from its making, however the bytes trickle
/// in.
struct Within<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl<'a> Within<'a> {
    fn new(stream: &'a TcpStream) -> Self {
        Within {
            stream,
            until: Instant::now() + IO_TIMEOUT,
        }
    }
}

impl Read for Within<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        let mut s = self.stream;
        s.read(buf)
    }
}

/// Bytes equal, in time that doesn't depend on where they first differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Gate {
    /// Answers one request (rule `gate.transport`) and logs it with its answer, redacted (rule
    /// `gate.log-everything`). A request with an `Origin` header, or without the bearer
    /// token, is answered and not logged: it isn't a call from the agent's client.
    fn handle(&self, req: &Request) -> Response {
        if !matches!(req.header("origin"), Ok(None)) {
            return Response::empty(403);
        }
        let expected = format!("Bearer {}", self.token);
        let authorized =
            matches!(req.header("authorization"), Ok(Some(v)) if same(v, expected.as_bytes()));
        if !authorized {
            return Response::empty(401).with_header("WWW-Authenticate", "Bearer");
        }
        let mut store = self.store.lock().unwrap_or_else(|p| p.into_inner());
        let result = store.transact(|t| {
            let now = t.now().to_owned();
            let mut host = Host {
                txn: t,
                trials: &self.trials,
                now: &now,
                token: &self.token,
                accepted: None,
            };
            let response = mcp::respond(req, &mut host);
            let accepted = host.accepted.take();
            let secret = [(TOKEN_VAR.to_owned(), self.token.clone())];
            // Rule gate.log-redact: the token replaced, then bytes that aren't UTF-8 replaced
            // by U+FFFD.
            let redacted =
                |b: &[u8]| Value::str(String::from_utf8_lossy(&chain::redact(b, &secret)));
            let mut body = vec![
                ("method".to_owned(), redacted(req.method.as_bytes())),
                ("path".to_owned(), redacted(req.path.as_bytes())),
            ];
            match &req.body {
                Body::Bytes(b) => body.push(("request".to_owned(), redacted(b))),
                Body::NoLength | Body::TooLarge => {}
            }
            body.push(("status".to_owned(), Value::int(response.status as u64)));
            let answer = response
                .body
                .as_ref()
                .map(|b| redacted(b))
                .unwrap_or(Value::Null);
            body.push(("answer".to_owned(), answer));
            if let Some(a) = accepted {
                body.push(("accepted".to_owned(), a));
            }
            host.txn.append("call", Value::Object(body))?;
            Ok::<_, String>(response)
        });
        drop(store);
        match result {
            Ok(Ok(response)) => {
                self.wake.notify_all();
                response
            }
            _ => Response::empty(503),
        }
    }
}

/// The tools, answered from the state as it stands inside one transaction.
struct Host<'a, 'b> {
    txn: &'a mut Txn<'b>,
    trials: &'a Path,
    now: &'a str,
    /// A trial record that holds it is refused (rule `gate.refusals`).
    token: &'a str,
    /// Set when `submit_trial` accepts: the `accepted` member of the call's log entry.
    accepted: Option<Value>,
}

/// Whether the policy file still has its registered hash (rule `gate.policy-unchanged`).
fn policy_unchanged(e: &Epoch) -> bool {
    let mut bytes = Vec::new();
    runner::open_file(&e.policy_path).is_some_and(|mut f| f.read_to_end(&mut bytes).is_ok())
        && policy::hash(&bytes) == e.policy_sha256
}

/// The first `cap` bytes of a regular file, and one more if it has them.
fn read_capped(path: &Path, cap: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    runner::open_file(path)?
        .take(cap as u64 + 1)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

impl Tools for Host<'_, '_> {
    fn call(&mut self, name: &str, arguments: &Value) -> Value {
        let state = self.txn.state();
        let epoch = state.epoch();
        let unchanged = epoch.is_some_and(policy_unchanged);
        if name != "submit_trial" && !unchanged {
            return tools::refused("unavailable");
        }
        match name {
            "submit_trial" => {
                let Some(e) = epoch else {
                    return tools::refused("unavailable");
                };
                let today = state
                    .per_day
                    .get(tally::utc_day(self.now))
                    .copied()
                    .unwrap_or(0);
                let ctx = SubmitContext {
                    available: unchanged && !state.paused,
                    accepted: &e.accepted_ids,
                    seeds: e.policy.seeds,
                    budget: budget(state, e, today, self.now),
                    token: self.token,
                };
                let trials = self.trials;
                match tools::submit(&ctx, arguments, |id| {
                    read_capped(&trials.join(format!("{id}.json")), MAX_RECORD)
                }) {
                    Submit::Refused(r) => tools::refused(r),
                    Submit::Accepted {
                        record,
                        record_bytes,
                    } => {
                        let ticket = state.tickets.len() as u64 + 1;
                        // Rule gate.release. A time past the year 9999 has no log form.
                        let previous = state.tickets.last().map(|t| t.release.as_str());
                        let Some(release) =
                            release::time(self.now, previous, e.policy.release_seconds)
                        else {
                            return tools::refused("unavailable");
                        };
                        self.accepted = Some(Value::obj([
                            ("ticket", Value::int(ticket)),
                            ("epoch", Value::int(e.number)),
                            ("trial_id", Value::str(&record.trial_id)),
                            ("release", Value::str(release)),
                            (
                                "record",
                                Value::str(String::from_utf8(record_bytes).expect("gate.json")),
                            ),
                        ]));
                        Value::obj([("ticket", Value::int(ticket))])
                    }
                }
            }
            "get_decision" => {
                let Some(n) = tools::ticket_argument(arguments) else {
                    return tools::refused("input");
                };
                match state.ticket(n) {
                    Some(t) => ticket_view(state, t, false, self.now),
                    None => tools::refused("ticket"),
                }
            }
            "get_budget" => {
                if !tools::empty_argument(arguments) {
                    return tools::refused("input");
                }
                let e = epoch.expect("unchanged implies an epoch");
                let today = state
                    .per_day
                    .get(tally::utc_day(self.now))
                    .copied()
                    .unwrap_or(0);
                let b = budget(state, e, today, self.now);
                Value::obj([
                    ("total_left", Value::int(b.total_left)),
                    ("today_left", Value::int(b.today_left)),
                ])
            }
            "get_history" => {
                if !tools::empty_argument(arguments) {
                    return tools::refused("input");
                }
                Value::obj([(
                    "tickets",
                    Value::Array(
                        state
                            .tickets
                            .iter()
                            .map(|t| ticket_view(state, t, true, self.now))
                            .collect(),
                    ),
                )])
            }
            _ => unreachable!("mcp checks the name"),
        }
    }
}

/// The current epoch's budget (rule `gate.budget`) at `now`, when `today` submissions have been
/// accepted this UTC day. It counts the promotes that are released (rule `gate.release`).
fn budget(state: &store::State, e: &Epoch, today: u64, now: &str) -> tally::Budget {
    let limits = tally::Limits {
        total: e.policy.total,
        per_day: e.policy.per_day,
        promotions: e.policy.promotions,
    };
    tally::budget(
        limits,
        e.accepted,
        today,
        state.released_promotes(e.number, now),
    )
}

/// A ticket as the agent sees it at `now` (rules `gate.agent-surface`, `gate.reasons-private`,
/// `gate.release`). A transaction sees every ticket that is due as lapsed, so a released
/// ticket is decided.
fn ticket_view(state: &store::State, t: &store::Ticket, history: bool, now: &str) -> Value {
    let mut out = vec![("ticket".to_owned(), Value::int(t.number))];
    if history {
        out.push(("epoch".to_owned(), Value::int(t.epoch)));
        out.push(("trial_id".to_owned(), Value::str(&t.trial_id)));
    }
    let outcome = match &t.status {
        Status::Decided { outcome, .. } => Some(*outcome),
        Status::Held { hold, .. } => Some(decide::Outcome::Hold(*hold)),
        Status::Undecided => None,
    };
    let status = release::status(now, &t.release, outcome);
    out.push(("status".to_owned(), Value::str(status)));
    if let (true, Status::Decided { best, .. }) = (status != "pending", &t.status) {
        let digits = state.epochs[t.epoch as usize - 1].policy.margin.digits;
        out.push(("best".to_owned(), Value::str(decimal::write(*best, digits))));
    }
    Value::Object(out)
}

/// One ticket's runs, as the worker needs them.
struct Job {
    ticket: u64,
    epoch: u64,
    /// The ticket's release time: no run of it starts or goes on from then (rule `gate.lapse`).
    release: String,
    policy: policy::Policy,
    checkpoints: Vec<FileRef>,
    manifest: FileRef,
}

/// What the worker does next.
#[derive(Debug, PartialEq)]
enum Next {
    /// Starts the work of the ticket at this place in the list.
    Run(usize),
    Wait(Duration),
}

/// Rule gate.ticket-order. `tickets` are every ticket's release time and whether it is
/// undecided, in ticket order, as they stand at `now`: one whose release time has come is
/// decided (rule `gate.lapse`). The worker looks at the first ticket not yet released. If it is
/// undecided, every ticket before it is released, and its work starts. If not, the worker
/// looks again at that ticket's release time, whatever became of the ticket and whether or not
/// one waits behind it, or at its next poll if that is sooner.
fn next<'a>(tickets: impl Iterator<Item = (&'a str, bool)>, now: &str) -> Next {
    let mut tickets = tickets.enumerate();
    let Some((i, (release, undecided))) = tickets.find(|(_, t)| !release::released(now, t.0))
    else {
        return Next::Wait(POLL);
    };
    if undecided {
        return Next::Run(i);
    }
    let until = clock::millis(release)
        .zip(clock::millis(now))
        .map_or(POLL, |(r, now)| {
            Duration::from_millis((r - now).max(SOONEST) as u64)
        });
    Next::Wait(until.min(POLL))
}

fn worker(gate: &Gate) {
    while !gate.stop.load(Ordering::SeqCst) {
        let job = {
            let mut store = gate.store.lock().unwrap_or_else(|p| p.into_inner());
            let mut wait = POLL;
            let job = store
                .transact(|t| {
                    let s = t.state();
                    let tickets = s
                        .tickets
                        .iter()
                        .map(|k| (k.release.as_str(), k.status == Status::Undecided));
                    let ticket = match next(tickets, t.now()) {
                        Next::Run(i) => &s.tickets[i],
                        Next::Wait(until) => {
                            wait = until;
                            return None;
                        }
                    };
                    Some(Job {
                        ticket: ticket.number,
                        epoch: ticket.epoch,
                        release: ticket.release.clone(),
                        policy: s.epochs[ticket.epoch as usize - 1].policy.clone(),
                        checkpoints: ticket.record.checkpoints.clone(),
                        manifest: ticket.record.data_manifest.clone(),
                    })
                })
                .ok()
                .flatten();
            if job.is_none() {
                let _ = gate.wake.wait_timeout(store, wait);
            }
            job
        };
        if let Some(job) = job {
            run_job(gate, &job);
        }
    }
}

/// Runs every check and scorer of a ticket (rule `gate.run-all`), logging each run, then
/// appends its outcome.
fn run_job(gate: &Gate, job: &Job) {
    let p = &job.policy;
    let env = runner::env_values(&p.env);
    // Rule gate.log-redact: the output of a run the server starts is logged with the token's
    // value replaced too, as the agent can write it into a checkpoint.
    let mut secrets = env.clone();
    secrets.push((TOKEN_VAR.to_owned(), gate.token.clone()));
    let timeout = Duration::from_secs(p.timeout_seconds);
    // Rule gate.lapse: a run gets the time left to the ticket's release time, when that is
    // less than `timeout_seconds`. With none left the ticket's runs end here, and a hash or
    // run the release time cut short gets no log entry.
    let release = clock::millis(&job.release).expect("a logged release time");
    let left = || {
        let now = clock::millis(&gate.clock.now()).expect("a time the clock wrote");
        u64::try_from(release - now)
            .ok()
            .filter(|ms| *ms > 0)
            .map(|ms| timeout.min(Duration::from_millis(ms)))
    };
    let ranges = p.ranges();
    let log_run = |body: Value| {
        let mut store = gate.store.lock().unwrap_or_else(|e| e.into_inner());
        let _ = store.transact(|t| {
            // Rule gate.lapse: no run of a ticket's is logged from its release time on.
            if release::released(t.now(), &job.release) {
                return Ok(());
            }
            t.append("run", body)
        });
    };
    let mut results = Results {
        checks: Vec::new(),
        scorers: vec![Vec::new(); p.scorers.len()],
    };
    for (i, check) in p.checks.iter().enumerate() {
        let Some((result, body)) = run_until(&check.argv, &job.manifest, &env, &secrets, &left)
        else {
            return;
        };
        let result = match result {
            None => CheckResult::HashMismatch,
            Some(ran) => ran.check(),
        };
        log_run(run_body(
            job,
            "check",
            i,
            None,
            &check.argv,
            &job.manifest,
            body,
            check_name(result),
        ));
        results.checks.push(result);
    }
    for (i, scorer) in p.scorers.iter().enumerate() {
        for (seed, ck) in job.checkpoints.iter().enumerate() {
            let Some((ran, body)) = run_until(&scorer.argv, ck, &env, &secrets, &left) else {
                return;
            };
            let result = match ran {
                None => ScorerResult::HashMismatch,
                Some(ran) => match ran.scorer(&scorer.metrics, &ranges) {
                    Some(values) => ScorerResult::Values(
                        values
                            .iter()
                            .map(|(k, t)| (k.clone(), decimal::parse(t).expect("checked")))
                            .collect(),
                    ),
                    None => ScorerResult::Error,
                },
            };
            let name = match &result {
                ScorerResult::Values(_) => "values",
                ScorerResult::Error => "error",
                ScorerResult::HashMismatch => "hash-mismatch",
            };
            log_run(run_body(
                job,
                "scorer",
                i,
                Some(seed),
                &scorer.argv,
                ck,
                body,
                name,
            ));
            results.scorers[i].push(result);
        }
    }
    let mut store = gate.store.lock().unwrap_or_else(|e| e.into_inner());
    let _ = store.transact(|t| {
        let s = t.state();
        let Some(ticket) = s.ticket(job.ticket) else {
            return Ok(());
        };
        if ticket.status != Status::Undecided
            || s.first_open().map(|x| x.number) != Some(job.ticket)
        {
            return Ok(());
        }
        let standing = s.standing(job.epoch).expect("the ticket's epoch");
        let e = &s.epochs[job.epoch as usize - 1];
        let d = decide::decide(p, &standing, &ticket.record.touched_paths, &results);
        let means = decide::means(p, &results)
            .map(|m| {
                Value::Object(
                    m.into_iter()
                        .map(|(k, v)| (k, Value::str(v.fraction())))
                        .collect(),
                )
            })
            .unwrap_or(Value::Null);
        let hold = match d.outcome {
            decide::Outcome::Hold(h) => Value::str(h.name()),
            _ => Value::Null,
        };
        let body = Value::obj([
            ("ticket", Value::int(job.ticket)),
            ("epoch", Value::int(job.epoch)),
            ("policy_sha256", Value::str(&e.policy_sha256)),
            ("outcome", Value::str(d.outcome.name())),
            ("hold", hold),
            ("step", Value::int(d.step as u64)),
            ("status", Value::str(d.outcome.agent_status())),
            (
                "best_before",
                Value::str(decimal::write(standing.best, p.margin.digits)),
            ),
            ("best", Value::str(decimal::write(d.best, p.margin.digits))),
            ("means", means),
            ("results", store::results_value(&results)),
        ]);
        t.append("outcome", body)
    });
}

fn check_name(r: CheckResult) -> &'static str {
    match r {
        CheckResult::Pass => "pass",
        CheckResult::Fail => "fail",
        CheckResult::Error => "error",
        CheckResult::HashMismatch => "hash-mismatch",
    }
}

/// What one run of a ticket gives: what the process did, or `None` when the hash didn't match,
/// and the run's part of its log entry, with the values of `secrets` replaced.
type OneRun = (Option<runner::Ran>, Vec<(String, Value)>);

/// Hashes the file, then runs `argv` on it with `env` if the hash matches (rule
/// `gate.hash-before-run`). `left` gives the time a run may still take, or `None` once the
/// ticket's release time has come (rule `gate.lapse`). `None` here when it came before the hash
/// was done or before the run could start. A run still going then is stopped as one past its
/// timeout is; the caller's log entry for it is dropped, as every entry of the ticket's is from
/// its release time on.
fn run_until(
    argv: &[String],
    file: &FileRef,
    env: &[(String, String)],
    secrets: &[(String, String)],
    left: &dyn Fn() -> Option<Duration>,
) -> Option<OneRun> {
    let actual = runner::hash_file_until(&file.path, &|| left().is_none()).ok()?;
    let mut body = vec![(
        "sha256".to_owned(),
        actual.clone().map(Value::str).unwrap_or(Value::Null),
    )];
    // Asked again after the hash, which took time of its own.
    let timeout = left()?;
    if actual.as_deref() != Some(file.sha256.as_str()) {
        return Some((None, body));
    }
    let ran = runner::run(argv, &file.path, env, timeout);
    body.extend(ran_fields(&ran, secrets));
    Some((Some(ran), body))
}

/// A run's fields in its log entry, its output with secret values replaced (rule
/// `gate.log-redact`).
pub fn ran_fields(ran: &runner::Ran, env: &[(String, String)]) -> Vec<(String, Value)> {
    let opt_int = |x: Option<i32>| {
        x.map(|n| Value::Number(n.to_string()))
            .unwrap_or(Value::Null)
    };
    let (stdout, _) = ran.logged_stdout(env);
    let (stderr, stderr_dropped) = ran.logged_stderr(env);
    vec![
        ("exit".to_owned(), opt_int(ran.exit)),
        ("signal".to_owned(), opt_int(ran.signal)),
        ("timed_out".to_owned(), Value::Bool(ran.timed_out)),
        (
            "spawn_error".to_owned(),
            ran.spawn_error
                .clone()
                .map(Value::str)
                .unwrap_or(Value::Null),
        ),
        ("stdout".to_owned(), stdout),
        (
            "stdout_overflow".to_owned(),
            Value::Bool(ran.stdout_overflow()),
        ),
        ("stderr".to_owned(), stderr),
        (
            "stderr_dropped".to_owned(),
            Value::int(stderr_dropped as u64),
        ),
        ("output_open".to_owned(), Value::Bool(ran.output_open)),
    ]
}

#[allow(clippy::too_many_arguments)]
fn run_body(
    job: &Job,
    what: &str,
    index: usize,
    seed: Option<usize>,
    argv: &[String],
    file: &FileRef,
    fields: Vec<(String, Value)>,
    result: &str,
) -> Value {
    let mut body = vec![
        ("ticket".to_owned(), Value::int(job.ticket)),
        ("epoch".to_owned(), Value::int(job.epoch)),
        ("what".to_owned(), Value::str(what)),
        ("index".to_owned(), Value::int(index as u64)),
        (
            "seed".to_owned(),
            seed.map(|s| Value::int(s as u64)).unwrap_or(Value::Null),
        ),
        (
            "argv".to_owned(),
            Value::Array(argv.iter().map(Value::str).collect()),
        ),
        ("file".to_owned(), Value::str(&file.path)),
        ("expected_sha256".to_owned(), Value::str(&file.sha256)),
        ("result".to_owned(), Value::str(result)),
    ];
    body.extend(fields);
    Value::Object(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Instant;

    fn file(name: &str) -> FileRef {
        let path =
            std::env::temp_dir().join(format!("goodhart-gate-{name}-{}", std::process::id()));
        std::fs::write(&path, "x").unwrap();
        let path = path.to_str().unwrap().to_owned();
        FileRef {
            sha256: runner::hash_file(&path).unwrap(),
            path,
        }
    }

    fn sleep_5() -> Vec<String> {
        ["/bin/sh", "-c", ": > \"$1.started\"; sleep 5", "s"]
            .map(str::to_owned)
            .to_vec()
    }

    /// Rule gate.ticket-order: what the worker does next, by the tickets' release times alone.
    #[test]
    fn the_worker_waits_for_the_first_ticket_not_released() {
        const R1: &str = "2026-01-01T00:00:10.000Z";
        const R2: &str = "2026-01-01T00:00:20.000Z";
        const R3: &str = "2026-01-01T00:00:30.000Z";
        let ms = Duration::from_millis;
        let at = |tickets: &[(&'static str, bool)], now: &str| next(tickets.iter().copied(), now);
        assert_eq!(at(&[], R1), Next::Wait(POLL));
        // A ticket with every ticket before it released starts, the first ticket too.
        assert_eq!(at(&[(R1, true)], "2026-01-01T00:00:00.000Z"), Next::Run(0));
        assert_eq!(at(&[(R1, false), (R2, true)], R1), Next::Run(1));
        assert_eq!(
            at(&[(R1, false), (R2, false), (R3, true)], R2),
            Next::Run(2)
        );
        // Behind a ticket not yet released, the worker waits for that ticket's release time:
        // behind the first, and behind the second. Whether a ticket waits behind makes no
        // difference, and nothing but the release time is asked of the ticket ahead.
        for tickets in [
            &[(R1, false), (R2, true)][..],
            &[(R1, false)],
            &[(R1, false), (R2, false), (R3, true)],
        ] {
            assert_eq!(at(tickets, "2026-01-01T00:00:09.700Z"), Next::Wait(ms(300)));
            assert_eq!(at(tickets, "2026-01-01T00:00:09.999Z"), Next::Wait(ms(10)));
            assert_eq!(at(tickets, "2026-01-01T00:00:09.500Z"), Next::Wait(POLL));
            assert_eq!(at(tickets, "2026-01-01T00:00:08.000Z"), Next::Wait(POLL));
        }
        assert_eq!(
            at(
                &[(R1, false), (R2, false), (R3, true)],
                "2026-01-01T00:00:19.900Z"
            ),
            Next::Wait(ms(100))
        );
        // The fifth ticket waits for the fourth as the second does for the first.
        const R4: &str = "2026-01-01T00:00:40.000Z";
        const R5: &str = "2026-01-01T00:00:50.000Z";
        let five = [
            (R1, false),
            (R2, false),
            (R3, false),
            (R4, false),
            (R5, true),
        ];
        assert_eq!(at(&five, "2026-01-01T00:00:39.900Z"), Next::Wait(ms(100)));
        assert_eq!(at(&five, R4), Next::Run(4));
        // Every ticket released: the poll.
        assert_eq!(at(&[(R1, false), (R2, false)], R2), Next::Wait(POLL));
        assert_eq!(POLL, ms(500));
    }

    /// Rule gate.lapse: the time a run gets is asked for after its file is hashed, not before.
    /// A file of one byte is asked about once while it is hashed.
    #[test]
    fn a_run_gets_the_time_left_after_the_hash() {
        let f = file("after-the-hash");
        let asked = Cell::new(0);
        let left = || {
            asked.set(asked.get() + 1);
            Some(match asked.get() {
                1 => Duration::from_secs(10),
                _ => Duration::from_millis(200),
            })
        };
        let start = Instant::now();
        let (ran, _) = run_until(&sleep_5(), &f, &[], &[], &left).expect("time was left");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(asked.get(), 2);
        assert!(ran.expect("the hash matches").timed_out);
    }

    /// Rule gate.lapse: with no time left when the hash is asked about, nothing runs.
    #[test]
    fn no_run_starts_with_no_time_left() {
        let f = file("none-left");
        assert!(run_until(&sleep_5(), &f, &[], &[], &|| None).is_none());
        assert!(!std::path::Path::new(&format!("{}.started", f.path)).exists());
    }
}
