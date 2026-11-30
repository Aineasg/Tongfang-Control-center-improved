//! RGB keyboard hardware constants.
//!
//! These describe the ITE 8291 RGB controller. You should NOT need to change
//! these unless you are porting this to a different laptop model.

/// The ITE 8291 chip accepts brightness 0-50 internally; the GUI exposes the
/// same 0-50 range so values map 1:1 to the hardware.
pub const MAX_BRIGHTNESS: u8 = 50;

/// 126 individually-addressable LED zones (6 rows × 21 cols on the ITE matrix).
pub const TOTAL_ZONES: u32 = 126;

/// Convert an internal 0-50 channel value to the 0-255 range the USB/HID
/// peripherals take. `MAX_BRIGHTNESS` maps exactly to 255.
///
/// This lived in two places — `kbd-hal`'s private `scale()` as `v * 5.1`, and
/// an inline `(v / 50.0) * 255.0` closure in the GUI's devices tab. Same
/// function (255/50 = 5.1), but a palette entry could have drifted between
/// them; `scale_matches_the_old_formulas` pins all 51 inputs.
///
/// Values above `MAX_BRIGHTNESS` saturate rather than wrapping — a hand-edited
/// state file is the only way to get one, and it should not produce a random
/// colour.
pub fn scale_to_u8(v: u8) -> u8 {
    ((v.min(MAX_BRIGHTNESS) as f32 / MAX_BRIGHTNESS as f32) * 255.0).round() as u8
}

/// Runtime files — kept in /tmp so they're cleared on reboot (stateless).
pub const PID_FILE: &str = "/tmp/kbd-rgb.pid";
pub const STATE_FILE: &str = "/tmp/kbd-rgb-state.json";

/// Saved color profiles directory: `~/.config/rgb-fan-controller/profiles`.
pub fn profiles_dir() -> std::path::PathBuf {
    dirs_home()
        .join(".config")
        .join("rgb-fan-controller")
        .join("profiles")
}

/// Tiny local stand-in for the `dirs` crate so app-config has zero
/// third-party deps beyond serde. Swap for `dirs::home_dir()` later if
/// you'd rather pull in that crate everywhere.
fn dirs_home() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_matches_the_old_formulas() {
        for v in 0..=MAX_BRIGHTNESS {
            let kbd_hal = ((v as f32) * 5.1).round().clamp(0.0, 255.0) as u8;
            let gui = ((v as f32 / 50.0) * 255.0).round() as u8;
            assert_eq!(scale_to_u8(v), kbd_hal, "kbd-hal formula differs at {v}");
            assert_eq!(scale_to_u8(v), gui, "gui formula differs at {v}");
        }
        assert_eq!(scale_to_u8(0), 0);
        assert_eq!(scale_to_u8(MAX_BRIGHTNESS), 255);
        // Out-of-range input saturates instead of wrapping past 255.
        assert_eq!(scale_to_u8(255), 255);
    }
}
