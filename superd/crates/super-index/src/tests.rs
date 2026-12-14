use super::*;
use std::{
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

struct Workspace(PathBuf);
impl Workspace {
    fn new(name: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("target/{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn write(&self, name: &str, text: impl AsRef<[u8]>) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn index(&self) -> CodeIndex {
        CodeIndex::new(&self.0).unwrap()
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn search_and_read_from_ram() {
    let w = Workspace::new("cache");
    w.write("a", "Alpha 123\r\nbeta\r\na\n");
    w.write("b", "alphabet\nωω\n");
    let idx = w.index();
    fs::remove_file(w.0.join("a")).unwrap();
    assert_eq!(
        idx.read_lines("a", Some(1), Some(2)).unwrap().content,
        "Alpha 123\nbeta"
    );
    assert_eq!(idx.search_literal("Alpha", 10).matches.len(), 1);
    assert_eq!(idx.search_literal("a", 10).matches.len(), 4);
    assert!(idx.search_literal("a", 2).truncated);
    assert!(!idx.search_literal("a", 4).truncated);
    assert!(idx.search_literal("beta", 0).truncated);
    assert!(idx.search_regex("[", 1).is_err());
    for (pat, count) in [
        (r"Alpha\s+\d+", 1),
        ("(?i)alpha", 2),
        (".*bet", 2),
        ("Alpha|beta", 2),
        ("alpha|a", 4),
        ("^(?:Alpha)?a$", 1),
        ("^..$", 1),
        (".*", 5),
        ("ωω", 1),
        ("be", 2),
    ] {
        assert_eq!(
            idx.search_regex(pat, 10).unwrap().matches.len(),
            count,
            "{pat}"
        );
    }
    let hit = serde_json::to_value(idx.search_literal("beta", 1)).unwrap();
    assert_eq!(hit["matches"][0]["line"], 2);
}

#[test]
fn filters_and_disk_fallback() {
    let w = Workspace::new("filters");
    w.write(".gitignore", "*.tmp\n");
    for path in [
        "target/a",
        "node_modules/b",
        ".git/c",
        "nested/target/d",
        "nested/x.tmp",
    ] {
        w.write(path, "hidden");
    }
    w.write("binary", b"hi\0there");
    w.write("invalid", [255]);
    w.write("large", vec![b'x'; 2 * 1024 * 1024 + 1]);
    let idx = w.index();
    idx.upsert_file("nested/x.tmp").unwrap();
    assert_eq!(idx.stats().indexed_files, 1);
    assert_eq!(
        idx.read_lines("nested/x.tmp", None, None).unwrap().content,
        "hidden"
    );
    assert!(idx.read_lines("../Cargo.toml", None, None).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(env!("CARGO_MANIFEST_DIR"), w.0.join("outside")).unwrap();
        assert!(idx.read_lines("outside/Cargo.toml", None, None).is_err());
    }
}

#[test]
fn incremental_postings_and_symbols() {
    let w = Workspace::new("incremental");
    w.write("src/a.rs", "fn old() {}");
    w.write("b.rs", "fn older() {}");
    let idx = w.index();
    assert_eq!(idx.find_symbols("OLD", 10).len(), 2);
    w.write("src/a.rs", "fn fresh() {}");
    idx.upsert_file("src/a.rs").unwrap();
    assert_eq!(idx.find_symbols("old", 10).len(), 1);
    assert_eq!(idx.search_literal("old", 10).matches.len(), 1);
    assert_eq!(idx.search_literal("fresh", 10).matches.len(), 1);
    idx.remove_file("b.rs");
    w.write("src/a.rs", b"\0");
    idx.upsert_file("src/a.rs").unwrap();
    assert_eq!(idx.stats().trigram_count, 0);
    assert_eq!(idx.stats().indexed_bytes, 0);
    w.write("new.py", "def hello(): pass");
    idx.upsert_file("new.py").unwrap();
    assert_eq!(idx.find_symbols("hello", 1)[0].path, "new.py");
}

#[test]
fn symbols_and_edits() {
    for (path, prefix, body, replacement, suffix) in [
        (
            "a.rs",
            "// λ\n",
            "fn run() {}",
            "fn done() {}",
            "\nstruct Z;",
        ),
        (
            "a.ts",
            "export ",
            "function run(): void {}",
            "function done() {}",
            "\nclass Z {}",
        ),
        (
            "a.py",
            "class Z:\n    ",
            "def run(self):\n        pass",
            "def done(self): pass",
            "\n",
        ),
        ("a.js", "", "function run() {}", "function done() {}", "\n"),
        (
            "a.jsx",
            "",
            "function run() { return <b/> }",
            "function done() {}",
            "\n",
        ),
        (
            "a.tsx",
            "const ",
            "run = () => <b/>",
            "done = () => <i/>",
            ";",
        ),
    ] {
        let source = format!("{prefix}{body}{suffix}");
        let (info, text) = read_symbol(path, &source, "run").unwrap();
        assert_eq!(text, body);
        assert_eq!(info.start_byte, prefix.len());
        assert_eq!(info.end_byte, prefix.len() + body.len());
        assert_eq!(info.start_line, prefix.matches('\n').count() + 1);
        assert_eq!(info.end_line, info.start_line + body.matches('\n').count());
        let (old, edited) = replace_symbol_in_source(path, &source, "run", replacement).unwrap();
        assert_eq!(old, info);
        assert_eq!(edited, format!("{prefix}{replacement}{suffix}"));
        assert!(list_symbols(path, &edited)
            .unwrap()
            .iter()
            .any(|s| s.name == "done"));
    }
}

#[test]
fn symbol_kinds() {
    for (path, source, kinds) in [
        (
            "a.rs",
            "struct A; trait T { fn f(); } impl T for A { fn f() {} } enum E {}",
            "struct trait method impl method enum",
        ),
        (
            "a.ts",
            "interface A { f(): void } class B { g() {} } enum E {}",
            "interface method class method enum",
        ),
        (
            "a.py",
            "class A:\n    def f(self): pass\ndef g(): pass",
            "class method function",
        ),
    ] {
        assert_eq!(
            list_symbols(path, source)
                .unwrap()
                .into_iter()
                .map(|s| s.kind)
                .collect::<Vec<_>>()
                .join(" "),
            kinds
        );
    }
}

#[test]
fn watcher_tracks_changes() {
    let w = Workspace::new("watch");
    let idx = Arc::new(w.index());
    let _watcher = idx.clone().start_watcher().unwrap();
    let wait_for = |count| {
        let start = Instant::now();
        while idx.search_literal("watched", 10).matches.len() != count {
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    w.write("file", "watched");
    wait_for(1);
    fs::remove_file(w.0.join("file")).unwrap();
    wait_for(0);
    w.write("nested/file", "watched");
    wait_for(1);
    w.write("nested/.gitignore", "file\n");
    wait_for(0);
    fs::remove_file(w.0.join("nested/.gitignore")).unwrap();
    wait_for(1);
    fs::rename(w.0.join("nested"), w.0.join("target")).unwrap();
    wait_for(0);
}

#[test]
fn indexed_search_budget() {
    let w = Workspace::new("budget");
    for i in 0..200 {
        w.write(
            &format!("file{i}.rs"),
            format!(
                "{}fn token_{i:04}() {{}}\n",
                "// ordinary source line\n".repeat(50)
            ),
        );
    }
    let idx = w.index();
    assert_eq!(idx.stats().indexed_files, 200);
    let start = Instant::now();
    for i in 0..50 {
        let hits = idx.search_literal(&format!("token_{i:04}"), 10);
        assert_eq!(hits.matches.len(), 1);
        assert_eq!(hits.matches[0].line, 51);
    }
    let elapsed = start.elapsed();
    println!("200 files, 50 indexed literal searches: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(50));
}
