//! The clock the gate reads: UTC times in the one form of `syntax::log_time` (rule `gate.log-entry`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Now, as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn now() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970");
    format_millis(d.as_millis() as i64)
}

/// Milliseconds since 1970-01-01T00:00:00Z as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn format_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms.rem_euclid(1000)
    )
}

/// The milliseconds since 1970-01-01T00:00:00Z of a time of `syntax::log_time` whose date and
/// time of day exist, in the years 0001 to 9999. `None` for any other string.
pub fn millis(time: &str) -> Option<i64> {
    if !crate::syntax::log_time(time) {
        return None;
    }
    let num = |a: usize, b: usize| time[a..b].parse::<i64>().ok();
    let year = num(0, 4).filter(|y| *y >= 1)?;
    let days = days_from_civil(year, num(5, 7)?, num(8, 10)?);
    let secs = ((days * 24 + num(11, 13)?) * 60 + num(14, 16)?) * 60 + num(17, 19)?;
    let ms = secs * 1000 + num(20, 23)?;
    (format_millis(ms) == time).then_some(ms)
}

/// The count of days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`). A date that doesn't exist gives a day that `civil_from_days` doesn't
/// turn back into it.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Where a store reads the time. `Manual` is a clock that a test moves by hand.
#[derive(Clone, Debug)]
pub enum Clock {
    System,
    Manual(Arc<AtomicI64>),
}

impl Clock {
    /// A clock that stands at `time` until it is set.
    pub fn manual(time: &str) -> Clock {
        Clock::Manual(Arc::new(AtomicI64::new(
            millis(time).expect("a time of the log's form"),
        )))
    }

    pub fn now(&self) -> String {
        match self {
            Clock::System => now(),
            Clock::Manual(ms) => format_millis(ms.load(Ordering::SeqCst)),
        }
    }

    /// Sets a manual clock to `time`, earlier or later, as a system clock that someone set.
    pub fn step(&self, time: &str) {
        if let Clock::Manual(ms) = self {
            ms.store(
                millis(time).expect("a time of the log's form"),
                Ordering::SeqCst,
            );
        }
    }

    /// Moves a manual clock forward to `time`. It never moves back.
    pub fn set(&self, time: &str) {
        if let Clock::Manual(ms) = self {
            ms.fetch_max(
                millis(time).expect("a time of the log's form"),
                Ordering::SeqCst,
            );
        }
    }
}

static CLOCKS: Mutex<BTreeMap<PathBuf, Clock>> = Mutex::new(BTreeMap::new());

/// Gives the state directory `dir` the clock `clock`, for the stores opened on it from then
/// on in this process. The program never calls this; its tests do.
#[doc(hidden)]
pub fn install(dir: &Path, clock: Clock) {
    CLOCKS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(dir.to_owned(), clock);
}

/// The clock of the state directory `dir`: the system's, unless `install` gave it another.
pub fn of(dir: &Path) -> Clock {
    CLOCKS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(dir)
        .cloned()
        .unwrap_or(Clock::System)
}

/// The proleptic Gregorian date of a count of days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_instants() {
        assert_eq!(format_millis(0), "1970-01-01T00:00:00.000Z");
        // 2026-12-11T23:59:59.999Z and the next millisecond, from `date -u -r`.
        assert_eq!(format_millis(1_797_033_599_999), "2026-12-11T23:59:59.999Z");
        assert_eq!(format_millis(1_797_033_600_000), "2026-12-12T00:00:00.000Z");
        assert_eq!(format_millis(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    /// `millis` undoes `format_millis`, and refuses a date or a time of day that doesn't exist.
    #[test]
    fn millis_reads_what_format_millis_writes() {
        for ms in [
            0,
            1_797_033_599_999,
            1_797_033_600_000,
            951_782_400_000,
            253_402_300_799_999,
        ] {
            assert_eq!(millis(&format_millis(ms)), Some(ms));
        }
        for bad in [
            "2026-02-29T00:00:00.000Z",
            "2026-13-01T00:00:00.000Z",
            "2026-00-10T00:00:00.000Z",
            "2026-12-00T00:00:00.000Z",
            "2026-12-11T24:00:00.000Z",
            "2026-12-11T23:60:00.000Z",
            "2026-12-11T23:59:60.000Z",
            "2026-12-11 23:59:59.000Z",
            "0000-06-01T00:00:00.000Z",
        ] {
            assert_eq!(millis(bad), None, "{bad}");
        }
        assert_eq!(millis("2024-02-29T00:00:00.000Z"), Some(1_709_164_800_000));
    }

    /// A manual clock stands still, moves forward when set, and never moves back.
    #[test]
    fn a_manual_clock_moves_only_forward() {
        let c = Clock::manual("2026-12-11T00:00:00.000Z");
        assert_eq!(c.now(), "2026-12-11T00:00:00.000Z");
        c.set("2026-12-11T00:00:05.000Z");
        c.set("2026-12-11T00:00:01.000Z");
        assert_eq!(c.now(), "2026-12-11T00:00:05.000Z");
    }

    /// The clock writes only times that `verify-log` accepts.
    #[test]
    fn the_clock_writes_the_log_form() {
        assert!(crate::syntax::log_time(&now()));
        assert!(crate::syntax::log_time(&format_millis(0)));
    }
}
