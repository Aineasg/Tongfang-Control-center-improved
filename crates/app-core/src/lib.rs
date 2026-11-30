//! Application orchestration layer.
//!
//! This is the seam between hardware (the `*-hal` crates) and the GUI on top
//! (the `gui` crate, `egui`/`eframe`). `AppState` owns every hardware handle
//! and exposes the operations the GUI's worker thread calls directly; nothing
//! in here should know anything about `egui`, windowing, or rendering.

use std::sync::{Arc, Mutex};

/// Re-exported so the GUI can name the animations without taking a direct
/// dependency on `kbd-hal` — the layering here is gui → app-core → *-hal.
pub use kbd_hal::anim;

use app_config::settings::Settings;
use battery_hal::{BatteryOptimizer, BatteryStatus};
use ec_hal::{EcController, EcError, EcFeatures, FanStatus, GpuTempProvider};
use gpu_hal::{GpuInfo, GpuReader};
use kbd_hal::KeyboardController;
use power_hal::PowerController;
use rgb_devices::evision_k552::EvisionK552;
use rgb_devices::logitech_g502::LogitechG502;
use rgb_devices::RGBDevice;

/// Adapts a shared, lockable `GpuReader` to the `GpuTempProvider` trait
/// `EcController` expects, so both `AppState` (for full GPU info: temp +
/// utilization + memory + name) and `EcController` (for temp alone, used in
/// `read_status()`) can read from the *same* NVML context instead of each
/// opening their own.
struct SharedGpuReader(Arc<Mutex<GpuReader>>);

impl GpuTempProvider for SharedGpuReader {
    fn gpu_temp_celsius(&self) -> Option<u32> {
        let mut guard = self.0.lock().ok()?;
        let t = guard.get_gpu_temp();
        (t > 0).then_some(t)
    }
}

pub struct AppState {
    pub ec: EcController,
    pub gpu: Arc<Mutex<GpuReader>>,
    pub kbd: KeyboardController,
    pub redragon: EvisionK552,
    pub logitech: LogitechG502,
    pub battery: BatteryOptimizer,
    pub settings: Settings,
    /// Live host-rendered animation, if one is running. `None` is the normal
    /// state — see the `kbd_anim_*` methods.
    kbd_anim: Option<kbd_hal::anim::AnimationState>,
    kbd_anim_speed: u8,
}

impl AppState {
    pub fn new() -> Self {
        let settings = Settings::default();
        let gpu = Arc::new(Mutex::new(GpuReader::new(settings.gpu_temp_source)));

        let mut ec = EcController::new(Some(Box::new(SharedGpuReader(gpu.clone()))));
        ec.safe_mode = settings.ec_safe_mode;

        let (ok, errors) = ec.check_requirements();
        if !ok {
            for e in &errors {
                log::warn!("EC requirement missing: {e}");
            }
        }

        let mut redragon = EvisionK552::new();
        if !redragon.connect() {
            log::info!("Redragon K552 V2 not connected (this is fine if it's not plugged in)");
        }

        let mut logitech = LogitechG502::new();
        if !logitech.connect() {
            log::info!("Logitech G502 not connected (this is fine if it's not plugged in)");
        }

        let kbd = KeyboardController::new();
        let battery = BatteryOptimizer::new();

        Self { ec, gpu, kbd, redragon, logitech, battery, settings, kbd_anim: None, kbd_anim_speed: 5 }
    }

    // ── Battery optimization ──────────────────────────────────────────────
    //
    // These block for as long as the underlying sysfs writes and `powertop`
    // take — seconds, not milliseconds. Worker thread only.

    pub fn battery_status(&self) -> BatteryStatus {
        battery_hal::read_status()
    }

    pub fn battery_optimize(&mut self, cfg: &battery_hal::Config) -> battery_hal::Report {
        self.battery.apply(cfg)
    }

    pub fn battery_restore(&mut self) -> battery_hal::Report {
        self.battery.restore()
    }

    /// True if an optimization run is currently in effect and undoable.
    pub fn battery_is_optimized(&self) -> bool {
        self.battery.is_applied()
    }

    pub fn cpu_topology_summary(&self) -> String {
        self.battery.topology().summary()
    }

    // ── Status ────────────────────────────────────────────────────────────

    /// Raw 256-byte EC I/O window for the live viewer.
    pub fn ec_window(&self) -> Option<Vec<u8>> {
        self.ec.read_ec_window()
    }

    pub fn fan_status(&self) -> Option<FanStatus> {
        self.ec.read_status()
    }

    pub fn features(&mut self) -> EcFeatures {
        self.ec.read_features()
    }

    pub fn gpu_info(&self) -> GpuInfo {
        self.gpu.lock().map(|mut g| g.get_gpu_info()).unwrap_or_default()
    }

    // ── Fan control ───────────────────────────────────────────────────────

    pub fn set_fan_mode(&mut self, mode: u8) -> Result<bool, EcError> {
        self.ec.set_fan_mode(mode)
    }

    pub fn set_custom_curve(&mut self, levels: [u8; 5]) -> Result<bool, EcError> {
        self.ec.set_custom_curve(levels)
    }

    pub fn set_fan_percent(&mut self, percent: u8) -> Result<bool, EcError> {
        self.ec.set_fan_percent(percent)
    }

    pub fn apply_fan_preset(&mut self, name: &str) -> Result<bool, EcError> {
        self.ec.apply_preset(name)
    }

    pub fn restore_safe_fan_mode(&mut self) -> Result<bool, EcError> {
        self.ec.restore_safe_mode()
    }

    // ── Power ─────────────────────────────────────────────────────────────

    pub fn read_power_limits(&mut self) -> Result<(u8, u8, u8, u8), EcError> {
        PowerController::new(&mut self.ec).read_current_limits()
    }

    pub fn set_power_limits(&mut self, pl1: u8, pl2: u8, pl4: u8, tau: u8) -> Result<bool, EcError> {
        PowerController::new(&mut self.ec).set_custom_limits(pl1, pl2, pl4, tau)
    }

    pub fn apply_power_profile(&mut self, name: &str) -> Result<bool, EcError> {
        PowerController::new(&mut self.ec).set_profile(name)
    }

    pub fn set_charge_limit(&mut self, percent: u8) -> Result<bool, EcError> {
        PowerController::new(&mut self.ec).set_charge_limit(percent)
    }

    pub fn read_charge_limit(&self) -> Result<u8, EcError> {
        self.ec.read_charge_limit()
    }

    pub fn set_gpu_ctgp(&mut self, enable: bool, offset_watts: u8) -> Result<bool, EcError> {
        PowerController::new(&mut self.ec).set_gpu_ctgp(enable, offset_watts)
    }

    pub fn is_on_ac(&self) -> bool {
        self.ec.is_on_ac()
    }

    // ── Keyboard (built-in ITE8291) ───────────────────────────────────────

    pub fn kbd_write_zone(&mut self, zone: u32, r: u8, g: u8, b: u8) {
        self.kbd.write_zone(zone, r, g, b);
    }

    /// Current per-zone colours (0-50 range), as the app believes them to
    /// be — restored from the persisted state on startup. The chip can't be
    /// read back, so this is the only source of truth for "what colour is
    /// the keyboard right now".
    pub fn kbd_colors(&self) -> std::collections::HashMap<u32, (u8, u8, u8)> {
        self.kbd.get_all_colors()
    }

    /// Current brightness (0-50).
    pub fn kbd_brightness(&self) -> u8 {
        self.kbd.brightness()
    }

    pub fn kbd_flush(&self) {
        self.kbd.flush_all_zones();
    }

    pub fn kbd_set_all(&mut self, r: u8, g: u8, b: u8) {
        self.kbd.set_all(r, g, b);
    }

    pub fn kbd_set_brightness(&mut self, level: u8) {
        self.kbd.set_brightness(level);
    }

    pub fn kbd_set_effect(&mut self, name: &str, speed: u8) -> bool {
        self.kbd.set_effect(name, speed)
    }

    // ── Host-rendered keyboard animations ─────────────────────────────────
    //
    // Unlike `kbd_set_effect` — which hands one packet to the chip's firmware
    // and forgets about it — these are rendered here, frame by frame. The
    // caller owns the clock: ask `kbd_anim_frame_interval()` how long to wait,
    // then call `kbd_anim_tick()`. `AppState` deliberately does not spawn a
    // thread; the USB handle is not `Send` and the worker thread that already
    // owns it is the right place to drive this from.

    /// Start (or switch to) an animation. Returns false for an unknown name.
    ///
    /// `color` is the user's current pick in the 0-50 range; only the
    /// colour-based animations use it.
    pub fn kbd_anim_start(&mut self, name: &str, color: (u8, u8, u8), speed: u8) -> bool {
        let Some(kind) = kbd_hal::anim::Animation::from_name(name) else {
            log::error!("unknown animation: {name}");
            return false;
        };
        self.kbd_anim_speed = speed;
        // Restarting the same animation would reset the flame to nothing, so
        // a speed or colour change keeps the existing state running.
        match &mut self.kbd_anim {
            Some(state) if state.kind() == kind => state.set_color(color),
            _ => self.kbd_anim = Some(kbd_hal::anim::AnimationState::new(kind, color)),
        }
        log::info!("Animation: {name} (speed={speed})");
        true
    }

    /// Stop animating. The keyboard keeps whatever frame was last pushed —
    /// `push_frame` never touched the colour cache, so any subsequent normal
    /// keyboard command repaints the user's real colours.
    pub fn kbd_anim_stop(&mut self) {
        if self.kbd_anim.take().is_some() {
            log::info!("Animation stopped");
        }
    }

    pub fn kbd_anim_active(&self) -> bool {
        self.kbd_anim.is_some()
    }

    /// How long the caller should wait before the next `kbd_anim_tick`, or
    /// `None` when nothing is animating.
    pub fn kbd_anim_frame_interval(&self) -> Option<std::time::Duration> {
        let state = self.kbd_anim.as_ref()?;
        Some(std::time::Duration::from_secs_f64(state.kind().frame_interval(self.kbd_anim_speed)))
    }

    /// Render and push one frame. No-op when idle.
    pub fn kbd_anim_tick(&mut self) {
        let Some(state) = self.kbd_anim.as_mut() else { return };
        let frame = state.tick();
        self.kbd.push_frame(&frame);
    }

    // ── External RGB devices ──────────────────────────────────────────────

    pub fn redragon_connected(&self) -> bool {
        self.redragon.is_connected()
    }

    pub fn logitech_connected(&self) -> bool {
        self.logitech.is_connected()
    }

    /// Hardware effect modes the K552 supports, in the order `set_mode`'s
    /// `mode_index` expects — everything past "Static" is automated
    /// multi-colour, the same category as the built-in keyboard's `EFFECTS`.
    pub fn redragon_modes(&self) -> Vec<String> {
        self.redragon.state().modes.iter().map(|m| m.name.clone()).collect()
    }

    pub fn redragon_set_mode(&mut self, mode_index: usize, speed: i32, brightness: i32) {
        self.redragon.set_mode(mode_index, speed, brightness);
    }

    pub fn redragon_set_all(&mut self, r: u8, g: u8, b: u8) {
        self.redragon.set_all(r, g, b);
    }

    pub fn logitech_set_all(&mut self, r: u8, g: u8, b: u8) {
        self.logitech.set_all(r, g, b);
    }

    // ── Profiles ──────────────────────────────────────────────────────────

    pub fn list_profiles(&self) -> Vec<String> {
        profiles::list_profiles()
    }

    pub fn save_profile(&self, name: &str) -> Option<std::path::PathBuf> {
        let state = profiles::collect_state(&self.kbd, Some(&self.redragon), Some(&self.logitech));
        profiles::save_profile(name, &state)
    }

    pub fn load_profile(&mut self, name: &str) -> bool {
        let Some(state) = profiles::load_profile(name) else { return false };
        profiles::apply_state(&state, &mut self.kbd, Some(&mut self.redragon), Some(&mut self.logitech));
        true
    }

    pub fn save_last_state(&self) {
        let state = profiles::collect_state(&self.kbd, Some(&self.redragon), Some(&self.logitech));
        profiles::save_last_state(&state);
    }

    pub fn load_last_state(&mut self) -> bool {
        let Some(state) = profiles::load_last_state() else { return false };
        profiles::apply_state(&state, &mut self.kbd, Some(&mut self.redragon), Some(&mut self.logitech));
        true
    }

    /// Clean shutdown: clear the WMI active flag so firmware goes back to
    /// managing PL values on its own, and persist the last-applied state.
    pub fn shutdown(&mut self) {
        self.save_last_state();
        PowerController::new(&mut self.ec).shutdown();
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}
