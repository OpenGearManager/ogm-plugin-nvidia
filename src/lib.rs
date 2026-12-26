// SPDX-License-Identifier: MIT
//! NVIDIA GPUs through NVML (`libnvidia-ml`, loaded at runtime).
//!
//! - Monitoring (`ogm.gpu.monitor`): temperature, load, memory, power, clocks, fan speed.
//! - Tuning (`ogm.gpu.tuning`): power limit, graphics/memory clock offsets, graphics clock
//!   limit. A tuning change that differs from the last confirmed one is on probation: it is
//!   reverted after [`CONFIRM_SECONDS`] unless the `confirm_tuning` action is invoked. If the
//!   system goes down during probation, the next start restores the last confirmed values
//!   instead of re-applying the unconfirmed ones.
//! - Fan control (`ogm.fan_control`): driver default, fixed speed or a curve that this
//!   plugin follows every [`FAN_INTERVAL`]. Closing the device gives the fans back to the
//!   driver.
//!
//! Writing needs root (Linux: run as root or through `ogm-nvidia-helper`) or
//! administrator rights (Windows: the OGM service). Works on X11 and Wayland.
//! References: NVML API docs, LACT (MIT). See docs/protocols/nvidia-nvml.md.

pub mod fan;
pub mod gpu;
pub mod sim;
mod tuning;

use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use nvml_wrapper::Nvml;
use ogm_capabilities::{fan_modes, gpu_state, ids};
use ogm_plugin_api::schema::{
    Action, Axis, CapabilityRef, Cond, DeviceClass, Field, Group, Kind, Setting, Unit,
};
use ogm_plugin_api::{
    API_VERSION, ApplyFailure, ApplyReport, ConfirmRequest, Connection, Device, DeviceContext,
    DeviceDescriptor, DeviceId, DeviceInfo, Platform, Plugin, PluginContext, PluginError,
    PluginManifest, Result, Value, Values, async_trait,
};

pub use gpu::{Gpu, Limits, NvmlGpu};
use tuning::Tuning;

pub const PLUGIN_ID: &str = "nvidia";
/// How long a tuning change waits for confirmation before it is reverted.
pub const CONFIRM_SECONDS: u32 = 20;
/// How often the fan curve is evaluated.
pub const FAN_INTERVAL: Duration = Duration::from_secs(2);

pub const POWER_LIMIT: &str = "tuning.power_limit";
pub const CORE_OFFSET: &str = "tuning.core_offset";
pub const MEMORY_OFFSET: &str = "tuning.memory_offset";
pub const MAX_CORE_CLOCK: &str = "tuning.max_core_clock";
pub const FAN_MODE: &str = "fan.mode";
pub const FAN_SPEED: &str = "fan.speed";
pub const FAN_CURVE: &str = "fan.curve";
/// State: seconds until an unconfirmed tuning change is reverted (0: none pending).
pub const REVERT_IN: &str = "tuning_revert_in";

/// Whether this process runs as root (Linux).
#[cfg(target_os = "linux")]
pub fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    // /proc/self belongs to the effective user of the process.
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

pub struct NvidiaPlugin {
    nvml: Mutex<Option<Arc<Nvml>>>,
    init_failed_logged: Mutex<bool>,
}

impl NvidiaPlugin {
    pub fn new() -> Self {
        Self {
            nvml: Mutex::new(None),
            init_failed_logged: Mutex::new(false),
        }
    }

    fn nvml(&self) -> Option<Arc<Nvml>> {
        let mut guard = lock(&self.nvml);
        if let Some(n) = guard.as_ref() {
            return Some(n.clone());
        }
        match Nvml::init() {
            Ok(n) => {
                let n = Arc::new(n);
                *guard = Some(n.clone());
                Some(n)
            }
            Err(e) => {
                let mut logged = lock(&self.init_failed_logged);
                if !*logged {
                    tracing::debug!("NVML not available ({e}); no NVIDIA GPUs");
                    *logged = true;
                }
                None
            }
        }
    }
}

impl Default for NvidiaPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// Socket of `ogm-nvidia-helper`, which serves this plugin as root (Linux, systemd socket
/// activation).
pub const HELPER_SOCKET: &str = "/run/ogm/nvidia-helper.sock";

// The plugin library's entry point (docs/PLUGINS.md of ogm-sdk). The library forwards to the root
// helper when it can (see `route`).
ogm_plugin_sdk::export_plugin!(
    NvidiaPlugin::new().manifest(),
    |_: ogm_plugin_api::PluginInit| Ok::<_, PluginError>(NvidiaPlugin::new()),
    proxy = route,
);

/// Where the library's plugin runs: in `ogm-nvidia-helper` when this process is not root and
/// the helper's socket exists (Linux), so tuning works; else here, where monitoring works and
/// tuning needs the process to be root (or the Windows service). If the helper cannot be
/// reached, the SDK runs the plugin here after all.
fn route() -> Option<ogm_plugin_sdk::proxy::Proxy> {
    #[cfg(target_os = "linux")]
    if !is_root() && std::path::Path::new(HELPER_SOCKET).exists() {
        return Some(ogm_plugin_sdk::proxy::Proxy::socket(HELPER_SOCKET));
    }
    None
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn slug(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    s.split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Descriptor of a GPU with the given limits.
pub fn descriptor(limits: &Limits) -> DeviceDescriptor {
    use gpu_state::*;
    let pct = || Kind::int_with(0, 100, 1, Some(Unit::Percent));
    let mib = || Kind::int_with(0, i64::from(u32::MAX), 1, Some(Unit::Mib));
    let watt = || Kind::float(0.0, 10_000.0, Some(Unit::Watt));
    let mhz = || Kind::int_with(0, 100_000, 1, Some(Unit::Mhz));
    let mut state = vec![
        Field::new(
            TEMPERATURE,
            "Temperature",
            Kind::int_with(0, 200, 1, Some(Unit::Celsius)),
        ),
        Field::new(UTILIZATION, "GPU load", pct()),
        Field::new(MEMORY_UTILIZATION, "Memory controller load", pct()),
        Field::new(MEMORY_USED, "Memory used", mib()),
        Field::new(MEMORY_TOTAL, "Memory total", mib()),
        Field::new(POWER_USAGE, "Power draw", watt()),
        Field::new(POWER_LIMIT, "Power limit", watt()),
        Field::new(CLOCK_GRAPHICS, "Graphics clock", mhz()),
        Field::new(CLOCK_MEMORY, "Memory clock", mhz()),
        Field::new("driver_version", "Driver version", Kind::string()),
    ];
    if limits.fans > 0 {
        state.push(Field::new(FAN_SPEED, "Fan speed", pct()));
    }
    let mut groups = Vec::new();
    let mut actions = Vec::new();
    let mut capabilities = vec![CapabilityRef::new(ids::GPU_MONITOR, 1)];

    let mut tuning = Group::new("tuning", "Tuning").description(format!(
        "Changes are reverted after {CONFIRM_SECONDS} seconds unless you confirm them, so a \
         setting that freezes the system cannot stick."
    ));
    if let Some(p) = limits.power {
        tuning = tuning.setting(
            Setting::new(
                "power_limit",
                "Power limit",
                Kind::int_with(i64::from(p.min), i64::from(p.max), 1, Some(Unit::Watt)),
            )
            .default_value(p.default)
            .privileged(),
        );
    }
    if let Some((min, max)) = limits.core_offset {
        tuning = tuning.setting(
            Setting::new(
                "core_offset",
                "Graphics clock offset",
                Kind::int_with(i64::from(min), i64::from(max), 5, Some(Unit::Mhz)),
            )
            .description("Added to every point of the clock/voltage curve")
            .default_value(0)
            .privileged(),
        );
    }
    if let Some((min, max)) = limits.memory_offset {
        tuning = tuning.setting(
            Setting::new(
                "memory_offset",
                "Memory clock offset",
                Kind::int_with(i64::from(min), i64::from(max), 10, Some(Unit::Mhz)),
            )
            .description("As NVML counts it; other tools may show twice or half this number")
            .default_value(0)
            .privileged(),
        );
    }
    if let Some((_, max)) = limits.clock_lock {
        tuning = tuning.setting(
            Setting::new(
                "max_core_clock",
                "Graphics clock limit",
                Kind::int_with(0, i64::from(max), 15, Some(Unit::Mhz)),
            )
            .description("0 = no limit. Lower it to undervolt together with a clock offset")
            .default_value(0)
            .advanced()
            .privileged(),
        );
    }
    if !tuning.settings.is_empty() {
        groups.push(tuning);
        capabilities.push(CapabilityRef::new(ids::GPU_TUNING, 1).at("tuning"));
        actions.push(
            Action::new("confirm_tuning", "Keep tuning")
                .description("Keep the tuning applied last")
                .privileged(),
        );
        actions.push(
            Action::new("revert_tuning", "Revert tuning")
                .description("Go back to the last confirmed tuning")
                .privileged(),
        );
        actions.push(
            Action::new("reset_tuning", "Reset tuning")
                .description("Driver defaults: default power limit, no offsets, no clock limit")
                .confirm("Reset all GPU tuning to the driver defaults?")
                .privileged(),
        );
        state.push(Field::new(
            REVERT_IN,
            "Unconfirmed tuning reverts in",
            Kind::int_with(0, i64::from(CONFIRM_SECONDS), 1, Some(Unit::Seconds)),
        ));
    }

    if limits.fans > 0 {
        let min = i64::from(limits.fan_min.min(100));
        let when = |mode: &str| Cond::eq(FAN_MODE, mode);
        groups.push(
            Group::new("fan", "Fans")
                .description(
                    "Curve mode is driven by OGM: if OGM stops, the fans stay at their last \
                     speed until the driver takes over again (OGM gives control back when it \
                     closes the GPU).",
                )
                .setting(
                    Setting::new(
                        "mode",
                        "Control",
                        Kind::options([
                            (fan_modes::AUTO, "Driver"),
                            (fan_modes::FIXED, "Fixed speed"),
                            (fan_modes::CURVE, "Curve"),
                        ]),
                    )
                    .default_value(fan_modes::AUTO)
                    .privileged(),
                )
                .setting(
                    Setting::new(
                        "speed",
                        "Speed",
                        Kind::int_with(min, 100, 1, Some(Unit::Percent)),
                    )
                    .default_value(60.max(min))
                    .visible_if(when(fan_modes::FIXED))
                    .privileged(),
                )
                .setting(
                    Setting::new(
                        "curve",
                        "Curve",
                        Kind::Curve {
                            x: Axis::new("Temperature", 20.0, 100.0, Some(Unit::Celsius)),
                            y: Axis::new("Speed", min as f64, 100.0, Some(Unit::Percent)),
                            min_points: 2,
                            max_points: 8,
                        },
                    )
                    .description(format!(
                        "From {} °C the fans always run at 100 %",
                        fan::EMERGENCY_TEMP
                    ))
                    .default_value(clamp_curve(&fan::default_curve(), limits.fan_min))
                    .visible_if(when(fan_modes::CURVE))
                    .privileged(),
                ),
        );
        capabilities.push(CapabilityRef::new(ids::FAN_CONTROL, 1).at("fan"));
    }

    DeviceDescriptor {
        class: DeviceClass::Gpu,
        groups,
        actions,
        state,
        capabilities,
        ..Default::default()
    }
}

/// Raise curve speeds below the driver minimum.
fn clamp_curve(curve: &Value, min: u32) -> Value {
    Value::Array(
        fan::points(curve)
            .into_iter()
            .map(|(x, y)| serde_json::json!([x as i64, (y as i64).max(i64::from(min))]))
            .collect(),
    )
}

#[async_trait]
impl Plugin for NvidiaPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: PLUGIN_ID.into(),
            name: "NVIDIA GPU".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            license: "MIT".into(),
            description: "NVIDIA GPU monitoring, tuning and fan control via NVML".into(),
            platforms: vec![Platform::Linux, Platform::Windows],
            usb_ids: vec![],
            api_version: API_VERSION,
            kinds: vec![ogm_plugin_api::PluginKind::Driver],
        }
    }

    async fn discover(&self, _ctx: &PluginContext) -> Result<Vec<DeviceInfo>> {
        let Some(nvml) = self.nvml() else {
            return Ok(vec![]);
        };
        tokio::task::spawn_blocking(move || {
            let count = nvml
                .device_count()
                .map_err(|e| PluginError::Other(e.to_string()))?;
            let mut out = Vec::new();
            for i in 0..count {
                let Ok(dev) = nvml.device_by_index(i) else {
                    continue;
                };
                let name = dev.name().unwrap_or_else(|_| "NVIDIA GPU".into());
                let Ok(uuid) = dev.uuid() else { continue };
                let bus = dev.pci_info().map(|p| p.bus_id).unwrap_or_default();
                out.push(DeviceInfo {
                    id: DeviceId::new(PLUGIN_ID, &slug(&name), &uuid),
                    plugin: PLUGIN_ID.into(),
                    model: slug(&name),
                    name,
                    vendor: "NVIDIA".into(),
                    class: DeviceClass::Gpu,
                    serial: Some(uuid),
                    connection: Connection::Pci { address: bus },
                });
            }
            Ok(out)
        })
        .await
        .map_err(|e| PluginError::Other(e.to_string()))?
    }

    async fn open(&self, info: &DeviceInfo, ctx: DeviceContext) -> Result<Box<dyn Device>> {
        let nvml = self
            .nvml()
            .ok_or_else(|| PluginError::Unsupported("NVML not available".into()))?;
        let uuid = info
            .serial
            .clone()
            .ok_or_else(|| PluginError::NotFound(info.id.to_string()))?;
        let info = info.clone();
        let gpu = tokio::task::spawn_blocking(move || NvmlGpu::open(nvml, uuid))
            .await
            .map_err(|e| PluginError::Other(e.to_string()))??;
        Ok(Box::new(GpuDevice::open(info, Arc::new(gpu), ctx).await))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct FanSettings {
    mode: String,
    speed: u32,
    curve: Vec<(f64, f64)>,
}

struct St {
    tuning: Tuning,
    fan: FanSettings,
    follower: fan::CurveFollower,
    timer: Option<tokio::task::JoinHandle<()>>,
}

struct Inner {
    gpu: Arc<dyn Gpu>,
    limits: Limits,
    ctx: DeviceContext,
    st: Mutex<St>,
}

/// One GPU, generic over the hardware access so tests can use [`sim::SimGpu`].
pub struct GpuDevice {
    info: DeviceInfo,
    descriptor: DeviceDescriptor,
    inner: Arc<Inner>,
    fan_task: Option<tokio::task::JoinHandle<()>>,
}

/// Seconds until revert, for the state.
fn revert_state(seconds: u32) -> Values {
    let mut v = Values::new();
    v.insert(REVERT_IN.into(), seconds.into());
    v
}

impl GpuDevice {
    /// Open a GPU. Must run inside a tokio runtime (fan curve task, probation timer).
    pub async fn open(info: DeviceInfo, gpu: Arc<dyn Gpu>, ctx: DeviceContext) -> Self {
        let limits = gpu.limits();
        let descriptor = descriptor(&limits);
        let defaults = descriptor.defaults();
        let fan = FanSettings {
            mode: fan_modes::AUTO.into(),
            speed: defaults
                .get(FAN_SPEED)
                .and_then(Value::as_u64)
                .unwrap_or(60) as u32,
            curve: fan::points(defaults.get(FAN_CURVE).unwrap_or(&Value::Null)),
        };
        let (tuning, restored) = {
            let gpu = gpu.clone();
            let limits = limits.clone();
            let dir = ctx.data_dir.clone();
            tokio::task::spawn_blocking(move || Tuning::load(gpu.as_ref(), &limits, dir.as_deref()))
                .await
                .unwrap_or_else(|_| (Tuning::empty(), false))
        };
        if restored {
            tracing::warn!(device = %info.id, "GPU tuning was not confirmed before the last shutdown; restored the last confirmed values");
        }
        let inner = Arc::new(Inner {
            gpu,
            limits,
            ctx,
            st: Mutex::new(St {
                tuning,
                fan,
                follower: fan::CurveFollower::default(),
                timer: None,
            }),
        });
        let fan_task =
            (inner.limits.fans > 0).then(|| tokio::spawn(fan_loop(Arc::downgrade(&inner))));
        Self {
            info,
            descriptor,
            inner,
            fan_task,
        }
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Arc<Inner>) -> T + Send + 'static,
    ) -> Result<T> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || f(&inner))
            .await
            .map_err(|e| PluginError::Other(e.to_string()))
    }
}

async fn fan_loop(inner: Weak<Inner>) {
    let mut tick = tokio::time::interval(FAN_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(inner) = inner.upgrade() else { break };
        let _ = tokio::task::spawn_blocking(move || inner.fan_tick()).await;
    }
}

impl Inner {
    fn st(&self) -> MutexGuard<'_, St> {
        lock(&self.st)
    }

    /// Follow the curve once (curve mode only).
    fn fan_tick(&self) {
        let mut st = self.st();
        if st.fan.mode != fan_modes::CURVE {
            return;
        }
        let speed = match self.gpu.temperature() {
            Ok(t) => {
                let curve = st.fan.curve.clone();
                st.follower.next(&curve, t, self.limits.fan_min)
            }
            Err(e) => {
                // No temperature, no curve: hand the fans back to the driver.
                tracing::warn!(device = %self.ctx.device, "fan curve: no temperature ({e}); driver takes over");
                let _ = self.gpu.set_fans(None);
                st.follower.reset();
                return;
            }
        };
        if let Some(s) = speed
            && let Err(e) = self.gpu.set_fans(Some(s))
        {
            tracing::warn!(device = %self.ctx.device, "fan curve: {e}");
        }
    }

    fn apply_fans(&self, st: &mut St) -> Result<()> {
        st.follower.reset();
        match st.fan.mode.as_str() {
            fan_modes::FIXED => self
                .gpu
                .set_fans(Some(st.fan.speed.max(self.limits.fan_min))),
            fan_modes::CURVE => {
                let t = self.gpu.temperature()?;
                let curve = st.fan.curve.clone();
                match st.follower.next(&curve, t, self.limits.fan_min) {
                    Some(s) => self.gpu.set_fans(Some(s)),
                    None => Ok(()),
                }
            }
            _ => self.gpu.set_fans(None),
        }
    }

    /// Apply changes. Returns the report and, if tuning changed, whether the probation
    /// timer must run.
    fn apply(&self, changes: &Values) -> (ApplyReport, Option<bool>) {
        let mut report = ApplyReport::default();
        let mut st = self.st();
        let mut timer = None;

        let tuning: Values = changes
            .iter()
            .filter(|(k, _)| k.starts_with("tuning."))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !tuning.is_empty() {
            let outcome = st.tuning.apply(self.gpu.as_ref(), &self.limits, &tuning);
            report.applied.extend(outcome.applied);
            report.failed.extend(outcome.failed);
            if !outcome.restored.is_empty() {
                self.ctx.emit_device_settings(outcome.restored);
            }
            let pending = st.tuning.pending();
            if pending {
                report.confirm = Some(ConfirmRequest {
                    seconds: CONFIRM_SECONDS,
                    message: format!(
                        "Keep the new GPU tuning? It is reverted in {CONFIRM_SECONDS} seconds \
                         unless you confirm."
                    ),
                    confirm_action: "confirm_tuning".into(),
                    revert_action: "revert_tuning".into(),
                });
            }
            timer = Some(pending);
        }

        let mut fan_keys = Vec::new();
        for (k, v) in changes {
            match k.as_str() {
                FAN_MODE => {
                    if let Some(m) = v.as_str() {
                        st.fan.mode = m.into();
                    }
                }
                FAN_SPEED => {
                    if let Some(s) = v.as_u64() {
                        st.fan.speed = s.min(100) as u32;
                    }
                }
                FAN_CURVE => st.fan.curve = fan::points(v),
                _ => continue,
            }
            fan_keys.push(k.clone());
        }
        if !fan_keys.is_empty() {
            match self.apply_fans(&mut st) {
                Ok(()) => report.applied.extend(fan_keys),
                Err(e) => report
                    .failed
                    .extend(fan_keys.into_iter().map(|path| ApplyFailure {
                        path,
                        reason: e.to_string(),
                    })),
            }
        }

        for k in changes.keys() {
            if !k.starts_with("tuning.") && !k.starts_with("fan.") {
                report.failed.push(ApplyFailure {
                    path: k.clone(),
                    reason: "unknown setting".into(),
                });
            }
        }
        (report, timer)
    }

    fn stop_timer(st: &mut St) {
        if let Some(t) = st.timer.take() {
            t.abort();
        }
    }

    fn confirm(&self) -> Result<()> {
        let mut st = self.st();
        st.tuning.confirm()?;
        Self::stop_timer(&mut st);
        drop(st);
        self.ctx.emit_state(revert_state(0));
        Ok(())
    }

    fn revert(&self) -> Result<()> {
        let mut st = self.st();
        Self::stop_timer(&mut st);
        let restored = st.tuning.revert(self.gpu.as_ref(), &self.limits);
        drop(st);
        self.ctx.emit_state(revert_state(0));
        if !restored.is_empty() {
            self.ctx.emit_device_settings(restored);
        }
        Ok(())
    }

    fn reset(&self) -> Result<()> {
        let mut st = self.st();
        Self::stop_timer(&mut st);
        let (restored, error) = st.tuning.reset(self.gpu.as_ref(), &self.limits);
        drop(st);
        self.ctx.emit_state(revert_state(0));
        if !restored.is_empty() {
            self.ctx.emit_device_settings(restored);
        }
        error.map_or(Ok(()), Err)
    }

    /// (Re)start or stop the probation timer.
    fn arm(self: &Arc<Self>, start: bool) {
        let mut st = self.st();
        Self::stop_timer(&mut st);
        if !start {
            drop(st);
            self.ctx.emit_state(revert_state(0));
            return;
        }
        let weak = Arc::downgrade(self);
        st.timer = Some(tokio::spawn(async move {
            for left in (1..=CONFIRM_SECONDS).rev() {
                match weak.upgrade() {
                    Some(inner) => inner.ctx.emit_state(revert_state(left)),
                    None => return,
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if let Some(inner) = weak.upgrade() {
                tracing::warn!(device = %inner.ctx.device, "GPU tuning not confirmed; reverting");
                // Take our own handle first so revert() does not abort this task.
                inner.st().timer.take();
                let _ = tokio::task::spawn_blocking(move || inner.revert()).await;
            }
        }));
    }

    /// Undo what must not outlive the device: unconfirmed tuning, host-driven fans.
    fn release(&self, st: &mut St) {
        Self::stop_timer(st);
        if st.tuning.pending() {
            st.tuning.revert(self.gpu.as_ref(), &self.limits);
        }
        if st.fan.mode != fan_modes::AUTO {
            st.fan.mode = fan_modes::AUTO.into();
            let _ = self.gpu.set_fans(None);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let mut st = std::mem::replace(
            self.st.get_mut().unwrap_or_else(|e| e.into_inner()),
            St {
                tuning: Tuning::empty(),
                fan: FanSettings {
                    mode: fan_modes::AUTO.into(),
                    speed: 0,
                    curve: Vec::new(),
                },
                follower: fan::CurveFollower::default(),
                timer: None,
            },
        );
        self.release(&mut st);
    }
}

#[async_trait]
impl Device for GpuDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn descriptor(&self) -> DeviceDescriptor {
        self.descriptor.clone()
    }

    async fn get(&self, paths: &[String]) -> Result<Values> {
        let st = self.inner.st();
        let mut v = st.tuning.current().clone();
        if self.inner.limits.fans > 0 {
            v.insert(FAN_MODE.into(), st.fan.mode.clone().into());
            v.insert(FAN_SPEED.into(), st.fan.speed.into());
            v.insert(
                FAN_CURVE.into(),
                Value::Array(
                    st.fan
                        .curve
                        .iter()
                        .map(|(x, y)| serde_json::json!([x, y]))
                        .collect(),
                ),
            );
        }
        if !paths.is_empty() {
            v.retain(|k, _| paths.contains(k));
        }
        Ok(v)
    }

    async fn apply(&self, changes: &Values) -> Result<ApplyReport> {
        let changes = changes.clone();
        let (report, timer) = self.blocking(move |i| i.apply(&changes)).await?;
        if let Some(start) = timer {
            self.inner.arm(start);
        }
        Ok(report)
    }

    async fn invoke(&self, action: &str, _args: Value) -> Result<Value> {
        let has_tuning = self.descriptor.action("confirm_tuning").is_some();
        match action {
            "confirm_tuning" if has_tuning => self.blocking(|i| i.confirm()).await??,
            "revert_tuning" if has_tuning => self.blocking(|i| i.revert()).await??,
            "reset_tuning" if has_tuning => self.blocking(|i| i.reset()).await??,
            other => return Err(PluginError::UnknownAction(other.into())),
        }
        Ok(Value::Null)
    }

    async fn read_state(&self) -> Result<Values> {
        let mut v = self.blocking(|i| i.gpu.monitor()).await??;
        if self.descriptor.state_field(REVERT_IN).is_some() && !self.inner.st().tuning.pending() {
            v.insert(REVERT_IN.into(), 0.into());
        }
        Ok(v)
    }

    async fn close(&self) -> Result<()> {
        if let Some(t) = &self.fan_task {
            t.abort();
        }
        self.blocking(|i| {
            let mut st = i.st();
            i.release(&mut st);
        })
        .await
    }
}

impl Drop for GpuDevice {
    fn drop(&mut self) {
        if let Some(t) = &self.fan_task {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_conforms() {
        for limits in [Limits::default(), sim::SimGpu::new().limits] {
            let d = descriptor(&limits);
            let mut problems = d.check();
            problems.extend(ogm_capabilities::check(&d));
            assert!(problems.is_empty(), "{problems:?}");
        }
    }

    #[test]
    fn slugs() {
        assert_eq!(
            slug("NVIDIA GeForce RTX 3080 Ti"),
            "nvidia-geforce-rtx-3080-ti"
        );
    }

    #[tokio::test]
    async fn discovery_without_driver_is_empty_or_works() {
        // On machines without NVIDIA drivers this must not fail.
        let p = NvidiaPlugin::new();
        let ctx = PluginContext {
            events: ogm_plugin_api::EventSink::noop(),
            data_dir: None,
        };
        assert!(p.discover(&ctx).await.is_ok());
    }
}
