pub(crate) const PACKAGE: &str = "python3-gi";

// Use the guest's GIO so desktop Exec expansion and D-Bus activation follow
// its freedesktop implementation. Newer GLib exposes this class in GioUnix.
const GUEST_LAUNCHER: &str = r#"
import os
import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

try:
    gi.require_version("GioUnix", "2.0")
    from gi.repository import GioUnix
    desktop_app_info = GioUnix.DesktopAppInfo
except (ImportError, ValueError):
    desktop_app_info = Gio.DesktopAppInfo

scope, operation, filename, *arguments = sys.argv[1:]
try:
    if scope == "arch":
        # The Arch bus can start Arch services. Start this compatibility
        # executable using the reviewed Exec line instead of guest activation.
        keys = GLib.KeyFile()
        keys.load_from_file(filename, GLib.KeyFileFlags.NONE)
        keys.set_boolean("Desktop Entry", "DBusActivatable", False)
        info = desktop_app_info.new_from_keyfile(keys)
    else:
        info = desktop_app_info.new_from_filename(filename)
except TypeError:
    # PyGObject raises this when GIO cannot load the desktop file.
    info = None
if (info is None or desktop_app_info.get_is_hidden(info)
        or (operation != "link" and desktop_app_info.get_nodisplay(info))):
    sys.exit("The selected Ubuntu application is no longer available.")

def launch_action(action):
    if action not in desktop_app_info.list_actions(info):
        sys.exit("The selected Ubuntu application action is no longer available.")

    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    app_id, suffix = os.path.splitext(os.path.basename(filename))
    if (suffix == ".desktop" and desktop_app_info.get_boolean(info, "DBusActivatable")
            and not app_id.startswith(":") and Gio.dbus_is_name(app_id)):
        # A client exiting during cold D-Bus activation can lose its queued action.
        # Wait for the service to acquire its name before asking GIO to dispatch it.
        bus.call_sync(
            "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "StartServiceByName", GLib.Variant("(su)", (app_id, 0)),
            GLib.VariantType.new("(u)"), Gio.DBusCallFlags.NONE, 10000, None,
        )
    desktop_app_info.launch_action(info, action, Gio.AppLaunchContext.new())
    bus.flush_sync(None)

def launch_uris(uris):
    # The synchronous GIO entry point returns before D-Bus activation replies.
    main = GLib.MainLoop()
    errors = []

    def completed(app, result, _data):
        try:
            Gio.AppInfo.launch_uris_finish(app, result)
        except GLib.Error as error:
            errors.append(error)
        finally:
            main.quit()

    Gio.AppInfo.launch_uris_async(info, uris, Gio.AppLaunchContext.new(), None, completed, None)
    main.run()
    if errors:
        raise errors[0]

if operation == "link":
    # Links travel only over stdin, with the length checked by the host.
    line = sys.stdin.buffer.readline(16386)
    if not line.endswith(b"\n") or len(line) > 16385:
        sys.exit("The application link was incomplete.")
    uris = [line[:-1].decode("utf-8")]
elif operation == "open":
    uris = [Gio.File.new_for_path(path).get_uri() for path in arguments]

try:
    # A spawned application must not hold the launcher's Podman pipes open.
    stdout, stderr = os.dup(1), os.dup(2)
    try:
        with open(os.devnull, "wb") as sink:
            os.dup2(sink.fileno(), 1)
            os.dup2(sink.fileno(), 2)
            if operation == "action":
                launch_action(*arguments)
            else:
                launch_uris(uris)
    finally:
        os.dup2(stdout, 1)
        os.dup2(stderr, 2)
        os.close(stdout)
        os.close(stderr)
except GLib.Error as error:
    sys.exit(f"Could not launch the Ubuntu application. {error.message}")
"#;

pub(crate) enum Request<'a> {
    Open,
    Link,
    Action(&'a str),
}

pub(crate) fn command<'a>(entry: &'a str, request: Request<'a>) -> impl Iterator<Item = &'a str> {
    launch_command("ubuntu", entry, request)
}

pub(crate) fn arch_command<'a>(
    entry: &'a str,
    request: Request<'a>,
) -> impl Iterator<Item = &'a str> {
    launch_command("arch", entry, request)
}

fn launch_command<'a>(
    scope: &'a str,
    entry: &'a str,
    request: Request<'a>,
) -> impl Iterator<Item = &'a str> {
    let (operation, action) = match request {
        Request::Open => ("open", None),
        Request::Link => ("link", None),
        Request::Action(action) => ("action", Some(action)),
    };
    [
        "/usr/bin/timeout",
        "--foreground",
        "--kill-after=2s",
        "15s",
        "/usr/bin/python3",
        "-I",
        "-c",
        GUEST_LAUNCHER,
        scope,
        operation,
        entry,
    ]
    .into_iter()
    .chain(action)
}
