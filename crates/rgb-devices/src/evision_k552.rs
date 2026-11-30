//! Evision / Redragon K552 V2 RGB keyboard controller.
//!
//! Ported from OpenRGB's `EVisionKeyboardController.cpp` (GPL-2.0-or-later),
//! via `core/devices/evision_k552.py`. Original author: Adam Honse
//! (CalcProgrammer1).
//!
//! The Evision chipset is used by many budget gaming keyboards sold under
//! various brand names (Redragon, Glorious, Ajazz, Tecware, etc.). The
//! protocol uses 64-byte USB HID feature reports with a simple checksum.
//!
//! Device: VID 0x320F, PID 0x5000 (Redragon K552 V2)
//! Interface: 1, Usage Page: 0xFF1C

use std::ffi::CString;
use std::fs;

use hidapi::{HidApi, HidDevice};

use crate::{DeviceState, Mode, RGBDevice, Zone};

// ── USB identifiers ──────────────────────────────────────────────────────
pub const EVISION_VID: u16 = 0x320F;
pub const EVISION_PID: u16 = 0x5000; // Redragon K552 V2
pub const EVISION_USAGE_PAGE: u16 = 0xFF1C;

// ── Protocol constants (from OpenRGB EVisionKeyboardController.h) ────────
const COMMAND_BEGIN: u8 = 0x01;
const COMMAND_END: u8 = 0x02;
const COMMAND_SET_PARAMETER: u8 = 0x06;
#[allow(dead_code)]
const COMMAND_WRITE_CUSTOM_COLOR_DATA: u8 = 0x11;

const PARAMETER_MODE: u8 = 0x00;

const MODE_WAVE_SHORT: u8 = 0x01;
const MODE_WAVE_LONG: u8 = 0x02;
const MODE_WHEEL: u8 = 0x03;
const MODE_SPECTRUM_CYCLE: u8 = 0x04;
const MODE_BREATHING: u8 = 0x05;
const MODE_STATIC: u8 = 0x06;
const MODE_REACTIVE: u8 = 0x07;
const MODE_REACTIVE_RIPPLE: u8 = 0x08;
#[allow(dead_code)]
const MODE_CUSTOM: u8 = 0x14;

/// Redragon K552 V2 (Evision chipset) RGB keyboard controller.
///
/// Protocol: 64-byte USB HID reports with report ID 0x04.
/// Packet layout:
///   `[0]`    = 0x04 (report ID)
///   `[1-2]`  = checksum (little-endian sum of bytes `[3..64]`)
///   `[3]`    = command byte
///   `[4+]`   = command-specific data
pub struct EvisionK552 {
    state: DeviceState,
    dev: Option<HidDevice>,
}

impl EvisionK552 {
    pub fn new() -> Self {
        let mut state = DeviceState {
            name: "Redragon K552 V2".to_string(),
            vendor: "Evision / Redragon".to_string(),
            description: "Evision chipset RGB keyboard (VID 320F:5000)".to_string(),
            device_type: "keyboard".to_string(),
            ..Default::default()
        };

        // One zone: the whole keyboard (per-key custom mode would need the
        // key matrix layout from RGBController_EVisionKeyboard.cpp, which
        // we don't have — zone-based control works for all hardware effects).
        state.zones = vec![Zone::new("All Keys", 1)];

        state.modes = vec![
            Mode { has_per_led_color: true, has_brightness: true, ..Mode::new("Static", MODE_STATIC as u32) },
            Mode {
                has_per_led_color: true,
                has_speed: true,
                has_brightness: true,
                ..Mode::new("Breathing", MODE_BREATHING as u32)
            },
            Mode {
                has_speed: true,
                has_brightness: true,
                ..Mode::new("Spectrum Cycle", MODE_SPECTRUM_CYCLE as u32)
            },
            Mode { has_speed: true, has_brightness: true, ..Mode::new("Wave Short", MODE_WAVE_SHORT as u32) },
            Mode { has_speed: true, has_brightness: true, ..Mode::new("Wave Long", MODE_WAVE_LONG as u32) },
            Mode { has_speed: true, has_brightness: true, ..Mode::new("Wheel", MODE_WHEEL as u32) },
            Mode {
                has_per_led_color: true,
                has_speed: true,
                has_brightness: true,
                ..Mode::new("Reactive", MODE_REACTIVE as u32)
            },
            Mode {
                has_per_led_color: true,
                has_speed: true,
                has_brightness: true,
                ..Mode::new("Reactive Ripple", MODE_REACTIVE_RIPPLE as u32)
            },
        ];

        Self { state, dev: None }
    }

    // ── Protocol: low-level packet sending (ported from C++) ─────────────

    /// Checksum = sum of bytes `[3..64]`, stored little-endian at `[1..3]`.
    fn compute_checksum(buf: &mut [u8; 64]) {
        let checksum: u32 = buf[3..64].iter().map(|&b| b as u32).sum();
        buf[1] = (checksum & 0xFF) as u8;
        buf[2] = ((checksum >> 8) & 0xFF) as u8;
    }

    fn send_packet(&self, buf: &[u8; 64]) {
        let Some(dev) = &self.dev else { return };
        if let Err(e) = dev.write(buf) {
            log::error!("Evision HID write error: {e}");
            return;
        }
        let mut resp = [0u8; 64];
        if let Err(e) = dev.read_timeout(&mut resp, 300) {
            log::debug!("Evision HID read (response) error: {e}");
        }
    }

    /// Send the Begin packet (command 0x01). No checksum needed.
    fn send_begin(&self) {
        let mut buf = [0u8; 64];
        buf[0] = 0x04;
        buf[1] = COMMAND_BEGIN;
        buf[3] = COMMAND_BEGIN;
        self.send_packet(&buf);
    }

    /// Send the End packet (command 0x02). No checksum needed.
    fn send_end(&self) {
        let mut buf = [0u8; 64];
        buf[0] = 0x04;
        buf[1] = COMMAND_END;
        buf[3] = COMMAND_END;
        self.send_packet(&buf);
    }

    /// Send a Set Parameter packet (command 0x06).
    fn send_parameter(&self, parameter: u8, param_data: &[u8]) {
        let mut buf = [0u8; 64];
        buf[0] = 0x04;
        buf[3] = COMMAND_SET_PARAMETER;
        buf[4] = param_data.len() as u8;
        buf[5] = parameter;
        let end = (8 + param_data.len()).min(64);
        buf[8..end].copy_from_slice(&param_data[..end - 8]);
        Self::compute_checksum(&mut buf);
        self.send_packet(&buf);
    }

    /// Send the full mode + parameters packet (8 bytes of param data).
    #[allow(clippy::too_many_arguments)]
    fn send_mode_ex(&self, mode: u8, brightness: u8, speed: u8, direction: u8, random_flag: u8, r: u8, g: u8, b: u8) {
        self.send_parameter(0, &[mode, brightness, speed, direction, random_flag, r, g, b]);
    }

    #[allow(dead_code)]
    fn send_mode(&self, mode: u8) {
        self.send_parameter(PARAMETER_MODE, &[mode]);
    }
}

/// Find the `/dev/hidrawN` node for the K552's vendor-specific interface
/// (interface 1, usage page 0xFF1C) by walking `/sys/class/hidraw` directly.
///
/// `hidapi`'s Linux enumeration (`HidApi::device_list`) drops any HID device
/// whose `HID_UNIQ` (USB serial) udev property is empty — systemd-udevd
/// treats an empty property value as unset, so `device_to_hid_device_info`'s
/// `device.property_value("HID_UNIQ")?` returns `None` and the whole device
/// vanishes from enumeration. This K552 (like the laptop's built-in ITE 8291)
/// reports no USB serial, so it never appears via `device_list()` even though
/// the hidraw node exists and is readable/writable. `HidApi::open_path`
/// doesn't consult `HID_UNIQ`, so finding the path ourselves and opening it
/// directly sidesteps the bug entirely.
fn find_hidraw_path(vid: u16, pid: u16, want_interface: u32) -> Option<CString> {
    for entry in fs::read_dir("/sys/class/hidraw").ok()?.flatten() {
        let hidraw_dir = entry.path();
        let Ok(uevent) = fs::read_to_string(hidraw_dir.join("device/uevent")) else { continue };
        // HID_ID looks like "0003:0000320F:00005000" (bus:vendor:product, each hex).
        let Some(hid_id) = uevent.lines().find_map(|l| l.strip_prefix("HID_ID=")) else { continue };
        let mut parts = hid_id.split(':');
        let (Some(_bus), Some(v), Some(p)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let (Ok(v), Ok(p)) = (u32::from_str_radix(v, 16), u32::from_str_radix(p, 16)) else { continue };
        if v != vid as u32 || p != pid as u32 {
            continue;
        }

        // The `device` symlink points at the "hid" node; its parent directory
        // is the USB interface, which carries `bInterfaceNumber`.
        let Ok(hid_dir) = fs::canonicalize(hidraw_dir.join("device")) else { continue };
        let Some(iface_dir) = hid_dir.parent() else { continue };
        let Ok(iface_num_str) = fs::read_to_string(iface_dir.join("bInterfaceNumber")) else { continue };
        let Ok(iface_num) = iface_num_str.trim().parse::<u32>() else { continue };
        if iface_num != want_interface {
            continue;
        }

        let node_name = entry.file_name();
        let dev_path = format!("/dev/{}", node_name.to_string_lossy());
        return CString::new(dev_path).ok();
    }
    None
}

impl Default for EvisionK552 {
    fn default() -> Self {
        Self::new()
    }
}

impl RGBDevice for EvisionK552 {
    fn state(&self) -> &DeviceState {
        &self.state
    }
    fn state_mut(&mut self) -> &mut DeviceState {
        &mut self.state
    }

    fn connect(&mut self) -> bool {
        let api = match HidApi::new() {
            Ok(a) => a,
            Err(e) => {
                log::error!("Failed to init HID backend: {e}");
                return false;
            }
        };

        // Normal path: hidapi's own enumeration, filtered on the vendor
        // interface's usage page.
        let path = api
            .device_list()
            .find(|d| d.vendor_id() == EVISION_VID && d.product_id() == EVISION_PID && d.usage_page() == EVISION_USAGE_PAGE)
            .map(|d| d.path().to_owned())
            // Fallback: this keyboard reports no USB serial number, and
            // hidapi's Linux backend silently drops any device with an
            // empty `HID_UNIQ` udev property from `device_list()` (see
            // `find_hidraw_path` doc comment). Walk sysfs ourselves.
            .or_else(|| find_hidraw_path(EVISION_VID, EVISION_PID, 1));

        let Some(path) = path else {
            // Not-found is the normal case when the peripheral isn't plugged
            // in — info, not error (open failures below stay errors).
            log::info!(
                "Evision keyboard not found (VID {EVISION_VID:04X} PID {EVISION_PID:04X}, page {EVISION_USAGE_PAGE:04X})"
            );
            return false;
        };

        match api.open_path(&path) {
            Ok(dev) => {
                self.dev = Some(dev);
                self.state.connected = true;
                log::info!("Evision K552 V2 connected at {path:?}");
                true
            }
            Err(e) => {
                log::error!("Failed to open Evision device: {e}");
                self.dev = None;
                self.state.connected = false;
                false
            }
        }
    }

    fn disconnect(&mut self) {
        self.dev = None;
        self.state.connected = false;
        log::info!("Evision K552 V2 disconnected");
    }

    fn is_connected(&self) -> bool {
        if !self.state.connected {
            return false;
        }
        // Same `HID_UNIQ`-empty gap as `connect()`: this keyboard reports no
        // USB serial, so hidapi's `device_list()` never sees it. Check sysfs
        // directly instead of trusting that enumeration.
        find_hidraw_path(EVISION_VID, EVISION_PID, 1).is_some()
    }

    fn set_color(&mut self, zone_index: usize, r: u8, g: u8, b: u8) {
        let _ = zone_index; // Evision has one zone ("All Keys") — set_all covers it.
        self.set_all(r, g, b);
    }

    fn set_all(&mut self, r: u8, g: u8, b: u8) {
        if self.dev.is_none() {
            return;
        }
        // Map 0-100 -> 0-4 hardware brightness range; default to highest
        // if brightness hasn't been set (mirrors `if brightness == 0: brightness = 4`).
        let mut brightness = ((self.state.brightness / 25) as u8).min(4);
        if brightness == 0 {
            brightness = 4;
        }

        self.send_begin();
        self.send_mode_ex(MODE_STATIC, brightness, 0, 0, 0, r, g, b);
        self.send_end();
        self.state.zone_colors.insert(0, (r, g, b));
        log::info!("Evision static color: #{r:02X}{g:02X}{b:02X} brightness={brightness}");
    }

    fn set_mode(&mut self, mode_index: usize, speed: i32, brightness: i32) {
        if self.dev.is_none() || mode_index >= self.state.modes.len() {
            return;
        }
        // Clamp before the integer maths below: a hand-edited profile JSON
        // can carry any i32, and a negative value would wrap through `as u8`.
        let brightness = brightness.clamp(0, 100);
        let speed = speed.clamp(0, 100);
        self.state.active_mode = mode_index;
        self.state.brightness = brightness;
        self.state.last_speed = speed;

        let mode = self.state.modes[mode_index].clone();
        let hw_brightness = ((brightness / 25) as u8).min(4);
        let hw_speed = 5u8.saturating_sub((speed / 20) as u8).min(5); // 0=fastest, 5=slowest

        self.send_begin();
        self.send_mode_ex(mode.value as u8, hw_brightness, hw_speed, 0, 0, 0, 0, 0);
        self.send_end();
        log::info!("Evision mode: {} (hw={:#04x} speed={hw_speed} brightness={hw_brightness})", mode.name, mode.value);
    }

    fn set_brightness(&mut self, level: i32) {
        self.state.brightness = level.clamp(0, 100);
    }
}
