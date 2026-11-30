# Battery optimizer (`battery-hal`)

A port of my `battery_optimize.fish` into a crate the GUI can drive
from the Battery tab. Same 13 tuning steps, run on demand.

## What was deliberately left out

The original ran as a `systemd` oneshot triggered from KDE's power hook, via a
polkit rule scoped to that single unit. None of that came across, by request:

- no systemd unit, no polkit rule, no KDE hook
- no auto-apply on unplug
- no `notify-send` (results render in the tab instead)
- no "you're on AC, continuing anyway" warning — you chose to press the button

The shell script and its service can stay installed and keep working; nothing
here touches `/usr/local/bin/battery_optimize.fish` or the unit file.

## What was added

### Restore

The script had no revert path, and did not need one: it ran on unplug and a
reboot cleared everything. As a button in an app you leave open, that is not
acceptable — the aggressive preset leaves you on **one P-core at 2 GHz**, and
"reboot to get your laptop back" is not a reasonable undo.

So every step records the prior value into `SavedState` before writing, and
`restore()` puts it back. The state is persisted to
`~/.config/rgb-fan-controller/battery-saved-state.json`, so closing the app
mid-optimization does not strand the machine.

Two ordering details that matter:

- **CPUs come back online before per-policy files are rewritten.** An offline
  CPU has no `cpufreq/` directory, so restoring frequency caps first would
  silently skip every core that is currently down.
- **A denied restore does not clear the saved state.** Otherwise a restore
  attempted without privileges would destroy the only record of how to undo.

`SavedState::remember` also refuses to overwrite an existing entry, so applying
twice without restoring in between cannot record the optimizer's own output as
the "original" value.

### Runtime P/E-core detection

The script hardcoded "CPUs 0-15 are P-cores, 16-31 are E-cores". True on this
machine, but it is an assumption about enumeration order, and offlining the
wrong fifteen CPUs is not a fun way to find out it changed.

`topology::Topology::detect()` groups CPUs by `cpufreq/cpuinfo_max_freq` and
splits at the midpoint. Verified on this machine 2026-07-22:

```
16 CPUs @ 4.10 GHz   → E-cores (16-31)
12 CPUs @ 5.60 GHz   ┐
 4 CPUs @ 5.80 GHz   ┘ → P-cores (0-15, the 5.8 GHz four being favoured cores)
```

Matches the hardcoded assumption exactly — but now it is derived, and on a
non-hybrid CPU the core-offlining steps become no-ops instead of misfiring.

The two tidier interfaces are both unusable here: `/sys/devices/system/cpu/types/`
does not exist on this kernel, and `cpu_capacity` reads a uniform 1024 for all
32 threads.

## Privileges — the open decision

Nearly every write needs root. Run unprivileged, each step reports
`StepStatus::Denied` individually and `Report::needs_root()` goes true, so the
UI can say precisely which steps were refused rather than failing as a blob.

There are three ways to give it privileges, and **which one to use has not been
decided yet**:

1. **Run the whole GUI elevated.** Simplest, worst — an RGB/fan app running as
   root all the time to make one button work.
2. **A `pkexec` helper binary** with `apply`/`restore` subcommands and a polkit
   policy scoped to it. One auth prompt per run, no persistent privilege. This
   is the standard answer and probably the right one; it means a second binary
   and a `.policy` file.
3. **Extend `control-center-hw-perms.service`** to chmod the needed paths. This
   fits the pattern already used for `/proc/acpi/call` and the `ec_sys` window,
   but it is a poor fit here: the paths are numerous, several are created at
   runtime (per-CPU `cpufreq` dirs vanish when a CPU goes offline), and
   loosening permissions on `cpu*/online` and the RAPL constraints system-wide
   is a much broader grant than the two files the service currently touches.

Until one is chosen, the tab works and reports what it could not do.

## Steps, and which are reversible

| Step | Reversible | Notes |
|---|---|---|
| TLP battery mode | no | external tool; re-run `tlp ac` yourself |
| EPP → `power` | yes | per `cpufreq` policy |
| Turbo off | yes | `intel_pstate/no_turbo`, falls back to per-policy `boost` |
| Max frequency cap | yes | default 2.0 GHz |
| Offline P-cores | yes | CPU 0 is the BSP and cannot be offlined at all |
| Limit E-cores | yes | default keeps 10 of 16 |
| IRQ affinity → E-cores | no | not captured; a reboot or manual reset restores |
| PL1 cap | yes | `intel-rapl` constraint 0, default 28 W |
| PCIe ASPM | yes | parses the bracketed active policy to save it |
| `powertop --auto-tune` | no | external tool, no inverse |
| dGPU `_PS3` | no | re-enable by reloading the driver / reboot |
| PCIe runtime PM | yes | root ports + driverless bridges |
| NVMe runtime PM | yes | controller PCI device |

The three "no"s are inherent to the underlying operation, not oversights —
`powertop --auto-tune` has no inverse and IRQ affinity masks are not saved.
Worth fixing for IRQs if it ever matters; the others cannot be fixed here.

APST is only *reported*, never written: it is fixed at probe time by the
`nvme_core.default_ps_max_latency_us` boot parameter.

## Presets

- `Config::default()` — the fish script's values exactly (2.0 GHz, 10 E-cores,
  28 W PL1, everything on).
- `Config::conservative()` — no core offlining, no frequency cap, no IRQ
  pinning, PL1 45 W. For when you want the cheap wins without dropping to one
  P-core.

## Verified on hardware (2026-07-22)

The GUI runs and the Battery tab renders with real telemetry (real fan RPM,
real GPU name/VRAM, real CPU/GPU/board temps) — confirmed from screenshots of
the actual app window on the real machine. The `Config::default()` checkboxes
match the aggressive preset exactly (all 12 steps checked, 2.00 GHz / 10
E-cores / 28 W defaults), and "Restore previous settings" starts correctly
disabled before anything has been applied.

One real bug this caught: **`on_ac` read `None` on real hardware.** The code
checked `/sys/class/power_supply/AC/online` and `.../ACAD/online`; this
machine's mains supply is named `AC0`. Fixed by scanning
`/sys/class/power_supply/*` for any name starting with `AC` or `ADP`, mirroring
`ec_hal::read_ac_status_sysfs` exactly so the two paths can't disagree with
each other again. `BAT0` (charge/current/voltage) was already correct on this
hardware and was left as a fixed name, matching the original script.

Still not run: an actual `apply()` / `restore()` round-trip against real sysfs
writes (only the read side and the UI have been observed). Before trusting the
write path, run it once with everything unchecked except EPP, confirm the
reported value matches `cat /sys/devices/.../energy_performance_preference`,
then Restore and confirm it goes back — see the round-trip test in the
"Restore" section above.

### A note on how this was verified

Driving the real GUI needed a headless test window, since the real desktop was
mid-session and locked. That took a wrong turn worth recording: a `qdbus`
call made to check whether a stray window had appeared on the real desktop
*itself* opened a debug console **on** the real desktop — the exact kind of
interference it was trying to detect. If this needs doing again, don't reach
for KWin's D-Bus interface to inspect window state; query through the isolated
display only (`python-xlib` against the `Xvfb` `DISPLAY`, as done here), and
verify the launch environment has `WAYLAND_DISPLAY` unset before trusting that
`DISPLAY=:99` actually kept the window isolated — winit will prefer a Wayland
compositor over embedded X11 if the variable is merely present, regardless of
`DISPLAY`.
