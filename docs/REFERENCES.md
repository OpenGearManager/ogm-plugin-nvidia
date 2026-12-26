# References

Every external project, spec or document consulted for this plugin is listed here.

Usage column:
- **dep**: used as a library dependency
- **code**: code ported or adapted (license must be compatible with the target crate)
- **facts**: read only for protocol facts / behavior; no code copied
- **idea**: design inspiration only

License status: ✅ verified from the repo's LICENSE file (commit noted) · ⚠ unverified (check before relying on it).

| Project | URL | License | Usage | Notes |
|---|---|---|---|---|
| NVML API reference | https://docs.nvidia.com/deploy/nvml-api/ | NVIDIA docs | facts | Clocks, power, fans, offsets, locked clocks (see docs/protocols/nvidia-nvml.md) |
| systemd socket activation (`sd_listen_fds`) | https://www.freedesktop.org/software/systemd/man/latest/sd_listen_fds.html | docs | facts | `ogm-nvidia-helper` takes its socket as fd 3 (`LISTEN_PID`/`LISTEN_FDS`) |
| nvml-wrapper (Rust) | https://github.com/rust-nvml/nvml-wrapper | MIT OR Apache-2.0 (crates.io) | dep | NVML bindings, loads libnvidia-ml at runtime |
| NVAPI | https://github.com/NVIDIA/nvapi | MIT ⚠ | dep (Windows) | DRS profiles, display settings |
| LACT | https://github.com/ilya-zlobintsev/LACT | MIT ✅ (`984a704`) | facts | NVML calls for offsets (P0, `nvmlClockOffset_v1`), locked clocks, fan control; quirk: some drivers read back offset 0 (`lact-daemon/src/server/gpu_controller/nvidia.rs`) |
| nvidia_oc | https://github.com/Dreaming-Codes/nvidia_oc | ⚠ unknown | facts | Rust NVML OC CLI |
| nvuv | https://github.com/doums/nvuv | ⚠ unknown | facts | NVML undervolting |
| nvfancontrol | https://github.com/foucault/nvfancontrol | GPL-3.0 ⚠ | facts | Fan curves (X11 / NV-CONTROL) |
| GreenWithEnvy | https://gitlab.com/leinardi/gwe | GPL-3.0 ⚠ | idea | Older X11-based tool |
| NVIDIA forum: overclocking under Wayland | https://forums.developer.nvidia.com/t/nvidia-gpu-overclocking-under-wayland-guide/290381 | n/a | facts | NVML-based OC approach |
