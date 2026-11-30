# Feature parity vs. the vendor Windows Control Center

Reference: screenshots of the vendor Control Center `5.55.51.51_GX`. Current Linux app: 5 tabs (Dashboard, RGB
Keyboard, Power, Devices, EC).

The Windows app is organised as 6 sections. Status is against what
`app-core::AppState` actually exposes today.

| Windows section | Item | Linux status |
|---|---|---|
| **Performance** | Office / Balance / Turbo mode | ✅ done (EC `0x0751`) |
| | Turbo → Quiet vs Extreme sub-mode | ❌ no equivalent found yet |
| | GPU Overclocking toggle | ❌ |
| | Custom Mode + named profiles | 🟡 `profiles` crate saves RGB state only, not perf |
| | SPC: CPU temp limit, PL1/PL2/PL4 sliders | 🟡 PL1/2/4 exist behind "Apply limits"; no temp limit; see EC-corruption gap |
| | SPC: CPU Advanced Performance Menu, Super Performance Switch | ❌ — likely the OC-mailbox path, see `BIOS_OC_MAILBOX.md` |
| | SPC: GPU core / memory clock offset | ❌ (`gpu-hal` is read-only; NVML supports offsets) |
| | SPC: fan switch speed, Fan Boost, per-fan CPU/GPU curve editor | ❌ — the missing piece that would give `0xA0` "Custom" meaning |
| **Light Settings** | Per-key colour (User Mode) | ✅ done, incl. real colour read-back |
| | 13 built-in effects, brightness, speed, direction | ✅ 9 effects confirmed working |
| | Idle timer (auto light-off) | ❌ |
| | Startup mode | 🟡 last-state restore exists; no explicit startup profile |
| **Battery** | High Capacity / Balanced / Stationary health modes | 🟡 `set_charge_limit` exists; not modelled as 3 named modes |
| | Battery status (%, remaining) | ✅ Battery tab (AC/charge/CPU/EPP/turbo/freq/PL1 + measured watts) |
| | *(no Windows equivalent)* | ✅ on-demand power optimizer — see `BATTERY_OPTIMIZER.md` |
| **General Settings** | Windows/Fn/Copilot key lock, OSD off, Fn lock | ❌ (some are EC-side, some are OS-side on Linux) |
| | Hibernation USB power, AC recover, deep sleep | ❌ |
| | Wi-Fi / Bluetooth / Webcam / Touchpad switches | ❌ — BIOS has all four as Device Control items |
| **Display Settings** | GPU mode DGPU / Hybrid / iGPU | ❌ — `envycontrol` covers this externally |
| | Panel refresh rate (incl. 240 Hz), auto-refresh in DC | ❌ — this is a KMS/DRM job, not EC |
| | Colour enhancement, gamma, RGB, colour temp | ❌ |
| | sRGB / Default gamut calibration | ❌ |
| **Device Information** | CPU/GPU/RAM/SSD inventory | 🟡 partial via `gpu-hal` |
| | System monitor: CPU/GPU %, temps, SSD temps, fan % | 🟡 gauges exist for CPU/GPU/board; no SSD temp, fan % is the suspect RPM path |

## Reading of this table

Three clusters are worth separating, because they need completely different
work:

1. **Reachable through paths already built** — battery health modes, battery
   status display, SSD temps (`/sys/class/nvme`), startup/idle lighting.
   Small, low-risk, mostly GUI wiring.
2. **Blocked on the open EC investigation** — the fan-curve editor and per-fan
   control. These need the fan RPM/duty offsets nailed down with
   `ec_snapshot`/`ec_diff` first; guessing is what produced the suspect
   `0x08/0x09` addresses in the first place.
3. **A genuinely new capability surface** — the CPU items under "SPC Settings"
   map onto the Intel OC mailbox the BIOS documents (`MSR 0x150`), and GPU
   clock offsets map onto NVML. Neither goes through the EC at all. See
   `BIOS_OC_MAILBOX.md`.

The Display Settings section is mostly *not* control-centre work on Linux —
refresh rate and colour calibration belong to KMS/`wlr-randr`/ICC profiles, and
GPU mode is `envycontrol`'s job. Worth deciding deliberately whether to wrap
those or leave them out.

## The shortcut nobody has taken yet: `uniwill-laptop`

The fact-check notes in the original Python repo record that Armin Wolf's
**`uniwill-laptop` driver was merged into mainline Linux 6.19**, and that this
chassis is a Uniwill PH6PRxx.
Checked on this machine 2026-07-22:

- Running kernel is **7.1.3** — well past 6.19.
- The kernel config has **`CONFIG_UNIWILL_LAPTOP=m`** and
  `CONFIG_X86_PLATFORM_DRIVERS_UNIWILL=y`.
- **`INOU0000:00` is present** in `/sys/bus/platform/devices/` with **no driver
  bound** — the exact ACPI device the driver attaches to, sitting unclaimed.

Per the kernel docs (as quoted in those notes) that driver provides:

| Driver feature | What it would close |
|---|---|
| hwmon: CPU/GPU temp **+ fan RPM** | the entire suspect-RPM investigation — real RPM from a maintained driver instead of guessed EC offsets |
| `charge_control_end_threshold` | charge limiting, on a supported path |
| FN lock, super-key lock, touchpad toggle | most of the "General Settings → Quick Switch" row |
| configurable TGP | the cTGP control currently going through raw EC writes |
| RGB lightbar (multicolor LED class) | — (this chassis may not have one) |
| hotkeys / FN keys | OSD-adjacent behaviour |

It explicitly does **not** do platform performance modes or fan curves, so the
EC path stays necessary for those. But if the driver binds, several rows of the
table above stop being reverse-engineering problems and become "read a sysfs
file" problems.

**Note:** after a kernel upgrade without a reboot, `/lib/modules/` no longer
matches the running kernel and `modprobe` cannot load anything new. Reboot
first, then:

```bash
sudo modprobe uniwill_laptop
ls /sys/devices/platform/INOU0000:00/     # hwmon/, leds/, etc. if it bound
dmesg | tail -30                          # why it refused, if it didn't
```

This is the single highest-leverage thing to try, and it costs one reboot.
