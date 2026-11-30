# Development notes

## What this is

A native Linux control centre for **one specific laptop**: a Tongfang/AiStone
**X6RP57TW** (Uniwill PH6PRxx barebones) — i9-14900HX, RTX 5070 Ti, ITE
IT5570E EC, ITE 8291 RGB keyboard. Rust workspace, ported from an earlier
Python/GTK4 project.

Every EC address in here is calibrated to this one machine. Addresses from the
mainline kernel `uniwill-laptop` driver target a *different* Uniwill chassis
variant and **do not work here** — do not "correct" `app-config` against them.

## Commands

```bash
cargo build --workspace            # all crates
cargo build --workspace --release
cargo test --workspace             # encode_write + buffer_to_int unit tests
cargo test -p app-config           # single crate
cargo test -p ec-hal buffer_to_int # single test by name

cargo run -p gui --release         # the app — always --release, see below
cargo run -p app-core --example status   # read-only hardware smoke test, zero writes
cargo run -p ec-hal --example ec_snapshot  # dump the 256-byte EC window
cargo run -p ec-hal --example ec_diff      # before/after EC diff
```

`--release` is not optional when judging GUI responsiveness — a debug build of
an immediate-mode GUI redraws noticeably slower and has repeatedly been
mistaken for a real regression.

Build deps (Arch): `base-devel pkgconf libusb hidapi libxkbcommon libxcb libxkbcommon-x11`.

Verified 2026-07-22 on rust/cargo 1.97.1: `cargo build --workspace`,
`cargo test --workspace` (9 tests) and `cargo clippy --workspace` all pass
clean.

## Lint and formatting — read before running either

**`cargo clippy --workspace` is clean and usable as a gate** (since
2026-07-22). The PWM range guards in `ec-hal` that used to be dead code
(`u8 > 255` is always false, a deny-by-default clippy error) now compare as
`u16`, so they actually fire if `fan::MAX_PWM` is ever lowered below 255 —
and the guard range covers all five custom-curve registers
(`EC_ADDR_CPU_FAN_L1_PWM + 0..=4`), not just the first two. Keep it that way.
