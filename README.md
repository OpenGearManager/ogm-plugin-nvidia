# ogm-plugin-nvidia

NVIDIA graphics cards for [OpenGearManager](https://github.com/OpenGearManager/OpenGearManager) (OGM),
through NVIDIA's management library (NVML).

Monitoring; power limit, clock offsets, clock limit and a fan curve, which are taken back unless you
confirm them. Notes: [docs/protocols/nvidia-nvml.md](docs/protocols/nvidia-nvml.md).

## Install

The Linux packages of OGM have this plugin. Otherwise copy the library of a
[release](https://github.com/OpenGearManager/ogm-plugin-nvidia/releases) into OGM's plugin folder
(`~/.local/share/ogm/plugins`, on Windows `%APPDATA%\ogm\data\plugins`) and restart the daemon. `ogm plugins` lists
what was loaded.

### Tuning on Linux

Power limit, clock offsets and fans need root. The daemon runs as your user, so a small helper does
these writes. Without it, monitoring works and tuning reports a permission error. OGM's Linux
packages have it; by hand, a release has the three files, which go to

- `/usr/lib/opengearmanager/ogm-nvidia-helper` (executable),
- `/usr/lib/systemd/system/ogm-nvidia-helper.service`: starts the helper as root on the first
  connection. It keeps the last confirmed tuning in `/var/lib/ogm-nvidia`,
- `/usr/lib/systemd/system/ogm-nvidia-helper.socket`: makes `/run/ogm/nvidia-helper.sock` (group
  `wheel`, mode 0660: members of `wheel` may tune the GPU; change it with
  `systemctl edit ogm-nvidia-helper.socket`, `[Socket] SocketGroup=...`).

```sh
sudo systemctl enable --now ogm-nvidia-helper.socket
systemctl --user restart ogm      # the plugin connects to the helper when it starts
```

The plugin decides by itself: when the daemon is not root and the socket exists, it forwards to the
helper. On Windows the service runs as LocalSystem and needs none.

## Development

This repository follows [ogm-plugin-template](https://github.com/OpenGearManager/ogm-plugin-template),
which explains its files, CI and releases. How plugins work:
[ogm-sdk](https://github.com/OpenGearManager/ogm-sdk), docs/PLUGINS.md.

```sh
cargo test --workspace
cargo build --release
cargo build --release --features helper --bin ogm-nvidia-helper
```

## License

MIT, see [LICENSE](LICENSE).
