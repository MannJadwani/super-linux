use super::*;
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

struct Repo {
    dir: PathBuf,
    src: PathBuf,
    m: WorkspaceManager,
}
impl Repo {
    fn new(id: &str) -> Self {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("target/test-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src");
        fs::create_dir(&src).unwrap();
        let m = WorkspaceManager::new(dir.join("state")).unwrap();
        Self { dir, src, m }
    }
    fn create(&self, name: &str) -> PathBuf {
        self.m
            .create(name, &self.src, Some(CowBackend::ParallelReflink))
            .unwrap()
            .root
    }
    fn pair(&self) -> (PathBuf, PathBuf) {
        (self.create("agent-a"), self.create("agent-b"))
    }
}
impl Drop for Repo {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}
fn write(dir: &Path, name: &str, value: &str) {
    fs::write(dir.join(name), value).unwrap();
}
fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn disjoint_parallel_commits() {
    let r = Repo::new("disjoint");
    for f in ["a.rs", "b.rs"] {
        write(&r.src, f, "base");
    }
    let (a, b) = r.pair();
    write(&a, "a.rs", "A");
    write(&b, "b.rs", "B");
    std::thread::scope(|s| {
        for name in ["agent-a", "agent-b"] {
            let m = &r.m;
            s.spawn(move || {
                let result = m.commit(name, false).unwrap();
                assert!(result.committed);
                assert!(result.conflicts.is_empty());
            });
        }
    });
    assert_eq!(read(&r.src, "a.rs"), "A");
    assert_eq!(read(&r.src, "b.rs"), "B");
}

#[test]
fn conflict_rejects_entire_batch_then_force_overrides() {
    let r = Repo::new("overlap");
    write(&r.src, "shared.rs", "base");
    let (a, b) = r.pair();
    write(&a, "shared.rs", "A");
    write(&b, "shared.rs", "B");
    write(&b, "extra", "new");
    assert!(r.m.commit("agent-a", false).unwrap().committed);
    let expected = vec![ConflictInfo {
        path: "shared.rs".into(),
        reason: "source modified".into(),
    }];
    assert_eq!(r.m.check_conflicts("agent-b").unwrap(), expected);
    let result = r.m.commit("agent-b", false).unwrap();
    assert!(!result.committed);
    assert_eq!(result.conflicts, expected);
    assert_eq!(read(&r.src, "shared.rs"), "A");
    assert!(!r.src.join("extra").exists());
    assert!(r.m.commit("agent-b", true).unwrap().committed);
    assert_eq!(read(&r.src, "shared.rs"), "B");
    assert_eq!(read(&r.src, "extra"), "new");
}

#[test]
fn add_delete_and_identical_edits_survive_restart() {
    let r = Repo::new("restart");
    for p in ["gone", "same", "changed"] {
        write(&r.src, p, "original");
    }
    let (a, b) = r.pair();
    for dir in [&a, &b] {
        fs::remove_file(dir.join("gone")).unwrap();
        write(dir, "same", "equal");
    }
    write(&a, "new", "one");
    write(&b, "new", "two");
    fs::remove_file(a.join("changed")).unwrap();
    write(&b, "changed", "edit");
    r.m.commit("agent-a", false).unwrap();
    let m = WorkspaceManager::new(r.dir.join("state")).unwrap();
    assert_eq!(m.list().unwrap().len(), 2);
    let d = m.diff("agent-b").unwrap();
    assert_eq!(d.added, ["new"]);
    assert_eq!(d.deleted, ["gone"]);
    assert_eq!(d.modified, ["changed", "same"]);
    assert_eq!(
        m.check_conflicts("agent-b").unwrap(),
        [
            ConflictInfo {
                path: "changed".into(),
                reason: "source deleted".into()
            },
            ConflictInfo {
                path: "new".into(),
                reason: "source added".into()
            }
        ]
    );
    m.destroy("agent-a").unwrap();
    assert!(!a.exists());
    assert_eq!(m.list().unwrap().len(), 1);
}

#[test]
fn traversal_and_symlink_escape_rejected() {
    let r = Repo::new("paths");
    for p in ["../x", "/x", "a/../../bad"] {
        assert!(resolve_safe_path(&r.src, p).is_err());
    }
    assert!(r.m.get("../x").is_err());
    symlink("..", r.src.join("link")).unwrap();
    assert!(resolve_safe_path(&r.src, "link/x").is_err());
    let a = r.create("a");
    assert_eq!(fs::read_link(a.join("link")).unwrap(), Path::new(".."));
    fs::create_dir(a.join("sub")).unwrap();
    write(&a, "sub/x", "new");
    symlink("..", r.src.join("sub")).unwrap();
    assert!(r.m.commit("a", true).is_err());
    assert!(!r.dir.join("x").exists());
}

#[test]
fn speed_200_files_and_btrfs_reflinks() {
    let r = Repo::new("speed");
    for i in 0..200 {
        write(&r.src, &format!("{i}.rs"), &"x".repeat(8192));
    }
    fs::set_permissions(r.src.join("0.rs"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::create_dir(r.src.join(".superd")).unwrap();
    let start = Instant::now();
    let meta =
        r.m.create("fast", &r.src, Some(CowBackend::ParallelReflink))
            .unwrap();
    eprintln!(
        "200 files in {:?}, {} reflinks, {} copies",
        start.elapsed(),
        meta.reflink_files,
        meta.copied_files
    );
    assert_eq!(meta.reflink_files + meta.copied_files, 200);
    let mut stat = std::mem::MaybeUninit::uninit();
    let fd = fs::File::open(&r.src).unwrap();
    use std::os::fd::AsRawFd;
    // fstatfs initializes the structure on success.
    assert_eq!(
        unsafe { libc::fstatfs(fd.as_raw_fd(), stat.as_mut_ptr()) },
        0
    );
    if unsafe { stat.assume_init() }.f_type == libc::BTRFS_SUPER_MAGIC {
        assert_eq!(meta.reflink_files, 200);
    }
    assert!(!meta.root.join(".superd").exists());
    assert_eq!(
        meta.root
            .join("0.rs")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    write(&meta.root, "0.rs", "changed");
    assert_eq!(read(&r.src, "0.rs").len(), 8192);
    assert_eq!(r.m.diff("fast").unwrap().modified, ["0.rs"]);
}

#[test]
fn snapshot_lifecycle_when_available() {
    let r = Repo::new("snapshot");
    let src = r.dir.join("subvol");
    if !Command::new("btrfs")
        .args(["subvolume", "create"])
        .arg(&src)
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    write(&src, "file", "base");
    let meta = r.m.create("snap", &src, None).unwrap();
    assert_eq!(meta.backend, CowBackend::BtrfsSnapshot);
    write(&meta.root, "file", "snapshot");
    assert_eq!(read(&src, "file"), "base");
    r.m.destroy("snap").unwrap();
    assert!(!meta.root.exists());
}

#[test]
fn overlay_whiteouts_and_opaque_directories() {
    let r = Repo::new("overlay");
    fs::create_dir(r.src.join("old")).unwrap();
    write(&r.src, "old/a", "old");
    write(&r.src, "gone", "old");
    write(&r.src, "other", "old");
    let baseline = conflict::scan(&r.src).unwrap();
    let upper = r.dir.join("upper");
    let merged = r.dir.join("merged");
    for d in [&upper, &merged] {
        fs::create_dir_all(d.join("old")).unwrap();
        write(d, "new", "new");
    }
    write(&upper, ".wh.gone", "");
    write(&upper, "old/.wh..wh..opq", "");
    write(&merged, "other", "external edit");
    let changes = conflict::changes(&merged, Some(&upper), &baseline).unwrap();
    let diff = conflict::describe("demo", &baseline, &changes);
    assert_eq!(diff.added, ["new"]);
    assert_eq!(diff.deleted, ["gone", "old/a"]);
    assert!(diff.modified.is_empty());
}

#[test]
fn ignored_trees_and_removed_source_cleanup() {
    let r = Repo::new("ignore");
    let a = r.create("a");
    for dir in [".git", ".superd", "target", "node_modules"] {
        fs::create_dir(a.join(dir)).unwrap();
        write(&a.join(dir), "ignored", "content");
    }
    assert!(r.m.diff("a").unwrap().added.is_empty());
    fs::remove_dir(&r.src).unwrap();
    r.m.destroy("a").unwrap();
    assert!(!a.exists());
}
