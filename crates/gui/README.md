# gui

Native GUI, `egui`/`eframe`. One process, one binary — no webview, no IPC,
no separate frontend to serve or build. This replaced an earlier Tauri
version that turned out to add real, structural latency (every interaction
went through a full WebKitGTK browser engine + IPC serialization) — that's
gone now. Every button click here is a plain Rust function call into
`app-core::AppState`, running in the same process, same thread.

## Running it

```bash
cargo run -p gui --release
```

That's the whole thing — no `tauri-cli`, no dev server, no build step for
a frontend. `--release` matters more here than it did for the hal crates;
egui redraws are cheap but a debug build still adds meaningfully more
per-frame overhead than a release one.

## Linux build dependencies

`eframe`'s native backend (via `winit`) needs a few system libs to compile
and run on Linux — install these first if the build complains about
missing X11/xkbcommon headers:

```bash
sudo pacman -S --needed libxkbcommon libxcb libxkbcommon-x11
```

Any full desktop install already has them; a fresh minimal install may not.

## Status

Builds clean with `cargo build --workspace --release`.

## What's here vs. what changed from the Tauri version

Six tabs (Dashboard, Keyboard, Power, Battery, Devices, EC viewer), the
same `AppState` calls underneath the four the Tauri version had. What's different:

- **No DTOs.** The Tauri version had to mirror `FanStatus`/`GpuInfo` into
  serde-serializable structs to cross the IPC boundary. Since there's no
  boundary now, `main.rs` uses `ec_hal::FanStatus` and `gpu_hal::GpuInfo`
  directly.
- **No `keyboard-layout.js` to keep in sync.** The on-screen keyboard reads
  `app_config::keyboard::keyboard_layout()` directly — the actual Rust
  source, not a hand-mirrored copy. That whole failure mode (JS drifting
  out of sync with the Rust source) can't happen anymore.
- **Multi-key selection** carried over as-is (a `HashSet<&'static str>` of
  selected key names instead of the JS `Set`).
- **Visual design did not carry over.** This is immediate-mode egui with
  default styling plus the card and gauge pass below, not the old theme.

## Performance notes (read this before blaming the framework)

The UI felt sluggish and the cause was **our code, not egui**, in two
separate rounds. Both fixed; recorded so they don't creep back.

### Round 2 — blocking I/O on the render thread (the "clicks take ages" one)

The real killer. Polling ran inline in the render loop, and **one poll could
spawn three subprocesses**: `sensors` twice (CPU temp and board temp were
separate invocations) plus `nvidia-smi` whenever NVML isn't loaded — which
is exactly the case when the dGPU is switched off via envycontrol for
battery life. Several blocking spawns per second on the UI thread means the
app isn't drawing slowly, it's *stalled*, and input isn't serviced until the
subprocess returns. Writes were just as bad: a keyboard flush is 12 USB
transfers with 300 ms timeouts, and EC writes block on file I/O.

Fixes:

- **All hardware work moved to a worker thread.** The UI sends `Cmd`s down a
  channel and reads a `Telemetry` snapshot; it never touches hardware. The
  worker owns `AppState` and is constructed *inside* the thread, so nothing
  needs to be `Send`.
- `sensors` is now invoked **once** per poll for both temps, not twice.
- Multi-key colouring is **batched into one command → one USB flush**,
  instead of a write per key.
- Sliders fire on release, not on every frame of a drag (dragging brightness
  used to queue dozens of USB writes).
- The UI is now **event-driven**: no `request_repaint_after` treadmill. It
  repaints on input, or when the worker publishes new telemetry.

### Round 1 — rebuilding constant data every frame

- `app_config::key_map()` / `zone_to_rc()` / `keyboard_layout()` rebuilt
  whole HashMaps and Vecs on **every call** — and the GUI calls them once
  per frame, once per click, and once per zone written. They're now built
  once behind `OnceLock` and handed out as `&'static` references.
- `list_profiles()` reads the profiles **directory off disk**; it was being
  called every frame while the RGB tab was open. Now cached, refreshed only
  when a profile is actually saved.
- `redragon_connected()` / `logitech_connected()` call `HidApi::new()`,
  which enumerates the **entire USB bus**. That was running per-frame on the
  Devices tab. Now polled at most every 3 seconds.

**Always run `--release` when judging responsiveness.** A debug build of an
immediate-mode GUI redraws noticeably slower, and `cargo run` defaults to
debug:

```bash
cargo run -p gui --release
```

## UI polish pass (2026-07-22)

- **Painter-drawn arc gauges** for CPU / GPU / board temps — 270° dials,
  colour-graded violet → amber → coral, "—" when a sensor is absent (e.g.
  GPU gauge shows "dGPU off" while running integrated-only via envycontrol).
- **Card framing** (rounded, hairline-bordered panels) across Dashboard and
  Devices, so sections read as grouped surfaces instead of floating labels.
- **Sector quick-select** on the keyboard tab (wasd / arrows / function /
  numpad / numbers / letters / modifiers) — the `sectors()` table had
  existed in app-config since the original Python port but was never wired
  into any UI. Click toggles: selects the group, or clears it if it's
  already fully selected.
- **Devices tab rebuilt**: status dot + protocol detail per device, swatches
  disabled (greyed) while the device is disconnected instead of silently
  doing nothing.
- **Telemetry clone gating**: `FanStatus`/`GpuInfo` carry `String`s and were
  being cloned out of the mutex every frame; now only re-cloned when the
  worker bumps a sequence counter.

## Known behaviour worth knowing

**Power profile buttons only change the fan mode.** They deliberately do
*not* touch CPU power limits any more — bundling those in was corrupting
the EC I/O window on this chassis (see "Known issues" in the workspace README). Use the Power tab's "Apply limits" button when you actually want
PL1/PL2/PL4/tau changed, so the risky write stays behind a deliberate
action.

**Dashboard layout (2026-07-22):** two cards — "Power profile control"
(Office / Balanced / Turbo) and "Fan control" (Auto / Boost). "High" (0x20)
was removed entirely after real-hardware testing showed it does nothing
distinct on this chassis; "Custom" (0xA0) has no button until a fan-curve
editor exists to give it meaning. Note Balanced and Auto are the same byte
(0x00), so both highlight together when active — that's truthful, they're
one hardware state.

**Fan mode and power profile are the same thing.** Both write EC register
0x0751 — the chip has exactly one fan-mode byte (Balanced `0x00`, Turbo
`0x10`, High `0x20`, Boost `0x40`, Office/Custom `0xA0`). They were once two
separate panels, which meant clicking Boost silently clobbered Turbo and
vice versa. They're now a single "Performance mode" selector that shows
which mode is actually live, read back from the EC.

Note Office and Custom both write `0xA0`, so a raw read can't tell them
apart; `ec-hal` remembers the last profile name applied to disambiguate.

**The on-screen keyboard shows real colours.** Each key is painted with the
colour it's actually lit with, mirrored from `kbd-hal`'s persisted state, and
selection is drawn as an outline so the underlying colour stays visible. The
colour picker and brightness slider also seed themselves from the hardware
state on first launch, so the UI opens matching the keyboard rather than
showing an arbitrary default.

**Layout is matched to the physical machine** (verified against photos,
2026-07-22). Two things the original guess had wrong: Enter and backslash
were swapped (it's an ISO board — the tall Enter belongs at the end of the
QWERTY row, `\|` at the end of the home row), and there is no right Ctrl on
this chassis. Notably the zone calibration table had it right all along —
`enter` is zone 77 at matrix (3,14), i.e. the QWERTY row — so the old layout
contradicted the data it shipped with.

**First-ever launch assumes a default keyboard colour.** The ITE 8291
protocol can only write the whole 6x21 matrix at once — there's no
"set one key" command, and no way to read current colours back off the
chip. So `kbd-hal` keeps a complete picture of the desired state and
persists it to `~/.config/rgb-fan-controller/last-state.txt`. On a first
run with no saved state it assumes all keys are at the default (50,50,50),
which means your first partial edit will apply that to any key you didn't
explicitly set. Every run after that restores the real previous state.

(This is what caused the old bug where colouring a few keys right after
launch blacked out the entire rest of the keyboard.)

## Status polling

The worker thread re-reads `fan_status()`/`gpu_info()` roughly once a second
and publishes a `Telemetry` snapshot; the UI repaints only on input or when a
new snapshot arrives.
