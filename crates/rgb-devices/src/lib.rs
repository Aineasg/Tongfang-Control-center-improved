//! Shared device abstraction for external RGB peripherals (keyboards, mice).
//!
//! Ported from `core/devices/base.py`. Rust traits can't hold data, so the
//! Python base class's instance fields become a `DeviceState` struct that
//! each concrete device embeds; the `RGBDevice` trait requires accessors to
//! it (`state()` / `state_mut()`) and provides the same default behavior
//! (`is_connected`, `set_brightness`, `snapshot`, `restore`) the Python
//! base class did, in terms of those accessors + the device's own
//! `connect`/`disconnect`/`set_color`/`set_all`/`set_mode`.

use std::collections::HashMap;

pub mod evision_k552;
pub mod logitech_g502;

/// A logical lighting zone on a device (e.g. "Logo", "Wheel", "All Keys").
#[derive(Debug, Clone)]
pub struct Zone {
    pub name: String,
    pub led_count: u32,
}

impl Zone {
    pub fn new(name: impl Into<String>, led_count: u32) -> Self {
        Self { name: name.into(), led_count }
    }
}

/// A lighting mode supported by a device.
#[derive(Debug, Clone)]
pub struct Mode {
    pub name: String,
    pub value: u32,
    pub has_speed: bool,
    pub has_brightness: bool,
    pub has_per_led_color: bool,
    pub speed_min: i32,
    pub speed_max: i32,
    pub speed_default: i32,
    pub brightness_min: i32,
    pub brightness_max: i32,
    pub brightness_default: i32,
}

impl Default for Mode {
    fn default() -> Self {
        Self {
            name: String::new(),
            value: 0,
            has_speed: false,
            has_brightness: false,
            has_per_led_color: false,
            speed_min: 0,
            speed_max: 100,
            speed_default: 50,
            brightness_min: 0,
            brightness_max: 100,
            brightness_default: 100,
        }
    }
}

impl Mode {
    pub fn new(name: impl Into<String>, value: u32) -> Self {
        Self { name: name.into(), value, ..Default::default() }
    }
}

/// Shared instance state every `RGBDevice` embeds — mirrors the fields
/// `RGBDevice.__init__` set on `self` in the Python base class.
#[derive(Debug, Clone)]
pub struct DeviceState {
    pub name: String,
    pub vendor: String,
    pub description: String,
    pub device_type: String,
    pub zones: Vec<Zone>,
    pub modes: Vec<Mode>,
    pub connected: bool,
    pub brightness: i32,
    pub active_mode: usize,
    pub last_speed: i32,
    /// Tracks whatever was last successfully sent to the device, per zone
    /// index. None of these devices support reading color back over the
    /// wire, so this cache is the only way profiles know what to save.
    pub zone_colors: HashMap<usize, (u8, u8, u8)>,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self {
            name: "Unknown".to_string(),
            vendor: "Unknown".to_string(),
            description: String::new(),
            device_type: "unknown".to_string(),
            zones: Vec::new(),
            modes: Vec::new(),
            connected: false,
            brightness: 100,
            active_mode: 0,
            last_speed: 50,
            zone_colors: HashMap::new(),
        }
    }
}

/// JSON-serializable-shaped snapshot of a device's last-applied state —
/// mirrors `RGBDevice.snapshot()` / `.restore()`. Kept dependency-free here
/// (no serde) since `rgb-devices` doesn't otherwise need it; `profiles`
/// serializes this itself.
#[derive(Debug, Clone, Default)]
pub struct DeviceSnapshot {
    pub zone_colors: HashMap<usize, (u8, u8, u8)>,
    pub mode: usize,
    pub brightness: i32,
    pub speed: i32,
}

/// Base behavior for all RGB devices.
///
/// Concrete devices must implement `state`/`state_mut` (accessors to their
/// embedded `DeviceState`) plus `connect`/`disconnect`/`set_color`/`set_all`/
/// `set_mode`. Everything else has a default implementation identical to
/// the Python base class.
pub trait RGBDevice {
    fn state(&self) -> &DeviceState;
    fn state_mut(&mut self) -> &mut DeviceState;

    /// Open the device and initialize it. Returns true on success.
    fn connect(&mut self) -> bool;

    /// Close the device handle.
    fn disconnect(&mut self);

    /// Set a specific zone to an RGB color (0-255 per channel).
    fn set_color(&mut self, zone_index: usize, r: u8, g: u8, b: u8);

    /// Set all zones to one color.
    fn set_all(&mut self, r: u8, g: u8, b: u8);

    /// Switch to a hardware mode (static, breathing, spectrum, etc.).
    fn set_mode(&mut self, mode_index: usize, speed: i32, brightness: i32);

    /// Check if the device is STILL connected (live check). Override for
    /// real hot-unplug detection (cheap HID enumeration); default just
    /// returns the cached flag, matching the Python base class default.
    fn is_connected(&self) -> bool {
        self.state().connected
    }

    /// Set overall brightness (0-100). Default: store + let set_mode use it.
    fn set_brightness(&mut self, level: i32) {
        self.state_mut().brightness = level.clamp(0, 100);
    }

    fn snapshot(&self) -> DeviceSnapshot {
        let s = self.state();
        DeviceSnapshot {
            zone_colors: s.zone_colors.clone(),
            mode: s.active_mode,
            brightness: s.brightness,
            speed: s.last_speed,
        }
    }

    /// Re-apply a snapshot. Safe to call with a partial/malformed snapshot
    /// (e.g. from a profile saved on a different machine) — anything with
    /// an out-of-range zone/mode index is skipped rather than panicking.
    fn restore(&mut self, snap: &DeviceSnapshot) {
        if !self.state().connected {
            return;
        }
        self.state_mut().brightness = snap.brightness.clamp(0, 100);

        for (&zone, &(r, g, b)) in &snap.zone_colors {
            self.set_color(zone, r, g, b);
        }

        if snap.mode > 0 && snap.mode < self.state().modes.len() {
            let brightness = self.state().brightness;
            self.set_mode(snap.mode, snap.speed, brightness);
        }
    }
}
