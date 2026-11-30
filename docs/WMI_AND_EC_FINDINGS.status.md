# Status of `WMI_AND_EC_FINDINGS.md`

**Source:** a third-party static analysis of a reverse-engineered BIOS binary
(not from testing on the real laptop). Supplied 2026-07-18. **Not yet
independently verified against real hardware** — read it as a lead, not a
source of truth. This project has already been burned once by trusting
detailed-sounding, unverified register claims — see the fact-check notes
in the original Python repo before trusting anything below at face value.

## What's corroborated by evidence we actually have

- Core architecture claim ("no dedicated fan/RGB WMI GUID; the real control
  surface is `\_SB.AMW0.WMBC`") is consistent with the one thing we've
  directly proven on hardware: Turbo/Balanced/Office writes via
  `\_SB.AMW0.WMBC 0 4 <data>` work. Not proof the rest of the document is
  accurate, but it's not contradicted either.

  > **Updated 2026-07-24 — those three writes are a *power-profile* switch, not
  > fan control.** All three carry `LDAT:HDAT = 0x51:0x07` and differ only in the
  > command byte (`0x00`/`0x10`/`0xA0`); they move CPU power limits and platform
  > tuning, and fans respond only via the profile's thermal curve. Separately,
  > the idea of encoding an address+value into `WMBC` to write EC memory was
  > **tested live and disproven** the same day. Full write-up:
  > `BIOS/bios extraction/EC_FAN_CONTROL.md` §0 and `EC_WMI_POWER_PROFILES.md`.

## What's NOT actionable yet, and why

- The Region A field table (`F1SH`/`F1SL`/`F1DC`/`F1CM` — fan speed/duty,
  exactly what we're hunting for in the ec-hal RPM investigation) lists
  field **names only, no concrete byte offsets**.
- The only two hard numeric offsets anywhere in the doc — `MPRO` at
  `0xD4F`, `XYTS` at `0xD7F` — are both **> 256**, meaning this document
  describes a physically-mapped region (claimed base `0xFE410000`, multiple
  KB) that is almost certainly **larger than** the 256-byte window exposed
  by `/sys/kernel/debug/ec/ec0/io` (`ec_sys`). Plausible hypothesis: the
  256-byte `ec_sys` window is a legacy-port-accessible mirror of just the
  *first* 256 bytes of that larger region — but that's a hypothesis, not
  confirmed. Either way, this document does not hand us a byte offset we
  can act on inside the window we actually read from in `ec-hal`.

## The one cheap, safe, falsifiable test worth running

> ⛔ **Do not run this without asking first (noted 2026-07-24).** `\_SB.INOU.ECRR` was
> since confirmed real in the DSDT (`BIOS/analysis_2026/acpi/DSDT.dsl:131254`) — which
> means this is **live EC access**, and the current standing rule is offline `.bin` only,
> live BIOS/EC never touched (`hardware.md` §2). The test below is still the right test
> and still read-only; it is just not one to run unilaterally any more — it needs a
> deliberate decision before execution.

```bash
echo "\_SB.INOU.ECRR 0x0" > /proc/acpi/call
cat /proc/acpi/call
```

Read-only, but see the rule note above. If this resolves to *any* buffer, the `INOU.ECRR`
method path is real and the document has at least some grounding in the
actual DSDT on this machine. If it errors (method not found / invalid
parameter), treat the rest of the document with a lot more suspicion.

## Bottom line

Don't change any code in `ec-hal` based on this document alone. Keep using
`ec_snapshot`/`ec_diff` against the real, already-proven-accessible
`ec_sys` window as the primary source of truth for the fan-RPM
investigation. Revisit this document if/when there's a reason to explore
the larger `0xFE410000` MMIO region specifically (e.g. real PL1L-PL4L
values, or the `GFID`/`PDIN` chassis-ID registers it describes) — via the
`ECRR`/`ECRW` test above, once that's confirmed real.
