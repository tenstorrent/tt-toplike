// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 Tenstorrent USA, Inc.

//! Host system backend — runs on any machine, no TT hardware required
//!
//! Maps the host's CPU sockets, logical cores, and RAM bandwidth proxies
//! into the same `TelemetryBackend` trait as the hardware backends.  Every
//! visualization (Starfield, Memory Castle, Memory Flow, Arcade) works
//! unchanged — they just describe your CPU instead of an AI accelerator.
//!
//! ## Field mapping
//!
//! | Telemetry field   | TT hardware meaning          | Host mapping                         |
//! |-------------------|------------------------------|--------------------------------------|
//! | `asic_temperature`| ASIC die temperature (°C)    | CPU package temperature (°C)         |
//! | `aiclk`           | Tensix clock frequency (MHz) | CPU max-frequency across all cores   |
//! | `power`           | Board power draw (W)         | CPU package power via RAPL (W)       |
//! | `current`         | Supply current (A)           | CPU utilisation (%) used as proxy    |
//! | `voltage`         | Supply voltage (V)           | Not available — `None`               |
//!
//! ## SMBUS / DDR channels
//!
//! The host backend synthesises DDR-channel strings from RAM stats so that
//! the Memory Flow visualisation has something to render.  Each "channel"
//! represents one NUMA node's memory bandwidth share.
//!
//! ## Device topology
//!
//! One `Device` is created per CPU socket.  If the sysinfo crate cannot
//! distinguish sockets it produces a single logical "CPU-0" device.
//! GPU devices via NVML/ROCm are not yet supported but can be added later.
//!
//! ## Usage
//!
//! ```bash
//! tt-toplike --backend host
//! tt-toplike --host          # shortcut flag
//! ```

use crate::backend::{BackendConfig, TelemetryBackend, UnitLoads};
use crate::error::{BackendError, BackendResult};
use crate::models::{Architecture, Device, SmbusTelemetry, Telemetry};
use chrono::Utc;
use std::collections::HashMap;
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};

// ── RAPL power via sysfs (Linux only) ────────────────────────────────────────
// On Linux, Intel and AMD CPUs expose package power through
// /sys/class/powercap/intel-rapl/intel-rapl:N/energy_uj.  We read successive
// samples and divide by the elapsed time to get watts.

#[cfg(target_os = "linux")]
fn rapl_energy_uj(socket: usize) -> Option<u64> {
    // Try both AMD and Intel RAPL paths.
    let paths = [
        format!(
            "/sys/class/powercap/intel-rapl/intel-rapl:{}/energy_uj",
            socket
        ),
        format!(
            "/sys/class/powercap/intel-rapl:{}:{}/energy_uj",
            socket, socket
        ),
    ];
    for path in &paths {
        // `energy_uj` is root-only on current kernels (a power side channel).
        // Once a path has refused us it will keep refusing, and each retry is
        // an audited denied open, so remember it and stop asking.
        if rapl_denied()
            .lock()
            .map(|d| d.contains(path))
            .unwrap_or(false)
        {
            continue;
        }
        match std::fs::read_to_string(path) {
            Ok(s) => {
                if let Ok(v) = s.trim().parse::<u64>() {
                    return Some(v);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if let Ok(mut d) = rapl_denied().lock() {
                    d.insert(path.clone());
                }
            }
            Err(_) => {}
        }
    }
    None
}

/// RAPL paths that returned `EACCES`; never read again this run.
#[cfg(target_os = "linux")]
fn rapl_denied() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static DENIED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    DENIED.get_or_init(Default::default)
}

#[cfg(not(target_os = "linux"))]
fn rapl_energy_uj(_socket: usize) -> Option<u64> {
    None
}

// ── CPU temperature via hwmon (Linux only) ────────────────────────────────────
// Look for a coretemp or k10temp hwmon entry that reports a "Package id N"
// or "Tdie" label — that is the socket-level temperature.

#[cfg(target_os = "linux")]
fn cpu_package_temp_c(socket: usize) -> Option<f32> {
    let hwmon_root = std::path::Path::new("/sys/class/hwmon");
    let entries = std::fs::read_dir(hwmon_root).ok()?;
    for entry in entries.flatten() {
        let base = entry.path();
        // Only coretemp and k10temp expose package temperatures. Skip (don't
        // abort the whole scan on) an hwmon node whose `name` is missing or
        // unreadable — a later node may still be the coretemp/k10temp we want.
        let name_path = base.join("name");
        let Ok(name) = std::fs::read_to_string(&name_path) else {
            continue;
        };
        let name = name.trim();
        if name != "coretemp" && name != "k10temp" && name != "zenpower" {
            continue;
        }
        // Walk tempN_label files looking for "Package id N" (Intel) or "Tdie"/"Tccd" (AMD)
        let label_target_intel = format!("Package id {}", socket);
        for n in 1..=64u32 {
            let label_path = base.join(format!("temp{}_label", n));
            if let Ok(label) = std::fs::read_to_string(&label_path) {
                let label = label.trim();
                let is_package = label == label_target_intel
                    || (socket == 0 && (label == "Tdie" || label == "Tccd1"));
                if is_package {
                    let input_path = base.join(format!("temp{}_input", n));
                    if let Ok(s) = std::fs::read_to_string(input_path) {
                        if let Ok(millideg) = s.trim().parse::<f32>() {
                            return Some(millideg / 1000.0);
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn cpu_package_temp_c(_socket: usize) -> Option<f32> {
    None
}

// ── HostBackend ───────────────────────────────────────────────────────────────

/// Telemetry backend that reads the host CPU/RAM using sysinfo + Linux sysfs.
///
/// Works on any machine — no Tenstorrent hardware needed.  All visualisations
/// (Starfield, Memory Castle, Memory Flow, Arcade) will describe your CPU
/// instead of an AI accelerator.
pub struct HostBackend {
    /// sysinfo system handle
    sys: System,

    /// Discovered host devices (one per socket)
    devices: Vec<Device>,

    /// Current telemetry per device index
    telemetry: HashMap<usize, Telemetry>,

    /// Synthesised SMBUS-like telemetry per device (carries DDR channel stubs)
    smbus: HashMap<usize, SmbusTelemetry>,

    /// Utilisation of each device's compute units (see
    /// `TelemetryBackend::unit_loads`): per logical core for a CPU socket,
    /// one number for the GPU and the neural engine.
    unit_loads: HashMap<usize, UnitLoads>,

    /// Samples taken so far, reported as every device's heartbeat. The
    /// heartbeat of a Tenstorrent chip is a counter that advances while the
    /// ARC firmware runs, and readers treat one that stops as a stalled chip
    /// (Saga drains a hero's health, Defrag stops its pulse). This backend
    /// used to report a constant 1, which those readers saw as stalled. It
    /// never reports 0: the TUI reads 0 as a dead chip.
    beats: u32,

    /// RAPL: previous energy samples (socket → microjoules)
    prev_rapl_uj: HashMap<usize, u64>,

    /// RAPL: timestamp of previous energy samples
    prev_rapl_time: std::time::Instant,

    /// Number of CPU sockets (1 if indeterminate)
    socket_count: usize,

    /// Total logical CPU core count
    core_count: usize,

    /// Index of the synthetic GPU device, if one was detected (macOS).
    #[cfg(target_os = "macos")]
    gpu_device_idx: Option<usize>,

    /// IOReport-based ANE power sampler (macOS), if available.
    #[cfg(target_os = "macos")]
    ane_sampler: Option<crate::backend::ane_macos::AneSampler>,

    /// Index of the synthetic ANE device, if added.
    #[cfg(target_os = "macos")]
    ane_device_idx: Option<usize>,

    /// Last time the accelerators (GPU/ANE) were sampled — throttles ioreg/IOReport.
    #[cfg(target_os = "macos")]
    last_accel_sample: std::time::Instant,

    #[allow(dead_code)]
    config: BackendConfig,
}

impl HostBackend {
    pub fn new() -> Self {
        Self::with_config(BackendConfig::default())
    }

    pub fn with_config(config: BackendConfig) -> Self {
        let sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything()),
        );
        HostBackend {
            sys,
            devices: Vec::new(),
            telemetry: HashMap::new(),
            smbus: HashMap::new(),
            unit_loads: HashMap::new(),
            beats: 1,
            prev_rapl_uj: HashMap::new(),
            prev_rapl_time: std::time::Instant::now(),
            socket_count: 1,
            core_count: 0,
            #[cfg(target_os = "macos")]
            gpu_device_idx: None,
            #[cfg(target_os = "macos")]
            ane_sampler: None,
            #[cfg(target_os = "macos")]
            ane_device_idx: None,
            #[cfg(target_os = "macos")]
            last_accel_sample: std::time::Instant::now(),
            config,
        }
    }

    // ── private helpers ────────────────────────────────────────────────────

    /// Guess socket count from CPU brand / physical IDs heuristic.
    ///
    /// sysinfo doesn't expose socket topology directly.  We default to 1
    /// socket and let callers override via the device list length.
    fn detect_socket_count(sys: &System) -> usize {
        // sysinfo 0.38 doesn't have a direct socket API — use 1 as safe default.
        // On a NUMA system you might want to expand this, but that's a future improvement.
        let _ = sys;
        1
    }

    /// Build a SmbusTelemetry that mimics DDR-channel fields from RAM stats.
    ///
    /// The Memory Flow visualisation reads `ddr_speed_mts` and per-channel
    /// health from SmbusTelemetry.  We synthesise plausible values from the
    /// host's total RAM so the vis has something to work with.
    fn make_smbus_from_ram(sys: &System, socket_idx: usize) -> SmbusTelemetry {
        let total_gib = sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
        // Each socket "owns" an equal share of total RAM
        let socket_gib = total_gib; // single-socket assumption
        let _ = socket_idx;

        // Synthesise a plausible DDR5 speed label (most modern CPUs are DDR5-5600)
        let ddr_speed = "5600".to_string();

        // Build channel status strings.  Wormhole has 8 channels; we'll
        // use 4 as a reasonable default for a CPU (matching Grayskull DDR count).
        let used_gib = sys.used_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
        let fill_pct = (used_gib / socket_gib * 100.0).min(100.0) as u32;
        let ch_status = format!("{}%", fill_pct);

        SmbusTelemetry {
            // Synthesised DDR fields
            ddr_speed: Some(ddr_speed),
            ddr_status: Some(ch_status),
            // Heartbeat — always alive on host
            arc0_health: Some("1".to_string()),
            // Leave everything else None — host doesn't have SMBUS
            ..SmbusTelemetry::default()
        }
    }

    /// Append a GPU device (macOS) if `ioreg` exposes an Apple GPU. Idempotent:
    /// only adds the device once; later calls just refresh its telemetry.
    #[cfg(target_os = "macos")]
    fn sample_gpu(&mut self) {
        let Some(s) = crate::backend::gpu_macos::sample() else {
            return;
        };

        // Map GPU cores into a near-square grid (same approach as CPU cores).
        let cores = s.core_count.max(1);
        let cols = (cores as f64).sqrt().ceil() as usize;
        let cols = cols.max(1);
        let rows = cores.div_ceil(cols).max(1);

        let idx = match self.gpu_device_idx {
            Some(i) => i,
            None => {
                let i = self.devices.len();
                self.devices.push(Device {
                    index: i,
                    board_type: "apple-gpu".to_string(),
                    bus_id: "gpu:0".to_string(),
                    architecture: Architecture::Unknown,
                    coords: "(gpu,0)".to_string(),
                    firmwares: None,
                    limits: None,
                    pcie_speed: None,
                    pcie_width: None,
                    grid_override: Some((rows, cols)),
                    channels_override: Some(4),
                });
                self.gpu_device_idx = Some(i);
                i
            }
        };

        // Telemetry: utilization → "current" proxy; GPU memory drives DDR bars.
        // Fill % is GPU-in-use against *total system (unified) memory* — the real
        // capacity on Apple Silicon — rather than against the dynamically-growing
        // "Alloc system memory", which made the bar read near-full regardless of
        // actual pressure. Falls back to the allocation if total is unavailable.
        // Measured: the core count and one utilisation figure for the whole GPU.
        self.unit_loads.insert(
            idx,
            UnitLoads {
                count: cores,
                overall: (s.util_pct / 100.0).clamp(0.0, 1.0),
                per_unit: None,
            },
        );
        let mem_total = self.sys.total_memory().max(s.mem_alloc_bytes).max(1);
        let fill_pct = ((s.mem_in_use_bytes as f64 / mem_total as f64) * 100.0)
            .min(100.0)
            .round() as u32;
        self.telemetry.insert(
            idx,
            Telemetry {
                voltage: None,
                current: Some(s.util_pct / 10.0), // 0..10 A-ish proxy from 0..100%
                power: None,                      // no-sudo ioreg can't read GPU power
                asic_temperature: None,
                aiclk: None,
                heartbeat: Some(self.beats),
                timestamp: Utc::now(),
                board_power: None,
            },
        );
        self.smbus.insert(
            idx,
            SmbusTelemetry {
                ddr_status: Some(format!("{fill_pct}%")),
                arc0_health: Some("1".to_string()),
                ..SmbusTelemetry::default()
            },
        );
    }

    /// Append/refresh an ANE device from IOReport power (macOS). No-op if the
    /// IOReport subscription wasn't available.
    #[cfg(target_os = "macos")]
    fn sample_ane(&mut self) {
        let Some(sampler) = self.ane_sampler.as_mut() else {
            return;
        };
        let Some(watts) = sampler.sample() else {
            return;
        };

        let idx = match self.ane_device_idx {
            Some(i) => i,
            None => {
                let i = self.devices.len();
                self.devices.push(Device {
                    index: i,
                    board_type: "apple-ane".to_string(),
                    bus_id: "ane:0".to_string(),
                    architecture: Architecture::Unknown,
                    coords: "(ane,0)".to_string(),
                    firmwares: None,
                    limits: None,
                    pcie_speed: None,
                    pcie_width: None,
                    // Apple's stated 16-core ANE → 4×4 (nominal, not from an API).
                    grid_override: Some((4, 4)),
                    channels_override: Some(1),
                });
                self.ane_device_idx = Some(i);
                i
            }
        };

        // Synthetic utilization from power vs a nominal ANE ceiling (~8 W) so the
        // viz animates; power carried through directly.
        const NOMINAL_ANE_MAX_W: f64 = 8.0;
        let util = ((watts / NOMINAL_ANE_MAX_W) * 100.0).clamp(0.0, 100.0) as f32;
        // 16 is Apple's stated core count, not a reading, and the utilisation
        // is power over the nominal ceiling above.
        self.unit_loads.insert(
            idx,
            UnitLoads {
                count: 16,
                overall: util / 100.0,
                per_unit: None,
            },
        );
        self.telemetry.insert(
            idx,
            Telemetry {
                voltage: None,
                current: Some(util / 10.0),
                power: Some(watts as f32),
                asic_temperature: None,
                aiclk: None,
                heartbeat: Some(self.beats),
                timestamp: Utc::now(),
                board_power: None,
            },
        );
        self.smbus.insert(
            idx,
            SmbusTelemetry {
                arc0_health: Some("1".to_string()),
                ..SmbusTelemetry::default()
            },
        );
    }

    /// Sample telemetry for one socket and update internal maps.
    fn sample_socket(&mut self, socket_idx: usize) {
        let cpus = self.sys.cpus();
        if cpus.is_empty() {
            return;
        }

        // Average CPU usage across all cores (proxy for "current" / load %)
        let core_count = cpus.len();
        let avg_usage: f32 = cpus.iter().map(|c| c.cpu_usage()).sum::<f32>() / core_count as f32;

        // Measured per logical core. With one socket (all this backend
        // detects) every core belongs to it.
        let per_core: Vec<f32> = cpus
            .iter()
            .map(|c| (c.cpu_usage() / 100.0).clamp(0.0, 1.0))
            .collect();
        let unit_loads = UnitLoads {
            count: core_count,
            overall: (avg_usage / 100.0).clamp(0.0, 1.0),
            per_unit: Some(per_core),
        };

        // Max frequency across all cores (proxy for "aiclk")
        let max_freq_mhz = cpus.iter().map(|c| c.frequency()).max().unwrap_or(0) as u32;

        // Temperature — try hwmon sysfs first, fall back to sysinfo component temp
        let temp_c = cpu_package_temp_c(socket_idx);

        // RAPL power
        let now = std::time::Instant::now();
        let power_w = rapl_energy_uj(socket_idx).and_then(|uj| {
            let prev = self.prev_rapl_uj.get(&socket_idx).copied();
            let dt = now.duration_since(self.prev_rapl_time).as_secs_f64();
            self.prev_rapl_uj.insert(socket_idx, uj);
            if let Some(prev_uj) = prev {
                if dt > 0.0 && uj >= prev_uj {
                    let delta_uj = uj - prev_uj;
                    Some((delta_uj as f64 / 1_000_000.0 / dt) as f32)
                } else {
                    None
                }
            } else {
                None
            }
        });
        self.prev_rapl_time = now;

        // RAM — expose as current proxy when RAPL not available
        let mem_used_gib = self.sys.used_memory() as f32 / (1024.0 * 1024.0 * 1024.0);
        let mem_total_gib = self.sys.total_memory() as f32 / (1024.0 * 1024.0 * 1024.0);
        // Use memory bandwidth proxy: load pct as amperes, total RAM as a scale
        let current_proxy = avg_usage / 100.0 * mem_total_gib;

        let telem = Telemetry {
            voltage: None,
            current: Some(if power_w.is_some() {
                // When we have real power, use usage% * max_freq as current proxy
                avg_usage / 100.0 * max_freq_mhz as f32 / 1000.0
            } else {
                current_proxy
            }),
            power: power_w.or_else(|| {
                // Rough TDP proxy from load: assume max 65W desktop / 15W laptop
                // Use 45W as a middle ground for unknown system
                Some(avg_usage / 100.0 * 45.0)
            }),
            asic_temperature: temp_c,
            aiclk: Some(max_freq_mhz),
            heartbeat: Some(self.beats),
            timestamp: Utc::now(),
            board_power: None,
        };

        self.telemetry.insert(socket_idx, telem);
        self.unit_loads.insert(socket_idx, unit_loads);

        let smbus = Self::make_smbus_from_ram(&self.sys, socket_idx);
        self.smbus.insert(socket_idx, smbus);

        let _ = mem_used_gib;
    }
}

impl TelemetryBackend for HostBackend {
    fn init(&mut self) -> BackendResult<()> {
        // Two refreshes with a small gap so sysinfo can compute meaningful CPU%.
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        std::thread::sleep(std::time::Duration::from_millis(150));
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();

        self.core_count = self.sys.cpus().len();
        self.socket_count = Self::detect_socket_count(&self.sys);

        if self.core_count == 0 {
            return Err(BackendError::Initialization(
                "sysinfo: no CPU cores found".to_string(),
            ));
        }

        // Build device list — one entry per socket
        let cpu_brand = self
            .sys
            .cpus()
            .first()
            .map(|c| c.brand().to_string())
            .unwrap_or_else(|| "CPU".to_string());

        // Map this socket's logical cores into a near-square star grid so the
        // Starfield visualization has one "core" per CPU thread to render
        // (Architecture::Unknown would otherwise yield a 0×0 grid → empty view).
        let cores_per_socket = (self.core_count / self.socket_count.max(1)).max(1);
        let grid_cols = (cores_per_socket as f64).sqrt().ceil() as usize;
        let grid_cols = grid_cols.max(1);
        let grid_rows = cores_per_socket.div_ceil(grid_cols).max(1);

        for sock in 0..self.socket_count {
            let device = Device {
                index: sock,
                // Use "cpu-N" as board_type so name() formats as "Unknown-N"
                // (Architecture::Unknown is the right category for host CPUs)
                board_type: format!("cpu-{}", sock),
                bus_id: format!("socket:{}", sock),
                architecture: Architecture::Unknown,
                coords: format!("({},0)", sock),
                firmwares: None,
                limits: None,
                pcie_speed: None,
                pcie_width: None,
                // CPU cores → star grid; 4 synthesised DDR channels (see
                // make_smbus_from_ram) so Memory Castle/Flow render channels.
                grid_override: Some((grid_rows, grid_cols)),
                channels_override: Some(4),
            };
            self.devices.push(device);
            log::info!(
                "HostBackend: socket {} — {} ({} logical cores)",
                sock,
                cpu_brand,
                self.core_count / self.socket_count
            );
        }

        // Seed RAPL baseline for first real power sample
        for sock in 0..self.socket_count {
            if let Some(uj) = rapl_energy_uj(sock) {
                self.prev_rapl_uj.insert(sock, uj);
            }
        }

        // Initial telemetry sample
        for sock in 0..self.socket_count {
            self.sample_socket(sock);
        }

        #[cfg(target_os = "macos")]
        {
            self.ane_sampler = crate::backend::ane_macos::AneSampler::new();
        }

        #[cfg(target_os = "macos")]
        self.sample_gpu();

        #[cfg(target_os = "macos")]
        self.sample_ane();

        Ok(())
    }

    fn update(&mut self) -> BackendResult<()> {
        // Advance the heartbeat, skipping 0 on wrap-around.
        self.beats = self.beats.checked_add(1).unwrap_or(1);
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();

        for sock in 0..self.socket_count {
            self.sample_socket(sock);
        }

        #[cfg(target_os = "macos")]
        if self.last_accel_sample.elapsed() >= std::time::Duration::from_secs(1) {
            self.sample_gpu();
            self.sample_ane();
            self.last_accel_sample = std::time::Instant::now();
        }
        Ok(())
    }

    fn devices(&self) -> &[Device] {
        &self.devices
    }

    fn telemetry(&self, device_idx: usize) -> Option<&Telemetry> {
        self.telemetry.get(&device_idx)
    }

    fn smbus_telemetry(&self, device_idx: usize) -> Option<&SmbusTelemetry> {
        self.smbus.get(&device_idx)
    }

    fn unit_loads(&self, device_idx: usize) -> Option<&UnitLoads> {
        self.unit_loads.get(&device_idx)
    }

    fn backend_info(&self) -> String {
        let brand = self
            .sys
            .cpus()
            .first()
            .map(|c| c.brand().to_string())
            .unwrap_or_else(|| "CPU".to_string());
        format!(
            "Host ({} — {} cores, {} sockets)",
            brand, self.core_count, self.socket_count
        )
    }
}

impl Default for HostBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_host_backend_init_and_update() {
        let mut backend = HostBackend::new();
        assert!(backend.init().is_ok());
        assert!(
            !backend.devices().is_empty(),
            "should discover at least one device"
        );

        let dev = &backend.devices()[0];
        assert_eq!(dev.architecture, Architecture::Unknown);
        assert!(dev.bus_id.starts_with("socket:"));

        assert!(backend.telemetry(0).is_some());

        let t = backend.telemetry(0).unwrap();
        // sysinfo reports per-core CPU frequency on Linux, but returns 0 on
        // macOS (notably Apple Silicon) — so only require a non-zero aiclk where
        // the OS actually exposes it. Elsewhere just require the field is present.
        #[cfg(target_os = "linux")]
        assert!(t.aiclk.unwrap_or(0) > 0, "CPU frequency should be non-zero");
        #[cfg(not(target_os = "linux"))]
        assert!(
            t.aiclk.is_some(),
            "aiclk should be populated (may be 0 where CPU frequency is unavailable)"
        );
        assert!(
            t.power.is_some(),
            "power (RAPL or proxy) should be available"
        );

        assert!(backend.update().is_ok());
    }

    #[test]
    fn test_host_device_has_renderable_geometry() {
        // The Host backend must give its CPU "device" a non-zero star grid and
        // channel count (via the overrides) so Starfield/Memory Castle render
        // something instead of an empty 0×0 Architecture::Unknown grid.
        let mut backend = HostBackend::new();
        backend.init().unwrap();
        let dev = &backend.devices()[0];

        let (rows, cols) = dev.tensix_grid();
        assert!(
            rows > 0 && cols > 0,
            "host grid must be non-empty (was {rows}x{cols}) so Starfield renders"
        );
        assert!(
            dev.memory_channels() >= 1,
            "host must report >=1 memory channel for the DDR visualizations"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_host_ane_device_is_well_formed_when_present() {
        let mut backend = HostBackend::new();
        backend.init().unwrap();
        if let Some(ane) = backend
            .devices()
            .iter()
            .find(|d| d.board_type == "apple-ane")
        {
            let (rows, cols) = ane.tensix_grid();
            assert!(rows > 0 && cols > 0);
            assert!(ane.memory_channels() >= 1);
            // Power may be 0 W when idle but the telemetry entry must exist.
            assert!(backend.telemetry(ane.index).is_some());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_host_adds_gpu_device_when_available() {
        let mut backend = HostBackend::new();
        backend.init().unwrap();
        // If this Mac exposes an Apple GPU (it does on Apple Silicon), there must
        // be a device whose board_type is "apple-gpu" with renderable geometry.
        if let Some(gpu) = backend
            .devices()
            .iter()
            .find(|d| d.board_type == "apple-gpu")
        {
            let (rows, cols) = gpu.tensix_grid();
            assert!(rows > 0 && cols > 0, "gpu grid must be non-empty");
            assert!(gpu.memory_channels() >= 1);
            assert!(
                backend.telemetry(gpu.index).is_some(),
                "gpu telemetry present"
            );
        }
    }

    #[test]
    fn the_host_heartbeat_advances_on_every_update_and_is_never_zero() {
        let mut backend = HostBackend::new();
        backend.init().unwrap();
        let first = backend.telemetry(0).unwrap().heartbeat.unwrap();
        assert_ne!(first, 0);
        backend.update().unwrap();
        let second = backend.telemetry(0).unwrap().heartbeat.unwrap();
        assert_ne!(
            second, first,
            "a constant heartbeat reads as a stalled device"
        );
        backend.beats = u32::MAX;
        backend.update().unwrap();
        assert_eq!(backend.telemetry(0).unwrap().heartbeat, Some(1));
    }

    #[test]
    fn host_reports_one_load_per_logical_core() {
        let mut backend = HostBackend::new();
        backend.init().unwrap();
        let cores = backend.sys.cpus().len();
        let u = backend
            .unit_loads(0)
            .expect("the CPU socket has unit loads");
        assert_eq!(u.count, cores);
        let per = u.per_unit.as_ref().expect("measured per core");
        assert_eq!(per.len(), cores);
        assert!(per.iter().all(|l| (0.0..=1.0).contains(l)), "{per:?}");
        assert!((0.0..=1.0).contains(&u.overall));
    }

    #[test]
    fn test_host_backend_info() {
        let mut backend = HostBackend::new();
        backend.init().unwrap();
        let info = backend.backend_info();
        assert!(
            info.starts_with("Host ("),
            "backend_info should start with 'Host (': {}",
            info
        );
    }
}
