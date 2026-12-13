use std::fs::{self, Permissions};
use std::io::{self, ErrorKind};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use tempfile::{Builder, TempDir};

const VIEWER: &str = "/usr/bin/vncviewer";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SessionKind {
    #[default]
    X11,
    Wayland,
    HostWayland,
}

impl SessionKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::X11 => "private X11",
            Self::Wayland => "private Wayland",
            Self::HostWayland => "Arch desktop",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionPreference {
    Automatic,
    X11,
    Wayland,
}

impl SessionPreference {
    pub(crate) fn explicit(self) -> Option<SessionKind> {
        match self {
            Self::Automatic => None,
            Self::X11 => Some(SessionKind::X11),
            Self::Wayland => Some(SessionKind::Wayland),
        }
    }

    pub(crate) fn resolve(self, active: Option<SessionKind>) -> SessionKind {
        self.explicit().or(active).unwrap_or_default()
    }

    pub(crate) fn cold(self) -> SessionKind {
        match self {
            Self::Automatic if crate::ubuntu_wayland_context::available() => {
                SessionKind::HostWayland
            }
            _ => self.resolve(None),
        }
    }
}

#[cfg(test)]
#[test]
fn automatic_prefers_the_active_session_and_defaults_to_x11() {
    assert_eq!(SessionPreference::Automatic.explicit(), None);
    assert_eq!(SessionPreference::Automatic.resolve(None), SessionKind::X11);
    assert_eq!(
        SessionPreference::Automatic.resolve(Some(SessionKind::HostWayland)),
        SessionKind::HostWayland
    );
    for (preference, mode, other) in [
        (
            SessionPreference::X11,
            SessionKind::X11,
            SessionKind::Wayland,
        ),
        (
            SessionPreference::Wayland,
            SessionKind::Wayland,
            SessionKind::X11,
        ),
    ] {
        assert_eq!(SessionPreference::Automatic.resolve(Some(mode)), mode);
        assert_eq!(preference.explicit(), Some(mode));
        assert_eq!(preference.resolve(None), mode);
        assert_eq!(preference.resolve(Some(other)), mode);
    }
}

pub(crate) fn viewer_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("ARCH_DEB_TEST_UBUNTU_VIEWER").map(PathBuf::from)
        && path.is_absolute()
    {
        return path;
    }
    PathBuf::from(VIEWER)
}

pub(crate) struct Display {
    session: DisplaySession,
}

enum DisplaySession {
    Direct(DisplayProcesses),
    Clipboard(ClipboardDisplay),
}

struct DisplayProcesses {
    viewer: Child,
    relay: Option<Child>,
}

impl Display {
    pub(crate) fn open(relay: Command) -> Result<Self> {
        Ok(Self {
            session: DisplaySession::Direct(DisplayProcesses::open(&viewer_path(), relay, false)?),
        })
    }

    pub(crate) fn open_with_clipboard(relay: Command) -> Result<Self> {
        Ok(Self {
            session: DisplaySession::Clipboard(ClipboardDisplay::open(relay)?),
        })
    }

    pub(crate) fn wait(&mut self) -> Result<()> {
        match &mut self.session {
            DisplaySession::Direct(processes) => processes.wait(),
            DisplaySession::Clipboard(display) => display.wait(),
        }
    }

    pub(crate) fn connected(&mut self) -> Result<bool> {
        match &mut self.session {
            DisplaySession::Direct(processes) => processes.connected(),
            DisplaySession::Clipboard(display) => Ok(display.connected.load(Ordering::Acquire)),
        }
    }
}

impl DisplayProcesses {
    fn open(viewer: &Path, mut relay: Command, clipboard: bool) -> Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let directory = display_directory(runtime.as_deref())
            .context("Create a private Ubuntu display directory")?;
        let path = directory.path().join("display.sock");
        let listener = UnixListener::bind(&path).context("Open a private Ubuntu display socket")?;
        listener.set_nonblocking(true)?;
        let mut viewer = Command::new(viewer);
        viewer.args([
            "-SecurityTypes=None",
            "-ReconnectOnError=0",
            if clipboard {
                "-AcceptClipboard=1"
            } else {
                "-AcceptClipboard=0"
            },
            if clipboard {
                "-SendClipboard=1"
            } else {
                "-SendClipboard=0"
            },
            if clipboard {
                "-MaxCutText=262144"
            } else {
                "-MaxCutText=0"
            },
            "-SendPrimary=0",
            "-SetPrimary=0",
        ]);
        if clipboard {
            // Clipboard access follows the lifetime of the installer even
            // if the RFB peer keeps the private socket open after a crash.
            stop_on_parent_death(&mut viewer);
            stop_on_parent_death(&mut relay);
        }
        let viewer = viewer
            .arg(&path)
            .stdin(Stdio::null())
            .spawn()
            .context("Start the Ubuntu display viewer")?;
        let mut display = Self {
            viewer,
            relay: None,
        };
        let started = Instant::now();
        let connection = loop {
            match listener.accept() {
                Ok((connection, _)) => break connection,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    ensure!(
                        display.viewer.try_wait()?.is_none(),
                        "The Ubuntu display viewer closed before connecting."
                    );
                    ensure!(
                        started.elapsed() < Duration::from_secs(15),
                        "The Ubuntu display viewer did not connect."
                    );
                    thread::sleep(Duration::from_millis(20));
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("Connect the Ubuntu display viewer"),
            }
        };
        // The relay gets the connected socket only. Its peer and listening socket
        // never appear in the guest filesystem, and it cannot accept another viewer.
        let input = OwnedFd::from(connection.try_clone()?);
        let output = OwnedFd::from(connection);
        display.relay = Some(
            relay
                .stdin(Stdio::from(input))
                .stdout(Stdio::from(output))
                .spawn()
                .context("Start the isolated Ubuntu display connection")?,
        );
        Ok(display)
    }

    fn wait(&mut self) -> Result<()> {
        let status = self
            .viewer
            .wait()
            .context("Wait for the Ubuntu display viewer")?;
        ensure!(
            status.success(),
            "The Ubuntu display viewer exited with {status}."
        );
        Ok(())
    }

    fn connected(&mut self) -> Result<bool> {
        if self.viewer.try_wait()?.is_some() {
            return Ok(false);
        }
        Ok(match self.relay.as_mut() {
            Some(relay) => relay.try_wait()?.is_none(),
            None => false,
        })
    }
}

fn display_directory(runtime: Option<&Path>) -> io::Result<TempDir> {
    let mut builder = Builder::new();
    builder
        .prefix("ad-")
        .rand_bytes(6)
        .permissions(Permissions::from_mode(0o700));
    if let Some(runtime) = runtime.filter(|path| path.is_absolute())
        && let Ok(metadata) = fs::symlink_metadata(runtime)
        && metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0
        && SocketAddr::from_pathname(runtime.join("ad-XXXXXX/display.sock")).is_ok()
        && let Ok(directory) = builder.tempdir_in(runtime)
    {
        return Ok(directory);
    }
    builder.tempdir()
}

#[cfg(test)]
#[test]
fn display_socket_uses_the_private_session_runtime() -> io::Result<()> {
    let session = Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = display_directory(Some(session.path()))?;
    assert_eq!(directory.path().parent(), Some(session.path()));
    let listener = UnixListener::bind(directory.path().join("display.sock"))?;
    assert!(listener.local_addr()?.as_pathname().is_some());
    Ok(())
}

impl Drop for DisplayProcesses {
    fn drop(&mut self) {
        let _ = self.viewer.kill();
        let _ = self.viewer.wait();
        if let Some(relay) = self.relay.as_mut() {
            let _ = relay.kill();
            let _ = relay.wait();
        }
    }
}

struct ClipboardDisplay {
    connected: Arc<AtomicBool>,
    close: mpsc::Sender<()>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl ClipboardDisplay {
    fn open(relay: Command) -> Result<Self> {
        let (close, shutdown) = mpsc::channel();
        let (ready, startup) = mpsc::sync_channel(0);
        let connected = Arc::new(AtomicBool::new(false));
        let connected_worker = connected.clone();
        let worker = thread::Builder::new()
            .name("ubuntu-clipboard-viewer".into())
            .spawn(move || {
                // Linux ties the parent-death signal to the spawning thread.
                // Keep this owner running for the lifetime of both children.
                let mut display = match DisplayProcesses::open(&viewer_path(), relay, true) {
                    Ok(display) => display,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return Ok(());
                    }
                };
                let result = (|| {
                    ensure!(
                        display.connected()?,
                        "The Ubuntu clipboard viewer closed during startup."
                    );
                    connected_worker.store(true, Ordering::Release);
                    if ready.send(Ok(())).is_err() {
                        return Ok(());
                    }
                    while shutdown.recv_timeout(Duration::from_millis(50))
                        == Err(mpsc::RecvTimeoutError::Timeout)
                        && display.connected()?
                    {}
                    Ok(())
                })();
                connected_worker.store(false, Ordering::Release);
                result
            })
            .context("Start the clipboard-enabled Ubuntu display viewer")?;
        let display = Self {
            connected,
            close,
            worker: Some(worker),
        };
        startup
            .recv()
            .context("Connect the Ubuntu clipboard viewer")??;
        Ok(display)
    }

    fn wait(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("The Ubuntu clipboard viewer worker stopped."))??;
        }
        Ok(())
    }
}

impl Drop for ClipboardDisplay {
    fn drop(&mut self) {
        let _ = self.close.send(());
        let _ = self.wait();
    }
}

pub(crate) fn stop_on_parent_death(command: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    // The callback runs between fork and exec, so it only calls Linux syscalls.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}
