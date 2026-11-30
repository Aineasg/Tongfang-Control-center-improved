//! NVIDIA GPU temperature reader.
//!
//! Ported from `core/gpu_reader.py`. Uses `nvml-wrapper` (direct NVML
//! bindings, no subprocess) as the primary source, falling back to shelling
//! out to `nvidia-smi` if NVML isn't available. Unlike the Python version
//! (which juggled `pynvml` vs a `nvidia-smi` subprocess with regex parsing),
//! the CSV output from `nvidia-smi` is parsed directly here — no regex needed.
//!
//! NOTE: nvml-wrapper's exact method names/signatures can shift a little
//! between versions (e.g. `Device::temperature` takes a `TemperatureSensor`
//! enum). This was written against the nvml-wrapper 0.10.x API from public
//! docs and builds clean against the version pinned in Cargo.lock.

use std::process::Command;

use app_config::settings::GpuTempSource;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::Nvml;

#[derive(Debug, Clone, Default)]
pub struct GpuInfo {
    pub temp: u32,
    pub utilization: u32,
    pub memory_used_mb: u64,
    pub memory_total_mb: u64,
    pub name: String,
}

pub struct GpuReader {
    nvml: Option<Nvml>,
    nvidia_smi_available: Option<bool>,
    source: GpuTempSource,
}

impl GpuReader {
    pub fn new(source: GpuTempSource) -> Self {
        let nvml = match source {
            GpuTempSource::Auto | GpuTempSource::Nvml => match Nvml::init() {
                Ok(n) => {
                    log::info!("NVML initialized successfully");
                    Some(n)
                }
                Err(e) => {
                    log::info!("NVML not available — will use nvidia-smi fallback: {e}");
                    None
                }
            },
            _ => None,
        };

        Self { nvml, nvidia_smi_available: None, source }
    }

    fn check_nvidia_smi(&mut self) -> bool {
        if let Some(v) = self.nvidia_smi_available {
            return v;
        }
        let available = which("nvidia-smi");
        self.nvidia_smi_available = Some(available);
        available
    }

    /// Return GPU temperature in °C, or 0 if unavailable.
    pub fn get_gpu_temp(&mut self) -> u32 {
        if matches!(self.source, GpuTempSource::None) {
            return 0;
        }

        if let Some(nvml) = &self.nvml {
            if let Ok(device) = nvml.device_by_index(0) {
                if let Ok(t) = device.temperature(TemperatureSensor::Gpu) {
                    return t;
                }
            }
            log::debug!("NVML temperature read failed, falling back to nvidia-smi");
        }

        if matches!(self.source, GpuTempSource::Nvml) {
            return 0; // User explicitly disabled the fallback.
        }

        if nvidia_gpu_runtime_suspended() {
            return 0; // Don't wake a sleeping dGPU just to read its temperature.
        }
        if self.check_nvidia_smi() {
            if let Some(row) = nvidia_smi_query(&["temperature.gpu"]) {
                if let Some(v) = row.first().and_then(|s| s.parse::<u32>().ok()) {
                    return v;
                }
            }
        }

        0
    }

    /// Return temp / utilization / memory / name in one call.
    pub fn get_gpu_info(&mut self) -> GpuInfo {
        let mut info = GpuInfo { name: "Unknown".to_string(), ..Default::default() };

        if let Some(nvml) = &self.nvml {
            if let Ok(device) = nvml.device_by_index(0) {
                let temp = device.temperature(TemperatureSensor::Gpu).unwrap_or(0);
                let name = device.name().unwrap_or_else(|_| "Unknown".to_string());
                let util = device.utilization_rates().ok();
                let mem = device.memory_info().ok();

                info.temp = temp;
                info.name = name;
                if let Some(u) = util {
                    info.utilization = u.gpu;
                }
                if let Some(m) = mem {
                    info.memory_used_mb = m.used / (1024 * 1024);
                    info.memory_total_mb = m.total / (1024 * 1024);
                }
                return info;
            }
        }

        if nvidia_gpu_runtime_suspended() {
            return info; // "Unknown" — the GUI already renders that as "dGPU off".
        }
        if self.check_nvidia_smi() {
            if let Some(row) =
                nvidia_smi_query(&["temperature.gpu", "utilization.gpu", "memory.used", "memory.total", "name"])
            {
                if row.len() >= 5 {
                    info.temp = row[0].parse().unwrap_or(0);
                    info.utilization = row[1].parse().unwrap_or(0);
                    info.memory_used_mb = row[2].parse().unwrap_or(0);
                    info.memory_total_mb = row[3].parse().unwrap_or(0);
                    info.name = row[4].clone();
                }
            }
        }

        info
    }
}

/// True when an NVIDIA display-class PCI device is runtime-suspended.
///
/// Spawning `nvidia-smi` resumes a runtime-suspended GPU, so the subprocess
/// fallback (which is the path in use precisely when the dGPU is off and NVML
/// is unavailable) would otherwise wake the card once per poll — undoing the
/// battery optimizer's dGPU power-down. Read-only sysfs check, no driver
/// interaction. Returns `false` when the state can't be determined, which
/// keeps the previous behaviour.
fn nvidia_gpu_runtime_suspended() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") else { return false };
    for entry in entries.flatten() {
        let dir = entry.path();
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        if read("vendor").trim() != "0x10de" {
            continue;
        }
        // PCI class 0x03xxxx = display controller.
        if !read("class").trim().starts_with("0x03") {
            continue;
        }
        return read("power/runtime_status").trim() == "suspended";
    }
    false
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file())
        })
        .unwrap_or(false)
}

/// Run `nvidia-smi --query-gpu=<fields> --format=csv,noheader,nounits` and
/// return the first CSV row, split into trimmed fields.
fn nvidia_smi_query(fields: &[&str]) -> Option<Vec<String>> {
    let query = format!("--query-gpu={}", fields.join(","));
    let output = Command::new("nvidia-smi")
        .arg(query)
        .arg("--format=csv,noheader,nounits")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first_line = text.lines().next()?;
    Some(first_line.split(',').map(|s| s.trim().to_string()).collect())
}
