//! Profile persistence — save/restore RGB color state across every device.
//!
//! Ported from `core/profile_store.py`. This is the single place that knows
//! about profile *files*: where they live, what's in them, and how to apply
//! one back to hardware. The GUI layer just calls `collect_state()` /
//! `apply_state()` and `save_profile()` / `load_profile()` — it doesn't
//! touch JSON or paths directly.
//!
//! A profile looks like:
//! ```json
//! {
//!   "keyboard": {"<zone>": [r, g, b], ...},
//!   "redragon": {...} | null,
//!   "logitech": {...} | null
//! }
//! ```
//! `redragon`/`logitech` are `null` when that device wasn't connected at
//! save time. On load, a null or a device that's no longer connected is
//! skipped rather than erroring — a profile saved with all three
//! peripherals attached should still load cleanly on a session where only
//! the built-in keyboard is present.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use kbd_hal::KeyboardController;
use rgb_devices::{DeviceSnapshot, RGBDevice};
use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "/tmp/kbd-rgb-state.json";

/// JSON-friendly mirror of `rgb_devices::DeviceSnapshot` (that struct
/// intentionally has no serde dependency — this crate is the only one that
/// needs to serialize it).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceSnapshotJson {
    pub zone_colors: HashMap<String, [u8; 3]>,
    pub mode: usize,
    pub brightness: i32,
    pub speed: i32,
}

impl From<&DeviceSnapshot> for DeviceSnapshotJson {
    fn from(s: &DeviceSnapshot) -> Self {
        Self {
            zone_colors: s.zone_colors.iter().map(|(z, (r, g, b))| (z.to_string(), [*r, *g, *b])).collect(),
            mode: s.mode,
            brightness: s.brightness,
            speed: s.speed,
        }
    }
}

impl DeviceSnapshotJson {
    pub fn to_snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            zone_colors: self
                .zone_colors
                .iter()
                .filter_map(|(z, rgb)| z.parse::<usize>().ok().map(|z| (z, (rgb[0], rgb[1], rgb[2]))))
                .collect(),
            mode: self.mode,
            brightness: self.brightness,
            speed: self.speed,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileState {
    pub keyboard: HashMap<String, [u8; 3]>,
    #[serde(default)]
    pub redragon: Option<DeviceSnapshotJson>,
    #[serde(default)]
    pub logitech: Option<DeviceSnapshotJson>,
    /// Legacy key from before profiles covered all three devices — an old
    /// save file might have just "colors" with no per-device split.
    #[serde(default)]
    pub colors: Option<HashMap<String, [u8; 3]>>,
}

// ── Profile directory ─────────────────────────────────────────────────────

pub fn ensure_profiles_dir() -> std::io::Result<()> {
    fs::create_dir_all(app_config::rgb::profiles_dir())
}

/// Return saved profile names, sorted, or `[]` if none exist yet.
pub fn list_profiles() -> Vec<String> {
    if ensure_profiles_dir().is_err() {
        return Vec::new();
    }
    let dir = app_config::rgb::profiles_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                path.file_stem().map(|s| s.to_string_lossy().to_string())
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

// ── Collect / apply state across all devices ──────────────────────────────

/// Snapshot every connected device's current colors into one struct.
pub fn collect_state(
    kbd: &KeyboardController,
    redragon: Option<&dyn RGBDevice>,
    logitech: Option<&dyn RGBDevice>,
) -> ProfileState {
    ProfileState {
        keyboard: kbd.snapshot().into_iter().map(|(z, (r, g, b))| (z.to_string(), [r, g, b])).collect(),
        redragon: redragon
            .filter(|d| d.state().connected)
            .map(|d| DeviceSnapshotJson::from(&d.snapshot())),
        logitech: logitech
            .filter(|d| d.state().connected)
            .map(|d| DeviceSnapshotJson::from(&d.snapshot())),
        colors: None,
    }
}

/// Restore a profile/last-state struct to every device that's connected.
///
/// Each device is restored independently; a bad entry (e.g. a hand-edited
/// profile with a typo'd zone number) is skipped rather than aborting the
/// whole restore.
pub fn apply_state(
    state: &ProfileState,
    kbd: &mut KeyboardController,
    redragon: Option<&mut dyn RGBDevice>,
    logitech: Option<&mut dyn RGBDevice>,
) {
    let kbd_colors = if !state.keyboard.is_empty() { Some(&state.keyboard) } else { state.colors.as_ref() };

    if let Some(colors) = kbd_colors {
        let parsed: HashMap<u32, (u8, u8, u8)> = colors
            .iter()
            .filter_map(|(z, rgb)| z.parse::<u32>().ok().map(|z| (z, (rgb[0], rgb[1], rgb[2]))))
            .collect();
        if !parsed.is_empty() {
            kbd.restore(&parsed);
        }
    }

    if let Some(device) = redragon {
        if let Some(snap) = &state.redragon {
            if device.state().connected {
                device.restore(&snap.to_snapshot());
            } else {
                log::info!("Skipping 'redragon' profile data — device not connected");
            }
        }
    }

    if let Some(device) = logitech {
        if let Some(snap) = &state.logitech {
            if device.state().connected {
                device.restore(&snap.to_snapshot());
            } else {
                log::info!("Skipping 'logitech' profile data — device not connected");
            }
        }
    }
}

// ── Named profiles (save/load via the Profile bar) ────────────────────────

/// Validate a user-supplied profile name before it becomes a file name.
/// Names come straight from a GUI text field, so anything that could escape
/// the profiles directory (`../x`, `a/b`) or hide the file (leading dot) is
/// rejected rather than silently written somewhere surprising.
fn profile_file_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\', '\0']) {
        log::error!("Invalid profile name: {name:?}");
        return None;
    }
    Some(format!("{name}.json"))
}

/// Write a named profile. Returns the path on success.
pub fn save_profile(name: &str, state: &ProfileState) -> Option<PathBuf> {
    if ensure_profiles_dir().is_err() {
        return None;
    }
    let path = app_config::rgb::profiles_dir().join(profile_file_name(name)?);
    match serde_json::to_string_pretty(state) {
        Ok(json) => match fs::write(&path, json) {
            Ok(()) => {
                log::info!("Profile saved: {}", path.display());
                Some(path)
            }
            Err(e) => {
                log::error!("Failed to save profile '{name}': {e}");
                None
            }
        },
        Err(e) => {
            log::error!("Failed to serialize profile '{name}': {e}");
            None
        }
    }
}

/// Read a named profile. Returns `None` if missing or unreadable.
pub fn load_profile(name: &str) -> Option<ProfileState> {
    let path = app_config::rgb::profiles_dir().join(profile_file_name(name)?);
    if !path.exists() {
        log::error!("Profile not found: {}", path.display());
        return None;
    }
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(state) => Some(state),
            Err(e) => {
                log::error!("Failed to parse profile '{name}': {e}");
                None
            }
        },
        Err(e) => {
            log::error!("Failed to read profile '{name}': {e}");
            None
        }
    }
}

// ── Last-state auto-save (restored automatically on next launch) ─────────

pub fn save_last_state(state: &ProfileState) {
    match serde_json::to_string(state) {
        Ok(json) => {
            if let Err(e) = fs::write(STATE_FILE, json) {
                log::debug!("Could not persist last state to {STATE_FILE}: {e}");
            }
        }
        Err(e) => log::debug!("Could not serialize last state: {e}"),
    }
}

pub fn load_last_state() -> Option<ProfileState> {
    let path = std::path::Path::new(STATE_FILE);
    if !path.exists() {
        return None;
    }
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).ok(),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names_cannot_escape_the_directory() {
        assert!(profile_file_name("../evil").is_none());
        assert!(profile_file_name("a/b").is_none());
        assert!(profile_file_name("a\\b").is_none());
        assert!(profile_file_name(".hidden").is_none());
        assert!(profile_file_name("   ").is_none());
        assert_eq!(profile_file_name(" gaming "), Some("gaming.json".into()));
    }
}
