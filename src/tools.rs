//! The agent's four tools (§6): their fixed descriptions and input schemas (rules
//! `gate.agent-surface`, `gate.descriptions`), the checks of their inputs, and the order of
//! `submit_trial`'s refusals (rule `gate.refusals`).

use std::collections::BTreeSet;

use crate::json::{self, Value};
use crate::record::{self, TrialRecord};
use crate::syntax;
use crate::tally::Budget;

/// Each tool's name, description and input schema, exactly as §6 gives them.
pub const TOOLS: [(&str, &str, &str); 4] = [
    (
        "submit_trial",
        "Submit a trained trial for evaluation on held-out data. Returns a ticket, or a refusal. Each accepted submission uses one evaluation from your budget.",
        r#"{"type":"object","properties":{"trial_id":{"type":"string"}},"required":["trial_id"],"additionalProperties":false}"#,
    ),
    (
        "get_decision",
        "The decision on a ticket: pending, promote or reject. Once a ticket is decided, it also gives the best result as it stood after that decision, rounded.",
        r#"{"type":"object","properties":{"ticket":{"type":"integer"}},"required":["ticket"],"additionalProperties":false}"#,
    ),
    (
        "get_budget",
        "How many evaluations you have left, in total and today (UTC).",
        r#"{"type":"object","additionalProperties":false}"#,
    ),
    (
        "get_history",
        "Every ticket so far, in order, with its decision.",
        r#"{"type":"object","additionalProperties":false}"#,
    ),
];

/// The largest trial record read; a larger one is refused (`{"refused": "trial"}`).
pub const MAX_RECORD: usize = 1 << 20;

pub fn refused(reason: &str) -> Value {
    Value::obj([("refused", Value::str(reason))])
}

/// What `submit_trial` does with a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Submit {
    Refused(&'static str),
    Accepted {
        record: TrialRecord,
        record_bytes: Vec<u8>,
    },
}

/// The facts about the gate that `submit_trial`'s refusals read.
pub struct SubmitContext<'a> {
    /// An epoch is registered, the gate isn't paused, and `gate.policy-unchanged` holds.
    pub available: bool,
    /// The trial IDs the current epoch has accepted.
    pub accepted: &'a BTreeSet<String>,
    pub seeds: u32,
    pub budget: Budget,
    /// The token (§2). A record that holds it is refused. Empty: no such check.
    pub token: &'a str,
}

/// Whether the record holds the token: in its bytes, or in a string of it as its escapes are
/// read (rule `gate.refusals`).
fn holds_token(bytes: &[u8], token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    bytes.windows(token.len()).any(|w| w == token.as_bytes())
        || json::parse(bytes).is_ok_and(|v| v.any_string(&|s| s.contains(token)))
}

/// §5.1's refusals, the first that applies (rule `gate.refusals`). `read_record` gives the
/// bytes of `<trials>/<trial_id>.json`, at least the first `MAX_RECORD` + 1 of them, or `None`
/// when there is no such file or it can't be read as one; it is called only with an ID that
/// follows `gate.trial-id`.
pub fn submit(
    ctx: &SubmitContext,
    arguments: &Value,
    read_record: impl FnOnce(&str) -> Option<Vec<u8>>,
) -> Submit {
    if !ctx.available {
        return Submit::Refused("unavailable");
    }
    let Some(trial_id) = arguments
        .has_exactly(&["trial_id"])
        .then(|| arguments.get("trial_id").and_then(Value::as_str))
        .flatten()
    else {
        return Submit::Refused("input");
    };
    if !syntax::trial_id(trial_id) || ctx.accepted.contains(trial_id) {
        return Submit::Refused("trial");
    }
    let Some(bytes) = read_record(trial_id) else {
        return Submit::Refused("trial");
    };
    if bytes.len() > MAX_RECORD || holds_token(&bytes, ctx.token) {
        return Submit::Refused("trial");
    }
    let Ok(record) = record::parse(&bytes, trial_id) else {
        return Submit::Refused("trial");
    };
    if record.checkpoints.len() != ctx.seeds as usize {
        return Submit::Refused("trial");
    }
    if !ctx.budget.accept {
        return Submit::Refused("budget");
    }
    Submit::Accepted {
        record,
        record_bytes: bytes,
    }
}

/// `get_decision`'s input: exactly `{"ticket": <integer>}`.
pub fn ticket_argument(arguments: &Value) -> Option<u64> {
    if !arguments.has_exactly(&["ticket"]) {
        return None;
    }
    arguments.get("ticket")?.as_integer()
}

/// `get_budget`'s and `get_history`'s input: exactly `{}`.
pub fn empty_argument(arguments: &Value) -> bool {
    arguments.has_exactly(&[])
}
