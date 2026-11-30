//! Run one host-rendered animation on the real keyboard, without the GUI.
//!
//! The unit tests in `anim` check structure — cell ranges, that fire is hotter
//! at the bottom, that it reaches the top row — but nothing automated can tell
//! you whether it *looks* like fire. This is how you check that.
//!
//! Close the app first; it holds the USB handle.
//!
//!   cargo run -p kbd-hal --release --example anim_preview -- fire 8
//!   cargo run -p kbd-hal --release --example anim_preview -- "rainbow flow" 5
//!
//! Arguments: animation name (default "fire"), seconds to run (default 6).
//! The keyboard is left showing the last frame — start the app, or pick any
//! colour, to get your own colours back.

use std::time::{Duration, Instant};

use kbd_hal::anim::{Animation, AnimationState};
use kbd_hal::KeyboardController;

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_else(|| "fire".to_string());
    let secs: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(6.0);

    let Some(kind) = Animation::from_name(&name) else {
        eprintln!("unknown animation: {name}");
        eprintln!("known: {}", Animation::ALL.map(|a| a.name()).join(", "));
        std::process::exit(2);
    };

    let kbd = KeyboardController::new();
    if !kbd.is_available() {
        eprintln!("ITE 8291 not open — is the app still running?");
        std::process::exit(1);
    }

    let interval = Duration::from_secs_f64(kind.frame_interval(5));
    println!("{} for {secs}s at {:.0}ms/frame", kind.name(), interval.as_secs_f64() * 1000.0);

    let mut state = AnimationState::new(kind, (50, 20, 0));
    let start = Instant::now();
    let mut frames = 0u32;
    while start.elapsed().as_secs_f64() < secs {
        let frame_start = Instant::now();
        kbd.push_frame(&state.tick());
        frames += 1;
        if let Some(rest) = interval.checked_sub(frame_start.elapsed()) {
            std::thread::sleep(rest);
        }
    }

    let elapsed = start.elapsed().as_secs_f64();
    println!("{frames} frames in {elapsed:.1}s = {:.1} fps", frames as f64 / elapsed);

    // Last frame as ASCII, brightest first. Row 5 (function row) prints at the
    // top so the picture matches the physical keyboard — fire should be dense
    // at the bottom and ragged at the top.
    let frame = state.tick();
    println!("\nlast frame (row 5 = function row, top):");
    for row in (0..6u8).rev() {
        print!("  r{row} ");
        for col in 0..21u8 {
            let ch = match frame.get(&(row, col)) {
                None => ' ', // no LED behind this cell
                Some(&(r, g, b)) => {
                    let lum = r as u32 + g as u32 + b as u32;
                    match lum {
                        0 => '.',
                        1..=25 => '-',
                        26..=55 => '+',
                        56..=90 => '*',
                        _ => '#',
                    }
                }
            };
            print!("{ch}");
        }
        println!();
    }
}
