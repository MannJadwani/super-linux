use serde::{Deserialize, Serialize};
use std::fs;

pub const DEFAULT_PSI_THRESHOLD: f64 = 25.0;
pub const DEFAULT_MIN_FREE_MIB: u64 = 2048;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SystemPressure {
    pub mem_total_mib: u64,
    pub mem_available_mib: u64,
    pub swap_total_mib: u64,
    pub swap_free_mib: u64,
    pub mem_psi_some_avg10: f64,
    pub cpu_psi_some_avg10: f64,
    pub io_psi_some_avg10: f64,
}

fn some_avg10(raw: &str) -> Option<f64> {
    raw.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "some" {
            return None;
        }
        fields.find_map(|v| v.strip_prefix("avg10=")?.parse().ok())
    })
}

fn psi(path: &str) -> f64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| some_avg10(&s))
        .unwrap_or_default()
}

impl SystemPressure {
    pub fn read() -> Self {
        let mut p = Self::from_meminfo(&fs::read_to_string("/proc/meminfo").unwrap_or_default());
        p.mem_psi_some_avg10 = psi("/proc/pressure/memory");
        p.cpu_psi_some_avg10 = psi("/proc/pressure/cpu");
        p.io_psi_some_avg10 = psi("/proc/pressure/io");
        p
    }

    fn from_meminfo(raw: &str) -> Self {
        let mut p = Self::default();
        for line in raw.lines() {
            let mut fields = line.split_whitespace();
            let dest = match fields.next() {
                Some("MemTotal:") => &mut p.mem_total_mib,
                Some("MemAvailable:") => &mut p.mem_available_mib,
                Some("SwapTotal:") => &mut p.swap_total_mib,
                Some("SwapFree:") => &mut p.swap_free_mib,
                _ => continue,
            };
            *dest = fields
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or_default()
                / 1024;
        }
        p
    }

    pub fn recommended_heavy_concurrency(&self, configured_max: usize) -> usize {
        self.limit(configured_max, DEFAULT_PSI_THRESHOLD, DEFAULT_MIN_FREE_MIB)
    }

    pub(crate) fn limit(&self, max: usize, threshold: f64, min_free_mib: u64) -> usize {
        if self.mem_psi_some_avg10 > threshold || self.mem_available_mib < min_free_mib {
            1
        } else {
            max.max(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_linux_pressure() {
        let p = SystemPressure::read();
        assert!(p.mem_total_mib > 0 && p.mem_available_mib <= p.mem_total_mib);
        assert!(p.swap_free_mib <= p.swap_total_mib);
        for kind in ["memory", "cpu", "io"] {
            let raw = fs::read_to_string(format!("/proc/pressure/{kind}")).unwrap();
            assert!((0.0..=100.0).contains(&some_avg10(&raw).unwrap()));
        }
    }

    #[test]
    fn parsing_and_pressure_limits() {
        let mut p = SystemPressure::from_meminfo(
            "MemTotal: 8388608 kB\nMemAvailable: 4194304 kB\nSwapTotal: 2048 kB\nSwapFree: 1024 kB",
        );
        assert_eq!(
            (
                p.mem_total_mib,
                p.mem_available_mib,
                p.swap_total_mib,
                p.swap_free_mib
            ),
            (8192, 4096, 2, 1)
        );
        assert_eq!(p.recommended_heavy_concurrency(6), 6);
        p.mem_psi_some_avg10 = some_avg10("full avg10=0.00\nsome avg60=1 avg10=26.5").unwrap();
        assert_eq!(p.recommended_heavy_concurrency(6), 1);
        p.mem_psi_some_avg10 = 0.0;
        p.mem_available_mib = 1024;
        assert_eq!(p.recommended_heavy_concurrency(6), 1);
    }
}
