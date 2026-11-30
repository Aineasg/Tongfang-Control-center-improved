//! Crash-safety watchdog: reverts the fan to Intelligent (auto) mode if the
//! EC was left in a Custom-curve mode while the GUI is no longer running.
//!
//! The GUI's own hardware-thread panic handler (see `gui`'s worker loop)
//! only covers a *logic bug inside that process* — it catches a panic and
//! reverts before the thread would otherwise die. It cannot help if the
//! whole process is gone outright: `kill -9`, an OOM-killer hit, a desktop
//! session crash taking it down with it. Nothing in that process's address
//! space runs again to clean up after it. This binary is deliberately a
//! *separate* process for exactly that reason.
//!
//! Run once per invocation — not a persistent loop — so a systemd timer
//! (see `system/systemd/control-center-fan-watchdog.{service,timer}`) can
//! drive it every couple of minutes. That's simpler to reason about, log,
//! and rate-limit than a long-lived daemon, and matches how little urgency
//! there actually is: a stuck Custom curve is a comfort/noise problem, not a
//! thermal-safety one — the EC's own firmware thermal protection runs
//! independently of anything this app does.
//!
//! Detection: Office and Custom are both 0xA0, so bit 7 alone reverted
//! Office mode every 2 minutes. It now also needs
//! `CUSTOM_CURVE_SENTINEL`, which only `set_custom_curve` creates.

use ec_hal::{watchdog_should_revert, EcController, CUSTOM_CURVE_SENTINEL};

/// True if any process's `/proc/<pid>/comm` is exactly "control-center" (the
/// GUI binary's name — see `crates/gui/Cargo.toml`'s `[[bin]] name`). Comm
/// is truncated to 15 characters by the kernel; "control-center" is 14, so
/// no truncation edge case to worry about here.
///
/// Fails safe: if `/proc` can't even be read, assume the GUI might be
/// running rather than risk reverting a fan mode the user is actively
/// managing.
fn gui_is_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue; // not a PID directory
        }
        if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
            if comm.trim() == "control-center" {
                return true;
            }
        }
    }
    false
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let mut ec = EcController::new(None);
    let (ready, errors) = ec.check_requirements();
    if !ready {
        log::warn!("fan_watchdog: requirements not met, skipping this run: {errors:?}");
        return;
    }

    let Some(status) = ec.read_status() else {
        log::warn!("fan_watchdog: could not read EC status, skipping this run");
        return;
    };

    let sentinel = std::path::Path::new(CUSTOM_CURVE_SENTINEL).exists();
    if sentinel && status.fan_mode_id & 0x80 == 0 {
        // The button or another tool already left custom mode.
        let _ = std::fs::remove_file(CUSTOM_CURVE_SENTINEL);
        return;
    }
    if !watchdog_should_revert(status.fan_mode_id, sentinel, gui_is_running()) {
        log::debug!(
            "fan_watchdog: mode {:#04x} ('{}'), custom-curve sentinel {sentinel}: nothing to do",
            status.fan_mode_id,
            status.fan_mode
        );
        return;
    }

    log::warn!(
        "fan_watchdog: fan is in Custom mode ({:#04x}) but control-center is not running — \
         reverting to Intelligent (auto) as a precaution",
        status.fan_mode_id
    );
    match ec.restore_safe_mode() {
        Ok(true) => log::info!("fan_watchdog: reverted to Intelligent mode"),
        Ok(false) => log::error!("fan_watchdog: revert was rejected by validation"),
        Err(e) => log::error!("fan_watchdog: revert failed: {e}"),
    }
}
