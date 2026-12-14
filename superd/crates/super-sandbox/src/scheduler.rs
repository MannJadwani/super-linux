use crate::{
    cgroup::{build_command, ProcessGroup},
    pressure::DEFAULT_MIN_FREE_MIB,
    IsolationMode, ResourceLimits, SystemPressure,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{Mutex, Notify},
    time::{sleep, timeout},
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum JobClass {
    Light,
    Normal,
    Heavy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecSpec {
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub class: JobClass,
    pub timeout_secs: u64,
    #[serde(default)]
    pub limits: ResourceLimits,
    #[serde(default)]
    pub sandbox: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub throttled_ms: u64,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub isolation_used: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Telemetry {
    pub pressure: SystemPressure,
    pub heavy_active: usize,
    pub heavy_queued: usize,
    pub heavy_limit: usize,
    pub total_completed: u64,
    pub total_timed_out: u64,
}

#[derive(Default)]
struct State {
    admission: Mutex<()>,
    released: Notify,
    active: AtomicUsize,
    queued: AtomicUsize,
    completed: AtomicU64,
    timed_out: AtomicU64,
}

struct Count<'a>(&'a AtomicUsize, Option<&'a Notify>);
impl Drop for Count<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
        if let Some(notify) = self.1 {
            notify.notify_one();
        }
    }
}

#[derive(Clone)]
pub struct AdaptiveScheduler {
    state: Arc<State>,
    max: usize,
    threshold: f64,
    min_free_mib: u64,
}

impl AdaptiveScheduler {
    pub fn new(max_heavy_jobs: usize, psi_mem_threshold: f64) -> Self {
        Self {
            state: Arc::default(),
            max: max_heavy_jobs.max(1),
            threshold: psi_mem_threshold,
            min_free_mib: DEFAULT_MIN_FREE_MIB,
        }
    }

    pub fn with_min_free_mib(mut self, mib: u64) -> Self {
        self.min_free_mib = mib;
        self
    }

    fn limit(&self, p: &SystemPressure) -> usize {
        p.limit(self.max, self.threshold, self.min_free_mib)
    }

    pub fn telemetry(&self) -> Telemetry {
        let pressure = SystemPressure::read();
        Telemetry {
            heavy_limit: self.limit(&pressure),
            pressure,
            heavy_active: self.state.active.load(Relaxed),
            heavy_queued: self.state.queued.load(Relaxed),
            total_completed: self.state.completed.load(Relaxed),
            total_timed_out: self.state.timed_out.load(Relaxed),
        }
    }

    pub fn telemetry_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.telemetry())
    }

    async fn acquire(&self) -> Count<'_> {
        let s = &self.state;
        s.queued.fetch_add(1, Relaxed);
        let _queued = Count(&s.queued, None);
        // FIFO admission. Only the first waiter polls procfs under pressure.
        let _head = s.admission.lock().await;
        loop {
            let limit = self.limit(&SystemPressure::read());
            if s.active.load(Relaxed) < limit {
                s.active.fetch_add(1, Relaxed);
                return Count(&s.active, Some(&s.released));
            }
            tokio::select! {
                _=s.released.notified()=>{},
                _=sleep(Duration::from_millis(250))=>{},
            }
        }
    }

    /// Heavy and explicitly limited jobs prefer user scopes. Sandboxed jobs
    /// prefer Bubblewrap and apply hard limits via rlimits.
    pub async fn run(&self, spec: ExecSpec) -> io::Result<ExecResult> {
        let start = Instant::now();
        let heavy = spec.class == JobClass::Heavy;
        let _permit = if heavy {
            Some(self.acquire().await)
        } else {
            None
        };
        let throttled_ms = start.elapsed().as_millis() as u64;
        let mode = if spec.sandbox {
            IsolationMode::Bubblewrap
        } else if heavy || spec.limits != ResourceLimits::default() {
            IsolationMode::SystemdScope
        } else {
            IsolationMode::None
        };
        let (mut cmd, used) =
            build_command(mode, &spec.cwd, &spec.command, &spec.limits, &spec.env).await?;
        let launched = Instant::now();
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let group = ProcessGroup(child.id().unwrap() as libc::pid_t);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let execution = async {
            let wait = async {
                let status = child.wait().await;
                // Close pipes inherited by background descendants, even on normal exit.
                drop(group);
                status
            };
            let (status, _, _) =
                tokio::try_join!(wait, drain(out, &mut stdout), drain(err, &mut stderr))?;
            Ok::<_, io::Error>(status.code().unwrap_or(-1))
        };
        let (exit_code, timed_out) =
            match timeout(Duration::from_secs(spec.timeout_secs), execution).await {
                Ok(result) => (result?, false),
                Err(_) => {
                    child.wait().await?;
                    self.state.timed_out.fetch_add(1, Relaxed);
                    (124, true)
                }
            };
        self.state.completed.fetch_add(1, Relaxed);
        Ok(ExecResult {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            throttled_ms,
            duration_ms: launched.elapsed().as_millis() as u64,
            timed_out,
            isolation_used: used.as_str().into(),
        })
    }
}

// Drain even after reaching the per-stream cap so verbose jobs cannot block or exhaust RAM.
async fn drain(mut reader: impl AsyncRead + Unpin, output: &mut Vec<u8>) -> io::Result<()> {
    const CAP: usize = 4 * 1024 * 1024;
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        output.extend_from_slice(&buf[..n.min(CAP.saturating_sub(output.len()))]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bubblewrap_available, systemd_scope_available};
    use std::fs;
    use tokio::task::JoinSet;

    fn job(script: &str) -> ExecSpec {
        ExecSpec {
            cwd: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            class: JobClass::Normal,
            timeout_secs: 5,
            limits: ResourceLimits::default(),
            sandbox: false,
            env: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn low_memory_serializes_and_cancelled_waiter_leaves_queue() {
        let scheduler = AdaptiveScheduler::new(6, 25.0).with_min_free_mib(u64::MAX);
        let first = scheduler.acquire().await;
        assert_eq!(scheduler.telemetry().heavy_limit, 1);
        assert!(timeout(Duration::from_millis(30), scheduler.acquire())
            .await
            .is_err());
        assert_eq!(scheduler.telemetry().heavy_queued, 0);
        drop(first);
        let _next = scheduler.acquire().await;
        assert_eq!(scheduler.telemetry().heavy_active, 1);
    }

    #[tokio::test]
    async fn six_heavy_jobs_and_light_bypass() {
        let scheduler = AdaptiveScheduler::new(2, 101.0).with_min_free_mib(0);
        let mut jobs = JoinSet::new();
        for _ in 0..6 {
            let s = scheduler.clone();
            jobs.spawn(async move {
                let mut spec = job("sleep 0.25");
                spec.class = JobClass::Heavy;
                s.run(spec).await.unwrap()
            });
        }
        let mut peak = 0;
        let mut bypass = false;
        while !jobs.is_empty() {
            let t = scheduler.telemetry();
            peak = peak.max(t.heavy_active);
            assert!(t.heavy_active <= 2);
            if !bypass && t.heavy_active == 2 && t.heavy_queued == 4 {
                let mut spec = job("printf light");
                spec.class = JobClass::Light;
                let result = scheduler.run(spec).await.unwrap();
                assert_eq!(result.stdout, "light");
                assert_eq!(scheduler.telemetry().total_completed, 1);
                bypass = true;
            }
            tokio::select! {
                Some(result)=jobs.join_next()=>{
                    let result=result.unwrap();
                    assert_eq!(result.exit_code,0,"{}",result.stderr);
                }
                _=sleep(Duration::from_millis(5))=>{}
            }
        }
        assert!(bypass);
        assert_eq!(peak, 2);
        let t = scheduler.telemetry();
        assert_eq!(
            (t.heavy_active, t.heavy_queued, t.total_completed),
            (0, 0, 7)
        );
    }

    async fn assert_gone(pid: libc::pid_t) {
        assert!(pid > 1);
        for _ in 0..100 {
            if unsafe { libc::kill(pid, 0) } == -1 {
                assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("pid {pid} still exists");
    }

    #[tokio::test]
    async fn timeout_kills_background_child() {
        let scheduler = AdaptiveScheduler::new(2, 25.0);
        let mut spec = job("sleep 30 & echo $!; wait");
        spec.timeout_secs = 1;
        let result = scheduler.run(spec).await.unwrap();
        assert!(result.timed_out);
        assert_eq!(result.exit_code, 124);
        assert_gone(result.stdout.trim().parse().unwrap()).await;
        assert_eq!(scheduler.telemetry().total_timed_out, 1);
    }

    #[tokio::test]
    async fn cancellation_releases_permit_and_kills_group() {
        let scheduler = AdaptiveScheduler::new(1, 25.0);
        let s = scheduler.clone();
        let name = format!("cancel-{}.pid", std::process::id());
        let mut spec = job("sleep 30 & echo $! > \"$PID_FILE\"; wait");
        spec.class = JobClass::Heavy;
        spec.env.insert("PID_FILE".into(), name.clone());
        let path = spec.cwd.join(name);
        let task = tokio::spawn(async move { s.run(spec).await });
        let pid = timeout(Duration::from_secs(4), async {
            loop {
                if let Some(pid) = fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                {
                    break pid;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        fs::remove_file(path).unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_gone(pid).await;
        assert_eq!(scheduler.telemetry().heavy_active, 0);
    }

    #[tokio::test]
    async fn optional_backends_or_direct_fallback() {
        let scheduler = AdaptiveScheduler::new(1, 25.0);
        let scope = systemd_scope_available().await;
        let bwrap = bubblewrap_available().await;
        eprintln!("systemd scope available={scope}, bubblewrap available={bwrap}");
        for (sandbox, available, mode) in
            [(true, bwrap, "bubblewrap"), (false, scope, "systemd-scope")]
        {
            let mut spec = job("printf '%s' \"$MESSAGE\"; printf err >&2");
            spec.env.insert("MESSAGE".into(), "ok".into());
            spec.sandbox = sandbox;
            spec.limits.memory_max_mib = Some(512);
            let r = scheduler.run(spec).await.unwrap();
            assert_eq!(r.isolation_used, if available { mode } else { "none" });
            assert_eq!(r.exit_code, 0, "{}", r.stderr);
            assert_eq!((r.stdout.as_str(), r.stderr.as_str()), ("ok", "err"));
        }
        if bwrap {
            let mut spec=job("test -w . && test ! -e ../Cargo.toml && test ! -e ../../Cargo.toml && test ! -w /etc");
            spec.sandbox = true;
            assert_eq!(scheduler.run(spec).await.unwrap().exit_code, 0);
        }
    }
}
