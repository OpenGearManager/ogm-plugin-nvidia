// SPDX-License-Identifier: MIT
//! What the plugin needs from a GPU, so the tuning logic can be tested without hardware.
//! [`NvmlGpu`] is the real implementation; [`crate::sim::SimGpu`] the simulator.

use std::sync::Arc;

use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor};
use nvml_wrapper::enums::device::GpuLockedClocksSetting;
use nvml_wrapper::error::NvmlError;
use ogm_capabilities::gpu_state;
use ogm_plugin_api::{PluginError, Result, Value, Values};

/// What a GPU supports, read once when it is opened. `None`: not supported.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    /// Power limit range and default, in watts.
    pub power: Option<PowerRange>,
    /// Allowed graphics clock offset (MHz) in P0.
    pub core_offset: Option<(i32, i32)>,
    /// Allowed memory clock offset (MHz) in P0.
    pub memory_offset: Option<(i32, i32)>,
    /// Lowest and highest graphics clock (MHz), for the clock limit.
    pub clock_lock: Option<(u32, u32)>,
    /// Number of fans (0: no fan control).
    pub fans: u32,
    /// Lowest fan speed the driver accepts, in percent.
    pub fan_min: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PowerRange {
    pub min: u32,
    pub max: u32,
    pub default: u32,
}

/// Tuning values as the hardware reports them now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Current {
    pub power_limit: Option<u32>,
    pub core_offset: Option<i32>,
    pub memory_offset: Option<i32>,
}

pub trait Gpu: Send + Sync {
    fn limits(&self) -> Limits;
    fn current(&self) -> Result<Current>;
    fn set_power_limit(&self, watts: u32) -> Result<()>;
    fn set_core_offset(&self, mhz: i32) -> Result<()>;
    fn set_memory_offset(&self, mhz: i32) -> Result<()>;
    /// Cap the graphics clock at `max` MHz; `None` removes the cap.
    fn set_clock_limit(&self, max: Option<u32>) -> Result<()>;
    /// Set every fan to `speed` percent; `None` gives control back to the driver.
    fn set_fans(&self, speed: Option<u32>) -> Result<()>;
    fn temperature(&self) -> Result<u32>;
    /// Monitoring values (`ogm.gpu.monitor` state keys). Unsupported ones are left out.
    fn monitor(&self) -> Result<Values>;
}

/// Error text for a missing permission, with what to do about it on this OS.
pub fn permission_hint() -> String {
    if cfg!(windows) {
        "GPU tuning needs administrator rights: run OGM as a service (`ogm service install`)".into()
    } else {
        "GPU tuning needs root: enable the NVIDIA helper \
         (`sudo systemctl enable --now ogm-nvidia-helper.socket`, then restart ogm)"
            .into()
    }
}

pub fn nvml_error(e: NvmlError) -> PluginError {
    match e {
        NvmlError::NoPermission => PluginError::PermissionDenied(permission_hint()),
        NvmlError::NotSupported => {
            PluginError::Unsupported("not supported by this GPU or driver".into())
        }
        NvmlError::FailedToLoadSymbol(s) => {
            PluginError::Unsupported(format!("the NVIDIA driver is too old ({s} missing)"))
        }
        NvmlError::GpuLost => PluginError::Disconnected,
        other => PluginError::Other(other.to_string()),
    }
}

/// A GPU reached through NVML.
pub struct NvmlGpu {
    nvml: Arc<Nvml>,
    uuid: String,
    limits: Limits,
}

impl NvmlGpu {
    pub fn open(nvml: Arc<Nvml>, uuid: String) -> Result<Self> {
        let limits = {
            let dev = nvml
                .device_by_uuid(uuid.as_str())
                .map_err(|e| PluginError::NotFound(e.to_string()))?;
            let power = match (
                dev.power_management_limit_constraints(),
                dev.power_management_limit_default(),
            ) {
                (Ok(c), Ok(d)) if c.max_limit > 0 => Some(PowerRange {
                    min: c.min_limit.div_ceil(1000),
                    max: c.max_limit / 1000,
                    default: d / 1000,
                }),
                _ => None,
            };
            let offset = |clock| {
                dev.clock_offset(clock, PerformanceState::Zero)
                    .ok()
                    .filter(|o| o.min_clock_offset_mhz < o.max_clock_offset_mhz)
                    .map(|o| (o.min_clock_offset_mhz, o.max_clock_offset_mhz))
            };
            let lowest = dev
                .supported_performance_states()
                .ok()
                .and_then(|states| states.last().copied())
                .and_then(|p| dev.min_max_clock_of_pstate(Clock::Graphics, p).ok())
                .map(|(min, _)| min);
            let clock_lock = match (lowest, dev.max_clock_info(Clock::Graphics)) {
                (Some(lo), Ok(hi)) if lo < hi => Some((lo, hi)),
                _ => None,
            };
            let fans = dev.num_fans().unwrap_or(0);
            let fan_min = dev.min_max_fan_speed().map(|(min, _)| min).unwrap_or(30);
            Limits {
                power,
                core_offset: offset(Clock::Graphics),
                memory_offset: offset(Clock::Memory),
                clock_lock,
                fans,
                fan_min,
            }
        };
        Ok(Self { nvml, uuid, limits })
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&mut nvml_wrapper::Device<'_>) -> std::result::Result<T, NvmlError>,
    ) -> Result<T> {
        let mut dev = self
            .nvml
            .device_by_uuid(self.uuid.as_str())
            .map_err(|_| PluginError::Disconnected)?;
        f(&mut dev).map_err(nvml_error)
    }
}

impl Gpu for NvmlGpu {
    fn limits(&self) -> Limits {
        self.limits.clone()
    }

    fn current(&self) -> Result<Current> {
        self.with(|d| {
            Ok(Current {
                power_limit: d.power_management_limit().ok().map(|mw| mw / 1000),
                core_offset: d
                    .clock_offset(Clock::Graphics, PerformanceState::Zero)
                    .ok()
                    .map(|o| o.clock_offset_mhz),
                memory_offset: d
                    .clock_offset(Clock::Memory, PerformanceState::Zero)
                    .ok()
                    .map(|o| o.clock_offset_mhz),
            })
        })
    }

    fn set_power_limit(&self, watts: u32) -> Result<()> {
        self.with(|d| d.set_power_management_limit(watts * 1000))
    }

    fn set_core_offset(&self, mhz: i32) -> Result<()> {
        self.with(|d| d.set_clock_offset(Clock::Graphics, PerformanceState::Zero, mhz))
    }

    fn set_memory_offset(&self, mhz: i32) -> Result<()> {
        self.with(|d| d.set_clock_offset(Clock::Memory, PerformanceState::Zero, mhz))
    }

    fn set_clock_limit(&self, max: Option<u32>) -> Result<()> {
        let lowest = self.limits.clock_lock.map(|(lo, _)| lo).unwrap_or(0);
        self.with(|d| match max {
            None => d.reset_gpu_locked_clocks(),
            Some(max) => d.set_gpu_locked_clocks(GpuLockedClocksSetting::Numeric {
                min_clock_mhz: lowest,
                max_clock_mhz: max.max(lowest),
            }),
        })
    }

    fn set_fans(&self, speed: Option<u32>) -> Result<()> {
        let fans = self.limits.fans;
        self.with(|d| {
            for i in 0..fans {
                match speed {
                    None => d.set_default_fan_speed(i)?,
                    Some(s) => d.set_fan_speed(i, s)?,
                }
            }
            Ok(())
        })
    }

    fn temperature(&self) -> Result<u32> {
        self.with(|d| d.temperature(TemperatureSensor::Gpu))
    }

    fn monitor(&self) -> Result<Values> {
        use gpu_state::*;
        let fans = self.limits.fans > 0;
        let driver = self.nvml.sys_driver_version().ok();
        self.with(|dev| {
            let mut s = Values::new();
            let mut put = |k: &str, v: Option<Value>| {
                if let Some(v) = v {
                    s.insert(k.to_owned(), v);
                }
            };
            put(
                TEMPERATURE,
                dev.temperature(TemperatureSensor::Gpu)
                    .ok()
                    .map(Value::from),
            );
            if let Ok(u) = dev.utilization_rates() {
                put(UTILIZATION, Some(u.gpu.into()));
                put(MEMORY_UTILIZATION, Some(u.memory.into()));
            }
            if let Ok(m) = dev.memory_info() {
                put(MEMORY_USED, Some((m.used / (1024 * 1024)).into()));
                put(MEMORY_TOTAL, Some((m.total / (1024 * 1024)).into()));
            }
            put(
                POWER_USAGE,
                dev.power_usage()
                    .ok()
                    .map(|mw| (f64::from(mw) / 1000.0).into()),
            );
            put(
                POWER_LIMIT,
                dev.enforced_power_limit()
                    .ok()
                    .map(|mw| (f64::from(mw) / 1000.0).into()),
            );
            put(
                CLOCK_GRAPHICS,
                dev.clock_info(Clock::Graphics).ok().map(Value::from),
            );
            put(
                CLOCK_MEMORY,
                dev.clock_info(Clock::Memory).ok().map(Value::from),
            );
            if fans {
                put(FAN_SPEED, dev.fan_speed(0).ok().map(Value::from));
            }
            put("driver_version", driver.clone().map(Value::from));
            Ok(s)
        })
    }
}
