# BIOS setup inventory + the OC-mailbox opening

Source: 31 photos of the X6RP57TW BIOS setup screens, taken 2026-07-22.
Unlike `WMI_AND_EC_FINDINGS.md` — which was
derived from static analysis of a firmware binary — everything in §1 and §2 here
is **read directly off the machine's own setup screens**. The setting names,
values, and opcodes are observed. The Linux implementation path in §3 is
inference and is marked as such.

Machine as photographed: BIOS `N.1.36PCS10`, EC `1.30.00.00`, build
2026-05-21, AMI Aptio V 2.22.0059, i9-14900HX, 2×16 GB A-DATA DDR5-5600,
RTX 5070 Ti.

## 1. The find: this BIOS documents its own OC-mailbox opcodes

Several `CPU Advanced Performance Settings` items spell out, in their help
text, exactly which **Intel Overclocking Mailbox** command they issue. That
mailbox is `MSR 0x150`, which is writable from Linux via `/dev/cpu/*/msr`.

| BIOS item | Help text (verbatim) | Value as set |
|---|---|---|
| Core Voltage | "Uses Mailbox MSR 0x150, cmd 0x10, 0x11. Range 0-2000 mV" | `0` |
| Core Voltage Offset | "Uses Mailbox MSR 0x150, cmd 0x11. Range -50 to +50 mV" | `70`, prefix `-` |
| Core Max OC Ratio | "Uses Mailbox MSR 0x150, cmd 0x10, 0x11. Range non-turbo max - 85 (Previously max turbo is 83)" | `0` |
| Per Core Ratio Override | "Enable — set max OC ratio to specific core by OCMB `0x1D` command; Disable — set max OC ratio to all cores by OCMB command `0x11`. … manual change the Turbo Ratio Limit(TRL) MSR `0x1AD` / `0x1AE`" | Disabled |
| Overclocking Lock | "Enable/Disable Overclocking Lock (BIT 20) in FLEX_RATIO(194) MSR" | **Disabled** |
| UnderVolt Protection | "Enabled: Allow BIOS undervolting, but enable UnderVolt Protection in Runtime. Disabled: No UnderVolt Protection in Runtime." | **Disabled** |
| Thermal Velocity Boost | "Uses Overclocking Mailbox command `0x18`/`0x19`" | Enabled |
| TVB Voltage Optimizations | "Uses Overclocking Mailbox command `0x18`/`0x19`" | Enabled |
| Enhanced Thermal Velocity Boost | (no opcode given) | Enabled |

**Why the last two rows of the "value" column matter more than the opcodes.**
`Overclocking Lock` = Disabled means BIT 20 of `FLEX_RATIO` (MSR `0x194`) is
clear, so the OC mailbox is not locked. `UnderVolt Protection` = Disabled means
the firmware explicitly does *not* re-arm undervolt protection at runtime. On a
14th-gen **HX** part — which, unlike the H series, kept OC-mailbox support —
that combination is the configuration in which `MSR 0x150` writes from the OS
are expected to be accepted. This is the single most useful thing in the whole
photo set.

Also note the machine is **already undervolted by −70 mV** from BIOS, and that
the value exceeds the stated ±50 mV range — the range text is advisory, not
enforced.

## 2. Everything else the BIOS exposes

Recorded so we know what is and isn't in scope; none of it carries opcodes.

- **Operating Mode**: `Turbo Mode` — "includes the Fan Speed and CPU power
  level setting". This is the BIOS-side sibling of the EC `0x0751` fan-mode
  byte we already drive; worth diffing the EC window across a change here.
- **Display Mode**: `MsHybrid` (vs DGPU / IGPU-only) — the BIOS-level GPU MUX,
  i.e. what `envycontrol` is working around.
- **Device Control** toggles: Webcam (currently *Disabled*), Wi-Fi, Bluetooth,
  HD Audio, Onboard LAN, Card Reader, Left/Right SSD, Left/Right USB-A, Rear
  and Left Type-C, Wake on LAN. These map 1:1 onto the Windows app's "Windows
  Devices" page, which suggests the EC mailbox exposes runtime equivalents.
- **CPU**: Active Efficient-cores (All), Hyper-Threading, Energy Efficient
  Turbo, OverClocking Feature, AC/DC Loadline Level (Level 1/2/3/Manual,
  currently Level 2 or 3 — the cursor obscures it).
- **Memory**: controller voltage 1100 mV (min 1100 / max 1350 / step 50),
  full DDR5 timing table (tCL 46, tRCD/tRP 45, tRAS 90, tCWL 44, tFAW 32,
  tREFI 5460, tRFC 824, …), VDD/VDDQ 1100 mV, VPP 1800 mV, Default SPD
  profile, Realtime Memory Timing **Enabled**, Memory Ratio 56, ref clock 100.
- **Security**: no admin/user password set; Secure Boot **Active**, mode
  **Custom** (so keys are enrollable without full auth — relevant if module
  signing ever becomes necessary); SSD TCG security Pyrite 2.0, not enabled.
- **Boot**: Fast Boot on, LAN remote boot off, boot #1 UEFI OS (Corsair
  MP600 ELITE), #2 Windows Boot Manager (Kingston).
- **GCU – OverClock Recovery** exists as a trigger item — the escape hatch if
  an OC setting makes the machine unbootable.

## 3. What this could become on Linux — inference, not yet tested

Nothing below has been run on this machine. Treat it as a plan, and hold it to
the same evidence standard as everything else in `docs/`: nothing lands in code
until it is confirmed live on this hardware.

The OC mailbox is reachable through `msr-tools` / `/dev/cpu/0/msr` after
`modprobe msr`. The write protocol is a 64-bit word to `0x150`: command in the
bits above 32, domain byte above that, busy bit at 63, payload in the low
bits — the encoding `intel-undervolt` and ThrottleStop both use. **Do not
hand-roll the bit packing from this paragraph.** Read a reference
implementation first; the field layout is easy to get subtly wrong and the
failure mode is a machine that needs GCU OverClock Recovery.

Prerequisites to check before writing any code:

1. `rdmsr 0x194` and confirm BIT 20 is clear (matches "Overclocking Lock =
   Disabled" above).
2. `rdmsr 0x150` — a read of `0` is the known signature of a mailbox that is
   locked at microcode level regardless of what BIOS claims.
3. Confirm the kernel doesn't taint/refuse the write; recent kernels
   specifically stopped warning on `OC_MAILBOX` writes precisely because
   `intel-undervolt` needs them.

If those pass, the plausible scope is a `cpu-oc-hal` crate offering voltage
offset (cmd `0x11`), max OC ratio (cmd `0x10`/`0x11`), and TVB toggles (cmd
`0x18`/`0x19`) — which together would cover most of what the Windows app's
"SPC Settings" page does for the CPU, and which the EC path cannot reach at
all. Sequence it *after* the outstanding `ec-hal` RPM investigation; this is
the higher-risk of the two.

## Sources

- [PATCH] x86/msr: do not warn on writes to OC_MAILBOX —
  <https://lore.kernel.org/lkml/fa447f6b7c7f03cc0c55573d5736889cee81a1e6.camel@linux.intel.com/T/>
- MSR 0x150 writes blocked, needed for undervolting —
  <https://github.com/MrChromebox/firmware/issues/298>
- XMG on BIOS-based undervolting with Raptor Lake laptops —
  <https://www.notebookcheck.net/XMG-reintroduces-BIOS-based-undervolting-on-laptops-with-Intel-Raptor-Lake-CPUs.708045.0.html>
