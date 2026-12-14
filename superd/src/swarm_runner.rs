use crate::protocol::SwarmTaskSpec;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use super_cow::WorkspaceManager;
use super_sandbox::{AdaptiveScheduler, ExecSpec, JobClass, ResourceLimits};
use super_swarm::{
    async_trait, AgentReport, AgentSpec, AgentState, ProviderConfig, SwarmEngine, SwarmSnapshot,
    ToolExecutor, ToolSchema,
};
use super_vws::{MergeConflict, VirtualRepo, VwsPoolStats};

#[derive(Debug, Serialize, Deserialize)]
pub struct SwarmRunResult {
    pub snapshot: SwarmSnapshot,
    pub vws_stats: VwsPoolStats,
    pub spawn_vws_ms: f64,
    pub total_ms: f64,
    pub committed_agents: usize,
    pub auto_merged_files: usize,
    pub conflicted_agents: usize,
    pub sample_conflicts: Vec<(String, Vec<MergeConflict>)>,
    pub completed: usize,
    pub failed: usize,
}

struct VwsToolExecutor {
    repo: VirtualRepo,
    cow: Arc<WorkspaceManager>,
    scheduler: AdaptiveScheduler,
    cache_env: BTreeMap<String, String>,
}

#[async_trait]
impl ToolExecutor for VwsToolExecutor {
    fn tool_schemas(&self) -> Vec<ToolSchema> {
        vec![
            ToolSchema {
                name: "search".into(),
                description: "Search the agent's virtual workspace in RAM".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string" },
                        "literal": { "type": "boolean" },
                        "max_results": { "type": "integer" }
                    },
                    "required": ["pattern"]
                }),
            },
            ToolSchema {
                name: "read".into(),
                description: "Read lines from a file in the agent's virtual workspace".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer" },
                        "end_line": { "type": "integer" }
                    },
                    "required": ["path"]
                }),
            },
            ToolSchema {
                name: "edit".into(),
                description: "Exact-match edit purely in RAM".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "target": { "type": "string" },
                        "replacement": { "type": "string" }
                    },
                    "required": ["path", "target", "replacement"]
                }),
            },
            ToolSchema {
                name: "replace_symbol".into(),
                description: "Tree-sitter AST symbol replacement purely in RAM".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "symbol": { "type": "string" },
                        "replacement": { "type": "string" }
                    },
                    "required": ["path", "symbol", "replacement"]
                }),
            },
            ToolSchema {
                name: "exec".into(),
                description: "Lazily materialize delta to CoW disk and run command inside PSI/cgroup sandbox".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "array", "items": { "type": "string" } },
                        "heavy": { "type": "boolean" },
                        "sandbox": { "type": "boolean" },
                        "timeout_secs": { "type": "integer" }
                    },
                    "required": ["command"]
                }),
            },
        ]
    }

    async fn execute(&self, agent_id: &str, tool_name: &str, args: Value) -> Result<Value, String> {
        match tool_name {
            "search" => {
                let pattern = args["pattern"]
                    .as_str()
                    .ok_or_else(|| "missing pattern".to_string())?;
                let literal = args["literal"].as_bool().unwrap_or(true);
                let max_results = args["max_results"].as_u64().unwrap_or(50) as usize;
                let res = self.repo.search(agent_id, pattern, literal, max_results)?;
                serde_json::to_value(res).map_err(|e| e.to_string())
            }
            "read" => {
                let path = args["path"]
                    .as_str()
                    .ok_or_else(|| "missing path".to_string())?;
                let start = args["start_line"].as_u64().map(|v| v as usize);
                let end = args["end_line"].as_u64().map(|v| v as usize);
                let res = self.repo.read_lines(agent_id, path, start, end)?;
                serde_json::to_value(res).map_err(|e| e.to_string())
            }
            "edit" => {
                let path = args["path"]
                    .as_str()
                    .ok_or_else(|| "missing path".to_string())?;
                let target = args["target"]
                    .as_str()
                    .ok_or_else(|| "missing target".to_string())?;
                let replacement = args["replacement"]
                    .as_str()
                    .ok_or_else(|| "missing replacement".to_string())?;
                let count = self.repo.edit(agent_id, path, target, replacement)?;
                Ok(json!({ "path": path, "replacements": count }))
            }
            "replace_symbol" => {
                let path = args["path"]
                    .as_str()
                    .ok_or_else(|| "missing path".to_string())?;
                let symbol = args["symbol"]
                    .as_str()
                    .ok_or_else(|| "missing symbol".to_string())?;
                let replacement = args["replacement"]
                    .as_str()
                    .ok_or_else(|| "missing replacement".to_string())?;
                let sym = self
                    .repo
                    .replace_symbol(agent_id, path, symbol, replacement)?;
                serde_json::to_value(sym).map_err(|e| e.to_string())
            }
            "exec" => {
                let command: Vec<String> = serde_json::from_value(args["command"].clone())
                    .map_err(|e| format!("invalid command array: {e}"))?;
                let heavy = args["heavy"].as_bool().unwrap_or(true);
                let sandbox = args["sandbox"].as_bool().unwrap_or(false);
                let timeout_secs = args["timeout_secs"].as_u64().unwrap_or(120);

                // Lazily materialize only this agent's RAM delta onto a temporary CoW disk dir
                // for the duration of the command, then drop immediately after!
                let guard = self.repo.materialize(agent_id, &self.cow)?;
                let spec = ExecSpec {
                    cwd: guard.path().to_path_buf(),
                    command,
                    class: if heavy {
                        JobClass::Heavy
                    } else {
                        JobClass::Normal
                    },
                    timeout_secs,
                    limits: ResourceLimits::default(),
                    sandbox,
                    env: self.cache_env.clone(),
                };
                let res = self
                    .scheduler
                    .run(spec)
                    .await
                    .map_err(|e| e.to_string())?;
                drop(guard);
                serde_json::to_value(res).map_err(|e| e.to_string())
            }
            other => Err(format!("unknown swarm tool '{other}'")),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_swarm(
    repo_path: &Path,
    provider_kind: &str,
    base_url: String,
    api_key: String,
    model: String,
    max_llm_concurrency: usize,
    max_turns: usize,
    auto_commit: bool,
    flush_to_disk: bool,
    tasks: Vec<SwarmTaskSpec>,
    cow: Arc<WorkspaceManager>,
    scheduler: AdaptiveScheduler,
    cache_env: BTreeMap<String, String>,
) -> Result<SwarmRunResult, String> {
    let total_start = Instant::now();

    let cfg = match provider_kind {
        "openai_compat" | "openai" => ProviderConfig::OpenAiCompat { base_url, api_key },
        "anthropic" => ProviderConfig::Anthropic { base_url, api_key },
        other => return Err(format!("unknown provider '{other}'")),
    };
    let provider = cfg.build();

    let vrepo = VirtualRepo::new(repo_path)?;

    // Spawn all virtual workspaces in RAM (O(1) per agent!)
    let t_spawn = Instant::now();
    let mut specs = Vec::with_capacity(tasks.len());
    for t in tasks {
        vrepo.spawn(&t.id)?;
        specs.push(AgentSpec {
            id: t.id,
            model: model.clone(),
            system_prompt: t.system_prompt.unwrap_or_else(|| {
                "You are a fast coding agent running on super-linux. Use search, read, edit, replace_symbol, and exec.".into()
            }),
            task: t.task,
            max_turns,
        });
    }
    let spawn_vws_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;

    let executor = Arc::new(VwsToolExecutor {
        repo: vrepo.clone(),
        cow,
        scheduler,
        cache_env,
    });
    let engine = SwarmEngine::new(provider, executor, max_llm_concurrency);
    let reports: Vec<AgentReport> = engine.run_batch(specs).await;
    let snapshot = engine.snapshot();

    let mut committed_agents = 0usize;
    let mut auto_merged_files = 0usize;
    let mut conflicted_agents = 0usize;
    let mut sample_conflicts = Vec::new();
    let mut completed = 0usize;
    let mut failed = 0usize;

    for r in &reports {
        match r.state {
            AgentState::Completed => completed += 1,
            _ => failed += 1,
        }
        if auto_commit && r.state == AgentState::Completed {
            if let Ok(diff) = vrepo.diff(&r.id) {
                let has_writes =
                    !diff.added.is_empty() || !diff.modified.is_empty() || !diff.deleted.is_empty();
                if has_writes {
                    match vrepo.commit(&r.id, flush_to_disk) {
                        Ok(res) if res.committed => {
                            committed_agents += 1;
                            auto_merged_files += res.auto_merged.len();
                        }
                        Ok(res) => {
                            conflicted_agents += 1;
                            if sample_conflicts.len() < 10 {
                                sample_conflicts.push((r.id.clone(), res.conflicts));
                            }
                        }
                        Err(_) => {
                            conflicted_agents += 1;
                        }
                    }
                }
            }
        }
    }

    let vws_stats = vrepo.stats();
    for r in &reports {
        let _ = vrepo.destroy(&r.id);
    }

    Ok(SwarmRunResult {
        snapshot,
        vws_stats,
        spawn_vws_ms,
        total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        committed_agents,
        auto_merged_files,
        conflicted_agents,
        sample_conflicts,
        completed,
        failed,
    })
}
