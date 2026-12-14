use crate::{async_trait, engine::Batch, ChatMessage, ToolSchema};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::Arc, time::Instant};
use tokio::{sync::watch, task::JoinSet};

#[async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn execute(&self, agent_id: &str, tool_name: &str, args: Value) -> Result<Value, String>;
    fn tool_schemas(&self) -> Vec<ToolSchema>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentSpec {
    pub id: String,
    pub model: String,
    pub system_prompt: String,
    pub task: String,
    pub max_turns: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    #[default]
    Queued,
    Thinking,
    ExecutingTool,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AgentReport {
    pub id: String,
    pub state: AgentState,
    pub turns: usize,
    pub tool_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub final_output: Option<String>,
    pub error: Option<String>,
    pub duration_ms: u64,
}

pub(crate) async fn run(
    batch: Arc<Batch>,
    spec: AgentSpec,
    mut cancel: watch::Receiver<()>,
) -> AgentReport {
    let start = Instant::now();
    let mut report = AgentReport {
        id: spec.id.clone(),
        ..Default::default()
    };
    let result = tokio::select! {
        biased;
        _=cancel.changed()=>Err("cancelled".into()),
        result=drive(&batch,spec,&mut report)=>result,
    };
    let state = match result {
        Ok(output) => {
            report.final_output = output;
            AgentState::Completed
        }
        Err(error) => {
            report.error = Some(error);
            AgentState::Failed
        }
    };
    batch.transition(&mut report, state);
    report.duration_ms = start.elapsed().as_millis() as u64;
    report
}

async fn drive(
    batch: &Batch,
    spec: AgentSpec,
    report: &mut AgentReport,
) -> Result<Option<String>, String> {
    let mut messages = Vec::new();
    if !spec.system_prompt.is_empty() {
        messages.push(ChatMessage {
            role: "system".into(),
            content: Some(spec.system_prompt),
            ..Default::default()
        });
    }
    messages.push(ChatMessage {
        role: "user".into(),
        content: Some(spec.task),
        ..Default::default()
    });
    for _ in 0..spec.max_turns {
        batch.transition(report, AgentState::Queued);
        let permit = batch.slots.acquire().await.map_err(|e| e.to_string())?;
        batch.transition(report, AgentState::Thinking);
        let response = batch
            .provider
            .complete(&spec.model, &messages, &batch.schemas)
            .await?;
        drop(permit);
        report.turns += 1;
        report.prompt_tokens += response.prompt_tokens;
        report.completion_tokens += response.completion_tokens;
        report.tool_calls += response.tool_calls.len();
        batch.record(&response);
        if response.tool_calls.is_empty() {
            return Ok(response.content);
        }
        batch.transition(report, AgentState::ExecutingTool);
        let mut jobs = JoinSet::new();
        let mut results = vec![ChatMessage::default(); response.tool_calls.len()];
        for (index, call) in response.tool_calls.iter().enumerate() {
            let executor = batch.executor.clone();
            let agent = report.id.clone();
            let call = call.clone();
            jobs.spawn(async move {
                let result = executor.execute(&agent, &call.name, call.arguments).await?;
                Ok::<_, String>((
                    index,
                    ChatMessage {
                        role: "tool".into(),
                        content: Some(result.to_string()),
                        tool_call_id: Some(call.id),
                        ..Default::default()
                    },
                ))
            });
        }
        messages.push(ChatMessage {
            role: "assistant".into(),
            content: response.content,
            tool_calls: response.tool_calls,
            ..Default::default()
        });
        while let Some(joined) = jobs.join_next().await {
            let (index, msg) = joined.map_err(|e| e.to_string())??;
            results[index] = msg;
        }
        messages.extend(results);
    }
    Err("maximum turns reached".into())
}
