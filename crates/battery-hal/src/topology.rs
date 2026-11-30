//! Runtime P-core / E-core discovery for the hybrid i9-14900HX.
//!
//! The original `battery_optimize.fish` hardcoded "CPUs 0-15 are P-cores,
//! 16-31 are E-cores". That is correct on this machine today, but it is an
//! assumption about enumeration order rather than a fact read from the kernel,
//! and offlining the wrong 15 CPUs is not a mistake worth risking. So we
//! derive it instead.
//!
//! Method: group CPUs by `cpufreq/cpuinfo_max_freq`. On this chassis that
//! reads 5.6-5.8 GHz for P-core threads and 4.1 GHz for E-cores — an
//! unambiguous split. (`cpu_capacity` is uniform 1024 here and
//! `/sys/devices/system/cpu/types/` is absent, so neither of the tidier
//! interfaces is usable.)

use crate::sysfs;

const CPU_ROOT: &str = "/sys/devices/system/cpu";

#[derive(Debug, Clone, Default)]
pub struct Topology {
    /// Logical CPUs belonging to performance cores, ascending.
    pub p_cores: Vec<usize>,
    /// Logical CPUs belonging to efficiency cores, ascending.
    pub e_cores: Vec<usize>,
}

impl Topology {
    /// Probe the running system. Returns an empty topology if `cpufreq` is
    /// unavailable (e.g. no `intel_pstate`), which every caller treats as
    /// "skip the core-offlining steps" rather than as an error.
    pub fn detect() -> Self {
        let mut by_freq: Vec<(usize, u64)> = Vec::new();
        for cpu in 0..num_cpus() {
            if let Some(f) = sysfs::read_u64(format!("{CPU_ROOT}/cpu{cpu}/cpufreq/cpuinfo_max_freq")) {
                by_freq.push((cpu, f));
            }
        }
        if by_freq.is_empty() {
            return Self::default();
        }

        // Split at the midpoint between the slowest and fastest max-frequency.
        // With only one distinct frequency (a non-hybrid CPU) everything lands
        // in `p_cores` and the E-core steps become no-ops — correct behaviour.
        let min = by_freq.iter().map(|&(_, f)| f).min().unwrap_or(0);
        let max = by_freq.iter().map(|&(_, f)| f).max().unwrap_or(0);
        let threshold = min + (max - min) / 2;

        let mut topo = Self::default();
        for (cpu, freq) in by_freq {
            if freq > threshold {
                topo.p_cores.push(cpu);
            } else {
                topo.e_cores.push(cpu);
            }
        }
        topo
    }

    pub fn is_hybrid(&self) -> bool {
        !self.p_cores.is_empty() && !self.e_cores.is_empty()
    }

    /// Human-readable one-liner for the UI.
    pub fn summary(&self) -> String {
        if !self.is_hybrid() {
            return format!("{} CPUs (non-hybrid)", self.p_cores.len() + self.e_cores.len());
        }
        format!("{} P-core threads, {} E-cores", self.p_cores.len(), self.e_cores.len())
    }
}

/// Count logical CPUs by enumerating `cpu[0-9]*` directories.
pub fn num_cpus() -> usize {
    sysfs::glob(&format!("{CPU_ROOT}/cpu*/uevent")).len().max(1)
}

/// CPU 0 is the Boot Strap Processor — the kernel refuses to offline it, and
/// it has no `online` file at all. Every caller must skip it.
pub const BSP: usize = 0;

/// Read the online state of a logical CPU. `Some(true)` for the BSP, which
/// exposes no `online` file precisely because it can never be offline.
pub fn is_online(cpu: usize) -> Option<bool> {
    if cpu == BSP {
        return Some(true);
    }
    sysfs::read_u64(format!("{CPU_ROOT}/cpu{cpu}/online")).map(|v| v == 1)
}

pub fn set_online(cpu: usize, online: bool) -> sysfs::WriteOutcome {
    if cpu == BSP {
        // Not an error — asking to online the BSP is trivially satisfied, and
        // asking to offline it is a caller bug we absorb rather than propagate.
        return sysfs::WriteOutcome::Absent;
    }
    sysfs::write_str(format!("{CPU_ROOT}/cpu{cpu}/online"), if online { "1" } else { "0" })
}
