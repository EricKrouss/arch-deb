use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use gtk::glib::{KeyFile, Uri, UriFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::desktop_install::{
    exec_argument, installed_executable, publish, refresh_mime_cache, user_directory,
    user_executable,
};
use crate::ubuntu::{Package, valid_package_name};
use crate::ubuntu_display::SessionPreference;
use crate::ubuntu_launcher_icon::{self, LauncherIcon};
use crate::ubuntu_mailto::valid_mailto_target;
use crate::ubuntu_menu_metadata::Metadata;
use crate::ubuntu_release::{Release, is_supported_package_architecture};

pub(crate) const URI_PREFIX: &str = "arch-deb-launch://";
pub(crate) const LINK_URI_PREFIX: &str = "arch-deb-app-link://";
pub(crate) const ACTION_URI_PREFIX: &str = "arch-deb-app-action://";
pub(crate) const UNINSTALL_URI_PREFIX: &str = "arch-deb-uninstall://";
const TARGET_ARGUMENTS: usize = 6;
const CONTAINER_PREFIX: &str = "org.archdeb.Ubuntu.Container.App";
const LINK_PREFIX: &str = "org.archdeb.Ubuntu.Container.Link";
const OWNERSHIP_KEY: &str = "X-ArchDeb-Ubuntu-Launcher";
const GUEST_ENTRY_KEY: &str = "X-ArchDeb-GuestEntry";
const RELEASE_KEY: &str = "X-ArchDeb-Ubuntu-Release";
const GUEST_CLASS_KEY: &str = "X-ArchDeb-GuestWindowClass";
const UNINSTALL_ACTION: &str = "Desktop Action Uninstall";
const MIME_CACHE_PENDING: &str = "arch-deb/mime-cache-pending";
const GROUP: &str = "Desktop Entry";
const SCHEME_MIME_PREFIX: &str = "x-scheme-handler/";
const MAX_APP_LINK: usize = 16 * 1024;
const MAX_LAUNCHER_BYTES: usize = 64 * 1024;
const LINK_APPROVALS: &str = "arch-deb/ubuntu-app-links.json";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Entry {
    pub file: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Metadata::is_empty")]
    pub(crate) metadata: Metadata,
    #[serde(skip)]
    pub(crate) icon_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) icon: Option<LauncherIcon>,
    #[serde(default)]
    pub(crate) terminal: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) from_dependency: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documents: Option<DocumentSupport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) actions: Vec<MenuAction>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct MenuAction {
    pub(crate) id: String,
    pub(crate) name: String,
}

pub(crate) fn valid_action_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub(crate) fn desktop_actions(keys: &KeyFile) -> Vec<MenuAction> {
    let Ok(ids) = keys.string_list(GROUP, "Actions") else {
        return Vec::new();
    };
    let dbus = keys.boolean(GROUP, "DBusActivatable").unwrap_or(false);
    let mut seen = BTreeSet::new();
    ids.iter()
        .filter(|id| valid_action_id(id) && seen.insert(id.to_string()))
        .filter_map(|id| {
            let group = format!("Desktop Action {id}");
            if !dbus
                && keys
                    .string(&group, "Exec")
                    .ok()
                    .is_none_or(|exec| exec.trim().is_empty())
            {
                return None;
            }
            let name = [
                keys.locale_string(&group, "Name", None),
                keys.string(&group, "Name"),
            ]
            .into_iter()
            .flatten()
            .find(|name| valid_action_name(name.trim()))?;
            Some(MenuAction {
                id: id.to_string(),
                name: name.trim().chars().take(160).collect(),
            })
        })
        .collect()
}

fn valid_action_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(char::is_control)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct LinkHandler {
    pub(crate) entry: String,
    pub(crate) name: String,
    pub(crate) schemes: Vec<String>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct AppLink {
    uri: String,
    scheme: String,
}

impl AppLink {
    pub(crate) fn parse(uri: &str) -> Result<Self> {
        let (scheme, remainder) = uri.split_once(':').context("Expected an app link.")?;
        let scheme = scheme.to_ascii_lowercase();
        ensure!(
            valid_app_scheme(&scheme),
            "This link type is unavailable for Ubuntu apps."
        );
        ensure!(
            uri.len() <= MAX_APP_LINK
                && !uri
                    .chars()
                    .any(|character| character.is_control() || character.is_whitespace())
                && Uri::is_valid(uri, UriFlags::ENCODED).is_ok()
                && if scheme == "mailto" {
                    valid_mailto_target(remainder)
                } else {
                    !remainder.is_empty()
                },
            "The app link is invalid."
        );
        Ok(Self {
            uri: uri.to_owned(),
            scheme,
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.uri
    }

    pub(crate) fn scheme(&self) -> &str {
        &self.scheme
    }
}

impl fmt::Debug for AppLink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AppLink")
            .field("scheme", &self.scheme)
            .finish_non_exhaustive()
    }
}

pub(crate) fn valid_app_scheme(scheme: &str) -> bool {
    scheme.len() <= 64
        && scheme
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
        && scheme.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+.-".contains(&byte)
        })
        && !scheme.starts_with("arch-deb-")
        && !matches!(
            scheme,
            "about"
                | "apt"
                | "blob"
                | "data"
                | "deb"
                | "file"
                | "ftp"
                | "ftps"
                | "geo"
                | "http"
                | "https"
                | "javascript"
                | "news"
                | "nntp"
                | "sftp"
                | "smb"
                | "sms"
                | "ssh"
                | "tel"
                | "ws"
                | "wss"
        )
}

pub(crate) fn link_schemes(keys: &KeyFile) -> Vec<String> {
    let dbus = keys.boolean(GROUP, "DBusActivatable").unwrap_or(false);
    let accepts_uri = keys
        .string(GROUP, "Exec")
        .ok()
        .and_then(|exec| exec_argument_code(&exec))
        .is_some_and(|code| matches!(code, b'u' | b'U'));
    if !dbus && !accepts_uri {
        return Vec::new();
    }
    let Ok(mimes) = keys.string_list(GROUP, "MimeType") else {
        return Vec::new();
    };
    let mut schemes: Vec<_> = mimes
        .iter()
        .filter_map(|mime| mime.strip_prefix(SCHEME_MIME_PREFIX))
        .filter(|scheme| valid_app_scheme(scheme))
        .map(str::to_owned)
        .collect();
    schemes.sort_unstable();
    schemes.dedup();
    schemes
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct DocumentSupport {
    pub mime_types: Vec<String>,
    pub multiple: bool,
}

impl DocumentSupport {
    pub(crate) fn accepts(&self, count: usize) -> bool {
        count > 0
            && (count == 1 || self.multiple)
            && self.mime_types.iter().any(|mime| valid_document_mime(mime))
    }

    pub(crate) fn accepts_folders(&self) -> bool {
        self.mime_types.iter().any(|mime| mime == "inode/directory")
    }

    pub(crate) fn accepts_files(&self) -> bool {
        self.mime_types
            .iter()
            .any(|mime| mime != "inode/directory" && valid_document_mime(mime))
    }
}

pub(crate) fn document_support(keys: &KeyFile) -> Option<DocumentSupport> {
    let mut mime_types: Vec<_> = keys
        .string_list(GROUP, "MimeType")
        .ok()?
        .iter()
        .map(|mime| mime.to_ascii_lowercase())
        .filter(|mime| valid_document_mime(mime))
        .collect();
    mime_types.sort_unstable();
    mime_types.dedup();
    if mime_types.is_empty() {
        return None;
    }
    let multiple = if keys.boolean(GROUP, "DBusActivatable").unwrap_or(false) {
        true
    } else {
        matches!(
            exec_argument_code(&keys.string(GROUP, "Exec").ok()?)?,
            b'F' | b'U'
        )
    };
    Some(DocumentSupport {
        mime_types,
        multiple,
    })
}

fn valid_document_mime(mime: &str) -> bool {
    let Some((category, subtype)) = mime.split_once('/') else {
        return false;
    };
    let valid_component = |value: &str| {
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && value.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"!#$&^_.+-".contains(&byte)
            })
    };
    if mime == "inode/directory" {
        return true;
    }
    valid_component(category)
        && valid_component(subtype)
        && !matches!(category, "inode" | "x-scheme-handler")
        && !matches!(
            mime,
            "application/vnd.debian.binary-package"
                | "application/x-deb"
                | "application/x-debian-package"
        )
}

fn exec_argument_code(exec: &str) -> Option<u8> {
    let mut symbols = exec.bytes();
    let mut file_argument = None;
    while let Some(symbol) = symbols.next() {
        if symbol != b'%' {
            continue;
        }
        let code = match symbols.next()? {
            code @ (b'f' | b'u' | b'F' | b'U') => code,
            b'%' | b'i' | b'c' | b'k' | b'd' | b'D' | b'n' | b'N' | b'v' | b'm' => continue,
            _ => return None,
        };
        if file_argument.replace(code).is_some() {
            return None;
        }
    }
    file_argument
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub release: Release,
    pub package: String,
    pub architecture: String,
    pub entry: String,
    pub mode: SessionPreference,
}

impl Target {
    pub(crate) fn from_args(args: &[OsString]) -> Result<(Self, Vec<PathBuf>)> {
        let (target, files) = args.split_at_checked(TARGET_ARGUMENTS)
            .context("An Ubuntu launcher needs a backend, release, package, architecture, entry, and session.")?;
        let fields = target
            .iter()
            .map(|field| field.to_str().context("Invalid Ubuntu launcher argument."))
            .collect::<Result<Vec<_>>>()?;
        Ok((
            Self::from_fields(&fields)?,
            files.iter().map(PathBuf::from).collect(),
        ))
    }

    pub(crate) fn from_uri(uri: &str) -> Result<Self> {
        let path = uri
            .strip_prefix(URI_PREFIX)
            .context("Invalid Ubuntu launcher URI.")?;
        Self::from_fields(&path.split('/').collect::<Vec<_>>())
    }

    pub(crate) fn action_from_args(args: &[OsString]) -> Result<(Self, String)> {
        let (fields, action) = args
            .split_at_checked(TARGET_ARGUMENTS)
            .context("An Ubuntu menu action needs a target and one action ID.")?;
        let [action] = action else {
            bail!("An Ubuntu menu action needs exactly one action ID.");
        };
        let (target, _) = Self::from_args(fields)?;
        let action = action
            .to_str()
            .filter(|id| valid_action_id(id))
            .context("Invalid Ubuntu menu action ID.")?;
        Ok((target, action.to_owned()))
    }

    pub(crate) fn action_uri(&self, action: &str) -> String {
        format!(
            "{ACTION_URI_PREFIX}{}/{action}",
            self.fields(self.mode).join("/")
        )
    }

    pub(crate) fn from_action_uri(uri: &str) -> Result<(Self, String)> {
        let (fields, action) = uri
            .strip_prefix(ACTION_URI_PREFIX)
            .and_then(|path| path.rsplit_once('/'))
            .context("Invalid Ubuntu menu action request.")?;
        ensure!(valid_action_id(action), "Invalid Ubuntu menu action ID.");
        Ok((
            Self::from_fields(&fields.split('/').collect::<Vec<_>>())?,
            action.to_owned(),
        ))
    }

    pub(crate) fn uninstall_from_args(args: &[OsString]) -> Result<Self> {
        let (target, files) = Self::from_args(args)?;
        ensure!(files.is_empty(), "An uninstall request takes no files.");
        target.uninstall_target()
    }

    pub(crate) fn uninstall_uri(&self) -> String {
        format!("{UNINSTALL_URI_PREFIX}{}", self.fields(self.mode).join("/"))
    }

    pub(crate) fn from_uninstall_uri(uri: &str) -> Result<Self> {
        let path = uri
            .strip_prefix(UNINSTALL_URI_PREFIX)
            .context("Invalid Ubuntu uninstall request.")?;
        Self::from_fields(&path.split('/').collect::<Vec<_>>())?.uninstall_target()
    }

    fn uninstall_target(self) -> Result<Self> {
        ensure!(
            self.mode == SessionPreference::Automatic,
            "Uninstall requires a standard Ubuntu application launcher."
        );
        Ok(self)
    }

    fn uninstall_command(&self, executable: &str) -> String {
        format!(
            "{executable} desktop --uninstall-ubuntu {}",
            self.fields(SessionPreference::Automatic).join(" ")
        )
    }

    pub(crate) fn resolve_uninstall(&self) -> Result<(Package, Option<String>)> {
        let data = user_directory("XDG_DATA_HOME", ".local/share")?;
        self.require_uninstall_launcher(&data)?;
        let package =
            crate::ubuntu::installed_package(self.release, &self.package, &self.architecture)?;
        let suite_entry = self.suite_entry_for_uninstall(&package)?;
        Ok((package, suite_entry))
    }

    fn require_uninstall_launcher(&self, data: &Path) -> Result<()> {
        let path = data.join("applications/arch-deb").join(self.file_name());
        let contents = existing_launcher(&path)?
            .filter(|contents| owned(contents))
            .context("This Ubuntu application launcher is no longer managed by Arch DEB.")?;
        let keys = KeyFile::new();
        keys.load_from_data(&contents, gtk::glib::KeyFileFlags::NONE)?;
        let executable = exec_argument(&installed_executable(data))?;
        let old_executable = exec_argument(&user_executable(data))?;
        let command = keys.value(UNINSTALL_ACTION, "Exec")?;
        ensure!(
            keys.string_list(GROUP, "Actions")?
                .iter()
                .any(|action| action == "Uninstall")
                && (command.as_str() == self.uninstall_command(&executable)
                    || command.as_str() == self.uninstall_command(&old_executable)),
            "This Ubuntu application launcher no longer offers this uninstall action."
        );
        Ok(())
    }

    fn suite_entry_for_uninstall(&self, package: &Package) -> Result<Option<String>> {
        let entry = package
            .menu_entries
            .iter()
            .find(|entry| entry.file == self.entry)
            .context("The installed Ubuntu package no longer offers this application entry.")?;
        Ok(entry.from_dependency.then(|| entry.name.clone()))
    }

    pub(crate) fn link_from_args(args: &[OsString]) -> Result<(Self, AppLink)> {
        let (fields, link) = args
            .split_at_checked(TARGET_ARGUMENTS)
            .context("An Ubuntu app link needs a target and one URI.")?;
        let [link] = link else {
            bail!("An Ubuntu app link needs exactly one URI.");
        };
        let (target, _) = Self::from_args(fields)?;
        let link = AppLink::parse(link.to_str().context("The app link must be UTF-8.")?)?;
        Ok((target, link))
    }

    pub(crate) fn link_uri(&self, link: &AppLink) -> String {
        // GApplication forwards file URIs. Hex keeps the original link, including
        // percent escapes, out of any URI decoding or normalization on that path.
        let mut uri = format!("{LINK_URI_PREFIX}{}/", self.fields(self.mode).join("/"));
        for byte in link.as_str().bytes() {
            write!(&mut uri, "{byte:02x}").expect("write app link into a String");
        }
        uri
    }

    pub(crate) fn from_link_uri(uri: &str) -> Result<(Self, AppLink)> {
        let (fields, link) = uri
            .strip_prefix(LINK_URI_PREFIX)
            .and_then(|path| path.rsplit_once('/'))
            .context("Invalid Ubuntu app link request.")?;
        let target = Self::from_fields(&fields.split('/').collect::<Vec<_>>())?;
        ensure!(
            link.len() <= MAX_APP_LINK * 2
                && link.len().is_multiple_of(2)
                && link.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid encoded Ubuntu app link."
        );
        let bytes = (0..link.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&link[index..index + 2], 16).expect("validated hex"))
            .collect::<Vec<_>>();
        let link = AppLink::parse(
            std::str::from_utf8(&bytes)
                .map_err(|_| anyhow::anyhow!("The app link must be UTF-8."))?,
        )?;
        Ok((target, link))
    }

    fn from_fields(fields: &[&str]) -> Result<Self> {
        let &[backend, release, package, architecture, entry, mode] = fields else {
            bail!(
                "An Ubuntu launcher needs a backend, release, package, architecture, entry, and session."
            );
        };
        ensure!(
            backend == "container",
            "This launcher uses an unavailable Ubuntu environment."
        );
        let mode = match mode {
            "auto" => SessionPreference::Automatic,
            "x11" => SessionPreference::X11,
            "wayland" => SessionPreference::Wayland,
            _ => bail!("Invalid Ubuntu launcher session."),
        };
        ensure!(
            valid_package_name(package) && is_supported_package_architecture(architecture),
            "Invalid Ubuntu launcher package identity."
        );
        ensure!(
            valid_entry_file(entry),
            "Invalid Ubuntu launcher file name."
        );
        Ok(Self {
            release: release.parse()?,
            package: package.to_owned(),
            architecture: architecture.to_owned(),
            entry: entry.to_owned(),
            mode,
        })
    }

    pub(crate) fn uri(&self) -> String {
        format!("{URI_PREFIX}{}", self.fields(self.mode).join("/"))
    }

    fn fields(&self, mode: SessionPreference) -> [&str; 6] {
        [
            "container",
            self.release.as_str(),
            &self.package,
            &self.architecture,
            &self.entry,
            match mode {
                SessionPreference::Automatic => "auto",
                SessionPreference::X11 => "x11",
                SessionPreference::Wayland => "wayland",
            },
        ]
    }

    fn file_name(&self) -> String {
        // The original X11 token is part of the installed shortcut ID.
        let identity = self.fields(SessionPreference::X11).join("/");
        format!("{CONTAINER_PREFIX}{:x}.desktop", Sha256::digest(identity))
    }

    pub(crate) fn launcher_path(&self) -> Result<PathBuf> {
        let data = user_directory("XDG_DATA_HOME", ".local/share")?;
        Ok(data.join("applications/arch-deb").join(self.file_name()))
    }

    fn desktop_id(&self) -> String {
        format!("arch-deb-{}", self.file_name().trim_end_matches(".desktop"))
    }

    fn link_file_name(&self, scheme: &str) -> String {
        let identity = self.fields(SessionPreference::X11).join("/");
        format!(
            "{LINK_PREFIX}{:x}.desktop",
            Sha256::digest(format!("{identity}/{scheme}"))
        )
    }
}

pub(crate) fn valid_entry_file(file: &str) -> bool {
    file.len() <= 255
        && file.strip_suffix(".desktop").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
        })
}

pub(crate) fn sync(packages: &[Package]) -> Result<()> {
    let data = user_directory("XDG_DATA_HOME", ".local/share")?;
    let pending: Vec<_> = crate::ubuntu::restart_recoveries()?
        .into_iter()
        .map(|plan| plan.release)
        .collect();
    sync_to(&data, packages, &pending, &installed_executable(&data))?;
    sync_links(&data, packages, &pending)
}

fn sync_to(data: &Path, packages: &[Package], pending: &[Release], binary: &Path) -> Result<()> {
    if !binary.is_file() {
        return Ok(());
    }
    let executable = exec_argument(binary)?;
    let _lock = lock_inventory(data)?;
    let mut entries: Vec<_> = packages
        .iter()
        .flat_map(|package| {
            package
                .menu_entries
                .iter()
                .map(move |entry| (package, entry))
        })
        .collect();
    // Directly managed owners keep their existing launchers. If only suites
    // offer the same entry, prefer a stable suite identity regardless of input order.
    entries.sort_unstable_by_key(|(package, entry)| {
        (
            entry.from_dependency,
            package.name.as_str(),
            package.architecture.as_str(),
        )
    });
    let mut seen = BTreeSet::new();
    let mut files = BTreeMap::new();
    for (package, entry) in entries {
        if !seen.insert((package.release.as_str(), entry.file.as_str())) && entry.from_dependency {
            continue;
        }
        let target = Target::from_fields(&[
            "container",
            package.release.as_str(),
            &package.name,
            &package.architecture,
            &entry.file,
            "auto",
        ])?;
        let icon = entry
            .icon
            .as_ref()
            .and_then(|icon| icon.publish(data).ok().flatten());
        files.insert(
            target.file_name(),
            desktop_file(
                &executable,
                &target,
                entry,
                icon.as_deref(),
                crate::ubuntu::arch_desktop_enabled(package),
            ),
        );
    }
    publish_inventory(data, CONTAINER_PREFIX, &files, pending)?;
    let launchers = data.join("applications/arch-deb");
    ubuntu_launcher_icon::prune(data, &referenced_icons(&launchers)?)
}

fn desktop_file(
    executable: &str,
    target: &Target,
    entry: &Entry,
    icon: Option<&Path>,
    arch_desktop: bool,
) -> String {
    let keys = KeyFile::new();
    let name = entry.name.trim();
    let name = if name.is_empty() || name.chars().any(char::is_control) {
        target.package.clone()
    } else {
        name.chars().take(160).collect()
    };
    let scope = format!("Ubuntu {}", target.release.as_str());
    let mime_types: Vec<_> = entry
        .documents
        .iter()
        .flat_map(|files| &files.mime_types)
        .filter(|mime| valid_document_mime(mime))
        .map(String::as_str)
        .collect();
    let file_argument = if mime_types.is_empty() {
        ""
    } else if entry
        .documents
        .as_ref()
        .is_some_and(|support| support.multiple)
    {
        " %F"
    } else {
        " %f"
    };
    let command = |mode| {
        format!(
            "{executable} desktop --launch-ubuntu {}{file_argument}",
            target.fields(mode).join(" ")
        )
    };
    keys.set_string(GROUP, "Type", "Application");
    keys.set_string(GROUP, "Name", &format!("{name} ({scope})"));
    keys.set_value(GROUP, "Exec", &command(SessionPreference::Automatic));
    let icon = icon.and_then(Path::to_str).unwrap_or(if entry.terminal {
        "utilities-terminal"
    } else {
        "application-x-executable"
    });
    keys.set_string(GROUP, "Icon", icon);
    keys.set_boolean(GROUP, "Terminal", false);
    keys.set_boolean(GROUP, OWNERSHIP_KEY, true);
    keys.set_string(GROUP, GUEST_ENTRY_KEY, &target.entry);
    keys.set_string(GROUP, RELEASE_KEY, target.release.as_str());
    if !entry.terminal {
        if let Some(class) = entry.metadata.startup_wm_class() {
            keys.set_string(GROUP, GUEST_CLASS_KEY, class);
        }
        if arch_desktop {
            let class = entry
                .metadata
                .startup_wm_class()
                .or_else(|| target.entry.strip_suffix(".desktop"));
            if let Some(class) = class {
                keys.set_string(GROUP, "StartupWMClass", class);
            }
        } else {
            keys.set_string(GROUP, "StartupWMClass", &target.desktop_id());
        }
    }
    entry.metadata.publish(&keys);
    if !mime_types.is_empty() {
        keys.set_value(GROUP, "MimeType", &format!("{};", mime_types.join(";")));
    }
    keys.set_string(
        "Desktop Action PrivateX11",
        "Name",
        "Launch in private X11 window",
    );
    keys.set_value(
        "Desktop Action PrivateX11",
        "Exec",
        &command(SessionPreference::X11),
    );
    keys.set_string(
        "Desktop Action Wayland",
        "Name",
        "Launch in private Wayland window",
    );
    keys.set_value(
        "Desktop Action Wayland",
        "Exec",
        &command(SessionPreference::Wayland),
    );
    let uninstall_label = if entry.from_dependency {
        format!("Uninstall {}…", target.package)
    } else {
        "Uninstall…".into()
    };
    keys.set_string(UNINSTALL_ACTION, "Name", &uninstall_label);
    keys.set_value(
        UNINSTALL_ACTION,
        "Exec",
        &target.uninstall_command(executable),
    );
    let mut actions = String::from("PrivateX11;Wayland;Uninstall;");
    let mut seen = BTreeSet::new();
    let mut size = keys.to_data().len() + "Actions=\n".len() + actions.len();
    for action in &entry.actions {
        let name = action.name.trim();
        if !valid_action_id(&action.id) || !valid_action_name(name) || !seen.insert(&action.id) {
            continue;
        }
        // A guest action ID can be identical to the generated Wayland ID.
        let host_id = format!("Ubuntu-{}", action.id);
        let group = format!("Desktop Action {host_id}");
        let name = name.chars().take(160).collect::<String>();
        let exec = format!(
            "{executable} desktop --launch-ubuntu-action {} {}",
            target.fields(SessionPreference::Automatic).join(" "),
            action.id
        );
        // Include the list entry, group/key syntax and up to one escape per label byte.
        let action_size = host_id.len() + group.len() + 2 * name.len() + exec.len() + 24;
        if size + action_size > MAX_LAUNCHER_BYTES {
            break;
        }
        size += action_size;
        actions.push_str(&host_id);
        actions.push(';');
        keys.set_string(&group, "Name", &name);
        keys.set_value(&group, "Exec", &exec);
    }
    keys.set_value(GROUP, "Actions", &actions);
    keys.to_data().to_string()
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct LinkApproval {
    target: String,
    scheme: String,
    name: String,
}

type LinkApprovals = BTreeMap<String, LinkApproval>;

pub(crate) fn link_enabled(target: &Target, scheme: &str) -> Result<bool> {
    let data = user_directory("XDG_DATA_HOME", ".local/share")?;
    Ok(valid_app_scheme(scheme)
        && read_link_approvals(&data)?.contains_key(&target.link_file_name(scheme)))
}

fn link_target(package: &Package, entry: &str, scheme: &str) -> Result<Target> {
    ensure!(valid_app_scheme(scheme), "Invalid Ubuntu app link type.");
    Target::from_fields(&[
        "container",
        package.release.as_str(),
        &package.name,
        &package.architecture,
        entry,
        "x11",
    ])
}

pub(crate) fn enable_app_link(package: &Package, entry: &str, scheme: &str) -> Result<()> {
    let target = link_target(package, entry, scheme)?;
    let fresh =
        crate::ubuntu::installed_package(package.release, &package.name, &package.architecture)?;
    let handler = current_link_handler(&fresh, &target, scheme)
        .context("The installed Ubuntu app no longer offers this link type.")?;
    let data = user_directory("XDG_DATA_HOME", ".local/share")?;
    ensure!(
        installed_executable(&data).is_file(),
        "Register Arch DEB Installer for this desktop before enabling app links."
    );
    change_links(&data, &[], |approvals| {
        approvals.insert(
            target.link_file_name(scheme),
            LinkApproval {
                target: target.uri(),
                scheme: scheme.to_owned(),
                name: handler.name.clone(),
            },
        );
    })
}

pub(crate) fn disable_app_link(package: &Package, entry: &str, scheme: &str) -> Result<()> {
    let target = link_target(package, entry, scheme)?;
    let data = user_directory("XDG_DATA_HOME", ".local/share")?;
    change_links(&data, &[], |approvals| {
        approvals.remove(&target.link_file_name(scheme));
    })
}

fn current_link_handler<'a>(
    package: &'a Package,
    target: &Target,
    scheme: &str,
) -> Option<&'a LinkHandler> {
    if package.release != target.release
        || package.name != target.package
        || package.architecture != target.architecture
    {
        return None;
    }
    package.link_handlers.iter().find(|handler| {
        handler.entry == target.entry && handler.schemes.iter().any(|value| value == scheme)
    })
}

fn sync_links(data: &Path, packages: &[Package], pending: &[Release]) -> Result<()> {
    if !installed_executable(data).is_file() {
        return Ok(());
    }
    change_links(data, pending, |approvals| {
        approvals.retain(|_, approval| {
            let target = Target::from_uri(&approval.target).expect("validated link approval");
            if pending.contains(&target.release) {
                return true;
            }
            let handler = packages
                .iter()
                .find_map(|package| current_link_handler(package, &target, &approval.scheme));
            if let Some(handler) = handler {
                approval.name.clone_from(&handler.name);
            }
            handler.is_some()
        });
    })
}

fn read_link_approvals(data: &Path) -> Result<LinkApprovals> {
    let input = match fs::read(data.join(LINK_APPROVALS)) {
        Ok(input) => input,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).context("Read approved Ubuntu app links"),
    };
    let approvals: LinkApprovals =
        serde_json::from_slice(&input).context("Read approved Ubuntu app links")?;
    for (name, approval) in &approvals {
        let target = Target::from_uri(&approval.target)?;
        ensure!(
            valid_app_scheme(&approval.scheme) && target.link_file_name(&approval.scheme) == *name,
            "Invalid saved Ubuntu app link approval."
        );
    }
    Ok(approvals)
}

fn change_links(
    data: &Path,
    pending: &[Release],
    change: impl FnOnce(&mut LinkApprovals),
) -> Result<()> {
    let binary = installed_executable(data);
    fs::create_dir_all(data.join("arch-deb"))?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data.join("arch-deb/ubuntu-app-links.lock"))?;
    lock.lock().context("Lock Ubuntu app link approvals")?;
    let mut approvals = read_link_approvals(data)?;
    let previous = approvals.clone();
    change(&mut approvals);
    if previous != approvals {
        let updated = serde_json::to_vec(&approvals)?;
        publish(&data.join(LINK_APPROVALS), 0o600, |file| {
            file.write_all(&updated)
        })?;
    }
    let executable = exec_argument(&binary)?;
    let files = approvals
        .into_iter()
        .map(|(file, approval)| {
            let target = Target::from_uri(&approval.target)?;
            Ok((file, link_desktop_file(&executable, &target, &approval)))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let _lock = lock_inventory(data)?;
    publish_inventory(data, LINK_PREFIX, &files, pending)
}

fn link_desktop_file(executable: &str, target: &Target, approval: &LinkApproval) -> String {
    let keys = KeyFile::new();
    let name = approval.name.trim();
    let name = if name.is_empty() || name.chars().any(char::is_control) {
        target.package.clone()
    } else {
        name.chars().take(160).collect()
    };
    keys.set_string(GROUP, "Type", "Application");
    keys.set_string(
        GROUP,
        "Name",
        &format!("{name} (Ubuntu {})", target.release.as_str()),
    );
    keys.set_boolean(GROUP, "NoDisplay", true);
    keys.set_boolean(GROUP, "Terminal", false);
    keys.set_boolean(GROUP, OWNERSHIP_KEY, true);
    keys.set_value(
        GROUP,
        "Exec",
        &format!(
            "{executable} desktop --open-ubuntu-link {} %u",
            target.fields(SessionPreference::X11).join(" ")
        ),
    );
    keys.set_value(
        GROUP,
        "MimeType",
        &format!("{SCHEME_MIME_PREFIX}{};", approval.scheme),
    );
    keys.to_data().to_string()
}

fn lock_inventory(data: &Path) -> Result<File> {
    fs::create_dir_all(data.join("arch-deb"))?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data.join("arch-deb/applications.lock"))?;
    lock.lock()
        .context("Lock the Arch DEB application launchers")?;
    Ok(lock)
}

fn publish_inventory(
    data: &Path,
    prefix: &str,
    files: &BTreeMap<String, String>,
    repairing: &[Release],
) -> Result<()> {
    let applications = data.join("applications");
    let directory = applications.join("arch-deb");
    if files.is_empty() && !directory.try_exists()? {
        return Ok(());
    }

    fs::create_dir_all(&directory)?;
    ensure!(
        fs::symlink_metadata(&directory)?.is_dir(),
        "The Arch DEB applications directory is not a directory."
    );
    let pending = data.join(MIME_CACHE_PENDING);
    let mut refresh = pending.try_exists()?;
    let mut mark_refresh = || -> Result<()> {
        if !refresh {
            File::create(&pending)?.sync_all()?;
            refresh = true;
        }
        Ok(())
    };
    for (name, contents) in files {
        let path = directory.join(name);
        if let Some(existing) = existing_launcher(&path)? {
            if existing == *contents {
                continue;
            }
            ensure!(
                owned(&existing),
                "An existing desktop entry owns {}.",
                path.display()
            );
        }
        mark_refresh()?;
        publish(&path, 0o644, |file| file.write_all(contents.as_bytes()))?;
    }
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let file = entry.file_name();
        if let Some(name) = file.to_str()
            && scoped_file_name(name, prefix)
            && !files.contains_key(name)
            && entry.file_type()?.is_file()
            && existing_launcher(&entry.path())?.is_some_and(|contents| {
                owned(&contents) && !preserve_while_repairing(&contents, repairing)
            })
        {
            mark_refresh()?;
            fs::remove_file(entry.path())?;
        }
    }
    if refresh {
        refresh_mime_cache(&applications)?;
        fs::remove_file(pending)?;
    }
    Ok(())
}

fn referenced_icons(directory: &Path) -> Result<BTreeSet<PathBuf>> {
    let mut icons = BTreeSet::new();
    let files = match fs::read_dir(directory) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(icons),
        Err(error) => return Err(error.into()),
    };
    for file in files {
        let file = file?;
        if file
            .file_name()
            .to_str()
            .is_some_and(|name| scoped_file_name(name, CONTAINER_PREFIX))
            && file.file_type()?.is_file()
            && let Some(contents) = existing_launcher(&file.path())?
            && owned(&contents)
        {
            let keys = KeyFile::new();
            if keys
                .load_from_data(&contents, gtk::glib::KeyFileFlags::NONE)
                .is_ok()
                && let Ok(icon) = keys.string(GROUP, "Icon")
            {
                icons.insert(PathBuf::from(icon.as_str()));
            }
        }
    }
    Ok(icons)
}

fn preserve_while_repairing(contents: &str, pending: &[Release]) -> bool {
    if pending.is_empty() {
        return false;
    }
    let launcher_release = || {
        let keys = KeyFile::new();
        keys.load_from_data(contents, gtk::glib::KeyFileFlags::NONE)
            .ok()?;
        let command = keys.string(GROUP, "Exec").ok()?;
        let arguments = gtk::glib::shell_parse_argv(command.as_str()).ok()?;
        if arguments.get(1)? != "desktop"
            || !matches!(
                arguments.get(2)?.to_str()?,
                "--launch-ubuntu" | "--open-ubuntu-link"
            )
        {
            return None;
        }
        let fields: Vec<_> = arguments
            .get(3..3 + TARGET_ARGUMENTS)?
            .iter()
            .map(|field| field.to_str())
            .collect::<Option<_>>()?;
        Some(Target::from_fields(&fields).ok()?.release)
    };
    launcher_release().is_none_or(|release| pending.contains(&release))
}

fn scoped_file_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(".desktop"))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

pub(crate) fn wayland_launcher_id(data: &Path, release: Release, app_id: &str) -> Option<String> {
    let launchers = data.join("applications/arch-deb");
    let mut matches = Vec::new();
    for file in fs::read_dir(launchers).ok()?.flatten() {
        let name = file.file_name();
        let Some(name) = name
            .to_str()
            .filter(|name| scoped_file_name(name, CONTAINER_PREFIX))
        else {
            continue;
        };
        let Some(contents) = existing_launcher(&file.path())
            .ok()
            .flatten()
            .filter(|contents| owned(contents))
        else {
            continue;
        };
        let keys = KeyFile::new();
        if keys
            .load_from_data(&contents, gtk::glib::KeyFileFlags::NONE)
            .is_err()
            || keys.string(GROUP, RELEASE_KEY).ok().as_deref() != Some(release.as_str())
        {
            continue;
        }
        let exact = keys
            .string(GROUP, GUEST_ENTRY_KEY)
            .ok()
            .is_some_and(|file| file.strip_suffix(".desktop") == Some(app_id));
        let alias = keys
            .string(GROUP, GUEST_CLASS_KEY)
            .ok()
            .is_some_and(|class| class.eq_ignore_ascii_case(app_id));
        if exact || alias {
            matches.push((
                exact,
                format!("arch-deb-{}", name.trim_end_matches(".desktop")),
            ));
        }
    }
    let exact = matches.iter().any(|(exact, _)| *exact);
    let mut candidates = matches.into_iter().filter(|(entry, _)| *entry == exact);
    let (_, id) = candidates.next()?;
    candidates.next().is_none().then_some(id)
}

fn existing_launcher(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_LAUNCHER_BYTES as u64 => {
            let mut contents = String::new();
            File::open(path)?
                .take(MAX_LAUNCHER_BYTES as u64)
                .read_to_string(&mut contents)?;
            Ok(Some(contents))
        }
        Ok(_) => Ok(Some(String::new())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("Read the desktop launcher {}", path.display()))
        }
    }
}

fn owned(contents: &str) -> bool {
    contents.starts_with("[Desktop Entry]\n")
        && contents
            .lines()
            .take_while(|line| !line.starts_with("[Desktop Action "))
            .any(|line| line == concat!("X-ArchDeb-Ubuntu-Launcher", "=true"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync_to(data: &Path, packages: &[Package], pending: &[Release]) -> Result<()> {
        super::sync_to(data, packages, pending, &user_executable(data))
    }
    use gtk::gio::{
        DesktopAppInfo,
        prelude::{AppInfoExt, FileExt},
    };
    use std::os::unix::fs::PermissionsExt;

    fn package(entries: &[(&str, &str)]) -> Package {
        Package {
            name: "fixture-app".into(),
            version: "1.0-1".into(),
            architecture: "all".into(),
            release: Release::Noble,
            launchable: !entries.is_empty(),
            menu_entries: entries
                .iter()
                .map(|(file, name)| Entry {
                    file: (*file).to_owned(),
                    name: (*name).to_owned(),
                    metadata: Metadata::default(),
                    icon_reference: None,
                    icon: None,
                    terminal: false,
                    from_dependency: false,
                    documents: None,
                    actions: Vec::new(),
                })
                .collect(),
            link_handlers: Vec::new(),
            graphics_ready: false,
            publisher: None,
            publisher_verified: false,
        }
    }

    #[test]
    fn taskbar_uses_the_managed_launcher_for_native_and_scoped_windows() -> Result<()> {
        let work = tempfile::tempdir()?;
        let launchers = work.path().join("applications/arch-deb");
        fs::create_dir_all(&launchers)?;
        let mut fixture = package(&[("org.example.Editor.desktop", "Editor")]);
        let target = Target::from_fields(&[
            "container",
            "24.04",
            "fixture-app",
            "all",
            "org.example.Editor.desktop",
            "auto",
        ])?;
        let keys = KeyFile::new();
        keys.set_string(GROUP, "StartupWMClass", "fixture-editor");
        let entry = &mut fixture.menu_entries[0];
        entry.metadata = Metadata::parse(&keys);
        let native = desktop_file("/usr/bin/arch-deb", &target, entry, None, true);
        let scoped = desktop_file("/usr/bin/arch-deb", &target, entry, None, false);
        assert!(native.contains("\nStartupWMClass=fixture-editor\n"));
        assert!(scoped.contains(&format!("\nStartupWMClass={}\n", target.desktop_id())));
        fs::write(launchers.join(target.file_name()), scoped)?;
        for identity in ["org.example.Editor", "fixture-editor"] {
            assert_eq!(
                wayland_launcher_id(work.path(), Release::Noble, identity),
                Some(target.desktop_id())
            );
            assert_eq!(
                wayland_launcher_id(work.path(), Release::Jammy, identity),
                None
            );
        }
        assert_eq!(
            wayland_launcher_id(work.path(), Release::Noble, "unrelated"),
            None
        );
        fs::remove_file(launchers.join(target.file_name()))?;
        assert_eq!(
            wayland_launcher_id(work.path(), Release::Noble, "org.example.Editor"),
            None
        );
        Ok(())
    }

    #[test]
    fn uninstall_requests_require_an_exact_automatic_container_target() -> Result<()> {
        let uri =
            "arch-deb-uninstall://container/24.04/fixture-app/all/org.archdeb.Fixture.desktop/auto";
        let target = Target::from_uninstall_uri(uri)?;
        assert_eq!(target.uninstall_uri(), uri);
        let mut args = target.fields(target.mode).map(OsString::from).to_vec();
        assert_eq!(Target::uninstall_from_args(&args)?, target);
        args.push("other.deb".into());
        assert!(Target::uninstall_from_args(&args).is_err());
        assert!(Target::from_uninstall_uri(&uri.replace("/auto", "/wayland")).is_err());
        assert!(Target::from_uninstall_uri(&uri.replace("/container/", "/arch/")).is_err());
        assert!(Target::from_uninstall_uri(&format!("{uri}/ignored")).is_err());
        Ok(())
    }

    #[test]
    fn menu_target_round_trips_and_rejects_unscoped_arguments() -> Result<()> {
        let uri =
            "arch-deb-launch://container/24.04/fixture-app/all/org.archdeb.Fixture.desktop/wayland";
        let target = Target::from_uri(uri)?;
        assert_eq!(target.mode, SessionPreference::Wayland);
        assert_eq!(target.uri(), uri);
        let args = target.fields(target.mode).map(OsString::from);
        assert_eq!(Target::from_args(&args)?, (target.clone(), Vec::new()));
        let legacy_uri = uri.replace("/wayland", "/x11");
        let legacy = Target::from_uri(&legacy_uri)?;
        assert_eq!(legacy.mode, SessionPreference::X11);
        assert_eq!(legacy.uri(), legacy_uri);
        let automatic_uri = uri.replace("/wayland", "/auto");
        let automatic = Target::from_uri(&automatic_uri)?;
        assert_eq!(automatic.mode, SessionPreference::Automatic);
        assert_eq!(automatic.uri(), automatic_uri);
        let args = automatic.fields(automatic.mode).map(OsString::from);
        assert_eq!(Target::from_args(&args)?, (automatic.clone(), Vec::new()));
        assert_eq!(automatic.file_name(), legacy.file_name());
        assert_eq!(automatic.file_name(), target.file_name());
        let legacy_identity = "container/24.04/fixture-app/all/org.archdeb.Fixture.desktop/x11";
        assert_eq!(
            automatic.file_name(),
            format!(
                "{CONTAINER_PREFIX}{:x}.desktop",
                Sha256::digest(legacy_identity)
            ),
        );
        let armhf = uri.replace("/all/", "/armhf/");
        assert_eq!(Target::from_uri(&armhf)?.uri(), armhf);
        for bad in [
            uri.replace("://container/", "://unknown/"),
            uri.replace("org.archdeb.Fixture", "../outside"),
            uri.replace("fixture-app", "-f"),
            uri.replace("/all/", "/ppc64el/"),
            uri.replace("/wayland", "/wayland?exec=other"),
            uri.replace("/24.04/", "/24.10/"),
            uri.replace("Fixture", "Fixture%0aExec"),
        ] {
            assert!(Target::from_uri(&bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn menu_action_target_preserves_mode_and_rejects_attachments() -> Result<()> {
        let address = "arch-deb-launch://container/24.04/nautilus/amd64/org.gnome.Nautilus.desktop";
        for mode in ["auto", "x11", "wayland"] {
            let target = Target::from_uri(&format!("{address}/{mode}"))?;
            let mut args = target.fields(target.mode).map(OsString::from).to_vec();
            args.push("new-window".into());
            assert_eq!(
                Target::action_from_args(&args)?,
                (target.clone(), "new-window".into())
            );
            args.push("/tmp/a file.txt".into());
            assert!(Target::action_from_args(&args).is_err());

            let forwarded = gtk::gio::File::for_uri(&target.action_uri("new-window")).uri();
            assert_eq!(
                Target::from_action_uri(&forwarded)?,
                (target, "new-window".into())
            );
        }
        let uri = Target::from_uri(&format!("{address}/auto"))?.action_uri("new-window");
        for bad in [
            uri.replace("new-window", "new/window"),
            uri.replace("new-window", "new%20window"),
            uri.replace("new-window", "new-window?exec=other"),
            uri.replace("new-window", "new-window\nExec=other"),
            uri.replace("new-window", ""),
        ] {
            assert!(Target::from_action_uri(&bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn reads_only_declared_desktop_actions_with_a_label_and_launch_method() -> Result<()> {
        let keys = KeyFile::new();
        keys.load_from_data(
            "[Desktop Entry]\nType=Application\nName=Files\nExec=nautilus --new-window %U\n\
             Actions=new-window;Wayland;new-window;missing;no-name;unsafe;local/name;dbus-only;\n\
             [Desktop Action new-window]\nName=New Window\nExec=nautilus --new-window\n\
             [Desktop Action Wayland]\nName=Réouvrir \\\\ fenêtres; 100%\nExec=nautilus --new-window\n\
             [Desktop Action no-name]\nExec=nautilus\n\
             [Desktop Action unsafe]\nName=Injected\\nExec=invalid\nExec=nautilus\n\
             [Desktop Action local/name]\nName=Unsafe identifier\nExec=nautilus\n\
             [Desktop Action extra]\nName=Unlisted action\nExec=nautilus\n\
             [Desktop Action dbus-only]\nName=D-Bus action\n",
            gtk::glib::KeyFileFlags::NONE,
        )?;
        let actions = desktop_actions(&keys);
        assert_eq!(
            actions
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["new-window", "Wayland"]
        );
        assert_eq!(actions[0].name, "New Window");
        assert_eq!(actions[1].name, "Réouvrir \\ fenêtres; 100%");
        keys.set_boolean(GROUP, "DBusActivatable", true);
        assert_eq!(desktop_actions(&keys).last().unwrap().id, "dbus-only");
        let prior: Entry =
            serde_json::from_str(r#"{"file":"org.gnome.Nautilus.desktop","name":"Files"}"#)?;
        assert!(prior.actions.is_empty());
        Ok(())
    }

    #[test]
    fn generated_actions_keep_the_shortcut_small_enough_for_refresh() -> Result<()> {
        let package = package(&[("large.desktop", "Large action list")]);
        let mut entry = package.menu_entries.into_iter().next().unwrap();
        entry.actions = (0..200)
            .map(|index| MenuAction {
                id: format!("action-{index}"),
                name: "\\".repeat(160),
            })
            .collect();
        let target = Target::from_uri(
            "arch-deb-launch://container/24.04/fixture-app/all/large.desktop/x11",
        )?;
        let rendered = desktop_file("/usr/bin/arch-deb", &target, &entry, None, false);
        assert!(rendered.len() <= MAX_LAUNCHER_BYTES);
        let keys = KeyFile::new();
        keys.load_from_data(&rendered, gtk::glib::KeyFileFlags::NONE)?;
        let actions = keys.string_list(GROUP, "Actions")?;
        assert_eq!(
            &actions[..4],
            ["PrivateX11", "Wayland", "Uninstall", "Ubuntu-action-0"]
        );
        assert!(actions.len() < entry.actions.len());
        Ok(())
    }

    #[test]
    fn app_links_preserve_uri_bytes_and_reject_default_protocols() -> Result<()> {
        let target = Target::from_uri(
            "arch-deb-launch://container/24.04/fixture-app/all/org.archdeb.Fixture.desktop/x11",
        )?;
        let uri = "Fixture-Link://callback/%2fkeep?first=a%20b&second=%25%252F#tail";
        let link = AppLink::parse(uri)?;
        assert_eq!(link.scheme(), "fixture-link");
        let mut args = target.fields(target.mode).map(OsString::from).to_vec();
        args.push(uri.into());
        assert_eq!(
            Target::link_from_args(&args)?,
            (target.clone(), link.clone())
        );
        args.push(uri.into());
        assert!(Target::link_from_args(&args).is_err());
        let uri = target.link_uri(&link);
        assert_eq!(Target::from_link_uri(&uri)?, (target, link));
        assert!(Target::from_link_uri(&format!("{uri}/other")).is_err());
        for invalid in [
            "https://example.org",
            "file:///tmp/secret",
            "arch-deb-update://check",
            "fixture-link:",
            "fixture-link:bad%zx",
            "fixture-link:line\nnew",
            "--fixture-link:test",
        ] {
            assert!(AppLink::parse(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn declared_mail_links_preserve_compose_fields_across_desktop_dispatch() -> Result<()> {
        let keys = KeyFile::new();
        keys.load_from_data(
            "[Desktop Entry]\nType=Application\nExec=thunderbird %u\nMimeType=x-scheme-handler/mailto;x-scheme-handler/http;\n",
            gtk::glib::KeyFileFlags::NONE,
        )?;
        assert_eq!(link_schemes(&keys), ["mailto"]);

        let target = Target::from_uri(
            "arch-deb-launch://container/24.04/thunderbird/amd64/thunderbird.desktop/x11",
        )?;
        for uri in [
            "mailto:",
            "mailto:draft@example.invalid?subject=Caf%C3%A9%20draft&body=One%0D%0ATwo",
        ] {
            let link = AppLink::parse(uri)?;
            assert_eq!(link.scheme(), "mailto");
            assert_eq!(link.as_str(), uri);
            assert_eq!(
                Target::from_link_uri(&target.link_uri(&link))?,
                (target.clone(), link)
            );
        }
        assert!(AppLink::parse("mailto:draft@example.invalid?attach=unapproved").is_err());
        Ok(())
    }

    #[test]
    fn app_link_approval_exports_one_scheme_and_is_pruned_when_missing() -> Result<()> {
        let data = tempfile::tempdir()?;
        let data = data.path();
        fs::create_dir_all(data.join("arch-deb/bin"))?;
        File::create(data.join("arch-deb/bin/arch-deb"))?;
        let mut package = package(&[]);
        let handler = "fixture-link.desktop";
        let scheme = "fixture-link";
        package.link_handlers = vec![LinkHandler {
            entry: handler.into(),
            name: "Fixture link handler".into(),
            schemes: vec![scheme.into(), "fixture-other".into()],
        }];
        let target = link_target(&package, handler, scheme)?;
        let name = target.link_file_name(scheme);
        change_links(data, &[], |approvals| {
            approvals.insert(
                name.clone(),
                LinkApproval {
                    target: target.uri(),
                    scheme: scheme.into(),
                    name: "Fixture link handler".into(),
                },
            );
        })?;
        let path = data.join("applications/arch-deb").join(&name);
        let content = fs::read_to_string(&path)?;
        let keys = KeyFile::new();
        keys.load_from_data(&content, gtk::glib::KeyFileFlags::NONE)?;
        assert!(keys.boolean(GROUP, "NoDisplay")?);
        assert_eq!(
            keys.string(GROUP, "MimeType")?,
            "x-scheme-handler/fixture-link;"
        );
        assert!(keys.string(GROUP, "Exec")?.ends_with(
            "--open-ubuntu-link container 24.04 fixture-app all fixture-link.desktop x11 %u"
        ));
        assert_eq!(read_link_approvals(data)?.len(), 1);
        sync_links(data, &[package], &[])?;
        assert!(path.is_file());
        sync_links(data, &[], &[Release::Noble])?;
        assert!(path.is_file());
        sync_links(data, &[], &[])?;
        assert!(!path.exists());
        assert!(read_link_approvals(data)?.is_empty());
        Ok(())
    }

    #[test]
    fn publishes_only_local_documents_with_a_supported_exec_or_dbus_open() -> Result<()> {
        let keys = KeyFile::new();
        keys.load_from_data(
            "[Desktop Entry]\nMimeType=text/plain;application/pdf;Application/PDF;x-scheme-handler/https;inode/directory;application/x-deb;text/*;invalid;\nExec=fixture --tag=%%F %f\n",
            gtk::glib::KeyFileFlags::NONE,
        )?;
        let single = document_support(&keys).context("Expected a single local file argument")?;
        assert_eq!(
            single.mime_types,
            ["application/pdf", "inode/directory", "text/plain"]
        );
        assert!(single.accepts_folders());
        assert!(single.accepts_files());
        assert!(single.accepts(1));
        assert!(!single.accepts(2));

        keys.set_string(GROUP, "Exec", "fixture %U");
        let multiple = document_support(&keys).context("Expected a list of guest file URIs")?;
        assert!(multiple.accepts(2));
        assert!(!multiple.accepts(0));
        assert!(multiple.accepts(33));

        keys.set_string(GROUP, "Exec", "fixture %f %F");
        assert!(document_support(&keys).is_none());
        keys.set_string(GROUP, "Exec", "fixture %%f");
        assert!(document_support(&keys).is_none());
        keys.set_boolean(GROUP, "DBusActivatable", true);
        assert!(document_support(&keys).unwrap().accepts(2));
        Ok(())
    }

    #[test]
    fn inherited_launchers_are_deduplicated_and_yield_to_their_tracked_owner() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let data = directory.path();
        let binary = data.join("arch-deb/bin/arch-deb");
        fs::create_dir_all(binary.parent().unwrap())?;
        File::create(binary)?;
        let file = "org.archdeb.Component.desktop";
        let mut component = package(&[(file, "Component")]);
        component.name = "component".into();
        let mut first = component.clone();
        first.name = "suite-a".into();
        first.menu_entries[0].from_dependency = true;
        let mut second = first.clone();
        second.name = "suite-z".into();
        let mut other_release = first.clone();
        other_release.release = Release::Jammy;
        let menu = data.join("applications/arch-deb");
        let target = |package: &Package| -> Result<Target> {
            Target::from_fields(&[
                "container",
                package.release.as_str(),
                &package.name,
                &package.architecture,
                file,
                "auto",
            ])
        };
        let path =
            |package: &Package| -> Result<PathBuf> { Ok(menu.join(target(package)?.file_name())) };

        sync_to(
            data,
            &[second.clone(), first.clone(), other_release.clone()],
            &[],
        )?;
        assert!(path(&first)?.is_file());
        assert!(!path(&second)?.exists());
        assert!(path(&other_release)?.is_file());
        let suite = KeyFile::new();
        suite.load_from_data(
            &fs::read_to_string(path(&first)?)?,
            gtk::glib::KeyFileFlags::NONE,
        )?;
        assert_eq!(
            suite.string(UNINSTALL_ACTION, "Name")?,
            "Uninstall suite-a…"
        );
        let suite_target = target(&first)?;
        suite_target.require_uninstall_launcher(data)?;
        assert_eq!(
            suite_target.suite_entry_for_uninstall(&first)?.as_deref(),
            Some("Component")
        );
        assert!(
            suite_target
                .suite_entry_for_uninstall(&package(&[]))
                .is_err()
        );
        sync_to(
            data,
            &[first.clone(), second.clone(), other_release.clone()],
            &[],
        )?;
        assert!(path(&first)?.is_file());
        assert!(!path(&second)?.exists());

        sync_to(
            data,
            &[
                first.clone(),
                second.clone(),
                component.clone(),
                other_release.clone(),
            ],
            &[],
        )?;
        assert!(path(&component)?.is_file());
        assert!(!path(&first)?.exists());
        assert!(!path(&second)?.exists());
        assert!(path(&other_release)?.is_file());
        assert!(suite_target.require_uninstall_launcher(data).is_err());
        let direct_target = target(&component)?;
        direct_target.require_uninstall_launcher(data)?;
        assert_eq!(direct_target.suite_entry_for_uninstall(&component)?, None);
        sync_to(data, &[second.clone(), first.clone(), other_release], &[])?;
        assert!(path(&first)?.is_file());
        assert!(!path(&component)?.exists());

        let serialized = serde_json::to_value(&component.menu_entries[0])?;
        assert!(serialized.get("from_dependency").is_none());
        assert!(!serde_json::from_value::<Entry>(serialized)?.from_dependency);
        Ok(())
    }

    #[test]
    fn menu_inventory_never_imports_guest_commands_and_prunes_only_its_own_launchers() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let data = directory.path().join("data with spaces");
        let binary = data.join("arch-deb/bin/arch-deb");
        fs::create_dir_all(binary.parent().unwrap())?;
        fs::write(
            &binary,
            "#!/bin/sh\noutput=\"${0%/*}/launch-args\"\nprintf '%s\\n' \"$@\" > \"$output.tmp\"\nmv -- \"$output.tmp\" \"$output\"\n",
        )?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        let package = package(&[
            ("org.archdeb.Fixture.desktop", "Éditeur d’Ubuntu"),
            ("org.archdeb.Unsafe.desktop", "App\nExec=bad"),
        ]);
        let initial =
            |file| Target::from_fields(&["container", "24.04", "fixture-app", "all", file, "x11"]);
        let good = initial("org.archdeb.Fixture.desktop")?;
        let extra = initial("org.archdeb.Unsafe.desktop")?;
        let menu = data.join("applications/arch-deb");
        sync_to(&data, std::slice::from_ref(&package), &[])?;
        let pending = data.join(MIME_CACHE_PENDING);
        fs::write(&pending, [])?;
        sync_to(&data, std::slice::from_ref(&package), &[])?;
        assert!(!pending.exists());
        let good_path = menu.join(good.file_name());
        let good_contents = fs::read_to_string(&good_path)?;
        assert!(owned(&good_contents));
        assert!(good_contents.contains("Name=Éditeur d’Ubuntu (Ubuntu 24.04)"));
        assert!(good_contents.contains(&format!("Exec=\"{}\" desktop --launch-ubuntu container 24.04 fixture-app all org.archdeb.Fixture.desktop auto", binary.display())));
        assert!(good_contents.contains("org.archdeb.Fixture.desktop wayland"));
        let parsed = DesktopAppInfo::from_filename(&good_path)
            .context("Read the generated desktop entry with GIO")?;
        assert_eq!(parsed.display_name(), "Éditeur d’Ubuntu (Ubuntu 24.04)");
        assert_eq!(
            parsed.list_actions(),
            ["PrivateX11", "Wayland", "Uninstall"]
        );
        assert_eq!(parsed.action_name("Uninstall"), "Uninstall…");
        good.require_uninstall_launcher(&data)?;
        let keys = KeyFile::new();
        keys.load_from_data(&good_contents, gtk::glib::KeyFileFlags::NONE)?;
        keys.set_value(UNINSTALL_ACTION, "Exec", "/usr/bin/true");
        fs::write(&good_path, keys.to_data().as_bytes())?;
        assert!(good.require_uninstall_launcher(&data).is_err());
        fs::write(&good_path, good_contents)?;
        parsed.launch(&[], None::<&gtk::gio::AppLaunchContext>)?;
        let launched = binary.with_file_name("launch-args");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !launched.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            fs::read_to_string(launched)?,
            "desktop\n--launch-ubuntu\ncontainer\n24.04\nfixture-app\nall\norg.archdeb.Fixture.desktop\nauto\n"
        );

        let launched = binary.with_file_name("launch-args");
        fs::remove_file(&launched)?;
        parsed.launch_action("Uninstall", None::<&gtk::gio::AppLaunchContext>);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !launched.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            fs::read_to_string(launched)?,
            "desktop\n--uninstall-ubuntu\ncontainer\n24.04\nfixture-app\nall\norg.archdeb.Fixture.desktop\nauto\n"
        );

        let mut documents = package.clone();
        documents.menu_entries[0].terminal = true;
        documents.menu_entries[0].documents = Some(DocumentSupport {
            mime_types: vec!["text/plain".into(), "x-scheme-handler/https".into()],
            multiple: true,
        });
        documents.menu_entries[0].actions = vec![
            MenuAction {
                id: "new-window".into(),
                name: "New Window".into(),
            },
            MenuAction {
                id: "Wayland".into(),
                name: "Réouvrir \\ fenêtres; 100%".into(),
            },
            MenuAction {
                id: "new-window".into(),
                name: "Duplicate action".into(),
            },
            MenuAction {
                id: "fake".into(),
                name: "Injected\nExec=bad".into(),
            },
        ];
        sync_to(&data, &[documents], &[])?;
        let contents = fs::read_to_string(&good_path)?;
        assert!(contents.contains("Icon=utilities-terminal"));
        assert!(contents.contains("Terminal=false"));
        let launcher =
            DesktopAppInfo::from_filename(&good_path).context("Read the Open With entry")?;
        assert_eq!(launcher.supported_types(), ["text/plain"]);
        assert_eq!(
            launcher.list_actions(),
            [
                "PrivateX11",
                "Wayland",
                "Uninstall",
                "Ubuntu-new-window",
                "Ubuntu-Wayland"
            ]
        );
        assert_eq!(
            launcher.action_name("Ubuntu-Wayland"),
            "Réouvrir \\ fenêtres; 100%"
        );
        let first = data.join("draft one/café notes.txt");
        let second = data.join("draft two/café notes.txt");
        let files = [
            gtk::gio::File::for_path(&first),
            gtk::gio::File::for_path(&second),
        ];
        let output = binary.with_file_name("launch-args");
        fs::remove_file(&output)?;
        launcher.launch(&files, None::<&gtk::gio::AppLaunchContext>)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !output.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            fs::read_to_string(&output)?,
            format!(
                "desktop\n--launch-ubuntu\ncontainer\n24.04\nfixture-app\nall\norg.archdeb.Fixture.desktop\nauto\n{}\n{}\n",
                first.display(),
                second.display()
            )
        );
        fs::remove_file(&output)?;
        launcher.launch_action("Ubuntu-new-window", None::<&gtk::gio::AppLaunchContext>);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !output.is_file() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            fs::read_to_string(&output)?,
            "desktop\n--launch-ubuntu-action\ncontainer\n24.04\nfixture-app\nall\norg.archdeb.Fixture.desktop\nauto\nnew-window\n"
        );
        let extra_contents = fs::read_to_string(menu.join(extra.file_name()))?;
        assert!(extra_contents.contains("Name=fixture-app (Ubuntu 24.04)"));
        assert!(!extra_contents.contains("Exec=bad"));

        let unrelated = menu.join(format!("{CONTAINER_PREFIX}{}.desktop", "a".repeat(64)));
        fs::write(&unrelated, "[Desktop Entry]\nName=My custom entry\n")?;
        let mut updated = package.clone();
        updated.menu_entries.pop();
        sync_to(&data, &[updated], &[])?;
        assert!(good_path.is_file());
        assert!(!menu.join(extra.file_name()).exists());
        assert!(unrelated.is_file());
        let mut other_release = package.clone();
        other_release.release = Release::Jammy;
        sync_to(&data, &[package, other_release], &[])?;
        let other_target = Target::from_uri(
            "arch-deb-launch://container/22.04/fixture-app/all/org.archdeb.Fixture.desktop/x11",
        )?;
        let other_path = menu.join(other_target.file_name());
        assert!(other_path.is_file());
        sync_to(&data, &[], &[Release::Noble])?;
        assert!(good_path.is_file());
        assert!(!other_path.exists());
        sync_to(&data, &[], &[])?;
        assert!(!good_path.exists());
        assert!(unrelated.is_file());
        Ok(())
    }

    #[test]
    fn launcher_icons_are_preserved_for_other_releases_and_pruned_after_last_use() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let data = workspace.path().join("data with spaces");
        let binary = data.join("arch-deb/bin/arch-deb");
        fs::create_dir_all(binary.parent().unwrap())?;
        fs::write(binary, [])?;
        let make_icon = |color| -> Result<LauncherIcon> {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&[color, 1, 2])?;
            writer.finish()?;
            LauncherIcon::from_png(&bytes)
        };
        let mut noble = package(&[("fixture.desktop", "Fixture")]);
        noble.menu_entries[0].icon = Some(make_icon(12)?);
        let mut jammy = noble.clone();
        jammy.release = Release::Jammy;
        let path = |package: &Package| -> Result<PathBuf> {
            let target = Target::from_fields(&[
                "container",
                package.release.as_str(),
                &package.name,
                &package.architecture,
                &package.menu_entries[0].file,
                "x11",
            ])?;
            let text =
                fs::read_to_string(data.join("applications/arch-deb").join(target.file_name()))?;
            let keys = KeyFile::new();
            keys.load_from_data(&text, gtk::glib::KeyFileFlags::NONE)?;
            Ok(PathBuf::from(keys.string(GROUP, "Icon")?.as_str()))
        };
        sync_to(&data, &[noble.clone(), jammy.clone()], &[])?;
        let old_icon = path(&noble)?;
        assert!(old_icon.is_file());
        assert_eq!(path(&jammy)?, old_icon);
        let unrelated = old_icon.with_file_name("user-picture.png");
        fs::write(&unrelated, "owned by the user")?;

        let cached: Package = serde_json::from_str(&serde_json::to_string(&jammy)?)?;
        noble.menu_entries[0].icon = Some(make_icon(42)?);
        sync_to(&data, &[noble.clone(), cached], &[])?;
        let new_icon = path(&noble)?;
        assert!(new_icon.is_file());
        assert_ne!(new_icon, old_icon);
        assert_eq!(path(&jammy)?, old_icon);

        sync_to(&data, &[], &[Release::Jammy])?;
        assert!(old_icon.is_file());
        assert!(!new_icon.exists());
        sync_to(&data, &[], &[])?;
        assert!(!old_icon.exists());
        assert!(unrelated.is_file());
        Ok(())
    }
}
