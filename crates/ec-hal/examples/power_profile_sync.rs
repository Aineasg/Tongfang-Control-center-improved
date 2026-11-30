//! Mirrors the EC's active mode onto power-profiles-daemon, and enforces a
//! power-saving state while on battery.
//!
//! Runs for the whole session under
//! `system/systemd/control-center-power-profile-sync.service` (a `--user`
//! unit). Needs `control-center-hw-perms.service` to have made the sysfs
//! files it writes non-root — see `system/README.md`.
//!
//! ## Two EC registers, not one
//!
//! Neither register alone sees every way the mode can change:
//! - mode byte (0x8D) tracks the GUI's writes, but the chassis button
//!   never touches it.
//! - marker (0x6A/0x6B) tracks the chassis button, but goes stale on
//!   software writes.
//!
//! So both are polled as one combined state, and whichever actually
//! *changed* wins — see `decide_transition`.
//!
//! Reads use `pread` at fixed offsets, never `EcController`'s window API:
//! a full 256-byte read costs ~223ms (the `ec_sys` debugfs handler
//! busy-waits per byte) versus ~1ms for the 3 bytes needed here. A change
//! must read identical twice before it's acted on, so a torn read can't
//! flap the profile.
//!
//! ## Other sources of change
//!
//! Anything else can call `powerprofilesctl` too — the shell's own power
//! menu, most often. A slow pass (`RECONCILE_INTERVAL`) compares the live
//! profile against the one last applied here and **adopts** a mismatch
//! rather than overwriting it; forcing it back instead meant a profile
//! picked in the shell got silently reverted seconds later.
//!
//! It compares against the last *applied* profile rather than re-deriving
//! one from EC state, because re-deriving is mode-byte-first — and a stale
//! mode byte would then keep "correcting" away every button press.
//!
//! ## Battery mode
//!
//! `power-saver` alone is only an EPP hint to the CPU governor on this
//! system (`intel_pstate`, no real `PlatformDriver`), so it can still
//! turbo. On battery this also caps `scaling_max_freq`, takes most cores
//! offline, drops the panel to `BATTERY_REFRESH_HZ`, sets PCIe ASPM to
//! `powersave` and shortens the audio codec's idle timeout. EC-driven mode
//! changes are ignored entirely until AC returns.
//!
//! No GPU tuning: this machine runs iGPU-only, so the dGPU isn't even
//! enumerated.
//!
//! ## Restoring without corrupting
//!
//! Record-what-you-overwrote breaks here: if the daemon is killed while on
//! battery, the next run records the *battery* values as the originals and
//! restores to those forever. So where a setting has a fixed hardware
//! "off" value, restore targets that instead — `cpuinfo_max_freq`, the
//! panel's highest advertised mode. ASPM and the audio timeout have no
//! such anchor, so they fall back to a known default if the captured value
//! is already the battery one (`capture_restore_value`), with
//! `install_shutdown_handler` covering the ordinary restart case.

use ec_hal::EcController;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Set from the `SIGTERM`/`SIGINT` handler, polled by the main loop.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_terminate(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Reverts battery mode on a normal stop/restart. Can't help against
/// `SIGKILL`, which is why the restores anchor to hardware values too.
fn install_shutdown_handler() {
    // SAFETY: the handler only performs an atomic store, which is
    // async-signal-safe; it touches no allocator, lock or FILE state.
    unsafe {
        libc::signal(libc::SIGTERM, on_terminate as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_terminate as *const () as libc::sighandler_t);
    }
}

/// Duplicated from `ec_hal`'s private copy rather than widening that
/// crate's API for one caller — keep in sync by hand.
const EC_SYS_IO_PATH: &str = "/sys/kernel/debug/ec/ec0/io";

/// 0x8D, mirror of `EC_ADDR_MANUAL_FAN_CTRL`. Tracks software writes.
const EC_FAN_MODE_OFFSET: u64 = app_config::fan::EC_FAN_MODE as u64;

/// Two-byte marker the chassis button drives.
const EC_MARKER_OFFSET: u64 = 0x6A;

/// Worst case ~2x this before acting, thanks to the debounce — still
/// imperceptible, and affordable only because each read is ~1ms.
const POLL_INTERVAL: Duration = Duration::from_millis(40);

/// Coarse on purpose: each pass spawns a subprocess and a D-Bus round
/// trip. `POLL_INTERVAL` is what makes an EC change feel instant.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);

/// A power-source change counts only once it has held this long. On
/// 2026-10-26 a plugged-in charger read as battery every 2-9 s; acting on
/// single reads swapped 60/240 Hz and hot-plugged 22 cores each time, so
/// the panel strobed and the desktop froze.
const AC_SETTLE: Duration = Duration::from_secs(5);

/// Holds the committed AC/battery state until a new raw reading has been
/// stable for `AC_SETTLE`. The first reading commits at once (startup).
struct AcDebounce {
    committed: Option<bool>,
    candidate: bool,
    since: Instant,
}

impl AcDebounce {
    fn new(now: Instant) -> Self {
        Self { committed: None, candidate: true, since: now }
    }

    fn update(&mut self, raw_on_ac: bool, now: Instant) -> bool {
        let Some(committed) = self.committed else {
            self.committed = Some(raw_on_ac);
            self.candidate = raw_on_ac;
            return raw_on_ac;
        };
        if raw_on_ac != self.candidate {
            self.candidate = raw_on_ac;
            self.since = now;
        }
        if self.candidate != committed && now.duration_since(self.since) >= AC_SETTLE {
            self.committed = Some(self.candidate);
            return self.candidate;
        }
        committed
    }
}

/// (fan-mode byte, power-profiles-daemon profile name, human label).
/// Fan-mode bit layout: `app_config::fan::FanMode`.
const MODE_BYTE_MAP: &[(u8, &str, &str)] = &[
    (0x00, "balanced", "Balanced"),
    (0x10, "performance", "Turbo"),
    (0xA0, "power-saver", "Office"),
];

/// `23 23` is absent on purpose: it reports AC/battery state, not a mode
/// the button selects. Battery mode reads it separately.
const MARKER_MAP: &[((u8, u8), &str, &str)] =
    &[((0x2D, 0x2D), "power-saver", "Office"), ((0x91, 0x91), "performance", "Turbo")];

/// 2.1GHz, in `scaling_max_freq`'s kHz.
const BATTERY_MAX_FREQ_KHZ: u64 = 2_100_000;

/// Discovered fresh each call, since battery mode changes which CPUs are
/// online. Never runs in the poll path, so the `read_dir` is free.
fn cpu_scaling_max_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return paths;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // "cpu0", "cpu1", ... not "cpufreq"/"cpuidle", which sit here too.
        if !name.starts_with("cpu") || !name["cpu".len()..].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // Check `online` rather than racing `cpufreq`'s directory
        // teardown, which briefly still exists after offlining. cpu0 has
        // no `online` file, so absent means online.
        let online_path = entry.path().join("online");
        let is_online = std::fs::read_to_string(&online_path).map(|s| s.trim() == "1").unwrap_or(true);
        if !is_online {
            continue;
        }
        let path = entry.path().join("cpufreq/scaling_max_freq");
        if path.exists() {
            paths.push(path);
        }
    }
    paths
}

fn read_khz(path: &PathBuf) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Best-effort per core: one stuck core shouldn't leave the rest uncapped.
fn apply_cpu_cap() -> Vec<(PathBuf, u64)> {
    let mut saved = Vec::new();
    for path in cpu_scaling_max_paths() {
        let Some(original) = read_khz(&path) else {
            log::error!("power_profile_sync: could not read {}", path.display());
            continue;
        };
        match std::fs::write(&path, BATTERY_MAX_FREQ_KHZ.to_string()) {
            Ok(()) => saved.push((path, original)),
            Err(e) => log::error!(
                "power_profile_sync: could not write {} (needs \
                 control-center-hw-perms.service — see system/README.md): {e}",
                path.display()
            ),
        }
    }
    saved
}

/// Battery-side counterpart to the reconciliation pass.
fn reassert_cpu_cap(capped: &[(PathBuf, u64)]) {
    for (path, _original) in capped {
        if read_khz(path) != Some(BATTERY_MAX_FREQ_KHZ) {
            log::warn!(
                "power_profile_sync: {} drifted from the battery cap — reapplying",
                path.display()
            );
            if let Err(e) = std::fs::write(path, BATTERY_MAX_FREQ_KHZ.to_string()) {
                log::error!("power_profile_sync: could not reapply cap to {}: {e}", path.display());
            }
        }
    }
}

fn restore_cpu_freqs(saved: &[(PathBuf, u64)]) {
    for (path, original) in saved {
        // `original` is only right if it was uncapped when read; one
        // incomplete restore poisons every later cycle. `cpuinfo_max_freq`
        // can't be, and nothing else here writes `scaling_max_freq`.
        let max_path = path.with_file_name("cpuinfo_max_freq");
        let target = read_khz(&max_path).unwrap_or(*original);
        if let Err(e) = std::fs::write(path, target.to_string()) {
            log::error!("power_profile_sync: could not restore {}: {e}", path.display());
            continue;
        }
        if read_khz(path) != Some(target) {
            log::warn!(
                "power_profile_sync: wrote {target} to {} to restore it, but the read-back doesn't match",
                path.display()
            );
        }
    }
}

/// `/sys/module/pcie_aspm/parameters/policy` reads like
/// `[default] performance powersave powersupersave ` — the bracketed word
/// is the active one.
const ASPM_POLICY_PATH: &str = "/sys/module/pcie_aspm/parameters/policy";

fn current_aspm_policy() -> Option<String> {
    let text = std::fs::read_to_string(ASPM_POLICY_PATH).ok()?;
    text.split_whitespace().find_map(|w| Some(w.strip_prefix('[')?.strip_suffix(']')?.to_string()))
}

/// HD-audio codec idle power-save timeout, in seconds — `0` disables it.
/// Checked live on this hardware: readable/writable once
/// `control-center-hw-perms.service` covers it (root:root 0644 by default).
const AUDIO_POWER_SAVE_PATH: &str = "/sys/module/snd_hda_intel/parameters/power_save";

/// Battery values, and what to restore if the captured "original" already
/// equals one (meaning an earlier run died before restoring). Fallbacks:
/// `default` is a real ASPM policy; 10 is this kernel's
/// `CONFIG_SND_HDA_POWER_SAVE_DEFAULT`, unoverridden by `modprobe.d`.
const ASPM_BATTERY_VALUE: &str = "powersave";
const ASPM_FALLBACK_VALUE: &str = "default";
const AUDIO_BATTERY_VALUE: &str = "1";
const AUDIO_FALLBACK_VALUE: &str = "10";

/// Refuses to record the battery value as if it were the user's.
fn capture_restore_value(current: Option<String>, battery_value: &str, fallback: &str, what: &str) -> String {
    match current {
        Some(v) if v != battery_value => v,
        Some(_) => {
            log::warn!(
                "power_profile_sync: {what} was already at the battery setting ({battery_value}) \
                 before battery mode started — a previous run must have been killed without \
                 restoring, so falling back to {fallback} rather than making it permanent"
            );
            fallback.to_string()
        }
        None => {
            log::warn!("power_profile_sync: could not read {what}, will restore it to {fallback}");
            fallback.to_string()
        }
    }
}

/// Every P-core but cpu0's (the kernel refuses to offline cpu0, and cpu1
/// is its HT sibling). P-cores leak more than E-cores even when idle, and
/// one is plenty for the light workloads battery mode targets.
const BATTERY_OFFLINE_P_CORES: &[u32] = &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// Upper half of the E-cores (cpu16-31 are E-cores, one thread each).
const BATTERY_OFFLINE_E_CORES: &[u32] = &[24, 25, 26, 27, 28, 29, 30, 31];

fn cpu_online_path(cpu: u32) -> PathBuf {
    PathBuf::from(format!("/sys/devices/system/cpu/cpu{cpu}/online"))
}

/// Returns only the CPUs actually taken offline, so restore can't try to
/// re-enable one that never went down.
fn offline_cores(cpus: &[u32]) -> Vec<u32> {
    let mut offlined = Vec::new();
    for &cpu in cpus {
        match std::fs::write(cpu_online_path(cpu), "0") {
            Ok(()) => offlined.push(cpu),
            Err(e) => log::error!(
                "power_profile_sync: could not offline cpu{cpu} (needs control-center-hw-perms.service \
                 to cover cpu*/online — see system/README.md): {e}"
            ),
        }
    }
    offlined
}

/// Brings CPUs back online and re-asserts their hardware max — the kernel
/// normally resets the policy on hotplug, but don't assume it.
fn online_cores(cpus: &[u32]) {
    for &cpu in cpus {
        let online_path = cpu_online_path(cpu);
        if let Err(e) = std::fs::write(&online_path, "1") {
            log::error!("power_profile_sync: could not bring cpu{cpu} back online: {e}");
            continue;
        }
        let max_path = PathBuf::from(format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/cpuinfo_max_freq"));
        let scaling_path = PathBuf::from(format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_max_freq"));
        if let Some(max) = read_khz(&max_path) {
            if let Err(e) = std::fs::write(&scaling_path, max.to_string()) {
                log::error!("power_profile_sync: could not uncap cpu{cpu} after bringing it back online: {e}");
            }
        }
    }
}

/// The built-in panel only; an attached external monitor is left alone.
///
/// `restore_refresh` is the panel's highest *advertised* rate, not the one
/// active at capture time — otherwise a daemon killed on battery leaves
/// 60Hz behind for the next run to record as "the original", forever.
struct EdpMonitor {
    name: String,
    resolution: String,
    restore_refresh: String,
}

/// A `hyprctl` pointed at the running Hyprland, found at call time.
///
/// Inheriting `HYPRLAND_INSTANCE_SIGNATURE` does NOT work (2026-09-23):
/// with linger on, this unit starts at boot, the ExecStartPre releases it at
/// login, and Hyprland only imports its signature into the --user
/// manager after that — so the process never had it, `hyprctl monitors`
/// failed, and the panel stayed at 300Hz on battery. A Hyprland restart
/// would stale an inherited one the same way. So: keep the inherited
/// signature only while its socket exists, else take the newest live
/// `$XDG_RUNTIME_DIR/hypr/<sig>/.socket.sock`.
fn hyprctl() -> Command {
    let mut cmd = Command::new("hyprctl");
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    let hypr = runtime.join("hypr");
    let inherited_ok = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
        .is_some_and(|sig| hypr.join(sig).join(".socket.sock").exists());
    if !inherited_ok {
        let newest = std::fs::read_dir(&hypr).ok().and_then(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().join(".socket.sock").exists())
                .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name())))
                .max_by_key(|(mtime, _)| *mtime)
                .map(|(_, sig)| sig)
        });
        if let Some(sig) = newest {
            cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
        }
    }
    cmd.env("XDG_RUNTIME_DIR", runtime);
    cmd
}

fn current_edp_monitor() -> Option<EdpMonitor> {
    let output = hyprctl().arg("monitors").output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_edp_monitor(&String::from_utf8_lossy(&output.stdout))
}

/// Split out so the string handling is testable without a compositor.
fn parse_edp_monitor(text: &str) -> Option<EdpMonitor> {
    let mut in_edp_block = false;
    let mut name = String::new();
    let mut resolution = String::new();
    let mut active_refresh = String::new();
    let mut modes_line = String::new();

    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Monitor ") {
            let n = rest.split_whitespace().next().unwrap_or("");
            in_edp_block = n.starts_with("eDP");
            if in_edp_block {
                name = n.to_string();
            }
            continue;
        }
        if !in_edp_block {
            continue;
        }
        if let Some(modes) = t.strip_prefix("availableModes: ") {
            modes_line = modes.to_string();
        } else if let Some((res_rate, _pos)) = t.split_once(" at ") {
            if let Some((res, rate)) = res_rate.split_once('@') {
                resolution = res.to_string();
                active_refresh = rate.to_string();
            }
        }
    }

    if name.is_empty() || resolution.is_empty() {
        return None;
    }

    // `availableModes: 2560x1600@240.00Hz 2560x1600@60.00Hz`
    let restore_refresh = modes_line
        .split_whitespace()
        .filter_map(|m| m.strip_prefix(&format!("{resolution}@"))?.strip_suffix("Hz"))
        .filter_map(|hz| hz.parse::<f64>().ok().map(|v| (v, hz)))
        .max_by(|(a, _), (b, _)| a.total_cmp(b))
        .map(|(_, hz)| hz.to_string())
        .unwrap_or(active_refresh);

    Some(EdpMonitor { name, resolution, restore_refresh })
}

/// Hyprland 0.56's config is Lua, so `hyprctl keyword monitor` no longer
/// works ("can't work with non-legacy parsers"). Passing only
/// `output`/`mode` leaves scale, position and VRR untouched.
fn set_edp_refresh(mon: &EdpMonitor, refresh: &str) {
    let lua = format!(
        r#"hl.monitor({{ output = "{}", mode = "{}@{}" }})"#,
        mon.name, mon.resolution, refresh
    );
    match hyprctl().args(["eval", &lua]).status() {
        Ok(s) if s.success() => {}
        Ok(s) => log::error!("power_profile_sync: `hyprctl eval {lua}` exited with {s}"),
        Err(e) => log::error!("power_profile_sync: could not run hyprctl: {e}"),
    }
}

/// Lowers the ceiling for when the screen is actually updating; VRR
/// already handles the idle case on its own.
const BATTERY_REFRESH_HZ: &str = "60";

/// Everything battery mode changes, so it can all be reverted together.
///
/// Deliberately untouched, by request: WiFi, Bluetooth and the r8125 NIC.
/// Also checked and left as-is: USB autosuspend and NVMe APST were already
/// at sane defaults.
struct BatteryState {
    cpu_freqs: Vec<(PathBuf, u64)>,
    offlined_cpus: Vec<u32>,
    aspm_policy: String,
    audio_power_save: String,
    edp_monitor: Option<EdpMonitor>,
}

fn apply_battery_savings() -> BatteryState {
    // Offline first: an offlined core's `cpufreq` directory disappears,
    // so `apply_cpu_cap` then naturally only caps what's left.
    let mut offlined_cpus = offline_cores(BATTERY_OFFLINE_P_CORES);
    offlined_cpus.extend(offline_cores(BATTERY_OFFLINE_E_CORES));

    let cpu_freqs = apply_cpu_cap();

    let aspm_policy = capture_restore_value(
        current_aspm_policy(),
        ASPM_BATTERY_VALUE,
        ASPM_FALLBACK_VALUE,
        "PCIe ASPM policy",
    );
    if let Err(e) = std::fs::write(ASPM_POLICY_PATH, ASPM_BATTERY_VALUE) {
        log::error!("power_profile_sync: could not set PCIe ASPM to {ASPM_BATTERY_VALUE}: {e}");
    }

    let audio_power_save = capture_restore_value(
        std::fs::read_to_string(AUDIO_POWER_SAVE_PATH).ok().map(|s| s.trim().to_string()),
        AUDIO_BATTERY_VALUE,
        AUDIO_FALLBACK_VALUE,
        "audio codec power_save",
    );
    if let Err(e) = std::fs::write(AUDIO_POWER_SAVE_PATH, AUDIO_BATTERY_VALUE) {
        log::error!("power_profile_sync: could not set audio codec power_save: {e}");
    }

    let edp_monitor = current_edp_monitor();
    if let Some(mon) = &edp_monitor {
        set_edp_refresh(mon, BATTERY_REFRESH_HZ);
    } else {
        log::warn!("power_profile_sync: could not find an eDP monitor via hyprctl, leaving refresh rate alone");
    }

    log::info!(
        "power_profile_sync: on battery — offlined {} core(s), capped remaining {} to {:.1}GHz, PCIe \
         ASPM -> powersave, audio codec idle timeout -> 1s, panel refresh -> {}Hz",
        offlined_cpus.len(),
        cpu_freqs.len(),
        BATTERY_MAX_FREQ_KHZ as f64 / 1_000_000.0,
        BATTERY_REFRESH_HZ
    );

    BatteryState { cpu_freqs, offlined_cpus, aspm_policy, audio_power_save, edp_monitor }
}

fn restore_battery_savings(state: &BatteryState) {
    // Topology first, then settings — mirrors `apply_battery_savings`.
    online_cores(&state.offlined_cpus);
    restore_cpu_freqs(&state.cpu_freqs);

    if let Err(e) = std::fs::write(ASPM_POLICY_PATH, &state.aspm_policy) {
        log::error!("power_profile_sync: could not restore PCIe ASPM policy: {e}");
    }
    if let Err(e) = std::fs::write(AUDIO_POWER_SAVE_PATH, &state.audio_power_save) {
        log::error!("power_profile_sync: could not restore audio codec power_save: {e}");
    }
    if let Some(mon) = &state.edp_monitor {
        set_edp_refresh(mon, &mon.restore_refresh);
    }

    log::info!(
        "power_profile_sync: AC restored — brought {} core(s) back online, reverted the freq cap on \
         {} more, and restored ASPM/audio/panel refresh",
        state.offlined_cpus.len(),
        state.cpu_freqs.len()
    );
}

/// One poll's worth of EC state, cheap to compare/copy.
#[derive(Clone, Copy, PartialEq, Eq)]
struct EcState {
    mode_byte: u8,
    marker: (u8, u8),
}

/// Balanced's first marker byte shows up as both 0x2B and 0x4B.
fn marker_profile(marker: (u8, u8)) -> Option<(&'static str, &'static str)> {
    match marker {
        (0x2B, _) | (0x4B, _) => Some(("balanced", "Balanced (marker)")),
        _ => MARKER_MAP.iter().find(|(m, _, _)| *m == marker).map(|&(_, p, l)| (p, l)),
    }
}

/// Startup only: with no previous state, "which register changed" is
/// unanswerable and the two can legitimately disagree. Break the tie with
/// the live `powerprofilesctl` value, else prefer the marker.
fn decide_initial(cur: EcState) -> Option<(&'static str, &'static str)> {
    let from_mode = MODE_BYTE_MAP.iter().find(|(b, _, _)| *b == cur.mode_byte).map(|&(_, p, l)| (p, l));
    let from_marker = marker_profile(cur.marker);

    if from_mode == from_marker {
        return from_mode; // Agree (including both None) — no ambiguity.
    }

    if let Some(actual) = current_system_profile() {
        if from_mode.is_some_and(|(p, _)| p == actual) {
            return from_mode;
        }
        if from_marker.is_some_and(|(p, _)| p == actual) {
            return from_marker;
        }
    }

    from_marker.or(from_mode)
}

/// Keys on whichever register actually *changed*. "Mode byte first,
/// always" would be wrong: it can sit at a stale-but-valid value while
/// only the marker moves, which is exactly the chassis button's case.
fn decide_transition(prev: Option<EcState>, cur: EcState) -> Option<(&'static str, &'static str)> {
    let Some(prev) = prev else {
        return decide_initial(cur);
    };

    if prev.mode_byte != cur.mode_byte {
        if let Some(&(_, profile, label)) = MODE_BYTE_MAP.iter().find(|(b, _, _)| *b == cur.mode_byte) {
            return Some((profile, label));
        }
    }
    if prev.marker != cur.marker {
        if let Some(hit) = marker_profile(cur.marker) {
            return Some(hit);
        }
    }
    None
}

/// `None` means "can't tell, don't act" — never evidence of drift.
fn current_system_profile() -> Option<String> {
    let output = Command::new("powerprofilesctl").arg("get").output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// No `notify-send` here: the shell already pops up its own on the D-Bus
/// signal, whatever triggered it.
fn set_profile(profile: &str, label: &str) {
    let ok = Command::new("powerprofilesctl")
        .args(["set", profile])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !ok {
        log::error!("power_profile_sync: `powerprofilesctl set {profile}` failed");
        return;
    }
    log::info!("power_profile_sync: EC mode -> {label}, system profile -> {profile}");
}

/// Logged when the chassis button's handler (`_Q83` -> `PMSF`) aborts on
/// an Nvidia dGPU ACPI device (`NPCF`) that doesn't resolve on some boots.
/// Decided during early ACPI table parsing, so nothing here causes it.
///
/// On those boots the marker write never happens and this line is the only
/// evidence of a press. But it is NOT exclusive to them: the marker write
/// and the `NPCF` calls are separate statements in the same method, so a
/// press can update the marker *and* still abort. Acting on both then
/// double-counts every press — see `pending_fallback`.
const PMSF_ABORT_MARKER: &str = "Aborting method \\_SB.PC00.LPCB.EC0.PMSF due to previous error";

/// How long to wait for the marker/mode-byte path to claim a press before
/// assuming it won't. Not tied to the 40ms poll: the EC itself can take
/// ~1s to update the registers after a press, and the two signals arrive
/// in either order. Only costs anything on boots where the registers never
/// move at all, which is the only case this fallback is for.
const FALLBACK_GRACE: Duration = Duration::from_secs(2);

/// A press already handled by the marker path suppresses fallbacks for this
/// long afterwards. Needed because the two signals arrive out of order: the
/// marker is read on the next poll (~40ms), while the abort line comes
/// through `journalctl -f`'s pipe about a second later. Cancelling a
/// *pending* fallback therefore isn't enough — by the time one is queued
/// the real path has usually already fired, leaving nothing to cancel, and
/// the queued rotation lands on top of a correct result.
const FALLBACK_SUPPRESS: Duration = Duration::from_secs(2);

/// The rotation the button cycles through. Only used by the fallback,
/// which can't tell which profile the press asked for — that died with the
/// aborted method — so it advances one step instead.
const BUTTON_CYCLE: &[(&str, &str)] =
    &[("power-saver", "Office"), ("balanced", "Balanced"), ("performance", "Turbo")];

fn next_in_cycle(current: Option<(&'static str, &'static str)>) -> (&'static str, &'static str) {
    let idx = current
        .and_then(|(p, _)| BUTTON_CYCLE.iter().position(|(cp, _)| *cp == p))
        .map(|i| (i + 1) % BUTTON_CYCLE.len())
        .unwrap_or(0);
    BUTTON_CYCLE[idx]
}

/// Profile name -> the static pair reconciliation needs in order to adopt it.
fn profile_label(profile: &str) -> Option<(&'static str, &'static str)> {
    BUTTON_CYCLE.iter().find(|(p, _)| *p == profile).copied()
}

/// One `()` per press. Debounced here, not in the caller: a single press
/// can log the line more than once via the `_Qxx` cascade.
fn spawn_pmsf_abort_watcher() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let child = Command::new("journalctl")
            .args(["-k", "-f", "-n", "0", "--no-pager"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                log::error!(
                    "power_profile_sync: could not spawn `journalctl -k -f` for the PMSF-abort \
                     fallback (physical button won't work until this is fixed): {e}"
                );
                return;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            log::error!("power_profile_sync: journalctl child had no stdout, PMSF-abort fallback disabled");
            return;
        };
        log::info!("power_profile_sync: PMSF-abort fallback watcher started (journalctl -k -f)");
        let mut last_sent = Instant::now() - Duration::from_secs(3600);
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains(PMSF_ABORT_MARKER) && last_sent.elapsed() >= Duration::from_millis(500) {
                last_sent = Instant::now();
                let _ = tx.send(());
            }
        }
        let _ = child.wait();
        log::warn!("power_profile_sync: journalctl -k -f exited, PMSF-abort fallback no longer active");
    });
    rx
}

fn read_state(ec_io: &File) -> Option<EcState> {
    let mut mode_byte = [0u8; 1];
    let mut marker = [0u8; 2];
    ec_io.read_at(&mut mode_byte, EC_FAN_MODE_OFFSET).ok()?;
    ec_io.read_at(&mut marker, EC_MARKER_OFFSET).ok()?;
    Some(EcState { mode_byte: mode_byte[0], marker: (marker[0], marker[1]) })
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let ec = EcController::new(None);
    let (ready, errors) = ec.check_requirements();
    if !ready {
        log::error!("power_profile_sync: requirements not met, exiting: {errors:?}");
        std::process::exit(1);
    }

    let ec_io = match File::open(EC_SYS_IO_PATH) {
        Ok(f) => f,
        Err(e) => {
            log::error!("power_profile_sync: could not open {EC_SYS_IO_PATH}: {e}");
            std::process::exit(1);
        }
    };

    log::info!(
        "power_profile_sync: watching EC mode byte ({EC_FAN_MODE_OFFSET:#04x}) + marker \
         ({EC_MARKER_OFFSET:#04x}/{:#04x}), polling every {}ms",
        EC_MARKER_OFFSET + 1,
        POLL_INTERVAL.as_millis()
    );

    let mut last_state: Option<EcState> = None;
    // Deliberately separate from `last_state`: reconciliation checks
    // against what was applied, never against a profile re-derived from EC
    // state. See the module docs.
    let mut last_applied_profile: Option<(&'static str, &'static str)> = None;
    let mut pending: Option<EcState> = None;
    let mut last_reconcile = Instant::now();
    // While `Some`, the EC logic below is bypassed entirely.
    let mut battery_state: Option<BatteryState> = None;
    let mut ac_debounce = AcDebounce::new(Instant::now());

    // Fallback for boots where the button's handler never writes the
    // marker — see `PMSF_ABORT_MARKER`.
    let pmsf_abort_rx = spawn_pmsf_abort_watcher();
    // Held for `FALLBACK_GRACE`, cancelled if the marker path claims the
    // same press first.
    let mut pending_fallback: Option<Instant> = None;
    // When the marker/mode-byte path last acted, so a late-arriving
    // fallback for that same press can be discarded — see
    // `FALLBACK_SUPPRESS`.
    let mut last_real_change: Option<Instant> = None;
    // Latches so the on-battery profile check doesn't retry every tick.
    let mut profile_drift_reported = false;

    install_shutdown_handler();

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            if let Some(state) = &battery_state {
                log::info!("power_profile_sync: shutting down while on battery — reverting first");
                restore_battery_savings(state);
            }
            log::info!("power_profile_sync: exiting");
            return;
        }

        // Drained unconditionally so presses made on battery don't fire
        // late once AC returns.
        let mut new_fallback_press = false;
        while pmsf_abort_rx.try_recv().is_ok() {
            new_fallback_press = true;
        }
        // Discard a fallback for a press the marker path already handled:
        // it arrives ~1s late, so the real change has usually landed first.
        if new_fallback_press && last_real_change.is_some_and(|t| t.elapsed() < FALLBACK_SUPPRESS) {
            new_fallback_press = false;
        }
        if new_fallback_press && pending_fallback.is_none() {
            pending_fallback = Some(Instant::now());
        }

        // Read once, used by both the battery check and the mode logic.
        let current_ec_state = read_state(&ec_io);

        // Enter battery mode on either signal, leave only when both
        // agree: uncapping while still unplugged is the failure that
        // matters, staying capped a moment too long isn't.
        let marker_says_battery = current_ec_state.is_some_and(|s| s.marker == (0x23, 0x23));
        let on_ac = ac_debounce.update(ec.is_on_ac() && !marker_says_battery, Instant::now());

        match (on_ac, battery_state.take()) {
            (false, None) => {
                // Profile BEFORE the savings, because those take cores
                // offline: power-profiles-daemon writes EPP for every
                // cpufreq policy and fails the whole call with EBUSY if
                // any of them belongs to an offline core, so setting it
                // afterwards never succeeds.
                set_profile("power-saver", "Battery");
                last_applied_profile = Some(("power-saver", "Battery"));
                profile_drift_reported = false;
                battery_state = Some(apply_battery_savings());
            }
            (false, Some(state)) => {
                battery_state = Some(state); // still on battery — keep holding it
            }
            (true, Some(state)) => {
                // Resume from a clean slate: `last_state` went stale while
                // battery mode was bypassing the logic below.
                restore_battery_savings(&state);
                last_state = None;
                last_reconcile = Instant::now();
            }
            (true, None) => {} // normal AC operation
        }

        if let Some(state) = &battery_state {
            if last_reconcile.elapsed() >= RECONCILE_INTERVAL {
                last_reconcile = Instant::now();
                reassert_cpu_cap(&state.cpu_freqs);
                // Correcting drift here can't work while cores are offline
                // (see the EBUSY note at battery entry), so try once and
                // then leave it — `reassert_cpu_cap` above is the
                // enforcement that actually matters, the profile is only
                // an EPP hint.
                if !profile_drift_reported && current_system_profile().as_deref() != Some("power-saver") {
                    log::warn!("power_profile_sync: system profile drifted off battery power-saver — correcting once");
                    set_profile("power-saver", "Battery");
                    profile_drift_reported = true;
                }
            }
            pending_fallback = None; // the button is inert on battery
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }

        match current_ec_state {
            Some(state) => {
                // Debounce: only act once the same combined state has been
                // read twice in a row.
                if pending != Some(state) {
                    pending = Some(state);
                } else if last_state != Some(state) {
                    match decide_transition(last_state, state) {
                        Some((profile, label)) => {
                            set_profile(profile, label);
                            last_applied_profile = Some((profile, label));
                            // This press is claimed — cancel any queued
                            // fallback, and suppress one arriving late.
                            pending_fallback = None;
                            last_real_change = Some(Instant::now());
                        }
                        None => log::debug!(
                            "power_profile_sync: EC state (mode={:#04x}, marker={:02x} {:02x}) has \
                             no mapped power profile, leaving as-is",
                            state.mode_byte,
                            state.marker.0,
                            state.marker.1
                        ),
                    }
                    last_state = Some(state);
                }
            }
            None => log::warn!("power_profile_sync: could not read EC state this cycle"),
        }

        // Grace period elapsed uncancelled: the marker really is frozen
        // for this press, so rotate.
        if pending_fallback.is_some_and(|t| t.elapsed() >= FALLBACK_GRACE) {
            let (profile, base_label) = next_in_cycle(last_applied_profile);
            let label = format!("{base_label} (PMSF fallback)");
            set_profile(profile, &label);
            last_applied_profile = Some((profile, base_label));
            pending_fallback = None;
        }

        if last_reconcile.elapsed() >= RECONCILE_INTERVAL {
            last_reconcile = Instant::now();
            if let Some((expected_profile, label)) = last_applied_profile {
                match current_system_profile() {
                    // Something else set a valid profile — usually the
                    // user, in the shell's own popup. Adopt it; forcing it
                    // back meant silently reverting their pick.
                    Some(actual) if actual != expected_profile => {
                        if let Some((profile, adopted_label)) = profile_label(&actual) {
                            log::info!(
                                "power_profile_sync: system profile is \"{actual}\" (was tracking \
                                 \"{expected_profile}\" for EC mode {label}) — treating this as a \
                                 deliberate pick, not fighting it"
                            );
                            last_applied_profile = Some((profile, adopted_label));
                        } else {
                            log::warn!(
                                "power_profile_sync: system profile drifted to unrecognized \
                                 \"{actual}\" (expected \"{expected_profile}\" for EC mode {label}) \
                                 — correcting"
                            );
                            set_profile(expected_profile, label);
                        }
                    }
                    Some(_) => {}
                    None => log::debug!(
                        "power_profile_sync: could not read current system profile for reconciliation"
                    ),
                }
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real `hyprctl monitors` output, trimmed to the parsed fields.
    const HYPRCTL_240HZ: &str = "\
Monitor eDP-1 (ID 0):
\t2560x1600@240.00000 at 0x0
\tdescription: BOE NE160QDM-NZL
\tscale: 1.6
\tvrr: true
\tavailableModes: 2560x1600@240.00Hz 2560x1600@60.00Hz ";

    /// The state a killed-on-battery daemon leaves behind.
    const HYPRCTL_60HZ: &str = "\
Monitor eDP-1 (ID 0):
\t2560x1600@60.00000 at 0x0
\tdescription: BOE NE160QDM-NZL
\tscale: 1.6
\tvrr: true
\tavailableModes: 2560x1600@240.00Hz 2560x1600@60.00Hz ";

    #[test]
    fn ac_bounces_never_switch_mode() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut d = AcDebounce::new(t0);
        assert!(d.update(true, at(0)), "first reading commits at once");
        // The 10-26 pattern: battery reads 1-4 s apart, never 5 s steady.
        for (ms, raw) in [(1000, false), (2500, true), (3000, false), (7000, true), (8000, false), (12000, true)] {
            assert!(d.update(raw, at(ms)), "bounce at {ms} ms must not leave AC");
        }
        assert!(d.update(true, at(30000)));
    }

    #[test]
    fn a_real_unplug_switches_after_settle() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut d = AcDebounce::new(t0);
        d.update(true, at(0));
        assert!(d.update(false, at(100)));
        assert!(d.update(false, at(5000)), "4.9 s is not settled yet");
        assert!(!d.update(false, at(5100)), "5 s steady on battery switches");
        assert!(!d.update(true, at(6000)), "replug must settle too");
        assert!(d.update(true, at(11000)));
        let mut d = AcDebounce::new(t0);
        assert!(!d.update(false, at(0)), "starting on battery commits at once");
    }

    #[test]
    fn parses_name_and_resolution() {
        let mon = parse_edp_monitor(HYPRCTL_240HZ).expect("should find eDP-1");
        assert_eq!(mon.name, "eDP-1");
        assert_eq!(mon.resolution, "2560x1600");
    }

    #[test]
    fn restore_refresh_is_the_highest_advertised_mode() {
        let mon = parse_edp_monitor(HYPRCTL_240HZ).expect("should find eDP-1");
        assert_eq!(mon.restore_refresh, "240.00");
    }

    /// Parsing while already at 60Hz must still yield 240, or a daemon
    /// killed on battery makes 60Hz permanent.
    #[test]
    fn restore_refresh_ignores_the_currently_active_rate() {
        let mon = parse_edp_monitor(HYPRCTL_60HZ).expect("should find eDP-1");
        assert_eq!(mon.restore_refresh, "240.00");
    }

    #[test]
    fn falls_back_to_active_rate_when_modes_are_missing() {
        let text = "Monitor eDP-1 (ID 0):\n\t2560x1600@240.00000 at 0x0\n\tscale: 1.6";
        let mon = parse_edp_monitor(text).expect("should find eDP-1");
        assert_eq!(mon.restore_refresh, "240.00000");
    }

    #[test]
    fn ignores_non_edp_outputs() {
        let text = "\
Monitor DP-1 (ID 1):
\t3840x2160@60.00000 at 0x0
\tavailableModes: 3840x2160@60.00Hz ";
        assert!(parse_edp_monitor(text).is_none());
    }

    /// An external display must not leak its modes into the panel's.
    #[test]
    fn picks_the_edp_block_when_another_output_is_attached() {
        let text = format!("Monitor DP-1 (ID 1):\n\t3840x2160@60.00000 at 0x0\n\tavailableModes: 3840x2160@60.00Hz \n{HYPRCTL_240HZ}");
        let mon = parse_edp_monitor(&text).expect("should find eDP-1");
        assert_eq!(mon.name, "eDP-1");
        assert_eq!(mon.restore_refresh, "240.00");
    }

    #[test]
    fn button_cycle_advances_and_wraps() {
        assert_eq!(next_in_cycle(Some(("power-saver", "Office"))).0, "balanced");
        assert_eq!(next_in_cycle(Some(("balanced", "Balanced"))).0, "performance");
        assert_eq!(next_in_cycle(Some(("performance", "Turbo"))).0, "power-saver");
        // Unknown/absent current state starts at the top of the rotation.
        assert_eq!(next_in_cycle(None).0, "power-saver");
        assert_eq!(next_in_cycle(Some(("Battery", "Battery"))).0, "power-saver");
    }

    #[test]
    fn capture_keeps_a_genuine_pre_battery_value() {
        let got = capture_restore_value(Some("10".into()), AUDIO_BATTERY_VALUE, AUDIO_FALLBACK_VALUE, "audio");
        assert_eq!(got, "10");
    }

    /// Observed for real: the audio timeout was found at 1s while on AC.
    #[test]
    fn capture_refuses_to_record_the_battery_value() {
        let got = capture_restore_value(
            Some(AUDIO_BATTERY_VALUE.into()),
            AUDIO_BATTERY_VALUE,
            AUDIO_FALLBACK_VALUE,
            "audio",
        );
        assert_eq!(got, AUDIO_FALLBACK_VALUE);

        let got = capture_restore_value(
            Some(ASPM_BATTERY_VALUE.into()),
            ASPM_BATTERY_VALUE,
            ASPM_FALLBACK_VALUE,
            "aspm",
        );
        assert_eq!(got, ASPM_FALLBACK_VALUE);
    }

    #[test]
    fn capture_falls_back_when_the_value_is_unreadable() {
        let got = capture_restore_value(None, ASPM_BATTERY_VALUE, ASPM_FALLBACK_VALUE, "aspm");
        assert_eq!(got, ASPM_FALLBACK_VALUE);
    }

    /// Guards against a mix-up like "balanced" landing as "performance".
    #[test]
    fn marker_values_map_to_the_confirmed_profiles() {
        assert_eq!(marker_profile((0x2D, 0x2D)).unwrap().0, "power-saver");
        assert_eq!(marker_profile((0x4B, 0x55)).unwrap().0, "balanced");
        assert_eq!(marker_profile((0x91, 0x91)).unwrap().0, "performance");
        // `23 23` is AC/battery state, not a selectable mode.
        assert!(marker_profile((0x23, 0x23)).is_none());
    }
}
