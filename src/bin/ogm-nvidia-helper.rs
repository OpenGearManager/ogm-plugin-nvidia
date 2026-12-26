// SPDX-License-Identifier: MIT
//! `ogm-nvidia-helper`: serves the NVIDIA plugin on a Unix socket, as root, so a daemon
//! running as a normal user can change power limits, clock offsets and fans.
//!
//! Normally started by systemd socket activation (`ogm-nvidia-helper.socket`), which
//! creates `/run/ogm/nvidia-helper.sock` with the group and mode that decide who may tune
//! the GPU. Without socket activation it binds the socket itself, readable by root only:
//!
//! ```text
//! ogm-nvidia-helper [--socket PATH] [--data-dir DIR]
//! ```
//!
//! The client is the NVIDIA plugin library in the user's daemon, which forwards the daemon's
//! messages here when this socket exists. The helper trusts nothing in them beyond the
//! protocol: it keeps its own data directory (`--data-dir`, `STATE_DIRECTORY`) whatever
//! `plugin.init` says, ignores the host's config, and names device folders after sanitized
//! device ids. Who may connect is decided by the socket's group and mode.
//!
//! One client at a time: a new connection replaces the old one (a restarted daemon must
//! not wait for its dead predecessor). When a client goes away its GPUs are closed, which
//! reverts unconfirmed tuning and gives the fans back to the driver.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!(
        "ogm-nvidia-helper is only needed on Linux; on Windows the OGM service tunes the GPU"
    );
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::Arc;

    use ogm_plugin_nvidia::NvidiaPlugin;
    use tokio::net::UnixListener;

    const DEFAULT_SOCKET: &str = ogm_plugin_nvidia::HELPER_SOCKET;
    const DEFAULT_DATA: &str = "/var/lib/ogm-nvidia";

    /// [`DEFAULT_DATA`] until 2026-12-26 (OpenPeripheralsManager).
    const FORMER_DATA: &str = "/var/lib/opm-nvidia";

    struct Args {
        socket: PathBuf,
        data_dir: PathBuf,
    }

    fn args() -> Result<Args, String> {
        let mut a = Args {
            socket: DEFAULT_SOCKET.into(),
            data_dir: std::env::var_os("STATE_DIRECTORY")
                .map(PathBuf::from)
                .unwrap_or_else(|| DEFAULT_DATA.into()),
        };
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--socket" => a.socket = it.next().ok_or("--socket needs a path")?.into(),
                "--data-dir" => a.data_dir = it.next().ok_or("--data-dir needs a path")?.into(),
                "-h" | "--help" => {
                    println!("usage: ogm-nvidia-helper [--socket PATH] [--data-dir DIR]");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        Ok(a)
    }

    /// The socket passed by systemd (`LISTEN_FDS`), if any.
    #[allow(unsafe_code)]
    fn activated() -> Option<std::os::unix::net::UnixListener> {
        use std::os::fd::FromRawFd;
        let pid: u32 = std::env::var("LISTEN_PID").ok()?.parse().ok()?;
        let fds: u32 = std::env::var("LISTEN_FDS").ok()?.parse().ok()?;
        if pid != std::process::id() || fds < 1 {
            return None;
        }
        // SAFETY: systemd passes the listening socket as fd 3 (SD_LISTEN_FDS_START) and
        // nothing else in this process owns it.
        Some(unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) })
    }

    fn bind(path: &PathBuf) -> std::io::Result<std::os::unix::net::UnixListener> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let l = std::os::unix::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(l)
    }

    /// Copies the tuning remembered by the former helper, if there is none yet. Not moved: the
    /// service can only write to its own folder.
    fn copy_former(former: &Path, data: &Path) -> std::io::Result<bool> {
        let empty = |dir: &Path| Ok::<_, std::io::Error>(std::fs::read_dir(dir)?.next().is_none());
        if !former.is_dir() || empty(former)? || !empty(data)? {
            return Ok(false);
        }
        for entry in std::fs::read_dir(former)? {
            let entry = entry?;
            let target = data.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_tree(&entry.path(), &target)?;
            } else if entry.file_type()?.is_file() {
                std::fs::copy(entry.path(), target)?;
            }
        }
        Ok(true)
    }

    /// Copies the folder `from` with all in it to `to`, which must not exist yet. Links are
    /// left out: the copy is made by root.
    fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                copy_tree(&entry.path(), &target)?;
            } else if kind.is_file() {
                std::fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    pub fn main() -> ExitCode {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .with_writer(std::io::stderr)
            .init();
        let args = match args() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("ogm-nvidia-helper: {e}");
                return ExitCode::from(2);
            }
        };
        if !ogm_plugin_nvidia::is_root() {
            tracing::warn!("not running as root: GPU tuning will fail with permission errors");
        }
        let std_listener = match activated() {
            Some(l) => l,
            None => match bind(&args.socket) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("ogm-nvidia-helper: {}: {e}", args.socket.display());
                    return ExitCode::FAILURE;
                }
            },
        };
        if let Err(e) = std::fs::create_dir_all(&args.data_dir) {
            tracing::warn!(
                "{}: {e}; confirmed tuning is not remembered",
                args.data_dir.display()
            );
        } else if args.data_dir == Path::new(DEFAULT_DATA) {
            match copy_former(Path::new(FORMER_DATA), &args.data_dir) {
                Ok(true) => tracing::info!("copied the confirmed tuning from {FORMER_DATA}"),
                Ok(false) => {}
                Err(e) => tracing::warn!("{FORMER_DATA}: {e}; its tuning is not remembered"),
            }
        }
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("ogm-nvidia-helper: {e}");
                return ExitCode::FAILURE;
            }
        };
        rt.block_on(serve(std_listener, args.data_dir))
    }

    async fn serve(std_listener: std::os::unix::net::UnixListener, data_dir: PathBuf) -> ExitCode {
        if let Err(e) = std_listener.set_nonblocking(true) {
            eprintln!("ogm-nvidia-helper: {e}");
            return ExitCode::FAILURE;
        }
        let listener = match UnixListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("ogm-nvidia-helper: {e}");
                return ExitCode::FAILURE;
            }
        };
        let plugin = Arc::new(NvidiaPlugin::new());
        tracing::info!("serving the NVIDIA plugin");
        let mut current: Option<tokio::task::JoinHandle<()>> = None;
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("ogm-nvidia-helper: {e}");
                    return ExitCode::FAILURE;
                }
            };
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = match accepted {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!("accept: {e}");
                            continue;
                        }
                    };
                    let uid = stream.peer_cred().map(|c| c.uid()).ok();
                    tracing::info!(?uid, "client connected");
                    if let Some(old) = current.take() {
                        tracing::info!("replacing the previous client");
                        old.abort();
                        // Let the aborted task drop its devices (fans back to the driver).
                        let _ = old.await;
                    }
                    let plugin = plugin.clone();
                    let dir = data_dir.clone();
                    current = Some(tokio::spawn(async move {
                        let (r, w) = stream.into_split();
                        // The plugin exists already (the host's config is not used) and the
                        // data directory is fixed (the host's is not used).
                        ogm_protocol::plugin::serve_plugin_with_data(plugin, r, w, Some(dir)).await;
                        tracing::info!("client disconnected");
                    }));
                }
                _ = tokio::signal::ctrl_c() => break,
                _ = term.recv() => break,
            }
        }
        if let Some(t) = current.take() {
            t.abort();
            let _ = t.await;
        }
        tracing::info!("stopped");
        ExitCode::SUCCESS
    }
}
