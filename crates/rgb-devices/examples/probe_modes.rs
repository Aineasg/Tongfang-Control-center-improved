//! Hardware probe for the Redragon/Evision K552 effect modes.
//!
//! Diagnostic only — not part of the app. Sends a labelled sequence of mode
//! packets so a human can report which ones visibly did something, which is
//! the only way to tell "wrong colour bytes" from "wrong sequencing" on a
//! device that has no read-back.
//!
//! Run with a plain debug build (`cargo run -p rgb-devices --example
//! probe_modes`) — `--release` currently segfaults rustc on this toolchain.

use std::ffi::CString;
use std::fs;
use std::thread::sleep;
use std::time::Duration;

use hidapi::{HidApi, HidDevice};

const VID: u16 = 0x320F;
const PID: u16 = 0x5000;

const CMD_BEGIN: u8 = 0x01;
const CMD_END: u8 = 0x02;
const CMD_SET_PARAMETER: u8 = 0x06;

// Mode values straight from OpenRGB's EVisionKeyboardController.h.
const MODE_COLOR_WAVE_LONG: u8 = 0x02;
const MODE_SPECTRUM_CYCLE: u8 = 0x04;
const MODE_BREATHING: u8 = 0x05;
const MODE_STATIC: u8 = 0x06;
const MODE_RAINBOW_WAVE_CIRCLE: u8 = 0x12;

/// Same sysfs walk as the driver: hidapi's Linux backend drops devices with
/// an empty `HID_UNIQ`, which this keyboard has.
fn find_hidraw_path(vid: u16, pid: u16, want_interface: u32) -> Option<CString> {
    for entry in fs::read_dir("/sys/class/hidraw").ok()?.flatten() {
        let hidraw_dir = entry.path();
        let Ok(uevent) = fs::read_to_string(hidraw_dir.join("device/uevent")) else { continue };
        let Some(hid_id) = uevent.lines().find_map(|l| l.strip_prefix("HID_ID=")) else { continue };
        let mut parts = hid_id.split(':');
        let (Some(_bus), Some(v), Some(p)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let (Ok(v), Ok(p)) = (u32::from_str_radix(v, 16), u32::from_str_radix(p, 16)) else { continue };
        if v != vid as u32 || p != pid as u32 {
            continue;
        }
        let Ok(hid_dir) = fs::canonicalize(hidraw_dir.join("device")) else { continue };
        let Some(iface_dir) = hid_dir.parent() else { continue };
        let Ok(n) = fs::read_to_string(iface_dir.join("bInterfaceNumber")) else { continue };
        let Ok(n) = n.trim().parse::<u32>() else { continue };
        if n != want_interface {
            continue;
        }
        return CString::new(format!("/dev/{}", entry.file_name().to_string_lossy())).ok();
    }
    None
}

fn compute_checksum(buf: &mut [u8; 64]) {
    let checksum: u32 = buf[3..64].iter().map(|&b| b as u32).sum();
    buf[1] = (checksum & 0xFF) as u8;
    buf[2] = ((checksum >> 8) & 0xFF) as u8;
}

fn send(dev: &HidDevice, buf: &[u8; 64]) {
    if let Err(e) = dev.write(buf) {
        println!("    write error: {e}");
        return;
    }
    let mut resp = [0u8; 64];
    let _ = dev.read_timeout(&mut resp, 300);
}

fn send_begin(dev: &HidDevice) {
    let mut buf = [0u8; 64];
    buf[0] = 0x04;
    buf[1] = CMD_BEGIN;
    buf[3] = CMD_BEGIN;
    send(dev, &buf);
}

fn send_end(dev: &HidDevice) {
    let mut buf = [0u8; 64];
    buf[0] = 0x04;
    buf[1] = CMD_END;
    buf[3] = CMD_END;
    send(dev, &buf);
}

#[allow(clippy::too_many_arguments)]
fn send_mode_ex(dev: &HidDevice, mode: u8, brightness: u8, speed: u8, direction: u8, random: u8, r: u8, g: u8, b: u8) {
    let data = [mode, brightness, speed, direction, random, r, g, b];
    let mut buf = [0u8; 64];
    buf[0] = 0x04;
    buf[3] = CMD_SET_PARAMETER;
    buf[4] = data.len() as u8;
    buf[5] = 0; // parameter 0 = full mode block
    buf[8..16].copy_from_slice(&data);
    compute_checksum(&mut buf);

    println!("    param bytes: {data:02X?}");
    println!("    packet[0..16]: {:02X?}", &buf[0..16]);

    send_begin(dev);
    send(dev, &buf);
    send_end(dev);
}

/// One probe step. RGB travels as an array rather than three loose `u8`s —
/// eight positional arguments of the same type is how you send green as the
/// random flag, and it also trips clippy's `too_many_arguments`.
fn stage(dev: &HidDevice, n: u32, label: &str, mode: u8, random: u8, rgb: [u8; 3]) {
    println!("\n=== STAGE {n}: {label} ===");
    send_mode_ex(dev, mode, 4, 3, 0, random, rgb[0], rgb[1], rgb[2]);
    println!("    (watch for ~7s)");
    sleep(Duration::from_secs(7));
}

fn main() {
    let api = HidApi::new().expect("hidapi init");
    let path = find_hidraw_path(VID, PID, 1).expect("K552 vendor interface (iface 1) not found");
    println!("Opening {path:?}");
    let dev = api.open_path(&path).expect("open_path failed");

    println!("\nWatch the keyboard. Note which STAGE numbers visibly do something.");
    sleep(Duration::from_secs(2));

    const RED: [u8; 3] = [255, 0, 0];
    const NONE: [u8; 3] = [0, 0, 0];

    stage(&dev, 1, "Static RED (known-good baseline)", MODE_STATIC, 0, RED);
    stage(&dev, 2, "Breathing, random=0, colour RED", MODE_BREATHING, 0, RED);
    stage(&dev, 3, "Spectrum Cycle, random=0, rgb=0 (exact OpenRGB packet)", MODE_SPECTRUM_CYCLE, 0, NONE);
    stage(&dev, 4, "Spectrum Cycle, random=1, rgb=0", MODE_SPECTRUM_CYCLE, 1, NONE);
    stage(&dev, 5, "Rainbow Wave Circle (0x12), random=1", MODE_RAINBOW_WAVE_CIRCLE, 1, NONE);
    stage(&dev, 6, "Colour Wave Long (0x02), random=1", MODE_COLOR_WAVE_LONG, 1, NONE);

    println!("\n=== done — restoring static red ===");
    send_mode_ex(&dev, MODE_STATIC, 4, 3, 0, 0, 255, 0, 0);
}
