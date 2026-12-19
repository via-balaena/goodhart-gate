//! The log's lines (§8): rules `gate.log-entry`, `gate.log-verify` and `gate.log-redact`.

use sha2::{Digest, Sha256};

use crate::json::{self, Value};
use crate::policy::hex;
use crate::syntax;

/// The kinds of entry (rule `gate.log-entry`).
pub const KINDS: [&str; 11] = [
    "register", "rotate", "pause", "resume", "call", "run", "outcome", "ruling", "rescore",
    "refusal", "restart",
];

/// `prev` of the entry with `seq` 0.
pub const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The SHA-256 of a line's bytes without its `\n`, lowercase hex.
pub fn line_hash(line: &[u8]) -> String {
    hex(&Sha256::digest(line))
}

/// An entry's line, ending in `\n`.
pub fn line(seq: u64, prev: &str, time: &str, kind: &str, body: Value) -> String {
    let entry = Value::obj([
        ("seq", Value::int(seq)),
        ("prev", Value::str(prev)),
        ("time", Value::str(time)),
        ("kind", Value::str(kind)),
        ("body", body),
    ]);
    entry.to_json() + "\n"
}

/// One entry as `verify` read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub seq: u64,
    pub time: String,
    pub kind: String,
    pub body: Value,
}

/// A log `verify` passed: its entries and its head, the hash of its last line with that line's
/// `seq`. An empty log has no head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub entries: Vec<Entry>,
    pub head: Option<(u64, String)>,
}

/// The first line that fails a check, counted from 1, and why: `no-newline` (a last line
/// with no `\n`), `entry` (not an entry of rule `gate.log-entry`), `seq`, `prev`, `time` (earlier
/// than the entry before it), `head` (the line a recorded head names has another hash), or
/// `short` (every line passes and the log ends before the line a recorded head names; the line
/// is the one after the log's last).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broken {
    pub line: usize,
    pub reason: &'static str,
}

/// `verify-log`'s checks of a log's bytes (rule `gate.log-verify`).
pub fn verify(bytes: &[u8]) -> Result<Verified, Broken> {
    verify_against(bytes, None)
}

/// `--head`'s value (rule `gate.log-verify`): a `seq` that is `0` or ASCII digits not starting
/// with `0`, at most `json::MAX_INTEGER`; a colon; and 64 lowercase hex digits.
pub fn recorded_head(text: &str) -> Option<(u64, String)> {
    let (seq, hash) = text.split_once(':')?;
    let seq = crate::json::integer(seq)?;
    crate::syntax::sha256_hex(hash).then(|| (seq, hash.to_owned()))
}

/// `verify`, and with a head recorded earlier, its `seq` and its hash, that the log's line
/// with that `seq` has that hash (rule `gate.log-verify`).
pub fn verify_against(bytes: &[u8], recorded: Option<(u64, &str)>) -> Result<Verified, Broken> {
    let mut entries = Vec::new();
    let mut prev = ZERO.to_owned();
    let mut last = String::new();
    let mut rest = bytes;
    let mut n = 0;
    while !rest.is_empty() {
        n += 1;
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            return Err(Broken {
                line: n,
                reason: "no-newline",
            });
        };
        let text = &rest[..end];
        rest = &rest[end + 1..];
        let entry = read_entry(text).ok_or(Broken {
            line: n,
            reason: "entry",
        })?;
        if entry.0.seq != (n - 1) as u64 {
            return Err(Broken {
                line: n,
                reason: "seq",
            });
        }
        if entry.1 != prev {
            return Err(Broken {
                line: n,
                reason: "prev",
            });
        }
        if entry.0.time < last {
            return Err(Broken {
                line: n,
                reason: "time",
            });
        }
        last.clone_from(&entry.0.time);
        prev = line_hash(text);
        if let Some((seq, hash)) = recorded
            && entry.0.seq == seq
            && prev != hash
        {
            return Err(Broken {
                line: n,
                reason: "head",
            });
        }
        entries.push(entry.0);
    }
    if let Some((seq, _)) = recorded
        && entries.len() as u64 <= seq
    {
        return Err(Broken {
            line: entries.len() + 1,
            reason: "short",
        });
    }
    let head = entries.last().map(|e| (e.seq, prev));
    Ok(Verified { entries, head })
}

/// A line that is an entry: a JSON object (rule `gate.json`) with exactly `seq`, an integer;
/// `prev`, 64 lowercase hex digits; `time`, of `syntax::log_time` and a time that exists; `kind`, one of `KINDS`; and
/// `body`, an object. Returns it with its `prev`.
pub fn read_entry(text: &[u8]) -> Option<(Entry, String)> {
    let v = json::parse(text).ok()?;
    if !v.has_exactly(&["seq", "prev", "time", "kind", "body"]) {
        return None;
    }
    let seq = v.get("seq")?.as_integer()?;
    let prev = v.get("prev")?.as_str().filter(|p| syntax::sha256_hex(p))?;
    let time = v
        .get("time")?
        .as_str()
        .filter(|t| syntax::log_time(t) && crate::clock::millis(t).is_some())?;
    let kind = v.get("kind")?.as_str().filter(|k| KINDS.contains(k))?;
    let body = v.get("body")?;
    body.as_object()?;
    Some((
        Entry {
            seq,
            time: time.to_owned(),
            kind: kind.to_owned(),
            body: body.clone(),
        },
        prev.to_owned(),
    ))
}

/// Replaces every occurrence of each variable's value with `<env:NAME>` (rule
/// `gate.log-redact`). One pass from the start: at each byte, the longest value that starts
/// there is replaced, the smaller name first among equal values. The replaced bytes run on to
/// the end of any value that starts inside them, and the pass goes on after them. Empty values
/// are skipped.
pub fn redact(bytes: &[u8], env: &[(String, String)]) -> Vec<u8> {
    redact_until(bytes, env, usize::MAX).0
}

/// `redact`, with no value that starts at or past `limit` replaced, and the pass stopped at the
/// first byte at or past it: a value that starts before it is replaced whole. Returns the output
/// and how many input bytes the pass read.
pub fn redact_until(bytes: &[u8], env: &[(String, String)], limit: usize) -> (Vec<u8>, usize) {
    let mut vars: Vec<&(String, String)> = env.iter().filter(|(_, v)| !v.is_empty()).collect();
    vars.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    // The longest value that starts at byte `at`, the smaller name first among equal values.
    let starting = |at: usize| {
        vars.iter()
            .find(|(_, v)| bytes[at..].starts_with(v.as_bytes()))
    };
    let mut out = Vec::with_capacity(bytes.len().min(limit));
    let mut i = 0;
    while i < bytes.len() && i < limit {
        match starting(i) {
            Some((name, value)) => {
                // The replaced bytes run on to the end of any value that starts inside them.
                let mut end = i + value.len();
                let mut j = i + 1;
                while j < end && j < limit {
                    if let Some((_, inner)) = starting(j) {
                        end = end.max(j + inner.len());
                    }
                    j += 1;
                }
                out.extend_from_slice(format!("<env:{name}>").as_bytes());
                i = end;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    (out, i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(n: u64) -> Vec<u8> {
        let mut out = String::new();
        let mut prev = ZERO.to_owned();
        for seq in 0..n {
            let l = line(
                seq,
                &prev,
                "2026-12-11T00:00:00.000Z",
                "pause",
                Value::obj([]),
            );
            prev = line_hash(l.trim_end_matches('\n').as_bytes());
            out.push_str(&l);
        }
        out.into_bytes()
    }

    #[test]
    fn a_written_chain_verifies_and_its_head_is_the_last_line() {
        let log = chain(3);
        let v = verify(&log).unwrap();
        assert_eq!(v.entries.len(), 3);
        let last = log[..log.len() - 1].rsplit(|b| *b == b'\n').next().unwrap();
        assert_eq!(v.head, Some((2, line_hash(last))));
        assert_eq!(verify(b"").unwrap().head, None);
    }

    /// Rule gate.log-verify: `short` names the line after the log's last, whatever `seq` the
    /// head gives, the largest a `u64` holds included.
    #[test]
    fn a_head_past_the_end_is_short_at_the_line_after_the_last() {
        for (lines, seq) in [(0, 0), (0, u64::MAX), (3, 3), (3, 1 << 32), (3, u64::MAX)] {
            assert_eq!(
                verify_against(&chain(lines), Some((seq, ZERO))).unwrap_err(),
                Broken {
                    line: lines as usize + 1,
                    reason: "short"
                },
                "{lines} {seq}"
            );
        }
    }

    /// Rule gate.log-verify: the whole hash of a recorded head is compared. Each of its 64
    /// digits, changed alone, is reported at the line the head names; unchanged, it passes.
    #[test]
    fn a_recorded_head_differing_in_any_one_digit_is_reported() {
        let log = chain(3);
        let lines: Vec<&[u8]> = log[..log.len() - 1].split(|b| *b == b'\n').collect();
        for (seq, line) in lines.iter().enumerate() {
            let hash = line_hash(line);
            assert!(verify_against(&log, Some((seq as u64, &hash))).is_ok());
            for at in 0..64 {
                let mut digits = hash.clone().into_bytes();
                digits[at] = if digits[at] == b'0' { b'1' } else { b'0' };
                let other = String::from_utf8(digits).unwrap();
                assert_eq!(
                    verify_against(&log, Some((seq as u64, &other))).unwrap_err(),
                    Broken {
                        line: seq + 1,
                        reason: "head"
                    },
                    "line {} digit {at}",
                    seq + 1
                );
            }
        }
    }

    /// Rule gate.log-verify: an edited, removed or moved line is caught when the lines after it
    /// are left as they were.
    #[test]
    fn an_edited_removed_or_moved_line_breaks_the_chain() {
        let log = String::from_utf8(chain(3)).unwrap();
        let lines: Vec<&str> = log.split_inclusive('\n').collect();
        let edited = log.replacen("pause", "resume", 1);
        assert_eq!(verify(edited.as_bytes()).unwrap_err().line, 2);
        let removed = [lines[0], lines[2]].concat();
        assert_eq!(verify(removed.as_bytes()).unwrap_err().reason, "seq");
        let moved = [lines[1], lines[0], lines[2]].concat();
        assert_eq!(verify(moved.as_bytes()).unwrap_err().line, 1);
        let unterminated = &log[..log.len() - 1];
        assert_eq!(
            verify(unterminated.as_bytes()).unwrap_err(),
            Broken {
                line: 3,
                reason: "no-newline"
            }
        );
    }

    #[test]
    fn redaction_takes_the_longest_value_at_each_byte() {
        let env = vec![
            ("A".to_owned(), "ab".to_owned()),
            ("B".to_owned(), "abc".to_owned()),
            ("C".to_owned(), String::new()),
        ];
        assert_eq!(redact(b"xabcab", &env), b"x<env:B><env:A>".to_vec());
    }
}
