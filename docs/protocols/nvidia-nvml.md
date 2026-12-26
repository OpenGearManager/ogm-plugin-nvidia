# NVIDIA GPUs via NVML

NVML (`libnvidia-ml.so` / `nvml.dll`) ships with the NVIDIA
driver and is loaded at runtime through `nvml-wrapper`; without the driver the plugin finds no
GPUs. The same code runs on Linux (X11 and Wayland: NVML does not need a display server) and
Windows.

## Calls used

| What | NVML function | Notes |
|---|---|---|
| Discovery | `nvmlDeviceGetCount`, `GetHandleByIndex`, `GetName`, `GetUUID`, `GetPciInfo` | Device id instance = GPU UUID |
| Monitoring | `GetTemperature`, `GetUtilizationRates`, `GetMemoryInfo`, `GetPowerUsage`, `GetEnforcedPowerLimit`, `GetClockInfo`, `GetFanSpeed` | Read-only, no privileges |
| Power limit | `GetPowerManagementLimitConstraints`, `GetPowerManagementDefaultLimit`, `GetPowerManagementLimit`, `SetPowerManagementLimit` | Milliwatts; OGM shows whole watts |
| Clock offsets | `GetClockOffsets` / `SetClockOffsets` (`nvmlClockOffset_v1`, P-state P0) | Driver 555+. Range from `min/maxClockOffsetMHz` |
| Clock limit | `SetGpuLockedClocks(min, max)`, `ResetGpuLockedClocks` | `min` = lowest P-state's minimum graphics clock |
| Fans | `GetNumFans`, `GetMinMaxFanSpeed`, `SetFanSpeed_v2`, `SetDefaultFanSpeed_v2` | Driver 520+. Setting a speed switches the fan to manual |

All `Set*` calls need root (Linux) or administrator rights (Windows); without them NVML
returns `NVML_ERROR_NO_PERMISSION`, which OGM reports with a hint (see below).

## Known quirks

- Some driver versions report `0` from `GetClockOffsets` even after an offset was applied
  (noted in LACT). OGM therefore tracks applied values itself and keeps the last confirmed
  ones in `tuning.json` instead of trusting the read-back.
- Memory clock offsets: NVML's number may be half or double what other tools (nvidia-settings,
  MSI Afterburner) show for the same change, depending on how the tool counts the data rate.
  Not yet verified on the RTX 3080 Ti; compare the resulting memory clock (`clock_memory`
  state) before copying numbers from other tools.
- None of these settings survive a reboot or driver reload; the core re-applies them when the
  GPU is opened (`persist = host`).
- Offsets are applied to P0 only. LACT can also set them per P-state; not needed so far.

## Safety design

- **Probation.** A tuning change that differs from the last confirmed tuning is reverted after
  20 s unless the client invokes `confirm_tuning` (the UI shows a "Keep these settings?"
  dialog, `ogm set` asks on the terminal). The apply report carries a `confirm` request
  (`ApplyReport.confirm`) so every client can offer this without knowing about GPUs.
- **Crash guard.** Before unconfirmed values reach the hardware, `tuning.json` is written with
  `pending: true`. If the system freezes, the next start finds the flag, restores the confirmed
  values and refuses the unconfirmed ones once (with an explanation) when the core re-applies
  them from the config file. The plugin then reports the restored values with
  `SettingsChanged { by_device: true }`, so the core rewrites the config file.
- **Order.** Clock limit and offsets are written before a power limit change.
- **Fans.** Curve mode is evaluated every 2 s with 3 °C hysteresis on the way down; from 90 °C
  the fans run at 100 %. No temperature reading → fans go back to the driver. Closing the
  device (daemon stop, helper client gone) gives the fans back to the driver. A hard kill of
  the process cannot do that: the fans stay at their last speed until the driver is reloaded.
- **Clamping.** Values are clamped to the ranges the driver reports.

## Privileges

- **Windows:** the OGM service runs as LocalSystem and can tune directly. Only an elevated
  administrator or the user at the console may change these settings (`requires_privilege`).
- **Linux:** `ogm-nvidia-helper` runs as root (systemd socket activation,
  `packaging/linux/ogm-nvidia-helper.{socket,service}`) and serves the NVIDIA plugin over the
  plugin protocol on `/run/ogm/nvidia-helper.sock`. The NVIDIA plugin library in the user
  daemon forwards to it when the socket exists and the daemon is not root (a proxy library
  that decides in `create`; if the helper cannot be reached it drives NVML itself). The helper
  keeps its own data directory and ignores paths and config from the daemon. Who may tune =
  who may open the socket (group `wheel` by default). One client at a time; a new connection replaces the old one. Confirmed tuning is kept in
  `/var/lib/ogm-nvidia/<device>/tuning.json`.
  Without the helper, monitoring works and tuning fails with
  "GPU tuning needs root: enable the NVIDIA helper …".

## Not done

- NVAPI (Windows): digital vibrance, DRS profiles.
- Memory clock locking, per-P-state offsets, power-mizer mode.
- Multiple fans with separate curves (all fans get the same speed).
