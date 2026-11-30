//! Named color palette.
//!
//! All values use the 0-50 internal brightness range (see `rgb::MAX_BRIGHTNESS`).
//! Add your own colors here — they'll show up in the picker once the GUI's
//! preset list also references the name.

use std::collections::HashMap;
use std::sync::OnceLock;

pub fn colors() -> &'static HashMap<&'static str, (u8, u8, u8)> {
    static CACHE: OnceLock<HashMap<&'static str, (u8, u8, u8)>> = OnceLock::new();
    CACHE.get_or_init(|| HashMap::from([
        // ── Off / monochrome ───────────────────────────────────────────
        ("off", (0, 0, 0)),
        ("black", (0, 0, 0)),
        ("white", (50, 50, 50)),
        ("silver", (35, 35, 35)),
        ("gray", (25, 25, 25)),
        ("dim", (10, 10, 10)),
        // ── Primary ─────────────────────────────────────────────────────
        ("red", (50, 0, 0)),
        ("green", (0, 50, 0)),
        ("blue", (0, 0, 50)),
        // ── Secondary ───────────────────────────────────────────────────
        ("yellow", (50, 50, 0)),
        ("purple", (50, 0, 50)),
        ("cyan", (0, 50, 50)),
        // ── Warm tones ───────────────────────────────────────────────────
        ("orange", (50, 25, 0)),
        ("gold", (50, 40, 0)),
        ("coral", (50, 25, 20)),
        // ── Pinks / magentas ──────────────────────────────────────────────
        ("pink", (50, 0, 25)),
        ("magenta", (50, 0, 45)),
        // ── Greens ────────────────────────────────────────────────────────
        ("lime", (25, 50, 0)),
        ("teal", (0, 50, 25)),
        // ── Blues / purples ───────────────────────────────────────────────
        ("navy", (0, 0, 35)),
        ("violet", (35, 0, 50)),
        ("indigo", (25, 0, 50)),
    ]))
}
