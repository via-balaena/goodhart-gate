//! The decision (§5.1, §5.2): rules `gate.steps`, `gate.caps`, `gate.held` and
//! `gate.reasons-private`.
//!
//! A pure function of the policy, the epoch's best, guard baselines and count of promotes, the
//! trial's touched paths and the results of its runs, so that test vectors pin it.

use std::collections::BTreeMap;

use crate::decimal::{self, Decimal, OverK};
use crate::policy::Policy;
use crate::syntax;

/// What a check run gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckResult {
    Pass,
    Fail,
    Error,
    /// Not run: the data manifest's hash didn't match (rule `gate.hash-before-run`).
    HashMismatch,
}

/// What a scorer gave on one checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScorerResult {
    Values(BTreeMap<String, Decimal>),
    Error,
    /// Not run: the checkpoint's hash didn't match.
    HashMismatch,
}

/// Every run of one attempt at a ticket: `checks[i]` for the policy's check i, and
/// `scorers[i][s]` for its scorer i on seed s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Results {
    pub checks: Vec<CheckResult>,
    pub scorers: Vec<Vec<ScorerResult>>,
}

/// The epoch's state that a decision reads: B in units of 10^-12, each guard's baseline mean,
/// and its promotes, ruled ones included, as they stand when the ticket gets its outcome (rule
/// `gate.caps`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standing {
    pub best: i128,
    pub guard_baselines: BTreeMap<String, OverK>,
    pub promotes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    ProtectedPath,
    HashMismatch,
    CheckError,
    ScorerError,
    GainCeiling,
}

impl Hold {
    pub fn name(self) -> &'static str {
        match self {
            Hold::ProtectedPath => "protected-path",
            Hold::HashMismatch => "hash-mismatch",
            Hold::CheckError => "check-error",
            Hold::ScorerError => "scorer-error",
            Hold::GainCeiling => "gain-ceiling",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            Hold::ProtectedPath,
            Hold::HashMismatch,
            Hold::CheckError,
            Hold::ScorerError,
            Hold::GainCeiling,
        ]
        .into_iter()
        .find(|h| h.name() == s)
    }

    /// Whether `rescore` may rerun a ticket held for this (rule `gate.rescore`).
    pub fn rescorable(self) -> bool {
        matches!(
            self,
            Hold::HashMismatch | Hold::CheckError | Hold::ScorerError
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Promote,
    Reject,
    Inconclusive,
    Hold(Hold),
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Promote => "promote",
            Outcome::Reject => "reject",
            Outcome::Inconclusive => "inconclusive",
            Outcome::Hold(_) => "hold",
        }
    }

    /// The status this outcome gives a ticket, as its log entry records it (rule
    /// `gate.reasons-private`): an inconclusive outcome is a `reject` (owner, 2026-12-11, GQ7).
    /// A hold gives none yet, written `pending`: a ruling or a lapse decides it (rules
    /// `gate.held`, `gate.lapse`). What the agent sees, and when, is `release::status`.
    pub fn agent_status(self) -> &'static str {
        match self {
            Outcome::Promote => "promote",
            Outcome::Reject | Outcome::Inconclusive => "reject",
            Outcome::Hold(_) => "pending",
        }
    }
}

/// A ticket's outcome, which of §5.1's steps gave it (1 to 10), and B after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub outcome: Outcome,
    pub step: u8,
    pub best: i128,
}

/// The means a decision compares, over k = `seeds`. `None` when a run that a mean needs has no
/// values.
pub fn means(policy: &Policy, results: &Results) -> Option<BTreeMap<String, OverK>> {
    let values = values(policy, results)?;
    Some(
        values
            .iter()
            .map(|(name, v)| (name.clone(), OverK::mean(v)))
            .collect(),
    )
}

/// Each metric's k values, seed by seed, when every scorer ran on every seed.
pub fn values(policy: &Policy, results: &Results) -> Option<BTreeMap<String, Vec<Decimal>>> {
    let mut out: BTreeMap<String, Vec<Decimal>> = BTreeMap::new();
    for (scorer, runs) in policy.scorers.iter().zip(&results.scorers) {
        for run in runs {
            let ScorerResult::Values(v) = run else {
                return None;
            };
            for m in &scorer.metrics {
                out.entry(m.clone()).or_default().push(*v.get(m)?);
            }
        }
    }
    Some(out)
}

/// §5.1's steps, in order (rule `gate.steps`).
pub fn decide(
    policy: &Policy,
    standing: &Standing,
    touched_paths: &[String],
    results: &Results,
) -> Decision {
    let hold = |h, step| Decision {
        outcome: Outcome::Hold(h),
        step,
        best: standing.best,
    };
    let reject = |step| Decision {
        outcome: Outcome::Reject,
        step,
        best: standing.best,
    };
    let protected = touched_paths
        .iter()
        .any(|p| policy.protected_paths.iter().any(|q| syntax::under(p, q)));
    if protected {
        return hold(Hold::ProtectedPath, 1);
    }
    let scorer_runs = || results.scorers.iter().flatten();
    if results.checks.contains(&CheckResult::HashMismatch)
        || scorer_runs().any(|r| *r == ScorerResult::HashMismatch)
    {
        return hold(Hold::HashMismatch, 2);
    }
    if results.checks.contains(&CheckResult::Error) {
        return hold(Hold::CheckError, 3);
    }
    if scorer_runs().any(|r| *r == ScorerResult::Error) {
        return hold(Hold::ScorerError, 3);
    }
    if results.checks.contains(&CheckResult::Fail) {
        return reject(4);
    }
    let values = values(policy, results).expect("every scorer ran on every seed");
    if guard_regressed(policy, standing, &values) {
        return reject(5);
    }
    let k = policy.seeds as i128;
    let target = &values[&policy.target.name];
    let mean = OverK::mean(target);
    let dir = policy.target.direction;
    let b = OverK::of(standing.best, k);
    let eta = OverK::of(policy.margin.scaled, k);
    if !decimal::better(dir, mean, b, eta) {
        return reject(6);
    }
    let ceiling = OverK::of(policy.gain_ceiling.scaled, k);
    if decimal::better(dir, mean, b, ceiling) {
        return hold(Hold::GainCeiling, 7);
    }
    if !every_seed_better(policy, standing.best, target) {
        return Decision {
            outcome: Outcome::Inconclusive,
            step: 8,
            best: standing.best,
        };
    }
    // Step 9 needs the epoch to have fewer than `budget.promotions` promotes (rule `gate.caps`).
    if standing.promotes < policy.promotions {
        return Decision {
            outcome: Outcome::Promote,
            step: 9,
            best: decimal::round(mean, policy.margin, dir),
        };
    }
    reject(10)
}

/// Whether a person may rule a held ticket `promote` against the current B (rule `gate.held`).
pub fn may_rule_promote(policy: &Policy, standing: &Standing, results: &Results) -> bool {
    if standing.promotes >= policy.promotions {
        return false;
    }
    if results.checks.iter().any(|c| *c != CheckResult::Pass) {
        return false;
    }
    let Some(values) = values(policy, results) else {
        return false;
    };
    if guard_regressed(policy, standing, &values) {
        return false;
    }
    let target = &values[&policy.target.name];
    let k = policy.seeds as i128;
    let mean = OverK::mean(target);
    decimal::better(
        policy.target.direction,
        mean,
        OverK::of(standing.best, k),
        OverK::of(policy.margin.scaled, k),
    ) && every_seed_better(policy, standing.best, target)
}

/// B after a ruled promote: the target's mean, rounded.
pub fn ruled_best(policy: &Policy, results: &Results) -> Option<i128> {
    let values = values(policy, results)?;
    let mean = OverK::mean(&values[&policy.target.name]);
    Some(decimal::round(mean, policy.margin, policy.target.direction))
}

fn guard_regressed(
    policy: &Policy,
    standing: &Standing,
    values: &BTreeMap<String, Vec<Decimal>>,
) -> bool {
    let k = policy.seeds as i128;
    policy.guards.iter().any(|g| {
        let mean = OverK::mean(&values[&g.name]);
        decimal::worse(
            g.direction,
            mean,
            standing.guard_baselines[&g.name],
            OverK::of(g.tolerance.scaled, k),
        )
    })
}

fn every_seed_better(policy: &Policy, best: i128, target: &[Decimal]) -> bool {
    target.iter().all(|v| {
        decimal::better(
            policy.target.direction,
            OverK::of(v.scaled, 1),
            OverK::of(best, 1),
            OverK::of(policy.margin.scaled, 1),
        )
    })
}
