//! Native GUI, built with `egui`/`eframe`.
//!
//! Replaces an earlier Tauri/webview version — that rendered through a full
//! WebKitGTK browser engine with IPC serialization on every call, which is
//! structural latency no amount of tuning fixes.
//!
//! ## Threading model (important)
//!
//! **The UI thread never touches hardware.** All EC / USB / subprocess work
//! happens on a worker thread; the UI sends `Cmd`s down a channel and reads
//! the most recent `Telemetry` snapshot from a mutex.
//!
//! This is not premature architecture — it fixed a real, user-visible bug.
//! Polling used to run inline in the render loop, and a single poll could
//! spawn `sensors` twice plus `nvidia-smi` (the latter whenever NVML isn't
//! loaded, e.g. when the dGPU is switched off for battery life). Several
//! blocking subprocess spawns per second on the render thread meant clicks
//! took ages to register — the app wasn't drawing slowly, it was *stalled*.
//! Writes are just as bad: a keyboard flush is 12 USB transfers with 300ms
//! timeouts, and an EC write can block on file I/O.
//!
//! The worker owns `AppState` outright and is constructed *inside* the
//! thread, so nothing about `AppState` needs to be `Send`.

use std::collections::HashSet;
use std::io::Write;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use app_config::fan::FanMode;
use app_config::keyboard::{key_map, keyboard_layout};
use eframe::egui::{self, Color32, RichText};
use ec_hal::FanStatus;
use gpu_hal::GpuInfo;

// ── Worker protocol ──────────────────────────────────────────────────────

/// Work for the hardware thread. Everything that can block lives here.
enum Cmd {
    SetFanMode(u8),
    ApplyProfile(String),
    SetPowerLimits(u8, u8, u8, u8),
    RefreshPowerLimits,
    SetChargeLimit(u8),
    SetCtgp(bool, u8),
    /// Batched so a multi-key selection is one flush, not one per key.
    KbdWriteZones(Vec<(u32, u8, u8, u8)>),
    KbdSetAll(u8, u8, u8),
    KbdBrightness(u8),
    KbdEffect(String, u8),
    /// Start a host-rendered animation, or stop with `None`. Unlike
    /// `KbdEffect` (one packet, then the firmware runs it) this keeps the
    /// worker rendering frames until it's stopped.
    KbdAnimation(Option<(String, u8, [u8; 3])>),
    RedragonSetAll(u8, u8, u8),
    RedragonSetMode(usize, i32),
    LogitechSetAll(u8, u8, u8),
    SaveProfile(String),
    LoadProfile(String),
    /// Battery optimization. These block for seconds (powertop, RAPL
    /// sampling), which is exactly why they go through the worker.
    BatteryOptimize(Box<battery_hal::Config>),
    BatteryRestore,
    BatterySamplePower,
}

/// Latest known hardware state, published by the worker.
#[derive(Default)]
struct Telemetry {
    status: Option<FanStatus>,
    gpu: GpuInfo,
    limits: (u8, u8, u8, u8),
    limits_seq: u64,
    charge_limit: u8,
    charge_seq: u64,
    profiles: Vec<String>,
    devices: (bool, bool),
    /// Raw 256-byte EC window + which bytes changed since the previous
    /// poll, for the live EC viewer tab. Empty when unreadable.
    ec_window: Vec<u8>,
    ec_changed: Vec<bool>,
    /// Bumped whenever status/gpu are re-polled, so the UI only clones the
    /// (String-carrying) structs when they actually changed instead of on
    /// every frame.
    status_seq: u64,
    /// Current per-zone key colours (0-50 range) as the app believes them.
    /// Published at startup from the persisted state, then after every
    /// keyboard command — so the on-screen keyboard always shows what the
    /// real keyboard is actually lit with.
    kbd_colors: std::collections::HashMap<u32, (u8, u8, u8)>,
    kbd_brightness: u8,
    kbd_seq: u64,
    /// Messages the worker wants surfaced as toasts (text, is_error).
    messages: Vec<(String, bool)>,
    /// Battery knob readings, refreshed on the normal status poll.
    battery: battery_hal::BatteryStatus,
    /// Per-step outcome of the last optimize/restore run, for the results list.
    battery_report: Option<battery_hal::Report>,
    /// Whether an optimization is currently in effect and undoable.
    battery_applied: bool,
    battery_seq: u64,
    /// Set while a run is in flight so the UI can disable the buttons —
    /// a second click mid-run would interleave sysfs writes with the first.
    battery_busy: bool,
}

fn spawn_worker(ctx: egui::Context) -> (Sender<Cmd>, Arc<Mutex<Telemetry>>) {
    let (tx, rx) = mpsc::channel::<Cmd>();
    let shared = Arc::new(Mutex::new(Telemetry::default()));
    let tele = shared.clone();

    std::thread::Builder::new()
        .name("hardware".into())
        .spawn(move || {
            // Constructed here, so `AppState` never crosses a thread
            // boundary and doesn't need to be `Send`.
            let mut state = app_core::AppState::new();

            {
                let limits = state.read_power_limits().unwrap_or((75, 85, 100, 28));
                let charge = state.read_charge_limit().unwrap_or(100);
                let profiles = state.list_profiles();
                let colors = state.kbd_colors();
                let kbd_brightness = state.kbd_brightness();
                let mut t = tele.lock().unwrap();
                t.limits = limits;
                t.limits_seq += 1;
                t.charge_limit = charge;
                t.charge_seq += 1;
                t.profiles = profiles;
                t.kbd_colors = colors;
                t.kbd_brightness = kbd_brightness;
                t.kbd_seq += 1;
            }
            ctx.request_repaint();

            let mut last_status = Instant::now() - Duration::from_secs(10);
            let mut prev_window: Vec<u8> = Vec::new();
            let mut last_devices = Instant::now() - Duration::from_secs(60);
            let mut next_frame = Instant::now();

            loop {
                // Normally a short timeout: commands are handled promptly, and
                // polling still gets a chance to run between them. While an
                // animation runs the wait shrinks to whatever is left before
                // the next frame is due, so frames land on time without
                // spinning. A frame costs ~13ms of USB (measured — see
                // kbd-hal/examples/frame_cost.rs) against a 25ms floor on the
                // interval, so there is always slack left for commands.
                let wait = match state.kbd_anim_frame_interval() {
                    Some(_) => next_frame.saturating_duration_since(Instant::now()).min(Duration::from_millis(120)),
                    None => Duration::from_millis(120),
                };
                match rx.recv_timeout(wait) {
                    Ok(cmd) => {
                        // `panic = "unwind"` (see Cargo.toml) exists for
                        // exactly this: a logic bug in one Cmd handler must
                        // not (a) kill the whole hardware thread — the GUI
                        // would then hang forever waiting on a channel
                        // nobody's reading — or (b) leave the EC wherever
                        // that handler left it (e.g. mid custom-curve write)
                        // with nothing to fall back on. Catch it, revert to
                        // a known-safe fan mode, tell the user, and keep the
                        // worker alive.
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handle_cmd(cmd, &mut state, &tele);
                            }))
                        {
                            let msg = panic_payload_message(&payload);
                            log::error!(
                                "Hardware command handler panicked ({msg}) — reverting fan to \
                                 Intelligent mode as a precaution"
                            );
                            let _ = state.restore_safe_fan_mode();
                            tele.lock().unwrap().messages.push((
                                format!("Internal error ({msg}) — fan reverted to auto"),
                                true,
                            ));
                        }
                        // Starting an animation should draw its first frame
                        // immediately rather than after one interval.
                        if state.kbd_anim_active() && next_frame < Instant::now() {
                            next_frame = Instant::now();
                        }
                        ctx.request_repaint();
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        // UI dropped the sender: shut down cleanly.
                        state.shutdown();
                        break;
                    }
                }

                // Render before the pollers below: a status poll can spawn
                // `sensors`/`nvidia-smi` and block for a while, and the frame
                // should not queue up behind that any more than it has to.
                if let Some(interval) = state.kbd_anim_frame_interval() {
                    let now = Instant::now();
                    if now >= next_frame {
                        state.kbd_anim_tick();
                        // Advance from the deadline, not from `now`, so the
                        // animation keeps its average rate. Re-base when we've
                        // fallen more than a frame behind (the once-a-second
                        // status poll can do that) instead of trying to catch
                        // up with a burst of frames.
                        next_frame += interval;
                        if next_frame < now {
                            next_frame = now + interval;
                        }
                        // Deliberately no `request_repaint()` here: the
                        // on-screen keyboard shows the user's saved colours,
                        // not the animation, so there is nothing to redraw.
                        // Repainting the whole UI at 30fps would undo the
                        // event-driven design this thread exists to protect.
                    }
                }

                if last_status.elapsed() >= Duration::from_millis(1000) {
                    last_status = Instant::now();
                    let status = state.fan_status();
                    let gpu = state.gpu_info();
                    let battery = state.battery_status();
                    let battery_applied = state.battery_is_optimized();
                    let window = state.ec_window().unwrap_or_default();
                    let changed: Vec<bool> = if prev_window.len() == window.len() {
                        window.iter().zip(&prev_window).map(|(a, b)| a != b).collect()
                    } else {
                        vec![false; window.len()]
                    };
                    prev_window = window.clone();
                    let mut t = tele.lock().unwrap();
                    t.status = status;
                    t.gpu = gpu;
                    t.ec_window = window;
                    t.ec_changed = changed;
                    // Keep any watt readings from the last explicit sample —
                    // read_status() leaves them None and re-polling shouldn't
                    // blank the numbers the user just measured.
                    let (pkg, sys) = (t.battery.package_watts, t.battery.system_watts);
                    t.battery = battery;
                    t.battery.package_watts = pkg;
                    t.battery.system_watts = sys;
                    t.battery_applied = battery_applied;
                    t.status_seq += 1;
                    drop(t);
                    ctx.request_repaint();
                }

                // USB enumeration is expensive; it doesn't need to be quick.
                if last_devices.elapsed() >= Duration::from_secs(5) {
                    last_devices = Instant::now();
                    let devices = (state.redragon_connected(), state.logitech_connected());
                    let mut t = tele.lock().unwrap();
                    t.devices = devices;
                    drop(t);
                    ctx.request_repaint();
                }
            }
        })
        .expect("failed to spawn hardware thread");

    (tx, shared)
}

/// Push the current key colours into telemetry after anything that could
/// have changed them, so the on-screen keyboard stays in sync.
fn publish_kbd(state: &app_core::AppState, tele: &Arc<Mutex<Telemetry>>) {
    let colors = state.kbd_colors();
    let brightness = state.kbd_brightness();
    let mut t = tele.lock().unwrap();
    t.kbd_colors = colors;
    t.kbd_brightness = brightness;
    t.kbd_seq += 1;
}

/// Best-effort extraction of a human-readable message from a
/// `catch_unwind` payload — panics carry `&str` for a string-literal
/// `panic!()`/`unwrap()` message and `String` for a formatted one; anything
/// else (a custom panic payload type) just gets a placeholder.
fn panic_payload_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn handle_cmd(cmd: Cmd, state: &mut app_core::AppState, tele: &Arc<Mutex<Telemetry>>) {
    fn say(tele: &Arc<Mutex<Telemetry>>, msg: impl Into<String>, is_error: bool) {
        tele.lock().unwrap().messages.push((msg.into(), is_error));
    }
    fn report(tele: &Arc<Mutex<Telemetry>>, what: &str, r: Result<bool, ec_hal::EcError>) {
        match r {
            Ok(true) => say(tele, format!("{what} applied"), false),
            Ok(false) => say(tele, format!("{what}: rejected — check logs"), true),
            Err(e) => say(tele, e.to_string(), true),
        }
    }

    match cmd {
        Cmd::SetFanMode(mode) => {
            let r = state.set_fan_mode(mode);
            report(tele, "Fan mode", r);
        }
        Cmd::ApplyProfile(name) => {
            let r = state.apply_power_profile(&name);
            report(tele, &format!("Profile \"{name}\""), r);
        }
        Cmd::SetPowerLimits(pl1, pl2, pl4, tau) => {
            let r = state.set_power_limits(pl1, pl2, pl4, tau);
            report(tele, "Power limits", r);
            if let Ok(limits) = state.read_power_limits() {
                let mut t = tele.lock().unwrap();
                t.limits = limits;
                t.limits_seq += 1;
            }
        }
        Cmd::RefreshPowerLimits => {
            if let Ok(limits) = state.read_power_limits() {
                let mut t = tele.lock().unwrap();
                t.limits = limits;
                t.limits_seq += 1;
            }
            if let Ok(charge) = state.read_charge_limit() {
                let mut t = tele.lock().unwrap();
                t.charge_limit = charge;
                t.charge_seq += 1;
            }
        }
        Cmd::SetChargeLimit(pct) => {
            let r = state.set_charge_limit(pct);
            report(tele, "Charge limit", r);
        }
        Cmd::SetCtgp(enable, offset) => {
            let r = state.set_gpu_ctgp(enable, offset);
            report(tele, "cTGP", r);
        }
        // Every arm below that paints the keyboard stops any running
        // animation first. Without this the next frame — at most 25ms later —
        // overwrites whatever was just applied, and "Apply to selection"
        // looks like it silently does nothing.
        Cmd::KbdWriteZones(zones) => {
            state.kbd_anim_stop();
            let n = zones.len();
            for (zone, r, g, b) in zones {
                state.kbd_write_zone(zone, r, g, b);
            }
            state.kbd_flush();
            publish_kbd(state, tele);
            say(tele, format!("Coloured {n} key(s)"), false);
        }
        Cmd::KbdSetAll(r, g, b) => {
            state.kbd_anim_stop();
            state.kbd_set_all(r, g, b);
            publish_kbd(state, tele);
            say(tele, "Filled all keys", false);
        }
        Cmd::KbdBrightness(level) => {
            // Brightness is a separate chip register and survives an
            // animation, so this one doesn't cancel — the next frame picks
            // the new brightness up on its own.
            state.kbd_set_brightness(level);
            publish_kbd(state, tele);
        }
        Cmd::KbdEffect(name, speed) => {
            // Firmware effects and host animations both own the whole
            // keyboard; they cannot run at once.
            state.kbd_anim_stop();
            if state.kbd_set_effect(&name, speed) {
                say(tele, format!("Effect: {name}"), false);
            } else {
                say(tele, format!("Effect \"{name}\" failed"), true);
            }
        }
        Cmd::KbdAnimation(None) => {
            state.kbd_anim_stop();
            // Repaint the user's real colours, which the animation was
            // covering — `push_frame` never touched the cache, so they're
            // still there.
            state.kbd_flush();
            publish_kbd(state, tele);
            say(tele, "Animation stopped", false);
        }
        Cmd::KbdAnimation(Some((name, speed, color))) => {
            let [r, g, b] = color;
            if state.kbd_anim_start(&name, (r, g, b), speed) {
                say(tele, format!("Animation: {name}"), false);
            } else {
                say(tele, format!("Unknown animation \"{name}\""), true);
            }
        }
        // These three used to be silent, alone among every arm in here. They
        // are also the only writes whose result a profile later depends on —
        // neither peripheral can be read back, so if the write didn't happen
        // there is nothing to notice until a saved profile turns out empty.
        // The message states what was *sent*; the hardware cannot confirm it.
        Cmd::RedragonSetAll(r, g, b) => {
            state.redragon_set_all(r, g, b);
            say(tele, format!("Redragon: #{r:02X}{g:02X}{b:02X}"), false);
        }
        Cmd::RedragonSetMode(idx, speed) => {
            state.redragon_set_mode(idx, speed, 100);
            say(tele, format!("Redragon effect {idx}"), false);
        }
        Cmd::LogitechSetAll(r, g, b) => {
            state.logitech_set_all(r, g, b);
            say(tele, format!("G502: #{r:02X}{g:02X}{b:02X}"), false);
        }
        Cmd::SaveProfile(name) => {
            // `save_profile` returns the path it wrote, or None on any
            // failure. That return used to be discarded and the toast said
            // "Saved" unconditionally, so a profile that never reached disk
            // reported success — which is exactly how a stale profile can sit
            // there being re-applied while you believe you replaced it.
            let saved = state.save_profile(&name);
            let profiles = state.list_profiles();
            let mut t = tele.lock().unwrap();
            t.profiles = profiles;
            t.messages.push(match saved {
                Some(path) => (format!("Saved \"{name}\" to {}", path.display()), false),
                None => (format!("Could not save \"{name}\" — see logs"), true),
            });
        }
        Cmd::LoadProfile(name) => {
            // A profile is a set of colours; an animation would paint over it
            // within one frame.
            state.kbd_anim_stop();
            let ok = state.load_profile(&name);
            publish_kbd(state, tele);
            say(tele, if ok { format!("Loaded \"{name}\"") } else { format!("Could not load \"{name}\"") }, !ok);
        }

        Cmd::BatteryOptimize(cfg) => {
            let report = state.battery_optimize(&cfg);
            let needs_root = report.needs_root();
            let summary = report.summary();
            let applied = state.battery_is_optimized();
            {
                let mut t = tele.lock().unwrap();
                t.battery_report = Some(report);
                t.battery_applied = applied;
                t.battery_busy = false;
                t.battery_seq += 1;
            }
            if needs_root {
                say(tele, "Some steps need root — see the results list", true);
            } else {
                say(tele, format!("Battery optimization: {summary}"), false);
            }
        }

        Cmd::BatteryRestore => {
            let report = state.battery_restore();
            let needs_root = report.needs_root();
            let summary = report.summary();
            let applied = state.battery_is_optimized();
            {
                let mut t = tele.lock().unwrap();
                t.battery_report = Some(report);
                t.battery_applied = applied;
                t.battery_busy = false;
                t.battery_seq += 1;
            }
            say(tele, format!("Restore: {summary}"), needs_root);
        }

        Cmd::BatterySamplePower => {
            // Blocks for the sample window — fine here, fatal on the UI thread.
            let package = battery_hal::sample_package_watts(Duration::from_secs(2));
            let system = battery_hal::sample_system_watts();
            let mut t = tele.lock().unwrap();
            t.battery.package_watts = package;
            t.battery.system_watts = system;
            t.battery_busy = false;
            t.battery_seq += 1;
        }
    }
}

// ── GPU selection ────────────────────────────────────────────────────────

/// PCI addresses — `0000:02:00.0` form — of the DRM devices that currently
/// drive a connected display.
///
/// Read straight from sysfs: a connector directory is `card<N>-<CONNECTOR>`
/// and carries a `status` file; its parent card's `device/uevent` carries
/// `PCI_SLOT_NAME` in exactly the format wgpu reports as
/// `AdapterInfo::device_pci_bus_id`. Do **not** try to derive the address from
/// the `device` symlink instead — realpath on it contains the upstream PCIe
/// bridge (`0000:00:01.1`) as well as the GPU, and picking the wrong component
/// silently matches no adapter.
fn scanout_pci_addresses() -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }
        let name = entry.file_name();
        let Some((card, _connector)) = name.to_str().and_then(|n| n.split_once('-')) else {
            continue;
        };
        let Ok(uevent) = std::fs::read_to_string(format!("/sys/class/drm/{card}/device/uevent"))
        else {
            continue;
        };
        for line in uevent.lines() {
            if let Some(addr) = line.strip_prefix("PCI_SLOT_NAME=") {
                out.insert(addr.trim().to_ascii_lowercase());
            }
        }
    }
    out
}

/// Pick the adapter that sits on the same GPU the compositor scans out from.
///
/// Order is: exact PCI match → any discrete GPU → whatever is first. The two
/// fallbacks matter — the GL adapter reports an empty `device_pci_bus_id`, and
/// a headless or unusual topology would otherwise match nothing. Never fall
/// back to "integrated": on this machine that is precisely the configuration
/// that dies.
///
/// With more than one connected connector spread across both GPUs (eDP on the
/// dGPU, an external head on the iGPU) the scan-out set holds both addresses
/// and this picks whichever adapter wgpu enumerated first. Good enough in
/// practice, but the real authority is the compositor's render device, which
/// sysfs cannot tell us — revisit here if an external display ever misbehaves.
///
/// The surface is deliberately ignored. `Surface::get_capabilities` is the call
/// that blows up here, and on the Intel adapter it reports the surface as
/// *supported* right up until the Wayland connection drops — it cannot be used
/// as a discriminator.
fn pick_adapter(adapters: &[eframe::wgpu::Adapter]) -> Result<eframe::wgpu::Adapter, String> {
    let scanout = scanout_pci_addresses();

    let matches_scanout = adapters.iter().find(|a| {
        let id = a.get_info().device_pci_bus_id.to_ascii_lowercase();
        !id.is_empty() && scanout.contains(&id)
    });
    if let Some(adapter) = matches_scanout {
        let info = adapter.get_info();
        log::info!(
            "wgpu adapter {} ({}) — drives the connected display",
            info.name,
            info.device_pci_bus_id
        );
        return Ok(adapter.clone());
    }

    let discrete = adapters
        .iter()
        .find(|a| a.get_info().device_type == eframe::wgpu::DeviceType::DiscreteGpu);
    if let Some(adapter) = discrete {
        log::info!(
            "wgpu adapter {} — no scan-out match ({} connected DRM device(s) seen), \
             falling back to the discrete GPU",
            adapter.get_info().name,
            scanout.len()
        );
        return Ok(adapter.clone());
    }

    let first = adapters
        .first()
        .ok_or_else(|| "no wgpu adapters available at all".to_owned())?;
    log::info!(
        "wgpu adapter {} — no scan-out match and no discrete GPU, taking the first adapter",
        first.get_info().name
    );
    Ok(first.clone())
}

/// Duplicates every log line to both stderr (unchanged behaviour) and an
/// append-only file, so a session's logs survive after the terminal it ran
/// in is gone. Exists specifically for postmortem debugging of the
/// still-open EC-corruption question (workspace README "Known gaps" #4) —
/// `RUST_LOG=debug cargo run -p gui` used to be the only way to see what led
/// up to an EC window getting wiped, and that's useless once the window's
/// closed. No rotation: this is a single-user desktop app, not a service: if
/// the file grows large, delete it.
struct TeeWriter {
    file: Option<std::fs::File>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = std::io::stderr().write(buf)?;
        if let Some(f) = self.file.as_mut() {
            // Best-effort: a full disk or a deleted-out-from-under-us log
            // file shouldn't take logging (or the app) down with it.
            let _ = f.write_all(buf);
        }
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()?;
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
        Ok(())
    }
}

/// `$XDG_STATE_HOME/control-center/control-center.log`, falling back to
/// `~/.local/state` per the XDG base-dir spec's default. `None` if neither
/// env var nor `$HOME` is set, or the directory can't be created — logging
/// then silently stays stderr-only rather than failing the whole app over a
/// log file.
fn log_file_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state")))?;
    let dir = base.join("control-center");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("control-center.log"))
}

fn main() -> eframe::Result<()> {
    let log_file = log_file_path().and_then(|path| {
        match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("Warning: could not open log file {path:?} ({e}); logging to stderr only");
                None
            }
        }
    });

    // Default to INFO for our own crates but mute the very chatty
    // third-party ones (zbus dumps raw D-Bus handshake bytes at INFO, wgpu
    // and friends enumerate every GPU adapter). Override with RUST_LOG as
    // usual, e.g. `RUST_LOG=debug cargo run -p gui`.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        "info,zbus=warn,tracing=warn,egui_wgpu=warn,wgpu=warn,wgpu_core=warn,\
         wgpu_hal=warn,naga=warn,eframe=warn,egui=warn,arboard=warn,calloop=warn",
    ))
    .target(env_logger::Target::Pipe(Box::new(TeeWriter { file: log_file })))
    .init();

    // Render on whichever GPU the compositor scans out from — see
    // `pick_adapter`. This is not a performance choice, it is a correctness
    // one: a client can only present buffers the compositor can import, and
    // cross-vendor dmabuf import does not work on this machine.
    //
    // This code used to ask for `PowerPreference::LowPower`, to keep the dGPU
    // asleep in the app whose whole job is power control. That reasoning is
    // void on this laptop as currently configured: eDP-2 hangs off the NVIDIA
    // card (`/sys/class/drm/card1-eDP-2`), so KWin composites on NVIDIA — its
    // own `supportInformation` reports the RTX 5070 Ti as the OpenGL renderer.
    // LowPower then picks Intel, Mesa's anv WSI hands KWin a linear XR24
    // dmabuf allocated on the iGPU, NVIDIA's EGL cannot import it, and KWin
    // kills the connection with `error 7: importing the supplied dmabufs
    // failed`. The next wgpu call sees ERROR_SURFACE_LOST_KHR, surface
    // capabilities come back empty, and egui-wgpu panics with "The surface
    // isn't supported by this adapter". Reproduced outside this app with
    // `VK_DRIVER_FILES=/usr/share/vulkan/icd.d/intel_icd.json vkcube`, so it
    // is a topology problem, not a bug in here.
    //
    // Nothing is lost by rendering on the dGPU: the compositor already holds
    // it awake for scan-out. The old comment's other worry stands unchanged —
    // a dGPU power-down still invalidates the wgpu device — but that was
    // already unavoidable for the same reason. If the BIOS is ever switched to
    // hybrid/MUX-off so the panel lands on the iGPU, this selector follows
    // automatically and the LowPower behaviour comes back for free.
    //
    // `WGPU_POWER_PREF=low|high` still overrides, and has to *replace* the
    // selector rather than sit alongside it: egui-wgpu ignores
    // `power_preference` entirely whenever `native_adapter_selector` is set.
    // Note `=low` is a live crash trigger, not a safe A/B knob — while eDP is
    // on the dGPU it reproduces exactly the panic described above. It is here
    // to force past the selector, mainly with `=high`.
    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut wgpu_options.wgpu_setup {
        match eframe::wgpu::PowerPreference::from_env() {
            Some(pref) => setup.power_preference = pref,
            None => {
                setup.native_adapter_selector =
                    Some(Arc::new(|adapters, _surface| pick_adapter(adapters)));
            }
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([760.0, 520.0])
            .with_title("control center"),
        wgpu_options,
        ..Default::default()
    };

    eframe::run_native(
        "control center",
        options,
        Box::new(|cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx)))
        }),
    )
}

// ── Theme ────────────────────────────────────────────────────────────────
// Violet accent on near-black, rounded corners throughout — the same
// direction as the earlier web frontend, expressed through egui's Visuals
// rather than CSS. Purely cosmetic; costs nothing at runtime.

const VIOLET: Color32 = Color32::from_rgb(155, 123, 255);
const VIOLET_DEEP: Color32 = Color32::from_rgb(109, 40, 217);
const INK: Color32 = Color32::from_rgb(238, 234, 250);
const OK: Color32 = Color32::from_rgb(94, 234, 212);
const WARN: Color32 = Color32::from_rgb(251, 191, 119);
const HOT: Color32 = Color32::from_rgb(255, 122, 147);

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();

    visuals.panel_fill = Color32::from_rgb(16, 13, 26);
    visuals.window_fill = Color32::from_rgb(23, 18, 42);
    visuals.extreme_bg_color = Color32::from_rgb(12, 10, 20);
    visuals.override_text_color = Some(INK);
    visuals.hyperlink_color = VIOLET;
    visuals.selection.bg_fill = VIOLET_DEEP;
    visuals.selection.stroke = egui::Stroke::new(1.0, INK);

    let r = egui::CornerRadius::same(8);
    let w = &mut visuals.widgets;
    w.noninteractive.corner_radius = r;
    w.noninteractive.bg_fill = Color32::from_rgb(29, 23, 51);
    w.inactive.corner_radius = r;
    w.inactive.bg_fill = Color32::from_rgb(38, 31, 64);
    w.inactive.weak_bg_fill = Color32::from_rgb(33, 27, 56);
    w.hovered.corner_radius = r;
    w.hovered.bg_fill = Color32::from_rgb(58, 46, 96);
    w.hovered.weak_bg_fill = Color32::from_rgb(52, 41, 88);
    w.hovered.bg_stroke = egui::Stroke::new(1.0, VIOLET);
    w.active.corner_radius = r;
    w.active.bg_fill = VIOLET_DEEP;
    w.active.weak_bg_fill = VIOLET_DEEP;
    w.active.bg_stroke = egui::Stroke::new(1.0, VIOLET);
    w.open.corner_radius = r;

    ctx.set_visuals(visuals);

    // egui 0.35 made styles theme-scoped: there's no bare `style()` /
    // `set_style()` any more, you address a specific `Theme`. We force dark
    // visuals above, so that's the one we adjust.
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 7.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.slider_width = 170.0;
    ctx.set_style_of(egui::Theme::Dark, style);
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Dashboard,
    Keyboard,
    Power,
    Battery,
    Devices,
    EcViewer,
}

struct App {
    /// Outbound work queue to the hardware thread. Dropping this is the
    /// shutdown signal (worker sees `Disconnected` and cleans up).
    tx: Sender<Cmd>,
    /// Latest hardware snapshot published by the worker.
    tele: Arc<Mutex<Telemetry>>,

    tab: Tab,

    // Local copies of telemetry, refreshed each frame from `tele`.
    status: Option<FanStatus>,
    gpu: GpuInfo,
    profiles: Vec<String>,
    devices_connected: (bool, bool),
    status_seq: u64,
    ec_window: Vec<u8>,
    ec_changed: Vec<bool>,
    /// Live per-zone colours, mirrored from telemetry — this is what the
    /// on-screen keyboard paints itself with, so it's never blank.
    kbd_colors: std::collections::HashMap<u32, (u8, u8, u8)>,
    kbd_seq: u64,
    /// Set once, the first time real colours arrive, so the picker starts on
    /// the colour the keyboard is already showing instead of plain white.
    picker_seeded: bool,

    // Keyboard tab.
    selected_keys: HashSet<&'static str>,
    color: [u8; 3], // 0-50 hardware range
    brightness: u8,
    effect_speed: u8,
    active_effect: Option<&'static str>,
    /// Host-rendered animation currently running, if any. Mutually exclusive
    /// with `active_effect` — both own the whole keyboard.
    active_animation: Option<&'static str>,
    animation_speed: u8,
    profile_name_buf: String,

    // Devices tab — Redragon K552 hardware effects.
    redragon_active_effect: Option<usize>,
    redragon_effect_speed: i32,

    // Power tab sliders. These are user-editable, so they're only
    // overwritten from telemetry when the worker reports a *new* reading
    // (tracked by seq) — otherwise a poll would yank the slider out from
    // under the user mid-drag.
    pl1: u8,
    pl2: u8,
    pl4: u8,
    tau: u8,
    limits_seq: u64,
    charge_limit: u8,
    charge_seq: u64,
    ctgp_enabled: bool,
    ctgp_offset: u8,

    // Battery tab.
    battery: battery_hal::BatteryStatus,
    battery_cfg: battery_hal::Config,
    battery_report: Option<battery_hal::Report>,
    battery_applied: bool,
    battery_busy: bool,
    battery_seq: u64,

    toast: Option<(String, Instant, bool)>, // (message, shown_at, is_error)
}

/// Firmware effects, run by the ITE 8291 itself — one packet and the chip
/// takes over. `kbd_hal::protocol::effect_def` still knows the full upstream
/// set; this is just the subset offered in the UI. "fireworks", "marquee" and
/// "random" were dropped from the UI (2026-08-06).
const EFFECTS: [&str; 6] = ["breathing", "wave", "rainbow", "ripple", "raindrop", "aurora"];

/// Redragon K552 hardware effects, paired with the `mode_index` `EvisionK552`
/// declares them at (see `rgb-devices/src/evision_k552.rs`). "Static" (index
/// 0) is left out — that's what the colour swatches above already give.
const REDRAGON_EFFECTS: [(&str, usize); 7] = [
    ("Breathing", 1),
    ("Spectrum Cycle", 2),
    ("Wave Short", 3),
    ("Wave Long", 4),
    ("Wheel", 5),
    ("Reactive", 6),
    ("Reactive Ripple", 7),
];

/// Power profiles (Office / Balanced / Turbo). Routed through
/// `ApplyProfile` so the EC layer records the name — Office writes 0xA0,
/// which is byte-identical to the custom-curve fan mode, so the byte alone
/// can't identify it on read-back.
///
/// "High" (0x20) is gone entirely: testing on the real machine showed it
/// does nothing distinct on this chassis. "Custom" (0xA0 curve mode) has no
/// button for now either — it'll come back if/when a custom fan-curve
/// editor exists to make it mean something.
const PROFILES: &[(&str, u8, &str)] = &[
    ("Office", FanMode::OFFICE, "office"),
    ("Balanced", FanMode::BALANCED, "balanced"),
    ("Turbo", FanMode::TURBO, "turbo"),
];

/// Direct fan modes: Auto (BIOS curve) and Boost (near-max RPM).
const FAN_MODES: &[(&str, u8)] = &[
    ("Auto", FanMode::BALANCED),
    ("Boost", FanMode::BOOST),
];

const PALETTE: [(&str, [u8; 3]); 12] = [
    ("Off", [0, 0, 0]), ("White", [50, 50, 50]), ("Red", [50, 0, 0]), ("Orange", [50, 25, 0]),
    ("Yellow", [50, 50, 0]), ("Green", [0, 50, 0]), ("Teal", [0, 50, 25]), ("Cyan", [0, 50, 50]),
    ("Blue", [0, 0, 50]), ("Violet", [35, 0, 50]), ("Purple", [50, 0, 50]), ("Pink", [50, 0, 25]),
];

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, tele) = spawn_worker(ctx.clone());
        Self {
            tx,
            tele,
            tab: Tab::Dashboard,
            status: None,
            gpu: GpuInfo::default(),
            profiles: Vec::new(),
            devices_connected: (false, false),
            status_seq: 0,
            ec_window: Vec::new(),
            ec_changed: Vec::new(),
            kbd_colors: std::collections::HashMap::new(),
            kbd_seq: 0,
            picker_seeded: false,
            selected_keys: HashSet::new(),
            color: [50, 50, 50],
            brightness: 50,
            effect_speed: 5,
            active_effect: None,
            active_animation: None,
            animation_speed: 5,
            profile_name_buf: String::new(),
            redragon_active_effect: None,
            redragon_effect_speed: 50,
            pl1: 75,
            pl2: 85,
            pl4: 100,
            tau: 28,
            limits_seq: 0,
            charge_limit: 100,
            charge_seq: 0,
            ctgp_enabled: false,
            ctgp_offset: 0,
            battery: battery_hal::BatteryStatus::default(),
            battery_cfg: battery_hal::Config::default(),
            battery_report: None,
            battery_applied: false,
            battery_busy: false,
            battery_seq: 0,
            toast: None,
        }
    }

    /// Send work to the hardware thread. Never blocks the UI.
    fn send(&self, cmd: Cmd) {
        if self.tx.send(cmd).is_err() {
            log::error!("hardware thread is gone; command dropped");
        }
    }

    fn toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast = Some((msg.into(), Instant::now(), is_error));
    }

    /// Copy the worker's snapshot into local fields. Cheap: a short lock,
    /// no I/O, no allocation beyond the occasional profile list clone.
    fn sync_from_worker(&mut self) {
        let mut t = self.tele.lock().unwrap();

        if t.status_seq != self.status_seq {
            self.status_seq = t.status_seq;
            self.status = t.status.clone();
            self.gpu = t.gpu.clone();
            self.ec_window = t.ec_window.clone();
            self.ec_changed = t.ec_changed.clone();
            self.battery = t.battery.clone();
            self.battery_applied = t.battery_applied;
        }
        // Run results arrive independently of the status poll.
        if t.battery_seq != self.battery_seq {
            self.battery_seq = t.battery_seq;
            self.battery_report = t.battery_report.clone();
            self.battery_applied = t.battery_applied;
            self.battery = t.battery.clone();
            self.battery_busy = t.battery_busy;
        }
        self.devices_connected = t.devices;
        if self.profiles != t.profiles {
            self.profiles = t.profiles.clone();
        }

        // Only adopt slider values when the worker actually re-read them.
        if t.limits_seq != self.limits_seq {
            self.limits_seq = t.limits_seq;
            let (pl1, pl2, pl4, tau) = t.limits;
            self.pl1 = pl1;
            self.pl2 = pl2;
            self.pl4 = pl4;
            self.tau = tau;
        }
        if t.charge_seq != self.charge_seq {
            self.charge_seq = t.charge_seq;
            self.charge_limit = t.charge_limit.max(50);
        }

        if t.kbd_seq != self.kbd_seq {
            self.kbd_seq = t.kbd_seq;
            self.kbd_colors = t.kbd_colors.clone();

            // First real snapshot: adopt the keyboard's own colour and
            // brightness so the UI opens matching the hardware rather than
            // showing an arbitrary default.
            if !self.picker_seeded && !self.kbd_colors.is_empty() {
                self.picker_seeded = true;
                self.brightness = t.kbd_brightness.min(50);
                if let Some((r, g, b)) = dominant_color(&self.kbd_colors) {
                    self.color = [r, g, b];
                }
            }
        }

        // One toast per frame: prefer the newest *error* over the newest
        // success, so "profile applied" can't bury "EC write rejected" when
        // both land in the same batch.
        if !t.messages.is_empty() {
            let msg = t
                .messages
                .iter()
                .rfind(|(_, is_error)| *is_error)
                .or_else(|| t.messages.last())
                .cloned();
            t.messages.clear();
            drop(t);
            if let Some((msg, is_error)) = msg {
                self.toast(msg, is_error);
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // No polling here — the worker pushes updates and calls
        // request_repaint() itself, so the UI thread stays idle (and
        // instantly responsive) between events.
        self.sync_from_worker();

        egui::Panel::top("topbar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("control center");
                ui.separator();
                if let Some(status) = &self.status {
                    let ac_color = if status.on_ac { OK } else { WARN };
                    ui.colored_label(ac_color, if status.on_ac { "\u{25cf} AC power" } else { "\u{25cf} Battery" });
                    ui.separator();
                    ui.label(RichText::new(&status.fan_mode).strong());
                } else {
                    ui.colored_label(Color32::GRAY, "EC status unavailable — see system/README.md");
                }
            });
        });

        egui::Panel::left("rail").resizable(false).min_size(120.0).show(ui, |ui| {
            ui.add_space(8.0);
            for (tab, label) in [
                (Tab::Dashboard, "Dashboard"),
                (Tab::Keyboard, "RGB Keyboard"),
                (Tab::Power, "Power"),
                (Tab::Battery, "Battery"),
                (Tab::Devices, "Devices"),
                (Tab::EcViewer, "EC"),
            ] {
                if ui.selectable_label(self.tab == tab, label).clicked() {
                    self.tab = tab;
                }
            }
        });

        if let Some((msg, shown_at, is_error)) = self.toast.clone() {
            if shown_at.elapsed() < Duration::from_millis(2500) {
                // The UI is otherwise event-driven now, so nothing would
                // wake it up to retire the toast — schedule that wake-up.
                ui.ctx().request_repaint_after(Duration::from_millis(250));
                // Floating overlay, NOT a panel: a conditional panel changes
                // the widget sequence when it appears/disappears, which
                // renumbers every auto-generated id after it and makes egui
                // log "changed id between passes" for the whole window.
                egui::Area::new(egui::Id::new("toast_overlay"))
                    .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -16.0))
                    .order(egui::Order::Foreground)
                    .interactable(false)
                    .show(ui.ctx(), |ui| {
                        let color = if is_error { HOT } else { OK };
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.colored_label(color, msg);
                        });
                    });
            } else {
                self.toast = None;
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            // Scope ids per tab: different tabs build different widget
            // sequences, so without this they'd reuse the same auto-ids.
            let tab_id = match self.tab {
                Tab::Dashboard => "tab_dashboard",
                Tab::Keyboard => "tab_keyboard",
                Tab::Power => "tab_power",
                Tab::Battery => "tab_battery",
                Tab::Devices => "tab_devices",
                Tab::EcViewer => "tab_ec",
            };
            ui.push_id(tab_id, |ui| match self.tab {
                Tab::Dashboard => self.dashboard_tab(ui),
                Tab::Keyboard => self.keyboard_tab(ui),
                Tab::Power => self.power_tab(ui),
                Tab::Battery => self.battery_tab(ui),
                Tab::Devices => self.devices_tab(ui),
                Tab::EcViewer => self.ec_viewer_tab(ui),
            });
        });
    }
}

impl App {
    fn dashboard_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Dashboard");
        ui.label("Live thermal + fan telemetry");
        ui.add_space(12.0);

        card().show(ui, |ui| {
            match self.status.clone() {
                Some(status) => {
                    ui.horizontal(|ui| {
                        draw_gauge(
                            ui,
                            // 0 means "sensors unavailable", not zero degrees.
                            (status.cpu_temp > 0).then_some(status.cpu_temp as f32),
                            100.0,
                            "CPU",
                            &format!("{} RPM", status.cpu_rpm),
                        );
                        draw_gauge(
                            ui,
                            (status.gpu_temp > 0).then_some(status.gpu_temp as f32),
                            100.0,
                            "GPU",
                            &if status.gpu_temp > 0 {
                                format!("{} RPM", status.gpu_rpm)
                            } else {
                                "dGPU off".to_string()
                            },
                        );
                        draw_gauge(
                            ui,
                            (status.board_temp > 0).then_some(status.board_temp as f32),
                            100.0,
                            "Board",
                            "acpitz",
                        );
                    });
                }
                None => {
                    ui.label("Waiting for EC status…");
                }
            }
        });

        ui.add_space(12.0);

        // ONE selector, not two. "Power profile" and "Fan mode" used to be
        // separate panels, but they both write the same EC register
        // (0x0751) — so picking Boost silently clobbered Turbo and vice
        // versa. The hardware has exactly one fan-mode byte; presenting it
        // as two independent controls was just misleading.
        let active = self.status.as_ref().map(|s| s.fan_mode_id);
        let active_name = self.status.as_ref().map(|s| s.fan_mode.clone()).unwrap_or_default();

        card().show(ui, |ui| {
            ui.label(RichText::new("Power profile control").strong());
            ui.label(
                RichText::new("Office / Balanced / Turbo presets")
                    .size(11.5)
                    .color(Color32::from_gray(150)),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (label, mode, profile) in PROFILES {
                    // 0xA0 is shared with the custom fan-curve mode, so
                    // Office only lights up when the EC layer remembers
                    // "office" was the last profile applied.
                    let is_active = matches!(active, Some(b) if b == *mode)
                        && active_name.eq_ignore_ascii_case(profile);
                    if ui.selectable_label(is_active, *label).clicked() {
                        self.send(Cmd::ApplyProfile((*profile).to_string()));
                    }
                }
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "CPU power limits are set separately in the Power tab — they're not \
                     bundled into these buttons (that was corrupting the EC).",
                )
                .size(11.0)
                .color(Color32::from_gray(130)),
            );
        });

        ui.add_space(12.0);
        card().show(ui, |ui| {
            ui.label(RichText::new("Fan control").strong());
            ui.label(
                RichText::new(
                    "Auto = BIOS-managed curve · Boost = near-max RPM. Shares EC register \
                     0x0751 with the profiles above, so whichever was clicked last wins.",
                )
                .size(11.5)
                .color(Color32::from_gray(150)),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (label, mode) in FAN_MODES {
                    let is_active = matches!(active, Some(b) if b == *mode);
                    if ui.selectable_label(is_active, *label).clicked() {
                        self.send(Cmd::SetFanMode(*mode));
                    }
                }
            });
        });

        ui.add_space(12.0);
        card().show(ui, |ui| {
            ui.label(RichText::new("GPU").strong());
            if self.gpu.name.is_empty() || self.gpu.name == "Unknown" {
                ui.label(
                    RichText::new("dGPU off (integrated mode) — telemetry resumes when it powers on")
                        .size(12.0)
                        .color(Color32::from_gray(150)),
                );
            } else {
                ui.label(&self.gpu.name);
                ui.horizontal(|ui| {
                    ui.label(format!("Utilization: {}%", self.gpu.utilization));
                    ui.separator();
                    ui.label(format!(
                        "VRAM: {} / {} MB",
                        self.gpu.memory_used_mb, self.gpu.memory_total_mb
                    ));
                });
            }
        });
    }

    fn keyboard_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("RGB Keyboard");
        ui.label("Built-in ITE 8291 controller");
        ui.add_space(10.0);

        // Responsive: side-by-side only when there's genuinely room for the
        // keyboard at a usable size, otherwise stack vertically. The old
        // fixed 2-column split forced the keyboard into half the window
        // regardless of size, so at small widths the keys overflowed their
        // column and drew on top of the controls.
        let avail = ui.available_width();
        let side_by_side = avail >= 900.0;

        if side_by_side {
            let kbd_w = (avail * 0.58).min(avail - 320.0);
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(kbd_w);
                    self.keyboard_grid(ui);
                });
                ui.separator();
                ui.vertical(|ui| self.keyboard_controls(ui));
            });
        } else {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.keyboard_grid(ui);
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);
                self.keyboard_controls(ui);
            });
        }
    }

    /// The clickable on-screen keyboard. Key size scales with the space
    /// actually available so it fits at any window size instead of
    /// overflowing at fixed pixel widths.
    fn keyboard_grid(&mut self, ui: &mut egui::Ui) {
        // Quick-select whole groups (data from app_config::keyboard::sectors,
        // which had existed since the original port but was never wired up).
        // Click toggles: selects the group, or deselects it if it's already
        // fully selected.
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Quick select:").size(11.5).color(Color32::from_gray(150)));
            for name in ["wasd", "arrows", "function", "numpad", "numbers", "letters", "modifiers"] {
                if ui.small_button(name).clicked() {
                    if let Some(keys) = app_config::keyboard::sectors().get(name) {
                        let all_in = keys.iter().all(|k| self.selected_keys.contains(*k));
                        for k in keys {
                            if all_in {
                                self.selected_keys.remove(*k);
                            } else {
                                self.selected_keys.insert(*k);
                            }
                        }
                    }
                }
            }
        });
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "Keys show their current colour.  {} selected",
                    self.selected_keys.len()
                ))
                .size(12.0)
                .color(Color32::from_gray(160)),
            );
            ui.label(RichText::new("· pending:").size(12.0).color(Color32::from_gray(120)));
            let (rect, _) = ui.allocate_exact_size(egui::vec2(22.0, 12.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 3.0, color32_from_hw(self.color));
        });
        ui.add_space(8.0);

        // Widest row is ~21 units; leave a little margin so the last key
        // never clips against the panel edge.
        const ROW_UNITS: f32 = 21.5;
        let unit = ((ui.available_width() - 8.0) / ROW_UNITS).clamp(16.0, 34.0);
        let key_h = (unit * 0.92).clamp(16.0, 30.0);
        let gap = (unit * 0.10).clamp(1.5, 4.0);

        let zone_map = key_map();
        ui.spacing_mut().item_spacing = egui::vec2(gap, gap);

        for (_row_name, keys) in keyboard_layout() {
            ui.horizontal(|ui| {
                for key in keys {
                    if key.key_name.is_empty() {
                        ui.add_space(key.width * unit);
                        continue;
                    }
                    let selected = self.selected_keys.contains(key.key_name);
                    let zone = zone_map.get(key.key_name).copied();
                    let has_zone = zone.is_some();
                    let size = egui::vec2(key.width * unit - gap, key_h);

                    // Fill = the colour this key is ACTUALLY lit with right
                    // now (restored from persisted state at startup), so the
                    // on-screen keyboard mirrors the physical one instead of
                    // showing blank keys. Selection is an outline on top, so
                    // you never lose sight of the real colour.
                    let live = zone.and_then(|z| self.kbd_colors.get(&z)).copied();
                    let fill = match live {
                        Some((0, 0, 0)) | None if !has_zone => Color32::from_gray(24),
                        Some((0, 0, 0)) | None => Color32::from_gray(30),
                        Some((r, g, b)) => color32_from_hw([r, g, b]),
                    };
                    let text_col = if matches!(live, Some(c) if c != (0, 0, 0)) {
                        contrast_on(fill)
                    } else if has_zone {
                        Color32::from_gray(185)
                    } else {
                        Color32::from_gray(85)
                    };

                    let stroke = if selected {
                        egui::Stroke::new(2.0, INK)
                    } else {
                        egui::Stroke::new(1.0, Color32::from_gray(55))
                    };

                    let label = RichText::new(key.label)
                        .size((unit * 0.34).clamp(7.0, 11.0))
                        .color(text_col);
                    let btn = egui::Button::new(label)
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(4.0)
                        .min_size(size);

                    let resp = ui.add_sized(size, btn);
                    let resp = if has_zone {
                        resp
                    } else {
                        resp.on_hover_text("No LED behind this key on this chassis")
                    };
                    if resp.clicked() && has_zone {
                        if selected {
                            self.selected_keys.remove(key.key_name);
                        } else {
                            self.selected_keys.insert(key.key_name);
                        }
                    }
                }
            });
        }
    }

    /// Colour / brightness / effect / profile controls.
    fn keyboard_controls(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Colour").strong());
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for (name, rgb) in PALETTE {
                let c = color32_from_hw(rgb);
                let selected = self.color == rgb;
                let btn = egui::Button::new("")
                    .fill(c)
                    .corner_radius(6.0)
                    .stroke(if selected {
                        egui::Stroke::new(2.0, Color32::WHITE)
                    } else {
                        egui::Stroke::new(1.0, Color32::from_gray(60))
                    })
                    .min_size(egui::vec2(26.0, 26.0));
                if ui.add(btn).on_hover_text(name).clicked() {
                    self.color = rgb;
                }
            }
        });

        ui.add_space(8.0);
        ui.add(egui::Slider::new(&mut self.color[0], 0..=50).text("R"));
        ui.add(egui::Slider::new(&mut self.color[1], 0..=50).text("G"));
        ui.add(egui::Slider::new(&mut self.color[2], 0..=50).text("B"));

        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Apply to selection").clicked() {
                if self.selected_keys.is_empty() {
                    self.toast("Select at least one key first", true);
                } else {
                    let [r, g, b] = self.color;
                    let zone_map = key_map();
                    let secondary = app_config::keyboard::secondary_zones();
                    let mut zones: Vec<(u32, u8, u8, u8)> = Vec::new();
                    for k in &self.selected_keys {
                        if let Some(&z) = zone_map.get(k) {
                            zones.push((z, r, g, b));
                        }
                        // Keys spanning several LED zones (Tab = 42 + 63)
                        // get every zone written, matching the original UI.
                        if let Some(extra) = secondary.get(k) {
                            zones.extend(extra.iter().map(|&z| (z, r, g, b)));
                        }
                    }
                    // One batched command -> one USB flush, off-thread.
                    self.send(Cmd::KbdWriteZones(zones));
                }
            }
            if ui.button("Fill all").clicked() {
                let [r, g, b] = self.color;
                self.send(Cmd::KbdSetAll(r, g, b));
            }
            if ui.button("Clear selection").clicked() {
                self.selected_keys.clear();
            }
        });

        ui.add_space(12.0);
        ui.label(RichText::new("Brightness").strong());
        // Only fire on release: dragging a slider emits `changed()` every
        // frame, which would queue dozens of USB writes.
        let resp = ui.add(egui::Slider::new(&mut self.brightness, 0..=50));
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            self.send(Cmd::KbdBrightness(self.brightness));
        }

        ui.add_space(12.0);
        ui.label(RichText::new("Animations").strong());
        ui.label(
            RichText::new("Rendered here, per key — these can use your colour and the real layout.")
                .size(11.0)
                .color(Color32::from_gray(130)),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            for anim in app_core::anim::Animation::ALL {
                let name = anim.name();
                let selected = self.active_animation == Some(name);
                if ui.selectable_label(selected, name).clicked() {
                    if selected {
                        // Clicking the running one turns it off.
                        self.active_animation = None;
                        self.send(Cmd::KbdAnimation(None));
                    } else {
                        self.active_animation = Some(name);
                        self.active_effect = None;
                        self.send(Cmd::KbdAnimation(Some((
                            name.to_string(),
                            self.animation_speed,
                            self.color,
                        ))));
                    }
                }
            }
            if self.active_animation.is_some() && ui.button("Stop").clicked() {
                self.active_animation = None;
                self.send(Cmd::KbdAnimation(None));
            }
        });
        // Live-adjustable: `kbd_anim_start` keeps the existing animation
        // running when the kind is unchanged, so dragging this re-times the
        // flame instead of restarting it from black.
        let resp = ui.add(egui::Slider::new(&mut self.animation_speed, 1..=10).text("Speed"));
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            if let Some(name) = self.active_animation {
                self.send(Cmd::KbdAnimation(Some((
                    name.to_string(),
                    self.animation_speed,
                    self.color,
                ))));
            }
        }

        ui.add_space(12.0);
        ui.label(RichText::new("Firmware effects").strong());
        ui.label(
            RichText::new("Run by the keyboard chip itself. Most ignore your colour.")
                .size(11.0)
                .color(Color32::from_gray(130)),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            for name in EFFECTS {
                let selected = self.active_effect == Some(name);
                if ui.selectable_label(selected, name).clicked() {
                    self.active_effect = Some(name);
                    self.active_animation = None;
                    self.send(Cmd::KbdEffect(name.to_string(), self.effect_speed));
                }
            }
        });
        let resp = ui.add(egui::Slider::new(&mut self.effect_speed, 1..=10).text("Speed"));
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            if let Some(name) = self.active_effect {
                self.send(Cmd::KbdEffect(name.to_string(), self.effect_speed));
            }
        }

        ui.add_space(12.0);
        ui.label(RichText::new("Profiles").strong());
        // Cached — this used to hit the disk every single frame.
        let profiles = self.profiles.clone();
        ui.horizontal_wrapped(|ui| {
            for name in &profiles {
                if ui.button(name).clicked() {
                    self.send(Cmd::LoadProfile(name.clone()));
                }
            }
        });
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.profile_name_buf);
            if ui.button("Save").clicked() && !self.profile_name_buf.trim().is_empty() {
                let name = self.profile_name_buf.trim().to_string();
                self.send(Cmd::SaveProfile(name));
                self.profile_name_buf.clear();
            }
        });
    }

    fn power_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Power");
        ui.label("CPU power limits & battery charge limit");
        ui.add_space(12.0);

        ui.columns(2, |cols| {
            cols[0].label(RichText::new("CPU power limits").strong());
            cols[0].label("PL4 ≥ PL2 ≥ PL1 is enforced before anything is written");
            cols[0].add(egui::Slider::new(&mut self.pl1, 35..=157).text("PL1 (sustained, W)"));
            cols[0].add(egui::Slider::new(&mut self.pl2, 45..=157).text("PL2 (peak, W)"));
            cols[0].add(egui::Slider::new(&mut self.pl4, 55..=200).text("PL4 (instantaneous, W)"));
            cols[0].add(egui::Slider::new(&mut self.tau, 1..=128).text("tau (s)"));
            if cols[0].button("Apply limits").clicked() {
                if !(self.pl1 <= self.pl2 && self.pl2 <= self.pl4) {
                    self.toast("Limits must satisfy PL1 ≤ PL2 ≤ PL4", true);
                } else {
                    self.send(Cmd::SetPowerLimits(self.pl1, self.pl2, self.pl4, self.tau));
                }
            }
            if cols[0].button("Refresh from EC").clicked() {
                self.send(Cmd::RefreshPowerLimits);
            }

            cols[1].label(RichText::new("Battery charge limit").strong());
            cols[1].label("Stop charging at this percentage to extend battery lifespan");
            cols[1].add(egui::Slider::new(&mut self.charge_limit, 50..=100).text("%"));
            if cols[1].button("Apply charge limit").clicked() {
                self.send(Cmd::SetChargeLimit(self.charge_limit));
            }

            cols[1].add_space(16.0);
            cols[1].label(RichText::new("GPU cTGP / Dynamic Boost").strong());
            cols[1].label(
                "Raises the GPU's power ceiling above its default TGP when there's \
                 headroom to spare — more sustained clocks, more heat/battery drain. \
                 Start with 5-10W and watch GPU temps before pushing higher.",
            );
            cols[1].checkbox(&mut self.ctgp_enabled, "Enable offset");
            cols[1].add(egui::Slider::new(&mut self.ctgp_offset, 0..=50).text("Offset (W)"));
            if cols[1].button("Apply cTGP").clicked() {
                self.send(Cmd::SetCtgp(self.ctgp_enabled, self.ctgp_offset));
            }
        });
    }

    /// On-demand battery optimization — the `battery_optimize.fish` port.
    ///
    /// Deliberately manual: no auto-apply on unplug, no startup hook. The
    /// aggressive preset leaves the machine on one P-core at 2 GHz, which is
    /// a thing you choose, not a thing that should happen to you.
    fn battery_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Battery");
        ui.label("On-demand power optimization. All changes are reversible and volatile (a reboot clears them).");
        ui.add_space(12.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Side by side: what's true now, next to what you're about to
            // change, so the two are readable in one glance instead of a
            // long scroll between them.
            ui.columns(2, |cols| {
                card().show(&mut cols[0], |ui| {
                    ui.label(RichText::new("Current state").strong());
                    ui.add_space(4.0);
                    egui::Grid::new("battery_state").num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
                        let b = &self.battery;
                        ui.label("Power source");
                        ui.label(match b.on_ac {
                            Some(true) => "AC".to_string(),
                            Some(false) => "Battery".to_string(),
                            None => "—".to_string(),
                        });
                        ui.end_row();

                        ui.label("Charge");
                        ui.label(b.charge_percent.map_or("—".into(), |c| format!("{c}%")));
                        ui.end_row();

                        ui.label("CPUs online");
                        ui.label(format!("{} / {}", b.online_cpus, b.total_cpus));
                        ui.end_row();

                        ui.label("EPP");
                        ui.label(b.epp.clone().unwrap_or_else(|| "—".into()));
                        ui.end_row();

                        ui.label("Turbo");
                        ui.label(match b.turbo_disabled {
                            Some(true) => "disabled",
                            Some(false) => "enabled",
                            None => "—",
                        });
                        ui.end_row();

                        ui.label("Max frequency");
                        ui.label(
                            b.max_freq_khz.map_or("—".into(), |k| format!("{:.2} GHz", k as f64 / 1_000_000.0)),
                        );
                        ui.end_row();

                        ui.label("PL1");
                        ui.label(b.pl1_watts.map_or("—".into(), |w| format!("{w:.1} W")));
                        ui.end_row();

                        ui.label("Package power");
                        ui.label(b.package_watts.map_or("—".into(), |w| format!("{w:.2} W")));
                        ui.end_row();

                        ui.label("System power");
                        ui.label(b.system_watts.map_or("— (on AC)".into(), |w| format!("{w:.2} W")));
                        ui.end_row();
                    });

                    ui.add_space(6.0);
                    ui.add_enabled_ui(!self.battery_busy, |ui| {
                        if ui.button("Measure power (2s)").clicked() {
                            self.battery_busy = true;
                            self.send(Cmd::BatterySamplePower);
                        }
                    });
                });

                card().show(&mut cols[1], |ui| {
                    ui.label(RichText::new("What to apply").strong());
                    ui.add_space(4.0);

                    let cfg = &mut self.battery_cfg;
                    ui.checkbox(&mut cfg.tlp, "TLP battery profile");
                    ui.checkbox(&mut cfg.epp, "Energy preference → power");
                    ui.checkbox(&mut cfg.disable_turbo, "Disable turbo boost");

                    ui.checkbox(&mut cfg.cap_freq, "Cap max frequency");
                    ui.add_enabled_ui(cfg.cap_freq, |ui| {
                        let mut ghz = cfg.max_freq_khz as f64 / 1_000_000.0;
                        if ui.add(egui::Slider::new(&mut ghz, 0.8..=5.0).text("GHz")).changed() {
                            cfg.max_freq_khz = (ghz * 1_000_000.0) as u64;
                        }
                    });

                    ui.checkbox(&mut cfg.offline_p_cores, "Offline P-cores (keeps CPU 0 only)");
                    ui.checkbox(&mut cfg.limit_e_cores, "Limit E-cores");
                    ui.add_enabled_ui(cfg.limit_e_cores, |ui| {
                        ui.add(egui::Slider::new(&mut cfg.e_cores_kept, 1..=16).text("E-cores kept"));
                    });
                    ui.checkbox(&mut cfg.migrate_irqs, "Pin device IRQs to E-cores");

                    ui.checkbox(&mut cfg.cap_pl1, "Cap PL1");
                    ui.add_enabled_ui(cfg.cap_pl1, |ui| {
                        ui.add(egui::Slider::new(&mut cfg.pl1_watts, 10..=90).text("W"));
                    });

                    ui.checkbox(&mut cfg.pcie_aspm, "PCIe ASPM → powersupersave");
                    ui.checkbox(&mut cfg.powertop, "powertop --auto-tune");
                    ui.checkbox(&mut cfg.dgpu_power_down, "Power down dGPU (ACPI _PS3)");
                    ui.checkbox(&mut cfg.pcie_runtime_pm, "PCIe runtime PM");
                    ui.checkbox(&mut cfg.nvme_runtime_pm, "NVMe runtime PM");

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Aggressive preset").clicked() {
                            self.battery_cfg = battery_hal::Config::default();
                        }
                        if ui.button("Conservative preset").clicked() {
                            self.battery_cfg = battery_hal::Config::conservative();
                        }
                    });
                });
            });

            ui.add_space(10.0);

            ui.horizontal(|ui| {
                ui.add_enabled_ui(!self.battery_busy, |ui| {
                    if ui.button(RichText::new("Optimize for battery").strong()).clicked() {
                        self.battery_busy = true;
                        self.send(Cmd::BatteryOptimize(Box::new(self.battery_cfg.clone())));
                    }
                });
                ui.add_enabled_ui(!self.battery_busy && self.battery_applied, |ui| {
                    if ui.button("Restore previous settings").clicked() {
                        self.battery_busy = true;
                        self.send(Cmd::BatteryRestore);
                    }
                });
                if self.battery_busy {
                    ui.spinner();
                }
            });

            if self.battery_applied {
                ui.add_space(4.0);
                ui.colored_label(OK, "Optimization active — 'Restore' puts everything back.");
            }

            if let Some(report) = self.battery_report.clone() {
                ui.add_space(10.0);
                card().show(ui, |ui| {
                    ui.label(RichText::new("Last run").strong());
                    ui.label(report.summary());
                    ui.add_space(4.0);
                    egui::Grid::new("battery_report").num_columns(3).spacing([12.0, 3.0]).show(ui, |ui| {
                        for step in &report.steps {
                            let (mark, color) = match step.status {
                                battery_hal::StepStatus::Ok => ("✔", OK),
                                battery_hal::StepStatus::Skipped => ("–", Color32::GRAY),
                                battery_hal::StepStatus::Denied => ("🔒", HOT),
                                battery_hal::StepStatus::Failed => ("✖", HOT),
                            };
                            ui.colored_label(color, mark);
                            ui.label(&step.name);
                            ui.colored_label(Color32::GRAY, &step.detail);
                            ui.end_row();
                        }
                    });
                    if report.needs_root() {
                        ui.add_space(6.0);
                        ui.colored_label(
                            HOT,
                            "Locked steps need root. Run the app with elevated privileges, \
                             or see docs/BATTERY_OPTIMIZER.md for the pkexec helper option.",
                        );
                    }
                });
            }
        });
    }

    fn devices_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Devices");
        ui.label("External RGB peripherals");
        ui.add_space(12.0);

        let (redragon_ok, logitech_ok) = self.devices_connected;

        // Borrowed rather than `self.send`, so the closure doesn't hold a
        // borrow of all of `self` while the card is being laid out. Same
        // dead-worker logging as `send`, which the old `self.tx.send().ok()`
        // here quietly skipped.
        let tx = self.tx.clone();
        let send = move |cmd: Cmd| {
            if tx.send(cmd).is_err() {
                log::error!("hardware thread is gone; command dropped");
            }
        };

        let device_card = |ui: &mut egui::Ui,
                               name: &str,
                               detail: &str,
                               connected: bool,
                               make_cmd: &dyn Fn(u8, u8, u8) -> Cmd| {
            card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (dot, dot_col) = if connected { ("●", OK) } else { ("○", Color32::from_gray(110)) };
                    ui.colored_label(dot_col, dot);
                    ui.label(RichText::new(name).strong());
                    ui.label(
                        RichText::new(if connected { "connected" } else { "not connected" })
                            .size(11.5)
                            .color(Color32::from_gray(140)),
                    );
                });
                ui.label(RichText::new(detail).size(11.0).color(Color32::from_gray(120)));
                ui.add_space(6.0);
                ui.add_enabled_ui(connected, |ui| {
                    // The whole palette, same set the keyboard tab offers.
                    // This used to be `.take(8)`, which silently cut Blue,
                    // Violet, Purple and Pink — so those colours could never
                    // be set on a peripheral, and therefore never landed in
                    // its `zone_colors` cache, so a saved profile had nothing
                    // to restore for these two devices.
                    ui.horizontal_wrapped(|ui| {
                        for (cname, rgb) in PALETTE.iter() {
                            let c = color32_from_hw(*rgb);
                            let btn = egui::Button::new("")
                                .fill(c)
                                .corner_radius(6.0)
                                .stroke(egui::Stroke::new(1.0, Color32::from_gray(60)))
                                .min_size(egui::vec2(26.0, 26.0));
                            if ui.add(btn).on_hover_text(*cname).clicked() {
                                let s = app_config::rgb::scale_to_u8;
                                send(make_cmd(s(rgb[0]), s(rgb[1]), s(rgb[2])));
                            }
                        }
                    });
                });
            });
            ui.add_space(10.0);
        };

        device_card(
            ui,
            "Redragon K552 V2",
            "Evision protocol · VID 320F PID 5000",
            redragon_ok,
            &|r, g, b| Cmd::RedragonSetAll(r, g, b),
        );
        device_card(
            ui,
            "Logitech G502 HERO",
            "HID++ 2.0 · VID 046D PID C08B",
            logitech_ok,
            &|r, g, b| Cmd::LogitechSetAll(r, g, b),
        );

        card().show(ui, |ui| {
            ui.label(RichText::new("Redragon effects").strong());
            ui.add_enabled_ui(redragon_ok, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (name, idx) in REDRAGON_EFFECTS {
                        let selected = self.redragon_active_effect == Some(idx);
                        if ui.selectable_label(selected, name).clicked() {
                            self.redragon_active_effect = Some(idx);
                            self.send(Cmd::RedragonSetMode(idx, self.redragon_effect_speed));
                        }
                    }
                });
                let resp = ui.add(egui::Slider::new(&mut self.redragon_effect_speed, 0..=100).text("Speed"));
                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                    if let Some(idx) = self.redragon_active_effect {
                        self.send(Cmd::RedragonSetMode(idx, self.redragon_effect_speed));
                    }
                }
            });
        });
        ui.add_space(10.0);

        ui.label(
            RichText::new("Device presence is re-checked every few seconds.")
                .size(11.0)
                .color(Color32::from_gray(120)),
        );
    }
}

impl App {
    fn ec_viewer_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("EC Viewer");
        ui.label("Live 256-byte embedded-controller I/O window, refreshed every second");
        ui.add_space(10.0);

        if self.ec_window.is_empty() {
            card().show(ui, |ui| {
                ui.label("EC window unreadable.");
                ui.label(
                    RichText::new(
                        "Usually the debugfs permission issue — install \
                         system/systemd/control-center-hw-perms.service (see system/README.md).",
                    )
                    .size(12.0)
                    .color(Color32::from_gray(150)),
                );
            });
            return;
        }

        // Decoded summary line for the hardware-verified bytes.
        card().show(ui, |ui| {
            let (a, b) = self
                .ec_window
                .get(0x6A)
                .zip(self.ec_window.get(0x6B))
                .map(|(a, b)| (*a, *b))
                .unwrap_or((0, 0));
            // Same decode table as FanStatus — ec-hal owns it, so the viewer
            // can never drift out of sync with the status readout.
            let mode = ec_hal::decode_marker(a, b).unwrap_or("unknown");
            let level = self.ec_window.get(0x6C).copied().unwrap_or(0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Mode marker (0x6A/0x6B):").strong());
                ui.monospace(format!("{a:02x} {b:02x}"));
                ui.label(RichText::new(format!("→ {mode}")).color(VIOLET));
                ui.separator();
                ui.label(RichText::new("Fan level (0x6C):").strong());
                ui.monospace(format!("{level}/15"));
            });
            ui.label(
                RichText::new(
                    "Bytes that changed in the last second are highlighted. \
                     Hover any annotated byte (violet) for what it's believed to be.",
                )
                .size(11.0)
                .color(Color32::from_gray(140)),
            );
        });

        ui.add_space(10.0);
        card().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
                let mono = egui::FontId::monospace(12.0);

                // Column header.
                ui.horizontal(|ui| {
                    ui.add_sized(
                        egui::vec2(44.0, 16.0),
                        egui::Label::new(RichText::new("").font(mono.clone())),
                    );
                    for col in 0..16 {
                        ui.add_sized(
                            egui::vec2(24.0, 16.0),
                            egui::Label::new(
                                RichText::new(format!("{col:02x}"))
                                    .font(mono.clone())
                                    .color(Color32::from_gray(120)),
                            ),
                        );
                    }
                });

                for row in 0..(self.ec_window.len().div_ceil(16)) {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            egui::vec2(44.0, 16.0),
                            egui::Label::new(
                                RichText::new(format!("{:04x}", row * 16))
                                    .font(mono.clone())
                                    .color(Color32::from_gray(120)),
                            ),
                        );
                        for col in 0..16 {
                            let off = row * 16 + col;
                            let Some(&byte) = self.ec_window.get(off) else { continue };
                            let changed =
                                self.ec_changed.get(off).copied().unwrap_or(false);
                            let annotated = ec_annotation(off).is_some();

                            let color = if changed {
                                WARN
                            } else if annotated {
                                VIOLET
                            } else if byte == 0 {
                                Color32::from_gray(90)
                            } else {
                                INK
                            };
                            let text = RichText::new(format!("{byte:02x}"))
                                .font(mono.clone())
                                .color(color);
                            let resp = ui.add_sized(
                                egui::vec2(24.0, 16.0),
                                egui::Label::new(text).sense(egui::Sense::hover()),
                            );
                            if let Some(note) = ec_annotation(off) {
                                resp.on_hover_text(format!("0x{off:02x}: {note}"));
                            } else if changed {
                                resp.on_hover_text(format!("0x{off:02x}: changed last poll"));
                            }
                        }
                    });
                }
            });
        });
    }
}

/// What we believe (or have verified) each interesting EC-window offset to
/// be. VERIFIED entries were confirmed live on this machine; UNVERIFIED ones
/// are inherited from the decompilation docs and known-suspect — see
/// Known Gaps in the workspace README.
fn ec_annotation(off: usize) -> Option<&'static str> {
    Some(match off {
        0x08 => "CPU fan RPM low byte — UNVERIFIED, known-suspect",
        0x09 => "CPU fan RPM high byte — UNVERIFIED, known-suspect",
        0x3E => "CPU temp mirror — often stale, sensors used instead",
        0x40 => "AC power flag — unreliable, sysfs used instead",
        0x4F => "GPU temp mirror — often stale",
        0x60 => "Fan duty — UNVERIFIED",
        0x6A => "Mode marker A — VERIFIED: 23=battery 2b=balanced 2d=office 91=turbo",
        0x6B => "Mode marker B — VERIFIED (pairs with 0x6A)",
        0x6C => "Fan level 0-15 — VERIFIED",
        0x8D => "Fan-mode register mirror (ACPI 0x0751)",
        0xC8 => "GPU fan RPM low byte — UNVERIFIED, known-suspect",
        0xC9 => "GPU fan RPM high byte — UNVERIFIED, known-suspect",
        _ => return None,
    })
}

/// Card-style container: subtle fill, rounded corners, hairline border —
/// gives sections visual grouping instead of floating labels.
fn card() -> egui::Frame {
    egui::Frame::NONE
        .fill(Color32::from_rgb(23, 18, 42))
        .corner_radius(12.0)
        .inner_margin(14.0)
        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(46, 38, 74)))
}

/// Painter-drawn 270° arc gauge (the classic bottom-opening dial).
/// Colour shifts violet → amber → coral as the value climbs.
fn draw_gauge(ui: &mut egui::Ui, value: Option<f32>, max: f32, label: &str, sub: &str) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(122.0, 138.0), egui::Sense::hover());
    let painter = ui.painter();
    let center = egui::pos2(rect.center().x, rect.top() + 58.0);
    let radius = 44.0;
    let stroke_w = 8.0;

    // Screen y points down, so increasing angle sweeps clockwise. 135°→405°
    // passes through the top and leaves the classic opening at the bottom.
    let start = 135f32.to_radians();
    let sweep = 270f32.to_radians();
    let arc = |frac: f32| -> Vec<egui::Pos2> {
        let n = 48;
        (0..=n)
            .map(|i| {
                let t = start + sweep * frac * (i as f32 / n as f32);
                egui::pos2(center.x + radius * t.cos(), center.y + radius * t.sin())
            })
            .collect()
    };

    painter.add(egui::Shape::line(
        arc(1.0),
        egui::Stroke::new(stroke_w, Color32::from_rgb(38, 31, 64)),
    ));

    match value {
        Some(v) => {
            let frac = (v / max).clamp(0.0, 1.0);
            let color = if frac > 0.85 { HOT } else if frac > 0.65 { WARN } else { VIOLET };
            if frac > 0.01 {
                painter.add(egui::Shape::line(arc(frac), egui::Stroke::new(stroke_w, color)));
            }
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                format!("{v:.0}°"),
                egui::FontId::proportional(22.0),
                INK,
            );
        }
        None => {
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                "—",
                egui::FontId::proportional(22.0),
                Color32::from_gray(110),
            );
        }
    }

    painter.text(
        egui::pos2(center.x, rect.bottom() - 22.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(13.0),
        Color32::from_gray(185),
    );
    painter.text(
        egui::pos2(center.x, rect.bottom() - 6.0),
        egui::Align2::CENTER_CENTER,
        sub,
        egui::FontId::proportional(11.0),
        Color32::from_gray(130),
    );
}

/// Most frequently used colour across all zones, ignoring unlit keys.
/// Used to seed the colour picker so it opens on whatever the keyboard is
/// actually showing.
fn dominant_color(
    colors: &std::collections::HashMap<u32, (u8, u8, u8)>,
) -> Option<(u8, u8, u8)> {
    let mut counts: std::collections::HashMap<(u8, u8, u8), usize> =
        std::collections::HashMap::new();
    for &c in colors.values() {
        if c != (0, 0, 0) {
            *counts.entry(c).or_insert(0) += 1;
        }
    }
    counts.into_iter().max_by_key(|&(_, n)| n).map(|(c, _)| c)
}

/// Hardware colour (0-50 per channel) -> screen colour (0-255).
fn color32_from_hw([r, g, b]: [u8; 3]) -> Color32 {
    let scale = |v: u8| ((v as f32 / 50.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(scale(r), scale(g), scale(b))
}

/// Pick black or white text depending on how bright the background is, so
/// key labels stay readable on any selected colour.
fn contrast_on(bg: Color32) -> Color32 {
    let l = 0.299 * bg.r() as f32 + 0.587 * bg.g() as f32 + 0.114 * bg.b() as f32;
    if l > 140.0 { Color32::BLACK } else { Color32::WHITE }
}

