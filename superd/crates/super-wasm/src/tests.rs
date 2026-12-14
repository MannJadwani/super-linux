use super::*;
use kernel::Kernel;
use serde_json::{json, Value};

#[test]
fn scale_500_workspaces_450_merges() {
    let mut k = Kernel::default();
    let original = (0..10)
        .map(|n| format!("old-{n}\nseparator-{n}\n"))
        .collect::<String>();
    k.load((0..50).map(|n| (n.to_string(), original.clone())).collect())
        .unwrap();
    for n in 0..500 {
        let id = n.to_string();
        k.spawn(&id).unwrap();
        dispatch(
            &mut k,
            &json!({"op":"file_edit","workspace":id,"path":(n%50).to_string(),
            "target":format!("old-{}",n/50),"replacement":format!("new-{}",n/50)}),
        )
        .unwrap();
    }
    assert_eq!(k.workspaces.len(), 500);
    let mut count = 0;
    for n in 0..500 {
        let result = k.commit(&n.to_string()).unwrap();
        assert_eq!(result["committed"], true, "{result}");
        count += result["auto_merged"].as_array().unwrap().len();
    }
    assert_eq!(count, 450);
    assert_eq!(k.base.len(), 50);
    for value in k.base.values() {
        assert_eq!(value.as_str(), original.replace("old", "new"))
    }
}

#[test]
fn conflict_is_atomic_and_preserves_overlay() {
    let mut k = Kernel::default();
    k.write(None, "x", Some("one\n".into())).unwrap();
    k.spawn("a").unwrap();
    k.spawn("b").unwrap();
    k.write(Some("a"), "x", Some("two\n".into())).unwrap();
    k.commit("a").unwrap();
    assert_eq!(k.read(Some("b"), "x").unwrap(), "one\n");
    k.write(Some("b"), "x", Some("three\n".into())).unwrap();
    k.write(Some("b"), "added", Some("extra".into())).unwrap();
    let epoch = k.epoch;
    let result = k.commit("b").unwrap();
    assert_eq!(result["committed"], false);
    assert_eq!(result["merged_files"], json!([]));
    assert_eq!(result["conflicts"][0]["path"], "x");
    assert_eq!(k.epoch, epoch);
    assert_eq!(k.read(None, "x").unwrap(), "two\n");
    assert!(!k.base.contains_key("added"));
    assert_eq!(k.read(Some("b"), "added").unwrap(), "extra");
    k.write(Some("b"), "x", None).unwrap();
    assert_eq!(
        k.commit("b").unwrap()["conflicts"][0]["reason"],
        "modify/delete"
    );
}

#[test]
fn trigram_overlay_and_reindex() {
    let mut k = Kernel::default();
    k.write(None, "old", Some("λambda\nλambda".into())).unwrap();
    assert!(k.status()["trigram_count"].as_u64().unwrap() > 0);
    assert!(k.search(None, "λam", true, 1).unwrap().truncated);
    k.spawn("w").unwrap();
    k.write(Some("w"), "old", None).unwrap();
    k.write(Some("w"), "new", Some("just λambda".into()))
        .unwrap();
    let hits = k.search(Some("w"), "λambda", true, 10).unwrap();
    assert_eq!(hits.matches.len(), 1);
    assert_eq!(hits.matches[0].path, "new");
    k.commit("w").unwrap();
    assert_eq!(
        k.search(None, "^just .+a$", false, 10)
            .unwrap()
            .matches
            .len(),
        1
    );
    k.write(None, "new", None).unwrap();
    assert_eq!(k.status()["trigram_count"], 0);
    assert!(k.search(None, "[", false, 1).is_err());
}

#[test]
fn symbol_ranges_and_replacements() {
    for (path, src, name, body, first, last) in [
        (
            "x.rs",
            "// λ\npub fn f() {\n let a = \"}\"; // }\n}\nfn g() {}",
            "f",
            "pub fn f() {\n let a = \"}\"; // }\n}",
            2,
            4,
        ),
        (
            "x.ts",
            "interface T {}\nexport const f = (x: T) => {\n return {x};\n};\n",
            "f",
            "export const f = (x: T) => {\n return {x};\n};",
            2,
            4,
        ),
        (
            "x.js",
            "class C {}\nfunction f() { return 1; }\n",
            "f",
            "function f() { return 1; }",
            2,
            2,
        ),
        (
            "x.py",
            "class A:\n    def f(self):\n        return 'λ'\n\n    def g(self): pass\n",
            "f",
            "def f(self):\n        return 'λ'",
            2,
            3,
        ),
    ] {
        let mut k = Kernel::default();
        k.write(None, path, Some(src.into())).unwrap();
        let read = dispatch(
            &mut k,
            &json!({"op":"read_symbol","path":path,"symbol":name}),
        )
        .unwrap();
        assert_eq!(read["content"], body);
        let s = &read["symbol"];
        assert_eq!(s["start_line"], first);
        assert_eq!(s["end_line"], last);
        assert_eq!(s["start_byte"], src.find(body).unwrap());
        assert_eq!(s["end_byte"], src.find(body).unwrap() + body.len());
        dispatch(
            &mut k,
            &json!({"op":"replace_symbol","path":path,"symbol":name,"replacement":"changed"}),
        )
        .unwrap();
        assert_eq!(k.read(None, path).unwrap(), src.replace(body, "changed"));
    }
    let rs = "struct A;\nenum B {}\ntrait C {}\nimpl A {}\n";
    assert_eq!(symbols::list_symbols("a.rs", rs).len(), 4);
}

#[test]
fn shell_commands() {
    let mut k = Kernel::default();
    k.write(None, "src/a", Some("one\ntwo\n".into())).unwrap();
    k.spawn("w").unwrap();
    for (cmd, expected) in [
        ("uname", "super-wasm"),
        ("help", "grep"),
        ("status", "base_files"),
        ("ls src", "src/a"),
        ("cat src/a", "one\ntwo"),
        ("head -n 1 src/a", "one\n"),
        ("tail -n 1 src/a", "two\n"),
        ("wc src/a", "2 2 8"),
        ("grep ^two", "src/a:2:two"),
        ("rg one", "src/a:1:one"),
        ("find /a", "src/a"),
        ("echo hello world", "hello world"),
        ("rm src/a", ""),
        ("diff", "src/a"),
    ] {
        let result = shell::run(&mut k, Some("w"), cmd);
        assert_eq!(result["exit_code"], 0, "{cmd}: {result}");
        assert!(
            result["stdout"].as_str().unwrap().contains(expected),
            "{cmd}: {result}"
        );
    }
    assert_eq!(shell::run(&mut k, Some("w"), "cat src/a")["exit_code"], 1);
    assert!(k.read(None, "src/a").is_ok());
}

#[test]
fn json_batch_roundtrip() {
    let call = |v: Value| serde_json::from_str::<Value>(&dispatch_json(&v.to_string())).unwrap();
    let result = call(json!({"op":"batch","ops":[
        {"op":"fs_load","files":{"a":"λ\nb\n"}},
        {"op":"ws_spawn","id":"w"},
        {"op":"file_read","workspace":"w","path":"a","start_line":2,"end_line":2},
        {"op":"file_write","workspace":"w","path":"x","content":"new"},
        {"op":"ws_list"},{"op":"fs_list","workspace":"w"},
        {"op":"file_delete","workspace":"w","path":"a"},
        {"op":"ws_diff","id":"w"},{"op":"ws_destroy","id":"w"},
        {"op":"invalid"},{"op":"fs_export"}
    ]}));
    let r = &result["data"];
    assert_eq!(r[2]["data"]["content"], "b");
    assert_eq!(r[4]["data"][0]["delta_files"], 1);
    assert_eq!(r[5]["data"], json!(["a", "x"]));
    assert_eq!(
        r[7]["data"],
        json!({"added":["x"],"deleted":["a"],"modified":[]})
    );
    assert_eq!(r[9]["status"], "error");
    assert_eq!(r[10]["data"]["files"], json!({"a":"λ\nb\n"}));
    assert_eq!(call(json!({"op":"status"}))["data"]["active_workspaces"], 0);
    assert!(dispatch_json("{").contains("error"));
}

#[test]
fn symbol_boundaries_with_multiline_parameters_and_string_arrows() {
    for (path, body) in [
        ("lib.py", "def f(\n    value,\n):\n    return value"),
        ("lib.js", "const f = () => 'hello'"),
    ] {
        let src = format!("{body}\n// next\n");
        let symbol = symbols::read_symbol(path, &src, "f").unwrap();
        assert_eq!(&src[symbol.start_byte..symbol.end_byte], body);
    }
}
