use serde::{Deserialize, Serialize};
use serde_json::Value;
use super_cow::CowBackend;

/// Requests sent over the superd Unix-domain socket (newline-delimited JSON DSL).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Status,
    WorkspaceCreate {
        name: String,
        source: String,
        #[serde(default)]
        backend: Option<CowBackend>,
    },
    WorkspaceList,
    WorkspaceDiff {
        name: String,
    },
    WorkspaceConflicts {
        name: String,
    },
    WorkspaceCommit {
        name: String,
        #[serde(default)]
        force: bool,
    },
    WorkspaceDestroy {
        name: String,
    },
    FileRead {
        workspace: String,
        path: String,
        #[serde(default)]
        start_line: Option<usize>,
        #[serde(default)]
        end_line: Option<usize>,
    },
    FileEdit {
        workspace: String,
        path: String,
        target: String,
        replacement: String,
    },
    Search {
        workspace: String,
        pattern: String,
        #[serde(default)]
        literal: bool,
        #[serde(default = "default_max_results")]
        max_results: usize,
    },
    Symbols {
        workspace: String,
        path: String,
    },
    FindSymbols {
        workspace: String,
        query: String,
        #[serde(default = "default_max_results")]
        max_results: usize,
    },
    ReadSymbol {
        workspace: String,
        path: String,
        symbol: String,
    },
    ReplaceSymbol {
        workspace: String,
        path: String,
        symbol: String,
        replacement: String,
    },
    Exec {
        workspace: String,
        command: Vec<String>,
        #[serde(default)]
        heavy: bool,
        #[serde(default)]
        sandbox: bool,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
    },
    LspQuery {
        language: String,
        root: String,
        method: String,
        #[serde(default)]
        params: Value,
    },
    /// Run a native multi-agent Rust swarm (up to 500+ concurrent actors) over a shared
    /// in-memory VirtualRepo with lazy materialized exec and 3-way MVCC auto-merge.
    SwarmRun {
        repo: String,
        provider: String, // "openai_compat" | "anthropic"
        base_url: String,
        #[serde(default)]
        api_key: String,
        model: String,
        #[serde(default = "default_llm_concurrency")]
        max_llm_concurrency: usize,
        #[serde(default = "default_max_turns")]
        max_turns: usize,
        #[serde(default = "default_true")]
        auto_commit: bool,
        #[serde(default)]
        flush_to_disk: bool,
        tasks: Vec<SwarmTaskSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTaskSpec {
    pub id: String,
    pub task: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
}

fn default_max_results() -> usize {
    100
}

fn default_timeout_secs() -> u64 {
    120
}

fn default_llm_concurrency() -> usize {
    64
}

fn default_max_turns() -> usize {
    8
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok { data: Value },
    Error { message: String },
}

impl Response {
    pub fn ok<T: Serialize>(value: T) -> Self {
        match serde_json::to_value(value) {
            Ok(data) => Response::Ok { data },
            Err(e) => Response::Error {
                message: format!("serialization error: {e}"),
            },
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Response::Error {
            message: msg.into(),
        }
    }
}
