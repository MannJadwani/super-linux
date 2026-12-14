use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::{mpsc, oneshot, OnceCell},
    time::timeout,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LspServerConfig {
    pub language: String,
    pub command: String,
    pub args: Vec<String>,
}
impl LspServerConfig {
    pub fn new(language: &str, command: &str, args: &[&str]) -> Self {
        Self {
            language: language.into(),
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
        }
    }
    pub fn rust() -> Self {
        Self::new("rust", "rust-analyzer", &[])
    }
    pub fn typescript() -> Self {
        Self::new("typescript", "typescript-language-server", &["--stdio"])
    }
    pub fn python() -> Self {
        Self::new("python", "pyright-langserver", &["--stdio"])
    }
}

#[derive(Debug, Serialize)]
pub struct LspServerStats {
    pub language: String,
    pub root: PathBuf,
    pub pid: Option<u32>,
    pub idle_ms: u128,
}
#[derive(Debug, Serialize)]
pub struct LspPoolStats {
    pub active_servers: usize,
    pub total_requests: u64,
    pub servers: Vec<LspServerStats>,
}

type Key = (String, PathBuf);
#[derive(Default)]
struct Entry {
    server: OnceCell<Server>,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
}
type Slot = Arc<Entry>;
#[derive(Default)]
struct State {
    configs: HashMap<String, LspServerConfig>,
    servers: HashMap<Key, Slot>,
    total: u64,
}
#[derive(Clone, Default)]
pub struct LspPool(Arc<Mutex<State>>);

impl LspPool {
    pub fn new() -> Self {
        Self::default()
    }
    /// Changes the command for future spawns. Existing servers stay warm.
    pub fn register(&self, config: LspServerConfig) {
        self.0
            .lock()
            .unwrap()
            .configs
            .insert(config.language.clone(), config);
    }
    async fn acquire(&self, language: &str, root: &Path) -> io::Result<Slot> {
        let root = tokio::fs::canonicalize(root).await?;
        let key = (language.to_owned(), root.clone());
        let (slot, config) = {
            let mut state = self.0.lock().unwrap();
            let config = match state.configs.get(language) {
                Some(c) => c.clone(),
                None => match language {
                    "rust" => LspServerConfig::rust(),
                    "typescript" => LspServerConfig::typescript(),
                    "python" => LspServerConfig::python(),
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "unregistered language",
                        ))
                    }
                },
            };
            let slot = state.servers.entry(key).or_default();
            if slot.server.get().is_some_and(Server::closed) {
                *slot = Slot::default();
            }
            (slot.clone(), config)
        };
        // One initializer per root. Other roots can start concurrently.
        slot.server
            .get_or_try_init(|| async {
                let _guard = slot.lifecycle.lock().await;
                Server::start(config, &root).await
            })
            .await?;
        Ok(slot)
    }
    pub async fn request(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        method: &str,
        params: Value,
    ) -> io::Result<Value> {
        let slot = self.acquire(language, root.as_ref()).await?;
        self.0.lock().unwrap().total += 1;
        let server = slot.server.get().unwrap();
        let result = server.call(method, params).await;
        *server.last_used.lock().unwrap() = Instant::now();
        result
    }
    async fn notify(
        &self,
        language: &str,
        root: &Path,
        method: &str,
        params: Value,
    ) -> io::Result<()> {
        let slot = self.acquire(language, root).await?;
        let server = slot.server.get().unwrap();
        server.notify(method, params).await?;
        *server.last_used.lock().unwrap() = Instant::now();
        Ok(())
    }
    /// Document URIs are LSP URIs. Positions are zero-based UTF-16 offsets.
    pub async fn hover(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        uri: &str,
        line: u32,
        character: u32,
    ) -> io::Result<Value> {
        self.request(
            language,
            root,
            "textDocument/hover",
            position(uri, line, character),
        )
        .await
    }
    pub async fn definition(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        uri: &str,
        line: u32,
        character: u32,
    ) -> io::Result<Value> {
        self.request(
            language,
            root,
            "textDocument/definition",
            position(uri, line, character),
        )
        .await
    }
    pub async fn references(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        uri: &str,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> io::Result<Value> {
        let mut p = position(uri, line, character);
        p["context"] = json!({"includeDeclaration":include_declaration});
        self.request(language, root, "textDocument/references", p)
            .await
    }
    pub async fn document_symbols(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        uri: &str,
    ) -> io::Result<Value> {
        self.request(
            language,
            root,
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":uri}}),
        )
        .await
    }
    pub async fn did_open(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        uri: &str,
        version: i32,
        text: &str,
    ) -> io::Result<()> {
        self.notify(
            language,
            root.as_ref(),
            "textDocument/didOpen",
            json!({"textDocument":{"uri":uri,"languageId":language,"version":version,"text":text}}),
        )
        .await
    }
    pub async fn did_change(
        &self,
        language: &str,
        root: impl AsRef<Path>,
        uri: &str,
        version: i32,
        text: &str,
    ) -> io::Result<()> {
        self.notify(
            language,
            root.as_ref(),
            "textDocument/didChange",
            json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]}),
        )
        .await
    }
    pub async fn stats(&self) -> LspPoolStats {
        let state = self.0.lock().unwrap();
        let servers: Vec<_> = state
            .servers
            .iter()
            .filter_map(|((language, root), slot)| {
                let s = slot.server.get().filter(|s| !s.closed())?;
                Some(LspServerStats {
                    language: language.clone(),
                    root: root.clone(),
                    pid: s.child.id(),
                    idle_ms: s.last_used.lock().unwrap().elapsed().as_millis(),
                })
            })
            .collect();
        LspPoolStats {
            active_servers: servers.len(),
            total_requests: state.total,
            servers,
        }
    }
    pub async fn reap_idle(&self, max_idle: Duration) -> usize {
        let mut removed = Vec::new();
        {
            let mut state = self.0.lock().unwrap();
            state.servers.retain(|key, slot| {
                // Every active caller owns a slot reference, including during startup.
                if Arc::strong_count(slot) == 1
                    && slot.server.get().is_none_or(|s| {
                        s.closed() || s.last_used.lock().unwrap().elapsed() >= max_idle
                    })
                {
                    let Ok(guard) = slot.lifecycle.clone().try_lock_owned() else {
                        return true;
                    };
                    let Some(server) = Arc::get_mut(slot).unwrap().server.take() else {
                        return false;
                    };
                    // A new initializer for this key must wait until exit.
                    removed.push((key.clone(), server, guard));
                    true
                } else {
                    true
                }
            });
        }
        let count = removed.len();
        let mut tasks = tokio::task::JoinSet::new();
        for (key, server, guard) in removed {
            tasks.spawn(async move {
                server.shutdown().await;
                (key, guard)
            });
        }
        while let Some(Ok((key, _guard))) = tasks.join_next().await {
            let mut state = self.0.lock().unwrap();
            if state
                .servers
                .get(&key)
                .is_some_and(|slot| Arc::strong_count(slot) == 1)
            {
                state.servers.remove(&key);
            }
        }
        count
    }
}

fn position(uri: &str, line: u32, character: u32) -> Value {
    json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}})
}
fn root_uri(root: &Path) -> String {
    use std::fmt::Write;
    let mut uri = String::from("file://");
    for &b in root.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            uri.push(b as char);
        } else {
            write!(uri, "%{b:02X}").unwrap();
        }
    }
    uri
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Value>>>;
struct Registration<'a>(&'a Pending, u64);
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}
struct Server {
    child: Child,
    outgoing: mpsc::Sender<Value>,
    pending: Arc<Pending>,
    next: AtomicU64,
    last_used: Mutex<Instant>,
    transport: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.transport.abort();
    }
}
fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "LSP disconnected")
}
impl Server {
    async fn start(config: LspServerConfig, root: &Path) -> io::Result<Self> {
        let mut child = Command::new(config.command)
            .args(config.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (outgoing, mut rx) = mpsc::channel::<Value>(128);
        let pending = Arc::new(Pending::default());
        let table = pending.clone();
        let replies = outgoing.clone();
        let transport = tokio::spawn(async move {
            let writer = async {
                while let Some(msg) = rx.recv().await {
                    let bytes = serde_json::to_vec(&msg)?;
                    stdin
                        .write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
                        .await?;
                    stdin.write_all(&bytes).await?;
                }
                io::Result::Ok(())
            };
            tokio::select! {
                _=writer=>{},
                _=read_messages(stdout,&table,replies)=>{},
            }
            rx.close();
            table.lock().unwrap().clear();
        });
        let s = Self {
            child,
            outgoing,
            pending,
            next: AtomicU64::new(1),
            last_used: Mutex::new(Instant::now()),
            transport,
        };
        s.call(
            "initialize",
            json!({"processId":std::process::id(),"rootUri":root_uri(root),"capabilities":{}}),
        )
        .await?;
        s.notify("initialized", json!({})).await?;
        Ok(s)
    }
    fn closed(&self) -> bool {
        self.outgoing.is_closed()
    }
    async fn notify(&self, method: &str, params: Value) -> io::Result<()> {
        self.outgoing
            .send(json!({"jsonrpc":"2.0","method":method,"params":params}))
            .await
            .map_err(|_| disconnected())
    }
    async fn call(&self, method: &str, params: Value) -> io::Result<Value> {
        let id = self.next.fetch_add(1, Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _registration = Registration(&self.pending, id);
        self.outgoing
            .send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await
            .map_err(|_| disconnected())?;
        let msg = timeout(Duration::from_secs(60), rx)
            .await?
            .map_err(|_| disconnected())?;
        if let Some(e) = msg.get("error") {
            return Err(io::Error::other(e.to_string()));
        }
        msg.get("result")
            .cloned()
            .ok_or_else(|| io::Error::other("missing LSP result"))
    }
    async fn shutdown(mut self) {
        let graceful = async {
            self.call("shutdown", Value::Null).await?;
            self.notify("exit", Value::Null).await?;
            self.child.wait().await
        };
        if !matches!(timeout(Duration::from_secs(2), graceful).await, Ok(Ok(_))) {
            let _ = self.child.kill().await;
        }
    }
}

async fn read_messages(
    stdout: ChildStdout,
    table: &Pending,
    replies: mpsc::Sender<Value>,
) -> io::Result<()> {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut length = None;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).await? == 0 {
                return Err(disconnected());
            }
            if header.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = header.split_once(':') {
                if key.eq_ignore_ascii_case("Content-Length") {
                    length = value.trim().parse::<usize>().ok();
                }
            }
        }
        let n = length
            .filter(|n| *n <= 64 * 1024 * 1024)
            .ok_or_else(|| io::Error::other("invalid LSP length"))?;
        let mut bytes = vec![0; n];
        reader.read_exact(&mut bytes).await?;
        let msg: Value = serde_json::from_slice(&bytes)?;
        let Some(id) = msg.get("id") else { continue };
        if msg.get("method").is_some() {
            replies.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported client method"}})).await.map_err(|_|disconnected())?;
        } else if let Some(id) = id.as_u64() {
            if let Some(tx) = table.lock().unwrap().remove(&id) {
                let _ = tx.send(msg);
            }
        }
    }
}
