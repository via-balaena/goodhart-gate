//! The policy (§3): rules `gate.policy-strict`, `gate.policy-metrics`, `gate.range` and
//! `gate.policy-hash`.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use crate::decimal::{self, Decimal, Direction};
use crate::json::{self, Value};
use crate::syntax;

/// A range (rule `gate.range`): `low` is less than `high`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub low: Decimal,
    pub high: Decimal,
}

impl Range {
    /// Whether `value` lies in the range: at least `low` and at most `high`.
    pub fn contains(&self, value: Decimal) -> bool {
        self.low.scaled <= value.scaled && value.scaled <= self.high.scaled
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metric {
    pub name: String,
    pub direction: Direction,
    pub range: Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guard {
    pub name: String,
    pub direction: Direction,
    pub tolerance: Decimal,
    pub range: Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scorer {
    pub argv: Vec<String>,
    pub metrics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub argv: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub target: Metric,
    pub margin: Decimal,
    pub guards: Vec<Guard>,
    pub seeds: u32,
    pub total: u64,
    pub per_day: u64,
    /// `budget.promotions`: the most promotes an epoch has (rule `gate.caps`).
    pub promotions: u64,
    /// `held_out.items`. Recorded, not checked (§3).
    pub held_out_items: u64,
    pub gain_ceiling: Decimal,
    pub protected_paths: Vec<String>,
    pub scorers: Vec<Scorer>,
    pub checks: Vec<Check>,
    pub env: Vec<String>,
    pub timeout_seconds: u64,
    /// How long after a ticket's turn starts its decision reaches the agent (rule
    /// `gate.release`).
    pub release_seconds: u64,
}

const KEYS: [&str; 13] = [
    "target",
    "margin",
    "guards",
    "seeds",
    "budget",
    "held_out",
    "gain_ceiling",
    "protected_paths",
    "scorers",
    "checks",
    "env",
    "timeout_seconds",
    "release_seconds",
];

/// The largest `seeds` (§3).
pub const MAX_SEEDS: u64 = 1000;
/// The largest `timeout_seconds`, seven days (§3).
pub const MAX_TIMEOUT: u64 = 604_800;

/// A policy's hash: the SHA-256 of its file's bytes, lowercase hex (rule `gate.policy-hash`).
pub fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads a policy file's bytes, or says why it is refused.
pub fn parse(bytes: &[u8]) -> Result<Policy, String> {
    let v = json::parse(bytes).map_err(|e| format!("not JSON as gate.json requires: {e}"))?;
    if !v.has_exactly(&KEYS) {
        return Err("a policy has exactly the keys of §3's table".into());
    }
    let field = |k: &str| v.get(k).expect("has_exactly checked it");

    let target = metric(field("target"), &["name", "direction", "range"])?;
    let margin = positive_decimal(field("margin"), "margin")?;
    let guards = field("guards")
        .as_array()
        .ok_or("guards is an array")?
        .iter()
        .map(|g| {
            let m = metric(g, &["name", "direction", "tolerance", "range"])?;
            let tolerance = g
                .get("tolerance")
                .and_then(Value::as_str)
                .and_then(decimal::parse)
                .filter(|d| d.scaled >= 0)
                .ok_or("a guard's tolerance is a decimal of at least zero")?;
            Ok(Guard {
                name: m.name,
                direction: m.direction,
                tolerance,
                range: m.range,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let seeds = field("seeds")
        .as_integer()
        .filter(|n| (1..=MAX_SEEDS).contains(n))
        .ok_or("seeds is an integer from 1 to 1000")? as u32;
    let budget = field("budget");
    if !budget.has_exactly(&["total", "per_day", "promotions"]) {
        return Err("budget has exactly total, per_day and promotions".into());
    }
    let at_least_one = |v: &Value, what: &str, k: &str| {
        v.get(k)
            .and_then(Value::as_integer)
            .filter(|n| *n >= 1)
            .ok_or_else(|| format!("{what}.{k} is an integer of at least 1"))
    };
    let total = at_least_one(budget, "budget", "total")?;
    let per_day = at_least_one(budget, "budget", "per_day")?;
    let promotions = at_least_one(budget, "budget", "promotions")?;
    let held_out = field("held_out");
    if !held_out.has_exactly(&["items"]) {
        return Err("held_out has exactly items".into());
    }
    let held_out_items = at_least_one(held_out, "held_out", "items")?;
    let gain_ceiling = positive_decimal(field("gain_ceiling"), "gain_ceiling")?;
    if gain_ceiling.scaled <= margin.scaled {
        return Err("gain_ceiling is greater than margin".into());
    }
    let protected_paths = strings(field("protected_paths"), "protected_paths")?;
    if !protected_paths.iter().all(|p| syntax::relative_path(p)) {
        return Err("every protected path follows gate.path".into());
    }
    let scorers = field("scorers")
        .as_array()
        .ok_or("scorers is an array")?
        .iter()
        .map(|s| {
            if !s.has_exactly(&["argv", "metrics"]) {
                return Err("a scorer has exactly argv and metrics".to_owned());
            }
            let argv = argv(s.get("argv").expect("checked"))?;
            let metrics = strings(s.get("metrics").expect("checked"), "metrics")?;
            if metrics.is_empty() || metrics.iter().any(String::is_empty) {
                return Err("a scorer's metrics is a non-empty array of non-empty names".into());
            }
            Ok(Scorer { argv, metrics })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let checks = field("checks")
        .as_array()
        .ok_or("checks is an array")?
        .iter()
        .map(|c| {
            if !c.has_exactly(&["name", "argv"]) {
                return Err("a check has exactly name and argv".to_owned());
            }
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .ok_or("a check's name is a non-empty string")?
                .to_owned();
            Ok(Check {
                name,
                argv: argv(c.get("argv").expect("checked"))?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let env = strings(field("env"), "env")?;
    if !env.iter().all(|n| syntax::env_name(n)) {
        return Err("every env entry is a variable name, [A-Za-z_][A-Za-z0-9_]*".into());
    }
    let timeout_seconds = field("timeout_seconds")
        .as_integer()
        .filter(|n| (1..=MAX_TIMEOUT).contains(n))
        .ok_or("timeout_seconds is an integer from 1 to 604800")?;
    let release_seconds = field("release_seconds")
        .as_integer()
        .filter(|n| (1..=MAX_TIMEOUT).contains(n))
        .ok_or("release_seconds is an integer from 1 to 604800")?;

    let policy = Policy {
        target,
        margin,
        guards,
        seeds,
        total,
        per_day,
        promotions,
        held_out_items,
        gain_ceiling,
        protected_paths,
        scorers,
        checks,
        env,
        timeout_seconds,
        release_seconds,
    };
    distinct(policy.checks.iter().map(|c| c.name.as_str()), "check names")?;
    distinct(policy.env.iter().map(String::as_str), "env entries")?;
    distinct(
        std::iter::once(policy.target.name.as_str())
            .chain(policy.guards.iter().map(|g| g.name.as_str())),
        "the target's and the guards' names",
    )?;
    // Rule gate.policy-metrics.
    distinct(
        policy
            .scorers
            .iter()
            .flat_map(|s| s.metrics.iter().map(String::as_str)),
        "metrics across scorers",
    )?;
    for name in policy.metric_names() {
        if !policy
            .scorers
            .iter()
            .any(|s| s.metrics.iter().any(|m| m == name))
        {
            return Err(format!("no scorer prints metric {name:?}"));
        }
    }
    Ok(policy)
}

impl Policy {
    /// The target's name, then the guards' names.
    pub fn metric_names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.target.name.as_str())
            .chain(self.guards.iter().map(|g| g.name.as_str()))
    }

    /// The target's range and each guard's, by metric name (rule `gate.range`). A metric that
    /// the target and guards don't name has none.
    pub fn ranges(&self) -> BTreeMap<String, Range> {
        std::iter::once((self.target.name.clone(), self.target.range))
            .chain(self.guards.iter().map(|g| (g.name.clone(), g.range)))
            .collect()
    }
}

fn metric(v: &Value, keys: &[&str]) -> Result<Metric, String> {
    if !v.has_exactly(keys) {
        return Err(format!("a metric has exactly {}", keys.join(", ")));
    }
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .ok_or("a metric's name is a non-empty string")?
        .to_owned();
    let direction = v
        .get("direction")
        .and_then(Value::as_str)
        .and_then(Direction::parse)
        .ok_or("direction is \"lower\" or \"higher\"")?;
    let range = range(v.get("range").expect("has_exactly checked it"))?;
    Ok(Metric {
        name,
        direction,
        range,
    })
}

/// `{"low", "high"}`: two decimals, `low` less than `high` (rule `gate.range`).
fn range(v: &Value) -> Result<Range, String> {
    if !v.has_exactly(&["low", "high"]) {
        return Err("a range has exactly low and high".into());
    }
    let bound = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .and_then(decimal::parse)
            .ok_or_else(|| format!("a range's {k} is a decimal"))
    };
    let (low, high) = (bound("low")?, bound("high")?);
    if low.scaled >= high.scaled {
        return Err("a range's low is less than its high".into());
    }
    Ok(Range { low, high })
}

fn positive_decimal(v: &Value, what: &str) -> Result<Decimal, String> {
    v.as_str()
        .and_then(decimal::parse)
        .filter(|d| d.scaled > 0)
        .ok_or_else(|| format!("{what} is a decimal greater than zero"))
}

fn strings(v: &Value, what: &str) -> Result<Vec<String>, String> {
    v.as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|i| i.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| format!("{what} is an array of strings"))
}

/// A non-empty array of strings whose first is an absolute path and none holds a NUL.
fn argv(v: &Value) -> Result<Vec<String>, String> {
    let argv = strings(v, "argv")?;
    if argv.is_empty() || !syntax::absolute_path(&argv[0]) || argv.iter().any(|a| a.contains('\0'))
    {
        return Err(
            "argv is a non-empty array of strings, the first an absolute path, none holding NUL"
                .into(),
        );
    }
    Ok(argv)
}

fn distinct<'a>(names: impl Iterator<Item = &'a str>, what: &str) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for n in names {
        if !seen.insert(n) {
            return Err(format!("{what} are distinct; {n:?} repeats"));
        }
    }
    Ok(())
}
