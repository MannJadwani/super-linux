export const demo = {
  'README.md': `# Relay

Relay routes authenticated jobs to 18 worker pools.
Each pool has 28 lanes with independent batch limits.

Run the benchmark to tune one lane per workspace.
Search for batch_limit_000 to inspect the first change.
`,
  'src/auth.rs': `//! Access checks for the job queue.

#[derive(Debug)]
pub struct Session {
    pub user_id: u64,
    pub expires_at: u64,
    pub scopes: Vec<String>,
}

pub fn is_active(session: &Session, now: u64) -> bool {
    session.expires_at > now
}

pub fn can_submit(session: &Session, now: u64) -> bool {
    is_active(session, now)
        && session.scopes.iter().any(|s| s == "jobs:write")
}

pub fn can_cancel(session: &Session, owner: u64, now: u64) -> bool {
    session.user_id == owner && can_submit(session, now)
}
`,
  'src/router.rs': `//! Keep jobs from each tenant on one worker.

pub fn worker_for(tenant: u64) -> usize {
    (tenant % 18) as usize
}

pub fn lane_for(job: u64) -> usize {
    (job % 28) as usize
}

pub fn route(tenant: u64, job: u64) -> (usize, usize) {
    (worker_for(tenant), lane_for(job))
}
`
}

export function lane(i) {
  return {path:'src/worker_'+String(i%18).padStart(2,'0')+'.rs',
    symbol:'batch_limit_'+String(i).padStart(3,'0')}
}
export function limit(symbol, value) {
  return `pub fn ${symbol}(pending: usize) -> usize {
    pending.min(${value})
}`
}
for (let i=0; i<504; i++) {
  const {path,symbol} = lane(i)
  demo[path] ??= '//! Per-lane backpressure limits.\n'
  demo[path] += '\n'+limit(symbol,32)+'\n'
}
