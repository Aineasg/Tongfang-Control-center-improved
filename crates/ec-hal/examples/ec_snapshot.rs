//! Dump the raw 256-byte EC I/O window (`/sys/kernel/debug/ec/ec0/io`) as a
//! hex view, and optionally save the raw bytes to a file for `ec_diff`.
//!
//! This exists because guessing a register's meaning from one static
//! snapshot is exactly how the wrong RPM/PL/tau addresses got into this
//! project in the first place (see the fact-check notes in the original
//! Python repo). The reliable way to find what a byte means is to diff two
//! snapshots taken in genuinely different, already-proven-safe states.
//!
//! Usage:
//!   cargo run -p ec-hal --example ec_snapshot                    # just print
//!   cargo run -p ec-hal --example ec_snapshot -- /tmp/boost.bin  # print + save
//!
//! Suggested workflow for the fan-speed-byte investigation:
//!   1. Switch to Balanced (already-proven 0x0751 write), let the fan settle.
//!   2. cargo run -p ec-hal --example ec_snapshot -- /tmp/balanced.bin
//!   3. Switch to Boost/Turbo, let the fan spin up.
//!   4. cargo run -p ec-hal --example ec_snapshot -- /tmp/boost.bin
//!   5. cargo run -p ec-hal --example ec_diff -- /tmp/balanced.bin /tmp/boost.bin
//!
//! Any byte that changed in a way that tracks what you hear/feel is a much
//! stronger candidate than a single-snapshot guess.

use std::env;
use std::fs;

const EC_SYS_IO_PATH: &str = "/sys/kernel/debug/ec/ec0/io";

fn main() {
    let args: Vec<String> = env::args().collect();
    let out_path = args.get(1);

    let data = match fs::read(EC_SYS_IO_PATH) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Failed to read {EC_SYS_IO_PATH}: {e}");
            eprintln!("(needs system/systemd/control-center-hw-perms.service installed, or run with sudo)");
            std::process::exit(1);
        }
    };

    print_hex(&data);

    match out_path {
        Some(path) => match fs::write(path, &data) {
            Ok(()) => println!("\nSaved {} bytes to {path}", data.len()),
            Err(e) => {
                eprintln!("Failed to write snapshot to {path}: {e}");
                std::process::exit(1);
            }
        },
        None => {
            println!("\n(no output path given — pass one to save this snapshot for ec_diff, e.g.:");
            println!("  cargo run -p ec-hal --example ec_snapshot -- /tmp/state.bin)");
        }
    }
}

fn print_hex(data: &[u8]) {
    for (row, chunk) in data.chunks(16).enumerate() {
        let offset = row * 16;
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
        let ascii: String = chunk
            .iter()
            .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
            .collect();
        println!("{offset:08x}: {:<47} {ascii}", hex.join(" "));
    }
}
