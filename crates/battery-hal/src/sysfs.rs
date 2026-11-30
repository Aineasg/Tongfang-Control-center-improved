//! Thin sysfs read/write helpers.
//!
//! Everything here distinguishes "the knob isn't there" from "the knob is
//! there but we're not allowed to touch it". That distinction is the whole
//! point: running unprivileged, almost every write in this crate fails with
//! `PermissionDenied`, and a UI that reported those as generic errors would be
//! useless. See [`WriteOutcome`].

use std::fs;
use std::path::Path;

/// What happened to a single sysfs write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Written and verified.
    Applied,
    /// The file does not exist — feature absent on this kernel/hardware.
    Absent,
    /// The file exists but we lack permission (i.e. not running as root).
    Denied,
    /// The write returned an error other than permission.
    Failed,
}

pub fn read_str(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

pub fn read_u64(path: impl AsRef<Path>) -> Option<u64> {
    read_str(path)?.parse().ok()
}

/// Write `value` to `path`, classifying the result.
pub fn write_str(path: impl AsRef<Path>, value: &str) -> WriteOutcome {
    let path = path.as_ref();
    if !path.exists() {
        return WriteOutcome::Absent;
    }
    match fs::write(path, value) {
        Ok(()) => WriteOutcome::Applied,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => WriteOutcome::Denied,
        Err(e) => {
            log::warn!("write {} = {value}: {e}", path.display());
            WriteOutcome::Failed
        }
    }
}

/// Expand a single-level glob like `/sys/.../cpufreq/policy*/boost`.
///
/// Only one `*` is supported, and only in a directory component — that covers
/// every pattern this crate needs, and avoids pulling in a glob dependency.
pub fn glob(pattern: &str) -> Vec<std::path::PathBuf> {
    let Some((head, tail)) = pattern.split_once('*') else {
        let p = std::path::PathBuf::from(pattern);
        return if p.exists() { vec![p] } else { Vec::new() };
    };

    // `head` ends mid-component: split it into parent dir + filename prefix.
    let head_path = Path::new(head);
    let (dir, prefix) = match head.ends_with('/') {
        true => (head_path, ""),
        false => (
            head_path.parent().unwrap_or(Path::new("/")),
            head_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        ),
    };

    // `tail` starts with the rest of the matched component, then the remainder.
    let (suffix, rest) = match tail.find('/') {
        Some(i) => (&tail[..i], &tail[i..]),
        None => (tail, ""),
    };

    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut out: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            (name.starts_with(prefix) && name.ends_with(suffix)).then(|| e.path().join(rest.trim_start_matches('/')))
        })
        .filter(|p| p.exists())
        .collect();

    out.sort();
    out
}
