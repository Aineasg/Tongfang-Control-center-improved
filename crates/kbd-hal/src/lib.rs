//! ITE 8291 built-in RGB keyboard controller.
//!
//! Ported from `core/keyboard_controller.py`, which delegated all wire-level
//! work to the third-party `ite8291r3_ctl` pip package
//! (github.com/pobrn/ite8291r3-ctl). The protocol below is a direct, faithful
//! port of that library's `ite8291r3.py` (GPL-2.0-only), reimplemented here
//! without a runtime Python dependency.
//!
//! ## Protocol summary
//! The chip is controlled entirely via USB **control transfers** (HID
//! SET_REPORT/GET_REPORT on a feature report, report ID 0, interface 1) for
//! commands, plus plain **interrupt OUT writes** for pushing per-row LED
//! color data. There's no vendor-specific framing beyond that — no checksums,
//! no ACK packets.
//!
//! ## Two deliberate deviations from upstream, for lower latency
//! 1. **No brightness read-back.** Upstream's `enable_user_mode(brightness=None)`
//!    queries the device's *current* brightness via an extra GET_REPORT
//!    control transfer before every color push, when the caller doesn't pass
//!    one explicitly — which `keyboard_controller.py` never did. Since this
//!    struct already tracks `brightness` locally (kept in sync by
//!    `set_brightness`), we pass it explicitly instead and skip that round
//!    trip entirely. Functionally identical as long as `set_brightness` was
//!    called at least once (same as upstream after its first read), but one
//!    fewer USB transaction per color update.
//! 2. **Effect brightness is upstream's own hardcoded default (25/50),
//!    not yours.** This matches upstream exactly (`effect_fn(speed=speed)`
//!    never forwards the caller's brightness — only `speed` is
//!    parameterized) — not a change on our end, just calling it out since
//!    it's easy to assume otherwise.
//!
//! ## A latent bug in the original Python, NOT reproduced here
//! Upstream's `rainbow` effect doesn't declare a `speed` parameter at all.
//! `keyboard_controller.py`'s `set_effect()` unconditionally calls
//! `effect_fn(speed=speed)` for every effect name — which upstream's own
//! `effect()` builder raises `ValueError` for when the effect doesn't accept
//! `speed`. That exception was swallowed by keyboard_controller.py's blanket
//! `except Exception`, so in the original program, selecting "rainbow" from
//! the GUI silently did nothing and logged an error — it never worked. This
//! port fixes that (rainbow just doesn't have a speed byte to override), so
//! rainbow will actually work here where it didn't before.

use std::collections::HashMap;
use std::time::Duration;

use app_config::rgb::{MAX_BRIGHTNESS, TOTAL_ZONES};

pub mod anim;
use rusb::{Context, DeviceHandle, UsbContext};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KbdError {
    #[error("USB error: {0}")]
    Usb(#[from] rusb::Error),
    #[error("ITE 8291 keyboard not found on USB bus (vendor 048d, product in {0:?})")]
    NotFound(Vec<u16>),
    #[error("no OUT endpoint found on interface {0}")]
    NoOutEndpoint(u8),
    #[error("brightness must be between 0 and 50 inclusive (got {0})")]
    InvalidBrightness(u8),
    #[error("unknown effect: {0}")]
    UnknownEffect(String),
}

pub const VENDOR_ID: u16 = 0x048D;
/// Known-good product IDs from the upstream library, PLUS 0x600B — this
/// exact laptop's chip reports 048d:600b, which isn't in upstream's list
/// (mirrors the Python file's `ite.PRODUCT_IDS.append(0x600B)` patch).
pub const PRODUCT_IDS: [u16; 4] = [0x6004, 0x6006, 0x600B, 0xCE00];

const INTERFACE_NUM: u8 = 1;

// ── HID control-transfer constants (from ite8291r3.py's __send_ctrl/__get_ctrl) ──
// bmRequestType = build_request_type(direction, CTRL_TYPE_CLASS, CTRL_RECIPIENT_INTERFACE)
const REQ_TYPE_HOST_TO_DEVICE_CLASS_IFACE: u8 = 0x21; // OUT | class | interface
const REQ_TYPE_DEVICE_TO_HOST_CLASS_IFACE: u8 = 0xA1; // IN  | class | interface
const HID_SET_REPORT: u8 = 0x09;
const HID_GET_REPORT: u8 = 0x01;
const HID_REPORT_FEATURE_ID0: u16 = 0x0300; // wValue: (HID feature report type << 8) | report ID 0
const WINDEX_INTERFACE_1: u16 = 0x0001;
const CTRL_TIMEOUT: Duration = Duration::from_millis(300);

/// Assumed per-zone colour on a first-ever run, when there's no saved state
/// and we have no way to read the current colours back off the chip.
/// Matches `app_config::settings::Settings::default_color`.
const DEFAULT_COLOR: (u8, u8, u8) = (50, 50, 50);

/// Where the last-known keyboard state is persisted.
///
/// Deliberately under `~/.config` rather than the `/tmp` path in
/// `app_config::rgb::STATE_FILE` — `/tmp` is cleared on reboot, which would
/// throw away exactly the state we need to avoid the blank-out bug on the
/// first edit after a restart.
fn state_path() -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    home.join(".config").join("rgb-fan-controller").join("last-state.txt")
}

/// Per-zone colour map in the internal 0-50 range.
pub type ZoneColors = HashMap<u32, (u8, u8, u8)>;

/// Load persisted state. Format is one `zone:r,g,b` per line, plus a single
/// `brightness:N` line — plain text on purpose, so `kbd-hal` doesn't need a
/// serde dependency just for this and the file stays hand-inspectable.
fn load_state() -> Option<(ZoneColors, u8)> {
    let text = std::fs::read_to_string(state_path()).ok()?;
    let mut cache = HashMap::new();
    let mut brightness = 50u8;

    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("brightness:") {
            if let Ok(v) = rest.trim().parse::<u8>() {
                brightness = v.min(50);
            }
            continue;
        }
        let Some((zone_str, rgb_str)) = line.split_once(':') else { continue };
        let Ok(zone) = zone_str.trim().parse::<u32>() else { continue };
        let parts: Vec<&str> = rgb_str.split(',').map(str::trim).collect();
        if parts.len() != 3 {
            continue;
        }
        let (Ok(r), Ok(g), Ok(b)) =
            (parts[0].parse::<u8>(), parts[1].parse::<u8>(), parts[2].parse::<u8>())
        else {
            continue;
        };
        cache.insert(zone, (r.min(MAX_BRIGHTNESS), g.min(MAX_BRIGHTNESS), b.min(MAX_BRIGHTNESS)));
    }

    if cache.is_empty() {
        return None;
    }

    // Fill in any zone the file didn't cover, so the map is always complete.
    for z in 0..TOTAL_ZONES {
        cache.entry(z).or_insert(DEFAULT_COLOR);
    }
    Some((cache, brightness))
}

/// An opened, claimed handle to the ITE 8291 controller.
pub struct KbdTransport {
    handle: DeviceHandle<Context>,
    out_endpoint: u8,
    detached_kernel_driver: bool,
}

impl KbdTransport {
    /// Find + open the ITE 8291 on the USB bus, detaching the kernel HID
    /// driver from interface 1 if needed (mirrors the Python fallback path —
    /// the "relaxed USB search", which is the path this exact chip needs
    /// anyway since its 048d:600b id isn't in upstream's default list and
    /// its bcdDevice may not match upstream's strict `get()` check).
    pub fn open() -> Result<Self, KbdError> {
        let context = Context::new()?;
        let devices = context.devices()?;

        for device in devices.iter() {
            let desc = match device.device_descriptor() {
                Ok(d) => d,
                Err(_) => continue,
            };
            if desc.vendor_id() != VENDOR_ID || !PRODUCT_IDS.contains(&desc.product_id()) {
                continue;
            }

            let handle = device.open()?;
            let mut detached = false;
            if handle.kernel_driver_active(INTERFACE_NUM).unwrap_or(false) {
                handle.detach_kernel_driver(INTERFACE_NUM)?;
                detached = true;
            }
            handle.claim_interface(INTERFACE_NUM)?;

            let out_endpoint = find_out_endpoint(&device, INTERFACE_NUM)?;

            log::info!(
                "ITE 8291 opened at bus {} addr {} (VID:PID {:04x}:{:04x}, OUT ep {:#04x})",
                device.bus_number(),
                device.address(),
                desc.vendor_id(),
                desc.product_id(),
                out_endpoint
            );

            return Ok(Self { handle, out_endpoint, detached_kernel_driver: detached });
        }

        Err(KbdError::NotFound(PRODUCT_IDS.to_vec()))
    }

    /// HID SET_REPORT (feature, report ID 0) on interface 1 — used for every
    /// command byte (SET_EFFECT, SET_BRIGHTNESS, SET_ROW_INDEX, ...).
    /// Zero-pads to 8 bytes, matching `__send_ctrl`'s `payload += (0,) * (8 - len(payload))`.
    fn send_ctrl(&self, payload: &[u8]) -> Result<(), KbdError> {
        let mut buf = [0u8; 8];
        let n = payload.len().min(8);
        buf[..n].copy_from_slice(&payload[..n]);
        self.handle.write_control(
            REQ_TYPE_HOST_TO_DEVICE_CLASS_IFACE,
            HID_SET_REPORT,
            HID_REPORT_FEATURE_ID0,
            WINDEX_INTERFACE_1,
            &buf,
            CTRL_TIMEOUT,
        )?;
        Ok(())
    }

    /// HID GET_REPORT (feature, report ID 0) on interface 1 — used by
    /// `get_fw_version`/`get_effect`.
    fn get_ctrl(&self, length: usize) -> Result<Vec<u8>, KbdError> {
        let mut buf = vec![0u8; length];
        self.handle.read_control(
            REQ_TYPE_DEVICE_TO_HOST_CLASS_IFACE,
            HID_GET_REPORT,
            HID_REPORT_FEATURE_ID0,
            WINDEX_INTERFACE_1,
            &mut buf,
            CTRL_TIMEOUT,
        )?;
        Ok(buf)
    }

    /// Plain interrupt OUT write — used to push a 65-byte row color buffer
    /// after a `SET_ROW_INDEX` control transfer selects which row it's for.
    fn send_data(&self, payload: &[u8]) -> Result<(), KbdError> {
        self.handle.write_interrupt(self.out_endpoint, payload, CTRL_TIMEOUT)?;
        Ok(())
    }
}

impl Drop for KbdTransport {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(INTERFACE_NUM);
        if self.detached_kernel_driver {
            let _ = self.handle.attach_kernel_driver(INTERFACE_NUM);
        }
    }
}

fn find_out_endpoint(device: &rusb::Device<Context>, interface_num: u8) -> Result<u8, KbdError> {
    let config = device.active_config_descriptor()?;
    for interface in config.interfaces() {
        if interface.number() != interface_num {
            continue;
        }
        for descriptor in interface.descriptors() {
            for endpoint in descriptor.endpoint_descriptors() {
                if endpoint.direction() == rusb::Direction::Out {
                    return Ok(endpoint.address());
                }
            }
        }
    }
    Err(KbdError::NoOutEndpoint(interface_num))
}

/// High-level controller — mirrors `KeyboardController` from
/// `core/keyboard_controller.py`, including its cache-then-flush model
/// (`write_zone` updates the cache; `flush_all_zones` pushes to hardware).
pub struct KeyboardController {
    transport: Option<KbdTransport>,
    color_cache: ZoneColors,
    rc_map: HashMap<(u8, u8), (u8, u8, u8)>,
    brightness: u8, // 0-50 hardware range
}

impl KeyboardController {
    pub fn new() -> Self {
        // The ITE 8291 protocol can ONLY write the entire 6x21 matrix at
        // once — there is no "set one key" command. So this struct must
        // always hold a complete picture of the desired state, or a partial
        // update silently blacks out every key it doesn't mention.
        //
        // That was a real bug: `rc_map` used to start empty, so on a fresh
        // launch, coloring a few keys turned the whole rest of the keyboard
        // off. (The workaround was to set a global color first, which
        // populated every zone.) Now we seed the full map up front.
        let (color_cache, brightness) = match load_state() {
            Some((cache, brightness)) => {
                log::info!("Restored last keyboard state ({} zones)", cache.len());
                (cache, brightness)
            }
            None => {
                // First ever run (or state file cleared): we can't read the
                // current colors back off the hardware, so assume the
                // documented default rather than black — that way the first
                // partial edit doesn't kill the rest of the keyboard.
                log::info!(
                    "No saved keyboard state; assuming default {:?} for all zones. \
                     The first color change will apply this to any keys you don't set.",
                    DEFAULT_COLOR
                );
                let mut cache = HashMap::new();
                for z in 0..TOTAL_ZONES {
                    cache.insert(z, DEFAULT_COLOR);
                }
                (cache, 50)
            }
        };

        let transport = match KbdTransport::open() {
            Ok(t) => Some(t),
            Err(e) => {
                log::error!("RGB device open failed: {e}");
                None
            }
        };

        let mut this = Self { transport, color_cache, rc_map: HashMap::new(), brightness };
        this.rebuild_rc_map();
        this
    }

    /// Rebuild the full (row, col) -> colour map from `color_cache`.
    /// Every mapped zone always gets an entry, so a flush never implicitly
    /// blacks out keys the caller didn't touch.
    fn rebuild_rc_map(&mut self) {
        let zone_to_rc = app_config::keyboard::zone_to_rc();
        self.rc_map.clear();
        for (&zone, &(r, g, b)) in &self.color_cache {
            if let Some(&rc) = zone_to_rc.get(&zone) {
                self.rc_map.insert(rc, (Self::scale(r), Self::scale(g), Self::scale(b)));
            }
        }
    }

    /// Convert 0-50 (internal) -> 0-255 (USB HID range). The conversion itself
    /// lives in `app_config::rgb` because the GUI needs the identical mapping
    /// for the external peripherals.
    fn scale(v: u8) -> u8 {
        app_config::rgb::scale_to_u8(v)
    }

    fn push_key_colors(&self) {
        let Some(transport) = &self.transport else { return };
        if self.rc_map.is_empty() {
            return;
        }
        if let Err(e) = protocol::send_key_colors(transport, &self.rc_map, self.brightness) {
            log::error!("RGB hardware write error: {e}");
        }
    }

    /// Persist the current colours + brightness so the next launch starts
    /// from the real state instead of guessing (see `new()` for why that
    /// matters — a partial write with an incomplete map blanks the rest of
    /// the keyboard). Failures are logged, never fatal; this is a
    /// convenience cache, not something the app depends on.
    fn save_state(&self) {
        let path = state_path();
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                log::debug!("Could not create state dir {parent:?}: {e}");
                return;
            }
        }

        let mut out = String::with_capacity(self.color_cache.len() * 16);
        out.push_str(&format!("brightness:{}\n", self.brightness));
        let mut zones: Vec<_> = self.color_cache.iter().collect();
        zones.sort_by_key(|(z, _)| **z);
        for (zone, (r, g, b)) in zones {
            out.push_str(&format!("{zone}:{r},{g},{b}\n"));
        }

        if let Err(e) = std::fs::write(&path, out) {
            log::debug!("Could not save keyboard state to {path:?}: {e}");
        }
    }

    /// Update cache + rc_map for a zone. Call `flush_all_zones()` to push.
    pub fn write_zone(&mut self, zone: u32, r: u8, g: u8, b: u8) -> bool {
        let r = r.min(MAX_BRIGHTNESS);
        let g = g.min(MAX_BRIGHTNESS);
        let b = b.min(MAX_BRIGHTNESS);
        self.color_cache.insert(zone, (r, g, b));
        if let Some(&rc) = app_config::keyboard::zone_to_rc().get(&zone) {
            self.rc_map.insert(rc, (Self::scale(r), Self::scale(g), Self::scale(b)));
        }
        true
    }

    /// Push the entire cached key map to hardware in one call.
    pub fn flush_all_zones(&self) {
        self.push_key_colors();
        self.save_state();
    }

    /// Push one animation frame straight to the hardware.
    ///
    /// Deliberately does **not** touch `color_cache` and does **not**
    /// `save_state()`. Two consequences, both wanted:
    ///
    ///  - stopping an animation and touching any normal control repaints the
    ///    user's real colours for free, because the cache still holds them;
    ///  - shutdown's `save_last_state` can't persist whatever random fire
    ///    frame happened to be on screen when the app closed.
    ///
    /// `frame` is in the internal 0-50 range and is scaled here, so callers
    /// (i.e. `anim`) work in the same units as everything else.
    pub fn push_frame(&self, frame: &anim::Frame) {
        let Some(transport) = &self.transport else { return };
        let scaled: HashMap<(u8, u8), (u8, u8, u8)> = frame
            .iter()
            .map(|(&rc, &(r, g, b))| (rc, (Self::scale(r), Self::scale(g), Self::scale(b))))
            .collect();
        if let Err(e) = protocol::send_key_colors(transport, &scaled, self.brightness) {
            log::error!("RGB animation frame error: {e}");
        }
    }

    /// Push the cached map without persisting — used by `examples/frame_cost`
    /// to time a bare frame. `flush_all_zones` is the one to use elsewhere.
    pub fn push_frame_only(&self) {
        self.push_key_colors();
    }

    /// Whether the USB device is actually open. `false` means every colour
    /// call is a silent no-op.
    pub fn is_available(&self) -> bool {
        self.transport.is_some()
    }

    /// Set all zones to one color and push immediately.
    pub fn set_all(&mut self, r: u8, g: u8, b: u8) {
        let r = r.min(MAX_BRIGHTNESS);
        let g = g.min(MAX_BRIGHTNESS);
        let b = b.min(MAX_BRIGHTNESS);
        for z in 0..TOTAL_ZONES {
            self.color_cache.insert(z, (r, g, b));
        }
        let (r8, g8, b8) = (Self::scale(r), Self::scale(g), Self::scale(b));
        self.rc_map = app_config::keyboard::zone_to_rc().values().map(|&rc| (rc, (r8, g8, b8))).collect();

        let Some(transport) = &self.transport else { return };
        let result = if r8 == 0 && g8 == 0 && b8 == 0 {
            protocol::send_turn_off(transport)
        } else {
            protocol::send_monocolor(transport, r8, g8, b8, self.brightness)
        };
        if let Err(e) = result {
            log::error!("RGB set_all error: {e}");
        }
        self.save_state();
    }

    pub fn get_zone_color(&self, zone: u32) -> Option<(u8, u8, u8)> {
        self.color_cache.get(&zone).copied()
    }

    /// Snapshot of the current per-zone color cache.
    /// Current brightness (0-50), restored from persisted state on startup.
    pub fn brightness(&self) -> u8 {
        self.brightness
    }

    pub fn get_all_colors(&self) -> ZoneColors {
        self.color_cache.clone()
    }

    /// Trigger a hardware effect (rainbow, wave, breathing, ...). See the
    /// module doc comment for the one behavioral fix vs. the original
    /// Python (rainbow now actually works).
    pub fn set_effect(&self, name: &str, speed: u8) -> bool {
        let Some(transport) = &self.transport else { return false };
        match protocol::send_effect(transport, name, speed) {
            Ok(()) => {
                log::info!("Hardware effect: {name} (speed={speed})");
                true
            }
            Err(e) => {
                log::error!("RGB effect error: {e}");
                false
            }
        }
    }

    /// Set brightness 0-50.
    pub fn set_brightness(&mut self, level: u8) {
        self.brightness = level.min(50);
        self.save_state();
        let Some(transport) = &self.transport else { return };
        if let Err(e) = protocol::send_brightness(transport, self.brightness) {
            log::error!("RGB brightness error: {e}");
        }
    }

    /// Return a serializable copy of the current colors (for `profiles`).
    pub fn snapshot(&self) -> ZoneColors {
        self.color_cache.clone()
    }

    /// Restore colors from a snapshot and push to hardware.
    pub fn restore(&mut self, colors: &ZoneColors) {
        for (&zone, &(r, g, b)) in colors {
            if zone < TOTAL_ZONES {
                self.write_zone(zone, r, g, b);
            }
        }
        self.flush_all_zones();
    }
}

impl Default for KeyboardController {
    fn default() -> Self {
        Self::new()
    }
}

/// The ITE 8291 wire protocol — ported directly from `ite8291r3.py`
/// (github.com/pobrn/ite8291r3-ctl, GPL-2.0-only).
mod protocol {
    use super::{KbdError, KbdTransport};
    use std::collections::HashMap;

    // ── Commands (ite8291r3.py `class commands`) ─────────────────────────
    const SET_EFFECT: u8 = 8;
    const SET_BRIGHTNESS: u8 = 9;
    #[allow(dead_code)]
    const SET_PALETTE_COLOR: u8 = 20; // upstream feature, unused by keyboard_controller.py
    const SET_ROW_INDEX: u8 = 22;
    #[allow(dead_code)]
    const GET_FW_VERSION: u8 = 128; // exposed via `get_fw_version()` below, for diagnostics
    const GET_EFFECT: u8 = 136;

    // ── Row buffer layout (ite8291r3.py module constants) ────────────────
    const NUM_ROWS: usize = 6;
    const NUM_COLS: usize = 21;
    const ROW_BUFFER_LEN: usize = 3 * NUM_COLS + 2; // 65
    const ROW_BLUE_OFFSET: usize = 1; // + 0*NUM_COLS
    const ROW_GREEN_OFFSET: usize = 1 + NUM_COLS; // 22
    const ROW_RED_OFFSET: usize = 1 + 2 * NUM_COLS; // 43

    /// One row's LED buffer: byte 0 padding, then 21 blue, 21 green, 21 red,
    /// then 1 trailing padding byte (65 bytes total).
    type RowBuf = [u8; ROW_BUFFER_LEN];

    fn set_pixel(row: &mut RowBuf, col: usize, r: u8, g: u8, b: u8) {
        if col >= NUM_COLS {
            return;
        }
        row[ROW_RED_OFFSET + col] = r;
        row[ROW_GREEN_OFFSET + col] = g;
        row[ROW_BLUE_OFFSET + col] = b;
    }

    fn set_row_index(transport: &KbdTransport, row_idx: u8) -> Result<(), KbdError> {
        transport.send_ctrl(&[SET_ROW_INDEX, 0x00, row_idx])
    }

    /// `__set_effect_impl` — the single control-transfer op that underlies
    /// SET_EFFECT (0x02 = write+apply), turn_off (control=0x01), and
    /// enable_user_mode (effect id 51 = "direct/user" mode).
    // The parameters ARE the 8 wire bytes of the SET_EFFECT packet, in wire
    // order — collapsing them into a struct would only obscure the 1:1
    // mapping to upstream's __set_effect_impl.
    #[allow(clippy::too_many_arguments)]
    fn set_effect_impl(
        transport: &KbdTransport,
        control: u8,
        effect: u8,
        speed: u8,
        brightness: u8,
        color: u8,
        direction_or_reactive: u8,
        save: u8,
    ) -> Result<(), KbdError> {
        transport.send_ctrl(&[SET_EFFECT, control, effect, speed, brightness, color, direction_or_reactive, save])
    }

    /// Switch the chip into "user/direct color" mode (effect id 51) at the
    /// given brightness — required before pushing per-key or solid colors.
    /// See module doc comment: brightness is passed explicitly here rather
    /// than read back from hardware, to save a USB round trip.
    fn enable_user_mode(transport: &KbdTransport, brightness: u8) -> Result<(), KbdError> {
        set_effect_impl(transport, 0x02, 51, 0, brightness, 0, 0, 0)
    }

    pub fn send_key_colors(
        transport: &KbdTransport,
        rc_map: &HashMap<(u8, u8), (u8, u8, u8)>,
        brightness: u8,
    ) -> Result<(), KbdError> {
        let mut rows: [RowBuf; NUM_ROWS] = [[0u8; ROW_BUFFER_LEN]; NUM_ROWS];
        for (&(row, col), &(r, g, b)) in rc_map {
            if (row as usize) < NUM_ROWS {
                set_pixel(&mut rows[row as usize], col as usize, r, g, b);
            }
        }

        enable_user_mode(transport, brightness)?;
        for (row_idx, buf) in rows.iter().enumerate() {
            set_row_index(transport, row_idx as u8)?;
            transport.send_data(buf)?;
        }
        Ok(())
    }

    pub fn send_monocolor(transport: &KbdTransport, r: u8, g: u8, b: u8, brightness: u8) -> Result<(), KbdError> {
        let mut row: RowBuf = [0u8; ROW_BUFFER_LEN];
        for col in 0..NUM_COLS {
            set_pixel(&mut row, col, r, g, b);
        }

        enable_user_mode(transport, brightness)?;
        for row_idx in 0..NUM_ROWS as u8 {
            set_row_index(transport, row_idx)?;
            transport.send_data(&row)?;
        }
        Ok(())
    }

    pub fn send_turn_off(transport: &KbdTransport) -> Result<(), KbdError> {
        // turn_off() == __set_effect_impl(control=0x01), everything else 0.
        set_effect_impl(transport, 0x01, 0, 0, 0, 0, 0, 0)
    }

    pub fn send_brightness(transport: &KbdTransport, level: u8) -> Result<(), KbdError> {
        if level > 50 {
            return Err(KbdError::InvalidBrightness(level));
        }
        transport.send_ctrl(&[SET_BRIGHTNESS, 0x02, level])
    }

    /// One row per known upstream effect: (effect_id, has_speed_param,
    /// default_speed, default_brightness, default_color, default_direction_
    /// or_reactive, default_save). "has_speed_param" mirrors upstream's
    /// `effect()` arg declarations exactly — `rainbow` is the one effect
    /// that doesn't declare a `speed` arg (see module doc comment for why
    /// that matters).
    struct EffectDef {
        id: u8,
        has_speed: bool,
        brightness: u8,
        color: u8,
        direction_or_reactive: u8,
    }

    fn effect_def(name: &str) -> Option<EffectDef> {
        // colors: none=0 red=1 orange=2 yellow=3 green=4 blue=5 teal=6 purple=7 random=8
        // directions: none=0 right=1 left=2 up=3 down=4
        const RANDOM: u8 = 8;
        const RIGHT: u8 = 1;
        Some(match name {
            "breathing" => EffectDef { id: 0x02, has_speed: true, brightness: 25, color: RANDOM, direction_or_reactive: 0 },
            "wave" => EffectDef { id: 0x03, has_speed: true, brightness: 25, color: 0, direction_or_reactive: RIGHT },
            "random" => EffectDef { id: 0x04, has_speed: true, brightness: 25, color: RANDOM, direction_or_reactive: 0 },
            // rainbow: upstream declares only brightness+save — no speed, no color.
            "rainbow" => EffectDef { id: 0x05, has_speed: false, brightness: 25, color: 0, direction_or_reactive: 0 },
            "ripple" => EffectDef { id: 0x06, has_speed: true, brightness: 25, color: RANDOM, direction_or_reactive: 0 },
            "marquee" => EffectDef { id: 0x09, has_speed: true, brightness: 25, color: 0, direction_or_reactive: 0 },
            "raindrop" => EffectDef { id: 0x0A, has_speed: true, brightness: 25, color: RANDOM, direction_or_reactive: 0 },
            "aurora" => EffectDef { id: 0x0E, has_speed: true, brightness: 25, color: RANDOM, direction_or_reactive: 0 },
            "fireworks" => EffectDef { id: 0x11, has_speed: true, brightness: 25, color: RANDOM, direction_or_reactive: 0 },
            _ => return None,
        })
    }

    pub fn send_effect(transport: &KbdTransport, name: &str, speed: u8) -> Result<(), KbdError> {
        let def = effect_def(name).ok_or_else(|| KbdError::UnknownEffect(name.to_string()))?;
        let speed_byte = if def.has_speed { speed } else { 0 };
        set_effect_impl(
            transport,
            0x02,
            def.id,
            speed_byte,
            def.brightness,
            def.color,
            def.direction_or_reactive,
            0, // save — upstream defaults this to 0 (don't persist to onboard memory)
        )
    }

    /// Read firmware version: (high, low, test, customer). Not used by
    /// `KeyboardController` yet, but handy for diagnostics/logging.
    #[allow(dead_code)]
    pub fn get_fw_version(transport: &KbdTransport) -> Result<(u8, u8, u8, u8), KbdError> {
        transport.send_ctrl(&[GET_FW_VERSION])?;
        let buf = transport.get_ctrl(8)?;
        Ok((buf[1], buf[2], buf[3], buf[4]))
    }

    /// Read the currently-active effect state (skips the 2-byte command
    /// echo, matching upstream's `list(buf[2:])`).
    #[allow(dead_code)]
    pub fn get_effect(transport: &KbdTransport) -> Result<Vec<u8>, KbdError> {
        transport.send_ctrl(&[GET_EFFECT])?;
        let buf = transport.get_ctrl(8)?;
        Ok(buf[2..].to_vec())
    }
}
