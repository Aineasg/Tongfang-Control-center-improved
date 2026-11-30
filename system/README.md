# system/

Boot-time config, mirroring `/etc`. Nothing installs automatically — copy
what you want.

## `ec_sys module not loaded` after you already modprobe'd it?

The module is loaded. `/sys/kernel/debug` is root-only-traversable, so a
non-root process can't confirm `ec0/io` exists — and Rust's `Path::exists()`
reports "permission denied" as `false`. Fix the permissions (the service hands
the hardware files to an `hwctl` group, mode 0660):

```bash
sudo groupadd -r hwctl && sudo usermod -aG hwctl "$USER"   # then log out and back in
sudo cp system/systemd/control-center-hw-perms.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now control-center-hw-perms.service

ls -l /proc/acpi/call /sys/kernel/debug/ec/ec0/io   # both root:hwctl, rw-rw----
cargo run -p app-core --example status              # works without sudo now
```

## Full install

```bash
# Autoload the kernel modules at boot
sudo cp system/modules-load.d/control-center.conf /etc/modules-load.d/
sudo cp system/modprobe.d/ec_sys.conf /etc/modprobe.d/

# CRITICAL on this chassis — prevents a boot freeze (see file comments)
sudo cp system/modprobe.d/hid-ite8291r3-blacklist.conf /etc/modprobe.d/

# Non-root device + EC access
sudo install -m644 system/udev/70-control-center.rules /etc/udev/rules.d/
sudo cp system/systemd/control-center-hw-perms.service /etc/systemd/system/
sudo udevadm control --reload-rules && sudo udevadm trigger
sudo systemctl daemon-reload
sudo systemctl enable --now control-center-hw-perms.service

sudo reboot   # confirms the modprobe.d changes stick
```

**Already had `hw-perms` installed?** Re-copy and restart it — it now also
covers `intel-rapl` (PL1), and each core's `scaling_max_freq` and `online`
(battery-mode's frequency cap and core offlining):

```bash
sudo cp system/systemd/control-center-hw-perms.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl restart control-center-hw-perms.service
ls -l /sys/devices/system/cpu/cpu2/online   # should be -rw-rw---- root hwctl
```

## Optional: fan-safety watchdog

Reverts the fan to Intelligent if the EC is left in Custom mode while the
GUI isn't running — covers the `kill -9`/OOM cases an in-process fix can't.
One-shot binary on a timer, not a daemon; see
`crates/ec-hal/examples/fan_watchdog.rs`.

```bash
cargo build --release --example fan_watchdog -p ec-hal
# root runs it, so install a root-owned copy (never exec the user-writable build)
sudo install -m755 -o root -g root target/release/examples/fan_watchdog /usr/local/sbin/fan_watchdog

sudo cp system/systemd/control-center-fan-watchdog.service /etc/systemd/system/
sudo cp system/systemd/control-center-fan-watchdog.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now control-center-fan-watchdog.timer
```

## Optional: system power-profile sync

Mirrors the EC's active mode onto `power-profiles-daemon` (Office →
power-saver, Balanced → balanced, Turbo → performance). Reacts to the
chassis button, the GUI, and profiles picked in the desktop shell — those
it adopts rather than overrides. No notification of its own; the shell
already shows one.

On battery it also caps the CPU to 2.1GHz, takes most cores offline, drops
the panel to 60Hz, sets PCIe ASPM to `powersave` and shortens the audio
codec's idle timeout — all reverted on AC. Needs the `hw-perms` service
above for the root-owned sysfs files.

`crates/ec-hal/examples/power_profile_sync.rs` has the reasoning: why it
watches two EC registers, and why the button needs a kernel-log fallback on
some boots.

A `--user` service, so no `sudo` to install:

```bash
cargo build --release --example power_profile_sync -p ec-hal
install -Dm755 target/release/examples/power_profile_sync ~/.local/bin/power_profile_sync

mkdir -p ~/.config/systemd/user
cp system/systemd/control-center-power-profile-sync.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now control-center-power-profile-sync.service

journalctl --user -u control-center-power-profile-sync.service -f   # watch it live
```

Both services run an installed copy of the binary, so re-run the build and
`install` steps after pulling changes.

If the profile switch works but the 60Hz step doesn't, `hyprctl` can't reach
the compositor from the service. Check with `systemctl --user
show-environment | grep HYPRLAND_INSTANCE_SIGNATURE`; if missing, add to
`hyprland.conf`:

```
exec-once = dbus-update-activation-environment --systemd DISPLAY WAYLAND_DISPLAY XDG_CURRENT_DESKTOP HYPRLAND_INSTANCE_SIGNATURE
```

## Notes

- `70-control-center.rules` gives the keyboard, K552 and G502 to the logged-in
  user only (`uaccess`). It replaces the old `99-control-center.rules`, which
  made them world-writable; delete that file if you still have it.
- `hid-ite8291r3-blacklist.conf` is **critical** on this chassis (carried
  over from the original Python project's `INSTALL.md`) — install it even
  before building anything.
