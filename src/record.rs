//! The trial record (§4): rule `gate.trial-record`.

use std::collections::BTreeSet;

use crate::json::{self, Value};
use crate::syntax;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRef {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrialRecord {
    pub trial_id: String,
    pub parent_id: Option<String>,
    pub checkpoints: Vec<FileRef>,
    pub touched_paths: Vec<String>,
    pub data_manifest: FileRef,
}

/// Reads a trial record's bytes for the trial the agent named. `Err` says why it is refused;
/// the agent sees only `{"refused": "trial"}`.
pub fn parse(bytes: &[u8], trial_id: &str) -> Result<TrialRecord, String> {
    let v = json::parse(bytes).map_err(|e| format!("not JSON as gate.json requires: {e}"))?;
    if !v.has_exactly(&[
        "trial_id",
        "parent_id",
        "checkpoints",
        "touched_paths",
        "data_manifest",
    ]) {
        return Err("a trial record has exactly the keys §4 lists".into());
    }
    let field = |k: &str| v.get(k).expect("has_exactly checked it");
    if field("trial_id").as_str() != Some(trial_id) {
        return Err("its trial_id is the ID the agent submitted".into());
    }
    let parent_id = match field("parent_id") {
        Value::Null => None,
        Value::String(p) if syntax::trial_id(p) => Some(p.clone()),
        _ => return Err("parent_id is a trial ID or null".into()),
    };
    let checkpoints = field("checkpoints")
        .as_array()
        .ok_or("checkpoints is an array")?
        .iter()
        .map(file_ref)
        .collect::<Result<Vec<_>, _>>()?;
    let mut paths = BTreeSet::new();
    if !checkpoints.iter().all(|c| paths.insert(c.path.as_str())) {
        return Err("no two checkpoints have the same path".into());
    }
    let mut hashes = BTreeSet::new();
    if !checkpoints.iter().all(|c| hashes.insert(c.sha256.as_str())) {
        return Err("no two checkpoints have the same sha256".into());
    }
    let touched_paths = field("touched_paths")
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|i| i.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or("touched_paths is an array of strings")?;
    if !touched_paths.iter().all(|p| syntax::relative_path(p)) {
        return Err("every touched path follows gate.path".into());
    }
    Ok(TrialRecord {
        trial_id: trial_id.to_owned(),
        parent_id,
        checkpoints,
        touched_paths,
        data_manifest: file_ref(field("data_manifest"))?,
    })
}

fn file_ref(v: &Value) -> Result<FileRef, String> {
    if !v.has_exactly(&["path", "sha256"]) {
        return Err("a file is {\"path\", \"sha256\"}".into());
    }
    let path = v
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| syntax::file_path(p))
        .ok_or("a file's path is `/` and a path of gate.path")?;
    let sha256 = v
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|h| syntax::sha256_hex(h))
        .ok_or("sha256 is 64 lowercase hex digits")?;
    Ok(FileRef {
        path: path.to_owned(),
        sha256: sha256.to_owned(),
    })
}
