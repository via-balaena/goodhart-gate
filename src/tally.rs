//! The budget (§5.4, rule `gate.budget`) and the counts (§5.5, rule `gate.count`).

/// The budget's answer for a submission arriving now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub accept: bool,
    pub total_left: u64,
    pub today_left: u64,
}

/// The policy's `budget`, as §5.4 reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub total: u64,
    pub per_day: u64,
    pub promotions: u64,
}

/// `in_epoch` is how many submissions the current epoch has accepted; `today` how many the
/// current UTC day has accepted, across all epochs; `promotes` how many of the current
/// epoch's promotes are released (rule `gate.release`), ruled ones included.
pub fn budget(limits: Limits, in_epoch: u64, today: u64, promotes: u64) -> Budget {
    let open = promotes < limits.promotions;
    let total_left = if open {
        limits.total.saturating_sub(in_epoch)
    } else {
        0
    };
    let today_left = total_left.min(limits.per_day.saturating_sub(today));
    Budget {
        accept: open && in_epoch < limits.total && today < limits.per_day,
        total_left,
        today_left,
    }
}

/// The UTC day of a time of `syntax::log_time`: its first ten characters, `YYYY-MM-DD`.
pub fn utc_day(time: &str) -> &str {
    time.get(..10).unwrap_or(time)
}

/// For each of an epoch's tickets, in ticket order, given whether each was promoted (a ruled
/// promote included): how many of the epoch's tickets are numbered n or less, and how many of
/// those are numbered after the epoch's last promoted ticket below n.
pub fn counts(promoted: &[bool]) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(promoted.len());
    let mut last_promote: Option<usize> = None;
    for (i, p) in promoted.iter().enumerate() {
        let since = match last_promote {
            Some(j) => i - j,
            None => i + 1,
        };
        out.push(((i + 1) as u64, since as u64));
        if *p {
            last_promote = Some(i);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_restart_after_each_promote_and_include_the_ticket_itself() {
        let c = counts(&[false, true, false, true, false]);
        assert_eq!(c, vec![(1, 1), (2, 2), (3, 1), (4, 2), (5, 1)]);
    }

    #[test]
    fn today_left_is_never_more_than_total_left() {
        let limits = |total, per_day| Limits {
            total,
            per_day,
            promotions: 1,
        };
        assert_eq!(
            budget(limits(5, 10), 4, 0, 0),
            Budget {
                accept: true,
                total_left: 1,
                today_left: 1
            }
        );
        assert!(!budget(limits(5, 2), 1, 2, 0).accept);
    }
}
