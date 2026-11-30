//! Constants + user-tunable settings, ported 1:1 from the Python `config/` package.
//!
//! Every EC address, PWM limit and profile value here was reverse-engineered
//! against a specific Tongfang/AiStone X6RP57TW (ITE IT5570E-256, EC-V14.6).
//! Do NOT "correct" these against the mainline kernel driver's addresses —
//! that driver targets a different Uniwill chassis variant and its addresses
//! do not work on this board. See `fan::EC_ADDR_PWM_1` doc comment.

pub mod colors;
pub mod fan;
pub mod keyboard;
pub mod rgb;
pub mod settings;

pub use colors::colors;
pub use fan::{power_profile, power_profiles, safe_preset, safe_presets, FanMode, PowerProfile};
pub use keyboard::{
    key_map, keyboard_layout, secondary_zones, sectors, zone_to_key, zone_to_rc, LayoutKey,
};
pub use rgb::{profiles_dir, MAX_BRIGHTNESS, TOTAL_ZONES};
pub use settings::{GpuTempSource, Settings};
