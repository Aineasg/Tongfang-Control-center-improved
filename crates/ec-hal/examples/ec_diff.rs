//! Diff two raw EC I/O window snapshots (captured with `ec_snapshot`) and
//! print every byte offset that changed, in both hex and decimal, plus the
//! signed delta.
//!
//! Usage:
//!   cargo run -p ec-hal --example ec_diff -- /tmp/balanced.bin /tmp/boost.bin
//!
//! Read the output next to what you actually heard/felt from the fan during
//! the capture. A byte is only a good "fan speed" candidate if it moved in
//! the direction you'd expect AND by a plausible amount — not just because
//! it happened to change.

use std::env;
use std::fs;

fn main() {
    let args: Vec<String> = env::args().collect();
    let (Some(path_a), Some(path_b)) = (args.get(1), args.get(2)) else {
        eprintln!("Usage: ec_diff <snapshot_a> <snapshot_b>");
        std::process::exit(1);
    };

    let a = read_or_exit(path_a);
    let b = read_or_exit(path_b);

    if a.len() != b.len() {
        eprintln!("Warning: snapshot sizes differ ({} vs {} bytes) — comparing the shorter length", a.len(), b.len());
    }

    println!("offset    {path_a:>14}   {path_b:>14}   delta");
    println!("-------   --------------   --------------   -----");

    let mut any = false;
    for (i, (&byte_a, &byte_b)) in a.iter().zip(b.iter()).enumerate() {
        if byte_a != byte_b {
            any = true;
            let delta = byte_b as i16 - byte_a as i16;
            println!(
                "{i:#06x}    0x{byte_a:02x} ({byte_a:>3})     0x{byte_b:02x} ({byte_b:>3})     {delta:+}"
            );
        }
    }

    if !any {
        println!("(no differences — either the states weren't actually different, or this snapshot pair \
                   doesn't cover the register you're looking for)");
    }
}

fn read_or_exit(path: &str) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| {
        eprintln!("Failed to read {path}: {e}");
        std::process::exit(1);
    })
}
