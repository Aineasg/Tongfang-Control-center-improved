# Tongfang X6RP57TW — ACPI-WMI / EC Reverse Engineering Findings

Source: `X6RP57TW_AMI_BIOS_2025.bin` (old, SHA-256 `95f1538d...`) and
`X6RP57TW_AMI_BIOS_NEW_2026.bin` (new, SHA-256 `bffa670a...`).
Both are AMI Aptio V images for an Alder Lake/Raptor Lake-class PCH.

Method: `UEFIExtract` (LongSoft/UEFITool NE, build A75) to unpack every
firmware volume, a byte scanner to find raw ACPI table headers, `iasl`
(ACPICA 20230628) to disassemble AML → ASL, then manual + scripted
analysis of the `_WDG` WMI-mapper buffers and the EC `Field` register
maps. Scripts are in `scripts/`, full disassembly in `acpi/old` and
`acpi/new`.

## 1. Every ACPI-WMI (`PNP0C14`) device in the firmware

There are 5 WMI devices, none of which are "gaming laptop control panel"
functionality — they're all either generic AMI reference code or
NVIDIA Optimus boilerplate. This is the single most important finding:
**this BIOS does not expose fan curves, RGB, or performance-mode
switching through ACPI-WMI (`_WDG`) at all.**

| Device | `_UID` | GUID | Object ID | Method | What it actually is |
|---|---|---|---|---|---|
| `AWMI` | `0x00` | `603E9613-25EF-4338-A3D0-C46177516DB7` | `AA` | `WMAA` | **NVIDIA EC-backlight WMI** — the exact GUID used by the upstream Linux `nvidia-wmi-ec-backlight` driver. Already supported in-kernel; nothing to reverse here. |
| `WMI2` | `OPTM` | `CA4982BF-C230-458E-B12F-6F16475F351B` | `OP` | `WMOP` | NVIDIA **Optimus** GPU PCI power-state control (`_PS0`/`_PS3` on the dGPU). |
| `WMI2` | `OPTM` | `A486D8F8-0BDA-471B-A72B-6042A6B5BEE0` | `SM` | `WQSM` | Returns a static buffer — literally the string *"Genuine NVIDIA Certified Optimus Ready Motherboard… Copyright 2009 NVIDIA"*. A licensing/certification blob, not a control surface. |
| `WMI1` | `MXM2` | `F6CB5C3C-9CAE-4EBD-B577-931EA32A2CC0` | `MX` | `WMMX` | NVIDIA **`_ROM`/`_DSM` passthrough** for the MXM/GPU module — standard Optimus WMI, same GUID family used by `nouveau`/`nvidia` kernel drivers. |
| `AMW0` | `1` | `ABBC0F6A`…`ABBC0F72` (9 sequential GUIDs) | `AA,AB,AC,BA,BB,BC` | `WQAA/WSAA`, `WQAB/WSAB`, `WQAC/WSAC`, `WMBA`, `WMBB`, `WMBC` | **AMI's sample/reference WMI ASL** (ships in the Aptio V SDK). The data buffers (`SAA0-3`, `SAB0-3` = literal alphabet string, `SAC0-9` = counting pattern) are the SDK's placeholder test values — **but** the OEM *did* build real logic on top of it (see §2). |
| `WFDE`/`WFTE` | `DSarDev`/`TestDev` | `2BC49DEF-…` / `1F13AB7F-…` | `DE`/`TE` | `WMDE`/`WMTE` | Wi-Fi/RF test-mode hooks (Intel wireless card factory test), not user-facing. |

`WMI1`'s `_WDG` also lists 6 more GUIDs with flag `0x08` (event-only,
no data block) and the well-known control GUID
`05901221-D566-11D1-B2F0-00A0C9062910` (the standard Microsoft
WMI "enable/disable events" GUID present on effectively every WMI
device — not vendor-specific).

**Identical in both the 2025 and 2026 BIOS** — the WMI surface did not
change in the update.

## 2. Where the real hardware control lives

The `AMW0` device is the only WMI device with OEM-authored code behind
it. Its `WMBC` method (object `BC`, instance count 10) dispatches into
`OEMG`/`OEMF`, which is a **big command multiplexer** keyed on a
sub-command value written into `SAC1`:

```
SAC1 == 0x0000/0x0001  -> WKBC(SA00, SA01, SA02, SA03)   (mailbox write)
SAC1 == 0x0100         -> RKBC(SA00, SA01)               (mailbox read)
SAC1 == 0x0200         -> SCMD(SA00)                     (mailbox 1-byte command)
SAC1 == 0x0300         -> GPU MUX / dGPU power (IGPS/DGPS via EC0)
SAC1 == 0x0400         -> returns global \MTJM
SAC1 == 0x0500         -> a grab-bag of sub-codes in SA00, incl.:
                            SA00==0x0D/0x0E -> SGOV(0x08050004, 0/1)   (some feature toggle)
                            SA00==0x10/0x11 -> FMFG = 0/1
                            SA00==0x14/0x15 -> INOU.GAMM(1/0)          (Gaming Mode on/off)
                            SA00==0x01/0x02 -> INOU.CTAF(0/1)          ("Custom" mode on/off)
```

`WKBC`/`RKBC`/`SCMD` implement a **request/response mailbox protocol**
over a set of EC registers (all inside `\_SB.PC00.LPCB.EC0`, memory-mapped
at physical `0xFE410000`, offset block `+0x400`):

```
CMDL, CMDH      — command code, low/high byte
LDAT, HDAT      — argument data, low/high byte
WFLG            — "write pending" flag, set by AML, cleared by EC firmware
RFLG            — "read pending" flag
CFLG            — "simple command pending" flag
DRDY            — "response ready", polled by AML in a ~20-try / 50 ms loop
BFLG            — mailbox busy/lock flag
ECMX            — an ACPI Mutex guarding the whole exchange
```

**This mailbox is the real "WMI" surface** the vendor Windows control-center
app talks to — AML just packages the request and waits for `DRDY`. The
actual meaning of each `CMDL`/`CMDH` opcode is decided by firmware running
*inside the embedded controller chip itself*, which is **not part of this
BIOS SPI image** (see §4 — this only defines the host-side plumbing).

## 3. The EC register map (everything we could name)

Two memory-mapped regions off `EC0`, both under physical base `ECMA =
0xFE410000`:

**Region A — `ECMA + 0x000`** (general status/config):
| Field | Bits | Likely meaning |
|---|---|---|
| `F1SH`,`F1SL` | 8+8 | Fan 1 speed (RPM), high/low byte |
| `F1DC`,`F1CM` | 7+1 | Fan 1 duty cycle (0-100%) / control mode (0=auto,1=manual) |
| `F2DC`,`F2CM` | 7+1 | Fan 2 duty cycle / control mode |
| `SN1T`…`SN5T` | 8 each | Discrete thermal sensors 1–5 |
| `CPUT`,`PCHT` | 8+8 | CPU / PCH die temperature |
| `APL1`,`APL2`,`APL4` | 8 each | Adjustable Power Limit 1/2/4 (RAPL PL1/PL2/PL4 index or table selector — see `APTC` below, which is the value actually written from `PMSF`) |
| `DPMD` | 2 | "Dynamic Power Mode" — read by hotkey handlers `_QAA`/`_QBB` |
| `GC6S` | 1 | GPU "GC6" (deepest idle) state bit |
| `MGI0`-`MGIF`, `MGO0`-`MGOF`, `CCI0`-`CCI3`, `CTL0`-`CTL7` | — | **Not vendor-specific** — this is the standard **UCSI** (USB-C Connector System Interface) register block, mirrored 1:1 into a separate `\_SB.PC00.UBTC` (USB Type-C) device. Already has an upstream Linux driver (`drivers/usb/typec/ucsi/ucsi_acpi.c`). |

**Region B — `ECMA + 0x400`** (`ECXP`, where the mailbox lives):
| Field | Bits | Likely meaning |
|---|---|---|
| `BLLV`,`BLSC`,`XBKL`,`XBRL` | — | Display/keyboard backlight level + enable |
| `TURB` | 1 | Turbo-boost enable |
| `PL1L`,`PL2L`,`PL3L`,`PL4L` | 8 each | Power limits, **directly in the unit the EC expects** (simpler/more direct than `APL1/2/4` above) |
| `TCOS` | 8 | Thermal control set-point |
| `HBTN` | 8 | Hotkey button scan code |
| `OSDF` | 8 | On-screen-display flag (brightness/volume OSD trigger — referenced by `AMW0._Q53`) |
| `LDAT,HDAT,CMDL,CMDH,WFLG,RFLG,CFLG,DRDY,BFLG` | — | The mailbox protocol registers described in §2 |
| `BIF0`-`BIFC`,`BST0`-`BST3` | — | Battery info/status blocks (standard `_BIF`/`_BST` shadow) |
| `ACIN`,`BTIN` | 1 each | AC-present / battery-present |

`\_SB.INOU` (a synthetic `INOU0000` device, memory region `0xFE410000`
length `0x1000`) exposes **generic accessors that bypass the mailbox
entirely**:

- `ECRR(offset)` / `ECRW(offset, value)` — direct byte read/write into
  the EC memory window (i.e. you can read/write `F1DC`, `PL1L`, etc.
  directly, by numeric offset, without going through `WKBC`/`RKBC`).
- `MMRB`/`MMRD`/`MMWB`/`MMWD` — raw SystemMemory byte/dword read-write
  at an arbitrary physical address (not limited to the EC window).
- `PCRD`/`PCWD` — raw PCI config space read/write from a packed
  bus/dev/func/offset argument.
- `IORD`/`IOWD` — raw I/O port read/write.
- `RCMS`/`WCMS` — indexed access via ports `0x72`/`0x73` (CMOS extended
  bank, not Super-I/O).
- `GAMM(1/0)` — sets `\_SB.INOU.GATM` (Gaming Mode flag) then calls
  `EC0.PMSF()` to re-apply the power/turbo tables.
- `CTAF(1/0)` — same idea for a "Custom" mode flag (`CSTM`).
- `PWUP`/`PWCT`/`PWDB` — adjust an AC-adapter wattage/threshold object
  (`\_SB.NPCF`, fields `ACBT`/`AMAT`/`DBAC`) and notify the dGPU —
  this is adapter-wattage-based power budgeting, not charge-limiting
  in the "stop at 80%" sense.

`EC0.PMSF()` is the **central performance-mode dispatcher**: it reads
`INOU.CSTM`/`INOU.GATM`/`DPMD`/`GFID` (a GPU/SKU ID) and writes the
turbo power-table selector `APTC` and a boost-enable flag `APTN`, or
(for certain `GFID`/adapter values) an AC-adapter total-power-profile
value `\_SB.NPCF.ATPP` (see §4 — this literally selects the adapter
wattage class: `0x0258`=60.0 W, `0x02D0`=72.0 W, `0x0320`=80.0 W,
`0x0370`=88.0 W, `0x0398`=92.0 W, `0x03C0`=96.0 W, `0x0500`=128.0 W,
`0x0640`=160.0 W).

## 4. What changed between the 2025 and 2026 BIOS

The two images are ~99% identical at the ACPI level. Of 87 ACPI tables
per image, only these differ (everything else — including the WMI
tables — is byte-identical):

- **~30 `xh_*`/`Rtd3` tables** (Intel reference-code USB/RTD3 power
  tables, e.g. `xh_adlLP`, `xh_rps19`, `RplSBRvp`): routine refreshes
  from a newer Intel FSP/reference-code drop pulled into the 2026
  build. One concrete example: `xh_adlLP` renamed a Bluetooth radio
  call from a single `\_SB.BTRK(x)` to two calls `\_SB.SBTE(x)` /
  `\_SB.SBTI(x)`, and dropped a leftover debug `ADBG()` print. Cosmetic/
  upstream, not OEM-authored.
- **`OemNv2T`/`Opt2Tabl`**: differ but appear to be more Nvidia/Optimus
  reference-table churn — not inspected line-by-line (low priority
  given §1's finding that this path is all Nvidia boilerplate).
- **The DSDT itself — two real, OEM-authored changes:**
  1. **Gaming Mode's turbo-power-table guard was removed.** In the
     2025 BIOS, `EC0.PMSF()`'s Gaming-Mode branch skipped the
     `APTC`/`APTN` turbo tuning entirely when `PDIN == 0x17` or
     `PDIN == 0x20` (two chassis/SKU IDs sharing this firmware). In
     the 2026 BIOS that guard is gone — Gaming Mode now always sets
     `APTC`/`APTN`, for every `PDIN` value. If your hardware reports
     one of those `PDIN` codes, this is a real, user-visible behavior
     change from the update.
  2. **A new adapter-wattage class was added.** Two new EC bits,
     `MPRO` (1 bit) and `XYTS` (8 bits) at offsets `0xD4F`/`0xD7F`,
     feed a new branch in the `ATPP` (adapter total power profile)
     table: `PDIN==0x1B`, or `PDIN==0x07` with `MPRO==1`, now maps to
     `ATPP = 0x0398` (92.0 W) — i.e. recognition for a new/changed AC
     adapter SKU that didn't exist in the 2025 table.
  3. Four new buffer-copy cases were added inside `INOU.SMRW`
     (`BX25`/`BX28`/`BX48`/`BX68` variants) — these mirror existing
     `BX20`/`BX40`/`BX60` handling and look like added coverage for
     additional CPU stepping/voltage tables, not behavior changes to
     anything fan/RGB/keyboard related.

No fan, RGB, or keyboard-backlight logic changed between the two BIOS
versions.

## 5. Practical next steps for the control-center project

1. **Don't build against ACPI-WMI GUIDs** for fan/RGB/performance —
   there's nothing there. Build against the AML methods directly:
   `\_SB.PC00.AMW0.WMBC`, `\_SB.INOU.ECRR`/`ECRW`, `\_SB.PC00.LPCB.EC0.PMSF`.
2. The cleanest Linux path is the **`acpi_call` kernel module**
   (`https://github.com/nix-community/acpi_call`, or your distro's
   package) — it lets you invoke any AML method by path with
   arguments from userspace via `/proc/acpi/call`, e.g.:
   ```
   echo "\_SB.INOU.ECRR 0x460" > /proc/acpi/call   # read FFAN-region byte
   cat /proc/acpi/call
   ```
   This avoids writing a kernel module just to poke `0xFE410000` — the
   firmware already exposes exactly the read/write primitive you need
   through `INOU.ECRR`/`ECRW`/`MMRD`/`MMWD`.
3. **The actual fan-curve/RGB *logic* is not in this BIOS image.** The
   mailbox (`WKBC`/`RKBC`/`SCMD`) only defines how the AML *talks to*
   the embedded controller; what each `CMDL`/`CMDH` opcode *does* is
   decided by firmware running on the physical EC chip, which lives on
   its own flash/ROM and isn't part of the AMI SPI dump you gave me. To
   go further (recover the actual opcode table) you'd need to dump the
   EC chip's own firmware — same technique you already used for the
   BIOS chip (CH341A + appropriate clip), once you identify the EC
   chip part number on the board (check near the keyboard connector —
   commonly an ITE IT8987/ENE KB9xx family part on Tongfang barebones).
4. In the meantime, the fastest empirical approach: boot into the
   vendor's Windows control-center app, and while it's running, poll
   `\_SB.INOU.ECRR` across the two EC windows above (or use
   `RU/RWEverything` on Windows for the same job) while changing fan
   mode/RGB in the app, to reverse-map which offsets move. You now
   have the full offset map above as a starting dictionary, so this
   should be a matter of hours, not blind guessing.
5. `GFID` (referenced throughout as a GPU/SKU identifier) and `PDIN`
   (chassis/adapter identifier) are worth reading once at boot
   (`\_SB.INOU.ECRR` on their offsets, or just calling
   `\_SB.PC00.AMW0.OEMG`/`WMBC` the way the DSDT itself does) so your
   control center can tell which power table variant it's actually
   running under.

## Appendix: GUID quick reference

```
603E9613-25EF-4338-A3D0-C46177516DB7   NVIDIA EC backlight (upstream driver exists)
CA4982BF-C230-458E-B12F-6F16475F351B   NVIDIA Optimus GPU power state
A486D8F8-0BDA-471B-A72B-6042A6B5BEE0   NVIDIA Optimus certification string (static)
F6CB5C3C-9CAE-4EBD-B577-931EA32A2CC0   NVIDIA _ROM/_DSM passthrough (Optimus/MXM)
ABBC0F6A..72-8EA1-11D1-00A0-C90629100000   AMI reference WMI sample + OEM EC-mailbox dispatcher (real, see §2)
2BC49DEF-7B15-4F05-8BB7-EE37B9547C0B   Wi-Fi/RF test hook
1F13AB7F-6220-4210-8F8E-8BB5E71EE969   Wi-Fi/RF test hook
05901221-D566-11D1-B2F0-00A0C9062910   Standard WMI event control GUID (not vendor-specific)
```
