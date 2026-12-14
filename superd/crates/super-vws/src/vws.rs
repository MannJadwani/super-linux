use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};
use super_index::{
    replace_symbol_in_source, CodeIndex, ReadResult, SearchMatch, SearchResult, SymbolInfo,
};

pub(crate) type Text = Option<Arc<String>>;
pub(crate) type Writes = BTreeMap<String, Text>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VwsMeta {
    pub id: String,
    pub base_epoch: u64,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct VwsDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct VwsPoolStats {
    pub active_workspaces: usize,
    pub epoch: u64,
    pub total_delta_files: usize,
    pub total_delta_bytes: usize,
    pub base_files: usize,
    pub base_bytes: usize,
}

pub struct VirtualWorkspace {
    id: String,
    pub(crate) base_epoch: u64,
    pub(crate) base_versions: HashMap<String, Text>,
    pub(crate) writes: Writes,
    pub(crate) reads: BTreeSet<String>,
}

#[derive(Clone)]
pub struct VirtualRepo(pub(crate) Arc<RwLock<State>>);

pub(crate) struct State {
    pub root: PathBuf,
    pub index: CodeIndex,
    pub base: HashMap<String, Arc<String>>,
    pub epoch: u64,
    pub workspaces: HashMap<String, Mutex<VirtualWorkspace>>,
    // CodeIndex has no in-memory insert. Evict changed paths and search
    // their current text directly until the next disk-backed index update.
    pub unindexed: BTreeSet<String>,
    pub dirty: BTreeSet<String>,
}

impl State {
    pub fn workspace(&self, id: &str) -> Result<&Mutex<VirtualWorkspace>, String> {
        self.workspaces
            .get(id)
            .ok_or_else(|| format!("unknown workspace '{id}'"))
    }
}

fn check(path: &str) -> Result<(), String> {
    if path.contains('\0')
        || path
            .split('/')
            .any(|p| matches!(p, "" | "." | ".." | ".git"))
    {
        return Err(format!("invalid workspace path '{path}'"));
    }
    Ok(())
}

impl VirtualWorkspace {
    fn get(&self, state: &State, path: &str) -> Result<Arc<String>, String> {
        self.writes
            .get(path)
            .cloned()
            .unwrap_or_else(|| state.base.get(path).cloned())
            .ok_or_else(|| format!("file not found: {path}"))
    }

    fn put(&mut self, state: &State, path: &str, value: Text) {
        self.base_versions
            .entry(path.into())
            .or_insert_with(|| state.base.get(path).cloned());
        self.writes.insert(path.into(), value);
    }
}

impl VirtualRepo {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, String> {
        let root = root.as_ref().canonicalize().map_err(|e| e.to_string())?;
        let index = CodeIndex::new(&root)?;
        // Match super-index's text policy, retaining exact line endings for diffy.
        let mut base = HashMap::new();
        for entry in WalkBuilder::new(&root)
            .hidden(false)
            .require_git(false)
            .filter_entry(|e| {
                e.depth() == 0
                    || !matches!(
                        e.file_name().to_str(),
                        Some(".git" | "target" | "node_modules")
                    )
            })
            .build()
            .flatten()
        {
            if !entry.file_type().is_some_and(|t| t.is_file())
                || !entry.metadata().is_ok_and(|m| m.len() <= 2 * 1024 * 1024)
            {
                continue;
            }
            let Some(path) = entry.path().strip_prefix(&root).unwrap().to_str() else {
                continue;
            };
            if let Ok(text) = fs::read_to_string(entry.path()) {
                if !text.contains('\0') {
                    base.insert(path.into(), Arc::new(text));
                }
            }
        }
        Ok(Self(Arc::new(RwLock::new(State {
            root,
            index,
            base,
            epoch: 0,
            workspaces: HashMap::new(),
            unindexed: BTreeSet::new(),
            dirty: BTreeSet::new(),
        }))))
    }

    pub fn spawn(&self, id: &str) -> Result<VwsMeta, String> {
        let mut state = self.0.write().unwrap();
        if id.is_empty() || state.workspaces.contains_key(id) {
            return Err(format!("empty or duplicate workspace '{id}'"));
        }
        let ws = VirtualWorkspace {
            id: id.into(),
            base_epoch: state.epoch,
            base_versions: HashMap::new(),
            writes: BTreeMap::new(),
            reads: BTreeSet::new(),
        };
        let meta = VwsMeta {
            id: ws.id.clone(),
            base_epoch: ws.base_epoch,
        };
        state.workspaces.insert(id.into(), Mutex::new(ws));
        Ok(meta)
    }

    fn with_file<T>(
        &self,
        id: &str,
        path: &str,
        f: impl FnOnce(&State, &mut VirtualWorkspace) -> Result<T, String>,
    ) -> Result<T, String> {
        check(path)?;
        let state = self.0.read().unwrap();
        let mut ws = state.workspace(id)?.lock().unwrap();
        f(&state, &mut ws)
    }

    pub fn read_lines(
        &self,
        id: &str,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<ReadResult, String> {
        let text = self.with_file(id, path, |s, w| {
            w.reads.insert(path.into());
            w.get(s, path)
        })?;
        let total_lines = text.lines().count();
        let start_line = start_line.unwrap_or(1).max(1);
        let end_line = end_line.unwrap_or(total_lines).min(total_lines);
        let content = text
            .lines()
            .skip(start_line - 1)
            .take(end_line.saturating_sub(start_line - 1))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ReadResult {
            path: path.into(),
            total_lines,
            start_line,
            end_line,
            content,
        })
    }

    pub fn edit(
        &self,
        id: &str,
        path: &str,
        target: &str,
        replacement: &str,
    ) -> Result<usize, String> {
        if target.is_empty() {
            return Err("empty target".into());
        }
        self.with_file(id, path, |s, w| {
            let source = w.get(s, path)?;
            let count = source.matches(target).count();
            if count == 0 {
                return Err(format!("target not found in '{path}'"));
            }
            w.put(s, path, Some(Arc::new(source.replace(target, replacement))));
            Ok(count)
        })
    }

    pub fn write_file(&self, id: &str, path: &str, content: String) -> Result<(), String> {
        self.with_file(id, path, |s, w| {
            w.put(s, path, Some(Arc::new(content)));
            Ok(())
        })
    }

    pub fn delete_file(&self, id: &str, path: &str) -> Result<(), String> {
        self.with_file(id, path, |s, w| {
            w.get(s, path)?;
            w.put(s, path, None);
            Ok(())
        })
    }

    pub fn replace_symbol(
        &self,
        id: &str,
        path: &str,
        symbol: &str,
        replacement: &str,
    ) -> Result<SymbolInfo, String> {
        self.with_file(id, path, |s, w| {
            let source = w.get(s, path)?;
            let (info, text) = replace_symbol_in_source(path, &source, symbol, replacement)?;
            w.put(s, path, Some(Arc::new(text)));
            Ok(info)
        })
    }

    pub fn search(
        &self,
        id: &str,
        pattern: &str,
        literal: bool,
        max_results: usize,
    ) -> Result<SearchResult, String> {
        let state = self.0.read().unwrap();
        let ws = state.workspace(id)?.lock().unwrap();
        let regex = if literal {
            None
        } else {
            Some(Regex::new(pattern).map_err(|e| e.to_string())?)
        };
        // Refill only when shadowed hits consumed the index's result budget.
        let mut limit = max_results.saturating_add(1);
        let mut result = loop {
            let mut r = if literal {
                state.index.search_literal(pattern, limit)
            } else {
                state.index.search_regex(pattern, limit)?
            };
            r.matches.retain(|m| !ws.writes.contains_key(&m.path));
            if !r.truncated || r.matches.len() > max_results {
                break r;
            }
            limit = limit.saturating_mul(2);
        };
        let files = state
            .unindexed
            .iter()
            .filter(|p| !ws.writes.contains_key(*p))
            .map(|p| (p, &state.base[p]))
            .chain(
                ws.writes
                    .iter()
                    .filter_map(|(p, t)| t.as_ref().map(|t| (p, t))),
            );
        'files: for (path, text) in files {
            for (i, line) in text.lines().enumerate() {
                if result.matches.len() > max_results {
                    break 'files;
                }
                if regex
                    .as_ref()
                    .map_or_else(|| line.contains(pattern), |r| r.is_match(line))
                {
                    result.matches.push(SearchMatch {
                        path: path.clone(),
                        line: i + 1,
                        text: line.into(),
                    });
                }
            }
        }
        result.truncated = result.matches.len() > max_results;
        result.matches.truncate(max_results);
        Ok(result)
    }

    pub fn diff(&self, id: &str) -> Result<VwsDiff, String> {
        let state = self.0.read().unwrap();
        let ws = state.workspace(id)?.lock().unwrap();
        let mut d = VwsDiff::default();
        for (path, ours) in &ws.writes {
            match (&ws.base_versions[path], ours) {
                (None, Some(_)) => d.added.push(path.clone()),
                (Some(_), None) => d.deleted.push(path.clone()),
                (Some(a), Some(b)) if a != b => d.modified.push(path.clone()),
                _ => {}
            }
        }
        Ok(d)
    }

    pub fn destroy(&self, id: &str) -> Result<(), String> {
        self.0
            .write()
            .unwrap()
            .workspaces
            .remove(id)
            .map(|_| ())
            .ok_or_else(|| format!("unknown workspace '{id}'"))
    }

    pub fn stats(&self) -> VwsPoolStats {
        let s = self.0.read().unwrap();
        let mut stats = VwsPoolStats {
            active_workspaces: s.workspaces.len(),
            epoch: s.epoch,
            base_files: s.base.len(),
            base_bytes: s.base.values().map(|t| t.len()).sum(),
            ..Default::default()
        };
        for ws in s.workspaces.values() {
            let ws = ws.lock().unwrap();
            stats.total_delta_files += ws.writes.len();
            stats.total_delta_bytes += ws.writes.values().flatten().map(|t| t.len()).sum::<usize>();
        }
        stats
    }
}
