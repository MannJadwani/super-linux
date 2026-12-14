use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, sync::OnceCell, time::timeout};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceLimits {
    pub memory_high_mib: Option<u64>,
    pub memory_max_mib: Option<u64>,
    pub cpu_quota_percent: Option<u32>,
    pub tasks_max: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IsolationMode {
    None,
    SystemdScope,
    Bubblewrap,
}

impl IsolationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SystemdScope => "systemd-scope",
            Self::Bubblewrap => "bubblewrap",
        }
    }
}

fn scope(limits: &ResourceLimits) -> Command {
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--scope", "--quiet", "-p", "MemoryAccounting=yes"]);
    for property in [
        limits.memory_high_mib.map(|v| format!("MemoryHigh={v}M")),
        limits.memory_max_mib.map(|v| format!("MemoryMax={v}M")),
        limits.cpu_quota_percent.map(|v| format!("CPUQuota={v}%")),
        limits.tasks_max.map(|v| format!("TasksMax={v}")),
    ]
    .into_iter()
    .flatten()
    {
        cmd.arg("-p").arg(property);
    }
    cmd.arg("--");
    cmd
}

fn bubblewrap() -> Command {
    let mut cmd = Command::new("bwrap");
    cmd.args([
        "--die-with-parent",
        "--unshare-all",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]);
    for dir in ["/usr", "/lib", "/lib64", "/bin", "/etc", "/nix"] {
        if Path::new(dir).exists() {
            cmd.args(["--ro-bind", dir, dir]);
        }
    }
    cmd
}

// Keep the post-fork hook limited to async-signal-safe syscalls.
fn configure(cmd: &mut Command, limits: &ResourceLimits) {
    let memory = limits.memory_max_mib.map(|m| m.saturating_mul(1024 * 1024));
    let tasks = limits.tasks_max.map(u64::from);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            for (resource, value) in [(libc::RLIMIT_AS, memory), (libc::RLIMIT_NPROC, tasks)] {
                if let Some(value) = value {
                    let mut limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::getrlimit(resource, &mut limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    limit.rlim_cur = limit.rlim_cur.min(value as libc::rlim_t);
                    limit.rlim_max = limit.rlim_cur;
                    if libc::setrlimit(resource, &limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
            }
            Ok(())
        });
    }
}

pub(crate) struct ProcessGroup(pub libc::pid_t);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: the child became its own group leader before exec.
            unsafe {
                libc::killpg(self.0, libc::SIGKILL);
            }
        }
    }
}

async fn probe(mut cmd: Command) -> bool {
    configure(&mut cmd, &ResourceLimits::default());
    let Ok(mut child) = cmd
        .arg("/bin/true")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let _group = ProcessGroup(child.id().unwrap() as libc::pid_t);
    matches!(timeout(Duration::from_secs(3),child.wait()).await, Ok(Ok(status)) if status.success())
}

pub async fn systemd_scope_available() -> bool {
    static AVAILABLE: OnceCell<bool> = OnceCell::const_new();
    *AVAILABLE
        .get_or_init(|| probe(scope(&ResourceLimits::default())))
        .await
}

pub async fn bubblewrap_available() -> bool {
    static AVAILABLE: OnceCell<bool> = OnceCell::const_new();
    *AVAILABLE
        .get_or_init(|| async {
            let mut cmd = bubblewrap();
            cmd.arg("--");
            probe(cmd).await
        })
        .await
}

/// Missing backends fall back to direct execution. Never retry a started job.
pub async fn build_command(
    mode: IsolationMode,
    cwd: &Path,
    argv: &[String],
    limits: &ResourceLimits,
    env: &BTreeMap<String, String>,
) -> io::Result<(Command, IsolationMode)> {
    let Some(program) = argv.first().filter(|s| !s.is_empty()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
    };
    let cwd = cwd.canonicalize()?;
    let (mut cmd, used) = match mode {
        IsolationMode::SystemdScope if systemd_scope_available().await => {
            let mut cmd = scope(limits);
            cmd.args(argv);
            (cmd, mode)
        }
        IsolationMode::Bubblewrap if bubblewrap_available().await => {
            if cwd.parent().is_none()
                || [
                    "/usr", "/lib", "/lib64", "/bin", "/etc", "/nix", "/dev", "/proc", "/sys",
                ]
                .iter()
                .any(|p| cwd.starts_with(p))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unsafe workspace",
                ));
            }
            let mut cmd = bubblewrap();
            // Apply job settings inside the sandbox, never to the wrapper itself.
            for (name, value) in env {
                cmd.arg("--setenv").arg(name).arg(value);
            }
            cmd.arg("--bind")
                .arg(&cwd)
                .arg(&cwd)
                .arg("--chdir")
                .arg(&cwd)
                .arg("--")
                .args(argv);
            (cmd, mode)
        }
        _ => {
            let mut cmd = Command::new(program);
            cmd.args(&argv[1..]);
            (cmd, IsolationMode::None)
        }
    };
    if used != IsolationMode::Bubblewrap {
        cmd.envs(env);
    }
    cmd.current_dir(cwd);
    if used == IsolationMode::SystemdScope {
        configure(&mut cmd, &ResourceLimits::default());
    } else {
        configure(&mut cmd, limits);
    }
    Ok((cmd, used))
}
