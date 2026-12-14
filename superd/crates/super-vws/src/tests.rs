use super::*;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use super_cow::WorkspaceManager;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir_all(path.join("repo")).unwrap();
        Self(path)
    }
    fn root(&self) -> PathBuf {
        self.0.join("repo")
    }
    fn pair(&self) -> VirtualRepo {
        fs::write(
            self.root().join("auth.rs"),
            "fn top() {}\n// middle\nfn bottom() {}\n",
        )
        .unwrap();
        let r = VirtualRepo::new(self.root()).unwrap();
        for id in ["a", "b"] {
            r.spawn(id).unwrap();
        }
        r
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn read(r: &VirtualRepo, id: &str, path: &str) -> String {
    r.read_lines(id, path, None, None).unwrap().content
}

#[test]
fn scale_500() {
    let f = Fixture::new();
    let original = (0..10)
        .map(|n| format!("old-{n}\nseparator-{n}\n"))
        .collect::<String>();
    for i in 0..50 {
        fs::write(f.root().join(format!("{i}.rs")), &original).unwrap();
    }
    let r = VirtualRepo::new(f.root()).unwrap();
    assert_eq!(r.stats().base_files, 50);
    let ids: Vec<_> = (0..500).map(|i| i.to_string()).collect();
    let start = Instant::now();
    for id in &ids {
        r.spawn(id).unwrap();
    }
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(50), "{elapsed:?}");
    assert_eq!(r.stats().total_delta_files, 0);
    for (i, id) in ids.iter().enumerate() {
        r.edit(
            id,
            &format!("{}.rs", i % 50),
            &format!("old-{}", i / 50),
            &format!("new-{}", i / 50),
        )
        .unwrap();
    }
    let mut auto = 0;
    for id in &ids {
        let result = r.commit(id, false).unwrap();
        assert!(result.committed, "{result:?}");
        auto += result.auto_merged.len();
    }
    assert_eq!(auto, 450);
    for i in 0..50 {
        assert_eq!(
            read(&r, "0", &format!("{i}.rs")),
            original.replace("old", "new").trim_end()
        );
    }
    println!("500 spawns: {elapsed:?}, 500 commits, {auto} auto-merges, 50 files verified");
}

#[test]
fn same_file_merge() {
    let f = Fixture::new();
    let r = f.pair();
    r.edit("a", "auth.rs", "top", "first").unwrap();
    r.edit("b", "auth.rs", "bottom", "last").unwrap();
    assert!(r.commit("a", false).unwrap().auto_merged.is_empty());
    let b = r.commit("b", true).unwrap();
    assert_eq!(b.auto_merged, ["auth.rs"]);
    let expected = "fn first() {}\n// middle\nfn last() {}\n";
    assert_eq!(read(&r, "a", "auth.rs"), expected.trim_end());
    assert_eq!(
        fs::read_to_string(f.root().join("auth.rs")).unwrap(),
        expected
    );
    assert_eq!(r.search("a", "last", true, 1).unwrap().matches.len(), 1);
}

#[test]
fn conflict_is_transactional() {
    let f = Fixture::new();
    let r = f.pair();
    r.edit("a", "auth.rs", "top", "one").unwrap();
    r.edit("b", "auth.rs", "top", "two").unwrap();
    r.write_file("b", "another", "pending".into()).unwrap();
    r.commit("a", true).unwrap();
    let result = r.commit("b", true).unwrap();
    assert!(!result.committed);
    assert!(result.merged_files.is_empty() && result.auto_merged.is_empty());
    assert_eq!(result.epoch, 1);
    assert_eq!(result.conflicts[0].reason, "overlapping edits");
    assert!(result.conflicts[0].conflict_preview.contains("<<<<<<<"));
    assert!(read(&r, "a", "auth.rs").contains("one"));
    assert!(read(&r, "b", "auth.rs").contains("two"));
    assert!(r.read_lines("a", "another", None, None).is_err());
    assert!(!f.root().join("another").exists());
    assert!(fs::read_to_string(f.root().join("auth.rs"))
        .unwrap()
        .contains("one"));
}

#[test]
fn overlay_search() {
    let f = Fixture::new();
    let r = f.pair();
    r.replace_symbol("a", "auth.rs", "top", "fn fresh() {}")
        .unwrap();
    assert_eq!(r.search("a", "fr.sh", false, 1).unwrap().matches.len(), 1);
    assert!(r.search("a", "top", true, 1).unwrap().matches.is_empty());
    assert_eq!(r.search("b", "top", true, 1).unwrap().matches.len(), 1);
    assert!(r.search("a", "fn", true, 1).unwrap().truncated);
    r.commit("a", false).unwrap();
    assert_eq!(r.search("b", "fresh", true, 1).unwrap().matches.len(), 1);
    r.delete_file("b", "auth.rs").unwrap();
    assert!(r.search("b", "fresh", true, 1).unwrap().matches.is_empty());
    assert!(r.read_lines("b", "auth.rs", None, None).is_err());
}

#[test]
fn lazy_materialization() {
    let f = Fixture::new();
    let r = f.pair();
    let mgr = WorkspaceManager::new(f.0.join("cow")).unwrap();
    r.write_file("a", "shared", "ram".into()).unwrap();
    r.commit("a", false).unwrap();
    r.edit("b", "auth.rs", "top", "edited").unwrap();
    r.write_file("b", "src/new", "added".into()).unwrap();
    let guard = r.materialize("b", &mgr).unwrap();
    let path = guard.path().to_owned();
    assert_eq!(fs::read_to_string(path.join("shared")).unwrap(), "ram");
    assert_eq!(fs::read_to_string(path.join("src/new")).unwrap(), "added");
    assert!(fs::read_to_string(path.join("auth.rs"))
        .unwrap()
        .contains("edited"));
    assert!(fs::read_to_string(f.root().join("auth.rs"))
        .unwrap()
        .contains("top"));
    assert!(!f.root().join("src").exists());
    drop(guard);
    assert!(!path.exists());
    assert!(mgr.list().unwrap().is_empty());
    r.delete_file("b", "auth.rs").unwrap();
    let guard = r.materialize("b", &mgr).unwrap();
    assert!(!guard.path().join("auth.rs").exists());
}

#[test]
fn additions_and_deletions() {
    let f = Fixture::new();
    let r = f.pair();
    for id in ["a", "b"] {
        r.write_file(id, "same", "same".into()).unwrap();
    }
    r.commit("a", false).unwrap();
    assert!(r.commit("b", false).unwrap().committed);
    for id in ["a", "b"] {
        r.write_file(id, "new", id.into()).unwrap();
    }
    r.delete_file("a", "auth.rs").unwrap();
    r.edit("b", "auth.rs", "top", "changed").unwrap();
    assert_eq!(r.diff("a").unwrap().deleted, ["auth.rs"]);
    r.commit("a", true).unwrap();
    assert!(!f.root().join("auth.rs").exists());
    assert_eq!(r.commit("b", false).unwrap().conflicts.len(), 2);
    r.destroy("b").unwrap();
    assert_eq!(r.stats().active_workspaces, 1);
}

#[test]
fn traversal_and_failed_flush() {
    let f = Fixture::new();
    let r = f.pair();
    for p in ["../foo", "/tmp/file", "x/../foo", "a//b", "./auth.rs", ""] {
        assert!(r.write_file("a", p, String::new()).is_err());
        assert!(r.read_lines("a", p, None, None).is_err());
    }
    std::os::unix::fs::symlink(&f.0, f.root().join("link")).unwrap();
    r.edit("a", "auth.rs", "top", "other").unwrap();
    r.write_file("a", "link/file", "bad".into()).unwrap();
    assert!(r.commit("a", true).is_err());
    assert_eq!(r.stats().epoch, 0);
    assert!(!f.0.join("file").exists());
    assert!(fs::read_to_string(f.root().join("auth.rs"))
        .unwrap()
        .contains("top"));
}

#[test]
fn concurrent_first_writes_use_latest_base() {
    let f = Fixture::new();
    let r = f.pair();
    r.edit("a", "auth.rs", "top", "published").unwrap();
    r.commit("a", false).unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (id, target, replacement) in [("a", "bottom", "last"), ("b", "published", "first")] {
            let r = r.clone();
            let barrier = &barrier;
            scope.spawn(move || {
                let edited = r.edit(id, "auth.rs", target, replacement);
                barrier.wait();
                edited.unwrap();
                assert!(r.commit(id, false).unwrap().committed);
            });
        }
    });
    assert_eq!(
        read(&r, "a", "auth.rs"),
        "fn first() {}\n// middle\nfn last() {}"
    );
    assert_eq!(r.stats().epoch, 3);
}
