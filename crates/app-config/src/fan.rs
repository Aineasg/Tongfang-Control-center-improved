//! Fan + power controller — EC addresses + presets.
//!
//! ⚠️  WARNING ⚠️
//! Writing wrong values to the EC can lock up the fan or, in the worst case,
//! damage hardware through sustained overheating. Don't change these unless
//! you have verified the addresses for your exact EC firmware.
//!
//! Provenance of the addresses below, honestly graded (see the workspace
//! README "Known gaps" and `docs/WMI_AND_EC_FINDINGS.md` for the full story).
//!
//! Confirmed reaching the EC on real hardware: the fan-mode register `0x0751`
//! and the three power-profile writes built on it.
//!
//! Cross-referenced against the mainline `uniwill-laptop` driver and the
//! Windows Control Center, but NOT independently confirmed on this board —
//! PL1/PL2/PL4/tau, cTGP, charge-control. An earlier decompilation audit
//! lists several of these as "unverified — test before trusting".
//!
//! Worked in the original Python program but not re-confirmed here: the
//! `0x072B-0x072F` PWM-curve addresses.
//!
//! Do not upgrade a "cross-referenced" address to "verified" without a live
//! `ec_snapshot`/`ec_diff` showing the write land.
//!
//! CHASSIS: Tongfang / AiStone X6RP57TW (Uniwill PH6PRxx platform)
//! EC CHIP:  ITE IT5570E-256 (8051-based, 128-pin LQFP)
//! EC FW:    ITE EC-V14.6

use std::collections::HashMap;
use std::sync::OnceLock;

// ═══════════════════════════════════════════════════════════════════════════
// FAN MODES (written to EC_ADDR_MANUAL_FAN_CTRL = 0x0751)
// ═══════════════════════════════════════════════════════════════════════════
// The fan mode register is a BIT FIELD, not an enum (verified from kernel source):
//   bits 0-2 = FAN_LEVEL_MASK (0-7, fan speed level)
//   bit 4    = FAN_MODE_TURBO
//   bit 5    = FAN_MODE_HIGH
//   bit 6    = FAN_MODE_BOOST
//   bit 7    = FAN_MODE_USER (use custom curve)
//
// Modeled as plain `u8` consts (not a Rust `enum`) because several names
// deliberately alias the same bit pattern (CUSTOM == OFFICE, BALANCED ==
// INTELLIGENT) — exactly like the Python IntEnum aliases did.
pub struct FanMode;
impl FanMode {
    // Levels (bits 0-2 only)
    pub const INTELLIGENT: u8 = 0x00; // Level 0 — BIOS-controlled auto curve (Balanced)
    pub const LEVEL_1: u8 = 0x01;
    pub const LEVEL_2: u8 = 0x02;
    pub const LEVEL_3: u8 = 0x03;
    pub const LEVEL_4: u8 = 0x04;
    pub const LEVEL_5: u8 = 0x05;
    pub const LEVEL_6: u8 = 0x06;
    pub const LEVEL_7: u8 = 0x07; // Manual level 7 (highest)
    // Mode flags (can be OR-combined with levels)
    pub const TURBO: u8 = 0x10; // Turbo mode (bit 4)
    pub const HIGH: u8 = 0x20; // High-performance mode (bit 5)
    pub const BOOST: u8 = 0x40; // Near-max RPM (bit 6)
    pub const CUSTOM: u8 = 0xA0; // USER + HIGH (bit 7 | bit 5) — use custom curve
    pub const OFFICE: u8 = 0xA0; // Alias: "Office" preset = CUSTOM+HIGH in Windows TCC
    pub const BALANCED: u8 = 0x00; // Alias: Balanced = Intelligent (Level 0)

    /// All bit patterns accepted by `ECController::set_fan_mode` / EC write validation.
    pub const VALID: [u8; 13] = [
        Self::INTELLIGENT,
        Self::TURBO,
        Self::HIGH,
        Self::BOOST,
        Self::CUSTOM,
        0x00,
        0x01,
        0x02,
        0x03,
        0x04,
        0x05,
        0x06,
        0x07,
    ];
}

// ═══════════════════════════════════════════════════════════════════════════
// EC WRITE ADDRESSES (acpi_call targets via \_SB.AMW0.WMBC 0 4 <data>)
// ═══════════════════════════════════════════════════════════════════════════

// ── Fan control ──────────────────────────────────────────────────────────
pub const EC_ADDR_MANUAL_FAN_CTRL: u16 = 0x0751; // 1873 — fan mode (bit field, see FanMode)

// ── Fan PWM addresses ──────────────────────────────────────────────────────
// The kernel source (uniwill-acpi.c) says PWM_1=0x075B, PWM_2=0x075C — but
// that was tested on an Intel NUC x15, NOT the X6RP57TW. The original
// program used 0x072B-0x072F for the 5-level PWM curve and it WORKED.
// The X6RP57TW EC firmware uses a different addressing scheme for fan PWM
// than the kernel driver. These are different Uniwill chassis variants
// with different register maps.
//
// CONFIRMED WORKING on X6RP57TW by the original program.
pub const EC_ADDR_CPU_FAN_L1_PWM: u16 = 0x072B; // 1859 — Fan PWM level 1 (+0 to +4 for L1-L5)
pub const EC_ADDR_PWM_1: u16 = 0x072B; // alias (same register)
pub const EC_ADDR_PWM_2: u16 = 0x072C; // 1860 — Fan PWM level 2

// Kernel source addresses (DO NOT USE on X6RP57TW — different chassis!)
pub const EC_ADDR_PWM_1_KERNEL: u16 = 0x075B; // kernel source — for reference only
pub const EC_ADDR_PWM_2_KERNEL: u16 = 0x075C; // kernel source — for reference only

pub const EC_ADDR_FAN_DEFAULT: u16 = 0x0786; // 1926 — 5-entry fan curve
pub const EC_ADDR_FAN_CTRL: u16 = 0x078E; // 1934 — bit 1=FAN3P5, bit 3=CHARGING_PROFILE, bit 6=UNIVERSAL_FAN_CTRL
pub const EC_ADDR_UNIVERSAL_FAN_CTRL: u16 = 0x07C5; // 1989 — bit 7=SPLIT_TABLES
pub const EC_ADDR_AP_OEM_6: u16 = 0x07C6; // 1990 — bit 2=ENABLE_UNIVERSAL_FAN_CTRL

// ── Fan min speed / temp ────────────────────────────────────────────────
pub const EC_ADDR_FAN_MIN_SPEED: u16 = 0x079E; // 1950 — minimum fan speed (PWM)
pub const EC_ADDR_FAN_MIN_TEMP: u16 = 0x079F; // 1951 — min temp for fan to start (°C)
pub const EC_ADDR_FAN_EXTRA_SPEED: u16 = 0x07A0; // 1952 — extra fan speed offset
pub const EC_ADDR_SUPPORT_BYTE5: u16 = 0x0742; // 1858 — bit 4=FAN_TURBO_SUPPORTED, bit 5=FAN_SUPPORT

// ── CPU Power Limits (WMI-exposed, confirmed by kernel source) ─────────────
pub const EC_ADDR_PL1_SETTING: u16 = 0x0783; // 1923 — WMI PL1 (sustained, watts)
pub const EC_ADDR_PL2_SETTING: u16 = 0x0784; // 1924 — WMI PL2 (peak, watts)
pub const EC_ADDR_PL4_SETTING: u16 = 0x0785; // 1925 — WMI PL4 (instantaneous, watts)
pub const EC_ADDR_WMI_TAU: u16 = 0x078B; // 1931 — WMI tau (seconds), firmware-specific

// ── WMI active flag ──────────────────────────────────────────────────────
// MUST be set to 0x01 before writing PL1/PL2/PL4/tau, or firmware clears
// them within ~1 second. This is what the Windows TongFang Control Center
// does on startup; on Linux nobody sets it by default.
pub const EC_ADDR_WMI_ACTIVE_FLAG: u16 = 0x09EF; // 2543 — bit 0 = WMI client active

// ── Internal "live" PL registers (firmware copies, read-only) ───────────
pub const EC_ADDR_LIVE_PL1_A: u16 = 0x08C0;
pub const EC_ADDR_LIVE_PL2_A: u16 = 0x08C1;
pub const EC_ADDR_LIVE_PL4_A: u16 = 0x08C3;
pub const EC_ADDR_LIVE_PL1_B: u16 = 0x08C4; // "Scenario 2" (dGPU active)
pub const EC_ADDR_LIVE_PL2_B: u16 = 0x08C5;
pub const EC_ADDR_LIVE_PL4_B: u16 = 0x08C6;
pub const EC_ADDR_LIVE_TAU: u16 = 0x08BB; // = WMI_TAU - 1
pub const EC_ADDR_BATTERY_CLAMP: u16 = 0x08AC; // battery-safe floor (35W = 0x23)

// ── GPU cTGP / Dynamic Boost ─────────────────────────────────────────────
pub const EC_ADDR_CTGP_DB_CTRL: u16 = 0x0743; // bit 0=GENERAL_ENABLE, bit 1=DB_ENABLE, bit 2=CTGP_ENABLE
pub const EC_ADDR_CTGP_DB_CTGP_OFFSET: u16 = 0x0744;
pub const EC_ADDR_CTGP_DB_TPP_OFFSET: u16 = 0x0745;
pub const EC_ADDR_CTGP_DB_DB_OFFSET: u16 = 0x0746;

// ── Battery charge control ───────────────────────────────────────────────
pub const EC_ADDR_CHARGE_CTRL: u16 = 0x07B9; // bits 0-6=charge limit (0-100%), bit 7=REACHED
pub const EC_ADDR_CHARGE_PRIO: u16 = 0x07CC; // USB-C charge priority

// ── Lightbar / RGB (chassis has no lightbar; kept for completeness) ─────
pub const EC_ADDR_LIGHTBAR_AC_CTRL: u16 = 0x0748;
pub const EC_ADDR_LIGHTBAR_AC_RED: u16 = 0x0749;
pub const EC_ADDR_LIGHTBAR_AC_GREEN: u16 = 0x074A;
pub const EC_ADDR_LIGHTBAR_AC_BLUE: u16 = 0x074B;

pub const EC_ADDR_RGB_RED: u16 = 0x0769;
pub const EC_ADDR_RGB_GREEN: u16 = 0x076A;
pub const EC_ADDR_RGB_BLUE: u16 = 0x076B;

// ── Trigger / Status / Keyboard ──────────────────────────────────────────
pub const EC_ADDR_TRIGGER: u16 = 0x0767;
pub const EC_ADDR_SWITCH_STATUS: u16 = 0x0768;
pub const EC_ADDR_KBD_STATUS: u16 = 0x078C;

// ── Power source / battery ────────────────────────────────────────────────
pub const EC_ADDR_POWER_SOURCE: u16 = 0x0490; // bit 0 = AC plugged in
pub const EC_ADDR_BAT_ALERT: u16 = 0x0494;
pub const EC_ADDR_BIOS_INFO_3: u16 = 0x049F;

// ── Feature support flags ────────────────────────────────────────────────
pub const EC_ADDR_SUPPORT_1: u16 = 0x0765;
pub const EC_ADDR_SUPPORT_2: u16 = 0x0766;

// ── Chassis identification ────────────────────────────────────────────────
pub const EC_ADDR_PROJECT_ID: u16 = 0x0740;
pub const EC_ADDR_ROMID_START: u16 = 0x0770;
pub const EC_ADDR_BIOS_OEM: u16 = 0x074E;

// ═══════════════════════════════════════════════════════════════════════════
// EC I/O WINDOW OFFSETS (256-byte LPC window at /sys/kernel/debug/ec/ec0/io)
// ═══════════════════════════════════════════════════════════════════════════
// These are the CONFIRMED-WORKING offsets observed via RW Everything on the
// X6RP57TW. They are NOT the same as the kernel source (uniwill-acpi.c)
// offsets, which target a different Uniwill chassis. Do NOT "correct" them.
pub const EC_CPU_RPM_LO: usize = 0x08;
pub const EC_CPU_RPM_HI: usize = 0x09;
pub const EC_GPU_RPM_LO: usize = 0xC8;
pub const EC_GPU_RPM_HI: usize = 0xC9;
pub const EC_CPU_TEMP: usize = 0x3E; // EC mirror — often wrong, prefer `sensors`
pub const EC_GPU_TEMP: usize = 0x4F; // EC mirror — often wrong, prefer nvidia-smi
pub const EC_FAN_DUTY: usize = 0x60;
pub const EC_FAN_MODE: usize = 0x8D; // mirror of EC_ADDR_MANUAL_FAN_CTRL
pub const EC_AC_POWER: usize = 0x40; // may not work — prefer sysfs

// ═══════════════════════════════════════════════════════════════════════════
// SAFETY LIMITS (i9-14900HX)
// ═══════════════════════════════════════════════════════════════════════════
pub const MIN_PWM: u8 = 0;
pub const MAX_PWM: u8 = 255;
pub const MIN_TEMP: i32 = 30;
pub const MAX_TEMP: i32 = 95;

pub const MIN_PL1: u8 = 35;
pub const MAX_PL1: u8 = 157;
pub const MIN_PL2: u8 = 45;
pub const MAX_PL2: u8 = 157;
pub const MIN_PL4: u8 = 55;
pub const MAX_PL4: u8 = 200;
pub const MIN_TAU: u8 = 1;
pub const MAX_TAU: u8 = 128;
pub const MIN_TCC: u8 = 0;
pub const MAX_TCC: u8 = 30;

pub const MIN_CHARGE_LIMIT: u8 = 50;
pub const MAX_CHARGE_LIMIT: u8 = 100;

// ═══════════════════════════════════════════════════════════════════════════
// POWER PROFILES (verified against Windows TongFang Control Center defaults)
// ═══════════════════════════════════════════════════════════════════════════
/// (fan_mode, PL1, PL2, PL4, tau, tcc_offset)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerProfile {
    pub fan_mode: u8,
    pub pl1: u8,
    pub pl2: u8,
    pub pl4: u8,
    pub tau: u8,
    pub tcc_offset: u8,
}

pub fn power_profiles() -> &'static HashMap<&'static str, PowerProfile> {
    static CACHE: OnceLock<HashMap<&'static str, PowerProfile>> = OnceLock::new();
    CACHE.get_or_init(|| {
    let mut m = HashMap::new();
    m.insert(
        "office",
        PowerProfile { fan_mode: FanMode::OFFICE, pl1: 45, pl2: 45, pl4: 100, tau: 56, tcc_offset: 5 },
    );
    m.insert(
        "balanced",
        PowerProfile { fan_mode: FanMode::BALANCED, pl1: 75, pl2: 85, pl4: 100, tau: 28, tcc_offset: 15 },
    );
    m.insert(
        "turbo",
        PowerProfile { fan_mode: FanMode::TURBO, pl1: 145, pl2: 145, pl4: 175, tau: 8, tcc_offset: 5 },
    );
    m.insert(
        "custom",
        PowerProfile { fan_mode: FanMode::CUSTOM, pl1: 60, pl2: 85, pl4: 120, tau: 28, tcc_offset: 10 },
    );
    m
    })
}

/// Default profile names for UI buttons (mirrors Python's `PROFILE_NAMES`).
pub static POWER_PROFILE_NAMES: [&str; 4] = ["office", "balanced", "turbo", "custom"];

/// Look up a single named profile without the caller having to build the
/// whole HashMap via `power_profiles()`.
pub fn power_profile(name: &str) -> Option<PowerProfile> {
    power_profiles().get(name).copied()
}

// ═══════════════════════════════════════════════════════════════════════════
// SAFE PRESET CURVES (5-level PWM, for custom fan mode)
// ═══════════════════════════════════════════════════════════════════════════
#[derive(Debug, Clone, Copy)]
pub struct FanCurve(pub [u8; 5]);

pub fn safe_presets() -> &'static HashMap<&'static str, FanCurve> {
    static CACHE: OnceLock<HashMap<&'static str, FanCurve>> = OnceLock::new();
    CACHE.get_or_init(|| {
    let mut m = HashMap::new();
    m.insert("silent", FanCurve([20, 40, 70, 90, 110]));
    m.insert("balanced", FanCurve([60, 80, 100, 120, 140]));
    m.insert("performance", FanCurve([80, 100, 120, 150, 180]));
    m.insert("gaming", FanCurve([100, 130, 160, 200, 230]));
    m
    })
}

/// Look up a single named PWM curve preset by name.
pub fn safe_preset(name: &str) -> Option<FanCurve> {
    safe_presets().get(name).copied()
}

// ═══════════════════════════════════════════════════════════════════════════
// FEATURE DETECTION bit masks
// ═══════════════════════════════════════════════════════════════════════════
pub const SUPPORT_1_AIRPLANE_MODE: u8 = 0x01;
pub const SUPPORT_1_GPS_SWITCH: u8 = 0x02;
pub const SUPPORT_1_OVERCLOCK: u8 = 0x04;
pub const SUPPORT_1_MACRO_KEY: u8 = 0x08;
pub const SUPPORT_1_SHORTCUT_KEY: u8 = 0x10;
pub const SUPPORT_1_SUPER_KEY_LOCK: u8 = 0x20;
pub const SUPPORT_1_LIGHTBAR: u8 = 0x40; // this chassis has NO lightbar — will read 0
pub const SUPPORT_1_FAN_BOOST: u8 = 0x80;

pub const SUPPORT_2_SILENT_MODE: u8 = 0x01;
pub const SUPPORT_2_USB_CHARGING: u8 = 0x02;
pub const SUPPORT_2_RGB_KEYBOARD: u8 = 0x04;
pub const SUPPORT_2_CHINA_MODE: u8 = 0x20;
pub const SUPPORT_2_MY_BATTERY: u8 = 0x40;

pub const SUPPORT_5_FAN_TURBO: u8 = 0x10;
pub const SUPPORT_5_FAN_SUPPORT: u8 = 0x20;

// ═══════════════════════════════════════════════════════════════════════════
// ACPI CALL ENCODING HELPERS
// ═══════════════════════════════════════════════════════════════════════════

/// Encode an EC read for `\_SB.AMW0.WMBC 0 4 <data>`.
/// Bits 32-47 = 0x0100 (read operation), bits 0-15 = address.
/// (Written in decimal — 1_099_511_627_776 == 0x10000000000 — to avoid a
/// hex-underscore miscount; verify against the Python source if you touch this.)
pub fn encode_read(address: u16) -> u64 {
    1_099_511_627_776u64 + address as u64
}

/// Encode an EC write for `\_SB.AMW0.WMBC 0 4 <data>`.
/// Bits 32-47 = 0x0000 (write operation), bits 16-31 = value, bits 0-15 = address.
pub fn encode_write(value: u8, address: u16) -> u64 {
    ((value as u64) << 16) + address as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_matches_python_reference() {
        // \_SB.AMW0.WMBC 0 4 1050449  -> turbo write, from EC_discovery.txt
        // encode_write(0x10, 0x0751) should equal 1050449
        assert_eq!(encode_write(0x10, EC_ADDR_MANUAL_FAN_CTRL), 1_050_449);
        // \_SB.AMW0.WMBC 0 4 1873 -> balanced write (value 0 at addr 0x0751 = 1873)
        assert_eq!(encode_write(0x00, EC_ADDR_MANUAL_FAN_CTRL), 1873);
        // \_SB.AMW0.WMBC 0 4 10487633 -> office/custom write (0xA0 at 0x0751)
        assert_eq!(encode_write(0xA0, EC_ADDR_MANUAL_FAN_CTRL), 10_487_633);
    }
}
