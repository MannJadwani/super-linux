use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, OnceLock},
};

pub type Result<T> = std::result::Result<T, String>;
type Version = Option<Arc<String>>;
pub static KERNEL: OnceLock<Mutex<Kernel>> = OnceLock::new();

#[derive(Default)]
pub struct Kernel {
    pub base: BTreeMap<String, Arc<String>>,
    pub epoch: u64,
    trigrams: HashMap<[u8; 3], Vec<u32>>,
    paths: Vec<String>,
    ids: HashMap<String, u32>,
    free_ids: Vec<u32>,
    pub workspaces: BTreeMap<String, VirtualWs>,
}

#[derive(Default)]
pub struct VirtualWs {
    pub id: String,
    pub base_epoch: u64,
    base_versions: HashMap<String, Version>,
    pub writes: BTreeMap<String, Version>,
}

#[derive(Serialize)]
pub struct Hit<'a> {
    pub path: &'a str,
    pub line: usize,
    pub text: &'a str,
}

#[derive(Serialize, Default)]
pub struct Search<'a> {
    pub matches: Vec<Hit<'a>>,
    pub truncated: bool,
}

fn grams(s: &str) -> impl Iterator<Item = [u8; 3]> + '_ {
    s.as_bytes().windows(3).map(|w| [w[0], w[1], w[2]])
}

impl Kernel {
    pub fn status(&self) -> Value {
        json!({"daemon":"super-wasm","version":env!("CARGO_PKG_VERSION"),"epoch":self.epoch,
            "base_files":self.base.len(),"base_bytes":self.base.values().map(|v|v.len()).sum::<usize>(),
            "active_workspaces":self.workspaces.len(),"trigram_count":self.trigrams.len()})
    }

    pub fn spawn(&mut self, id: &str) -> Result<Value> {
        if id.trim().is_empty() || self.workspaces.contains_key(id) {
            return Err("workspace id is empty or already in use".into());
        }
        self.workspaces.insert(
            id.into(),
            VirtualWs {
                id: id.into(),
                base_epoch: self.epoch,
                ..Default::default()
            },
        );
        Ok(json!({"id":id,"base_epoch":self.epoch}))
    }

    pub fn ws(&self, id: &str) -> Result<&VirtualWs> {
        self.workspaces
            .get(id)
            .ok_or_else(|| format!("unknown workspace: {id}"))
    }

    pub fn read(&self, ws: Option<&str>, path: &str) -> Result<&str> {
        let overlay = match ws {
            Some(id) => {
                let w = self.ws(id)?;
                w.writes.get(path).or_else(|| w.base_versions.get(path))
            }
            None => None,
        };
        overlay
            .map_or_else(|| self.base.get(path), Option::as_ref)
            .map(|s| s.as_str())
            .ok_or_else(|| format!("file not found: {path}"))
    }

    pub fn write(&mut self, ws: Option<&str>, path: &str, value: Option<String>) -> Result<()> {
        if path.is_empty() {
            return Err("empty path".into());
        }
        if value.is_none() {
            self.read(ws, path)?;
        }
        let value = value.map(Arc::new);
        if let Some(id) = ws {
            let w = self.workspaces.get_mut(id).ok_or("unknown workspace")?;
            let ancestor = w
                .base_versions
                .entry(path.into())
                .or_insert_with(|| self.base.get(path).cloned());
            if *ancestor == value {
                w.writes.remove(path);
            } else {
                w.writes.insert(path.into(), value);
            }
        } else {
            self.apply(path, value);
            self.epoch += 1;
        }
        Ok(())
    }

    pub fn load(&mut self, files: BTreeMap<String, String>) -> Result<Value> {
        if files.contains_key("") {
            return Err("empty path".into());
        }
        *self = Self {
            epoch: self.epoch + 1,
            ..Default::default()
        };
        for (path, text) in files {
            self.apply(&path, Some(Arc::new(text)));
        }
        Ok(self.status())
    }

    fn apply(&mut self, path: &str, value: Version) {
        let old = self.base.remove(path);
        // Pin the old version only when the shared base changes after spawn.
        for w in self.workspaces.values_mut() {
            w.base_versions
                .entry(path.into())
                .or_insert_with(|| old.clone());
        }
        if let Some(old) = old {
            let id = self.ids.remove(path).unwrap();
            self.free_ids.push(id);
            self.paths[id as usize].clear();
            for g in grams(&old) {
                if let Some(list) = self.trigrams.get_mut(&g) {
                    if let Ok(i) = list.binary_search(&id) {
                        list.remove(i);
                    }
                    if list.is_empty() {
                        self.trigrams.remove(&g);
                    }
                }
            }
        }
        if let Some(text) = value {
            let id = self.free_ids.pop().unwrap_or_else(|| {
                self.paths.push(String::new());
                (self.paths.len() - 1) as u32
            });
            self.paths[id as usize] = path.into();
            self.ids.insert(path.into(), id);
            for g in grams(&text) {
                let list = self.trigrams.entry(g).or_default();
                if let Err(i) = list.binary_search(&id) {
                    list.insert(i, id);
                }
            }
            self.base.insert(path.into(), text);
        }
    }

    pub fn diff(&self, id: &str) -> Result<Value> {
        let w = self.ws(id)?;
        let (mut added, mut modified, mut deleted) = (vec![], vec![], vec![]);
        for (p, v) in &w.writes {
            if v.is_none() {
                deleted.push(p)
            } else if w.base_versions[p].is_none() {
                added.push(p)
            } else {
                modified.push(p)
            }
        }
        Ok(json!({"added":added,"modified":modified,"deleted":deleted}))
    }

    pub fn commit(&mut self, id: &str) -> Result<Value> {
        let w = self.ws(id)?;
        let mut changes = BTreeMap::new();
        let mut auto = vec![];
        let mut conflicts = vec![];
        for (path, ours) in &w.writes {
            let ancestor = w.base_versions[path].as_ref();
            let current = self.base.get(path);
            if current == ours.as_ref() {
                continue;
            }
            let mut conflict = |reason: &str, preview: &str| {
                conflicts.push(json!({"path":path,"reason":reason,"conflict_preview":preview.chars().take(2048).collect::<String>()}));
            };
            let merged = match (ancestor, current, ours.as_ref()) {
                (a, c, _) if a == c => ours.clone(),
                (Some(a), Some(c), Some(o)) => match diffy::merge(a, c, o) {
                    Ok(s) => {
                        auto.push(path.clone());
                        Some(Arc::new(s))
                    }
                    Err(s) => {
                        conflict("overlapping edits", &s[s.find("<<<<<<<").unwrap_or(0)..]);
                        continue;
                    }
                },
                (None, Some(_), Some(o)) => {
                    conflict("add/add", o);
                    continue;
                }
                _ => {
                    conflict("modify/delete", "");
                    continue;
                }
            };
            changes.insert(path.clone(), merged);
        }
        let committed = conflicts.is_empty();
        if committed {
            for (p, v) in &changes {
                self.apply(p, v.clone());
            }
            self.epoch += 1;
            let w = self.workspaces.get_mut(id).unwrap();
            w.writes.clear();
            w.base_versions.clear();
            w.base_epoch = self.epoch;
        } else {
            changes.clear();
            auto.clear();
        }
        Ok(
            json!({"committed":committed,"epoch":self.epoch,"merged_files":changes.keys().collect::<Vec<_>>(),"auto_merged":auto,"conflicts":conflicts}),
        )
    }

    pub fn paths<'a>(
        &'a self,
        ws: Option<&str>,
        needle: Option<&str>,
    ) -> Result<BTreeSet<&'a str>> {
        let mut paths = BTreeSet::new();
        if let Some(s) = needle.filter(|s| s.len() >= 3) {
            // Start with the rarest posting list. Verify full matches in search.
            let rare = grams(s)
                .map(|g| self.trigrams.get(&g).map_or(&[][..], Vec::as_slice))
                .min_by_key(|list| list.len())
                .unwrap();
            paths.extend(rare.iter().map(|&i| self.paths[i as usize].as_str()));
        } else {
            paths.extend(self.base.keys().map(String::as_str));
        }
        if let Some(id) = ws {
            let w = self.ws(id)?;
            for (p, v) in w.base_versions.iter().chain(&w.writes) {
                if v.is_some() {
                    paths.insert(p);
                } else {
                    paths.remove(p.as_str());
                }
            }
        }
        Ok(paths)
    }

    pub fn search(
        &self,
        ws: Option<&str>,
        pattern: &str,
        literal: bool,
        max: usize,
    ) -> Result<Search<'_>> {
        let plain = literal
            || !pattern.contains([
                '.', '^', '$', '*', '+', '?', '(', ')', '[', ']', '{', '}', '|', '\\',
            ]);
        let re = if plain {
            None
        } else {
            Some(Regex::new(pattern).map_err(|e| e.to_string())?)
        };
        let mut result = Search::default();
        for path in self.paths(ws, plain.then_some(pattern))? {
            for (i, text) in self.read(ws, path)?.lines().enumerate() {
                if re
                    .as_ref()
                    .map_or_else(|| text.contains(pattern), |r| r.is_match(text))
                {
                    if result.matches.len() == max {
                        result.truncated = true;
                        return Ok(result);
                    }
                    result.matches.push(Hit {
                        path,
                        line: i + 1,
                        text,
                    });
                }
            }
        }
        Ok(result)
    }
}
