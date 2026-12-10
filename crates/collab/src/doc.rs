//! The shared document: a project in its serialized form.

use filmcraft_project::Project;
use serde::Deserialize;
use serde_json::Value;

/// Top-level keys every replica keeps for itself. `next_id` is the replica's own id counter: each
/// one allocates in its own range (see [`site_base`]), so two people never create the same id.
pub const LOCAL_KEYS: &[&str] = &["next_id", "saved_media_paths"];

/// Ids a replica may allocate: `site_base(site)..site_base(site + 1)`.
pub const SITE_SHIFT: u32 = 32;

/// The first id of `site`'s range. Sites start at 1; the document's own ids stay below site 1's.
pub fn site_base(site: u32) -> u64 {
    u64::from(site) << SITE_SHIFT
}

pub fn to_doc(project: &Project) -> Result<Value, String> {
    serde_json::to_value(project).map_err(|e| e.to_string())
}

pub fn from_doc(doc: &Value) -> Result<Project, String> {
    Project::deserialize(doc).map_err(|e| e.to_string())
}

/// The structural rules a shared document keeps: no two items of a track overlap.
pub fn check(project: &Project) -> Result<(), String> {
    project.sequences().try_for_each(|item| item.as_sequence().map_or(Ok(()), |q| q.check().map_err(|e| format!("{}: {e}", item.name))))
}

/// `doc` reads as a project that passes [`check`].
pub fn check_doc(doc: &Value) -> Result<(), String> {
    check(&from_doc(doc)?)
}
