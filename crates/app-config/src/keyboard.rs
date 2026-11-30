//! Keyboard layout + zone mapping.
//!
//! Maps logical key names (e.g. "a", "f1", "numpad_5") to:
//!   - LED zone index  (`key_map`)   — the sysfs zone number for that key
//!   - ITE matrix cell (`zone_to_rc`) — the (row, col) on the ITE 8291 chip
//!
//! Also defines the visual keyboard layout (`keyboard_layout`) and named
//! "sectors" (`sectors`) used for group coloring.
//!
//! Calibrated on a Tongfang/AiStone X6RP57TW running kernel 7.x on 2026-05-09.

use std::collections::HashMap;
use std::sync::OnceLock;

// These tables are pure constants, but they used to be rebuilt from scratch
// on EVERY call — and the GUI calls them once per frame (and once per click,
// and once per zone written). Building a ~150-entry HashMap at 60fps is pure
// waste and was a major source of UI lag. Now built once, then handed out as
// a shared reference.

/// Key name → LED zone index.
///
/// The sysfs interface exposes 126 zones; some physical keys (e.g. rctrl,
/// capslock) are present on the keyboard but have no LED behind them — those
/// stay in the GUI but their zone writes are silently ignored.
pub fn key_map() -> &'static HashMap<&'static str, u32> {
    static CACHE: OnceLock<HashMap<&'static str, u32>> = OnceLock::new();
    CACHE.get_or_init(|| HashMap::from([
        ("ctrl", 0), ("lctrl", 0), ("fn", 2), ("lwin", 3), ("win", 3),
        ("lalt", 4), ("alt", 4), ("space", 7), ("ralt", 10), ("altgr", 10),
        // NOTE: zone 11 (rctrl) is absent from sysfs on this laptop — the
        // right-Ctrl button shows in the GUI but has no physical LED.
        ("rctrl", 11), ("copilot", 12),
        ("left", 13), ("up", 14), ("right", 15), ("down", 18),
        ("numpad_0", 16), ("numpad_dot", 17),
        ("lshift", 22), ("shift", 22), ("backslash_left", 23),
        ("z", 24), ("x", 25), ("c", 26), ("v", 27), ("b", 28), ("n", 29), ("m", 30),
        ("comma", 31), (",", 31), ("period", 32), (".", 32), ("slash", 33), ("/", 33),
        ("rshift", 35),
        ("numpad_1", 36), ("numpad_2", 37), ("numpad_3", 38), ("numpad_enter", 39),
        ("tab", 42),
        // NOTE: zone 43 is "non" on this laptop (CapsLock has no backlight LED).
        ("caps", 43), ("capslock", 43),
        ("a", 44), ("s", 45), ("d", 46), ("f", 47), ("g", 48),
        ("h", 49), ("j", 50), ("k", 51), ("l", 52),
        ("semicolon", 53), (";", 53), ("quote", 54), ("'", 54),
        ("backslash", 55),
        ("numpad_4", 57), ("numpad_5", 58), ("numpad_6", 59),
        ("q", 65), ("w", 66), ("e", 67), ("r", 68), ("t", 69),
        ("y", 70), ("u", 71), ("i", 72), ("o", 73), ("p", 74),
        ("lbracket", 75), ("[", 75), ("rbracket", 76), ("]", 76), ("enter", 77),
        ("numpad_7", 78), ("numpad_8", 79), ("numpad_9", 80), ("numpad_plus", 81),
        ("grave", 84), ("`", 84),
        ("1", 85), ("2", 86), ("3", 87), ("4", 88), ("5", 89),
        ("6", 90), ("7", 91), ("8", 92), ("9", 93), ("0", 94),
        ("minus", 95), ("-", 95), ("equal", 96), ("=", 96),
        ("backspace", 98), ("numlock", 99),
        ("numpad_slash", 100), ("numpad_divide", 100),
        ("numpad_multiply", 101), ("numpad_minus", 102),
        ("esc", 105), ("escape", 105),
        ("f1", 106), ("f2", 107), ("f3", 108), ("f4", 109), ("f5", 110),
        ("f6", 111), ("f7", 112), ("f8", 113), ("f9", 114), ("f10", 115),
        ("f11", 116), ("f12", 117),
        ("scrlock", 118), ("prtsc", 119),
        ("del", 120), ("delete", 120), ("home", 121), ("pgup", 122),
        ("pgdn", 123), ("end", 124),
    ]))
}

/// Keys that span multiple LED zones. Tab spans zones 42 + 63 on this
/// hardware, so coloring "tab" must write both.
pub fn secondary_zones() -> &'static HashMap<&'static str, Vec<u32>> {
    static CACHE: OnceLock<HashMap<&'static str, Vec<u32>>> = OnceLock::new();
    CACHE.get_or_init(|| HashMap::from([("tab", vec![63])]))
}

/// Zone → ITE matrix (row, col). 6 rows × 21 cols on the ITE 8291 chip.
/// Calibrated 2026-05-09 via direct USB HID scan.
pub fn zone_to_rc() -> &'static HashMap<u32, (u8, u8)> {
    static CACHE: OnceLock<HashMap<u32, (u8, u8)>> = OnceLock::new();
    CACHE.get_or_init(|| HashMap::from([
        // Row 0 — bottom row
        (0, (0, 0)), (2, (0, 2)), (3, (0, 3)), (4, (0, 4)),
        (7, (0, 7)), (10, (0, 10)), (12, (0, 12)), (13, (0, 13)),
        (14, (0, 14)), (15, (0, 15)), (16, (0, 16)), (17, (0, 17)),
        (18, (0, 18)),
        // Row 1 — ZXCV
        (22, (1, 1)), (23, (1, 2)), (24, (1, 3)), (25, (1, 4)),
        (26, (1, 5)), (27, (1, 6)), (28, (1, 7)), (29, (1, 8)),
        (30, (1, 9)), (31, (1, 10)), (32, (1, 11)), (33, (1, 12)),
        (35, (1, 14)), (36, (1, 15)), (37, (1, 16)), (38, (1, 17)),
        (39, (1, 18)),
        // Row 2 — ASDF
        (43, (2, 0)), (44, (2, 2)), (45, (2, 3)), (46, (2, 4)),
        (47, (2, 5)), (48, (2, 6)), (49, (2, 7)), (50, (2, 8)),
        (51, (2, 9)), (52, (2, 10)), (53, (2, 11)), (54, (2, 12)),
        (55, (2, 13)), (57, (2, 15)), (58, (2, 16)), (59, (2, 17)),
        // Row 3 — QWERTY
        (42, (3, 0)), (65, (3, 2)), (66, (3, 3)), (67, (3, 4)),
        (68, (3, 5)), (69, (3, 6)), (70, (3, 7)), (71, (3, 8)),
        (72, (3, 9)), (73, (3, 10)), (74, (3, 11)), (75, (3, 12)),
        (76, (3, 13)), (77, (3, 14)), (78, (3, 15)), (79, (3, 16)),
        (80, (3, 17)), (81, (3, 18)),
        // Row 4 — number row
        (84, (4, 0)), (85, (4, 1)), (86, (4, 2)), (87, (4, 3)),
        (88, (4, 4)), (89, (4, 5)), (90, (4, 6)), (91, (4, 7)),
        (92, (4, 8)), (93, (4, 9)), (94, (4, 10)), (95, (4, 11)),
        (96, (4, 12)), (98, (4, 14)), (99, (4, 15)), (100, (4, 16)),
        (101, (4, 17)), (102, (4, 18)),
        // Row 5 — function row (physical top)
        (105, (5, 0)), (106, (5, 1)), (107, (5, 2)), (108, (5, 3)),
        (109, (5, 4)), (110, (5, 5)), (111, (5, 6)), (112, (5, 7)),
        (113, (5, 8)), (114, (5, 9)), (115, (5, 10)), (116, (5, 11)),
        (117, (5, 12)), (118, (5, 13)), (119, (5, 14)), (120, (5, 15)),
        (121, (5, 16)), (122, (5, 17)), (123, (5, 18)), (124, (5, 19)),
    ]))
}

/// Reverse lookup: zone → primary key name (handy for animations / debugging).
/// Mirrors Python's dict-comprehension reversal, so when several key names
/// map to the same zone the *last* one inserted here wins — matching the
/// iteration order of `key_map()`'s literal above (e.g. zone 0 → "lctrl",
/// not "ctrl", since "lctrl" appears second in the source list).
pub fn zone_to_key() -> &'static HashMap<u32, &'static str> {
    // NOTE: HashMap has no stable iteration order, so unlike the Python
    // dict comprehension this can't reproduce "last write wins" exactly for
    // zones with multiple aliases. If you need that exact tie-break,
    // build this from an ordered `Vec` of the same pairs instead.
    static CACHE: OnceLock<HashMap<u32, &'static str>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut out = HashMap::new();
        for (&name, &zone) in key_map() {
            out.insert(zone, name);
        }
        out
    })
}

/// Named key groups ("sectors") — shown in the GUI's Sectors panel.
pub fn sectors() -> &'static HashMap<&'static str, Vec<&'static str>> {
    static CACHE: OnceLock<HashMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    CACHE.get_or_init(|| HashMap::from([
        ("wasd", vec!["w", "a", "s", "d"]),
        ("arrows", vec!["up", "down", "left", "right"]),
        ("qwerty", vec!["q", "w", "e", "r", "t", "y", "u", "i", "o", "p"]),
        ("letters", vec![
            "q", "w", "e", "r", "t", "y", "u", "i", "o", "p",
            "a", "s", "d", "f", "g", "h", "j", "k", "l",
            "z", "x", "c", "v", "b", "n", "m",
        ]),
        ("numbers", vec!["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"]),
        ("function", vec![
            "f1", "f2", "f3", "f4", "f5", "f6",
            "f7", "f8", "f9", "f10", "f11", "f12", "esc",
        ]),
        ("numpad", vec![
            "numpad_0", "numpad_1", "numpad_2", "numpad_3",
            "numpad_4", "numpad_5", "numpad_6", "numpad_7",
            "numpad_8", "numpad_9", "numlock",
        ]),
        ("modifiers", vec!["lctrl", "lshift", "lalt", "lwin", "rctrl", "rshift", "ralt", "fn"]),
    ]))
}

/// A single key on the visual keyboard widget: (label, key_name, width_units).
/// Width units are multiples of a single key width. An empty key_name renders
/// as a spacer.
#[derive(Debug, Clone, Copy)]
pub struct LayoutKey {
    pub label: &'static str,
    pub key_name: &'static str,
    pub width: f32,
}

const fn k(label: &'static str, key_name: &'static str, width: f32) -> LayoutKey {
    LayoutKey { label, key_name, width }
}

/// Visual layout for the on-screen keyboard: (row_name, keys).
///
/// Matched against photographs of the actual machine (2026-07-22), which
/// corrected two things the earlier guess had wrong:
///
///  * **Enter and backslash were swapped.** This is an ISO keyboard: the
///    tall reverse-L Enter lives at the end of the QWERTY row, and `\|`
///    sits at the end of the home row next to `'`. The zone table agrees —
///    `enter` is zone 77 at matrix (3,14) (QWERTY row) while `backslash` is
///    zone 55 at (2,13) (home row) — so the old layout contradicted the
///    calibration data it shipped with.
///  * **There is no right Ctrl.** The bottom row ends Ctrl, Fn, Win, Alt,
///    Space, AltGr, Copilot — then the arrow cluster. (Zone 11 was already
///    commented as "absent from sysfs on this laptop", which fits.)
///
/// Widths are in key units: main block ≈ 15u, then a small gap, then the
/// 4u numpad. Tall keys (ISO Enter, numpad `+` and `Enter`) are drawn as
/// single-row keys — egui's row layout has no rowspan, and the extra
/// complexity isn't worth it for a picker.
pub fn keyboard_layout() -> &'static [(&'static str, Vec<LayoutKey>)] {
    static CACHE: OnceLock<Vec<(&'static str, Vec<LayoutKey>)>> = OnceLock::new();
    CACHE.get_or_init(|| vec![
        ("fn", vec![
            k("Esc", "esc", 1.0),
            k("F1", "f1", 1.0), k("F2", "f2", 1.0), k("F3", "f3", 1.0), k("F4", "f4", 1.0),
            k("F5", "f5", 1.0), k("F6", "f6", 1.0), k("F7", "f7", 1.0), k("F8", "f8", 1.0),
            k("F9", "f9", 1.0), k("F10", "f10", 1.0), k("F11", "f11", 1.0), k("F12", "f12", 1.0),
            k("Sc", "scrlock", 1.0), k("PrtSc", "prtsc", 1.0), k("Del", "del", 1.0),
            k("", "", 0.5),
            k("Home", "home", 1.0), k("PgUp", "pgup", 1.0), k("PgDn", "pgdn", 1.0), k("End", "end", 1.0),
        ]),
        ("num", vec![
            k("`~", "grave", 1.0),
            k("1", "1", 1.0), k("2", "2", 1.0), k("3", "3", 1.0), k("4", "4", 1.0), k("5", "5", 1.0),
            k("6", "6", 1.0), k("7", "7", 1.0), k("8", "8", 1.0), k("9", "9", 1.0), k("0", "0", 1.0),
            k("-", "minus", 1.0), k("=+", "equal", 1.0), k("⌫", "backspace", 2.0),
            k("", "", 0.5),
            k("Num", "numlock", 1.0), k("/", "numpad_divide", 1.0),
            k("*", "numpad_multiply", 1.0), k("−", "numpad_minus", 1.0),
        ]),
        ("qwerty", vec![
            k("Tab", "tab", 1.5),
            k("Q", "q", 1.0), k("W", "w", 1.0), k("E", "e", 1.0), k("R", "r", 1.0), k("T", "t", 1.0),
            k("Y", "y", 1.0), k("U", "u", 1.0), k("I", "i", 1.0), k("O", "o", 1.0), k("P", "p", 1.0),
            k("[{", "lbracket", 1.0), k("]}", "rbracket", 1.0),
            // Tall ISO Enter starts here and visually wraps down a row.
            k("↵", "enter", 1.5),
            k("", "", 0.5),
            k("7", "numpad_7", 1.0), k("8", "numpad_8", 1.0), k("9", "numpad_9", 1.0),
            k("+", "numpad_plus", 1.0),
        ]),
        ("home", vec![
            k("Caps", "caps", 1.75),
            k("A", "a", 1.0), k("S", "s", 1.0), k("D", "d", 1.0), k("F", "f", 1.0), k("G", "g", 1.0),
            k("H", "h", 1.0), k("J", "j", 1.0), k("K", "k", 1.0), k("L", "l", 1.0),
            k(";:", "semicolon", 1.0), k("'\"", "quote", 1.0), k("\\|", "backslash", 1.0),
            // Space occupied by the lower half of the ISO Enter above.
            k("", "", 1.25),
            k("", "", 0.5),
            k("4", "numpad_4", 1.0), k("5", "numpad_5", 1.0), k("6", "numpad_6", 1.0),
            k("", "", 1.0),
        ]),
        ("zxcv", vec![
            k("⇧", "lshift", 1.25), k("\\|", "backslash_left", 1.0),
            k("Z", "z", 1.0), k("X", "x", 1.0), k("C", "c", 1.0), k("V", "v", 1.0), k("B", "b", 1.0),
            k("N", "n", 1.0), k("M", "m", 1.0),
            k(",<", "comma", 1.0), k(".>", "period", 1.0), k("/?", "slash", 1.0),
            k("⇧", "rshift", 2.75),
            k("", "", 0.5),
            k("1", "numpad_1", 1.0), k("2", "numpad_2", 1.0), k("3", "numpad_3", 1.0),
            k("↵", "numpad_enter", 1.0),
        ]),
        ("bottom", vec![
            k("Ctrl", "lctrl", 1.25), k("Fn", "fn", 1.0), k("Win", "lwin", 1.25),
            k("Alt", "lalt", 1.25), k("", "space", 6.25), k("AltGr", "ralt", 1.25),
            k("Copilot", "copilot", 1.25),
            // No right Ctrl on this chassis — the arrow cluster is here.
            k("", "", 0.25),
            k("▲", "up", 1.0),
            k("", "", 0.25),
            k("0", "numpad_0", 2.0), k(".", "numpad_dot", 1.0),
        ]),
        ("arrows", vec![
            k("", "", 13.75),
            k("◄", "left", 1.0), k("▼", "down", 1.0), k("►", "right", 1.0),
        ]),
    ])
}
