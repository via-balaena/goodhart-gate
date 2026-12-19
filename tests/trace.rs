//! Every rule of the contract has a referent: a conformance vector in `vectors/`, or a test
//! that `tests/referents.json` names. And the crate's version is the contract's.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use goodhart_gate::json::{self, Value};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn read(rel: &str) -> String {
    fs::read_to_string(Path::new(ROOT).join(rel)).unwrap()
}

/// The `rule:gate.*` IDs of SPEC.md, in order.
fn rules() -> Vec<String> {
    let spec = read("SPEC.md");
    spec.split("`rule:")
        .skip(1)
        .map(|s| s.split('`').next().unwrap().to_owned())
        .collect()
}

fn vector_rules() -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for f in fs::read_dir(Path::new(ROOT).join("vectors")).unwrap() {
        let bytes = fs::read(f.unwrap().path()).unwrap();
        let doc = json::parse(&bytes).unwrap();
        for v in doc.get("vectors").unwrap().as_array().unwrap() {
            for r in v.get("rules").unwrap().as_array().unwrap() {
                *out.entry(r.as_str().unwrap().to_owned()).or_default() += 1;
            }
        }
    }
    out
}

fn referents() -> Vec<(String, Vec<String>)> {
    let v = json::parse(read("tests/referents.json").as_bytes()).unwrap();
    let Value::Object(members) = v else {
        panic!("referents.json is an object")
    };
    members
        .into_iter()
        .map(|(rule, tests)| {
            let tests = tests
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_str().unwrap().to_owned())
                .collect();
            (rule, tests)
        })
        .collect()
}

/// Whether `tests/<file>.rs` has `#[test]` on `fn <name>()`.
fn test_exists(referent: &str) -> bool {
    let Some((file, name)) = referent.split_once("::") else {
        return false;
    };
    let Ok(text) = fs::read_to_string(Path::new(ROOT).join(format!("tests/{file}.rs"))) else {
        return false;
    };
    let lines: Vec<&str> = text.lines().collect();
    lines
        .windows(2)
        .any(|w| w[0].trim() == "#[test]" && w[1].trim_start().starts_with(&format!("fn {name}()")))
        || lines.windows(3).any(|w| {
            w[0].trim() == "#[test]"
                && w[1].trim_start().starts_with("#[")
                && w[2].trim_start().starts_with(&format!("fn {name}()"))
        })
}

#[test]
fn every_rule_has_a_vector_or_a_named_test() {
    let rules = rules();
    let distinct: BTreeSet<&String> = rules.iter().collect();
    assert_eq!(distinct.len(), rules.len(), "a rule ID is defined twice");

    let vectors = vector_rules();
    for r in vectors.keys() {
        assert!(
            distinct.contains(r),
            "a vector names {r}, which SPEC.md doesn't define"
        );
    }
    let referents = referents();
    let mut named = BTreeSet::new();
    for (rule, tests) in &referents {
        assert!(
            distinct.contains(rule),
            "referents.json names {rule}, which SPEC.md doesn't define"
        );
        assert!(!tests.is_empty(), "{rule} has an empty list");
        for t in tests {
            assert!(test_exists(t), "{rule}: no test {t}");
        }
        named.insert(rule.clone());
    }
    let missing: Vec<&String> = rules
        .iter()
        .filter(|r| !vectors.contains_key(*r) && !named.contains(*r))
        .collect();
    assert!(missing.is_empty(), "rules with no referent: {missing:?}");
}

/// The test the check above relies on: a referent to a test that doesn't exist is caught.
#[test]
fn a_missing_test_is_caught() {
    assert!(test_exists("trace::a_missing_test_is_caught"));
    assert!(!test_exists("trace::no_such_test"));
    assert!(!test_exists("nofile::a_missing_test_is_caught"));
    assert!(!test_exists("trace::rules"), "a helper, not a test");
}

#[test]
fn the_crate_version_is_the_contracts() {
    let version = env!("CARGO_PKG_VERSION");
    let (major, rest) = version.split_once('.').unwrap();
    let minor = rest.split('.').next().unwrap();
    let short = format!("v{major}.{minor}");
    let spec = read("SPEC.md");
    assert!(
        spec.contains(&format!("**Status:** Draft {short} ")),
        "SPEC.md's status isn't {short}"
    );
    let changelog = spec.split("## 11. Changelog").nth(1).unwrap();
    let first = changelog.lines().find(|l| l.starts_with("**v")).unwrap();
    assert_eq!(first, format!("**{short}**"), "the changelog's first entry");
}

/// The README's status line names this crate's version and the newest release, which is no
/// later than this version, and its install command names that release's tag. Whether that
/// release is the newest one published is not checked here.
#[test]
fn the_readme_names_this_version() {
    let version = env!("CARGO_PKG_VERSION");
    let readme = read("README.md");
    assert!(
        readme.contains(&format!(", crate {version}. ")),
        "the status line"
    );
    let release = readme
        .split_once("The newest release is ")
        .and_then(|(_, rest)| rest.split_once(','))
        .expect("the status line names the newest release")
        .0;
    let numbers = |v: &str| -> Vec<u64> { v.split('.').map(|n| n.parse().unwrap()).collect() };
    assert_eq!(numbers(release).len(), 3, "{release}");
    assert!(numbers(release) <= numbers(version), "{release}");
    assert!(readme.contains(&format!("the tag `v{release}`")), "the tag");
    assert!(
        readme.contains(&format!("goodhart-gate --tag v{release}\n")),
        "the install command's tag"
    );
    assert!(
        readme.contains("\ncargo install --locked goodhart-gate\n"),
        "the install command from crates.io"
    );
}
