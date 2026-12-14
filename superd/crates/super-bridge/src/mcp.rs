use serde_json::{json, Value};
use std::{io, path::PathBuf};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::Mutex,
};

/// The daemon has no request IDs. Hold the connection for a whole exchange.
pub struct SuperdClient {
    path: PathBuf,
    connection: Mutex<Option<UnixStream>>,
}
impl SuperdClient {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            connection: Mutex::new(None),
        }
    }
    pub async fn request(&self, op: Value) -> io::Result<Value> {
        Ok(self.batch(&[op]).await?.remove(0))
    }
    pub async fn batch(&self, ops: &[Value]) -> io::Result<Vec<Value>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        let mut bytes = Vec::new();
        for op in ops {
            serde_json::to_writer(&mut bytes, op)?;
            bytes.push(b'\n');
        }
        let mut cached = self.connection.lock().await;
        // Take ownership so cancellation or a partial exchange discards this connection.
        // Reconnect only before any bytes were accepted, never replay a mutation.
        let (mut stream, sent) = match cached.take() {
            Some(mut old) => match old.write(&bytes).await {
                Ok(n) if n > 0 => (old, n),
                _ => (UnixStream::connect(&self.path).await?, 0),
            },
            None => (UnixStream::connect(&self.path).await?, 0),
        };
        let (reader, mut writer) = stream.split();
        let mut reader = BufReader::new(reader);
        // Drain responses concurrently, even for batches larger than the socket buffer.
        let read = async {
            let mut results = Vec::with_capacity(ops.len());
            for _ in ops {
                let mut line = String::new();
                if reader.read_line(&mut line).await? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "superd disconnected",
                    ));
                }
                results.push(serde_json::from_str::<Value>(&line)?);
            }
            Ok(results)
        };
        let (_, results) = tokio::try_join!(writer.write_all(&bytes[sent..]), read)?;
        *cached = Some(stream);
        Ok(results)
    }
}

struct Tool {
    name: &'static str,
    op: &'static str,
    description: &'static str,
    schema: Value,
}
fn catalog() -> Vec<Tool> {
    let mut tools = Vec::new();
    let mut add = |name, op, description, fields: &[(&str, &str)], optional: &[&str]| {
        let mut properties = json!({});
        let mut required = Vec::new();
        for &(key, kind) in fields {
            properties[key] = match kind {
                "argv" => json!({"type":"array","items":{"type":"string"},"minItems":1}),
                "ops" => {
                    json!({"type":"array","items":{"type":"object","required":["op"],"properties":{"op":{"type":"string"}}}})
                }
                "integer" => json!({"type":"integer","minimum":0}),
                _ => json!({"type":kind}),
            };
            if !optional.contains(&key) {
                required.push(key);
            }
        }
        tools.push(Tool{name,op,description,schema:json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})});
    };
    let name = ("name", "string");
    let ws = ("workspace", "string");
    let path = ("path", "string");
    let symbol = ("symbol", "string");
    let replacement = ("replacement", "string");
    add(
        "super_status",
        "status",
        "Get daemon status and resource pressure.",
        &[],
        &[],
    );
    add(
        "super_ws_create",
        "workspace_create",
        "Create a workspace from a source directory.",
        &[name, ("source", "string")],
        &[],
    );
    add(
        "super_ws_list",
        "workspace_list",
        "List workspaces.",
        &[],
        &[],
    );
    add(
        "super_ws_diff",
        "workspace_diff",
        "Show workspace changes.",
        &[name],
        &[],
    );
    add(
        "super_ws_commit",
        "workspace_commit",
        "Apply workspace changes to the source.",
        &[name],
        &[],
    );
    add(
        "super_ws_destroy",
        "workspace_destroy",
        "Remove a workspace.",
        &[name],
        &[],
    );
    add(
        "super_read",
        "file_read",
        "Read a workspace file or line range.",
        &[ws, path, ("start_line", "integer"), ("end_line", "integer")],
        &["start_line", "end_line"],
    );
    add(
        "super_edit",
        "file_edit",
        "Replace matching text in a workspace file.",
        &[ws, path, ("target", "string"), replacement],
        &[],
    );
    add(
        "super_search",
        "search",
        "Search a workspace by pattern.",
        &[ws, ("pattern", "string"), ("max_results", "integer")],
        &["max_results"],
    );
    add(
        "super_symbols",
        "symbols",
        "List symbols in a workspace file.",
        &[ws, path],
        &[],
    );
    add(
        "super_read_symbol",
        "read_symbol",
        "Read a named symbol.",
        &[ws, path, symbol],
        &[],
    );
    add(
        "super_replace_symbol",
        "replace_symbol",
        "Replace a named symbol.",
        &[ws, path, symbol, replacement],
        &[],
    );
    add(
        "super_exec",
        "exec",
        "Run an argument vector. Sandbox support depends on the daemon.",
        &[
            ws,
            ("command", "argv"),
            ("heavy", "boolean"),
            ("sandbox", "boolean"),
            ("timeout_secs", "integer"),
        ],
        &["heavy", "sandbox", "timeout_secs"],
    );
    add(
        "super_lsp_query",
        "lsp_query",
        "Send a language server request for a project root.",
        &[
            ("language", "string"),
            ("root", "string"),
            ("method", "string"),
            ("params", "object"),
        ],
        &[],
    );
    add(
        "super_batch",
        "",
        "Pipeline native superd operations with op fields. Results follow input order.",
        &[("ops", "ops")],
        &[],
    );
    tools
}

pub struct McpServer {
    client: SuperdClient,
    tools: Vec<Tool>,
}
fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
impl McpServer {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            client: SuperdClient::new(path),
            tools: catalog(),
        }
    }
    pub async fn handle(&self, msg: Value) -> Option<Value> {
        let id = msg["id"].clone();
        let Some(method) = msg["method"].as_str().filter(|_| msg["jsonrpc"] == "2.0") else {
            return Some(error(Value::Null, -32600, "Invalid Request"));
        };
        msg.get("id")?;
        let params = &msg["params"];
        let result = match method {
            "initialize" => {
                let version = params["protocolVersion"]
                    .as_str()
                    .filter(|v| {
                        matches!(
                            *v,
                            "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
                        )
                    })
                    .unwrap_or("2025-11-25");
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"superd-mcp","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" => {
                json!({"tools":self.tools.iter().map(|t|json!({"name":t.name,"description":t.description,"inputSchema":t.schema})).collect::<Vec<_>>()})
            }
            "tools/call" => {
                let Some(tool) = self.tools.iter().find(|t| params["name"] == t.name) else {
                    return Some(error(id, -32602, "Unknown tool"));
                };
                let mut args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let schema = &tool.schema;
                if !args.is_object()
                    || schema["required"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|k| args.get(k.as_str().unwrap()).is_none())
                    || args
                        .as_object()
                        .unwrap()
                        .keys()
                        .any(|k| schema["properties"].get(k).is_none())
                {
                    return Some(error(id, -32602, "Invalid tool arguments"));
                }
                let output = if tool.name == "super_batch" {
                    let Some(ops) = args["ops"]
                        .as_array()
                        .filter(|ops| ops.iter().all(|op| op["op"].is_string()))
                    else {
                        return Some(error(id, -32602, "Expected an array of superd operations"));
                    };
                    self.client.batch(ops).await.map(Value::Array)
                } else {
                    args["op"] = json!(tool.op);
                    self.client.request(args).await
                };
                let (text, failed) = match output {
                    Ok(v) => {
                        let failed = v["status"] == "error"
                            || v.as_array()
                                .is_some_and(|items| items.iter().any(|r| r["status"] == "error"));
                        (v.to_string(), failed)
                    }
                    Err(e) => (e.to_string(), true),
                };
                json!({"content":[{"type":"text","text":text}],"isError":failed})
            }
            _ => return Some(error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
    pub async fn run(
        &self,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
    ) -> io::Result<()> {
        let mut lines = BufReader::new(input).lines();
        while let Some(line) = lines.next_line().await? {
            let reply = match serde_json::from_str(&line) {
                Ok(msg) => self.handle(msg).await,
                Err(_) => Some(error(Value::Null, -32700, "Parse error")),
            };
            if let Some(reply) = reply {
                output.write_all(&serde_json::to_vec(&reply)?).await?;
                output.write_all(b"\n").await?;
                output.flush().await?;
            }
        }
        Ok(())
    }
}
