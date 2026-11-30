//! `control-center-cli`: the JSON front end for desktop shells and status bars.
//!
//!   control-center-cli status
//!   control-center-cli profile office|balanced|turbo
//!   control-center-cli fan auto|boost
//!   control-center-cli kbd-brightness 0-50
//!   control-center-cli kbd-color R G B          (each 0-50)
//!   control-center-cli kbd-effect NAME [SPEED]  (breathing wave random rainbow
//!                                                ripple marquee raindrop aurora
//!                                                fireworks; speed 1-10)
//!
//! Prints ONE JSON object and exits 0; failures set "error". Only writes that
//! README marks validated on hardware are exposed: the fan-mode byte (0x0751)
//! and the ITE 8291 keyboard. Power limits, cTGP and the custom curve stay in
//! the full GUI.
//!
//! `status` reads only the ec_sys window and one `sensors` call: no acpi_call
//! (one global buffer, shared with the GUI and power_profile_sync), no NVML
//! (it can wake the dGPU), and no keyboard open (that claims its USB
//! interface; brightness comes from the GUI's saved state instead).

use app_config::fan::FanMode;
use ec_hal::EcController;
use kbd_hal::KeyboardController;
use serde_json::{json, Value};

const EFFECTS: [&str; 9] = [
    "breathing", "wave", "random", "rainbow", "ripple", "marquee", "raindrop", "aurora", "fireworks",
];

fn saved_kbd_brightness() -> Option<u8> {
    let home = std::env::var_os("HOME")?;
    let text = std::fs::read_to_string(
        std::path::Path::new(&home).join(".config/rgb-fan-controller/last-state.txt"),
    )
    .ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("brightness:"))
        .and_then(|v| v.trim().parse().ok())
}

fn kbd_present() -> bool {
    std::fs::read_dir("/sys/bus/usb/devices").is_ok_and(|rd| {
        rd.flatten().any(|e| {
            let p = e.path();
            let rd = |f: &str| std::fs::read_to_string(p.join(f)).unwrap_or_default();
            rd("idVendor").trim().eq_ignore_ascii_case(&format!("{:04x}", kbd_hal::VENDOR_ID))
                && kbd_hal::PRODUCT_IDS
                    .iter()
                    .any(|id| rd("idProduct").trim().eq_ignore_ascii_case(&format!("{id:04x}")))
        })
    })
}

fn status() -> Value {
    let ec = EcController::new(None);
    let (ready, missing) = ec.check_requirements();
    let fan = ec.read_status();
    let mut v = json!({
        "ok": fan.is_some(),
        "ec_ready": ready,
        "missing": missing,
        "kbd": { "present": kbd_present(), "brightness": saved_kbd_brightness() },
        "effects": EFFECTS,
        "gui": std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("control-center").is_file()))
            .unwrap_or(false),
    });
    match fan {
        Some(s) => {
            let mode = match s.fan_mode_id {
                FanMode::BOOST => "boost",
                FanMode::TURBO => "turbo",
                FanMode::OFFICE => "office",
                FanMode::BALANCED => "balanced",
                _ => "other",
            };
            v["fan"] = json!({
                "mode": mode,
                "mode_name": s.fan_mode,
                "mode_id": s.fan_mode_id,
                "level": s.fan_level,
                "cpu_temp": s.cpu_temp,
                "board_temp": s.board_temp,
                "on_ac": s.on_ac,
            });
        }
        None => {
            v["error"] = json!(if missing.is_empty() {
                "the EC window could not be read".to_string()
            } else {
                missing.join("; ")
            })
        }
    }
    v
}

fn ec_result(r: Result<bool, ec_hal::EcError>) -> Value {
    match r {
        Ok(true) => json!({ "ok": true }),
        Ok(false) => json!({ "ok": false, "error": "the EC write did not go through" }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

fn kbd(f: impl FnOnce(&mut KeyboardController) -> bool) -> Value {
    let mut k = KeyboardController::new();
    if !k.is_available() {
        return json!({ "ok": false,
            "error": "keyboard not reachable (is the full Control Centre holding it?)" });
    }
    if f(&mut k) { json!({ "ok": true }) } else { json!({ "ok": false, "error": "keyboard write failed" }) }
}

fn byte(s: &str, max: u8) -> Option<u8> {
    s.parse::<u8>().ok().filter(|v| *v <= max)
}

fn run(args: &[String]) -> Value {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.as_slice() {
        ["status"] => status(),
        ["profile", p @ ("office" | "balanced" | "turbo")] => {
            ec_result(EcController::new(None).apply_power_profile(p))
        }
        ["fan", "auto"] => ec_result(EcController::new(None).set_fan_mode(FanMode::BALANCED)),
        ["fan", "boost"] => ec_result(EcController::new(None).set_fan_mode(FanMode::BOOST)),
        ["kbd-brightness", n] => match byte(n, 50) {
            Some(n) => kbd(|k| { k.set_brightness(n); true }),
            None => json!({ "ok": false, "error": "brightness is 0-50" }),
        },
        ["kbd-color", r, g, b] => match (byte(r, 50), byte(g, 50), byte(b, 50)) {
            (Some(r), Some(g), Some(b)) => kbd(|k| { k.set_all(r, g, b); true }),
            _ => json!({ "ok": false, "error": "colour channels are 0-50" }),
        },
        ["kbd-effect", name, rest @ ..] if EFFECTS.contains(name) && rest.len() <= 1 => {
            match rest.first().map_or(Some(5), |s| byte(s, 10).filter(|v| *v >= 1)) {
                Some(speed) => kbd(|k| k.set_effect(name, speed)),
                None => json!({ "ok": false, "error": "speed is 1-10" }),
            }
        }
        _ => json!({ "ok": false, "error":
            "usage: status | profile office|balanced|turbo | fan auto|boost | \
             kbd-brightness N | kbd-color R G B | kbd-effect NAME [SPEED]" }),
    }
}

fn main() {
    // Logs go to stderr and never mix into the one JSON line on stdout.
    let _ = log::set_logger(&NOOP).map(|()| log::set_max_level(log::LevelFilter::Off));
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("{}", run(&args));
}

struct Noop;
static NOOP: Noop = Noop;
impl log::Log for Noop {
    fn enabled(&self, _: &log::Metadata) -> bool { false }
    fn log(&self, _: &log::Record) {}
    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

    #[test]
    fn rejects_bad_input_without_touching_hardware() {
        for bad in [
            &["profile", "max"][..], &["fan", "custom"], &["kbd-brightness", "51"],
            &["kbd-color", "1", "2"], &["kbd-color", "0", "0", "99"],
            &["kbd-effect", "strobe"], &["kbd-effect", "wave", "0"], &["kbd-effect", "wave", "11"],
            &["nope"], &[],
        ] {
            let v = run(&s(bad));
            assert_eq!(v["ok"], json!(false), "{bad:?} -> {v}");
            assert!(v["error"].is_string(), "{bad:?} -> {v}");
        }
    }
}
