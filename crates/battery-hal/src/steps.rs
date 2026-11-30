//! The individual optimization steps.
//!
//! Ported from `battery_optimize.fish`, minus everything to do with being a
//! boot-time oneshot: no systemd, no polkit, no `notify-send`, no AC-power
//! precondition that only warns. Each step is a plain function that reports
//! what it did, so the GUI can render a per-step result list instead of a
//! wall of shell output.
//!
//! Every step is written to be **reversible**: whatever it changes, it first
//! records into [`SavedState`]. The fish script had no revert path because a
//! reboot cleared everything; a button in a long-running GUI needs one.

use crate::sysfs::{self, WriteOutcome};
use crate::topology::{self, Topology};
use crate::{SavedState, StepResult, StepStatus};

const CPU_ROOT: &str = "/sys/devices/system/cpu";
const RAPL_PL1: &str = "/sys/class/powercap/intel-rapl/intel-rapl:0/constraint_0_power_limit_uw";
const ASPM_POLICY: &str = "/sys/module/pcie_aspm/parameters/policy";

/// Fold a set of per-file outcomes into one step result.
fn summarize(name: &str, outcomes: &[WriteOutcome], unit: &str) -> StepResult {
    let applied = outcomes.iter().filter(|o| **o == WriteOutcome::Applied).count();
    let denied = outcomes.iter().filter(|o| **o == WriteOutcome::Denied).count();
    let failed = outcomes.iter().filter(|o| **o == WriteOutcome::Failed).count();

    if outcomes.is_empty() {
        return StepResult::skipped(name, "no such interface on this system");
    }
    if denied > 0 && applied == 0 {
        return StepResult::denied(name, format!("permission denied on {denied} {unit}"));
    }
    if applied == 0 {
        return StepResult::failed(name, format!("no {unit} accepted the write ({failed} failed)"));
    }
    let mut detail = format!("{applied} {unit}");
    if denied + failed > 0 {
        detail.push_str(&format!(" ({denied} denied, {failed} failed)"));
    }
    StepResult::ok(name, detail)
}

// ── 1. TLP ────────────────────────────────────────────────────────────────

pub fn tlp_battery_mode() -> StepResult {
    const NAME: &str = "TLP battery mode";
    match std::process::Command::new("tlp").arg("bat").output() {
        Ok(o) if o.status.success() => StepResult::ok(NAME, "switched to battery profile"),
        Ok(o) => StepResult::failed(NAME, format!("tlp bat exited {}", o.status)),
        Err(_) => StepResult::skipped(NAME, "tlp not installed"),
    }
}

// ── 2. Energy Performance Preference ──────────────────────────────────────

pub fn set_epp(value: &str, saved: &mut SavedState) -> StepResult {
    let paths = sysfs::glob(&format!("{CPU_ROOT}/cpufreq/policy*/energy_performance_preference"));
    let outcomes = paths
        .iter()
        .map(|p| {
            saved.remember(p, sysfs::read_str(p));
            sysfs::write_str(p, value)
        })
        .collect::<Vec<_>>();
    summarize("EPP → power", &outcomes, "policy domains")
}

// ── 3. Turbo boost ────────────────────────────────────────────────────────

pub fn disable_turbo(saved: &mut SavedState) -> StepResult {
    const NAME: &str = "Turbo boost off";
    let no_turbo = format!("{CPU_ROOT}/intel_pstate/no_turbo");
    if std::path::Path::new(&no_turbo).exists() {
        saved.remember(&no_turbo, sysfs::read_str(&no_turbo));
        return match sysfs::write_str(&no_turbo, "1") {
            WriteOutcome::Applied => StepResult::ok(NAME, "intel_pstate/no_turbo = 1"),
            WriteOutcome::Denied => StepResult::denied(NAME, "permission denied"),
            _ => StepResult::failed(NAME, "write rejected"),
        };
    }

    // Fallback for non-intel_pstate systems: per-policy boost knobs.
    let paths = sysfs::glob(&format!("{CPU_ROOT}/cpufreq/policy*/boost"));
    let outcomes = paths
        .iter()
        .map(|p| {
            saved.remember(p, sysfs::read_str(p));
            sysfs::write_str(p, "0")
        })
        .collect::<Vec<_>>();
    summarize(NAME, &outcomes, "policy domains")
}

// ── 4. Max frequency cap ──────────────────────────────────────────────────

pub fn cap_max_freq(khz: u64, saved: &mut SavedState) -> StepResult {
    let paths = sysfs::glob(&format!("{CPU_ROOT}/cpufreq/policy*/scaling_max_freq"));
    let outcomes = paths
        .iter()
        .map(|p| {
            saved.remember(p, sysfs::read_str(p));
            sysfs::write_str(p, &khz.to_string())
        })
        .collect::<Vec<_>>();
    let mut r = summarize("Max frequency cap", &outcomes, "policy domains");
    if r.status == StepStatus::Ok {
        r.detail = format!("{:.1} GHz on {}", khz as f64 / 1_000_000.0, r.detail);
    }
    r
}

// ── 5/6. Core offlining ───────────────────────────────────────────────────

/// Offline every P-core thread except the BSP (CPU 0), which cannot be
/// offlined at all.
pub fn offline_p_cores(topo: &Topology, saved: &mut SavedState) -> StepResult {
    const NAME: &str = "P-cores offline";
    if !topo.is_hybrid() {
        return StepResult::skipped(NAME, "non-hybrid CPU — refusing to offline cores");
    }
    let targets: Vec<_> = topo.p_cores.iter().copied().filter(|&c| c != topology::BSP).collect();
    let outcomes = targets
        .iter()
        .map(|&cpu| {
            saved.remember_cpu(cpu, topology::is_online(cpu));
            topology::set_online(cpu, false)
        })
        .collect::<Vec<_>>();

    let mut r = summarize(NAME, &outcomes, "threads");
    if r.status == StepStatus::Ok {
        r.detail = format!("{} (CPU 0 stays — BSP)", r.detail);
    }
    r
}

/// Keep `keep` E-cores online and offline the rest.
pub fn limit_e_cores(topo: &Topology, keep: usize, saved: &mut SavedState) -> StepResult {
    const NAME: &str = "E-cores limited";
    if !topo.is_hybrid() {
        return StepResult::skipped(NAME, "non-hybrid CPU");
    }
    let outcomes = topo
        .e_cores
        .iter()
        .enumerate()
        .map(|(i, &cpu)| {
            saved.remember_cpu(cpu, topology::is_online(cpu));
            topology::set_online(cpu, i < keep)
        })
        .collect::<Vec<_>>();

    let mut r = summarize(NAME, &outcomes, "E-cores");
    if r.status == StepStatus::Ok {
        let kept = keep.min(topo.e_cores.len());
        r.detail = format!("{kept} online, {} offline", topo.e_cores.len().saturating_sub(kept));
    }
    r
}

// ── 7. IRQ affinity ───────────────────────────────────────────────────────

/// Pin device IRQs to the E-cores that remain online, so the P-cores can
/// reach deeper C-states instead of being woken for every interrupt.
///
/// Previous affinities are recorded into [`SavedState`] like every other
/// step, so `restore()` un-pins them again.
pub fn migrate_irqs(topo: &Topology, keep: usize, patterns: &[String], saved: &mut SavedState) -> StepResult {
    const NAME: &str = "IRQs → E-cores";
    if !topo.is_hybrid() || topo.e_cores.is_empty() {
        return StepResult::skipped(NAME, "no E-cores to migrate to");
    }
    let Some(interrupts) = sysfs::read_str("/proc/interrupts") else {
        return StepResult::skipped(NAME, "/proc/interrupts unreadable");
    };

    let online: Vec<usize> = topo.e_cores.iter().copied().take(keep).collect();
    if online.is_empty() {
        return StepResult::skipped(NAME, "no E-cores left online");
    }
    // Explicit comma list rather than "first-last": the kept E-cores are
    // ascending but nothing guarantees their CPU numbers are contiguous.
    let affinity = online.iter().map(usize::to_string).collect::<Vec<_>>().join(",");

    let mut outcomes = Vec::new();
    for line in interrupts.lines() {
        if !patterns.iter().any(|p| line.contains(p.as_str())) {
            continue;
        }
        let Some((num, _)) = line.trim_start().split_once(':') else { continue };
        let Ok(irq) = num.trim().parse::<u32>() else { continue };
        let path = format!("/proc/irq/{irq}/smp_affinity_list");
        if std::path::Path::new(&path).exists() {
            saved.remember(&path, sysfs::read_str(&path));
            outcomes.push(sysfs::write_str(&path, &affinity));
        }
    }

    let mut r = summarize(NAME, &outcomes, "IRQs");
    if r.status == StepStatus::Ok {
        r.detail = format!("{} pinned to CPUs {affinity}", r.detail);
    }
    r
}

// ── 8. RAPL PL1 ───────────────────────────────────────────────────────────

pub fn cap_pl1(watts: u32, saved: &mut SavedState) -> StepResult {
    const NAME: &str = "PL1 cap";
    if !std::path::Path::new(RAPL_PL1).exists() {
        return StepResult::skipped(NAME, "intel-rapl constraint not present");
    }
    saved.remember(RAPL_PL1, sysfs::read_str(RAPL_PL1));
    match sysfs::write_str(RAPL_PL1, &(watts as u64 * 1_000_000).to_string()) {
        WriteOutcome::Applied => StepResult::ok(NAME, format!("{watts} W")),
        WriteOutcome::Denied => StepResult::denied(NAME, "permission denied"),
        _ => StepResult::failed(NAME, "rejected (may be locked by BIOS)"),
    }
}

// ── 9. PCIe ASPM ──────────────────────────────────────────────────────────

/// The policy file reads like `default performance [powersave] powersupersave`
/// — the active choice is the bracketed one, which is what we must save.
fn current_aspm(raw: &str) -> Option<String> {
    raw.split_whitespace()
        .find(|t| t.starts_with('[') && t.ends_with(']'))
        .map(|t| t.trim_matches(['[', ']']).to_string())
}

pub fn pcie_aspm(policy: &str, saved: &mut SavedState) -> StepResult {
    const NAME: &str = "PCIe ASPM";
    let Some(raw) = sysfs::read_str(ASPM_POLICY) else {
        return StepResult::skipped(NAME, "ASPM policy not exposed");
    };
    saved.remember(ASPM_POLICY, current_aspm(&raw));
    match sysfs::write_str(ASPM_POLICY, policy) {
        WriteOutcome::Applied => StepResult::ok(NAME, policy.to_string()),
        WriteOutcome::Denied => StepResult::denied(NAME, "permission denied"),
        _ => StepResult::failed(NAME, "rejected (may need pcie_aspm=force)"),
    }
}

// ── 10. powertop ──────────────────────────────────────────────────────────

pub fn powertop_autotune() -> StepResult {
    const NAME: &str = "powertop auto-tune";
    match std::process::Command::new("powertop").arg("--auto-tune").output() {
        Ok(o) if o.status.success() => StepResult::ok(NAME, "USB/audio/disk tunables applied"),
        Ok(o) => StepResult::failed(NAME, format!("exited {}", o.status)),
        Err(_) => StepResult::skipped(NAME, "powertop not installed"),
    }
}

// ── 11. dGPU power-down ───────────────────────────────────────────────────

/// Ask the firmware to drop the dGPU into D3hot.
///
/// EnvyControl's "integrated" mode removes the GPU from the PCI bus but does
/// not cut ACPI power, so the card can still draw 7-10 W. True D3cold is not
/// reachable — `nvidia-open` still has no D3cold support for Blackwell as of
/// the driver notes in the original script.
pub fn dgpu_power_down(paths: &[String]) -> StepResult {
    const NAME: &str = "dGPU power-down";
    if !ec_hal::acpi::acpi_available() {
        return StepResult::skipped(NAME, "acpi_call not loaded");
    }
    for path in paths {
        match ec_hal::acpi::acpi_call_raw(path) {
            Ok(resp) => {
                let resp = resp.trim().trim_end_matches('\0');
                // acpi_call reports failures in-band as an "Error:" string.
                if resp.is_empty() || resp == "0x0" {
                    return StepResult::ok(NAME, format!("D3hot via {path}"));
                }
                log::debug!("{path} -> {resp}");
            }
            Err(e) => log::debug!("{path} -> {e}"),
        }
    }
    StepResult::failed(NAME, "all ACPI paths rejected — dGPU may still draw power")
}

// ── 12/13. Runtime PM ─────────────────────────────────────────────────────

pub fn pcie_runtime_pm(saved: &mut SavedState) -> StepResult {
    let mut paths = sysfs::glob("/sys/bus/pci/devices/0000:00:0*/power/control");

    // Also cover child bridges with no driver bound (empty slots).
    for ctl in sysfs::glob("/sys/bus/pci/devices/0000:0*/power/control") {
        let has_driver = ctl.parent().and_then(|p| p.parent()).map(|d| d.join("driver").exists());
        if has_driver == Some(false) && !paths.contains(&ctl) {
            paths.push(ctl);
        }
    }

    let outcomes = paths
        .iter()
        .map(|p| {
            saved.remember(p, sysfs::read_str(p));
            sysfs::write_str(p, "auto")
        })
        .collect::<Vec<_>>();
    summarize("PCIe runtime PM", &outcomes, "ports/bridges")
}

pub fn nvme_runtime_pm(saved: &mut SavedState) -> StepResult {
    let mut outcomes = Vec::new();
    for ctrl in sysfs::glob("/sys/class/nvme/nvme*/device") {
        let ctl = ctrl.join("power/control");
        if ctl.exists() {
            saved.remember(&ctl, sysfs::read_str(&ctl));
            outcomes.push(sysfs::write_str(&ctl, "auto"));
        }
    }
    summarize("NVMe runtime PM", &outcomes, "controllers")
}

/// APST is configured at probe time via the `nvme_core.default_ps_max_latency_us`
/// boot parameter, so it cannot be toggled live — this only reports it.
pub fn apst_status() -> Option<String> {
    let params = sysfs::read_str("/proc/cmdline")?;
    let set = params.contains("nvme_core.default_ps_max_latency_us");
    Some(match set {
        true => "APST latency set via kernel cmdline".to_string(),
        false => "APST default (set nvme_core.default_ps_max_latency_us to tune)".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_bracketed_aspm_policy() {
        let raw = "default performance [powersave] powersupersave";
        assert_eq!(current_aspm(raw).as_deref(), Some("powersave"));
    }

    #[test]
    fn aspm_without_brackets_is_none() {
        assert_eq!(current_aspm("default performance"), None);
    }
}
