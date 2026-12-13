use std::io::Write;
use std::process::Stdio;

use anyhow::{Context, Result, ensure};

use super::{
    DISPLAY_DIRECTORY, DisplayEndpoint, Guest, State, private_guest_directory,
    require_configuration_clear,
};

const PACKAGES: &[&str] = &["python3-gi", "gir1.2-secret-1"];

pub(super) const MAX_PASSPHRASE_BYTES: usize = 1024;

const UNLOCK: &str = r#"
import os
import sys

import gi
gi.require_version('Secret', '1')
from gi.repository import Gio, GLib, Secret

PATH = '/org/freedesktop/secrets'
SERVICE = 'org.freedesktop.Secret.Service'
INTERNAL = 'org.gnome.keyring.InternalUnsupportedGuiltRiddenInterface'
LIMIT = int(sys.argv[1])

def unlock():
    runtime = os.environ['XDG_RUNTIME_DIR']
    if os.environ.get('DBUS_SESSION_BUS_ADDRESS') != f'unix:path={runtime}/bus':
        return False
    service = Secret.Service.get_sync(Secret.ServiceFlags.OPEN_SESSION, None)
    if service.get_session_algorithms() != 'dh-ietf1024-sha256-aes128-cbc-pkcs7':
        return False
    bus = service.get_connection()
    owner = service.get_name_owner()
    if not owner or not owner.startswith(':'):
        return False

    # Keep the encrypted session, alias lookup and unlock bound to the same daemon.
    pid, = bus.call_sync(
        'org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
        'GetConnectionUnixProcessID', GLib.Variant('(s)', (owner,)),
        GLib.VariantType.new('(u)'), Gio.DBusCallFlags.NO_AUTO_START, 3000, None,
    ).unpack()
    with open(f'/proc/{pid}/cmdline', 'rb') as process:
        argv = process.read(8192).split(b'\0')
    expected = [b'/usr/bin/gnome-keyring-daemon', b'--foreground', b'--components=secrets',
                os.fsencode(f'--control-directory={runtime}/keyring'), b'']
    if argv != expected:
        return False

    def call(path, interface, method, parameters, reply):
        return bus.call_sync(owner, path, interface, method, parameters,
                             GLib.VariantType.new(reply), Gio.DBusCallFlags.NO_AUTO_START, 3000, None)

    collection, = call(PATH, SERVICE, 'ReadAlias', GLib.Variant('(s)', ('default',)), '(o)').unpack()
    prefix = PATH + '/collection/'
    if not collection.startswith(prefix):
        return False
    identifier = collection[len(prefix):]
    if not identifier or identifier == 'session' or '/' in identifier:
        return False

    passphrase = sys.stdin.buffer.read(LIMIT + 1)
    if not passphrase or len(passphrase) > LIMIT or b'\0' in passphrase:
        return False
    secret = Secret.Value.new(passphrase.decode('utf-8'), len(passphrase), 'text/plain')
    del passphrase
    encrypted = service.encode_dbus_secret(secret)
    del secret
    if encrypted is None:
        return False
    args = GLib.Variant.new_tuple(GLib.Variant('o', collection), encrypted)
    call(PATH, INTERNAL, 'UnlockWithMasterPassword', args, '()')
    locked, = call(collection, 'org.freedesktop.DBus.Properties', 'Get',
                   GLib.Variant('(ss)', ('org.freedesktop.Secret.Collection', 'Locked')), '(v)').unpack()
    return locked is False

try:
    success = unlock()
except (AttributeError, GLib.Error, OSError, TypeError, ValueError):
    success = False
sys.exit(0 if success else 1)
"#;

pub(super) fn prepare(
    guest: &Guest,
    state: &State,
    refreshed: bool,
    progress: &impl Fn(&str),
) -> Result<bool> {
    let installed = guest.packages()?;
    if PACKAGES
        .iter()
        .all(|name| installed.iter().any(|package| package.name == *name))
    {
        return Ok(refreshed);
    }
    require_configuration_clear(state)?;
    progress("Preparing the private Ubuntu keyring unlock from the signed repositories.");
    guest
        .install_session_packages(state, refreshed, PACKAGES)
        .context("Set up remembered keyring unlock in Ubuntu")?;
    Ok(true)
}

pub(super) fn unlock(guest: &Guest, endpoint: &DisplayEndpoint, passphrase: &[u8]) -> Result<()> {
    const UNAVAILABLE: &str = "The remembered password did not unlock the private Ubuntu keyring.";
    ensure!(
        private_guest_directory(&endpoint.directory, DISPLAY_DIRECTORY)
            && !passphrase.is_empty()
            && passphrase.len() <= MAX_PASSPHRASE_BYTES
            && !passphrase.contains(&0)
            && std::str::from_utf8(passphrase).is_ok(),
        "{UNAVAILABLE}"
    );
    let directory = &endpoint.directory;
    let mut child = guest
        .user_command(false)
        .args([
            "--interactive",
            "--detach-keys=",
            "--env",
            &format!("XDG_RUNTIME_DIR={directory}"),
            "--env",
            &format!("DBUS_SESSION_BUS_ADDRESS=unix:path={directory}/bus"),
            &guest.id,
            "/usr/bin/timeout",
            "--kill-after=1s",
            "12s",
            "/usr/bin/python3",
            "-I",
            "-c",
            UNLOCK,
            &MAX_PASSPHRASE_BYTES.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context(UNAVAILABLE)?;
    let sent = child
        .stdin
        .take()
        .context(UNAVAILABLE)
        .and_then(|mut input| input.write_all(passphrase).context(UNAVAILABLE));
    let result = child.wait().context(UNAVAILABLE)?;
    sent?;
    ensure!(result.success(), "{UNAVAILABLE}");
    Ok(())
}
