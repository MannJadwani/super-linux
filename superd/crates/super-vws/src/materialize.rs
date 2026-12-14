use crate::{vws::Writes, VirtualRepo};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use super_cow::{resolve_safe_path, WorkspaceManager};

static NEXT: AtomicU64 = AtomicU64::new(0);
fn unique() -> String {
    format!(
        "vws-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

pub struct MaterializedGuard<'a> {
    manager: &'a WorkspaceManager,
    name: String,
    root: PathBuf,
}
impl MaterializedGuard<'_> {
    pub fn path(&self) -> &Path {
        &self.root
    }
}
impl Drop for MaterializedGuard<'_> {
    fn drop(&mut self) {
        let _ = self.manager.destroy(&self.name);
    }
}

impl VirtualRepo {
    pub fn materialize<'a>(
        &self,
        id: &str,
        cow_mgr: &'a WorkspaceManager,
    ) -> Result<MaterializedGuard<'a>, String> {
        let s = self.0.read().unwrap();
        let mut writes = s.workspace(id)?.lock().unwrap().writes.clone();
        // A RAM-only commit is not present in a clone of the disk root.
        for p in &s.dirty {
            writes
                .entry(p.clone())
                .or_insert_with(|| s.base.get(p).cloned());
        }
        let name = unique();
        let root = cow_mgr.create(&name, &s.root, None)?.root;
        let guard = MaterializedGuard {
            manager: cow_mgr,
            name,
            root,
        };
        apply(guard.path(), &writes)?;
        Ok(guard)
    }
}

struct Staged {
    dest: PathBuf,
    dir: PathBuf,
    existed: bool,
    delete: bool,
}
impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Staged {
    fn prepare(dest: PathBuf, text: Option<&String>) -> io::Result<Self> {
        let parent = dest.parent().unwrap();
        fs::create_dir_all(parent)?;
        let existed = dest.try_exists()?;
        let dir = parent.join(format!(".{}", unique()));
        fs::create_dir(&dir)?;
        let file = Self {
            dest,
            dir,
            existed,
            delete: text.is_none(),
        };
        if existed {
            if !file.dest.symlink_metadata()?.is_file() {
                return Err(io::Error::other("expected regular file"));
            }
            fs::hard_link(&file.dest, file.dir.join("old"))?;
        }
        if let Some(text) = text {
            let new = file.dir.join("new");
            fs::write(&new, text)?;
            if existed {
                fs::set_permissions(new, file.dest.metadata()?.permissions())?;
            }
        }
        Ok(file)
    }
    fn install(&self) -> io::Result<()> {
        if self.delete {
            fs::remove_file(&self.dest)
        } else {
            fs::rename(self.dir.join("new"), &self.dest)
        }
    }
    fn rollback(&self) -> io::Result<()> {
        if self.existed {
            fs::rename(self.dir.join("old"), &self.dest)
        } else {
            fs::remove_file(&self.dest)
        }
    }
}

/// Stage before publishing. Each rename/unlink is atomic. External readers
/// can observe a multi-file commit in progress, unlike VirtualRepo readers.
pub(crate) fn apply(root: &Path, writes: &Writes) -> Result<(), String> {
    let mut staged = Vec::new();
    for (path, value) in writes {
        let dest = resolve_safe_path(root, path)?;
        if value.is_none() && !dest.try_exists().map_err(|e| e.to_string())? {
            continue;
        }
        staged.push(Staged::prepare(dest, value.as_deref()).map_err(|e| format!("{path}: {e}"))?);
    }
    for (i, file) in staged.iter().enumerate() {
        if let Err(e) = file.install() {
            let mut error = format!("{}: {e}", file.dest.display());
            for previous in staged[..i].iter_mut().rev() {
                if let Err(e) = previous.rollback() {
                    error.push_str(&format!(
                        ", rollback failed: {e}, backup in {}",
                        previous.dir.display()
                    ));
                    previous.dir = PathBuf::new();
                }
            }
            return Err(error);
        }
    }
    Ok(())
}
