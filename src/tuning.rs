// SPDX-License-Identifier: MIT
//! Tuning values with probation: what is applied (`current`), what the user last confirmed
//! (`confirmed`), and whether a change is waiting for confirmation (`pending`).
//!
//! `tuning.json` in the device's data directory keeps `confirmed` and `pending` across
//! restarts. `pending` is written *before* unconfirmed values reach the hardware, so if the
//! system freezes, the next start sees it, restores the confirmed values and refuses the
//! unconfirmed ones once (the core re-applies them from the config file on connect).

use std::path::{Path, PathBuf};

use ogm_plugin_api::{ApplyFailure, PluginError, Result, Value, Values};
use serde::{Deserialize, Serialize};

use crate::gpu::{Gpu, Limits};
use crate::{CORE_OFFSET, MAX_CORE_CLOCK, MEMORY_OFFSET, POWER_LIMIT};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    confirmed: Values,
    #[serde(default)]
    pending: bool,
}

pub struct Tuning {
    file: Option<PathBuf>,
    confirmed: Values,
    current: Values,
    pending: bool,
    /// The last run ended during probation: refuse the next unconfirmed change once.
    distrust: bool,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub applied: Vec<String>,
    pub failed: Vec<ApplyFailure>,
    /// Values put back instead of the requested ones (to report as settings changes).
    pub restored: Values,
}

/// Write one tuning value to the hardware.
fn write(gpu: &dyn Gpu, limits: &Limits, key: &str, v: &Value) -> Result<()> {
    let bad = || PluginError::Other(format!("bad value for {key}"));
    match key {
        POWER_LIMIT => {
            let p = limits.power.ok_or_else(|| unsupported(key))?;
            let w = v.as_u64().ok_or_else(bad)? as u32;
            gpu.set_power_limit(w.clamp(p.min, p.max))
        }
        CORE_OFFSET => {
            let (lo, hi) = limits.core_offset.ok_or_else(|| unsupported(key))?;
            let mhz = v.as_i64().ok_or_else(bad)?;
            gpu.set_core_offset(mhz.clamp(i64::from(lo), i64::from(hi)) as i32)
        }
        MEMORY_OFFSET => {
            let (lo, hi) = limits.memory_offset.ok_or_else(|| unsupported(key))?;
            let mhz = v.as_i64().ok_or_else(bad)?;
            gpu.set_memory_offset(mhz.clamp(i64::from(lo), i64::from(hi)) as i32)
        }
        MAX_CORE_CLOCK => {
            let (_, hi) = limits.clock_lock.ok_or_else(|| unsupported(key))?;
            match v.as_u64().ok_or_else(bad)? {
                0 => gpu.set_clock_limit(None),
                mhz => gpu.set_clock_limit(Some((mhz as u32).min(hi))),
            }
        }
        _ => Err(PluginError::Other(format!("unknown setting {key}"))),
    }
}

fn unsupported(key: &str) -> PluginError {
    PluginError::Unsupported(format!("{key} is not supported by this GPU"))
}

/// Driver defaults for every supported key.
fn defaults(limits: &Limits) -> Values {
    let mut v = Values::new();
    if let Some(p) = limits.power {
        v.insert(POWER_LIMIT.into(), p.default.into());
    }
    if limits.core_offset.is_some() {
        v.insert(CORE_OFFSET.into(), 0.into());
    }
    if limits.memory_offset.is_some() {
        v.insert(MEMORY_OFFSET.into(), 0.into());
    }
    if limits.clock_lock.is_some() {
        v.insert(MAX_CORE_CLOCK.into(), 0.into());
    }
    v
}

impl Tuning {
    pub fn empty() -> Self {
        Self {
            file: None,
            confirmed: Values::new(),
            current: Values::new(),
            pending: false,
            distrust: false,
        }
    }

    /// Read the hardware and `tuning.json`. Returns `true` if the last run ended during
    /// probation and the confirmed values were restored.
    pub fn load(gpu: &dyn Gpu, limits: &Limits, dir: Option<&Path>) -> (Self, bool) {
        // What the hardware has now; values it cannot report fall back to the defaults.
        let mut baseline = defaults(limits);
        if let Ok(c) = gpu.current() {
            let mut put = |k: &str, v: Option<Value>| {
                if let (Some(v), Some(slot)) = (v, baseline.get_mut(k)) {
                    *slot = v;
                }
            };
            put(POWER_LIMIT, c.power_limit.map(Value::from));
            put(CORE_OFFSET, c.core_offset.map(Value::from));
            put(MEMORY_OFFSET, c.memory_offset.map(Value::from));
        }
        let file = dir.map(|d| d.join("tuning.json"));
        let saved: Option<Saved> = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|s| serde_json::from_str(&s).ok());
        let mut t = Self {
            file,
            confirmed: baseline.clone(),
            current: baseline,
            pending: false,
            distrust: false,
        };
        let Some(saved) = saved else {
            return (t, false);
        };
        for (k, v) in saved.confirmed {
            if let Some(slot) = t.confirmed.get_mut(&k) {
                *slot = v;
            }
        }
        if !saved.pending {
            return (t, false);
        }
        t.distrust = true;
        t.restore(gpu, limits);
        t.save();
        (t, true)
    }

    pub fn pending(&self) -> bool {
        self.pending
    }

    pub fn current(&self) -> &Values {
        &self.current
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        let saved = Saved {
            confirmed: self.confirmed.clone(),
            pending: self.pending,
        };
        let tmp = file.with_extension("json.tmp");
        let res = serde_json::to_vec_pretty(&saved)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(e) = res {
            tracing::warn!("saving {}: {e}", file.display());
        }
    }

    fn is_confirmed(&self, values: &Values) -> bool {
        self.confirmed.iter().all(|(k, v)| values.get(k) == Some(v))
    }

    /// Write `confirmed` where `current` differs. Returns what was put back.
    fn restore(&mut self, gpu: &dyn Gpu, limits: &Limits) -> Values {
        let mut restored = Values::new();
        for (k, v) in self.confirmed.clone() {
            if self.current.get(&k) == Some(&v) {
                continue;
            }
            match write(gpu, limits, &k, &v) {
                Ok(()) => {
                    self.current.insert(k.clone(), v.clone());
                    restored.insert(k, v);
                }
                Err(e) => tracing::warn!("restoring {k}: {e}"),
            }
        }
        self.pending = false;
        restored
    }

    pub fn apply(&mut self, gpu: &dyn Gpu, limits: &Limits, changes: &Values) -> Outcome {
        let mut out = Outcome::default();
        let mut target = self.current.clone();
        target.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
        let distrust = std::mem::take(&mut self.distrust);
        if distrust && !self.is_confirmed(&target) {
            self.restore(gpu, limits);
            self.save();
            for k in changes.keys() {
                out.failed.push(ApplyFailure {
                    path: k.clone(),
                    reason: "not applied: this tuning was never confirmed and the system \
                             stopped while it was active; the last confirmed tuning is in use"
                        .into(),
                });
                if let Some(v) = self.current.get(k) {
                    out.restored.insert(k.clone(), v.clone());
                }
            }
            return out;
        }
        if !self.is_confirmed(&target) {
            // Mark before touching the hardware: a freeze now must not stick.
            self.pending = true;
            self.save();
        }
        // Lower risk first: clock limit and offsets before a higher power limit.
        let mut keys: Vec<&String> = changes.keys().collect();
        keys.sort_by_key(|k| k.as_str() == POWER_LIMIT);
        for k in keys {
            let v = &changes[k];
            match write(gpu, limits, k, v) {
                Ok(()) => {
                    self.current.insert(k.clone(), v.clone());
                    out.applied.push(k.clone());
                }
                Err(e) => out.failed.push(ApplyFailure {
                    path: k.clone(),
                    reason: e.to_string(),
                }),
            }
        }
        let pending = !self.is_confirmed(&self.current);
        if pending != self.pending {
            self.pending = pending;
            self.save();
        }
        out
    }

    pub fn confirm(&mut self) -> Result<()> {
        self.confirmed = self.current.clone();
        self.pending = false;
        self.save();
        Ok(())
    }

    /// Back to the confirmed values. Returns the keys that changed.
    pub fn revert(&mut self, gpu: &dyn Gpu, limits: &Limits) -> Values {
        let restored = self.restore(gpu, limits);
        self.save();
        restored
    }

    /// Driver defaults, confirmed. Returns all values and the first error.
    pub fn reset(&mut self, gpu: &dyn Gpu, limits: &Limits) -> (Values, Option<PluginError>) {
        let mut error = None;
        for (k, v) in defaults(limits) {
            match write(gpu, limits, &k, &v) {
                Ok(()) => {
                    self.current.insert(k, v);
                }
                Err(e) => {
                    error.get_or_insert(e);
                }
            }
        }
        self.confirmed = self.current.clone();
        self.pending = false;
        self.save();
        (self.current.clone(), error)
    }
}
