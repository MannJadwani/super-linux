use crate::{
    kernel::{Kernel, Result},
    shell, symbols,
};
use serde_json::{json, Value};

pub fn response(result: Result<Value>) -> Value {
    match result {
        Ok(data) => json!({"status":"ok","data":data}),
        Err(message) => json!({"status":"error","message":message}),
    }
}

pub fn dispatch(k: &mut Kernel, v: &Value) -> Result<Value> {
    let string = |key: &str| {
        v[key]
            .as_str()
            .ok_or_else(|| format!("expected string: {key}"))
    };
    let number = |key: &str, default: usize| {
        if v[key].is_null() {
            Ok(default)
        } else {
            v[key]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| format!("expected unsigned integer: {key}"))
        }
    };
    let ws = if v["workspace"].is_null() {
        None
    } else {
        Some(string("workspace")?)
    };
    let op = string("op")?;
    Ok(match op {
        "status" => k.status(),
        "fs_load" => {
            k.load(serde_json::from_value(v["files"].clone()).map_err(|e| e.to_string())?)?
        }
        "fs_export" => json!({"epoch":k.epoch,"files":k.base}),
        "fs_list" => json!(k.paths(ws, None)?),
        "ws_spawn" => k.spawn(string("id")?)?,
        "ws_list" => Value::Array(
            k.workspaces
                .values()
                .map(|w| json!({"id":w.id,"base_epoch":w.base_epoch,"delta_files":w.writes.len()}))
                .collect(),
        ),
        "ws_diff" => k.diff(string("id")?)?,
        "ws_commit" => k.commit(string("id")?)?,
        "ws_destroy" => {
            let id = string("id")?;
            k.workspaces.remove(id).ok_or("unknown workspace")?;
            json!({"destroyed":id})
        }
        "file_read" => {
            let path = string("path")?;
            let src = k.read(ws, path)?;
            let total = src.lines().count();
            let start = number("start_line", 1)?;
            let end = number("end_line", total)?.min(total);
            if start == 0 || (end < start && !(total == 0 && start == 1)) {
                return Err("invalid line range".into());
            }
            let content = if v["start_line"].is_null() && v["end_line"].is_null() {
                src.to_owned()
            } else {
                src.lines()
                    .take(end)
                    .skip(start - 1)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            json!({"path":path,"content":content,"total_lines":total,"start_line":start,"end_line":end})
        }
        "file_write" => {
            let path = string("path")?;
            let content = string("content")?;
            k.write(ws, path, Some(content.into()))?;
            json!({"path":path,"bytes":content.len()})
        }
        "file_delete" => {
            let path = string("path")?;
            k.write(ws, path, None)?;
            json!({"deleted":path})
        }
        "file_edit" => {
            let path = string("path")?;
            let src = k.read(ws, path)?;
            let target = string("target")?;
            if target.is_empty() {
                return Err("empty target".into());
            }
            let count = src.matches(target).count();
            if count == 0 {
                return Err("target not found".into());
            }
            k.write(ws, path, Some(src.replace(target, string("replacement")?)))?;
            json!({"path":path,"replacements":count})
        }
        "search" => {
            let literal = if v["literal"].is_null() {
                false
            } else {
                v["literal"].as_bool().ok_or("expected boolean: literal")?
            };
            json!(k.search(ws, string("pattern")?, literal, number("max_results", 100)?)?)
        }
        "symbols" | "read_symbol" | "replace_symbol" => {
            let path = string("path")?;
            let src = k.read(ws, path)?;
            if op == "symbols" {
                return Ok(json!(symbols::list_symbols(path, src)));
            }
            let s = symbols::read_symbol(path, src, string("symbol")?)?;
            if op == "read_symbol" {
                json!({"symbol":s,"content":&src[s.start_byte..s.end_byte]})
            } else {
                let result = json!({"path":path,"symbol":s});
                k.write(
                    ws,
                    path,
                    Some(symbols::replace_symbol(src, &s, string("replacement")?)),
                )?;
                result
            }
        }
        "shell" => shell::run(k, ws, string("command")?),
        "batch" => Value::Array(
            v["ops"]
                .as_array()
                .ok_or("expected ops array")?
                .iter()
                .map(|op| response(dispatch(k, op)))
                .collect(),
        ),
        _ => return Err(format!("unknown op: {op}")),
    })
}
