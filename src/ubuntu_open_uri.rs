use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use gtk::gio::{self, prelude::AppInfoExt};
use gtk::glib::{KeyFile, KeyFileFlags, variant::ToVariant};
use tempfile::TempDir;

const DIRECTORY: &str = "/run/arch-deb/open-uri";
const CONFIG_DIRECTORY: &str = "/run/arch-deb/open-uri/config";
const DATA_DIRECTORY: &str = "/run/arch-deb/open-uri/data";
const BIN_DIRECTORY: &str = "/run/arch-deb/open-uri/bin";
const DESKTOP_ID: &str = "org.archdeb.HostOpenUri.desktop";
const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const STOCK_XDG_OPEN: &str = "/usr/bin/xdg-open";

// Call the Arch portal on the Arch session bus. Keeping the caller alive
// through the reply lets the portal launch the registered host executable.
pub(super) const PORTAL_OPEN_URI: &str = r#"
import sys
import uuid
from gi.repository import Gio, GLib

try:
    valid = len(sys.argv) == 2 and len(sys.argv[1]) <= 16384 and GLib.Uri.is_valid(sys.argv[1], GLib.UriFlags.ENCODED)
except GLib.Error:
    valid = False
if not valid:
    sys.exit(1)

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
portal = 'org.freedesktop.portal.Desktop'
token = 'archdeb_' + uuid.uuid4().hex
sender = bus.get_unique_name()[1:].replace('.', '_')
path = f'/org/freedesktop/portal/desktop/request/{sender}/{token}'
result = []
loop = GLib.MainLoop()

def received(_bus, _sender, _path, _interface, _signal, parameters, _data):
    result.append(parameters.unpack()[0])
    loop.quit()

def expired():
    loop.quit()
    return GLib.SOURCE_REMOVE

bus.signal_subscribe(portal, 'org.freedesktop.portal.Request', 'Response', path,
                     None, Gio.DBusSignalFlags.NONE, received, None)
options = {'ask': GLib.Variant('b', False), 'handle_token': GLib.Variant('s', token)}
bus.call_sync(portal, '/org/freedesktop/portal/desktop', 'org.freedesktop.portal.OpenURI',
              'OpenURI', GLib.Variant('(ssa{sv})', ('', sys.argv[1], options)),
              GLib.VariantType.new('(o)'), Gio.DBusCallFlags.NONE, 5000, None)
GLib.timeout_add_seconds(20, expired)
loop.run()
sys.exit(0 if result == [0] else 1)
"#;

const XDG_OPEN: &str = r#"#!/bin/sh
if [ "$#" = 1 ]; then
    scheme=${1%%:*}
    if [ "$scheme" != "$1" ]; then
        scheme=$(printf '%s' "$scheme" | LC_ALL=C /usr/bin/tr 'A-Z' 'a-z')
        if /usr/bin/grep -Fxq -- "$scheme" /run/arch-deb/open-uri/schemes; then
            exec /usr/bin/python3 -I /run/arch-deb/open-uri/portal.py "$1"
        fi
    fi
fi
if [ -x /run/arch-deb/open-uri/ubuntu-xdg-open ]; then
    exec /run/arch-deb/open-uri/ubuntu-xdg-open "$@"
fi
if [ -x /usr/bin/xdg-open ] && ! [ /usr/bin/xdg-open -ef /run/arch-deb/open-uri/bin/xdg-open ]; then
    exec /usr/bin/xdg-open "$@"
fi
exec /usr/bin/gio open "$@"
"#;

fn portal_available() -> bool {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return false;
    };
    let call = |method, parameters| {
        bus.call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            parameters,
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        )
        .ok()
    };
    let portal_name = (PORTAL_BUS_NAME,).to_variant();
    call("NameHasOwner", Some(&portal_name))
        .and_then(|reply| reply.get::<(bool,)>())
        .is_some_and(|(owned,)| owned)
        || call("ListActivatableNames", None)
            .and_then(|reply| reply.get::<(Vec<String>,)>())
            .is_some_and(|(names,)| names.iter().any(|name| name == PORTAL_BUS_NAME))
}

fn host_schemes() -> BTreeSet<String> {
    let mut candidates =
        BTreeSet::from(["http".to_owned(), "https".to_owned(), "mailto".to_owned()]);
    for app in gio::AppInfo::all() {
        candidates.extend(app.supported_types().iter().filter_map(|mime| {
            let name = mime.strip_prefix("x-scheme-handler/")?;
            (matches!(name, "http" | "https" | "tel" | "sms" | "geo")
                || crate::ubuntu_menu::valid_app_scheme(name))
            .then(|| name.to_owned())
        }));
    }
    candidates.retain(|scheme| gio::AppInfo::default_for_uri_scheme(scheme).is_some());
    candidates
}

fn existing_preferences(config_home: &Path) -> impl Iterator<Item = PathBuf> {
    env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .map(str::to_ascii_lowercase)
        .filter(|desktop| {
            !desktop.is_empty()
                && desktop.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte)
                })
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|desktop| config_home.join(format!("{desktop}-mimeapps.list")))
        .chain(std::iter::once(config_home.join("mimeapps.list")))
        .filter_map(move |path| {
            let actual = path.canonicalize().ok()?;
            (actual.starts_with(config_home) && fs::metadata(&actual).ok()?.is_file())
                .then_some(actual)
        })
}

fn assign_schemes(keys: &KeyFile, schemes: &BTreeSet<String>) {
    for scheme in schemes {
        let mime = format!("x-scheme-handler/{scheme}");
        let entry = format!("{DESKTOP_ID};");
        keys.set_string("Default Applications", &mime, &entry);
    }
}

fn prepend_directory(path: &str, variable: &str, fallback: &str) -> Result<OsString> {
    let existing = env::var_os(variable).filter(|value| !value.is_empty());
    let existing = existing.as_deref().unwrap_or(fallback.as_ref());
    env::join_paths(std::iter::once(PathBuf::from(path)).chain(env::split_paths(existing)))
        .with_context(|| format!("Set {variable} for Arch app links"))
}

pub(super) struct HostLaunchers {
    directory: TempDir,
    preferences: Vec<(PathBuf, PathBuf)>,
    config_dirs: OsString,
    data_dirs: OsString,
}

impl HostLaunchers {
    pub(super) fn prepare(runtime: &Path) -> Result<Option<Self>> {
        if !portal_available() {
            return Ok(None);
        }
        let schemes = host_schemes();
        if schemes.is_empty() {
            return Ok(None);
        }
        let config_home = crate::desktop_install::user_directory("XDG_CONFIG_HOME", ".config")?;
        let config_dirs = prepend_directory(CONFIG_DIRECTORY, "XDG_CONFIG_DIRS", "/etc/xdg")?;
        let data_dirs = prepend_directory(
            DATA_DIRECTORY,
            "XDG_DATA_DIRS",
            "/usr/local/share:/usr/share",
        )?;
        let directory = tempfile::Builder::new()
            .prefix("arch-deb-open-uri-")
            .tempdir_in(runtime)?;
        let root = directory.path();
        let scheme_list = schemes.iter().cloned().collect::<Vec<_>>().join("\n");
        let mime_types = schemes
            .iter()
            .map(|scheme| format!("x-scheme-handler/{scheme};"))
            .collect::<String>();
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Open on Arch\nExec=/usr/bin/python3 -I {DIRECTORY}/portal.py %u\nNoDisplay=true\nMimeType={mime_types}\n"
        );
        let keys = KeyFile::new();
        assign_schemes(&keys, &schemes);
        fs::write(root.join(DESKTOP_ID), entry)?;
        fs::write(root.join("portal.py"), PORTAL_OPEN_URI)?;
        fs::write(root.join("schemes"), scheme_list)?;
        fs::write(root.join("mimeapps.list"), keys.to_data().as_bytes())?;
        fs::write(root.join("xdg-open"), XDG_OPEN)?;
        fs::set_permissions(root.join("xdg-open"), fs::Permissions::from_mode(0o700))?;

        let mut preferences = Vec::new();
        for (index, destination) in existing_preferences(&config_home).enumerate() {
            let keys = KeyFile::new();
            if keys
                .load_from_file(
                    &destination,
                    KeyFileFlags::KEEP_COMMENTS | KeyFileFlags::KEEP_TRANSLATIONS,
                )
                .is_ok()
                && schemes.iter().any(|scheme| {
                    keys.has_key(
                        "Default Applications",
                        &format!("x-scheme-handler/{scheme}"),
                    )
                    .unwrap_or(false)
                })
            {
                // User defaults precede XDG_CONFIG_DIRS. Leave preference
                // files that only contain unrelated defaults writable.
                let replacement = root.join(format!("prefs-{index}.list"));
                assign_schemes(&keys, &schemes);
                fs::write(&replacement, keys.to_data().as_bytes())?;
                preferences.push((replacement, destination));
            }
        }
        Ok(Some(Self {
            directory,
            preferences,
            config_dirs,
            data_dirs,
        }))
    }

    pub(super) fn mount(&self, command: &mut Command, guest_has_xdg_open: bool) {
        let root = self.directory.path();
        for (file, destination) in [
            ("mimeapps.list", format!("{CONFIG_DIRECTORY}/mimeapps.list")),
            (
                DESKTOP_ID,
                format!("{DATA_DIRECTORY}/applications/{DESKTOP_ID}"),
            ),
            ("portal.py", format!("{DIRECTORY}/portal.py")),
            ("schemes", format!("{DIRECTORY}/schemes")),
            ("xdg-open", format!("{BIN_DIRECTORY}/xdg-open")),
        ] {
            // Each bind keeps its file after the launch scratch directory closes.
            command
                .arg("--ro-bind")
                .arg(root.join(file))
                .arg(destination);
        }
        for (replacement, destination) in &self.preferences {
            command.arg("--ro-bind").arg(replacement).arg(destination);
        }
        if guest_has_xdg_open {
            command.args([
                "--ro-bind",
                "/var/tmp/arch-deb-runtime/usr/bin/xdg-open",
                "/run/arch-deb/open-uri/ubuntu-xdg-open",
            ]);
            command
                .arg("--ro-bind")
                .arg(root.join("xdg-open"))
                .arg(STOCK_XDG_OPEN);
        }
        command
            .args([
                "--setenv",
                "PATH",
                &format!("{BIN_DIRECTORY}:/usr/local/bin:/usr/bin:/bin"),
            ])
            .args(["--setenv", "XDG_CONFIG_DIRS"])
            .arg(&self.config_dirs)
            .args(["--setenv", "XDG_DATA_DIRS"])
            .arg(&self.data_dirs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_overrides_preserve_other_default_and_app_associations() {
        let keys = KeyFile::new();
        keys.load_from_data(
            "[Default Applications]\ntext/plain=editor.desktop;\nx-scheme-handler/https=browser.desktop;\n[Added Associations]\ntext/plain=alternate.desktop;\n",
            KeyFileFlags::NONE,
        )
        .unwrap();
        let schemes = BTreeSet::from(["https".to_owned(), "mailto".to_owned()]);
        assign_schemes(&keys, &schemes);
        for (group, mime, expected) in [
            ("Default Applications", "x-scheme-handler/https", DESKTOP_ID),
            (
                "Default Applications",
                "x-scheme-handler/mailto",
                DESKTOP_ID,
            ),
            ("Default Applications", "text/plain", "editor.desktop"),
            ("Added Associations", "text/plain", "alternate.desktop"),
        ] {
            let values = keys.string_list(group, mime).unwrap();
            assert_eq!(values.len(), 1);
            assert_eq!(values[0].as_str(), expected);
        }
    }
}
