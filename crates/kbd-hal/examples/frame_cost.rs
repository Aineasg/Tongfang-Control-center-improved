//! Measure what one full-keyboard frame actually costs over USB.
//!
//! The animation engine's frame interval has to be derived from this number,
//! not guessed: a frame is `enable_user_mode` + 6 × (`set_row_index` +
//! `send_data`) = 13 control transfers, and the worker thread has to fit
//! command handling in between them. If a frame costs more than the interval,
//! clicks queue up behind animation frames.
//!
//! Run with the app closed (it holds the USB handle):
//!   cargo run -p kbd-hal --release --example frame_cost

use std::time::Instant;

use kbd_hal::KeyboardController;

fn main() {
    let mut kbd = KeyboardController::new();
    if !kbd.is_available() {
        eprintln!("ITE 8291 not open — is the app still running?");
        std::process::exit(1);
    }

    // Alternate between two colours so nothing can be optimised away and the
    // keyboard visibly ticks while the numbers are collected.
    let mut samples = Vec::new();
    for i in 0..60 {
        let v = if i % 2 == 0 { 12u8 } else { 30u8 };
        for zone in 0..app_config::rgb::TOTAL_ZONES {
            kbd.write_zone(zone, v, 0, v / 2);
        }
        let t = Instant::now();
        kbd.push_frame_only();
        samples.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean: f64 = samples.iter().sum::<f64>() / samples.len() as f64;
    println!("frames: {}", samples.len());
    println!("min    {:.2} ms", samples[0]);
    println!("median {:.2} ms", samples[samples.len() / 2]);
    println!("mean   {mean:.2} ms");
    println!("p95    {:.2} ms", samples[samples.len() * 95 / 100]);
    println!("max    {:.2} ms", samples[samples.len() - 1]);
    println!("\nmax sustainable fps ≈ {:.0}", 1000.0 / samples[samples.len() * 95 / 100]);
}
