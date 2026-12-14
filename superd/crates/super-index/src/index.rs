use crate::{
    list_symbols,
    trigram::{FileId, Postings},
    SymbolInfo,
};
use ignore::WalkBuilder;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
};

const LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadResult {
    pub path: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexStats {
    pub indexed_files: usize,
    pub indexed_bytes: usize,
    pub trigram_count: usize,
}

struct IndexedFile {
    rel_path: String,
    content: String,
    line_offsets: Vec<usize>,
    symbols: OnceLock<Vec<SymbolInfo>>,
}

impl IndexedFile {
    fn new(path: &str, content: String) -> Self {
        let line_offsets = content
            .split_inclusive('\n')
            .scan(0, |offset, line| {
                let start = *offset;
                *offset += line.len();
                Some(start)
            })
            .collect();
        Self {
            rel_path: path.into(),
            content,
            line_offsets,
            symbols: OnceLock::new(),
        }
    }

    fn read(&self, start: Option<usize>, end: Option<usize>) -> ReadResult {
        let total = self.line_offsets.len();
        let start = start.unwrap_or(1).max(1);
        let end = end.unwrap_or(total).min(total);
        let content = if start > end {
            String::new()
        } else {
            let stop = self
                .line_offsets
                .get(end)
                .copied()
                .unwrap_or(self.content.len());
            self.content[self.line_offsets[start - 1]..stop]
                .lines()
                .collect::<Vec<_>>()
                .join("\n")
        };
        ReadResult {
            path: self.rel_path.clone(),
            total_lines: total,
            start_line: start,
            end_line: end,
            content,
        }
    }
}

#[derive(Default)]
struct State {
    files: Vec<Option<IndexedFile>>,
    ids: HashMap<String, FileId>,
    free: Vec<FileId>,
    postings: Postings,
    bytes: usize,
}

impl State {
    fn remove(&mut self, path: &str) {
        if let Some(id) = self.ids.remove(path) {
            let old = self.files[id as usize].take().unwrap();
            self.bytes -= old.content.len();
            self.postings.remove(id, &old.content);
            self.free.push(id);
        }
    }

    fn insert(&mut self, file: IndexedFile) {
        self.remove(&file.rel_path);
        let id = self.free.pop().unwrap_or_else(|| {
            self.files.push(None);
            (self.files.len() - 1) as FileId
        });
        self.bytes += file.content.len();
        self.postings.insert(id, &file.content);
        self.ids.insert(file.rel_path.clone(), id);
        self.files[id as usize] = Some(file);
    }
}

#[derive(Clone)]
pub struct CodeIndex {
    root: PathBuf,
    state: Arc<RwLock<State>>,
}

fn excluded(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".git" | "target" | "node_modules")
        )
    })
}

fn walk(root: &Path, focus: Option<PathBuf>) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(move |entry| {
            let p = entry.path();
            (entry.depth() == 0 || !excluded(Path::new(entry.file_name())))
                && focus
                    .as_ref()
                    .is_none_or(|f| f.starts_with(p) || p.starts_with(f))
        })
        .build()
}

fn load(path: &Path, rel: &str) -> std::io::Result<Option<IndexedFile>> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > LIMIT {
        return Ok(None);
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() > LIMIT as usize || data.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(data)
        .ok()
        .map(|content| IndexedFile::new(rel, content)))
}

fn scan(root: &Path, focus: Option<PathBuf>) -> impl Iterator<Item = IndexedFile> + '_ {
    walk(root, focus).flatten().filter_map(move |entry| {
        if !entry.file_type()?.is_file() {
            return None;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).ok()?.to_str()?;
        load(path, rel).ok()?
    })
}

impl CodeIndex {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, String> {
        let root = root.as_ref().canonicalize().map_err(|e| e.to_string())?;
        if !root.is_dir() {
            return Err("expected workspace directory".into());
        }
        let mut state = State::default();
        for file in scan(&root, None) {
            state.insert(file);
        }
        Ok(Self {
            root,
            state: Arc::new(RwLock::new(state)),
        })
    }

    pub fn build(root: impl AsRef<Path>) -> Result<Self, String> {
        Self::new(root)
    }

    pub fn stats(&self) -> IndexStats {
        let state = self.state.read().unwrap();
        IndexStats {
            indexed_files: state.ids.len(),
            indexed_bytes: state.bytes,
            trigram_count: state.postings.len(),
        }
    }

    /// Case-sensitive substring search, with one hit per matching line.
    pub fn search_literal(&self, query: &str, max_results: usize) -> SearchResult {
        self.search(
            |p| p.candidates(query.as_bytes()),
            |line| line.contains(query),
            max_results,
        )
    }

    pub fn search_regex(&self, pattern: &str, max_results: usize) -> Result<SearchResult, String> {
        let re = Regex::new(pattern).map_err(|e| format!("invalid regex: {e}"))?;
        Ok(self.search(
            |p| p.regex_candidates(pattern),
            |line| re.is_match(line),
            max_results,
        ))
    }

    fn search(
        &self,
        select: impl FnOnce(&Postings) -> Option<Vec<FileId>>,
        matches: impl Fn(&str) -> bool,
        limit: usize,
    ) -> SearchResult {
        let state = self.state.read().unwrap();
        let ids = select(&state.postings);
        let files: Box<dyn Iterator<Item = &IndexedFile> + '_> = match &ids {
            Some(ids) => Box::new(
                ids.iter()
                    .filter_map(|&id| state.files[id as usize].as_ref()),
            ),
            None => Box::new(state.files.iter().flatten()),
        };
        let mut result = SearchResult::default();
        for file in files {
            for (i, line) in file.content.lines().enumerate() {
                if !matches(line) {
                    continue;
                }
                if result.matches.len() == limit {
                    result.truncated = true;
                    return result;
                }
                result.matches.push(SearchMatch {
                    path: file.rel_path.clone(),
                    line: i + 1,
                    text: line.into(),
                });
            }
        }
        result
    }

    pub fn find_symbols(&self, name_query: &str, max_results: usize) -> Vec<SymbolInfo> {
        let state = self.state.read().unwrap();
        let query = name_query.to_lowercase();
        state
            .files
            .iter()
            .flatten()
            .flat_map(|f| {
                f.symbols
                    .get_or_init(|| list_symbols(&f.rel_path, &f.content).unwrap_or_default())
            })
            .filter(|s| s.name.to_lowercase().contains(&query))
            .take(max_results)
            .cloned()
            .collect()
    }

    pub fn read_lines(
        &self,
        rel_path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<ReadResult, String> {
        let state = self.state.read().unwrap();
        if let Some(&id) = state.ids.get(rel_path) {
            return Ok(state.files[id as usize]
                .as_ref()
                .unwrap()
                .read(start_line, end_line));
        }
        drop(state);
        if Path::new(rel_path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err("expected workspace-relative path".into());
        }
        let path = self
            .root
            .join(rel_path)
            .canonicalize()
            .map_err(|e| e.to_string())?;
        if !path.starts_with(&self.root) || !path.is_file() {
            return Err("expected workspace file".into());
        }
        let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
        Ok(IndexedFile::new(rel_path, content).read(start_line, end_line))
    }

    pub fn remove_file(&self, rel_path: &str) {
        self.state.write().unwrap().remove(rel_path);
    }

    /// Re-check ancestor ignore rules and evict files that are no longer indexable.
    pub fn upsert_file(&self, rel_path: &str) -> Result<(), String> {
        let rel = Path::new(rel_path);
        if rel_path.is_empty() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err("expected workspace-relative path".into());
        }
        let normalized: PathBuf = rel.components().collect();
        let rel_path = normalized.to_str().unwrap();
        let path = self.root.join(rel);
        if !excluded(rel)
            && walk(&self.root, Some(path.clone()))
                .flatten()
                .any(|e| e.path() == path && e.file_type().is_some_and(|t| t.is_file()))
        {
            if let Some(file) = load(&path, rel_path).map_err(|e| e.to_string())? {
                self.state.write().unwrap().insert(file);
                return Ok(());
            }
        }
        self.remove_file(rel_path);
        Ok(())
    }

    /// Keep the returned watcher alive for as long as updates are needed.
    pub fn start_watcher(self: Arc<Self>) -> Result<RecommendedWatcher, String> {
        let root = self.root.clone();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            for path in event.paths {
                let Ok(rel) = path.strip_prefix(&self.root) else {
                    continue;
                };
                if excluded(rel) {
                    continue;
                }
                let rules_changed = matches!(
                    path.file_name().and_then(|s| s.to_str()),
                    Some(".gitignore" | ".ignore")
                );
                if rules_changed || path.is_dir() || !path.exists() {
                    let subtree = if rules_changed {
                        rel.parent().unwrap_or(rel)
                    } else {
                        rel
                    };
                    let focus = self.root.join(subtree);
                    let files: Vec<_> = if focus.is_dir() {
                        scan(&self.root, Some(focus)).collect()
                    } else {
                        Vec::new()
                    };
                    let mut state = self.state.write().unwrap();
                    let removed: Vec<_> = state
                        .ids
                        .keys()
                        .filter(|p| Path::new(p).starts_with(subtree))
                        .cloned()
                        .collect();
                    for p in removed {
                        state.remove(&p);
                    }
                    for file in files {
                        state.insert(file);
                    }
                } else if let Some(rel) = rel.to_str() {
                    let _ = self.upsert_file(rel);
                }
            }
        })
        .map_err(|e| e.to_string())?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|e| e.to_string())?;
        Ok(watcher)
    }
}
