//! Read-only hardware smoke test.
//!
//! This touches real hardware (EC reads via acpi_call, GPU via NVML,
//! keyboard/mouse HID enumeration) but issues **zero writes** — no fan mode
//! changes, no power limit changes, nothing that could put the EC in a bad
//! state. Safe to run repeatedly while you're validating the port.
//!
//! Run with:
//!   cargo run -p app-core --example status
//!
//! You'll need `acpi_call` and `ec_sys` loaded first:
//!   sudo modprobe acpi_call
//!   sudo modprobe ec_sys write_support=1
//!
//! If those aren't loaded, EC reads will fail gracefully (you'll see `None`/
//! errors printed, not a crash) — `check_requirements()` inside
//! `AppState::new()` already logs exactly what's missing.

use app_core::AppState;

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    println!("=== Initializing AppState (opens EC, NVML, HID devices) ===");
    let mut state = AppState::new();

    println!("\n=== EC requirements ===");
    let (ok, errors) = state.ec.check_requirements();
    if ok {
        println!("  OK — acpi_call + ec_sys both available");
    } else {
        for e in &errors {
            println!("  MISSING: {e}");
        }
    }

    println!("\n=== Fan / thermal status (EC read, no writes) ===");
    match state.fan_status() {
        Some(status) => {
            println!("  CPU: {} RPM, {}°C", status.cpu_rpm, status.cpu_temp);
            println!("  GPU: {} RPM, {}°C", status.gpu_rpm, status.gpu_temp);
            println!("  Fan duty: {}", status.fan_duty);
            println!("  Fan mode: {} ({:#04x})", status.fan_mode, status.fan_mode_id);
            println!("  On AC: {}", status.on_ac);
        }
        None => println!("  Unavailable (ec_sys not loaded/readable — see above)"),
    }

    println!("\n=== EC feature flags ===");
    let features = state.features();
    println!("  {features:#?}");

    println!("\n=== GPU info (NVML or nvidia-smi) ===");
    let gpu = state.gpu_info();
    println!("  Name: {}", gpu.name);
    println!("  Temp: {}°C, Util: {}%", gpu.temp, gpu.utilization);
    println!("  Memory: {} / {} MB", gpu.memory_used_mb, gpu.memory_total_mb);

    println!("\n=== CPU power limits (PL1/PL2/PL4/tau) ===");
    match state.read_power_limits() {
        Ok((pl1, pl2, pl4, tau)) => println!("  PL1={pl1}W PL2={pl2}W PL4={pl4}W tau={tau}s"),
        Err(e) => println!("  Read failed: {e}"),
    }

    println!("\n=== Battery charge limit ===");
    match state.read_charge_limit() {
        Ok(pct) => println!("  {pct}%"),
        Err(e) => println!("  Read failed: {e}"),
    }

    println!("\n=== Power source ===");
    println!("  On AC: {}", state.is_on_ac());

    println!("\n=== External RGB devices ===");
    println!("  Redragon K552 V2 connected: {}", state.redragon_connected());
    println!("  Logitech G502 connected: {}", state.logitech_connected());

    println!("\n=== Saved profiles ===");
    let profiles = state.list_profiles();
    if profiles.is_empty() {
        println!("  (none saved yet)");
    } else {
        for p in &profiles {
            println!("  - {p}");
        }
    }

    println!("\n=== Done — no writes were issued. ===");
}
