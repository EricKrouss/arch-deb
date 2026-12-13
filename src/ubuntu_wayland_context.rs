use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1::WpSecurityContextManagerV1,
    wp_security_context_v1::WpSecurityContextV1,
};

use wl_proxy::baseline::Baseline;
use wl_proxy::client::ClientHandler;
use wl_proxy::object::{Object, ObjectCoreApi, ObjectRcUtils};
use wl_proxy::protocols::ObjectInterface;
use wl_proxy::protocols::wayland::wl_display::{WlDisplay, WlDisplayError, WlDisplayHandler};
use wl_proxy::protocols::wayland::wl_registry::{WlRegistry, WlRegistryHandler};
use wl_proxy::protocols::wayland::wl_surface::WlSurface;
use wl_proxy::protocols::xdg_shell::xdg_surface::{XdgSurface, XdgSurfaceHandler};
use wl_proxy::protocols::xdg_shell::xdg_toplevel::{XdgToplevel, XdgToplevelHandler};
use wl_proxy::protocols::xdg_shell::xdg_wm_base::{XdgWmBase, XdgWmBaseHandler};
use wl_proxy::state::{Destructor, State};

use crate::ubuntu_release::Release;

const MANAGER: &str = "wp_security_context_manager_v1";
const UBUNTU_APP_ID: &str = "org.archdeb.Ubuntu";
const ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CLIENTS: usize = 48;

// Ordinary windows, focused input and software buffers. GTK also requires
// the core data device. Global data control and GPU sharing stay private.
const APPLICATION_GLOBALS: &[&str] = &[
    "wl_compositor",
    "wl_data_device_manager",
    "wl_fixes",
    "wl_output",
    "wl_seat",
    "wl_shm",
    "wl_subcompositor",
    "wp_cursor_shape_manager_v1",
    "wp_fractional_scale_manager_v1",
    "wp_presentation",
    "wp_viewporter",
    "xdg_activation_v1",
    "xdg_toplevel_icon_manager_v1",
    "xdg_wm_base",
    "zxdg_decoration_manager_v1",
    "zxdg_output_manager_v1",
    "zwp_tablet_manager_v2",
    "zwp_text_input_manager_v3",
];

/// Closing the relay disconnects the guest listener and all active clients.
#[derive(Debug)]
pub(crate) struct SecurityContext {
    stop: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    connected: Arc<AtomicBool>,
    windows: Arc<AtomicUsize>,
}

impl SecurityContext {
    fn has_connections(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub(crate) fn has_windows(&self) -> bool {
        self.windows.load(Ordering::Acquire) != 0
    }
}

impl Drop for SecurityContext {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) fn available() -> bool {
    compositor_path().is_some()
}

pub(crate) fn register(listener: UnixListener, release: Release) -> Result<SecurityContext> {
    let compositor = compositor_path().context("Arch's Wayland display is unavailable.")?;
    let launchers = crate::desktop_install::user_directory("XDG_DATA_HOME", ".local/share")
        .ok()
        .map(|data| (data, release));
    register_on(&compositor, listener, launchers)
}

fn compositor_path() -> Option<PathBuf> {
    let display = PathBuf::from(env::var_os("WAYLAND_DISPLAY")?);
    let path = if display.is_absolute() {
        display
    } else {
        let mut components = display.components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            return None;
        }
        let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?);
        if !runtime.is_absolute() {
            return None;
        }
        runtime.join(display)
    };
    fs::metadata(&path)
        .is_ok_and(|metadata| metadata.file_type().is_socket())
        .then_some(path)
}

fn register_on(
    compositor: &Path,
    listener: UnixListener,
    launchers: Option<(PathBuf, Release)>,
) -> Result<SecurityContext> {
    let address = listener.local_addr()?;
    let endpoint = address
        .as_pathname()
        .filter(|path| path.is_absolute())
        .context("The Ubuntu Wayland listener must use an absolute socket path.")?;
    listener.set_nonblocking(true)?;
    let upstream = upstream(compositor)?;
    let (stop, cancel) = UnixStream::pair().context("Create the Wayland session close signal")?;
    let connected = Arc::new(AtomicBool::new(false));
    let worker_connected = Arc::clone(&connected);
    let windows = Arc::new(AtomicUsize::new(0));
    let window_factory = WindowFactory {
        windows: Arc::clone(&windows),
        launchers: launchers.map(Arc::new),
    };
    let worker = thread::Builder::new()
        .name("ubuntu-wayland-proxy".into())
        .spawn(move || {
            let _ = serve(
                listener,
                &cancel,
                &upstream.path,
                &worker_connected,
                window_factory,
            );
            worker_connected.store(false, Ordering::Release);
            drop(upstream);
        })
        .context("Start the private Ubuntu Wayland proxy")?;
    let context = SecurityContext {
        stop: Some(stop),
        worker: Some(worker),
        connected,
        windows,
    };
    {
        let probe = connect(endpoint).context("Check the Ubuntu Wayland proxy")?;
        ensure_scope(&probe.3)?;
    }
    let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
    while context.has_connections() {
        ensure!(
            Instant::now() < deadline,
            "The Wayland proxy did not release its startup probe."
        );
        thread::sleep(Duration::from_millis(2));
    }
    Ok(context)
}

struct Upstream {
    path: PathBuf,
    _security_context: Option<(UnixStream, TempDir)>,
}

fn upstream(compositor: &Path) -> Result<Upstream> {
    let (connection, registry, mut queue, mut state) = connect(compositor)?;
    let manager = state
        .globals
        .iter()
        .find_map(|(&number, (interface, version))| {
            (interface == MANAGER && *version >= 1).then_some(number)
        });
    let Some(manager) = manager else {
        return Ok(Upstream {
            path: compositor.to_owned(),
            _security_context: None,
        });
    };
    // This socket stays on Arch. Only the filtering proxy connects to it.
    let directory = tempfile::Builder::new()
        .prefix("ad-wl-upstream-")
        .tempdir()?;
    let path = directory.path().join("wayland");
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    let (lifetime, close) =
        UnixStream::pair().context("Create the Wayland context close signal")?;
    let handle = queue.handle();
    let manager: WpSecurityContextManagerV1 = registry.bind(manager, 1, &handle, ());
    let context = manager.create_listener(listener.as_fd(), close.as_fd(), &handle, ());
    context.set_sandbox_engine("org.archdeb".to_owned());
    context.set_app_id(UBUNTU_APP_ID.to_owned());
    context.commit();
    context.destroy();
    manager.destroy();
    roundtrip(&connection, &mut queue, &mut state)
        .context("Register Wayland security context with the Arch compositor")?;
    Ok(Upstream {
        path,
        _security_context: Some((lifetime, directory)),
    })
}

fn ensure_scope(state: &RegistryState) -> Result<()> {
    for (interface, _) in state.globals.values() {
        ensure!(
            APPLICATION_GLOBALS.contains(&interface.as_str()),
            "The Ubuntu Wayland proxy unexpectedly exposes {interface}."
        );
    }
    ensure!(
        [
            "wl_compositor",
            "wl_data_device_manager",
            "wl_shm",
            "xdg_wm_base"
        ]
        .into_iter()
        .all(|required| state
            .globals
            .values()
            .any(|(interface, _)| interface == required)),
        "The Ubuntu Wayland proxy cannot open application windows."
    );
    Ok(())
}

struct FilteredClient {
    state: Rc<State>,
    _cleanup: Destructor,
}

fn serve(
    listener: UnixListener,
    cancel: &UnixStream,
    upstream: &Path,
    connected: &AtomicBool,
    windows: WindowFactory,
) -> Result<()> {
    let mut clients = Vec::<FilteredClient>::new();
    loop {
        clients
            .retain(|client| client.state.is_not_destroyed() && client.state.before_poll().is_ok());
        connected.store(!clients.is_empty(), Ordering::Release);
        let mut poll = Vec::with_capacity(2 + clients.len());
        poll.push(poll_read(cancel.as_raw_fd()));
        poll.push(poll_read(listener.as_raw_fd()));
        poll.extend(
            clients
                .iter()
                .map(|client| poll_read(client.state.poll_fd().as_raw_fd())),
        );
        let ready = unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as libc::nfds_t, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if poll[0].revents != 0 {
            return Ok(());
        }
        for (client, ready) in clients.iter().zip(&poll[2..]) {
            if ready.revents != 0 {
                let _ = client.state.dispatch_available();
            }
        }
        if poll[1].revents != 0 {
            match listener.accept() {
                Ok((socket, _)) if clients.len() < MAX_CLIENTS => {
                    if let Ok(client) = accept_client(socket, upstream, windows.clone()) {
                        clients.push(client);
                    }
                }
                Ok(_) => (),
                Err(error)
                    if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn poll_read(fd: libc::c_int) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn accept_client(
    socket: UnixStream,
    upstream: &Path,
    windows: WindowFactory,
) -> Result<FilteredClient> {
    socket.set_nonblocking(true)?;
    let server = Rc::new(OwnedFd::from(connect_local(upstream)?));
    let state = State::builder(Baseline::V6)
        .with_server_fd(&server)
        .build()
        .map_err(|error| anyhow::anyhow!("Create Wayland proxy state: {error}"))?;
    let cleanup = state.create_destructor();
    let client = state
        .add_client(&Rc::new(socket.into()))
        .map_err(|error| anyhow::anyhow!("Accept Wayland proxy client: {error}"))?;
    client.set_handler(Disconnect {
        _cleanup: state.create_destructor(),
    });
    client.display().set_handler(windows);
    Ok(FilteredClient {
        state,
        _cleanup: cleanup,
    })
}

struct Disconnect {
    _cleanup: Destructor,
}
impl ClientHandler for Disconnect {}

#[derive(Clone)]
struct WindowFactory {
    windows: Arc<AtomicUsize>,
    launchers: Option<Arc<(PathBuf, Release)>>,
}

impl WlDisplayHandler for WindowFactory {
    fn handle_get_registry(&mut self, display: &Rc<WlDisplay>, registry: &Rc<WlRegistry>) {
        registry.set_handler(ApplicationRegistry {
            windows: self.clone(),
            announced: BTreeMap::new(),
        });
        display.send_get_registry(registry);
    }
}

struct ApplicationRegistry {
    windows: WindowFactory,
    announced: BTreeMap<u32, (ObjectInterface, u32)>,
}

impl WlRegistryHandler for ApplicationRegistry {
    fn handle_bind(&mut self, registry: &Rc<WlRegistry>, name: u32, id: Rc<dyn Object>) {
        if self
            .announced
            .get(&name)
            .is_some_and(|&(interface, version)| {
                interface == id.interface() && (1..=version).contains(&id.version())
            })
        {
            if let Some(shell) = id.try_downcast::<XdgWmBase>() {
                shell.set_handler(self.windows.clone());
            }
            registry.send_bind(name, id);
        } else if let Some(client) = registry.client() {
            client.display().send_error(
                registry.clone(),
                WlDisplayError::INVALID_OBJECT.0,
                "This global is unavailable to Ubuntu applications.",
            );
        }
    }

    fn handle_global(
        &mut self,
        registry: &Rc<WlRegistry>,
        name: u32,
        interface: ObjectInterface,
        version: u32,
    ) {
        if version != 0 && APPLICATION_GLOBALS.contains(&interface.name()) {
            let version = version.min(interface.xml_version());
            self.announced.insert(name, (interface, version));
            registry.send_global(name, interface, version);
        }
    }

    fn handle_global_remove(&mut self, registry: &Rc<WlRegistry>, name: u32) {
        if self.announced.remove(&name).is_some() {
            registry.send_global_remove(name);
        }
    }
}

impl XdgWmBaseHandler for WindowFactory {
    fn handle_get_xdg_surface(
        &mut self,
        shell: &Rc<XdgWmBase>,
        surface: &Rc<XdgSurface>,
        base: &Rc<WlSurface>,
    ) {
        surface.set_handler(self.clone());
        shell.send_get_xdg_surface(surface, base);
    }
}

impl XdgSurfaceHandler for WindowFactory {
    fn handle_get_toplevel(&mut self, surface: &Rc<XdgSurface>, toplevel: &Rc<XdgToplevel>) {
        if surface.try_send_get_toplevel(toplevel).is_ok() {
            toplevel.set_handler(ApplicationWindow {
                window: Some(OpenWindow::new(&self.windows)),
                launchers: self.launchers.clone(),
            });
        }
    }
}

struct OpenWindow(Arc<AtomicUsize>);

impl OpenWindow {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for OpenWindow {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ApplicationWindow {
    window: Option<OpenWindow>,
    launchers: Option<Arc<(PathBuf, Release)>>,
}

impl XdgToplevelHandler for ApplicationWindow {
    fn handle_destroy(&mut self, toplevel: &Rc<XdgToplevel>) {
        drop(self.window.take());
        toplevel.send_destroy();
    }

    fn handle_set_app_id(&mut self, toplevel: &Rc<XdgToplevel>, app_id: &str) {
        let scoped = scoped_app_id(app_id);
        let launcher = self.launchers.as_deref().and_then(|(data, release)| {
            (scoped != UBUNTU_APP_ID)
                .then(|| crate::ubuntu_menu::wayland_launcher_id(data, *release, app_id))
                .flatten()
        });
        toplevel.send_set_app_id(launcher.as_deref().unwrap_or(&scoped));
    }
}

fn scoped_app_id(app_id: &str) -> std::borrow::Cow<'_, str> {
    if app_id.len() > 128
        || !app_id.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
    {
        return UBUNTU_APP_ID.into();
    }
    if app_id == UBUNTU_APP_ID
        || app_id
            .strip_prefix(UBUNTU_APP_ID)
            .is_some_and(|suffix| suffix.starts_with('.'))
    {
        app_id.into()
    } else {
        format!("{UBUNTU_APP_ID}.{app_id}").into()
    }
}

fn connect_local(path: &Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Invalid Wayland socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (destination, &source) in address.sun_path.iter_mut().zip(bytes) {
        *destination = source as libc::c_char;
    }
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let result = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            std::ptr::from_ref(&address).cast(),
            len as libc::socklen_t,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket.into())
}

type RegistryConnection = (
    Connection,
    wl_registry::WlRegistry,
    EventQueue<RegistryState>,
    RegistryState,
);

fn connect(path: &Path) -> Result<RegistryConnection> {
    let stream = connect_local(path).context("Connect to the Wayland display socket")?;
    let connection = Connection::from_socket(stream)?;
    let mut queue = connection.new_event_queue();
    let mut state = RegistryState::default();
    let registry = connection.display().get_registry(&queue.handle(), ());
    roundtrip(&connection, &mut queue, &mut state)?;
    Ok((connection, registry, queue, state))
}

fn roundtrip(
    connection: &Connection,
    queue: &mut EventQueue<RegistryState>,
    state: &mut RegistryState,
) -> Result<()> {
    let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
    state.synced = false;
    connection.display().sync(&queue.handle(), ());
    while !state.synced {
        ensure!(
            Instant::now() < deadline,
            "The Wayland compositor did not respond in time."
        );
        queue.dispatch_pending(state)?;
        ensure!(
            !state.oversized,
            "The Wayland compositor sent too many globals."
        );
        if state.synced {
            break;
        }
        let events = match connection.flush() {
            Ok(()) => libc::POLLIN,
            Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                libc::POLLIN | libc::POLLOUT
            }
            Err(error) => return Err(error.into()),
        };
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        let mut poll = libc::pollfd {
            fd: read.connection_fd().as_raw_fd(),
            events,
            revents: 0,
        };
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32
            + 1;
        let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if poll.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
            match read.read() {
                Ok(_) => (),
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => (),
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct RegistryState {
    globals: BTreeMap<u32, (String, u32)>,
    synced: bool,
    oversized: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface.len() <= 128 && state.globals.len() < 1024 {
                    state.globals.insert(name, (interface, version));
                } else {
                    state.oversized = true;
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.remove(&name);
            }
            _ => (),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for RegistryState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

delegate_noop!(RegistryState: WpSecurityContextManagerV1);
delegate_noop!(RegistryState: WpSecurityContextV1);

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_client::protocol::{wl_compositor, wl_surface};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    delegate_noop!(RegistryState: ignore wl_compositor::WlCompositor);
    delegate_noop!(RegistryState: ignore wl_surface::WlSurface);
    delegate_noop!(RegistryState: ignore xdg_wm_base::XdgWmBase);
    delegate_noop!(RegistryState: ignore xdg_surface::XdgSurface);
    delegate_noop!(RegistryState: ignore xdg_toplevel::XdgToplevel);

    #[test]
    fn app_ids_stay_in_the_ubuntu_namespace() {
        let scoped = "org.archdeb.Ubuntu.org.gnome.Calculator";
        assert_eq!(scoped_app_id("org.gnome.Calculator"), scoped);
        assert_eq!(scoped_app_id(scoped), scoped);
        assert_eq!(scoped_app_id("org.archdeb.Ubuntu"), UBUNTU_APP_ID);
        assert_eq!(
            scoped_app_id("org.archdeb.Ubuntu2"),
            "org.archdeb.Ubuntu.org.archdeb.Ubuntu2"
        );
        assert_eq!(scoped_app_id("org.archdeb.Ubuntu../path"), UBUNTU_APP_ID);
        assert_eq!(scoped_app_id(""), UBUNTU_APP_ID);
        assert_eq!(scoped_app_id(&"a".repeat(129)), UBUNTU_APP_ID);
    }

    #[test]
    fn restricted_context_requires_app_windows_and_refuses_privileged_globals() -> Result<()> {
        let mut state = RegistryState::default();
        assert!(ensure_scope(&state).is_err());
        for (index, name) in ["xdg_wm_base", "wl_seat", "wl_compositor", "wl_shm"]
            .into_iter()
            .enumerate()
        {
            state.globals.insert(index as u32, (name.to_owned(), 1));
        }
        assert!(ensure_scope(&state).is_err());
        state
            .globals
            .insert(4, ("wl_data_device_manager".to_owned(), 3));
        ensure_scope(&state)?;
        for interface in [
            MANAGER,
            "ext_data_control_manager_v1",
            "kde_output_management_v2",
            "zwlr_screencopy_manager_v1",
            "zwp_linux_dmabuf_v1",
        ] {
            state.globals.insert(5, (interface.to_owned(), 1));
            assert!(ensure_scope(&state).is_err(), "{interface}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable Wayland compositor that supports security contexts"]
    fn compositor_restricts_new_connections_and_revokes_the_listener() -> Result<()> {
        let path = env::var_os("ARCH_DEB_WAYLAND_QA_DISPLAY")
            .context("Choose the disposable compositor socket")?;
        let directory = tempfile::Builder::new()
            .prefix("ad-wl-")
            .tempdir_in("/tmp")?;
        let endpoint = directory.path().join("restricted");
        let context = register_on(Path::new(&path), UnixListener::bind(&endpoint)?, None)?;
        assert!(!context.has_connections());
        let (connection, registry, mut queue, mut probe) = connect(&endpoint)?;
        ensure_scope(&probe)?;
        assert!(context.has_connections());
        assert!(!context.has_windows());

        let first = toplevel(&registry, &queue, &probe)?;
        roundtrip(&connection, &mut queue, &mut probe)?;
        assert!(context.has_windows());
        {
            let (other, registry, mut queue, mut probe) = connect(&endpoint)?;
            let _second = toplevel(&registry, &queue, &probe)?;
            roundtrip(&other, &mut queue, &mut probe)?;
            assert_eq!(context.windows.load(Ordering::Acquire), 2);
            first.destroy();
        }
        // Process the explicit destroy while the first (now idle) client
        // stays connected. The other disconnects with its window still live.
        roundtrip(&connection, &mut queue, &mut probe)?;
        let deadline = Instant::now() + Duration::from_secs(1);
        while context.has_windows() {
            ensure!(
                Instant::now() < deadline,
                "The relay retained a destroyed window."
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(context.has_connections());

        drop(context);
        assert!(roundtrip(&connection, &mut queue, &mut probe).is_err());
        let deadline = Instant::now() + Duration::from_secs(1);
        while UnixStream::connect(&endpoint).is_ok() {
            ensure!(
                Instant::now() < deadline,
                "The Wayland listener stayed active after closing its context."
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn toplevel(
        registry: &wl_registry::WlRegistry,
        queue: &EventQueue<RegistryState>,
        state: &RegistryState,
    ) -> Result<xdg_toplevel::XdgToplevel> {
        let global_name = |wanted| {
            state
                .globals
                .iter()
                .find_map(|(&name, (interface, _))| (interface == wanted).then_some(name))
                .context("Find test window protocol")
        };
        let handle = queue.handle();
        let compositor: wl_compositor::WlCompositor =
            registry.bind(global_name("wl_compositor")?, 1, &handle, ());
        let shell: xdg_wm_base::XdgWmBase =
            registry.bind(global_name("xdg_wm_base")?, 1, &handle, ());
        let surface = compositor.create_surface(&handle, ());
        Ok(shell
            .get_xdg_surface(&surface, &handle, ())
            .get_toplevel(&handle, ()))
    }
}
