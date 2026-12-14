//! Linux pressure-aware command execution. Isolation is best effort.
//! Check backend availability before submitting jobs that require isolation.
pub mod cgroup;
pub mod pressure;
pub mod scheduler;

pub use cgroup::{bubblewrap_available, systemd_scope_available, IsolationMode, ResourceLimits};
pub use pressure::SystemPressure;
pub use scheduler::{AdaptiveScheduler, ExecResult, ExecSpec, JobClass, Telemetry};
