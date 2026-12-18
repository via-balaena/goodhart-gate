//! Decimals and exact arithmetic (rules `gate.decimal`, `gate.exact`, `gate.better`,
//! `gate.worse`, `gate.round`, `gate.result-form`).
//!
//! Every decimal is held as an integer count of 10^-12, which `gate.decimal`'s twelve
//! fraction digits make exact. A mean over k seeds is held as a sum over k, so no division
//! happens until a mean is rounded or written. §3.1 says this fits in i128; the test
//! `the_largest_allowed_values_do_not_overflow` holds it in a debug build, where overflow
//! panics.

/// 10^12: one unit of the last fraction digit `gate.decimal` allows.
pub const SCALE: i128 = 1_000_000_000_000;

/// A decimal as written: its value in units of 10^-12, and how many digits followed the point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decimal {
    pub scaled: i128,
    pub digits: u32,
}

/// Parses `-?(0|[1-9][0-9]{0,11})(\.[0-9]{1,12})?`, the whole string, and refuses a `-`
/// whose value is zero (rule `gate.decimal`).
pub fn parse(text: &str) -> Option<Decimal> {
    parse_with(text, 12)
}

/// A result B as the gate writes it (rule `gate.result-form`): `gate.decimal`'s grammar with
/// up to 13 digits before the point. Returns its value in units of 10^-12.
pub fn parse_written(text: &str) -> Option<i128> {
    parse_with(text, 13).map(|d| d.scaled)
}

fn parse_with(text: &str, max_whole: usize) -> Option<Decimal> {
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, fraction) = match rest.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (rest, None),
    };
    let digits_only = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits_only(whole) || whole.len() > max_whole || (whole.len() > 1 && whole.starts_with('0'))
    {
        return None;
    }
    let mut scaled: i128 = whole.parse::<i128>().ok()? * SCALE;
    let mut digits = 0;
    if let Some(f) = fraction {
        if !digits_only(f) || f.len() > 12 {
            return None;
        }
        digits = f.len() as u32;
        scaled += f.parse::<i128>().ok()? * 10i128.pow(12 - digits);
    }
    if negative {
        if scaled == 0 {
            return None;
        }
        scaled = -scaled;
    }
    Some(Decimal { scaled, digits })
}

/// The better side of a metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Lower,
    Higher,
}

impl Direction {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "lower" => Some(Direction::Lower),
            "higher" => Some(Direction::Higher),
            _ => None,
        }
    }
}

/// A number written as a fraction over k: `num / k` units of 10^-12. Means, baselines and
/// single values all take this form, with k the policy's `seeds`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverK {
    pub num: i128,
    pub k: i128,
}

impl OverK {
    /// The mean of `values`, which must not be empty.
    pub fn mean(values: &[Decimal]) -> Self {
        OverK {
            num: values.iter().map(|v| v.scaled).sum(),
            k: values.len() as i128,
        }
    }

    /// A single scaled value, over k.
    pub fn of(scaled: i128, k: i128) -> Self {
        OverK { num: scaled * k, k }
    }

    /// The value as `p/q` in lowest terms, q > 0 (rule `gate.exact`). An integer is `p/1`.
    pub fn fraction(&self) -> String {
        fraction(self.num, self.k * SCALE)
    }
}

/// `p/q` in lowest terms with q > 0.
pub fn fraction(num: i128, den: i128) -> String {
    let g = gcd(num.abs(), den.abs()).max(1);
    let sign = if den < 0 { -1 } else { 1 };
    format!("{}/{}", sign * num / g, sign * den / g)
}

fn gcd(mut a: i128, mut b: i128) -> i128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Whether x is better than y by more than d (rule `gate.better`). All three are over the same
/// k.
pub fn better(direction: Direction, x: OverK, y: OverK, d: OverK) -> bool {
    debug_assert!(x.k == y.k && y.k == d.k);
    match direction {
        Direction::Lower => x.num < y.num - d.num,
        Direction::Higher => x.num > y.num + d.num,
    }
}

/// Whether x is worse than y by more than d (rule `gate.worse`).
pub fn worse(direction: Direction, x: OverK, y: OverK, d: OverK) -> bool {
    debug_assert!(x.k == y.k && y.k == d.k);
    match direction {
        Direction::Lower => x.num > y.num + d.num,
        Direction::Higher => x.num < y.num - d.num,
    }
}

/// The multiple of `margin` nearest to x, in units of 10^-12; a tie goes to the worse side,
/// the larger for `lower` and the smaller for `higher` (rule `gate.round`).
pub fn round(x: OverK, margin: Decimal, direction: Direction) -> i128 {
    let step = x.k * margin.scaled;
    let q = x.num.div_euclid(step);
    let r = x.num.rem_euclid(step);
    let n = match (2 * r).cmp(&step) {
        std::cmp::Ordering::Greater => q + 1,
        std::cmp::Ordering::Less => q,
        std::cmp::Ordering::Equal => match direction {
            Direction::Lower => q + 1,
            Direction::Higher => q,
        },
    };
    n * margin.scaled
}

/// A scaled value written with exactly `digits` digits after the point, and no point when
/// `digits` is 0 (rule `gate.result-form`). Zero has no sign. The value must be a multiple of
/// 10^(12 − digits).
pub fn write(scaled: i128, digits: u32) -> String {
    let unit = 10i128.pow(12 - digits);
    debug_assert_eq!(scaled % unit, 0);
    let n = scaled / unit;
    let sign = if n < 0 { "-" } else { "" };
    let n = n.abs();
    if digits == 0 {
        return format!("{sign}{n}");
    }
    let base = 10i128.pow(digits);
    format!(
        "{sign}{}.{:0width$}",
        n / base,
        n % base,
        width = digits as usize
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        parse(text).unwrap()
    }

    #[test]
    fn the_grammar_is_the_whole_string() {
        for good in ["0", "-1", "999999999999.999999999999", "1.50", "-0.5"] {
            assert!(parse(good).is_some(), "{good}");
        }
        for bad in [
            "",
            "-",
            "-0",
            "-0.000",
            "01",
            "1.",
            ".5",
            "1e3",
            "+1",
            " 1",
            "1 ",
            "1000000000000",
            "0.1234567890123",
            "1,5",
        ] {
            assert!(parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn rounding_ties_go_to_the_worse_side() {
        let eta = d("0.1");
        let x = OverK::mean(&[d("0.25")]);
        assert_eq!(write(round(x, eta, Direction::Lower), 1), "0.3");
        assert_eq!(write(round(x, eta, Direction::Higher), 1), "0.2");
        let neg = OverK::mean(&[d("-0.25")]);
        assert_eq!(write(round(neg, eta, Direction::Lower), 1), "-0.2");
        assert_eq!(write(round(neg, eta, Direction::Higher), 1), "-0.3");
    }

    /// §3.1: the largest allowed values, k = 1000 and the extreme margins, stay inside i128.
    #[test]
    fn the_largest_allowed_values_do_not_overflow() {
        let top = d("999999999999.999999999999");
        let bottom = d("-999999999999.999999999999");
        for values in [vec![top; 1000], vec![bottom; 1000]] {
            let mean = OverK::mean(&values);
            for margin in [d("0.000000000001"), top] {
                for direction in [Direction::Lower, Direction::Higher] {
                    let b = round(mean, margin, direction);
                    let b_k = OverK::of(b, 1000);
                    let eta = OverK::of(margin.scaled, 1000);
                    let ceiling = OverK::of(top.scaled, 1000);
                    let _ = better(direction, mean, b_k, eta);
                    let _ = better(direction, mean, b_k, ceiling);
                    let _ = worse(direction, mean, b_k, ceiling);
                    let _ = write(b, margin.digits);
                }
            }
        }
    }
}
