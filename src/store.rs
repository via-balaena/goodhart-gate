//! The gate's state, rebuilt from its log (rule `gate.state-from-log`), and the log itself:
//! appended under a lock shared by the server and the person's commands (rules
//! `gate.log-append`, `gate.log-entry`).
//!
//! Every writer takes an exclusive lock on the log file, reads and checks any lines appended
//! since it last read, applies them, appends its own, and lets go. A log whose chain is broken,
//! or whose entries contradict each other, leaves the store broken: it answers nothing more,
//! even once a person repairs the log. A store opened after the repair reads it again.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::chain::{self, Entry, ZERO};
use crate::clock::Clock;
use crate::decide::{CheckResult, Hold, Outcome, Results, ScorerResult, Standing};
use crate::decimal::{self, OverK, SCALE};
use crate::json::Value;
use crate::policy::{self, Policy};
use crate::record::{self, TrialRecord};
use crate::release;

/// The log's file name in the state directory.
pub const LOG: &str = "log.jsonl";

#[derive(Clone, Debug)]
pub struct Epoch {
    pub number: u64,
    pub policy: Policy,
    pub policy_path: String,
    pub policy_sha256: String,
    pub best: i128,
    pub guard_baselines: BTreeMap<String, OverK>,
    pub accepted_ids: BTreeSet<String>,
    pub accepted: u64,
    /// Its promotes, by step 9 and by rulings, from its outcome and ruling entries (rule
    /// `gate.caps`).
    pub promotes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Undecided,
    Held {
        hold: Hold,
        results: Results,
    },
    Decided {
        outcome: Outcome,
        best: i128,
        ruled: bool,
        /// It had no promote at its release time (rule `gate.lapse`).
        lapsed: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Ticket {
    pub number: u64,
    pub epoch: u64,
    pub trial_id: String,
    pub record: TrialRecord,
    /// When its decision reaches the agent (rule `gate.release`).
    pub release: String,
    pub status: Status,
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub epochs: Vec<Epoch>,
    pub paused: bool,
    pub tickets: Vec<Ticket>,
    /// Accepted submissions per UTC day, across all epochs.
    pub per_day: BTreeMap<String, u64>,
    /// The time of the last entry applied; empty before the first. No entry is earlier than the
    /// one before it (rule `gate.log-entry`).
    pub last: String,
}

impl State {
    pub fn epoch(&self) -> Option<&Epoch> {
        self.epochs.last()
    }

    pub fn ticket(&self, n: u64) -> Option<&Ticket> {
        n.checked_sub(1).and_then(|i| self.tickets.get(i as usize))
    }

    /// The first ticket that isn't decided: undecided or held. Tickets get their outcomes in
    /// ticket order (rule `gate.ticket-order`).
    pub fn first_open(&self) -> Option<&Ticket> {
        self.tickets
            .iter()
            .find(|t| !matches!(t.status, Status::Decided { .. }))
    }

    /// The first open ticket, when `now` has reached its release time (rule `gate.lapse`).
    pub fn due(&self, now: &str) -> Option<&Ticket> {
        self.first_open()
            .filter(|t| release::released(now, &t.release))
    }

    /// Rule gate.lapse: every open ticket whose release time `time` has reached becomes a
    /// reject, in ticket order, with B as it is. No log entry says so: it follows from the
    /// release time the log holds and from `time`.
    pub fn lapse_to(&mut self, time: &str) {
        while let Some(n) = self.due(time).map(|t| t.number) {
            let t = &mut self.tickets[n as usize - 1];
            t.status = Status::Decided {
                outcome: Outcome::Reject,
                best: self.epochs[t.epoch as usize - 1].best,
                ruled: false,
                lapsed: true,
            };
        }
    }

    /// How many of an epoch's promotes, ruled ones included, are released at `now` (rule
    /// `gate.release`).
    pub fn released_promotes(&self, epoch: u64, now: &str) -> u64 {
        release::promotes(
            now,
            self.tickets
                .iter()
                .filter(|t| {
                    t.epoch == epoch
                        && matches!(
                            t.status,
                            Status::Decided {
                                outcome: Outcome::Promote,
                                ..
                            }
                        )
                })
                .map(|t| t.release.as_str()),
        )
    }

    pub fn standing(&self, epoch: u64) -> Option<Standing> {
        let e = self.epochs.get(epoch.checked_sub(1)? as usize)?;
        Some(Standing {
            best: e.best,
            guard_baselines: e.guard_baselines.clone(),
            promotes: e.promotes,
        })
    }

    /// Applies one entry. `Err` says how it contradicts the entries before it.
    pub fn apply(&mut self, entry: &Entry) -> Result<(), String> {
        // Rule gate.log-entry: no entry is earlier than the one before it. Rule gate.lapse: an
        // entry finds the tickets as they are at its time.
        if entry.time < self.last {
            return Err("a time earlier than the entry before it".into());
        }
        self.lapse_to(&entry.time);
        self.last.clone_from(&entry.time);
        let b = &entry.body;
        match entry.kind.as_str() {
            "register" | "rotate" => {
                let number = int(b, "epoch")?;
                if entry.kind == "register" && !self.epochs.is_empty() {
                    return Err("register after an epoch exists".into());
                }
                if entry.kind == "rotate" && (self.epochs.is_empty() || self.first_open().is_some())
                {
                    return Err("rotate with no epoch, or with a ticket open".into());
                }
                // Rule gate.release: an epoch ends once every ticket is released.
                if self
                    .tickets
                    .last()
                    .is_some_and(|t| !release::released(&entry.time, &t.release))
                {
                    return Err("rotate before every ticket is released".into());
                }
                if number != self.epochs.len() as u64 + 1 {
                    return Err("epochs are numbered 1, 2, 3, …".into());
                }
                let text = string(b, "policy")?;
                let sha = string(b, "policy_sha256")?;
                if policy::hash(text.as_bytes()) != sha {
                    return Err("the logged policy's hash".into());
                }
                let policy = policy::parse(text.as_bytes())?;
                let k = policy.seeds as i128;
                let best = decimal::parse_written(&string(b, "best")?).ok_or("best")?;
                let mut guard_baselines = BTreeMap::new();
                let gb = b.get("guard_baselines").ok_or("guard_baselines")?;
                for g in &policy.guards {
                    let text = gb
                        .get(&g.name)
                        .and_then(Value::as_str)
                        .ok_or("a guard baseline")?;
                    guard_baselines.insert(g.name.clone(), over_k(text, k)?);
                }
                self.epochs.push(Epoch {
                    number,
                    policy,
                    policy_path: string(b, "policy_path")?,
                    policy_sha256: sha,
                    best,
                    guard_baselines,
                    accepted_ids: BTreeSet::new(),
                    accepted: 0,
                    promotes: 0,
                });
            }
            "pause" => self.paused = true,
            "resume" => self.paused = false,
            "call" => {
                let Some(a) = b.get("accepted") else {
                    return Ok(());
                };
                let epoch = self.epochs.last_mut().ok_or("a submission with no epoch")?;
                if int(a, "epoch")? != epoch.number {
                    return Err("a submission to an epoch that isn't current".into());
                }
                let number = int(a, "ticket")?;
                if number != self.tickets.len() as u64 + 1 {
                    return Err("tickets are numbered 1, 2, 3, …".into());
                }
                let trial_id = string(a, "trial_id")?;
                if !epoch.accepted_ids.insert(trial_id.clone()) {
                    return Err("a trial accepted twice in one epoch".into());
                }
                epoch.accepted += 1;
                let record = record::parse(string(a, "record")?.as_bytes(), &trial_id)?;
                // Rule gate.release: the release time comes from the entry's own time, the
                // ticket before it and the policy.
                let release = string(a, "release")?;
                let previous = self.tickets.last().map(|t| t.release.as_str());
                if release::time(&entry.time, previous, epoch.policy.release_seconds).as_deref()
                    != Some(release.as_str())
                {
                    return Err("a ticket's release time".into());
                }
                *self
                    .per_day
                    .entry(crate::tally::utc_day(&entry.time).to_owned())
                    .or_default() += 1;
                self.tickets.push(Ticket {
                    number,
                    epoch: epoch.number,
                    trial_id,
                    record,
                    release,
                    status: Status::Undecided,
                });
            }
            "outcome" => {
                let n = int(b, "ticket")?;
                let first = self.first_open().map(|t| t.number);
                // Rule gate.ticket-order: a ticket's outcome comes no sooner than the release
                // time of the ticket before it. Its run entries are not checked.
                let before = (n as usize)
                    .checked_sub(2)
                    .and_then(|i| self.tickets.get(i));
                let early = before.is_some_and(|t| !release::released(&entry.time, &t.release));
                let t = ticket_mut(&mut self.tickets, n)?;
                if release::released(&entry.time, &t.release) {
                    return Err("an outcome at or after its ticket's release time".into());
                }
                if t.status != Status::Undecided || first != Some(n) {
                    return Err("an outcome for a ticket that isn't the first undecided".into());
                }
                if early {
                    return Err("an outcome before the release time of the ticket before it".into());
                }
                let results = results_from(b.get("results").ok_or("results")?)?;
                let best = decimal::parse_written(&string(b, "best")?).ok_or("best")?;
                let e = &mut self.epochs[t.epoch as usize - 1];
                // Rule gate.caps: the count of promotes comes from the log, and no entry takes
                // it past `budget.promotions`.
                t.status = match string(b, "outcome")?.as_str() {
                    "hold" => Status::Held {
                        hold: Hold::parse(&string(b, "hold")?).ok_or("hold")?,
                        results,
                    },
                    "promote" => {
                        if e.promotes >= e.policy.promotions {
                            return Err("a promote past budget.promotions".into());
                        }
                        e.promotes += 1;
                        Status::Decided {
                            outcome: Outcome::Promote,
                            best,
                            ruled: false,
                            lapsed: false,
                        }
                    }
                    "reject" => Status::Decided {
                        outcome: Outcome::Reject,
                        best,
                        ruled: false,
                        lapsed: false,
                    },
                    "inconclusive" => Status::Decided {
                        outcome: Outcome::Inconclusive,
                        best,
                        ruled: false,
                        lapsed: false,
                    },
                    _ => return Err("outcome".into()),
                };
                e.best = best;
            }
            "ruling" => {
                let n = int(b, "ticket")?;
                let best = decimal::parse_written(&string(b, "best")?).ok_or("best")?;
                let t = ticket_mut(&mut self.tickets, n)?;
                if release::released(&entry.time, &t.release) {
                    return Err("a ruling at or after its ticket's release time".into());
                }
                if !matches!(t.status, Status::Held { .. }) {
                    return Err("a ruling on a ticket that isn't held".into());
                }
                let outcome = match string(b, "ruling")?.as_str() {
                    "promote" => Outcome::Promote,
                    "reject" => Outcome::Reject,
                    _ => return Err("ruling".into()),
                };
                let e = &mut self.epochs[t.epoch as usize - 1];
                if outcome == Outcome::Promote {
                    if e.promotes >= e.policy.promotions {
                        return Err("a promote past budget.promotions".into());
                    }
                    e.promotes += 1;
                }
                t.status = Status::Decided {
                    outcome,
                    best,
                    ruled: true,
                    lapsed: false,
                };
                e.best = best;
            }
            "rescore" => {
                let t = ticket_mut(&mut self.tickets, int(b, "ticket")?)?;
                if release::released(&entry.time, &t.release) {
                    return Err("a rescore at or after its ticket's release time".into());
                }
                match t.status {
                    Status::Held { hold, .. } if hold.rescorable() => t.status = Status::Undecided,
                    _ => {
                        return Err("a rescore of a ticket not held for a rerunnable reason".into());
                    }
                }
            }
            "run" | "refusal" | "restart" => {}
            other => return Err(format!("kind {other}")),
        }
        Ok(())
    }
}

/// Ticket `n` of `tickets`, borrowed apart from the epochs.
fn ticket_mut(tickets: &mut [Ticket], n: u64) -> Result<&mut Ticket, String> {
    n.checked_sub(1)
        .and_then(|i| tickets.get_mut(i as usize))
        .ok_or_else(|| format!("no ticket {n}"))
}

fn int(v: &Value, k: &str) -> Result<u64, String> {
    v.get(k)
        .and_then(Value::as_integer)
        .ok_or_else(|| format!("{k} is an integer"))
}

fn string(v: &Value, k: &str) -> Result<String, String> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{k} is a string"))
}

/// A mean written `p/q`, in lowest terms, back over k, exactly. A mean of k decimals has a q
/// that divides k × SCALE, so `p` is multiplied only by their quotient, and can't overflow
/// where the values were within §3.1's limits.
fn over_k(text: &str, k: i128) -> Result<OverK, String> {
    let (p, q) = text.split_once('/').ok_or("p/q")?;
    let (p, q): (i128, i128) = (p.parse().map_err(|_| "p")?, q.parse().map_err(|_| "q")?);
    let den = k * SCALE;
    let num = (q > 0 && den % q == 0)
        .then(|| p.checked_mul(den / q))
        .flatten()
        .ok_or("a guard baseline that isn't a mean over k")?;
    Ok(OverK { num, k })
}

pub fn results_value(r: &Results) -> Value {
    let check = |c: &CheckResult| {
        Value::str(match c {
            CheckResult::Pass => "pass",
            CheckResult::Fail => "fail",
            CheckResult::Error => "error",
            CheckResult::HashMismatch => "hash-mismatch",
        })
    };
    let run = |s: &ScorerResult| match s {
        ScorerResult::Values(v) => Value::Object(
            v.iter()
                .map(|(k, d)| (k.clone(), Value::str(decimal::write(d.scaled, d.digits))))
                .collect(),
        ),
        ScorerResult::Error => Value::str("error"),
        ScorerResult::HashMismatch => Value::str("hash-mismatch"),
    };
    Value::obj([
        ("checks", Value::Array(r.checks.iter().map(check).collect())),
        (
            "scorers",
            Value::Array(
                r.scorers
                    .iter()
                    .map(|runs| Value::Array(runs.iter().map(run).collect()))
                    .collect(),
            ),
        ),
    ])
}

fn results_from(v: &Value) -> Result<Results, String> {
    let checks = v
        .get("checks")
        .and_then(Value::as_array)
        .ok_or("checks")?
        .iter()
        .map(|c| match c.as_str() {
            Some("pass") => Ok(CheckResult::Pass),
            Some("fail") => Ok(CheckResult::Fail),
            Some("error") => Ok(CheckResult::Error),
            Some("hash-mismatch") => Ok(CheckResult::HashMismatch),
            _ => Err("a check result".to_owned()),
        })
        .collect::<Result<_, _>>()?;
    let scorers = v
        .get("scorers")
        .and_then(Value::as_array)
        .ok_or("scorers")?
        .iter()
        .map(|runs| {
            runs.as_array()
                .ok_or("runs")?
                .iter()
                .map(|r| match r {
                    Value::String(s) if s == "error" => Ok(ScorerResult::Error),
                    Value::String(s) if s == "hash-mismatch" => Ok(ScorerResult::HashMismatch),
                    Value::Object(m) => m
                        .iter()
                        .map(|(k, x)| {
                            x.as_str()
                                .and_then(decimal::parse)
                                .map(|d| (k.clone(), d))
                                .ok_or_else(|| "a value".to_owned())
                        })
                        .collect::<Result<_, _>>()
                        .map(ScorerResult::Values),
                    _ => Err("a scorer result".to_owned()),
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .collect::<Result<_, _>>()?;
    Ok(Results { checks, scorers })
}

/// The log file, the state built from it, and where reading stopped.
pub struct Store {
    pub dir: PathBuf,
    file: File,
    offset: u64,
    prev: String,
    next_seq: u64,
    pub state: State,
    broken: Option<String>,
    clock: Clock,
}

/// The log's bytes, read under its lock (rule `gate.state-from-log`), for `report` and
/// `verify-log`, which only read it.
pub fn read_log(dir: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(dir.join(LOG))?;
    file.lock()?;
    let mut bytes = Vec::new();
    let read = file.read_to_end(&mut bytes);
    let _ = file.unlock();
    read.map(|_| bytes)
}

impl Store {
    /// Opens (or creates) the log in `dir`. Nothing is read until `transact`.
    pub fn open(dir: &Path) -> Result<Store, String> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(dir.join(LOG))
            .map_err(|e| format!("opening {}: {e}", dir.join(LOG).display()))?;
        Ok(Store {
            dir: dir.to_owned(),
            file,
            offset: 0,
            prev: ZERO.to_owned(),
            next_seq: 0,
            state: State::default(),
            broken: None,
            clock: crate::clock::of(dir),
        })
    }

    /// Takes the log's lock, reads what other processes appended, takes the transaction's time,
    /// runs `f`, and lets go. The time is the clock's, or the last entry's when the clock is
    /// behind it, so no entry is earlier than the one before it. `f` sees every ticket whose release time
    /// has come with no decision as lapsed (rule `gate.lapse`); nothing is written for that.
    pub fn transact<R>(&mut self, f: impl FnOnce(&mut Txn<'_>) -> R) -> Result<R, String> {
        self.file
            .lock()
            .map_err(|e| format!("locking the log: {e}"))?;
        let r = self.catch_up().map(|()| {
            let clock = self.clock.now();
            let now = if clock < self.state.last {
                self.state.last.clone()
            } else {
                clock
            };
            // Copied in every transaction, a ticket due or not, so that a lapse costs an
            // answer no more time than no lapse does (GQ6).
            let mut view = self.state.clone();
            view.lapse_to(&now);
            let view = Some(view);
            let mut t = Txn {
                store: self,
                now,
                view,
            };
            f(&mut t)
        });
        let _ = self.file.unlock();
        r
    }

    /// This store's clock (the system's, outside tests).
    pub fn clock(&self) -> Clock {
        self.clock.clone()
    }

    /// The seq and hash of the last line read.
    pub fn head(&self) -> Option<(u64, String)> {
        self.next_seq.checked_sub(1).map(|s| (s, self.prev.clone()))
    }

    fn catch_up(&mut self) -> Result<(), String> {
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        let mut bytes = Vec::new();
        self.file
            .seek(SeekFrom::Start(self.offset))
            .and_then(|_| self.file.read_to_end(&mut bytes))
            .map_err(|e| format!("reading the log: {e}"))?;
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let line_no = self.next_seq + 1;
            let fail = |why: &str| format!("log line {line_no}: {why}");
            let Some(end) = rest.iter().position(|b| *b == b'\n') else {
                return self.fail(fail("no \\n at its end"));
            };
            let text = &rest[..end];
            let Some((entry, prev)) = chain::read_entry(text) else {
                return self.fail(fail("not an entry"));
            };
            if entry.seq != self.next_seq || prev != self.prev {
                return self.fail(fail("seq or prev doesn't match"));
            }
            if let Err(why) = self.state.apply(&entry) {
                return self.fail(fail(&why));
            }
            self.prev = chain::line_hash(text);
            self.next_seq += 1;
            self.offset += end as u64 + 1;
            rest = &rest[end + 1..];
        }
        Ok(())
    }

    fn fail(&mut self, why: String) -> Result<(), String> {
        self.broken = Some(why.clone());
        Err(why)
    }
}

/// A store whose lock is held.
pub struct Txn<'a> {
    store: &'a mut Store,
    now: String,
    /// The state at `now`: tickets whose release times have come since the last entry are
    /// lapsed in it (rule `gate.lapse`). `None` once the transaction has appended an entry,
    /// which brings the store's own state to `now`.
    view: Option<State>,
}

impl Txn<'_> {
    /// The state at the transaction's time.
    pub fn state(&self) -> &State {
        self.view.as_ref().unwrap_or(&self.store.state)
    }

    pub fn dir(&self) -> &Path {
        &self.store.dir
    }

    /// The time of this transaction, taken once when the lock was taken. Every entry it appends
    /// carries this time, and every release time is compared with it.
    pub fn now(&self) -> &str {
        &self.now
    }

    /// Appends an entry stamped with the transaction's time.
    pub fn append(&mut self, kind: &str, body: Value) -> Result<(), String> {
        let now = self.now.clone();
        self.append_at(&now, kind, body)
    }

    /// Appends an entry stamped `time`, applies it, and flushes it to disk.
    fn append_at(&mut self, time: &str, kind: &str, body: Value) -> Result<(), String> {
        let s = &mut *self.store;
        let line = chain::line(s.next_seq, &s.prev, time, kind, body.clone());
        let entry = Entry {
            seq: s.next_seq,
            time: time.to_owned(),
            kind: kind.to_owned(),
            body,
        };
        // Check before writing, so that the log never holds an entry its state rejects. Calls
        // that change nothing, runs, refusals and restarts can't be rejected.
        let inert = matches!(kind, "run" | "refusal" | "restart")
            || (kind == "call" && entry.body.get("accepted").is_none());
        let changes = !inert;
        let next = if changes {
            let mut next = s.state.clone();
            next.apply(&entry)?;
            Some(next)
        } else {
            None
        };
        s.file
            .write_all(line.as_bytes())
            .and_then(|()| s.file.sync_data())
            .map_err(|e| format!("appending to the log: {e}"))?;
        match next {
            Some(next) => s.state = next,
            // An entry that changes nothing else still moves the state's time on.
            None => s
                .state
                .apply(&entry)
                .expect("an entry at the transaction's time that changes nothing"),
        }
        s.prev = chain::line_hash(line.trim_end_matches('\n').as_bytes());
        s.next_seq += 1;
        s.offset += line.len() as u64;
        self.view = None;
        Ok(())
    }
}
