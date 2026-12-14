use crate::{materialize::apply, vws::Writes, VirtualRepo};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: String,
    pub reason: String,
    pub conflict_preview: String,
}
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MergeResult {
    pub committed: bool,
    pub epoch: u64,
    pub merged_files: Vec<String>,
    pub auto_merged: Vec<String>,
    pub conflicts: Vec<MergeConflict>,
}

impl VirtualRepo {
    /// A failed merge leaves the overlay intact. A successful commit keeps
    /// the workspace alive with an empty overlay at the new epoch.
    pub fn commit(&self, id: &str, flush_to_disk: bool) -> Result<MergeResult, String> {
        let mut s = self.0.write().unwrap();
        let ws = s.workspace(id)?.lock().unwrap();
        let mut result = MergeResult {
            epoch: s.epoch,
            ..Default::default()
        };
        let mut changes = Writes::new();
        let mut auto = Vec::new();
        for (path, ours) in &ws.writes {
            let ancestor = ws.base_versions[path].as_ref();
            let current = s.base.get(path);
            let mut conflict = |reason: &str, preview: &str| {
                result.conflicts.push(MergeConflict {
                    path: path.clone(),
                    reason: reason.into(),
                    conflict_preview: preview.chars().take(2048).collect(),
                });
            };
            let merged = match (ancestor, current, ours.as_ref()) {
                (a, c, o) if a == c => o.cloned(),
                (Some(a), Some(c), Some(o)) => match diffy::merge(a, c, o) {
                    Ok(text) => {
                        auto.push(path.clone());
                        Some(Arc::new(text))
                    }
                    Err(text) => {
                        let start = text.find("<<<<<<<").unwrap_or(0);
                        conflict("overlapping edits", &text[start..]);
                        continue;
                    }
                },
                (_, c, o) if c == o => c.cloned(),
                (a, c, o) if a == o => c.cloned(),
                (None, Some(_), Some(o)) => {
                    conflict("add/add", o);
                    continue;
                }
                _ => {
                    conflict("modify/delete", "");
                    continue;
                }
            };
            if merged.as_ref() != current || (flush_to_disk && s.dirty.contains(path)) {
                changes.insert(path.clone(), merged);
            }
        }
        drop(ws);
        if !result.conflicts.is_empty() {
            return Ok(result);
        }
        let epoch = s.epoch.checked_add(1).ok_or("epoch overflow")?;
        if flush_to_disk {
            apply(&s.root, &changes)?;
        }
        for (path, value) in changes {
            s.index.remove_file(&path);
            s.unindexed.remove(&path);
            if flush_to_disk {
                s.dirty.remove(&path);
            } else {
                s.dirty.insert(path.clone());
            }
            if let Some(text) = value {
                // Ignored or large files can be silently skipped by upsert.
                let before = s.index.stats().indexed_files;
                if !flush_to_disk
                    || s.index.upsert_file(&path).is_err()
                    || s.index.stats().indexed_files == before
                {
                    s.unindexed.insert(path.clone());
                }
                s.base.insert(path.clone(), text);
            } else {
                s.base.remove(&path);
            }
            result.merged_files.push(path);
        }
        s.epoch = epoch;
        let mut ws = s.workspace(id)?.lock().unwrap();
        ws.writes.clear();
        ws.base_versions.clear();
        ws.reads.clear();
        ws.base_epoch = epoch;
        result.epoch = epoch;
        result.auto_merged = auto;
        result.committed = true;
        Ok(result)
    }
}
