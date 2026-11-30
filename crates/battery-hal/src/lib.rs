//! On-demand battery power optimization.
//!
//! A port of my `battery_optimize.fish` into a library the control
//! centre can call from a button, deliberately **without** the parts that made
//! it a boot-time oneshot: no systemd unit, no polkit rule, no KDE power hook,
//! no `notify-send`. You run it when you want it.
//!
//! ## Two things this adds over the shell script
//!
//! 1. **Restore.** The script relied on a reboot to undo itself — reasonable
//!    for something triggered on AC-unplug, unacceptable for a button in an
//!    app you leave running. Every step records the previous value into
//!    [`SavedState`], which is persisted to disk so a restore still works
//!    after the app restarts.
//!
//! 2. **Runtime P/E-core detection** instead of hardcoded CPU indices — see
//!    [`topology`].
//!
//! ## Privileges
//!
//! Almost every write here needs root. Run unprivileged, the steps report
//! [`StepStatus::Denied`] individually rather than failing as a batch, so the
//! UI can show exactly what would need elevation. See [`Report::needs_root`].

pub mod steps;
pub mod sysfs;
pub mod topology;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use topology::Topology;

// ═══════════════════════════════════════════════════════════════════════════
// Configuration
// ═══════════════════════════════════════════════════════════════════════════

/// Tunables for one optimization run. Defaults reproduce the fish script's
/// hardcoded values exactly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub tlp: bool,
    pub epp: bool,
    pub epp_value: String,
    pub disable_turbo: bool,
    pub cap_freq: bool,
    pub max_freq_khz: u64,
    pub offline_p_cores: bool,
    pub limit_e_cores: bool,
    /// How many E-cores stay online. The script kept 10 of 16.
    pub e_cores_kept: usize,
    pub migrate_irqs: bool,
    /// Substrings matched against `/proc/interrupts` lines.
    pub irq_patterns: Vec<String>,
    pub cap_pl1: bool,
    pub pl1_watts: u32,
    pub pcie_aspm: bool,
    pub aspm_policy: String,
    pub powertop: bool,
    pub dgpu_power_down: bool,
    /// Tried in order; first one that succeeds wins.
    pub dgpu_acpi_paths: Vec<String>,
    pub pcie_runtime_pm: bool,
    pub nvme_runtime_pm: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            tlp: true,
            epp: true,
            epp_value: "power".into(),
            disable_turbo: true,
            cap_freq: true,
            max_freq_khz: 2_000_000,
            offline_p_cores: true,
            limit_e_cores: true,
            e_cores_kept: 10,
            migrate_irqs: true,
            irq_patterns: ["i915", "iwlwifi", "nvme", "snd", "enp"].map(String::from).to_vec(),
            cap_pl1: true,
            pl1_watts: 28,
            pcie_aspm: true,
            aspm_policy: "powersupersave".into(),
            powertop: true,
            dgpu_power_down: true,
            dgpu_acpi_paths: [
                "\\_SB.PC00.PEG2._PS3",
                "\\_SB.PC00.PEG0.PEGP._OFF",
                "\\_SB.PC00.PEG2.PEGP._OFF",
                "\\_SB.PC00.PEG1.PEGP._OFF",
            ]
            .map(String::from)
            .to_vec(),
            pcie_runtime_pm: true,
            nvme_runtime_pm: true,
        }
    }
}

impl Config {
    /// A deliberately mild preset: no core offlining, no frequency cap. Useful
    /// as a "quiet but still usable" middle setting, since the full profile
    /// leaves you on 1 P-core at 2 GHz.
    pub fn conservative() -> Self {
        Self {
            offline_p_cores: false,
            limit_e_cores: false,
            cap_freq: false,
            migrate_irqs: false,
            pl1_watts: 45,
            ..Self::default()
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Results
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepStatus {
    Ok,
    /// Feature absent, or step disabled in config — not a problem.
    Skipped,
    /// Needs root.
    Denied,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub name: String,
    pub status: StepStatus,
    pub detail: String,
}

impl StepResult {
    pub fn ok(name: &str, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status: StepStatus::Ok, detail: detail.into() }
    }
    pub fn skipped(name: &str, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status: StepStatus::Skipped, detail: detail.into() }
    }
    pub fn denied(name: &str, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status: StepStatus::Denied, detail: detail.into() }
    }
    pub fn failed(name: &str, detail: impl Into<String>) -> Self {
        Self { name: name.into(), status: StepStatus::Failed, detail: detail.into() }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub steps: Vec<StepResult>,
}

impl Report {
    pub fn count(&self, status: StepStatus) -> usize {
        self.steps.iter().filter(|s| s.status == status).count()
    }
    /// True if anything failed purely for lack of privileges — the signal for
    /// the UI to offer "retry as root" rather than "something broke".
    pub fn needs_root(&self) -> bool {
        self.count(StepStatus::Denied) > 0
    }
    pub fn summary(&self) -> String {
        format!(
            "{} applied, {} skipped, {} denied, {} failed",
            self.count(StepStatus::Ok),
            self.count(StepStatus::Skipped),
            self.count(StepStatus::Denied),
            self.count(StepStatus::Failed),
        )
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Saved state / restore
// ═══════════════════════════════════════════════════════════════════════════

/// Previous values captured before an optimization run.
///
/// Persisted to disk so restore survives an app restart — without that,
/// closing the GUI would strand the machine on 1 P-core until reboot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SavedState {
    /// sysfs path → prior contents.
    pub files: BTreeMap<String, String>,
    /// logical CPU → was it online.
    pub cpus: BTreeMap<usize, bool>,
}

impl SavedState {
    pub fn remember(&mut self, path: impl AsRef<Path>, value: Option<String>) {
        if let Some(v) = value {
            // Never overwrite: the first capture is the pre-run truth. A step
            // re-run before a restore must not record its own output.
            self.files.entry(path.as_ref().display().to_string()).or_insert(v);
        }
    }

    pub fn remember_cpu(&mut self, cpu: usize, online: Option<bool>) {
        if let Some(v) = online {
            self.cpus.entry(cpu).or_insert(v);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.cpus.is_empty()
    }
}

fn state_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("rgb-fan-controller").join("battery-saved-state.json")
}

// ═══════════════════════════════════════════════════════════════════════════
// Orchestration
// ═══════════════════════════════════════════════════════════════════════════

pub struct BatteryOptimizer {
    topo: Topology,
    saved: SavedState,
}

impl Default for BatteryOptimizer {
    fn default() -> Self {
        Self::new()
    }
}

impl BatteryOptimizer {
    pub fn new() -> Self {
        Self { topo: Topology::detect(), saved: Self::load_state().unwrap_or_default() }
    }

    pub fn topology(&self) -> &Topology {
        &self.topo
    }

    /// True if a previous run left changes that have not been restored.
    pub fn is_applied(&self) -> bool {
        !self.saved.is_empty()
    }

    /// Run the configured steps in the script's original order.
    pub fn apply(&mut self, cfg: &Config) -> Report {
        let mut steps = Vec::new();

        if cfg.tlp {
            steps.push(steps::tlp_battery_mode());
        }
        if cfg.epp {
            steps.push(steps::set_epp(&cfg.epp_value, &mut self.saved));
        }
        if cfg.disable_turbo {
            steps.push(steps::disable_turbo(&mut self.saved));
        }
        if cfg.cap_freq {
            steps.push(steps::cap_max_freq(cfg.max_freq_khz, &mut self.saved));
        }
        if cfg.offline_p_cores {
            steps.push(steps::offline_p_cores(&self.topo, &mut self.saved));
        }
        if cfg.limit_e_cores {
            steps.push(steps::limit_e_cores(&self.topo, cfg.e_cores_kept, &mut self.saved));
        }
        if cfg.migrate_irqs {
            steps.push(steps::migrate_irqs(&self.topo, cfg.e_cores_kept, &cfg.irq_patterns, &mut self.saved));
        }
        if cfg.cap_pl1 {
            steps.push(steps::cap_pl1(cfg.pl1_watts, &mut self.saved));
        }
        if cfg.pcie_aspm {
            steps.push(steps::pcie_aspm(&cfg.aspm_policy, &mut self.saved));
        }
        if cfg.powertop {
            steps.push(steps::powertop_autotune());
        }
        if cfg.dgpu_power_down {
            steps.push(steps::dgpu_power_down(&cfg.dgpu_acpi_paths));
        }
        if cfg.pcie_runtime_pm {
            steps.push(steps::pcie_runtime_pm(&mut self.saved));
        }
        if cfg.nvme_runtime_pm {
            steps.push(steps::nvme_runtime_pm(&mut self.saved));
        }

        self.persist_state();
        Report { steps }
    }

    /// Put back everything [`apply`](Self::apply) changed.
    ///
    /// CPUs are brought back online *before* per-policy files are rewritten:
    /// an offline CPU's `cpufreq` directory disappears, so restoring frequency
    /// caps first would silently skip every core that is currently down.
    pub fn restore(&mut self) -> Report {
        let mut steps = Vec::new();

        let cpu_outcomes: Vec<_> = self
            .saved
            .cpus
            .iter()
            .map(|(&cpu, &was_online)| topology::set_online(cpu, was_online))
            .collect();
        let cpu_denied = cpu_outcomes.iter().filter(|o| **o == sysfs::WriteOutcome::Denied).count();
        let cpu_failed = cpu_outcomes.iter().filter(|o| **o == sysfs::WriteOutcome::Failed).count();
        if !cpu_outcomes.is_empty() {
            let restored = cpu_outcomes.iter().filter(|o| **o == sysfs::WriteOutcome::Applied).count();
            steps.push(if cpu_denied > 0 && restored == 0 {
                StepResult::denied("CPUs restored", "permission denied")
            } else {
                StepResult::ok("CPUs restored", format!("{restored} threads"))
            });
        }

        let mut restored = 0usize;
        let mut denied = 0usize;
        let mut failed = 0usize;
        for (path, value) in &self.saved.files {
            match sysfs::write_str(path, value) {
                sysfs::WriteOutcome::Applied => restored += 1,
                sysfs::WriteOutcome::Denied => denied += 1,
                sysfs::WriteOutcome::Failed => failed += 1,
                // Absent: the knob disappeared (device gone) — nothing to
                // put back, and nothing worth keeping the state alive for.
                sysfs::WriteOutcome::Absent => {}
            }
        }
        if restored + denied + failed > 0 {
            steps.push(if denied > 0 && restored == 0 {
                StepResult::denied("Settings restored", "permission denied")
            } else {
                let mut detail = format!("{restored} values");
                if denied + failed > 0 {
                    detail.push_str(&format!(" ({denied} denied, {failed} failed)"));
                }
                StepResult::ok("Settings restored", detail)
            });
        }

        // Only forget the saved state if we actually managed to put it all
        // back (CPU onlining included); a denied or failed restore must keep
        // the ability to retry.
        if denied == 0 && failed == 0 && cpu_denied == 0 && cpu_failed == 0 {
            self.saved = SavedState::default();
            let _ = std::fs::remove_file(state_path());
        }

        if steps.is_empty() {
            steps.push(StepResult::skipped("Restore", "nothing to undo"));
        }
        Report { steps }
    }

    fn persist_state(&self) {
        let path = state_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(&self.saved) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    log::warn!("could not persist battery saved-state: {e}");
                }
            }
            Err(e) => log::warn!("could not serialize battery saved-state: {e}"),
        }
    }

    fn load_state() -> Option<SavedState> {
        let raw = std::fs::read_to_string(state_path()).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// Live readings
// ═══════════════════════════════════════════════════════════════════════════

/// A snapshot of the knobs this crate touches, for display without applying
/// anything. Cheap enough to poll.
#[derive(Debug, Clone, Default)]
pub struct BatteryStatus {
    pub on_ac: Option<bool>,
    pub charge_percent: Option<u64>,
    pub online_cpus: usize,
    pub total_cpus: usize,
    pub epp: Option<String>,
    pub turbo_disabled: Option<bool>,
    pub max_freq_khz: Option<u64>,
    pub pl1_watts: Option<f64>,
    pub aspm: Option<String>,
    /// Package power drawn over the sample window, in watts.
    pub package_watts: Option<f64>,
    /// Whole-system draw from the battery gauge, in watts. `None` on AC.
    pub system_watts: Option<f64>,
}

/// Find the AC/mains power_supply node and read its `online` value.
///
/// Naming isn't standardized across boards — this machine's is `AC0`, not
/// `AC` or `ACAD`. Scanning by prefix (mirroring `ec_hal::read_ac_status_sysfs`
/// exactly, so the two don't quietly disagree) is what actually works instead
/// of a hardcoded guess. Verified against real hardware 2026-07-22: a
/// hardcoded `AC`/`ACAD` check read `None` here despite being on AC power.
fn find_ac_online() -> Option<bool> {
    let entries = std::fs::read_dir("/sys/class/power_supply").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("AC") || name.starts_with("ADP") {
            if let Some(v) = sysfs::read_u64(entry.path().join("online")) {
                return Some(v == 1);
            }
        }
    }
    None
}

pub fn read_status() -> BatteryStatus {
    let total = topology::num_cpus();
    let online = (0..total).filter(|&c| topology::is_online(c) == Some(true)).count();

    BatteryStatus {
        on_ac: find_ac_online(),
        charge_percent: sysfs::read_u64("/sys/class/power_supply/BAT0/capacity"),
        online_cpus: online,
        total_cpus: total,
        epp: sysfs::read_str("/sys/devices/system/cpu/cpufreq/policy0/energy_performance_preference"),
        turbo_disabled: sysfs::read_u64("/sys/devices/system/cpu/intel_pstate/no_turbo").map(|v| v == 1),
        max_freq_khz: sysfs::read_u64("/sys/devices/system/cpu/cpufreq/policy0/scaling_max_freq"),
        pl1_watts: sysfs::read_u64("/sys/class/powercap/intel-rapl/intel-rapl:0/constraint_0_power_limit_uw")
            .map(|uw| uw as f64 / 1_000_000.0),
        aspm: sysfs::read_str("/sys/module/pcie_aspm/parameters/policy"),
        package_watts: None,
        system_watts: None,
    }
}

/// Sample CPU package power by differencing the RAPL energy counter.
///
/// **Blocks for `window`** — call it from the worker thread, never the UI
/// thread. Returns `None` if the counter is unreadable or wrapped.
pub fn sample_package_watts(window: std::time::Duration) -> Option<f64> {
    const ENERGY: &str = "/sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj";
    let start = sysfs::read_u64(ENERGY)?;
    std::thread::sleep(window);
    let end = sysfs::read_u64(ENERGY)?;
    let delta = end.checked_sub(start)?; // counter wrapped — skip this sample
    Some(delta as f64 / 1_000_000.0 / window.as_secs_f64())
}

/// Whole-system draw from the battery gauge. `None` while on AC, since
/// `current_now` reads zero (or reverses) when charging.
pub fn sample_system_watts() -> Option<f64> {
    let current_ua = sysfs::read_u64("/sys/class/power_supply/BAT0/current_now")?;
    let voltage_uv = sysfs::read_u64("/sys/class/power_supply/BAT0/voltage_now")?;
    if current_ua == 0 {
        return None;
    }
    Some((current_ua as f64 * voltage_uv as f64) / 1e12)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_state_keeps_first_capture() {
        let mut s = SavedState::default();
        s.remember("/x", Some("original".into()));
        s.remember("/x", Some("later".into()));
        assert_eq!(s.files["/x"], "original");
    }

    #[test]
    fn conservative_preset_leaves_cores_alone() {
        let c = Config::conservative();
        assert!(!c.offline_p_cores && !c.limit_e_cores && !c.cap_freq);
    }

    #[test]
    fn report_flags_root_requirement() {
        let r = Report { steps: vec![StepResult::denied("x", "nope")] };
        assert!(r.needs_root());
    }
}
