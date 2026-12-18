//! Release times (§5.6): when a ticket's decision reaches the agent (rule `gate.release`), and
//! what a ticket with no promote is at that time (rule `gate.lapse`).

use crate::clock;
use crate::decide::Outcome;
use crate::syntax;

/// A ticket's release time: the later of the time its submission was accepted and the release
/// time of the ticket before it, plus `seconds`. `None` when a time isn't one the clock writes,
/// or the result has no log form.
pub fn time(submitted: &str, previous: Option<&str>, seconds: u64) -> Option<String> {
    let s = clock::millis(submitted)?;
    let p = match previous {
        Some(p) => clock::millis(p)?,
        None => s,
    };
    let ms = i64::try_from(seconds).ok()?.checked_mul(1000)?;
    let out = clock::format_millis(s.max(p).checked_add(ms)?);
    syntax::log_time(&out).then_some(out)
}

/// Whether a ticket is released at `now`: the gate's time has reached its release time. Times of the
/// log's one form order as their text does.
pub fn released(now: &str, release: &str) -> bool {
    now >= release
}

/// What the agent sees of a ticket at `now`. `outcome` is what the ticket has: `None` while it
/// is undecided, a hold while it is held, a ruled ticket's ruling. Before the release time
/// every ticket is `pending`; from it on, a ticket is `promote` only with a promote.
pub fn status(now: &str, release: &str, outcome: Option<Outcome>) -> &'static str {
    if !released(now, release) {
        "pending"
    } else if outcome == Some(Outcome::Promote) {
        "promote"
    } else {
        "reject"
    }
}

/// How many promotes are released at `now`, given each promoted ticket's release time.
pub fn promotes<'a>(now: &str, releases: impl Iterator<Item = &'a str>) -> u64 {
    releases.filter(|r| released(now, r)).count() as u64
}
