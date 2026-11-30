//! Embedded Controller interface for fan + power control.
//!
//! Ported from `core/ec_controller.py`. Uses `acpi_call` (via `/proc/acpi/call`)
//! to write fan mode, custom PWM curves, CPU power limits (PL1/PL2/PL4/tau)
//! and battery charge limit, and `ec_sys` (via `/sys/kernel/debug/ec/ec0/io`)
//! to read RPM/temperature.
//!
//! All write paths validate their arguments against the safety limits defined
//! in `app_config::fan` before touching the EC, so this layer is safe to
//! expose to the GUI.
//!
//! ⚠️ Every register address here is chassis-specific (Tongfang/AiStone
//! X6RP57TW). Do not "correct" them against generic kernel-driver addresses —
//! see `app_config::fan` module docs for why.

/// Raw `/proc/acpi/call` transport. Public so sibling hal crates can invoke
/// AML methods outside the `WMBC` fan/power path (see `battery-hal`'s dGPU
/// power-down) without re-implementing the file I/O and sudo fallback.
pub mod acpi;

use std::collections::HashMap;
use std::fs;
use std::process::Command;

use app_config::fan::{self, FanMode};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EcError {
    #[error("acpi_call not available (is the `acpi_call` kernel module loaded?)")]
    AcpiUnavailable,
    #[error("invalid EC address: {0:#06x}")]
    InvalidAddress(u16),
    #[error("invalid EC value: {0} (must be 0-255)")]
    InvalidValue(u16),
    #[error("EC write rejected: {0}")]
    Validation(String),
    #[error("failed to parse ACPI response: {0}")]
    ParseResponse(String),
    #[error("sudo command failed: {0}")]
    SudoFailed(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Implemented by whatever GPU-temperature source is wired in from `gpu-hal`.
/// Kept as a trait (rather than a hard dependency on the `gpu-hal` crate) so
/// `ec-hal` stays usable standalone — e.g. on a bench without an NVIDIA GPU.
pub trait GpuTempProvider {
    fn gpu_temp_celsius(&self) -> Option<u32>;
}

#[derive(Debug, Clone, Default)]
pub struct FanStatus {
    pub cpu_rpm: u16,
    pub gpu_rpm: u16,
    pub cpu_temp: i32,
    pub gpu_temp: u32,
    /// Raw mode-marker pair from EC window offsets 0x6A/0x6B (verified on hardware
    /// to encode the active mode incl. battery state — see `decode_marker`).
    pub marker: (u8, u8),
    /// Fan level 0-15 from offset 0x6C (verified on hardware; 15 = max).
    pub fan_level: u8,
    /// Motherboard/chipset temperature, from lm_sensors' `acpitz`/mobo/board
    /// chip (mirrors `temp_check.sh`'s exact lookup: an `acpitz`/`mobo`/
    /// `board` chip header, then its `temp1` line). `0` if unavailable —
    /// not every chassis exposes this via ACPI thermal zones.
    pub board_temp: i32,
    pub fan_duty: u8,
    pub fan_mode: String,
    pub fan_mode_id: u8,
    pub on_ac: bool,
}

#[derive(Debug, Clone, Default)]
pub struct EcFeatures {
    pub fan_support: bool,
    pub fan_turbo: bool,
    pub fan_boost: bool,
    pub lightbar: bool,
    pub rgb_keyboard: bool,
    pub overclock: bool,
    pub super_key_lock: bool,
    pub silent_mode: bool,
    pub usb_charging: bool,
    pub my_battery: bool,
}

// EC I/O window offsets. Kept local to this module (rather than app-config)
// since they're specific to the ec0 io window parsing logic, mirroring the
// Python file's own local IO_* consts.
//
// ⚠️ The RPM and fan-duty offsets below are KNOWN-SUSPECT, not verified —
// they came from the original program's static reading, and a live hex dump
// (2026-07-22) put the real per-fan-speed byte next to the mode marker
// around 0x6C as a small 0-15 value, not the 16-bit "RPM" these compute.
// See workspace README "Known gaps" #3. The GUI's `ec_annotation` marks them
// UNVERIFIED to match; use `examples/ec_snapshot` + `ec_diff` to pin them
// down before trusting the numbers.
const IO_CPU_RPM_LO: usize = 0x08;
const IO_CPU_RPM_HI: usize = 0x09;
const IO_GPU_RPM_LO: usize = 0xC8;
const IO_GPU_RPM_HI: usize = 0xC9;
const IO_FAN_DUTY: usize = 0x60;
const IO_FAN_MODE: usize = 0x8D; // mirror of the ACPI 0x0751 fan-mode register
// Verified on hardware (2026-07-22, live hex dumps): a two-byte mode marker plus a
// 0-15 fan level, richer than the 0x8D mirror — the marker distinguishes
// Office from other 0xA0 states AND reflects battery mode:
//   23 23 = battery · 2B ?? = balanced (second byte unconfirmed — observed
//   "2b 55" once; treat first byte as authoritative until re-checked)
//   2D 2D = office  · 91 91 = turbo
const IO_MODE_MARKER_A: usize = 0x6A;
const IO_MODE_MARKER_B: usize = 0x6B;
const IO_FAN_LEVEL: usize = 0x6C;

/// Decode the hardware-verified mode marker pair. Returns None for unknown
/// combinations (they're shown raw in the EC viewer instead of guessed at).
/// Public so the GUI's EC viewer decodes the same way instead of keeping its
/// own copy of this table.
pub fn decode_marker(a: u8, b: u8) -> Option<&'static str> {
    match (a, b) {
        (0x23, 0x23) => Some("Battery"),
        (0x2D, 0x2D) => Some("Office"),
        (0x91, 0x91) => Some("Turbo"),
        // Balanced: the first byte alone is the confirmed part, but which
        // value it actually is has drifted between observations — the
        // original note recorded "2b 55"; a live read on 2026-09-22 (while
        // `app-core --example status` independently reported "Balanced" via
        // the 0x8D mode-byte fallback) showed "4b 55" instead. Accepting
        // both rather than re-guessing a single "correct" one — this marker
        // is evidently less stable than the workspace docs assumed, which
        // is exactly why the mode-byte register (`FanStatus::fan_mode_id`,
        // offset 0x8D) is the better signal for anything that needs to
        // *act* on the current mode rather than just display it.
        (0x2B, _) | (0x4B, _) => Some("Balanced"),
        _ => None,
    }
}

const EC_SYS_IO_PATH: &str = "/sys/kernel/debug/ec/ec0/io";

/// Exists while a custom PWM curve this workspace wrote may be live. A fixed
/// path, not `$XDG_RUNTIME_DIR`: the watchdog runs as root and must see the
/// file the GUI wrote.
pub const CUSTOM_CURVE_SENTINEL: &str = "/dev/shm/control-center-custom-curve";

/// The fan-mode byte alone cannot tell a custom curve from Office (both
/// 0xA0), so the watchdog acts only on the sentinel.
pub fn watchdog_should_revert(mode_byte: u8, sentinel: bool, gui_running: bool) -> bool {
    mode_byte & 0x80 != 0 && sentinel && !gui_running
}

pub struct EcController {
    gpu_reader: Option<Box<dyn GpuTempProvider + Send + Sync>>,
    pub acpi_available: bool,
    pub ec_sysfs_available: bool,
    backup_state: HashMap<String, u8>,
    /// Set true once `ensure_wmi_flag` has confirmed the flag on hardware.
    /// Informational only — `ensure_wmi_flag` always re-reads the live
    /// register rather than trusting this, precisely because firmware is
    /// free to clear the flag out from under us (e.g. across a suspend/
    /// resume cycle) with nothing to invalidate a cached "true" here.
    wmi_flag_set: bool,
    features_cache: Option<EcFeatures>,
    last_profile_name: Option<String>,
    /// Mirrors `Settings.ec_safe_mode`: when true, a failed validation logs
    /// + returns `Ok(false)` instead of an `Err`.
    pub safe_mode: bool,
    /// Whether `set_power_limits` also writes PL1 via `/sys/class/powercap/
    /// intel-rapl` (a completely separate kernel mechanism — the real RAPL
    /// MSR — independent of the EC).
    ///
    /// **Defaults OFF**, unlike the original Python which always did it.
    /// Applying power limits was confirmed to wipe part of the EC I/O
    /// window on real hardware, and this write is the main thing that
    /// differs from replaying the bare ACPI calls by hand. Set
    /// `CC_ENABLE_RAPL_PL1=1` to turn it back on for A/B testing.
    pub rapl_pl1_fallback: bool,
}

impl EcController {
    pub fn new(gpu_reader: Option<Box<dyn GpuTempProvider + Send + Sync>>) -> Self {
        Self {
            gpu_reader,
            acpi_available: acpi::acpi_available(),
            ec_sysfs_available: std::path::Path::new(EC_SYS_IO_PATH).exists(),
            backup_state: HashMap::new(),
            wmi_flag_set: false,
            features_cache: None,
            last_profile_name: None,
            safe_mode: true,
            // Now OFF by default (was on, matching the original Python).
            // It writes the CPU's real RAPL MSR — a completely separate
            // mechanism from the EC — and is a prime suspect in the EC
            // window getting wiped after a power-limit apply. Opt back in
            // with CC_ENABLE_RAPL_PL1=1 if you want to A/B test it.
            rapl_pl1_fallback: std::env::var("CC_ENABLE_RAPL_PL1").is_ok(),
        }
    }

    /// Returns `(ok, errors)`. Empty errors means everything's ready.
    pub fn check_requirements(&self) -> (bool, Vec<String>) {
        let mut errors = Vec::new();
        if !self.acpi_available {
            errors.push("acpi_call module not loaded (sudo modprobe acpi_call)".to_string());
        }
        if !self.ec_sysfs_available {
            errors.push(
                "ec_sys module not loaded (sudo modprobe ec_sys write_support=1)".to_string(),
            );
        }
        (errors.is_empty(), errors)
    }

    // ── Public EC read/write ────────────────────────────────────────────

    /// Safely read from an EC address (returns 0-255).
    pub fn ec_read(&self, addr: u16) -> Result<u8, EcError> {
        let raw = acpi::acpi_call(fan::encode_read(addr))?;
        Ok((raw & 0xFF) as u8)
    }

    /// Safely write to an EC address with validation.
    ///
    /// Returns `Ok(true)` on success, `Ok(false)` if validation failed *and*
    /// `safe_mode` is on (logged, not raised) or the underlying acpi_call
    /// failed (logged, not raised — so one flaky write can't abort a
    /// multi-register sequence), and `Err` only if validation failed with
    /// `safe_mode` off.
    pub fn ec_write(&mut self, addr: u16, val: u8) -> Result<bool, EcError> {
        if let Err(e) = Self::validate_write(addr, val) {
            if self.safe_mode {
                log::error!("EC write rejected: {e}");
                return Ok(false);
            }
            return Err(e);
        }

        match acpi::acpi_call(fan::encode_write(val, addr)) {
            Ok(_) => Ok(true),
            Err(e) => {
                log::error!("EC write error (addr={addr:#06x} val={val}): {e}");
                Ok(false)
            }
        }
    }

    fn validate_write(addr: u16, val: u8) -> Result<(), EcError> {
        if addr == fan::EC_ADDR_MANUAL_FAN_CTRL && !FanMode::VALID.contains(&val) {
            return Err(EcError::Validation(format!("invalid fan mode: {val:#04x}")));
        }
        // All five custom-curve PWM registers (L1..L5), not just the first
        // two — set_custom_curve writes L1_PWM+0 through L1_PWM+4. The
        // comparison is widened to u16 so it stays a live guard if MAX_PWM is
        // ever lowered below 255 (as plain u8 it could never fire and clippy
        // rejected it as an always-false comparison).
        let pwm_range = fan::EC_ADDR_CPU_FAN_L1_PWM..=fan::EC_ADDR_CPU_FAN_L1_PWM + 4;
        if pwm_range.contains(&addr) && val as u16 > fan::MAX_PWM as u16 {
            return Err(EcError::Validation(format!(
                "PWM value {val} exceeds safe maximum ({})",
                fan::MAX_PWM
            )));
        }
        if addr == fan::EC_ADDR_PL1_SETTING && !(fan::MIN_PL1..=fan::MAX_PL1).contains(&val) {
            return Err(EcError::Validation(format!(
                "PL1 {val}W out of range ({}-{})",
                fan::MIN_PL1,
                fan::MAX_PL1
            )));
        }
        if addr == fan::EC_ADDR_PL2_SETTING && !(fan::MIN_PL2..=fan::MAX_PL2).contains(&val) {
            return Err(EcError::Validation(format!(
                "PL2 {val}W out of range ({}-{})",
                fan::MIN_PL2,
                fan::MAX_PL2
            )));
        }
        if addr == fan::EC_ADDR_PL4_SETTING && !(fan::MIN_PL4..=fan::MAX_PL4).contains(&val) {
            return Err(EcError::Validation(format!(
                "PL4 {val}W out of range ({}-{})",
                fan::MIN_PL4,
                fan::MAX_PL4
            )));
        }
        if addr == fan::EC_ADDR_WMI_TAU && !(fan::MIN_TAU..=fan::MAX_TAU).contains(&val) {
            return Err(EcError::Validation(format!(
                "tau {val}s out of range ({}-{})",
                fan::MIN_TAU,
                fan::MAX_TAU
            )));
        }
        if addr == fan::EC_ADDR_CHARGE_CTRL {
            let pct = val & 0x7F;
            if !(fan::MIN_CHARGE_LIMIT..=fan::MAX_CHARGE_LIMIT).contains(&pct) {
                return Err(EcError::Validation(format!(
                    "charge limit {pct}% out of range ({}-{})",
                    fan::MIN_CHARGE_LIMIT,
                    fan::MAX_CHARGE_LIMIT
                )));
            }
        }
        Ok(())
    }

    // ── WMI active flag (REQUIRED before PL writes) ─────────────────────

    /// Returns true when the flag is (already or now) set. A `false` means
    /// the flag could not be confirmed — PL writes will still go through,
    /// but firmware is expected to zero them within ~1 second, so callers
    /// should surface that instead of silently proceeding.
    ///
    /// Deliberately does NOT short-circuit on `self.wmi_flag_set` — this is
    /// only ever called right before an explicit "Apply limits" click (not
    /// per-frame or per-poll), so the extra read is free in practice, and it
    /// closes a real staleness bug: firmware can clear the flag on its own
    /// (a suspend/resume cycle is the obvious case) with nothing in this
    /// process to invalidate a cached "already set".
    fn ensure_wmi_flag(&mut self) -> bool {
        match self.ec_read(fan::EC_ADDR_WMI_ACTIVE_FLAG) {
            Ok(current) => {
                if current & 0x01 == 0 {
                    // ec_write returns Ok(false) for a safe-mode rejection or
                    // a logged transport failure — either way the flag is NOT
                    // set, so don't record it as set.
                    match self.ec_write(fan::EC_ADDR_WMI_ACTIVE_FLAG, current | 0x01) {
                        Ok(true) => log::info!("Set WMI active flag (bit 0 of 0x9EF)"),
                        Ok(false) => return false,
                        Err(e) => {
                            log::error!("Failed to set WMI active flag: {e}");
                            return false;
                        }
                    }
                }
                self.wmi_flag_set = true;
                true
            }
            Err(e) => {
                log::error!("Failed to read WMI active flag: {e}");
                false
            }
        }
    }

    pub fn clear_wmi_flag(&mut self) {
        if let Ok(current) = self.ec_read(fan::EC_ADDR_WMI_ACTIVE_FLAG) {
            if current & 0x01 != 0
                && matches!(self.ec_write(fan::EC_ADDR_WMI_ACTIVE_FLAG, current & !0x01), Ok(true))
            {
                log::info!("Cleared WMI active flag");
            }
            self.wmi_flag_set = false;
        }
    }

    // ── Feature detection ────────────────────────────────────────────────

    pub fn read_features(&mut self) -> EcFeatures {
        if let Some(f) = &self.features_cache {
            return f.clone();
        }

        let mut features = EcFeatures::default();
        let s1 = self.ec_read(fan::EC_ADDR_SUPPORT_1).unwrap_or(0);
        let s2 = self.ec_read(fan::EC_ADDR_SUPPORT_2).unwrap_or(0);
        let s5 = self.ec_read(fan::EC_ADDR_SUPPORT_BYTE5).unwrap_or(0);

        features.fan_boost = s1 & fan::SUPPORT_1_FAN_BOOST != 0;
        features.lightbar = s1 & fan::SUPPORT_1_LIGHTBAR != 0;
        features.fan_turbo = s5 & fan::SUPPORT_5_FAN_TURBO != 0;
        features.fan_support = s5 & fan::SUPPORT_5_FAN_SUPPORT != 0;
        features.rgb_keyboard = s2 & 0x04 != 0;
        features.overclock = s1 & 0x04 != 0;
        features.super_key_lock = s1 & 0x20 != 0;
        features.silent_mode = s2 & 0x01 != 0;
        features.usb_charging = s2 & 0x02 != 0;
        features.my_battery = s2 & 0x40 != 0;

        log::info!("EC features: {features:?}");
        self.features_cache = Some(features.clone());
        features
    }

    // ── Status readout (from I/O window — fast, no ACPI calls) ──────────

    pub fn read_status(&self) -> Option<FanStatus> {
        if !self.ec_sysfs_available {
            log::warn!("EC sysfs not available — cannot read fan status");
            return None;
        }

        let data = match fs::read(EC_SYS_IO_PATH) {
            Ok(d) => d,
            Err(e) => {
                log::error!("Error reading EC status: {e}");
                return None;
            }
        };

        let byte_at = |i: usize| -> u8 { data.get(i).copied().unwrap_or(0) };

        let mode_byte = byte_at(IO_FAN_MODE);
        let marker = (byte_at(IO_MODE_MARKER_A), byte_at(IO_MODE_MARKER_B));
        let fan_level = byte_at(IO_FAN_LEVEL);

        // Prefer the marker decode: unlike the 0x8D mirror it distinguishes
        // Office (2D 2D) from other 0xA0 states and knows about battery
        // mode — no reliance on remembering the last profile name.
        let mode_name = if let Some(name) = decode_marker(marker.0, marker.1) {
            name.to_string()
        } else if mode_byte == 0xA0 {
            match &self.last_profile_name {
                Some(name) => capitalize(name),
                None => "Custom".to_string(),
            }
        } else {
            match mode_byte {
                0x00 => "Balanced".to_string(),
                0x10 => "Turbo".to_string(),
                0x20 => "High".to_string(),
                0x40 => "Boost".to_string(),
                other => format!("Unknown ({other:#04x})"),
            }
        };

        // ONE `sensors` invocation for both temps. This used to be two
        // separate spawns; combined with the GPU fallback that meant up to
        // four subprocesses per poll, which is brutal if the caller is on a
        // UI thread.
        let (cpu_temp, board_temp) = self.read_temps_sensors();
        let gpu_temp = self.gpu_reader.as_ref().and_then(|g| g.gpu_temp_celsius()).unwrap_or(0);

        let cpu_rpm = byte_at(IO_CPU_RPM_LO) as u16 | ((byte_at(IO_CPU_RPM_HI) as u16) << 8);
        let gpu_rpm = byte_at(IO_GPU_RPM_LO) as u16 | ((byte_at(IO_GPU_RPM_HI) as u16) << 8);
        let fan_duty = byte_at(IO_FAN_DUTY);
        let on_ac = self.read_ac_status_sysfs();

        Some(FanStatus {
            cpu_rpm,
            gpu_rpm,
            cpu_temp,
            gpu_temp,
            board_temp,
            marker,
            fan_level,
            fan_duty,
            fan_mode: mode_name,
            fan_mode_id: mode_byte,
            on_ac,
        })
    }

    /// Raw 256-byte EC I/O window, for the live viewer. `None` when the
    /// window can't be read — the specific reason is logged once (not per
    /// poll) with the fix, since "can't read the EC" is nearly always the
    /// debugfs permission issue covered by system/README.md.
    pub fn read_ec_window(&self) -> Option<Vec<u8>> {
        static WARNED: std::sync::Once = std::sync::Once::new();
        match fs::read(EC_SYS_IO_PATH) {
            Ok(d) if !d.is_empty() => Some(d),
            Ok(_) => None,
            Err(e) => {
                WARNED.call_once(|| {
                    log::warn!(
                        "EC window unreadable ({e}). If ec_sys is loaded, this is the \
                         debugfs permission issue — install \
                         system/systemd/control-center-hw-perms.service (see system/README.md)."
                    );
                });
                None
            }
        }
    }

    /// Read CPU + motherboard temperature from a single `sensors` call.
    ///
    /// Returns `(cpu_c, board_c)`; either is `0` when unavailable.
    ///
    /// CPU: "Package id 0" (Intel), falling back to "Tdie" (AMD).
    /// Board: the first chip block whose header mentions acpitz/mobo/board,
    /// then that block's `temp1` line — mirroring `temp_check.sh`.
    fn read_temps_sensors(&self) -> (i32, i32) {
        let output = match Command::new("sensors").output() {
            Ok(o) if o.status.success() => o,
            _ => return (0, 0),
        };
        let text = String::from_utf8_lossy(&output.stdout);

        let extract = |line: &str| -> Option<i32> {
            let idx = line.find('+')?;
            let rest = &line[idx + 1..];
            let dot = rest.find('.')?;
            rest[..dot].parse().ok()
        };

        let mut cpu = 0;
        let mut tdie = 0;
        let mut board = 0;

        for block in text.split("\n\n") {
            let mut lines = block.lines();
            let Some(header) = lines.next() else { continue };
            let header_lower = header.to_lowercase();
            let is_board = header_lower.contains("acpitz")
                || header_lower.contains("mobo")
                || header_lower.contains("board");

            for line in lines {
                let lower = line.to_lowercase();
                if cpu == 0 && lower.contains("package id 0") {
                    if let Some(t) = extract(line) {
                        cpu = t;
                    }
                } else if tdie == 0 && line.contains("Tdie") {
                    if let Some(t) = extract(line) {
                        tdie = t;
                    }
                }
                if is_board && board == 0 && line.trim_start().starts_with("temp1") {
                    if let Some(t) = extract(line) {
                        board = t;
                    }
                }
            }
        }

        (if cpu != 0 { cpu } else { tdie }, board)
    }

    /// Read AC power status from `/sys/class/power_supply` — no EC access.
    fn read_ac_status_sysfs(&self) -> bool {
        let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
            return true; // Assume AC if we can't find the sysfs entry.
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("AC") || name.starts_with("ADP") {
                if let Ok(s) = fs::read_to_string(entry.path().join("online")) {
                    return s.trim() == "1";
                }
            }
        }
        true
    }

    // ── High-level fan operations ────────────────────────────────────────

    /// Set fan mode. See `FanMode` for valid bit patterns.
    pub fn set_fan_mode(&mut self, mode: u8) -> Result<bool, EcError> {
        if !FanMode::VALID.contains(&mode) {
            return Err(EcError::Validation(format!("invalid fan mode: {mode:#04x}")));
        }
        self.backup_state.insert("last_mode".to_string(), mode);
        log::info!("Setting fan mode: {mode:#04x}");
        let ok = self.ec_write(fan::EC_ADDR_MANUAL_FAN_CTRL, mode)?;
        if ok {
            // Office writes the same 0xA0 as Custom; only set_custom_curve
            // re-creates the sentinel after this.
            let _ = fs::remove_file(CUSTOM_CURVE_SENTINEL);
        }
        Ok(ok)
    }

    /// Set a 5-level custom PWM curve. Writes to `EC_ADDR_CPU_FAN_L1_PWM`
    /// (0x072B-0x072F) — the CONFIRMED WORKING addresses on the X6RP57TW.
    /// Also sets fan mode to CUSTOM (0xA0) first.
    pub fn set_custom_curve(&mut self, levels: [u8; 5]) -> Result<bool, EcError> {
        for (i, &v) in levels.iter().enumerate() {
            // u16 comparison for the same reason as validate_write: keeps the
            // guard live if MAX_PWM is lowered below u8::MAX.
            if v as u16 > fan::MAX_PWM as u16 {
                return Err(EcError::Validation(format!(
                    "level {} PWM {v} out of range (0-{})",
                    i + 1,
                    fan::MAX_PWM
                )));
            }
        }

        if !self.set_fan_mode(FanMode::CUSTOM)? {
            return Ok(false);
        }
        // Before the PWM writes, so a process killed mid-curve still leaves it.
        if let Err(e) = fs::write(CUSTOM_CURVE_SENTINEL, b"") {
            log::warn!("Could not mark custom curve for fan_watchdog ({e})");
        }

        for (i, &pwm) in levels.iter().enumerate() {
            if !self.ec_write(fan::EC_ADDR_CPU_FAN_L1_PWM + i as u16, pwm)? {
                // Levels already written (0..i) now hold new values while
                // (i..5) still hold whatever was there before — an
                // undefined hybrid curve under a mode marker that claims
                // "Custom". Fall back to a complete, known-safe state
                // instead of leaving that half-applied mix live on the EC.
                log::error!(
                    "Custom curve write failed at level {} of 5 (addr={:#06x}) — \
                     reverting to Intelligent mode rather than leaving a \
                     half-applied curve active",
                    i + 1,
                    fan::EC_ADDR_CPU_FAN_L1_PWM + i as u16
                );
                let _ = self.set_fan_mode(FanMode::INTELLIGENT);
                return Ok(false);
            }
        }

        log::info!(
            "Custom curve applied: {levels:?} (addr={:#06x}-{:#06x})",
            fan::EC_ADDR_CPU_FAN_L1_PWM,
            fan::EC_ADDR_CPU_FAN_L1_PWM + 4
        );
        Ok(true)
    }

    /// Set fan to a fixed percentage (0-100%). Converts to PWM and writes
    /// it to all 5 curve levels.
    pub fn set_fan_percent(&mut self, percent: u8) -> Result<bool, EcError> {
        let percent = percent.min(100);
        // Scale into the allowed PWM range directly: 100% == MAX_PWM. With
        // MAX_PWM = 255 this is identical to the old *255/100, but it stays
        // correct (a proportional scale, not a clamp) if MAX_PWM is lowered.
        let pwm = ((percent as u32 * fan::MAX_PWM as u32) / 100) as u8;
        log::info!("Setting fan to {percent}% (PWM={pwm})");
        self.set_custom_curve([pwm; 5])
    }

    pub fn apply_preset(&mut self, preset_name: &str) -> Result<bool, EcError> {
        let curve = app_config::fan::safe_preset(preset_name)
            .ok_or_else(|| EcError::Validation(format!("unknown preset: {preset_name}")))?;
        log::info!("Applying preset: {preset_name}");
        self.set_custom_curve(curve.0)
    }

    pub fn restore_safe_mode(&mut self) -> Result<bool, EcError> {
        self.set_fan_mode(FanMode::INTELLIGENT)
    }

    // ── CPU Power Limits (PL1/PL2/PL4/tau) ───────────────────────────────

    pub fn read_power_limits(&self) -> Result<(u8, u8, u8, u8), EcError> {
        Ok((
            self.ec_read(fan::EC_ADDR_PL1_SETTING)?,
            self.ec_read(fan::EC_ADDR_PL2_SETTING)?,
            self.ec_read(fan::EC_ADDR_PL4_SETTING)?,
            self.ec_read(fan::EC_ADDR_WMI_TAU)?,
        ))
    }

    /// Set CPU power limits (PL1/PL2/PL4/tau). MUST call `ensure_wmi_flag`
    /// first (done automatically here), or firmware clears the values
    /// within ~1 second.
    pub fn set_power_limits(&mut self, pl1: u8, pl2: u8, pl4: u8, tau: u8) -> Result<bool, EcError> {
        if !(fan::MIN_PL1..=fan::MAX_PL1).contains(&pl1) {
            return Err(EcError::Validation(format!("PL1 {pl1}W out of range ({}-{})", fan::MIN_PL1, fan::MAX_PL1)));
        }
        if !(fan::MIN_PL2..=fan::MAX_PL2).contains(&pl2) {
            return Err(EcError::Validation(format!("PL2 {pl2}W out of range ({}-{})", fan::MIN_PL2, fan::MAX_PL2)));
        }
        if !(fan::MIN_PL4..=fan::MAX_PL4).contains(&pl4) {
            return Err(EcError::Validation(format!("PL4 {pl4}W out of range ({}-{})", fan::MIN_PL4, fan::MAX_PL4)));
        }
        if !(fan::MIN_TAU..=fan::MAX_TAU).contains(&tau) {
            return Err(EcError::Validation(format!("tau {tau}s out of range ({}-{})", fan::MIN_TAU, fan::MAX_TAU)));
        }
        if pl4 < pl2 {
            return Err(EcError::Validation(format!("PL4 ({pl4}W) must be >= PL2 ({pl2}W)")));
        }
        if pl2 < pl1 {
            return Err(EcError::Validation(format!("PL2 ({pl2}W) must be >= PL1 ({pl1}W)")));
        }

        if !self.ensure_wmi_flag() {
            log::warn!(
                "WMI active flag (0x9EF bit 0) could not be set — writing PL values \
                 anyway, but firmware will likely zero them within ~1 second"
            );
        }

        log::info!("Setting PL1={pl1}W PL2={pl2}W PL4={pl4}W tau={tau}s");

        let mut ok = true;
        ok &= self.ec_write(fan::EC_ADDR_PL1_SETTING, pl1)?;
        ok &= self.ec_write(fan::EC_ADDR_PL2_SETTING, pl2)?;
        ok &= self.ec_write(fan::EC_ADDR_PL4_SETTING, pl4)?;
        ok &= self.ec_write(fan::EC_ADDR_WMI_TAU, tau)?;

        // Also try intel-rapl sysfs as a backup for PL1 — but only when
        // explicitly opted in via CC_ENABLE_RAPL_PL1 (it's a prime suspect
        // in the EC-window corruption after a power-limit apply — see the
        // `rapl_pl1_fallback` field doc comment).
        if self.rapl_pl1_fallback {
            self.set_rapl_pl1(pl1);
        }

        Ok(ok)
    }

    /// Set PL1 via `/sys/class/powercap/intel-rapl` (MSR 0x610) — the most
    /// reliable Linux PL1 control, bypasses the EC entirely.
    fn set_rapl_pl1(&self, watts: u8) -> bool {
        let base = std::path::Path::new("/sys/class/powercap/intel-rapl");
        let Ok(entries) = fs::read_dir(base) else { return false };

        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("intel-rapl:") {
                continue;
            }
            let path = entry.path().join("constraint_0_power_limit_uw");
            if !path.exists() {
                continue;
            }
            let uw = (watts as u64) * 1_000_000;
            match fs::write(&path, uw.to_string()) {
                Ok(()) => {
                    log::info!("Set PL1={watts}W via intel-rapl sysfs");
                    return true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    log::warn!(
                        "intel-rapl write needs elevated permissions ({path:?}) — \
                         not falling back to a blocking sudo prompt (can hang forever \
                         with no attached terminal). Install \
                         system/systemd/control-center-hw-perms.service to fix this \
                         permanently, or run once with sudo from a terminal. \
                         PL1 was still set via the EC register write above."
                    );
                    return false;
                }
                Err(e) => {
                    log::error!("intel-rapl write failed: {e}");
                    return false;
                }
            }
        }
        false
    }

    /// Apply a named power profile (office/balanced/turbo/custom), and
    /// remember the profile name — Office and Custom both write 0xA0 to the
    /// fan register, so the raw byte alone can't distinguish them on
    /// read-back.
    ///
    /// **This deliberately writes ONLY the fan-mode register (0x0751).**
    ///
    /// It used to also write PL1/PL2/PL4/tau (plus the WMI active flag at
    /// 0x9EF and intel-rapl), which is what the original Python did. That was
    /// confirmed on real hardware to wipe a chunk of the EC's I/O window
    /// (the `0x60` row, i.e. the fan duty / turbo-marker area) shortly after
    /// being applied — while replaying *only* these fan-mode ACPI calls by
    /// hand does not. So the profile path is now reduced to exactly the
    /// three commands proven good in `EC_discovery.txt`:
    ///
    /// ```text
    /// turbo    \_SB.AMW0.WMBC 0 4 1050449   (0x10 -> 0x0751)
    /// balanced \_SB.AMW0.WMBC 0 4 1873      (0x00 -> 0x0751)
    /// office   \_SB.AMW0.WMBC 0 4 10487633  (0xA0 -> 0x0751)
    /// ```
    ///
    /// (Those three decimal values are exactly what `encode_write(mode,
    /// 0x0751)` produces — there's a unit test in `app-config::fan` pinning
    /// that, so this really is the same byte sequence, not a lookalike.)
    ///
    /// Power limits are still fully available, just no longer bundled into a
    /// profile click — call `set_power_limits` explicitly (the GUI's Power
    /// tab "Apply limits" button) when you actually want them. That keeps
    /// the known-destructive write behind a deliberate action instead of
    /// firing on every profile switch.
    pub fn apply_power_profile(&mut self, profile_name: &str) -> Result<bool, EcError> {
        let profile = app_config::fan::power_profile(profile_name)
            .ok_or_else(|| EcError::Validation(format!("unknown profile: {profile_name}")))?;

        self.last_profile_name = Some(profile_name.to_string());
        log::info!(
            "Applying power profile: {profile_name} (fan mode {:#04x} only — \
             power limits are a separate, explicit action; see apply_power_profile docs)",
            profile.fan_mode
        );

        self.set_fan_mode(profile.fan_mode)
    }

    // ── Battery charge limit ─────────────────────────────────────────────

    pub fn read_charge_limit(&self) -> Result<u8, EcError> {
        Ok(self.ec_read(fan::EC_ADDR_CHARGE_CTRL)? & 0x7F)
    }

    pub fn set_charge_limit(&mut self, percent: u8) -> Result<bool, EcError> {
        if !(fan::MIN_CHARGE_LIMIT..=fan::MAX_CHARGE_LIMIT).contains(&percent) {
            return Err(EcError::Validation(format!(
                "charge limit {percent}% out of range ({}-{})",
                fan::MIN_CHARGE_LIMIT,
                fan::MAX_CHARGE_LIMIT
            )));
        }
        log::info!("Setting battery charge limit: {percent}%");
        self.ec_write(fan::EC_ADDR_CHARGE_CTRL, percent & 0x7F)
    }

    // ── GPU cTGP / Dynamic Boost ──────────────────────────────────────────

    pub fn set_gpu_ctgp(&mut self, enable: bool, offset_watts: u8) -> Result<bool, EcError> {
        if offset_watts > 50 {
            return Err(EcError::Validation(format!("cTGP offset {offset_watts}W out of range (0-50)")));
        }
        let ctrl: u8 = if enable { 0x05 } else { 0x00 }; // GENERAL_ENABLE + CTGP_ENABLE
        log::info!("Setting GPU cTGP: enable={enable} offset={offset_watts}W");
        let mut ok = self.ec_write(fan::EC_ADDR_CTGP_DB_CTRL, ctrl)?;
        if enable && offset_watts > 0 {
            ok &= self.ec_write(fan::EC_ADDR_CTGP_DB_CTGP_OFFSET, offset_watts)?;
        }
        Ok(ok)
    }

    // ── Power source / chassis id ────────────────────────────────────────

    pub fn is_on_ac(&self) -> bool {
        self.read_ac_status_sysfs()
    }

    pub fn get_project_id(&self) -> Result<u8, EcError> {
        self.ec_read(fan::EC_ADDR_PROJECT_ID)
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_leaves_office_alone() {
        // Office (button, GUI, CLI) is 0xA0 with no sentinel.
        assert!(!watchdog_should_revert(FanMode::OFFICE, false, false));
    }

    #[test]
    fn watchdog_reverts_only_an_orphaned_custom_curve() {
        assert!(watchdog_should_revert(FanMode::CUSTOM, true, false));
        assert!(!watchdog_should_revert(FanMode::CUSTOM, true, true));
        assert!(!watchdog_should_revert(FanMode::BALANCED, true, false));
        assert!(!watchdog_should_revert(FanMode::TURBO, true, false));
    }
}
