use crate::kernel::{Kernel, Result};
use serde_json::{json, Value};

pub fn run(k: &mut Kernel, ws: Option<&str>, command: &str) -> Value {
    match execute(k, ws, command.trim()) {
        Ok(stdout) => json!({"exit_code":0,"stdout":stdout,"stderr":""}),
        Err(stderr) => json!({"exit_code":1,"stdout":"","stderr":stderr}),
    }
}

fn execute(k: &mut Kernel, ws: Option<&str>, command: &str) -> Result<String> {
    if let Some(id) = ws {
        k.ws(id)?;
    }
    let (cmd, args) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let args = args.trim_start();
    let args = args
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| args.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(args);
    Ok(match cmd {
        "uname" => format!("super-wasm {} wasm32\n", env!("CARGO_PKG_VERSION")),
        "help" => "uname help status ls cat head tail wc rg grep find diff rm echo\n".into(),
        "status" => format!("{}\n", k.status()),
        "ls" | "find" => k
            .paths(ws, None)?
            .into_iter()
            .filter(|p| {
                if cmd == "ls" {
                    p.starts_with(args)
                } else {
                    p.contains(args)
                }
            })
            .map(|p| format!("{p}\n"))
            .collect(),
        "cat" => k.read(ws, args)?.into(),
        "head" | "tail" => {
            let (n, path) = if let Some(rest) = args.strip_prefix("-n ") {
                let (num, path) = rest
                    .trim_start()
                    .split_once(char::is_whitespace)
                    .ok_or("expected count and path")?;
                (
                    num.parse::<usize>().map_err(|_| "invalid count")?,
                    path.trim_start(),
                )
            } else {
                (10, args)
            };
            let src = k.read(ws, path)?;
            let lines = src.split_inclusive('\n');
            if cmd == "head" {
                lines.take(n).collect()
            } else {
                lines.skip(src.lines().count().saturating_sub(n)).collect()
            }
        }
        "wc" => {
            let src = k.read(ws, args)?;
            format!(
                "{} {} {} {args}\n",
                src.lines().count(),
                src.split_whitespace().count(),
                src.len()
            )
        }
        "rg" | "grep" => {
            if args.is_empty() {
                return Err("expected pattern".into());
            }
            k.search(ws, args, false, usize::MAX)?
                .matches
                .iter()
                .map(|m| format!("{}:{}:{}\n", m.path, m.line, m.text))
                .collect()
        }
        "diff" => format!("{}\n", k.diff(ws.ok_or("diff requires workspace")?)?),
        "rm" => {
            k.write(ws, args, None)?;
            String::new()
        }
        "echo" => format!("{args}\n"),
        _ => return Err(format!("unknown command: {cmd}")),
    })
}
