//! User-tunable runtime settings.
//!
//! Edit the `Default` impl below (or load overrides from a TOML/JSON file
//! later) to change animation speeds, refresh intervals, log level, window
//! size, etc. These are NOT hardware constants — see `fan.rs` / `rgb.rs`.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Settings {
    // ── Window ──────────────────────────────────────────────────────────
    pub window_width: u32,
    pub window_height: u32,
    pub window_title: String,
    pub app_id: String,

    // ── Logging ─────────────────────────────────────────────────────────
    pub log_level: String,
    pub log_file: Option<PathBuf>,

    // ── Fan status polling ──────────────────────────────────────────────
    pub fan_status_interval_ms: u64,

    // ── Device connection polling ────────────────────────────────────────
    pub device_poll_interval_ms: u64,

    // ── Animation tuning ──────────────────────────────────────────────────
    pub animation_frame_interval_secs: f64,
    pub animation_fire_frame_interval_secs: f64,
    pub animation_breath_interval_secs: f64,
    pub animation_ripple_interval_secs: f64,
    pub animation_preview_refresh_every: u32,

    // ── Persistence ────────────────────────────────────────────────────────
    pub profiles_dir: PathBuf,

    // ── GPU temperature source ────────────────────────────────────────────
    pub gpu_temp_source: GpuTempSource,

    // ── EC safety ──────────────────────────────────────────────────────────
    /// When true, a failed-validation EC write is logged + aborted instead
    /// of panicking. Flip to false only while actively debugging on the
    /// bench — this is the one knob that guards against a bad hardware write.
    pub ec_safe_mode: bool,

    // ── Power profile defaults ────────────────────────────────────────────
    pub default_power_profile: Option<String>,

    // ── Defaults ───────────────────────────────────────────────────────────
    pub default_brightness: u8,
    pub default_color: (u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuTempSource {
    Auto,
    Nvml,
    NvidiaSmi,
    None,
}

impl Default for Settings {
    fn default() -> Self {
        let log_level =
            std::env::var("RGBCONTROL_LOG").unwrap_or_else(|_| "INFO".to_string());

        Self {
            window_width: 1100,
            window_height: 750,
            window_title: "RGB + Fan + Power Controller".to_string(),
            app_id: "com.tongfang.rgb-fan-controller".to_string(),

            log_level,
            log_file: None,

            fan_status_interval_ms: 1000,
            device_poll_interval_ms: 2000,

            animation_frame_interval_secs: 0.033,
            animation_fire_frame_interval_secs: 0.06,
            animation_breath_interval_secs: 0.025,
            animation_ripple_interval_secs: 0.030,
            animation_preview_refresh_every: 2,

            profiles_dir: crate::rgb::profiles_dir(),

            gpu_temp_source: GpuTempSource::Auto,

            ec_safe_mode: true,

            default_power_profile: None,

            default_brightness: 50,
            default_color: (50, 50, 50),
        }
    }
}
