//! The small grammars of the contract. Each matches the whole string (rule `gate.full-match`).

/// `[a-z0-9][a-z0-9-]{0,62}` (rule `gate.trial-id`).
pub fn trial_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 63
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A relative path of rule `gate.path`: segments separated by `/`, none empty, `.` or `..`, so
/// no `/` at the start or the end.
pub fn relative_path(s: &str) -> bool {
    s.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Whether path P lies under entry Q (rule `gate.path`): P equals Q, or P starts with Q
/// followed by `/`. Byte for byte.
pub fn under(p: &str, q: &str) -> bool {
    p == q || (p.len() > q.len() && p.starts_with(q) && p.as_bytes()[q.len()] == b'/')
}

/// An absolute path: it starts with `/` and holds no NUL (rule `gate.policy-strict`, for
/// `argv`'s first).
pub fn absolute_path(s: &str) -> bool {
    s.starts_with('/') && !s.contains('\0')
}

/// A file a trial record names (rule `gate.trial-record`): `/` followed by a relative path of
/// rule `gate.path`, with no NUL. So no empty, `.` or `..` segment, and no `/` at the end.
pub fn file_path(s: &str) -> bool {
    s.strip_prefix('/')
        .is_some_and(|rest| relative_path(rest) && !rest.contains('\0'))
}

/// `[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z`, the one form of a log
/// entry's `time` (rule `gate.log-entry`). The form only: `chain::read_entry` also needs the date and the time of day to exist.
pub fn log_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 24
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'.',
            23 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
}

/// 64 lowercase hex digits.
pub fn sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `[A-Za-z_][A-Za-z0-9_]*`, an environment variable's name (rule `gate.policy-strict`).
pub fn env_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_lies_under_an_entry_only_at_a_segment_boundary() {
        assert!(under("data", "data"));
        assert!(under("data/x", "data"));
        assert!(!under("database/x", "data"));
        assert!(!under("dat", "data"));
    }

    #[test]
    fn relative_paths_have_no_empty_dot_or_dotdot_segment() {
        for good in ["a", "a/b", "a.b/c", "...", ".x"] {
            assert!(relative_path(good), "{good}");
        }
        for bad in ["", "/a", "a/", "a//b", "./a", "a/..", ".."] {
            assert!(!relative_path(bad), "{bad}");
        }
    }

    #[test]
    fn a_record_names_a_file_by_one_spelling() {
        for good in ["/a", "/a/b.bin", "/a/.x"] {
            assert!(file_path(good), "{good}");
        }
        for bad in ["", "/", "a/b", "/a//b", "/a/./b", "/a/../b", "/a/", "/a\0b"] {
            assert!(!file_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn trial_ids_match_the_whole_string() {
        assert!(trial_id("a"));
        assert!(trial_id(&"a".repeat(63)));
        for bad in ["", "-a", "A", "../x", "a\n", &"a".repeat(64)] {
            assert!(!trial_id(bad), "{bad:?}");
        }
    }
}
