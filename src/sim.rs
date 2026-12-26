// SPDX-License-Identifier: MIT
//! A simulated GPU for tests: records what was written, can refuse writes.

use std::sync::Mutex;

use ogm_capabilities::gpu_state;
use ogm_plugin_api::{PluginError, Result, Values};

use crate::gpu::{Current, Gpu, Limits, PowerRange};

#[derive(Debug, Default)]
pub struct SimState {
    pub power_limit: u32,
    pub core_offset: i32,
    pub memory_offset: i32,
    pub clock_limit: Option<u32>,
    /// `None`: the driver controls the fans.
    pub fans: Option<u32>,
    pub temperature: u32,
    /// Every write, in order, e.g. `power_limit=300`.
    pub log: Vec<String>,
    /// Refuse writes like NVML without root.
    pub deny: bool,
}

pub struct SimGpu {
    pub limits: Limits,
    pub state: Mutex<SimState>,
}

impl SimGpu {
    /// An RTX 3080 Ti-like card.
    pub fn new() -> Self {
        Self {
            limits: Limits {
                power: Some(PowerRange {
                    min: 100,
                    max: 400,
                    default: 350,
                }),
                core_offset: Some((-500, 1000)),
                memory_offset: Some((-1000, 3000)),
                clock_lock: Some((210, 2100)),
                fans: 2,
                fan_min: 30,
            },
            state: Mutex::new(SimState {
                power_limit: 350,
                temperature: 45,
                ..Default::default()
            }),
        }
    }

    pub fn st(&self) -> std::sync::MutexGuard<'_, SimState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, what: String, f: impl FnOnce(&mut SimState)) -> Result<()> {
        let mut st = self.st();
        if st.deny {
            return Err(PluginError::PermissionDenied(crate::gpu::permission_hint()));
        }
        st.log.push(what);
        f(&mut st);
        Ok(())
    }
}

impl Default for SimGpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Gpu for SimGpu {
    fn limits(&self) -> Limits {
        self.limits.clone()
    }

    fn current(&self) -> Result<Current> {
        let st = self.st();
        Ok(Current {
            power_limit: Some(st.power_limit),
            core_offset: Some(st.core_offset),
            memory_offset: Some(st.memory_offset),
        })
    }

    fn set_power_limit(&self, watts: u32) -> Result<()> {
        self.write(format!("power_limit={watts}"), |s| s.power_limit = watts)
    }

    fn set_core_offset(&self, mhz: i32) -> Result<()> {
        self.write(format!("core_offset={mhz}"), |s| s.core_offset = mhz)
    }

    fn set_memory_offset(&self, mhz: i32) -> Result<()> {
        self.write(format!("memory_offset={mhz}"), |s| s.memory_offset = mhz)
    }

    fn set_clock_limit(&self, max: Option<u32>) -> Result<()> {
        self.write(format!("clock_limit={max:?}"), |s| s.clock_limit = max)
    }

    fn set_fans(&self, speed: Option<u32>) -> Result<()> {
        self.write(format!("fans={speed:?}"), |s| s.fans = speed)
    }

    fn temperature(&self) -> Result<u32> {
        Ok(self.st().temperature)
    }

    fn monitor(&self) -> Result<Values> {
        let st = self.st();
        let mut v = Values::new();
        v.insert(gpu_state::TEMPERATURE.into(), st.temperature.into());
        v.insert(
            gpu_state::POWER_LIMIT.into(),
            f64::from(st.power_limit).into(),
        );
        Ok(v)
    }
}
