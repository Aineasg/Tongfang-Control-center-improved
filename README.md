# Tongfang Control Centre

A native Linux control centre for Tongfang/AiStone laptops, written in Rust.
It replaces my earlier Python/GTK4 control centre, which is now deprecated.

It controls fans, power profiles, the RGB keyboard, external RGB devices and
battery tuning through the Embedded Controller (EC), ACPI/WMI, HID and sysfs,
from one native app with no browser layer.

> ⚠️ **Hardware warning:** this software writes to the EC and calls ACPI
> methods. Every EC address in it is calibrated to one machine, a Tongfang/AiStone
> **X6RP57TW** (XMG PRO 16 VE). **Do not assume it is safe on another laptop.**

---

## Features

* 🌀 **Performance modes:** Office, Balanced and Turbo, plus a Boost fan mode,
  read back from the EC so the app always shows the mode that is really live
* ⚡ **Power limits:** PL1/PL2/PL4/tau behind an explicit "Apply limits" button
* 🔋 **Battery optimizer:** 13 reversible power-saving steps, run on demand
* 💡 **Built-in keyboard RGB** (ITE 8291): per-key colour, brightness, six effects
* ⌨️ **External RGB devices:** Redragon K552 and Logitech G502 HERO
* 🎮 **GPU telemetry** via NVML, with an `nvidia-smi` fallback
* 🔬 **EC viewer:** the live 256-byte EC window with known offsets decoded
* 💾 **Profiles:** save and restore colour state across all devices
* 🖥️ **Native egui GUI:** six tabs (Dashboard, Keyboard, Power, Battery, Devices, EC viewer)
* 🧾 **Command-line tool:** `control-center-cli` for scripts, status bars and desktop shells
* 🔄 **Power-profile sync:** mirrors the EC mode onto `power-profiles-daemon`
* 🛟 **Fan-safety watchdog:** reverts a stuck custom fan curve if the app is gone

---

## What's new

Since the first upload of this Rust version:

* **`control-center-cli`**: a one-shot JSON tool. It prints one JSON object per call,
  so a status bar or desktop shell can show and switch modes without the GUI.
  `status` only reads the EC window and `sensors`, so polling it never wakes
  the dGPU.

  ```text
  control-center-cli status
  control-center-cli profile office|balanced|turbo
  control-center-cli fan auto|boost
  control-center-cli kbd-brightness 0-50
  control-center-cli kbd-color R G B            (each 0-50)
  control-center-cli kbd-effect NAME [SPEED]    (speed 1-10)
  ```

* **System power-profile sync** (`power_profile_sync`, a `--user` service): it
  maps Office → power-saver, Balanced → balanced and Turbo → performance. It
  follows the chassis button, the GUI and the desktop's own profile switcher.
  On battery it also caps the CPU at 2.1 GHz, takes most cores offline, drops
  the panel to 60 Hz, sets PCIe ASPM to `powersave` and shortens the audio
  codec's idle timeout. Everything is reverted on AC.
* **Fan-safety watchdog** (`fan_watchdog`, a systemd timer every 2 minutes): if the
  EC is left on a custom fan curve and the GUI is no longer running (after
  `kill -9`, the OOM killer or a session crash), it returns the fan to automatic.
  It recognises Office mode and leaves it alone.
* **Stability hardening:**
  - cross-process locking on `/proc/acpi/call`, so the GUI, the watchdog and the
    sync service can never read each other's replies
  - the WMI active flag is re-checked before every power-limit write
  - a fan curve that fails halfway falls back to automatic instead of staying half-applied
  - a panic in the hardware thread reverts the fan, shows a message and keeps
    the app running
  - logs persist to `~/.local/state/control-center/control-center.log`
* **EC mode markers decoded:** offsets `0x6A/0x6B` show the active mode,
  including battery operation, and `0x6C` the fan level (0-15). See the table below.
* **Safer device permissions:** a new `70-control-center.rules` gives the keyboard,
  K552 and G502 to the logged-in user only, instead of making them world-writable.
  The EC and ACPI files belong to an `hwctl` group.
* **Keyboard tab:** sector quick-select (WASD, arrows, function row, numpad and
  more), an ISO layout matched to the real machine, and keys painted in their
  real colours.
* **Dashboard:** arc gauges for CPU, GPU and board temperatures. All hardware work
  runs on a worker thread, so the UI never stalls.

---

## Supported hardware

| Component           | Hardware                                          |
| ------------------- | ------------------------------------------------- |
| Laptop              | Tongfang/AiStone X6RP57TW (Uniwill PH6PRxx)       |
| CPU / GPU           | Intel i9-14900HX / NVIDIA RTX 5070 Ti             |
| Embedded Controller | ITE IT5570E                                       |
| Keyboard RGB        | ITE 8291                                          |
| External keyboard   | Redragon K552                                     |
| Mouse               | Logitech G502 HERO                                |

The EC register map, ACPI methods and fan registers differ between Tongfang
chassis and firmware versions. Addresses from the mainline kernel
`uniwill-laptop` driver target a different chassis variant and do **not** work
here. If you have another Tongfang-based laptop, **do not run the EC writes
from this project blindly.**

### Validation status

| Crate | Status |
|---|---|
| `kbd-hal` | ✅ Colour, brightness and all effects work on the real ITE 8291 |
| `ec-hal` | ✅ Fan modes and power-limit writes reach the EC (see Known issues) |
| `rgb-devices` | ✅ Redragon K552 · ⏳ Logitech G502 not yet tested |
| `cli` | ✅ Read path validated |
| `battery-hal` | ✅ Every step records the prior state and is reversible |
| `gpu-hal` | 🟡 NVML with an `nvidia-smi` fallback; builds, not separately hardware-checked |
| `gui` | 🟡 Fan, power and keyboard control were confirmed in the earlier Tauri GUI; not yet re-confirmed in the egui rewrite |

Implemented is not the same as hardware-validated. Anything not marked ✅
should be treated as experimental.

---

## Architecture

```text
        GUI (egui/eframe)
               │
               ▼
           app-core
               │
  ┌────────┬───┴───────┬──────────┬──────────┬────────────┐
  ▼        ▼           ▼          ▼          ▼            ▼
ec-hal  power-hal  battery-hal  gpu-hal    kbd-hal    rgb-devices
  │        │           │          │          │            │
ACPI/EC   RAPL       sysfs    NVML/smi    ITE 8291    hidraw (K552, G502)

control-center-cli      → ec-hal + kbd-hal directly (no NVML, no external HID)
power_profile_sync,
fan_watchdog            → ec-hal directly
```

The GUI never touches hardware itself. It sends commands to one worker thread
and reads a telemetry snapshot back, so EC, HID, sensor and subprocess work
never blocks the render loop.

```text
.
├── crates/
│   ├── app-config/    every EC address, fan curve, profile and key-zone map
│   ├── app-core/      application state; the API the GUI calls
│   ├── battery-hal/   on-demand battery optimizer (reversible)
│   ├── cli/           control-center-cli, the JSON command-line tool
│   ├── ec-hal/        EC / ACPI access, plus the watchdog and sync programs
│   ├── gpu-hal/       GPU telemetry
│   ├── gui/           the native egui app
│   ├── kbd-hal/       ITE 8291 keyboard and animations
│   ├── power-hal/     CPU power limits
│   ├── profiles/      saved colour profiles
│   └── rgb-devices/   Redragon K552 and Logitech G502
├── docs/              reverse-engineering notes (see below)
└── system/            modprobe, udev and systemd files (see system/README.md)
```

---

## EC mode markers

The EC I/O window carries a two-byte mode marker at `0x6A/0x6B` and a 0-15 fan
level at `0x6C`. These tell Office apart from the other `0xA0` states and show
battery operation:

| Marker | Meaning |
|---|---|
| `23 23` | Battery |
| `2B ??` | Balanced (only the first byte is confirmed) |
| `2D 2D` | Office |
| `91 91` | Turbo |

## Known issues

1. **Custom fan mode:** its `acpi_call` write reads back as Balanced in the EC.
   It is still unexplained and needs live register sniffing to settle.
2. **Fan RPM offsets** (`0x08/0x09`, `0xC8/0xC9`) are suspect. The real per-fan
   speed byte appears to sit near `0x6C` as a 0-15 level. Use the `ec_snapshot`
   and `ec_diff` examples to compare before and after states.
3. **Power-limit writes can disturb the EC window** (the `0x60` row), a bug the
   Python version had too. It is mitigated: a mode change writes only the
   fan-mode register (`0x0751`), and PL1/PL2/PL4/tau sit behind the Power tab's
   "Apply limits" button. The RAPL PL1 write is off by default
   (`CC_ENABLE_RAPL_PL1=1` turns it on).

---

## Installation

```bash
# Arch build dependencies
sudo pacman -S --needed base-devel pkgconf libusb hidapi libxkbcommon libxcb libxkbcommon-x11

git clone https://github.com/Aineasg/Tongfang-control-centre.git
cd Tongfang-control-centre
cargo build --workspace --release
```

Load the kernel modules:

```bash
sudo modprobe acpi_call
sudo modprobe ec_sys write_support=1
```

Then follow **`system/README.md`**. It installs the module autoload, the
**critical** `hid-ite8291r3` blacklist (it prevents a boot freeze on this
chassis), the udev rule, and the service that lets your user (through the
`hwctl` group) reach the EC without `sudo`. It also covers the optional
watchdog and power-profile sync.

Run the read-only smoke test first. It reads the EC, NVML and HID but **makes
no writes**:

```bash
cargo run -p app-core --example status
```

Then start the app. Always use a release build, because a debug build of an
immediate-mode GUI redraws noticeably slower:

```bash
cargo run -p gui --release
```

---

## Safety

Incorrect EC writes can change fan behaviour, power limits, charging and RGB
state, or leave firmware-controlled state unexpected. The EC's own thermal
protection runs independently of this app.

Before porting to another machine:

1. Identify the exact model and EC chip.
2. Capture the EC state (`cargo run -p ec-hal --example ec_snapshot`).
3. Change one setting at a time and diff (`ec_diff`).
4. Validate reads before attempting any write.
5. Keep a recovery path available.

Never copy an EC register map from another Tongfang model blindly.

---

## Documentation

| File | Contents |
|---|---|
| `docs/BATTERY_OPTIMIZER.md` | the 13 battery steps and how each is reverted |
| `docs/BIOS_OC_MAILBOX.md` | the BIOS setup inventory and the overclocking mailbox |
| `docs/PARITY_GAP.md` | feature parity with the vendor's Windows Control Center |
| `docs/WMI_AND_EC_FINDINGS.md` | WMI methods and EC findings |
| `docs/WMI_AND_EC_FINDINGS.status.md` | validation status of those findings |
| `docs/DEVELOPMENT.md` | build, test and lint commands |
| `system/README.md` | system install, watchdog and power-profile sync |

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets
cargo test --workspace
```

## Contributing

Hardware validation, EC reverse engineering and support for other Tongfang
models are all welcome. If you add a laptop, document the exact model, EC
chip, BIOS and kernel version, the registers you found and how you validated
them. Do not submit unverified EC writes as universally safe.

## Licence

[GNU General Public License v2.0](LICENSE). The Logitech G502 driver
(`crates/rgb-devices/src/logitech_g502.rs`) is derived from OpenRGB and keeps
its OpenRGB attribution and licence.

This software comes with **no warranty**. Low-level hardware control is at
your own risk.

---

*Built by Aineasg.*
