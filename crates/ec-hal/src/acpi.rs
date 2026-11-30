//! Raw `/proc/acpi/call` transport.
//!
//! This is the single place that actually talks to the ACPI method
//! `\_SB.AMW0.WMBC`. Everything above this (register validation, fan/power
//! logic) lives in `lib.rs` and never touches a file descriptor directly.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::EcError;

pub const ACPI_CALL_PATH: &str = "/proc/acpi/call";

pub fn acpi_available() -> bool {
    Path::new(ACPI_CALL_PATH).exists()
}

/// Cross-process mutex around one ACPI transaction.
///
/// `/proc/acpi/call` is a single global write-then-read rendezvous point —
/// the `acpi_call` module has no notion of "sessions", so if two processes
/// (the GUI plus a manually-run `ec_snapshot`/`fan_watchdog`, or two GUI
/// instances) write around the same time, one process can read back the
/// *other's* reply and misparse it as its own register's value, or worse,
/// believe a write landed when it actually raced. In-process this was
/// already safe (everything funnels through the GUI's single hardware
/// thread — see `lib.rs` module docs), but that invariant only holds within
/// one process. This flock extends it across all of them, root included.
struct AcpiLock(std::fs::File);

fn acpi_lock_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("control-center-acpi.lock")
}

impl AcpiLock {
    fn acquire() -> std::io::Result<Self> {
        // Lock /proc/acpi/call itself: the root watchdog has no
        // XDG_RUNTIME_DIR, so a runtime-dir lock file split root and user
        // onto two different locks. open() of it has no side
        // effect; only read()/write() reach acpi_call. The lock file stays as
        // the fallback for a caller that can only reach the device via sudo.
        let file = match OpenOptions::new().read(true).open(ACPI_CALL_PATH) {
            Ok(f) => f,
            Err(_) => OpenOptions::new().create(true).write(true).truncate(false).open(acpi_lock_path())?,
        };
        // SAFETY: `fd` stays valid for the call — it's borrowed from `file`,
        // which outlives this call and is only dropped (closing the fd)
        // after `Drop::drop` below has already unlocked it.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(file))
    }
}

impl Drop for AcpiLock {
    fn drop(&mut self) {
        // SAFETY: same fd, still open (we hold `self.0`); unlocking a lock
        // this process holds is always valid and can't fail meaningfully.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Best-effort: a process/sandbox where neither `XDG_RUNTIME_DIR` nor `/tmp`
/// is writable is a config problem bigger than this lock, so we degrade to
/// "unserialized, same as before this feature existed" rather than break EC
/// access entirely over it.
fn acpi_lock() -> Option<AcpiLock> {
    match AcpiLock::acquire() {
        Ok(lock) => Some(lock),
        Err(e) => {
            log::warn!("Could not acquire cross-process ACPI lock ({e}); proceeding unserialized");
            None
        }
    }
}

/// Execute one ACPI call: write `\_SB.AMW0.WMBC 0 4 <data>`, then read back
/// the response buffer and decode it to an integer.
///
/// Mirrors `ECController._acpi_call`, including the sudo-tee/sudo-cat
/// fallback path for when `/proc/acpi/call` isn't world-writable (i.e. the
/// `acpi-call-perms.service` isn't installed/running yet). One deliberate
/// deviation from the Python: sudo runs with `-n` so it can never sit on an
/// interactive password prompt and wedge the hardware worker thread.
pub fn acpi_call(data: u64) -> Result<u64, EcError> {
    let raw = acpi_call_raw(&format!("\\_SB.AMW0.WMBC 0 4 {data}"))?;
    decode_wmbc_reply(&raw)
}

/// Decode `/proc/acpi/call`'s reply to a `WMBC 0 4` call.
pub fn decode_wmbc_reply(raw: &str) -> Result<u64, EcError> {
    let raw = raw.trim().trim_end_matches('\0');

    // acpi_call reports ACPI failures in-band; decoding them as 0 once made
    // every failed read look like a real zero. An empty reply is a successful
    // void method, so it must not count as failure.
    if raw.starts_with("Error") || raw.contains("AE_") {
        return Err(EcError::ParseResponse(format!("acpi_call returned {raw:?}")));
    }

    if raw.starts_with('{') {
        // RKBC/WKBC fill AC00 with 0xFE.. when the EC mailbox times out or is
        // busy; a real request always has byte 3 == 0 (DSDT, saved 2026 BIOS).
        let bytes = buffer_bytes(raw);
        if bytes.len() >= 4 && bytes[..4] == [0xFE; 4] {
            return Err(EcError::ParseResponse("EC mailbox timed out or busy (0xFE fill)".into()));
        }
        Ok(buffer_to_int(raw))
    } else {
        Ok(u64::from_str_radix(raw.trim_start_matches("0x"), 16).unwrap_or_else(|_| buffer_to_int(raw)))
    }
}

/// Invoke an arbitrary AML method by path and return the raw response text.
///
/// This is the un-decoded sibling of [`acpi_call`] — same transport (including
/// the sudo-tee/sudo-cat fallback), but the caller chooses the whole command
/// string and interprets the reply itself. Needed by callers that talk to
/// methods other than `WMBC`, e.g. `battery-hal`'s dGPU `_PS3` power-down.
///
/// `/proc/acpi/call` is a single global rendezvous point — one writer's
/// command must be read back before the next write, or replies interleave.
/// Every caller in this workspace funnels through here and runs on the GUI's
/// single worker thread, which is what keeps that safe.
pub fn acpi_call_raw(cmd: &str) -> Result<String, EcError> {
    if !acpi_available() {
        return Err(EcError::AcpiUnavailable);
    }

    // Held across the whole write-then-read transaction below, not just the
    // write — see `AcpiLock` docs. Dropped (unlocked) at the end of this
    // function scope either way.
    let _lock = acpi_lock();

    match write_direct(cmd) {
        Ok(()) => read_direct(),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            write_via_sudo(cmd)?;
            read_via_sudo()
        }
        Err(e) => Err(EcError::Io(e)),
    }
}

/// One `write()` for the whole line: `writeln!` on an unbuffered fd issues
/// two, and acpi_call executes each as a separate command.
fn write_cmd<W: Write>(w: &mut W, cmd: &str) -> std::io::Result<()> {
    w.write_all(format!("{cmd}\n").as_bytes())
}

fn write_direct(cmd: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new().write(true).open(ACPI_CALL_PATH)?;
    write_cmd(&mut f, cmd)
}

fn read_direct() -> Result<String, EcError> {
    let mut f = OpenOptions::new().read(true).open(ACPI_CALL_PATH).map_err(EcError::Io)?;
    let mut s = String::new();
    f.read_to_string(&mut s).map_err(EcError::Io)?;
    Ok(s)
}

// Both sudo helpers pass `-n` (never prompt). An interactive prompt here
// would block the hardware worker thread indefinitely — the same hazard
// `set_rapl_pl1` explicitly refuses in lib.rs — and with the GUI focused,
// nobody is watching the terminal the prompt went to. With cached
// credentials or a NOPASSWD rule this still works; otherwise it fails fast
// with a pointer to the permanent fix.

const SUDO_HINT: &str = "needs a cached sudo credential or NOPASSWD — install \
    system/systemd/control-center-hw-perms.service for permanent non-root access \
    (see system/README.md)";

fn write_via_sudo(cmd: &str) -> Result<(), EcError> {
    let status = Command::new("sudo")
        .arg("-n")
        .arg("tee")
        .arg(ACPI_CALL_PATH)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            // Dropping stdin before wait() sends EOF; one write keeps tee
            // from splitting the line into two acpi_call commands.
            if let Some(mut stdin) = child.stdin.take() {
                let _ = write_cmd(&mut stdin, cmd);
            }
            child.wait()
        })
        .map_err(EcError::Io)?;

    if !status.success() {
        return Err(EcError::SudoFailed(format!("tee /proc/acpi/call ({SUDO_HINT})")));
    }
    Ok(())
}

fn read_via_sudo() -> Result<String, EcError> {
    let output = Command::new("sudo")
        .arg("-n")
        .arg("cat")
        .arg(ACPI_CALL_PATH)
        .output()
        .map_err(EcError::Io)?;
    if !output.status.success() {
        return Err(EcError::SudoFailed(format!("cat /proc/acpi/call ({SUDO_HINT})")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn buffer_bytes(raw: &str) -> Vec<u8> {
    raw.replace(['{', '}'], "")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|p| u8::from_str_radix(p.trim_start_matches("0x"), 16).ok())
        .collect()
}

/// Parse an ACPI buffer response like `{0x51, 0x07, 0x00, 0x00, ...}`.
///
/// The register value is byte 0: RKBC stores the EC's reply in SA00/SA01
/// (AC00 bytes 0/1) and OEMG returns AC00, so byte 2 is only the request's
/// own byte 2, always 0 for a read (DSDT of the saved 2026 BIOS).
pub fn buffer_to_int(raw: &str) -> u64 {
    buffer_bytes(raw).first().copied().unwrap_or(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(first: [u8; 4]) -> String {
        let mut b = [0u8; 40];
        b[..4].copy_from_slice(&first);
        let s: Vec<String> = b.iter().map(|x| format!("0x{x:02x}")).collect();
        format!("{{{}}}", s.join(", "))
    }

    #[test]
    fn read_value_is_byte_zero() {
        // RKBC of 0x0751 returning 0xA0: SA00=CMDL, SA01=CMDH, byte 2 untouched.
        assert_eq!(decode_wmbc_reply(&reply([0xA0, 0x00, 0x00, 0x00])).unwrap(), 0xA0);
        assert_eq!(decode_wmbc_reply(&reply([0x01, 0x07, 0x00, 0x00])).unwrap(), 0x01);
    }

    #[test]
    fn mailbox_timeout_fill_is_an_error() {
        assert!(decode_wmbc_reply(&reply([0xFE; 4])).is_err());
        // 0xFE as a genuine register value is still a value.
        assert_eq!(decode_wmbc_reply(&reply([0xFE, 0xFE, 0x00, 0x00])).unwrap(), 0xFE);
    }

    #[test]
    fn in_band_error_is_an_error_and_void_is_ok() {
        assert!(decode_wmbc_reply("Error: AE_BAD_PARAMETER").is_err());
        assert_eq!(decode_wmbc_reply("0x55").unwrap(), 0x55);
    }

    struct CountingWriter {
        calls: usize,
        data: Vec<u8>,
    }
    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            self.data.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn command_is_one_write_syscall() {
        // acpi_call runs every write() as its own command; a separate "\n"
        // write ran "" and overwrote the reply with AE_BAD_PARAMETER.
        let mut w = CountingWriter { calls: 0, data: Vec::new() };
        write_cmd(&mut w, "\\_SB.AMW0.WMBC 0 4 1873").unwrap();
        assert_eq!(w.calls, 1);
        assert_eq!(w.data, b"\\_SB.AMW0.WMBC 0 4 1873\n");
    }
}
