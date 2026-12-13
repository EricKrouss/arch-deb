use std::env;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::ubuntu_release::Release;

pub(crate) const DIRECTORY_PREFIX: &str = "/home/archdeb-app/.arch-deb-wayland.";
pub(crate) const SOCKET: &str = "arch-deb-wayland";

const HELPER: &str = "--ubuntu-host-wayland-helper";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(12);
const FIRST_WINDOW_TIMEOUT: Duration = Duration::from_secs(15);
const LAST_WINDOW_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const STATUS_TIMEOUT: Duration = Duration::from_millis(350);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const OPEN_DIRECTORY: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

pub(crate) struct Session {
    child: Child,
    saw_window: bool,
}

impl Session {
    pub(crate) fn start(
        mut podman: Command,
        id: &str,
        directory: &str,
        release: Release,
    ) -> Result<Self> {
        validate_inputs(id, directory)?;
        // SAFETY: getuid takes no pointers or mutable process state.
        ensure!(
            unsafe { libc::getuid() } != 0,
            "Launch Ubuntu apps as your regular Arch user."
        );
        let executable = env::current_exe().context("Find Arch DEB's Wayland helper")?;
        let child = podman
            .arg("unshare")
            .arg(executable)
            .args([HELPER, id, directory, release.as_str()])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Start the Ubuntu Wayland socket helper")?;
        let mut session = Self {
            child,
            saw_window: false,
        };
        match session.wait_until_ready() {
            Ok(()) => Ok(session),
            Err(error) => {
                session.stop();
                let mut buffer = [0; 4096];
                let count = session
                    .child
                    .stderr
                    .as_mut()
                    .and_then(|stderr| read_pipe(stderr, &mut buffer, STATUS_TIMEOUT).ok())
                    .unwrap_or(0);
                let diagnostic = String::from_utf8_lossy(&buffer[..count]);
                if diagnostic.trim().is_empty() {
                    Err(error)
                } else {
                    Err(error.context(diagnostic.trim().to_owned()))
                }
            }
        }
    }

    fn wait_until_ready(&mut self) -> Result<()> {
        let output = self
            .child
            .stdout
            .as_mut()
            .context("Open the Wayland helper's status pipe")?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut response = Vec::new();
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut chunk = [0; 128];
            let count = read_pipe(output, &mut chunk, remaining)
                .context("Wait for the Ubuntu Wayland listener")?;
            ensure!(count != 0, "The Ubuntu Wayland helper exited during setup.");
            response.extend_from_slice(&chunk[..count]);
            ensure!(
                response.len() <= 128,
                "Invalid Ubuntu Wayland helper response."
            );
            if response.ends_with(b"\n") {
                let line = std::str::from_utf8(&response)?;
                line.strip_prefix("READY ")
                    .and_then(|line| line.strip_suffix('\n'))
                    .filter(|address| valid_address(address))
                    .context("Invalid Ubuntu Wayland listener address.")?;
                return Ok(());
            }
        }
        anyhow::bail!("The Ubuntu Wayland socket did not become ready in time.");
    }

    pub(crate) fn wait_for_window(&mut self) -> Result<()> {
        let deadline = Instant::now() + FIRST_WINDOW_TIMEOUT;
        while self.child.try_wait()?.is_none() {
            if self.has_windows() {
                self.saw_window = true;
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "The Ubuntu app did not open an Arch Wayland window. Try Launch in private X11 window."
            );
            thread::sleep(POLL_INTERVAL);
        }
        anyhow::bail!("The Ubuntu app's Arch Wayland connection closed during launch.");
    }

    pub(crate) fn wait(&mut self) {
        let mut deadline = Instant::now()
            + if self.saw_window {
                LAST_WINDOW_TIMEOUT
            } else {
                FIRST_WINDOW_TIMEOUT
            };
        while matches!(self.child.try_wait(), Ok(None)) {
            if self.has_windows() {
                self.saw_window = true;
                deadline = Instant::now() + LAST_WINDOW_TIMEOUT;
            } else if Instant::now() >= deadline {
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub(crate) fn has_windows(&mut self) -> bool {
        // A background desktop service can stay connected without owning a window.
        // Ask the relay for the live xdg-shell windows.
        let (Some(input), Some(output)) = (self.child.stdin.as_mut(), self.child.stdout.as_mut())
        else {
            return false;
        };
        let mut reply = [0];
        if input.write_all(b"?").is_ok()
            && read_pipe(output, &mut reply, STATUS_TIMEOUT).is_ok_and(|count| count == 1)
        {
            matches!(reply, [b'1'])
        } else {
            // A timed-out stream cannot be reused. A late reply would describe
            // an older request and could keep the release open incorrectly.
            self.stop();
            false
        }
    }

    fn stop(&mut self) {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while matches!(self.child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                // SAFETY: the child is still ours and was placed in its own group.
                unsafe { libc::killpg(self.child.id() as libc::pid_t, libc::SIGKILL) };
                let _ = self.child.wait();
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

fn read_pipe(
    pipe: &mut (impl Read + AsRawFd),
    buffer: &mut [u8],
    timeout: Duration,
) -> io::Result<usize> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut poll = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll references one initialized stack entry for this call.
        let ready = unsafe { libc::poll(&mut poll, 1, remaining.as_millis() as i32 + 1) };
        match ready {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "No response from the Ubuntu Wayland helper",
                ));
            }
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted || Instant::now() >= deadline {
                    return Err(error);
                }
            }
            _ => return pipe.read(buffer),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn run_helper(id: &str, directory: &str, release: Release) -> Result<()> {
    let leaf = validate_inputs(id, directory)?;
    require_rootless_namespace()?;
    let podman = MountedContainer::new(id)?;
    let mount = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_DIRECTORY)
        .open(&podman.path)?;
    let home = open_directory(&mount, c"home")?;
    let app_home = open_directory(&home, c"archdeb-app")?;
    let leaf = std::ffi::CString::new(leaf)?;
    let endpoint =
        open_directory(&app_home, &leaf).context("Open the private Ubuntu Wayland directory")?;
    let owner = endpoint.metadata()?;
    let (uid, gid) = podman.app_owner()?;
    ensure!(
        owner.mode() & 0o7777 == 0o700 && owner.uid() == uid && owner.gid() == gid,
        "The Ubuntu Wayland directory has unexpected permissions."
    );
    let address = format!(
        "/proc/{}/fd/{}/{SOCKET}",
        std::process::id(),
        endpoint.as_raw_fd()
    );
    // SAFETY: the helper has no other threads before registering the listener.
    let mask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(&address);
    // SAFETY: restore the process umask after binding, before starting the relay.
    unsafe { libc::umask(mask) };
    let listener = listener.context("Bind the private Ubuntu Wayland socket")?;
    let metadata = fs::symlink_metadata(&address)?;
    let socket = SocketPath {
        address,
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    ensure!(
        metadata.file_type().is_socket()
            && metadata.uid() == 0
            && metadata.mode() & 0o7777 == 0o600,
        "The Ubuntu Wayland socket has unexpected permissions."
    );
    ensure!(
        listener.local_addr()?.as_pathname() == Some(Path::new(&socket.address)),
        "The Ubuntu Wayland listener has an unexpected address."
    );
    let socket_inode = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&socket.address)?;
    ensure!(
        socket.matches(&socket_inode.metadata()?),
        "The Ubuntu Wayland socket changed during setup."
    );
    let registration = crate::ubuntu_wayland_context::register(listener, release)?;
    ensure!(
        socket.matches(&fs::symlink_metadata(&socket.address)?),
        "The Ubuntu Wayland socket changed before it could be granted."
    );
    // SAFETY: socket_inode holds the verified inode, and AT_EMPTY_PATH uses it
    // directly without re-traversing a guest-writable path.
    let ownership = unsafe {
        libc::fchownat(
            socket_inode.as_raw_fd(),
            c"".as_ptr(),
            uid,
            gid,
            libc::AT_EMPTY_PATH,
        )
    };
    if ownership != 0 {
        return Err(io::Error::last_os_error())
            .context("Grant Wayland access to the Ubuntu application user");
    }
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "READY {}", socket.address)?;
    stdout.flush()?;
    let mut stdin = io::stdin().lock();
    let mut request = [0];
    while stdin.read(&mut request)? != 0 {
        ensure!(request == *b"?", "Invalid Ubuntu Wayland status request.");
        stdout.write_all(if registration.has_windows() {
            b"1"
        } else {
            b"0"
        })?;
        stdout.flush()?;
    }
    drop(registration);
    Ok(())
}

fn validate_inputs<'a>(id: &str, directory: &'a str) -> Result<&'a str> {
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "Invalid Ubuntu container identifier."
    );
    ensure!(
        directory
            .strip_prefix(DIRECTORY_PREFIX)
            .is_some_and(|suffix| {
                suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }),
        "Invalid Ubuntu Wayland directory."
    );
    Ok(&directory["/home/archdeb-app/".len()..])
}

fn require_rootless_namespace() -> Result<()> {
    let maps_root = |map| -> Result<bool> {
        let ranges = fs::read_to_string(map)?;
        Ok(ranges.lines().next().is_some_and(|range| {
            let mut columns = range.split_whitespace();
            columns.next() == Some("0")
                && columns
                    .next()
                    .and_then(|outer| outer.parse::<u32>().ok())
                    .is_some_and(|outer| outer != 0)
                && columns.next() == Some("1")
        }))
    };
    // SAFETY: geteuid takes no pointers or mutable process state.
    ensure!(
        unsafe { libc::geteuid() } == 0
            && maps_root("/proc/self/uid_map")?
            && maps_root("/proc/self/gid_map")?,
        "The Ubuntu Wayland helper requires a rootless Podman user namespace."
    );
    Ok(())
}

fn open_directory(parent: &File, child: &std::ffi::CStr) -> Result<File> {
    // SAFETY: parent and child live for the call. On success this owns a new fd.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            child.as_ptr(),
            libc::O_RDONLY | OPEN_DIRECTORY,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .context("Open a directory in the Ubuntu root filesystem");
    }
    // SAFETY: openat returned a valid newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

struct SocketPath {
    address: String,
    device: u64,
    inode: u64,
}

impl SocketPath {
    fn matches(&self, metadata: &Metadata) -> bool {
        metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.address).is_ok_and(|metadata| self.matches(&metadata)) {
            let _ = fs::remove_file(&self.address);
        }
    }
}

struct MountedContainer<'a> {
    id: &'a str,
    graph: PathBuf,
    run: PathBuf,
    pid: u32,
    path: PathBuf,
}

impl<'a> MountedContainer<'a> {
    fn new(id: &'a str) -> Result<Self> {
        let storage = |name| {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .context("Podman did not identify its rootless storage directory.")
        };
        let mut container = Self {
            id,
            graph: storage("CONTAINERS_GRAPHROOT")?,
            run: storage("CONTAINERS_RUNROOT")?,
            pid: 0,
            path: PathBuf::new(),
        };
        let status = container.output(&[
            "container", "inspect", "--format",
            "{{.State.Pid}} {{.HostConfig.UsernsMode}} {{index .Config.Labels \"org.archdeb.environment\"}}",
            id,
        ])?;
        let mut values = status.split_whitespace();
        container.pid = values
            .next()
            .and_then(|pid| pid.parse().ok())
            .filter(|pid| *pid > 1)
            .context("The Ubuntu container is not running.")?;
        ensure!(
            values.next() == Some("private")
                && matches!(
                    values.next(),
                    Some("ubuntu-22.04" | "ubuntu-24.04" | "ubuntu-26.04")
                )
                && values.next().is_none(),
            "The Wayland helper requires a managed, isolated Ubuntu container."
        );
        let path = PathBuf::from(container.output(&["mount", id])?.trim());
        container.path = path;
        ensure!(
            container.path.is_absolute()
                && container.path != container.graph
                && container.path.starts_with(&container.graph),
            "Podman returned an invalid Ubuntu root filesystem path."
        );
        Ok(container)
    }

    fn command(&self) -> Command {
        let mut podman = Command::new("/usr/bin/podman");
        podman
            .arg("--remote=false")
            .arg("--root")
            .arg(&self.graph)
            .arg("--runroot")
            .arg(&self.run);
        podman
    }

    fn output(&self, args: &[&str]) -> Result<String> {
        let output = self.command().args(args).stdin(Stdio::null()).output()?;
        ensure!(
            output.status.success(),
            "Podman could not prepare the Ubuntu Wayland socket: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn app_owner(&self) -> Result<(u32, u32)> {
        let ids = self.output(&[
            "exec",
            "--user",
            "archdeb-app",
            self.id,
            "/bin/sh",
            "-ec",
            "/usr/bin/id -u; /usr/bin/id -g",
        ])?;
        let mut ids = ids.split_whitespace().map(str::parse::<u32>);
        let uid = ids
            .next()
            .transpose()?
            .context("Missing Ubuntu app user ID.")?;
        let gid = ids
            .next()
            .transpose()?
            .context("Missing Ubuntu app group ID.")?;
        ensure!(
            (1000..65534).contains(&uid) && (1000..65534).contains(&gid) && ids.next().is_none(),
            "Invalid Ubuntu app identity."
        );
        let translated = |map, inner| -> Result<u32> {
            let contents = fs::read_to_string(format!("/proc/{}/{map}", self.pid))?;
            // Podman reports --userns=nomap as "private" in inspect. Check the
            // actual kernel maps for a mapping of the Arch user's outer ID 0.
            ensure!(
                map_excludes_arch_user(&contents),
                "The Ubuntu container maps the Arch user's identity."
            );
            map_id(&contents, inner)
                .filter(|mapped| *mapped != 0)
                .context("The Ubuntu app identity is not mapped by rootless Podman.")
        };
        Ok((translated("uid_map", uid)?, translated("gid_map", gid)?))
    }
}

impl Drop for MountedContainer<'_> {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = self
                .command()
                .args(["unmount", self.id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn map_excludes_arch_user(contents: &str) -> bool {
    !contents.is_empty()
        && contents.lines().all(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(|outer| outer.parse::<u32>().ok())
                .is_some_and(|outer| outer != 0)
        })
}

fn map_id(contents: &str, inner: u32) -> Option<u32> {
    contents.lines().find_map(|line| {
        let mut values = line.split_whitespace().map(str::parse::<u32>);
        let (first, parent, count) = (
            values.next()?.ok()?,
            values.next()?.ok()?,
            values.next()?.ok()?,
        );
        let offset = inner.checked_sub(first)?;
        (offset < count && values.next().is_none())
            .then(|| parent.checked_add(offset))
            .flatten()
    })
}

fn valid_address(address: &str) -> bool {
    let parts = address.split('/').collect::<Vec<_>>();
    let ["", "proc", pid, "fd", fd, SOCKET] = parts.as_slice() else {
        return false;
    };
    pid.bytes().all(|byte| byte.is_ascii_digit())
        && pid.parse::<u32>().is_ok_and(|pid| pid > 1)
        && fd.bytes().all(|byte| byte.is_ascii_digit())
        && fd.parse::<u32>().is_ok_and(|fd| fd >= 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reads_current_status_from_the_helper() -> Result<()> {
        let child = Command::new("/bin/bash")
            .args(["-ec", "echo 'READY /proc/123/fd/42/arch-deb-wayland'; read -r -n 1; printf 0; read -r -n 1; printf 1; read -r -n 1; printf 0; read -r -n 1 || :"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut session = Session {
            child,
            saw_window: false,
        };
        session.wait_until_ready()?;
        assert!(!session.has_windows());
        session.wait_for_window()?;
        assert!(session.saw_window);
        assert!(!session.has_windows());
        session.stop();
        assert!(
            session
                .child
                .try_wait()?
                .is_some_and(|status| status.success())
        );
        Ok(())
    }

    #[test]
    fn helper_validates_paths_and_parent_namespace_ids() {
        let id = "a".repeat(64);
        assert_eq!(
            validate_inputs(&id, &format!("{DIRECTORY_PREFIX}aQ17tU28")).unwrap(),
            ".arch-deb-wayland.aQ17tU28"
        );
        assert!(validate_inputs(&id, &format!("{DIRECTORY_PREFIX}123/4567")).is_err());
        assert!(validate_inputs(&id, &format!("{DIRECTORY_PREFIX}..abcdef")).is_err());
        assert!(validate_inputs("../bad", &format!("{DIRECTORY_PREFIX}aQ17tU28")).is_err());
        assert!(valid_address("/proc/123/fd/42/arch-deb-wayland"));
        assert!(!valid_address("/proc/self/fd/42/arch-deb-wayland"));
        assert!(!valid_address("/proc/123/fd/../arch-deb-wayland"));
        assert_eq!(map_id("0 1 1000\n1000 9000 50\n", 1000), Some(9000));
        assert_eq!(map_id("0 1 1000\n1000 9000 50\n", 1049), Some(9049));
        assert_eq!(map_id("0 1 1000\n1000 9000 50\n", 1050), None);
        assert!(map_excludes_arch_user("0 1 65536\n"));
        assert!(!map_excludes_arch_user("0 1 1000\n1000 0 1\n"));
    }
}
