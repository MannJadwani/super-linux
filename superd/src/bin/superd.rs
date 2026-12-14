use clap::Parser;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use super_bridge::LspPool;
use super_cow::{resolve_safe_path, WorkspaceManager};
use super_index::{list_symbols, read_symbol, CodeIndex};
use super_sandbox::{
    bubblewrap_available, systemd_scope_available, AdaptiveScheduler, ExecSpec, JobClass,
    ResourceLimits,
};
use super_swarm::shared_cache_env;
use superd::protocol::{Request, Response};
use superd::swarm_runner;
use superd::tools;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[derive(Parser, Debug)]
#[command(name = "superd", about = "super-linux AI-native 500-agent system daemon")]
struct Args {
    /// Unix domain socket path for the native agent DSL
    #[arg(long, default_value = "/tmp/superd.sock")]
    socket: PathBuf,

    /// Directory storing CoW agent workspaces, shared caches, and metadata
    #[arg(long, default_value = ".superd")]
    state_dir: PathBuf,

    /// Maximum concurrent heavy commands (builds/tests) allowed across all agents
    #[arg(long, default_value_t = 2)]
    max_heavy_jobs: usize,

    /// Memory PSI avg10 threshold (%) above which new heavy jobs back off
    #[arg(long, default_value_t = 25.0)]
    psi_mem_threshold: f64,

    /// Idle timeout in seconds before unused pooled LSP servers are reaped
    #[arg(long, default_value_t = 300)]
    lsp_idle_secs: u64,

    /// Optional HTTP/WebSocket address to serve the Browser Micro-OS & native cockpit (e.g. 127.0.0.1:7070)
    #[arg(long)]
    web: Option<SocketAddr>,

    /// Static directory containing the Browser Micro-OS assets (`web/` + `super_os.wasm`)
    #[arg(long, default_value = "web")]
    web_dir: PathBuf,
}

struct DaemonState {
    workspaces: Arc<WorkspaceManager>,
    indexes: RwLock<HashMap<String, Arc<CodeIndex>>>,
    scheduler: AdaptiveScheduler,
    lsp: LspPool,
    cache_env: BTreeMap<String, String>,
}

impl DaemonState {
    fn index_for(&self, workspace: &str, root: &Path) -> Result<Arc<CodeIndex>, String> {
        if let Some(existing) = self.indexes.read().unwrap().get(workspace).cloned() {
            return Ok(existing);
        }
        let built = Arc::new(CodeIndex::new(root)?);
        let mut map = self.indexes.write().unwrap();
        Ok(map
            .entry(workspace.to_string())
            .or_insert_with(|| built.clone())
            .clone())
    }

    fn evict_index(&self, workspace: &str) {
        self.indexes.write().unwrap().remove(workspace);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    if let Some(parent) = args.socket.parent() {
        fs::create_dir_all(parent)?;
    }
    if args.socket.exists() {
        let _ = fs::remove_file(&args.socket);
    }

    let workspaces = Arc::new(WorkspaceManager::new(args.state_dir.clone())?);
    let cache_env = shared_cache_env(&args.state_dir.join("caches"))?;
    let scheduler = AdaptiveScheduler::new(args.max_heavy_jobs, args.psi_mem_threshold);
    let lsp = LspPool::new();

    let state = Arc::new(DaemonState {
        workspaces,
        indexes: RwLock::new(HashMap::new()),
        scheduler,
        lsp,
        cache_env,
    });

    // Background idle LSP reaper to keep RAM lean.
    let reaper_lsp = state.lsp.clone();
    let idle_ttl = Duration::from_secs(args.lsp_idle_secs);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            let _ = reaper_lsp.reap_idle(idle_ttl).await;
        }
    });

    let listener = UnixListener::bind(&args.socket)?;
    eprintln!(
        "superd v{} listening on {} (state: {}, max_heavy_jobs: {})",
        env!("CARGO_PKG_VERSION"),
        args.socket.display(),
        args.state_dir.display(),
        args.max_heavy_jobs
    );

    if let Some(web_bind) = args.web {
        let web_cfg = super_web::WebConfig {
            bind: web_bind,
            socket: args.socket.clone(),
            web_dir: args.web_dir.clone(),
        };
        eprintln!(
            "super-web cockpit serving {} at http://{}",
            web_cfg.web_dir.display(),
            web_cfg.bind
        );
        tokio::spawn(async move {
            if let Err(e) = super_web::serve(web_cfg).await {
                eprintln!("super-web error: {e}");
            }
        });
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, state).await {
                eprintln!("client error: {e}");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, state: Arc<DaemonState>) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => dispatch(req, &state).await,
            Err(e) => Response::err(format!("invalid request json: {e}")),
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_else(|e| {
            format!(r#"{{"status":"error","message":"encode error: {e}"}}"#)
        });
        out.push('\n');
        writer.write_all(out.as_bytes()).await?;
    }
    Ok(())
}

async fn dispatch(req: Request, state: &DaemonState) -> Response {
    match req {
        Request::Status => {
            let ws_count = state.workspaces.list().map(|v| v.len()).unwrap_or(0);
            let telemetry = state.scheduler.telemetry();
            let lsp_stats = state.lsp.stats().await;
            let index_summary: Vec<_> = state
                .indexes
                .read()
                .unwrap()
                .iter()
                .map(|(name, idx)| json!({ "workspace": name, "stats": idx.stats() }))
                .collect();
            let systemd_ok = systemd_scope_available().await;
            let bwrap_ok = bubblewrap_available().await;

            Response::ok(json!({
                "daemon": "superd",
                "version": env!("CARGO_PKG_VERSION"),
                "workspaces": ws_count,
                "indexes": index_summary,
                "telemetry": telemetry,
                "lsp": lsp_stats,
                "shared_caches": state.cache_env.keys().collect::<Vec<_>>(),
                "isolation": {
                    "systemd_scope": systemd_ok,
                    "bubblewrap": bwrap_ok,
                }
            }))
        }
        Request::WorkspaceCreate {
            name,
            source,
            backend,
        } => match state
            .workspaces
            .create(&name, &PathBuf::from(source), backend)
        {
            Ok(meta) => {
                state.evict_index(&name);
                Response::ok(meta)
            }
            Err(e) => Response::err(e),
        },
        Request::WorkspaceList => match state.workspaces.list() {
            Ok(list) => Response::ok(list),
            Err(e) => Response::err(e),
        },
        Request::WorkspaceDiff { name } => match state.workspaces.diff(&name) {
            Ok(diff) => Response::ok(diff),
            Err(e) => Response::err(e),
        },
        Request::WorkspaceConflicts { name } => match state.workspaces.check_conflicts(&name) {
            Ok(conflicts) => Response::ok(conflicts),
            Err(e) => Response::err(e),
        },
        Request::WorkspaceCommit { name, force } => match state.workspaces.commit(&name, force) {
            Ok(result) => Response::ok(result),
            Err(e) => Response::err(e),
        },
        Request::WorkspaceDestroy { name } => {
            state.evict_index(&name);
            match state.workspaces.destroy(&name) {
                Ok(()) => Response::ok(json!({ "destroyed": name })),
                Err(e) => Response::err(e),
            }
        }
        Request::FileRead {
            workspace,
            path,
            start_line,
            end_line,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => match state.index_for(&workspace, &meta.root) {
                Ok(idx) => match idx.read_lines(&path, start_line, end_line) {
                    Ok(res) => Response::ok(res),
                    Err(e) => Response::err(e),
                },
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::FileEdit {
            workspace,
            path,
            target,
            replacement,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => match tools::file_edit(&meta.root, &path, &target, &replacement) {
                Ok(res) => {
                    if let Some(idx) = state.indexes.read().unwrap().get(&workspace).cloned() {
                        let _ = idx.upsert_file(&path);
                    }
                    Response::ok(res)
                }
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::Search {
            workspace,
            pattern,
            literal,
            max_results,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => match state.index_for(&workspace, &meta.root) {
                Ok(idx) => {
                    if literal {
                        Response::ok(idx.search_literal(&pattern, max_results))
                    } else {
                        match idx.search_regex(&pattern, max_results) {
                            Ok(res) => Response::ok(res),
                            Err(e) => Response::err(e),
                        }
                    }
                }
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::Symbols { workspace, path } => match state.workspaces.get(&workspace) {
            Ok(meta) => match resolve_safe_path(&meta.root, &path)
                .and_then(|full| fs::read_to_string(&full).map_err(|e| e.to_string()))
                .and_then(|src| list_symbols(&path, &src))
            {
                Ok(syms) => Response::ok(syms),
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::FindSymbols {
            workspace,
            query,
            max_results,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => match state.index_for(&workspace, &meta.root) {
                Ok(idx) => Response::ok(idx.find_symbols(&query, max_results)),
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::ReadSymbol {
            workspace,
            path,
            symbol,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => match resolve_safe_path(&meta.root, &path)
                .and_then(|full| fs::read_to_string(&full).map_err(|e| e.to_string()))
                .and_then(|src| read_symbol(&path, &src, &symbol))
            {
                Ok((info, body)) => Response::ok(json!({ "symbol": info, "content": body })),
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::ReplaceSymbol {
            workspace,
            path,
            symbol,
            replacement,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => match tools::replace_symbol_file(&meta.root, &path, &symbol, &replacement) {
                Ok(res) => {
                    if let Some(idx) = state.indexes.read().unwrap().get(&workspace).cloned() {
                        let _ = idx.upsert_file(&path);
                    }
                    Response::ok(res)
                }
                Err(e) => Response::err(e),
            },
            Err(e) => Response::err(e),
        },
        Request::Exec {
            workspace,
            command,
            heavy,
            sandbox,
            timeout_secs,
        } => match state.workspaces.get(&workspace) {
            Ok(meta) => {
                let spec = ExecSpec {
                    cwd: meta.root,
                    command,
                    class: if heavy {
                        JobClass::Heavy
                    } else {
                        JobClass::Normal
                    },
                    timeout_secs,
                    limits: ResourceLimits::default(),
                    sandbox,
                    env: state.cache_env.clone(),
                };
                match state.scheduler.run(spec).await {
                    Ok(res) => Response::ok(res),
                    Err(e) => Response::err(e.to_string()),
                }
            }
            Err(e) => Response::err(e),
        },
        Request::LspQuery {
            language,
            root,
            method,
            params,
        } => match state.lsp.request(&language, &root, &method, params).await {
            Ok(val) => Response::ok(val),
            Err(e) => Response::err(e.to_string()),
        },
        Request::SwarmRun {
            repo,
            provider,
            base_url,
            api_key,
            model,
            max_llm_concurrency,
            max_turns,
            auto_commit,
            flush_to_disk,
            tasks,
        } => {
            match swarm_runner::run_swarm(
                &PathBuf::from(repo),
                &provider,
                base_url,
                api_key,
                model,
                max_llm_concurrency,
                max_turns,
                auto_commit,
                flush_to_disk,
                tasks,
                state.workspaces.clone(),
                state.scheduler.clone(),
                state.cache_env.clone(),
            )
            .await
            {
                Ok(res) => Response::ok(res),
                Err(e) => Response::err(e),
            }
        }
    }
}
