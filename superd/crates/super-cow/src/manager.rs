use crate::{
    backend::{self, CowBackend},
    conflict::{self, Changes, Manifest},
    CommitResult, ConflictInfo, WorkspaceDiff,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    os::unix::fs::symlink,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceMeta {
    pub name: String,
    pub source: PathBuf,
    pub root: PathBuf,
    pub created_unix: u64,
    pub backend: CowBackend,
    pub create_ms: u64,
    pub reflink_files: u64,
    pub copied_files: u64,
    generation: u128,
}

pub struct WorkspaceManager {
    state: PathBuf,
    cache: Mutex<HashMap<String, (u128, Arc<Manifest>)>>,
}

fn msg(e: io::Error) -> String {
    e.to_string()
}

fn checked(root: &Path, rel: &str, allow_leaf: bool) -> io::Result<PathBuf> {
    let mut path = root.to_owned();
    let mut parts = Path::new(rel).components().peekable();
    while let Some(part) = parts.next() {
        match part {
            Component::Normal(s) => path.push(s),
            Component::CurDir => continue,
            _ => return Err(io::Error::other("path traversal forbidden")),
        }
        if allow_leaf && parts.peek().is_none() {
            break;
        }
        match path.symlink_metadata() {
            Ok(m) if m.is_symlink() => {
                return Err(io::Error::other(format!(
                    "symlink traversal forbidden: {}",
                    path.display()
                )))
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(path)
}

pub fn resolve_safe_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    checked(root, rel, false).map_err(msg)
}

// Internal operations may read or replace a link itself, never follow it.
pub(crate) fn leaf(root: &Path, rel: &str) -> io::Result<PathBuf> {
    checked(root, rel, true)
}

fn lock(dir: &Path) -> io::Result<File> {
    let file = File::open(dir)?;
    file.lock()?;
    Ok(file)
}

fn install(from: &Path, to: &Path) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = to.parent().unwrap();
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".superd-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if from.symlink_metadata()?.is_symlink() {
        symlink(fs::read_link(from)?, &temp)?;
    } else {
        backend::clone_file(from, &temp)?;
    }
    fs::rename(&temp, to).inspect_err(|_| {
        let _ = fs::remove_file(temp);
    })
}

impl WorkspaceManager {
    pub fn new(state_dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(state_dir.join("workspaces"))?;
        fs::create_dir_all(state_dir.join("meta"))?;
        Ok(Self {
            state: state_dir.canonicalize()?,
            cache: Mutex::default(),
        })
    }

    pub fn resolve_safe_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
        resolve_safe_path(root, rel)
    }

    fn base(&self, name: &str) -> Result<PathBuf, String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err("expected 1–64 ASCII letters, digits, underscores or hyphens".into());
        }
        Ok(self.state.join("workspaces").join(name))
    }
    fn metadata(&self, name: &str) -> PathBuf {
        self.state.join("meta").join(format!("{name}.json"))
    }

    pub fn get(&self, name: &str) -> Result<WorkspaceMeta, String> {
        let base = self.base(name)?;
        let meta: WorkspaceMeta =
            serde_json::from_slice(&fs::read(self.metadata(name)).map_err(msg)?)
                .map_err(|e| e.to_string())?;
        if meta.name != name || meta.root != base.join(meta.backend.directory()) {
            return Err("invalid workspace metadata".into());
        }
        Ok(meta)
    }

    pub fn list(&self) -> Result<Vec<WorkspaceMeta>, String> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.state.join("meta")).map_err(msg)? {
            let file = entry.map_err(msg)?.file_name();
            if let Some(name) = file.to_str().and_then(|s| s.strip_suffix(".json")) {
                out.push(self.get(name)?);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// None probes snapshot, overlay, then parallel reflink. An explicit backend
    /// fails if unavailable. Overlay uses the live source as its lower layer.
    pub fn create(
        &self,
        name: &str,
        source: &Path,
        preferred: Option<CowBackend>,
    ) -> Result<WorkspaceMeta, String> {
        let started = Instant::now();
        let base = self.base(name)?;
        let source = source.canonicalize().map_err(msg)?;
        if !source.is_dir() {
            return Err("expected a source directory".into());
        }
        if self.state.starts_with(&source) && !self.state.starts_with(source.join(".superd")) {
            return Err("state inside source must be under .superd".into());
        }
        let _guard = File::open(&source).map_err(msg)?;
        _guard.lock_shared().map_err(msg)?;
        fs::create_dir(&base).map_err(msg)?;
        let mut selected = None;
        let result = (|| -> io::Result<WorkspaceMeta> {
            let (backend, stats) = CowBackend::create(&source, &base, preferred)?;
            selected = Some(backend);
            let root = base.join(backend.directory());
            let baseline = conflict::scan(&source)?;
            fs::write(base.join("baseline.json"), serde_json::to_vec(&baseline)?)?;
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let meta = WorkspaceMeta {
                name: name.into(),
                source,
                root,
                created_unix: time.as_secs(),
                generation: time.as_nanos(),
                backend,
                create_ms: started.elapsed().as_millis() as u64,
                reflink_files: stats.links,
                copied_files: stats.copies,
            };
            let tmp = base.join("meta.tmp");
            fs::write(&tmp, serde_json::to_vec(&meta)?)?;
            fs::rename(tmp, self.metadata(name))?;
            self.cache
                .lock()
                .unwrap()
                .insert(name.into(), (meta.generation, Arc::new(baseline)));
            Ok(meta)
        })();
        if result.is_err() {
            if let Some(b) = selected {
                b.release(&base.join(b.directory())).map_err(msg)?;
            }
            let merged = base.join("merged");
            if !merged.try_exists().map_err(msg)? || !backend::mounted(&merged).map_err(msg)? {
                fs::remove_dir_all(base).map_err(msg)?;
            }
        }
        result.map_err(msg)
    }

    fn inspect(&self, meta: &WorkspaceMeta) -> Result<(Arc<Manifest>, Changes), String> {
        let base = self.base(&meta.name)?;
        if !meta.root.symlink_metadata().map_err(msg)?.is_dir() {
            return Err("invalid workspace root".into());
        }
        let upper = (meta.backend == CowBackend::FuseOverlayFs).then(|| base.join("upper"));
        if upper.is_some() && !backend::mounted(&meta.root).map_err(msg)? {
            return Err("overlay is unmounted".into());
        }
        let mut cache = self.cache.lock().unwrap();
        let baseline = match cache.get(&meta.name) {
            Some((id, manifest)) if *id == meta.generation => manifest.clone(),
            _ => {
                let manifest: Arc<Manifest> = Arc::new(
                    serde_json::from_slice(&fs::read(base.join("baseline.json")).map_err(msg)?)
                        .map_err(|e| e.to_string())?,
                );
                cache.insert(meta.name.clone(), (meta.generation, manifest.clone()));
                manifest
            }
        };
        drop(cache);
        let changes = conflict::changes(&meta.root, upper.as_deref(), &baseline).map_err(msg)?;
        Ok((baseline, changes))
    }

    pub fn diff(&self, name: &str) -> Result<WorkspaceDiff, String> {
        let (before, writes) = self.inspect(&self.get(name)?)?;
        Ok(conflict::describe(name, &before, &writes))
    }
    pub fn check_conflicts(&self, name: &str) -> Result<Vec<ConflictInfo>, String> {
        let meta = self.get(name)?;
        let (before, writes) = self.inspect(&meta)?;
        conflict::conflicts(&meta.source, &before, &writes).map_err(msg)
    }

    /// Serialize cooperating writers across processes. Renames are atomic per
    /// file. An I/O error midway through a batch can leave earlier files applied.
    pub fn commit(&self, name: &str, force: bool) -> Result<CommitResult, String> {
        let meta = self.get(name)?;
        let _guard = lock(&meta.source).map_err(msg)?;
        let (before, writes) = self.inspect(&meta)?;
        let diff = conflict::describe(name, &before, &writes);
        let conflicts = conflict::conflicts(&meta.source, &before, &writes).map_err(msg)?;
        if !force && !conflicts.is_empty() {
            return Ok(CommitResult {
                committed: false,
                diff,
                conflicts,
            });
        }
        for (p, v) in writes {
            let to = leaf(&meta.source, &p).map_err(msg)?;
            if v.is_some() {
                install(&leaf(&meta.root, &p).map_err(msg)?, &to).map_err(msg)?;
            } else if let Err(e) = fs::remove_file(to) {
                if e.kind() != io::ErrorKind::NotFound {
                    return Err(msg(e));
                }
            }
        }
        Ok(CommitResult {
            committed: true,
            diff,
            conflicts,
        })
    }

    pub fn destroy(&self, name: &str) -> Result<(), String> {
        let meta = self.get(name)?;
        let _guard = match lock(&meta.source) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(msg(e)),
        };
        meta.backend.release(&meta.root).map_err(msg)?;
        fs::remove_dir_all(self.base(name)?).map_err(msg)?;
        fs::remove_file(self.metadata(name)).map_err(msg)?;
        self.cache.lock().unwrap().remove(name);
        Ok(())
    }
}
