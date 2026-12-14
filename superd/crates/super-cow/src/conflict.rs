use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::CString,
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    sync::{Mutex, OnceLock},
};

#[derive(Hash, PartialEq, Eq)]
struct StatKey {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
    mode: u32,
}

fn digest_cache() -> &'static Mutex<HashMap<StatKey, String>> {
    static CACHE: OnceLock<Mutex<HashMap<StatKey, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDigest {
    pub size: u64,
    pub hash: String,
    pub mode: u32,
}
pub(crate) type Manifest = BTreeMap<String, FileDigest>;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WorkspaceDiff {
    pub name: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictInfo {
    pub path: String,
    pub reason: String,
}

/// A rejected commit returns committed=false and the full conflict list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitResult {
    pub committed: bool,
    pub diff: WorkspaceDiff,
    pub conflicts: Vec<ConflictInfo>,
}

pub(crate) fn digest(path: &Path) -> io::Result<Option<FileDigest>> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if meta.is_symlink() {
        let mut h = blake3::Hasher::new();
        h.update(fs::read_link(path)?.as_os_str().as_bytes());
        return Ok(Some(FileDigest {
            size: meta.len(),
            hash: h.finalize().to_hex().to_string(),
            mode: meta.mode(),
        }));
    } else if !meta.is_file() {
        return Err(io::Error::other(format!(
            "expected file at {}",
            path.display()
        )));
    }

    // Cache large-file digests by inode+mtime+ctime+size so spawning N parallel CoW
    // workspaces doesn't re-hash unchanged multi-MB assets; small source files (<64 KiB)
    // always hash directly in microseconds to avoid any same-tick mtime ambiguity.
    let cache_key = (meta.len() >= 64 * 1024).then(|| StatKey {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
        mode: meta.mode(),
    });
    if let Some(ref key) = cache_key {
        if let Some(cached) = digest_cache().lock().unwrap().get(key).cloned() {
            return Ok(Some(FileDigest {
                size: meta.len(),
                hash: cached,
                mode: meta.mode(),
            }));
        }
    }

    let mut h = blake3::Hasher::new();
    h.update_reader(
        File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?,
    )?;
    let hash = h.finalize().to_hex().to_string();
    if let Some(key) = cache_key {
        digest_cache().lock().unwrap().insert(key, hash.clone());
    }
    Ok(Some(FileDigest {
        size: meta.len(),
        hash,
        mode: meta.mode(),
    }))
}

fn ignored(name: &str) -> bool {
    matches!(name, ".git" | ".superd" | "target" | "node_modules")
}

fn opaque(path: &Path) -> io::Result<bool> {
    let p = CString::new(path.as_os_str().as_bytes())?;
    for key in [
        c"user.fuseoverlayfs.opaque",
        c"user.overlay.opaque",
        c"trusted.overlay.opaque",
    ] {
        let mut buf = [0u8; 16];
        // lgetxattr never follows a symlink. The buffer lives through the call.
        let len = unsafe {
            libc::lgetxattr(p.as_ptr(), key.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
        };
        if len > 0 && buf[0] == b'y' {
            return Ok(true);
        }
        if len < 0 {
            let e = io::Error::last_os_error();
            if !matches!(
                e.raw_os_error(),
                Some(libc::ENODATA | libc::ENOTSUP | libc::EPERM)
            ) {
                return Err(e);
            }
        }
    }
    Ok(false)
}

fn descendants(base: &Manifest, dir: &str, out: &mut BTreeSet<String>) {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    out.extend(
        base.range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
            .map(|(p, _)| p.clone()),
    );
}

// On overlay, inspect only upper entries and expand whiteouted/opaque subtrees
// through a prefix range. Read final contents through the merged view.
fn walk(
    root: &Path,
    dir: &str,
    base: Option<&Manifest>,
    out: &mut BTreeSet<String>,
) -> io::Result<()> {
    let here = root.join(dir);
    if let Some(b) = base {
        if opaque(&here)? {
            descendants(b, dir, out);
        }
    }
    for entry in fs::read_dir(here)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("non UTF-8 filename"))?;
        if ignored(&name) {
            continue;
        }
        let kind = entry.file_type()?;
        let relative = |s: &str| {
            if dir.is_empty() {
                s.to_owned()
            } else {
                format!("{dir}/{s}")
            }
        };
        let path = relative(&name);
        if kind.is_dir() {
            walk(root, &path, base, out)?;
            continue;
        }
        if let Some(b) = base {
            if name == ".wh..wh..opq" {
                descendants(b, dir, out);
            }
            if let Some(target) = name.strip_prefix(".wh.") {
                if !matches!(target, "" | "." | "..") && !ignored(target) {
                    let rel = relative(target);
                    descendants(b, &rel, out);
                    out.insert(rel);
                }
            }
            descendants(b, &path, out);
        }
        if kind.is_file() || kind.is_symlink() || base.is_some() {
            out.insert(path);
        }
    }
    Ok(())
}

pub(crate) fn scan(root: &Path) -> io::Result<Manifest> {
    let mut paths = BTreeSet::new();
    walk(root, "", None, &mut paths)?;
    paths
        .into_par_iter()
        .map(|p| {
            let value = digest(&root.join(&p))?
                .ok_or_else(|| io::Error::other("file disappeared during scan"))?;
            Ok((p, value))
        })
        .collect()
}

pub(crate) type Changes = BTreeMap<String, Option<FileDigest>>;

pub(crate) fn changes(root: &Path, upper: Option<&Path>, base: &Manifest) -> io::Result<Changes> {
    let mut paths = BTreeSet::new();
    if let Some(dir) = upper {
        walk(dir, "", Some(base), &mut paths)?;
    } else {
        walk(root, "", None, &mut paths)?;
        paths.extend(base.keys().cloned());
    }
    let entries = paths
        .into_par_iter()
        .map(|p| {
            let file = crate::manager::leaf(root, &p)?;
            let now = digest(&file)?;
            Ok((p, now))
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(entries
        .into_iter()
        .filter(|(p, v)| base.get(p) != v.as_ref())
        .collect())
}

pub(crate) fn describe(name: &str, base: &Manifest, changes: &Changes) -> WorkspaceDiff {
    let mut diff = WorkspaceDiff {
        name: name.into(),
        ..Default::default()
    };
    for (p, v) in changes {
        if v.is_none() {
            diff.deleted.push(p.clone());
        } else if base.contains_key(p) {
            diff.modified.push(p.clone());
        } else {
            diff.added.push(p.clone());
        }
    }
    diff
}

pub(crate) fn conflicts(
    source: &Path,
    base: &Manifest,
    changes: &Changes,
) -> io::Result<Vec<ConflictInfo>> {
    let mut out = Vec::new();
    for (p, wanted) in changes {
        let current = digest(&crate::manager::leaf(source, p)?)?;
        let before = base.get(p);
        if current.as_ref() != before && &current != wanted {
            let reason = match (before, current) {
                (None, _) => "source added",
                (_, None) => "source deleted",
                _ => "source modified",
            };
            out.push(ConflictInfo {
                path: p.clone(),
                reason: reason.into(),
            });
        }
    }
    Ok(out)
}
