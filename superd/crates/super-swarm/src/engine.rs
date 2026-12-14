use crate::{
    actor, AgentReport, AgentSpec, AgentState, LlmProvider, LlmResponse, ToolExecutor, ToolSchema,
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Instant,
};
use tokio::{
    sync::{watch, Semaphore},
    task::JoinSet,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SwarmSnapshot {
    pub total: usize,
    pub queued: usize,
    pub thinking: usize,
    pub executing_tool: usize,
    pub completed: usize,
    pub failed: usize,
    pub in_flight_llm: usize,
    pub max_llm_concurrency: usize,
    pub total_turns: usize,
    pub total_tool_calls: usize,
    pub total_prompt_tokens: u64,
    pub total_completion_tokens: u64,
    pub elapsed_ms: u64,
}

impl SwarmSnapshot {
    fn count(&mut self, state: AgentState) -> &mut usize {
        match state {
            AgentState::Queued => &mut self.queued,
            AgentState::Thinking => &mut self.thinking,
            AgentState::ExecutingTool => &mut self.executing_tool,
            AgentState::Completed => &mut self.completed,
            AgentState::Failed => &mut self.failed,
        }
    }
}

pub(crate) struct Batch {
    pub provider: Arc<dyn LlmProvider>,
    pub executor: Arc<dyn ToolExecutor>,
    pub schemas: Vec<ToolSchema>,
    pub slots: Semaphore,
    start: Instant,
    counts: Mutex<SwarmSnapshot>,
    prompt: AtomicU64,
    completion: AtomicU64,
}

impl Batch {
    // Change both counters under one lock so their sum always equals total.
    pub fn transition(&self, report: &mut AgentReport, state: AgentState) {
        let mut counts = self.counts.lock().unwrap();
        *counts.count(report.state) -= 1;
        *counts.count(state) += 1;
        report.state = state;
        if counts.completed + counts.failed == counts.total {
            counts.elapsed_ms = self.start.elapsed().as_millis() as u64;
        }
    }
    pub fn record(&self, response: &LlmResponse) {
        self.prompt.fetch_add(response.prompt_tokens, Relaxed);
        self.completion
            .fetch_add(response.completion_tokens, Relaxed);
        let mut counts = self.counts.lock().unwrap();
        counts.total_turns += 1;
        counts.total_tool_calls += response.tool_calls.len();
    }
}

pub struct SwarmEngine {
    provider: Arc<dyn LlmProvider>,
    executor: Arc<dyn ToolExecutor>,
    limit: usize,
    current: Mutex<Option<Arc<Batch>>>,
    serial: tokio::sync::Mutex<()>,
    cancel: watch::Sender<()>,
}

impl SwarmEngine {
    /// A zero request limit is treated as one.
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        executor: Arc<dyn ToolExecutor>,
        max_llm_concurrency: usize,
    ) -> Self {
        Self {
            provider,
            executor,
            limit: max_llm_concurrency.clamp(1, Semaphore::MAX_PERMITS),
            current: Mutex::new(None),
            serial: Default::default(),
            cancel: watch::channel(()).0,
        }
    }
    /// Stop the current batch. Subsequent batches can still run.
    pub fn cancel(&self) {
        self.cancel.send_replace(());
    }
    pub fn snapshot(&self) -> SwarmSnapshot {
        let current = self.current.lock().unwrap();
        let Some(batch) = current.as_ref() else {
            return SwarmSnapshot {
                max_llm_concurrency: self.limit,
                ..Default::default()
            };
        };
        let mut s = batch.counts.lock().unwrap().clone();
        s.in_flight_llm = self.limit - batch.slots.available_permits();
        s.total_prompt_tokens = batch.prompt.load(Relaxed);
        s.total_completion_tokens = batch.completion.load(Relaxed);
        if s.completed + s.failed < s.total {
            s.elapsed_ms = batch.start.elapsed().as_millis() as u64;
        }
        s
    }

    /// Batches on one engine run in sequence. Reports retain input order.
    pub async fn run_batch(&self, specs: Vec<AgentSpec>) -> Vec<AgentReport> {
        let _guard = self.serial.lock().await;
        let cancel = self.cancel.subscribe();
        let total = specs.len();
        let batch = Arc::new(Batch {
            provider: self.provider.clone(),
            executor: self.executor.clone(),
            schemas: self.executor.tool_schemas(),
            slots: Semaphore::new(self.limit),
            start: Instant::now(),
            counts: Mutex::new(SwarmSnapshot {
                total,
                queued: total,
                max_llm_concurrency: self.limit,
                ..Default::default()
            }),
            prompt: AtomicU64::new(0),
            completion: AtomicU64::new(0),
        });
        *self.current.lock().unwrap() = Some(batch.clone());
        let mut tasks = JoinSet::new();
        for (index, spec) in specs.into_iter().enumerate() {
            let batch = batch.clone();
            let cancel = cancel.clone();
            tasks.spawn(async move { (index, actor::run(batch, spec, cancel).await) });
        }
        let mut reports = vec![AgentReport::default(); total];
        while let Some(joined) = tasks.join_next().await {
            let (index, report) = joined.expect("agent task panicked");
            reports[index] = report;
        }
        reports
    }
}
