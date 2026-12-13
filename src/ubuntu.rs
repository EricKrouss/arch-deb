use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use gtk::glib::{KeyFile, KeyFileFlags};
use tempfile::{NamedTempFile, TempDir};

use crate::deb;
use crate::local_deb::{SourceStamp, copy_deb, open_deb};
use crate::publisher_catalog::{MozillaApp, mozilla_snap_transition};
use crate::publisher_feed::{self, Source};
use crate::ubuntu_apt_plan::{
    self, ConfirmDowngrades, ConfirmRemovals, Downgrade, DowngradeCancelled, Removal,
};
use crate::ubuntu_audio::{self, Microphone, Playback, Player};
use crate::ubuntu_browser::{self, BrowserRelay, CodeUpdateGate};
use crate::ubuntu_display::{Display, SessionKind, SessionPreference, viewer_path};
use crate::ubuntu_files::{self, Document};
use crate::ubuntu_menu::{
    AppLink, Entry, LinkHandler, desktop_actions, document_support, link_schemes, valid_action_id,
    valid_entry_file,
};
use crate::ubuntu_menu_metadata::Metadata as MenuMetadata;
use crate::ubuntu_print_relay::PrintRelay;
use crate::ubuntu_publisher;
use crate::ubuntu_release::{Architecture, Release, ReleaseHint, is_secondary_architecture};
use crate::ubuntu_repository_hints::RepositoryHint;
use crate::ubuntu_wayland;
use crate::vscode::{Pacman, State};

#[cfg(test)]
#[path = "ubuntu_apt_archive_tests.rs"]
mod apt_archive_tests;
#[path = "ubuntu_apt_archives.rs"]
mod apt_archives;
#[path = "ubuntu_arch_desktop.rs"]
mod arch_desktop;
#[cfg(test)]
#[path = "ubuntu_companion_recovery_tests.rs"]
mod companion_recovery_tests;
#[path = "ubuntu_companions.rs"]
mod companions;
#[path = "ubuntu_crontab.rs"]
mod crontab;
#[path = "ubuntu_crontab_guest.rs"]
mod crontab_guest;
#[path = "ubuntu_desktop_action.rs"]
mod desktop_action;
#[cfg(test)]
#[path = "ubuntu_desktop_activation_tests.rs"]
mod desktop_activation_tests;
#[path = "ubuntu_desktop_dependencies.rs"]
mod desktop_dependencies;
#[cfg(test)]
#[path = "ubuntu_environment_archive_tests.rs"]
mod environment_archive_tests;
#[path = "ubuntu_gpu.rs"]
mod gpu;
#[path = "ubuntu_icon_guest.rs"]
mod icon_guest;
#[path = "ubuntu_keyring_unlock.rs"]
mod keyring_unlock;
#[path = "ubuntu_mozilla.rs"]
mod mozilla_source;
#[cfg(test)]
#[path = "ubuntu_multiarch_publisher_tests.rs"]
mod multiarch_publisher_tests;
#[path = "ubuntu_notification_guest.rs"]
mod notification_guest;
#[path = "ubuntu_notifications.rs"]
mod notifications;
#[path = "ubuntu_open_uri.rs"]
mod open_uri;
#[path = "ubuntu_portable.rs"]
mod portable;
#[path = "ubuntu_portable_bundle.rs"]
mod portable_bundle;
#[path = "ubuntu_portable_oci.rs"]
mod portable_oci;
#[path = "ubuntu_print_guest.rs"]
mod print_guest;
#[cfg(test)]
#[path = "ubuntu_publisher_architecture_tests.rs"]
mod publisher_architecture_tests;
#[path = "ubuntu_recovery_archives.rs"]
mod recovery_archives;
#[cfg(test)]
#[path = "ubuntu_reinstall_tests.rs"]
mod reinstall_tests;
#[cfg(test)]
#[path = "ubuntu_repeated_recovery_tests.rs"]
mod repeated_recovery_tests;
#[path = "ubuntu_restart.rs"]
mod restart;
#[path = "ubuntu_runtime.rs"]
mod runtime;
#[path = "ubuntu_saved_configurations.rs"]
mod saved_configuration;
#[cfg(test)]
#[path = "ubuntu_saved_configuration_tests.rs"]
mod saved_configuration_tests;
#[path = "ubuntu_services.rs"]
mod services;
#[cfg(test)]
#[path = "ubuntu_signed_recovery_tests.rs"]
mod signed_recovery_tests;
#[path = "ubuntu_target_update.rs"]
mod target_update;
#[path = "ubuntu_user_services.rs"]
mod user_services;
#[path = "ubuntu_vscode.rs"]
mod vscode_source;
#[path = "ubuntu_wallet.rs"]
mod wallet;

pub(crate) use crate::ubuntu_publisher::{
    Check as PublisherCheck, FeedPreview, Update as PublisherUpdate,
};
pub(crate) use portable::{export_backup, read_backup, restore_backup};
pub(crate) use portable_bundle::BackupReview;
pub(crate) use restart::{RestartRecovery, recover_restart, restart_recoveries};
use runtime::require_rootless;
pub(crate) use saved_configuration::{remove_saved_configurations, saved_configurations};
pub(crate) use services::{
    ServiceEnvironment, enable_services, forward_service_port, service_environments,
    start_services, stop_services,
};
pub(crate) use target_update::{apply_apt_update, check_apt_update, check_apt_updates};
pub(crate) use user_services::{
    UserService, UserServiceAction, change_user_service, package_user_services,
};
pub(crate) use wallet::{WalletPassword, forget_wallet, remember_wallet, wallet_available};

const PODMAN: &str = "/usr/bin/podman";
pub(crate) const DPKG_FORMAT: &str =
    "${db:Status-Status}\t${Package}\t${Version}\t${Architecture}\n";
const MAX_FILES: usize = 32;
const OUTPUT_LIMIT: usize = 1024 * 1024;
const MAX_REPLAY_LOG_BYTES: usize = 256 * 1024;
const MAX_REMOVAL_RECORD_BYTES: u64 = 4 * 1024 * 1024;
const DESKTOP_USER: &str = "archdeb-app";
const DESKTOP_HOME: &str = "/home/archdeb-app";
const DISPLAY_NUMBER: &str = ":89";
const CONFIGURATION_DIRECTORY: &str = "/tmp/arch-deb-config.";
const DISPLAY_DIRECTORY: &str = "/tmp/arch-deb-display.";
const SERVICE_STAGING_DIRECTORY: &str = "/var/tmp/arch-deb.";
const ARCHIVE_REPLAY_DIRECTORY: &str = "/var/tmp/arch-deb-replay.";
const MAX_DESKTOP_ENTRY_BYTES: usize = 64 * 1024;
const DESKTOP_ENTRY_DIRECTORY: &str = "/usr/share/applications/";
const DESKTOP_PORTAL_PACKAGES: &[&str] = &["xdg-desktop-portal", "xdg-desktop-portal-gtk"];
const UBUNTU_PORTS: &str = "ports.ubuntu.com/ubuntu-ports";
const ARMHF_SOURCES: &str = "/etc/apt/sources.list.d/arch-deb-armhf.sources";
const UBUNTU_SOURCES: &str = "/etc/apt/sources.list.d/ubuntu.sources";
const MAX_UBUNTU_SOURCES: usize = 64 * 1024;
const PUBLISH_ARMHF_SOURCES: &str = r#"
set -eu
umask 022
target=$1
contents=$2
temporary=$(/usr/bin/mktemp -- "${target%/*}/.arch-deb-armhf.XXXXXXXX")
trap '/usr/bin/rm -f -- "$temporary"' EXIT
printf '%s' "$contents" > "$temporary"
/usr/bin/chmod 0644 -- "$temporary"
/usr/bin/ln -T -- "$temporary" "$target"
"#;
const FILTER_UBUNTU_SOURCES: &str = r#"
set -eu
target=$1
test -f "$target"
test ! -L "$target"
temporary=$(/usr/bin/mktemp -- "${target%/*}/.arch-deb-sources.XXXXXXXX")
trap '/usr/bin/rm -f -- "$temporary"' EXIT
printf '%s' "$3" > "$temporary"
/usr/bin/chmod --reference="$target" -- "$temporary"
/usr/bin/chown --reference="$target" -- "$temporary"
printf '%s' "$2" | /usr/bin/cmp -s -- - "$target"
/usr/bin/mv -T -- "$temporary" "$target"
"#;
const READ_GUEST_FILE: &str = r#"
if [ -f "$2" ]; then
    exec /usr/bin/timeout 2s /usr/bin/head "$1" -- "$2"
fi
"#;
const READ_ARCH_SHORTCUT: &str = r#"
export LC_ALL=C LANGUAGE=C
/usr/bin/dpkg-query --show --showformat "$1" -- "$2"
if [ -f /usr/bin/xdg-open ] && [ "$(/usr/bin/realpath -e /usr/bin/xdg-open)" = /usr/bin/xdg-open ]; then
    printf '1\n'
else
    printf '0\n'
fi
owner=$(/usr/bin/dpkg-query --search -- "$4" 2>/dev/null) || exit 0
# A diversion or multiple owners produces a different response. Let ordinary
# package and dependency discovery handle those cases.
if [ "$owner" = "$3: $4" ] || [ "$owner" = "$2: $4" ]; then
    exec /bin/sh -c "$5" arch-deb-desktop-entry "$6" "$4"
fi
"#;
const CHECK_GUEST_PRINT_SETUP: &str = r#"
if [ -n "${CUPS_SERVER:-}" ] || [ -S /run/cups/cups.sock ] ||
    [ -f /etc/cups/client.conf ] || [ -f "$HOME/.cups/client.conf" ]; then
    printf '%s\n' configured
fi
"#;
const DISPLAY_SUPERVISOR: &str = r#"
exec 4<&0
"$@" 4<&- &
compositor=$!
(
    IFS= read -r stop <&4 || :
    kill -TERM "$compositor" 2>/dev/null || :
) 3<&- &
stopper=$!
trap 'kill -TERM "$compositor" "$stopper" 2>/dev/null || :' HUP INT TERM
status=0
wait "$compositor" || status=$?
kill -TERM "$stopper" 2>/dev/null || :
wait "$stopper" 2>/dev/null || :
exit "$status"
"#;
const RESET_X11_DISPLAY: &str = r#"
set -eu
listeners=$(/usr/bin/awk -v socket="$1" '$8 == socket || $8 == "@" socket { print $8 }' /proc/net/unix)
if [ -n "$listeners" ]; then
    printf '%s\n' 'The private Ubuntu X11 display is already in use.' >&2
    exit 1
fi
exec /usr/bin/rm -f -- "$1" "$2"
"#;
const CAPTURE_XVNC_LOG: &str = r#"
log=$1/xvnc.log
shift
exec "$@" > "$log" 2>&1
"#;
// GLib used gnome-terminal first in Ubuntu 22.04. Later versions prefer
// xdg-terminal-exec. Limit the adapters to this single guest GIO invocation.
const OPEN_TERMINAL_APP: &str = r#"
set -eu
umask 077
bin=$(/usr/bin/mktemp -d -- "$XDG_RUNTIME_DIR/terminal.XXXXXXXX")
/usr/bin/cat > "$bin/xdg-terminal-exec" <<'ADAPTER'
#!/bin/sh
set -eu
if [ "${0##*/}" = gnome-terminal ]; then
    [ "${1-}" = -- ] || exit 2
    shift
fi
[ "$#" -gt 0 ] || exit 2
export PATH="${PATH#*:}"
case "$XDG_SESSION_TYPE" in
    wayland) exec /usr/bin/foot -- "$@" ;;
    x11) exec /usr/bin/xterm -fa 'DejaVu Sans Mono' -fs 11 -e "$@" ;;
    *) exit 2 ;;
esac
ADAPTER
/usr/bin/chmod 0700 -- "$bin/xdg-terminal-exec"
/usr/bin/ln -s -- xdg-terminal-exec "$bin/gnome-terminal"
export PATH="$bin:$PATH"
exec "$@"
"#;
static OPEN_DISPLAYS: AtomicUsize = AtomicUsize::new(0);
static APP_DISPLAYS: Mutex<BTreeMap<PathBuf, Arc<AppDisplay>>> = Mutex::new(BTreeMap::new());
pub(crate) const GRAPHICS_PACKAGES: &[&str] = &[
    "dbus-daemon",
    "fonts-dejavu-core",
    "libglib2.0-bin",
    "openbox",
    "socat",
    "tigervnc-standalone-server",
    "xauth",
];
// Debconf's graphical frontend uses Text::Iconv, an optional dependency of Debconf.
pub(crate) const CONFIGURATION_PACKAGES: &[&str] = &["libgtk3-perl", "libtext-iconv-perl", "xterm"];
const KEYRING_PACKAGE: &str = "gnome-keyring";
const HOST_WAYLAND_PACKAGES: &[&str] = &["dbus-daemon", "libglib2.0-bin"];
pub(crate) const CONFIGURATION_PENDING: &str = "configuration-pending";
const OFFLINE_INSTALL_FAILED: &str = "Ubuntu could not prepare this installation without downloads. Supply the required .deb files or try again with downloads enabled";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Configuration {
    #[default]
    Defaults,
    Interactive,
}

#[derive(Default)]
pub(crate) enum PublisherDependencies {
    #[default]
    Disabled,
    ApproveLinked,
    Explicit(Box<Source>),
    Batch(Vec<(usize, PublisherSourceApproval)>),
}

pub(crate) enum PublisherSourceApproval {
    Linked,
    Explicit(Box<Source>),
}

#[derive(Default)]
pub(crate) struct InstallOptions {
    pub(crate) dependencies: PublisherDependencies,
    pub(crate) bundled_update: Option<Box<Source>>,
    pub(crate) offline: bool,
}

enum InstallFeeds<'a> {
    Local(InstallOptions),
    Update {
        update: &'a PublisherUpdate,
        use_dependencies: bool,
    },
}

impl InstallFeeds<'_> {
    fn companion_sources(&self, state: &State, review: &Review) -> Result<BTreeMap<usize, Source>> {
        let mut sources = BTreeMap::new();
        let single_package = || {
            let [package] = review.identities.as_slice() else {
                anyhow::bail!(
                    "Select the publisher repository separately for each Debian package in the batch."
                );
            };
            Ok(package)
        };
        match self {
            Self::Local(InstallOptions {
                dependencies: PublisherDependencies::Disabled,
                ..
            })
            | Self::Update {
                use_dependencies: false,
                ..
            } => {}
            Self::Update {
                update,
                use_dependencies: true,
            } => {
                let package = single_package()?;
                let source = update.apt_source().context(
                    "This publisher delivers signed releases without an APT dependency repository.",
                )?;
                ensure!(
                    source.package == package.name,
                    "The approved publisher feed belongs to another package."
                );
                sources.insert(0, source.clone());
            }
            Self::Local(InstallOptions {
                dependencies: PublisherDependencies::Explicit(source),
                ..
            }) => {
                let package = single_package()?;
                ensure!(
                    source.package == package.name,
                    "The approved publisher feed belongs to another package."
                );
                sources.insert(0, source.as_ref().clone());
            }
            Self::Local(InstallOptions {
                dependencies: PublisherDependencies::ApproveLinked,
                ..
            }) => {
                sources.insert(
                    0,
                    ubuntu_publisher::linked_source(state, single_package()?)?,
                );
            }
            Self::Local(InstallOptions {
                dependencies: PublisherDependencies::Batch(approvals),
                ..
            }) => {
                for (index, approval) in approvals {
                    let package = review.identities.get(*index).context(
                        "A publisher approval does not belong to the reviewed package batch.",
                    )?;
                    let source = match approval {
                        PublisherSourceApproval::Linked => {
                            ubuntu_publisher::linked_source(state, package)?
                        }
                        PublisherSourceApproval::Explicit(source) => source.as_ref().clone(),
                    };
                    ensure!(
                        source.package == package.name,
                        "The approved publisher feed belongs to another package."
                    );
                    ensure!(
                        sources.insert(*index, source).is_none(),
                        "A Debian package has more than one publisher approval."
                    );
                }
            }
        }
        Ok(sources)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct Package {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) architecture: String,
    pub(crate) release: Release,
    pub(crate) launchable: bool,
    pub(crate) menu_entries: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) link_handlers: Vec<LinkHandler>,
    pub(crate) graphics_ready: bool,
    pub(crate) publisher: Option<String>,
    pub(crate) publisher_verified: bool,
}

impl Package {
    pub(crate) fn matches_payload(&self, other: &Self) -> bool {
        self.name == other.name
            && self.version == other.version
            && self.architecture == other.architecture
    }

    pub(crate) fn selector(&self) -> String {
        if self.architecture == "all" {
            self.name.clone()
        } else {
            format!("{}:{}", self.name, self.architecture)
        }
    }

    pub(crate) fn tracking_key(&self) -> String {
        tracking_key(&self.name, &self.architecture)
    }
}

fn tracking_key(name: &str, architecture: &str) -> String {
    if is_secondary_architecture(architecture) {
        format!("{name}:{architecture}")
    } else {
        name.to_owned()
    }
}

#[derive(Clone)]
pub(crate) struct Review {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) identities: Vec<Package>,
    sources: Vec<SourceStamp>,
    compat_architecture: Option<&'static str>,
    downloaded_publisher: Option<Arc<PublisherDownload>>,
}

struct PublisherDownload {
    _work: TempDir,
    source: Source,
}

impl Review {
    pub(crate) fn downloaded_publisher(&self) -> bool {
        self.downloaded_publisher.is_some()
    }

    pub(crate) fn optional_compat_architecture(&self) -> Option<&'static str> {
        if self.compat_architecture.is_some() {
            return None;
        }
        let native = Architecture::native().ok()?;
        native
            .can_run_compat()
            .then(|| native.compat_architecture())
    }

    pub(crate) fn request_compat_architecture(&mut self) {
        self.compat_architecture = self
            .compat_architecture
            .or(self.optional_compat_architecture());
    }

    pub(crate) fn bundled_update_source(&self) -> Option<Source> {
        let [package] = self.identities.as_slice() else {
            return None;
        };
        if publisher_feed::builtin(&package.name).is_some() {
            return None;
        }
        let input = open_deb(&self.files[0]).ok()?;
        let stamp = self.sources[0];
        if SourceStamp::read(&input).ok()? != stamp {
            return None;
        }
        let native = Architecture::native().ok()?;
        let hint = crate::ubuntu_repository_hints::from_archive(input.try_clone().ok()?, native)
            .ok()
            .flatten()?;
        if SourceStamp::read(&input).ok()? != stamp {
            return None;
        }
        hint.bundled_source(&package.name).ok().flatten()
    }

    pub(crate) fn release_hint(&self) -> ReleaseHint {
        ReleaseHint::from_versions(
            self.identities
                .iter()
                .map(|package| package.version.as_str()),
        )
    }

    pub(crate) fn installed_releases<'a>(
        &self,
        installed: impl IntoIterator<Item = &'a Package>,
    ) -> Vec<Release> {
        let keys = self.tracking_keys();
        let mut releases = Vec::new();
        for package in installed {
            if keys.contains(&package.tracking_key()) && !releases.contains(&package.release) {
                releases.push(package.release);
            }
        }
        releases
    }

    pub(crate) fn tracked_container_release(&self) -> Result<Option<Release>> {
        Ok(sole_release(self.tracked_container_releases()?.into_iter()))
    }

    pub(crate) fn tracked_container_releases(&self) -> Result<Vec<Release>> {
        let keys = self.tracking_keys();
        let mut releases = Vec::new();
        for release in Release::ALL {
            let directory = State::ubuntu_directory(release)?;
            if tracks_application_in_container(&directory, &keys)? {
                releases.push(release);
            }
        }
        Ok(releases)
    }

    fn tracking_keys(&self) -> BTreeSet<String> {
        self.identities.iter().map(Package::tracking_key).collect()
    }
}

fn tracks_application_in_container(directory: &Path, keys: &BTreeSet<String>) -> Result<bool> {
    let container = directory.join("container");
    if !matches!(saved_container_id(&container), Ok(Some(_))) {
        return Ok(false);
    }
    Ok(!keys.is_disjoint(&tracked_in(directory)?))
}

fn sole_release(mut releases: impl Iterator<Item = Release>) -> Option<Release> {
    let first = releases.next()?;
    releases.all(|release| release == first).then_some(first)
}

pub(crate) fn discover_feed(review: &Review) -> Result<FeedPreview> {
    let ([path], [package], [stamp]) = (
        review.files.as_slice(),
        review.identities.as_slice(),
        review.sources.as_slice(),
    ) else {
        return Ok(FeedPreview::Unknown);
    };
    let input = open_deb(path)?;
    ensure!(
        SourceStamp::read(&input)? == *stamp,
        "The selected Debian archive changed after review."
    );
    let directory = review
        .tracked_container_release()?
        .map(State::ubuntu_directory)
        .transpose()?;
    let result = ubuntu_publisher::discover_feed(
        directory.as_deref(),
        package,
        &input,
        *stamp,
        Architecture::native()?,
    )?;
    ensure!(
        SourceStamp::read(&open_deb(path)?)? == *stamp,
        "The selected Debian archive changed during publisher verification."
    );
    Ok(result)
}

pub(crate) fn review_files(files: &[PathBuf]) -> Result<Review> {
    let native = Architecture::native()?;
    let mut review = review_files_for_architecture(files, native)?;
    if let Some(architecture) = review.compat_architecture
        && !native.can_run_compat()
    {
        ensure!(
            !review
                .identities
                .iter()
                .any(|item| item.architecture == architecture),
            "This ARM64 system cannot run 32-bit ARM packages. The processor and Arch kernel must support AArch32 userspace."
        );
        review.compat_architecture = None;
    }
    Ok(review)
}

pub(crate) fn review_mozilla_app(app: MozillaApp) -> Result<Review> {
    let native = Architecture::native()?;
    let source =
        publisher_feed::builtin(app.package()).context("Mozilla’s feed is unavailable.")?;
    let cache = crate::desktop_install::user_directory("XDG_CACHE_HOME", ".cache")?
        .join("arch-deb/ubuntu-publisher-preview");
    fs::create_dir_all(&cache)?;
    let work = tempfile::tempdir_in(&cache)?;
    let release = publisher_feed::resolve_native_latest(&source, work.path(), &cache, native)
        .with_context(|| format!("Find Mozilla’s signed {} package for {native}", app.title()))?;
    let download = publisher_feed::download(&source, &release, work.path())?;
    let file = work.path().join(format!("{}.deb", app.package()));
    fs::rename(download, &file)?;
    let mut review = review_files(&[file])?;
    ensure!(
        matches!(review.identities.as_slice(), [package] if package.name == source.package
            && package.version == release.version && package.architecture == release.architecture),
        "The downloaded {} .deb does not match Mozilla’s signed package index.",
        app.title()
    );
    review.downloaded_publisher = Some(Arc::new(PublisherDownload {
        _work: work,
        source,
    }));
    Ok(review)
}

fn review_files_for_architecture(files: &[PathBuf], native: Architecture) -> Result<Review> {
    ensure!(
        (1..=MAX_FILES).contains(&files.len()),
        "Choose between 1 and {MAX_FILES} Debian packages."
    );
    let mut identities = Vec::with_capacity(files.len());
    let mut sources = Vec::with_capacity(files.len());
    let mut names = BTreeSet::new();
    let secondary = native.compat_architecture();
    let mut needs_compat = false;
    for path in files {
        let source = open_deb(path)?;
        let stamp = SourceStamp::read(&source)?;
        let package = deb::inspect_file(source.try_clone()?)?;
        ensure!(
            SourceStamp::read(&source)? == stamp,
            "{} changed during review.",
            path.display()
        );
        if let Some(app) = mozilla_snap_transition(&package.name, &package.version, &package.fields)
        {
            anyhow::bail!(
                "This {} .deb starts a Snap installation. Open it by itself to get Mozilla’s signed .deb.",
                app.title()
            );
        }
        ensure!(
            supported_package_architecture(native, &package.architecture),
            "This Ubuntu environment cannot run {} packages on {native}.",
            package.architecture
        );
        ensure!(
            valid_package_name(&package.name),
            "Invalid Debian package name."
        );
        ensure!(
            names.insert((package.name.clone(), package.architecture.clone())),
            "Choose just one file for {} on {}.",
            package.name,
            package.architecture
        );
        needs_compat |= package.architecture == secondary
            || declares_compat_dependencies(&package.fields, secondary);
        identities.push(Package {
            name: package.name,
            version: package.version,
            architecture: package.architecture,
            release: Release::default(),
            launchable: false,
            menu_entries: Vec::new(),
            link_handlers: Vec::new(),
            graphics_ready: false,
            publisher: None,
            publisher_verified: false,
        });
        sources.push(stamp);
    }
    Ok(Review {
        files: files.to_vec(),
        identities,
        sources,
        compat_architecture: needs_compat.then_some(secondary),
        downloaded_publisher: None,
    })
}

fn declares_compat_dependencies(fields: &BTreeMap<String, String>, architecture: &str) -> bool {
    ["pre-depends", "depends", "recommends"]
        .into_iter()
        .filter_map(|field| fields.get(field))
        .flat_map(|relationships| relationships.split([',', '|']))
        .any(|relationship| {
            relationship
                .trim_start()
                .split(|character: char| character.is_ascii_whitespace() || character == '(')
                .next()
                .and_then(|target| target.split_once(':'))
                .is_some_and(|(name, arch)| arch == architecture && valid_package_name(name))
        })
}

pub(crate) fn supported_package_architecture(native: Architecture, architecture: &str) -> bool {
    matches!(architecture, "all")
        || architecture == native.as_str()
        || architecture == native.compat_architecture()
}

fn armhf_ports_source(release: Release, targets: &str) -> Option<String> {
    let indexes: BTreeSet<_> = targets
        .lines()
        .filter_map(|uri| {
            uri.strip_prefix("http://")
                .or_else(|| uri.strip_prefix("https://"))
        })
        .collect();
    let mut sources = Vec::new();
    for suffix in ["", "-updates", "-security", "-backports"] {
        let suite = format!("{}{suffix}", release.codename());
        let missing = ["main", "restricted", "universe", "multiverse"]
            .into_iter()
            .filter(|component| {
                let index =
                    format!("{UBUNTU_PORTS}/dists/{suite}/{component}/binary-armhf/Packages");
                !indexes.contains(index.as_str())
            })
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            sources.push(format!(
                "Types: deb\nURIs: http://{UBUNTU_PORTS}\nSuites: {suite}\nComponents: {}\nArchitectures: armhf\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n",
                missing.join(" ")
            ));
        }
    }
    (!sources.is_empty()).then(|| sources.join("\n"))
}

fn exclude_armhf_from_native_sources(contents: &str) -> Option<String> {
    fn field<'a>(lines: &[&'a str], name: &str) -> Option<(usize, Vec<&'a str>)> {
        let (index, value) = lines.iter().enumerate().find_map(|(index, line)| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then_some((index, value))
        })?;
        let words = std::iter::once(value)
            .chain(
                lines[index + 1..]
                    .iter()
                    .copied()
                    .filter(|line| !line.starts_with('#'))
                    .take_while(|line| line.starts_with([' ', '\t'])),
            )
            .flat_map(str::split_ascii_whitespace)
            .collect();
        Some((index, words))
    }

    fn filter_stanza(lines: &[&str], output: &mut String) {
        let archive = |uri: &str| {
            let endpoint = uri
                .strip_prefix("http://")
                .or_else(|| uri.strip_prefix("https://"));
            matches!(
                endpoint.map(|uri| uri.trim_end_matches('/')),
                Some("archive.ubuntu.com/ubuntu" | "security.ubuntu.com/ubuntu")
            )
        };
        let binary = field(lines, "Types").is_some_and(|(_, types)| types.contains(&"deb"));
        let native_archives = field(lines, "URIs")
            .is_some_and(|(_, uris)| !uris.is_empty() && uris.into_iter().all(archive));
        let explicitly_excluded = field(lines, "Architectures")
            .is_some_and(|(_, architectures)| !architectures.contains(&"armhf"))
            && field(lines, "Architectures-Add")
                .is_none_or(|(_, architectures)| !architectures.contains(&"armhf"));
        let removed = field(lines, "Architectures-Remove");
        if !binary
            || !native_archives
            || explicitly_excluded
            || removed
                .as_ref()
                .is_some_and(|(_, values)| values.contains(&"armhf"))
        {
            for line in lines {
                output.push_str(line);
            }
            return;
        }
        for (index, line) in lines.iter().enumerate() {
            if removed.as_ref().is_some_and(|(line, _)| index == *line) {
                let value = line.trim_end_matches(['\r', '\n']);
                output.push_str(value);
                output.push_str(" armhf");
                output.push_str(&line[value.len()..]);
            } else {
                output.push_str(line);
            }
        }
        if removed.is_none() {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("Architectures-Remove: armhf\n");
        }
    }

    let mut output = String::with_capacity(contents.len());
    let mut stanza = Vec::new();
    for line in contents.split_inclusive('\n') {
        if line.trim().is_empty() {
            filter_stanza(&stanza, &mut output);
            stanza.clear();
            output.push_str(line);
        } else {
            stanza.push(line);
        }
    }
    filter_stanza(&stanza, &mut output);
    (output != contents).then_some(output)
}

#[cfg(test)]
fn install(review: &Review, release: Release, progress: impl Fn(&str)) -> Result<String> {
    install_with_configuration(review, release, Configuration::Defaults, None, progress)
}

#[cfg(test)]
fn install_with_configuration(
    review: &Review,
    release: Release,
    configuration: Configuration,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    install_with_approved_feeds(
        review,
        release,
        configuration,
        InstallOptions::default(),
        confirm_removals,
        progress,
    )
}

#[cfg(test)]
fn install_with_publisher_dependencies(
    review: &Review,
    release: Release,
    configuration: Configuration,
    dependencies: PublisherDependencies,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    install_with_approved_feeds(
        review,
        release,
        configuration,
        InstallOptions {
            dependencies,
            ..InstallOptions::default()
        },
        confirm_removals,
        progress,
    )
}

#[cfg(test)]
fn install_with_approved_feeds(
    review: &Review,
    release: Release,
    configuration: Configuration,
    options: InstallOptions,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    install_with_reviewed_changes(
        review,
        release,
        configuration,
        options,
        confirm_removals,
        None,
        progress,
    )
}

pub(crate) fn install_with_reviewed_changes(
    review: &Review,
    release: Release,
    configuration: Configuration,
    options: InstallOptions,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    confirm_downgrades: Option<ConfirmDowngrades<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    install_locked(
        &state,
        review,
        release,
        configuration,
        InstallFeeds::Local(options),
        InstallConfirmations {
            removals: confirm_removals,
            downgrades: confirm_downgrades,
        },
        progress,
    )
}

struct InstallConfirmations<'a> {
    removals: Option<ConfirmRemovals<'a>>,
    downgrades: Option<ConfirmDowngrades<'a>>,
}

struct StagedPackages {
    files: TempDir,
    imports: Vec<ubuntu_publisher::Import>,
    archives: Vec<recovery_archives::Archive>,
}

fn stage_packages_with_sources(
    state: &State,
    review: &Review,
    architecture: Architecture,
    options: Option<&InstallOptions>,
    sources: &BTreeMap<usize, Source>,
    progress: &impl Fn(&str),
) -> Result<StagedPackages> {
    let files = tempfile::tempdir_in(state.directory())?;
    let mut imports = Vec::new();
    let mut archives = Vec::with_capacity(review.identities.len());
    progress("Preparing the reviewed Debian package files.");
    for (index, (path, stamp)) in review.files.iter().zip(&review.sources).enumerate() {
        let input = open_deb(path)?;
        ensure!(
            SourceStamp::read(&input)? == *stamp,
            "{} changed after review. Open it again.",
            path.display()
        );
        let staged = files.path().join(format!("{index}.deb"));
        let mut output = File::create(&staged)?;
        let digest = copy_deb(&input, *stamp, &mut output)
            .with_context(|| format!("Stage {}", path.display()))?;
        output.set_permissions(fs::Permissions::from_mode(0o644))?;
        archives.push(recovery_archives::Archive::new(
            &review.identities[index],
            stamp.bytes,
            digest.clone(),
        ));
        if let Some(source) = sources.get(&index) {
            imports.push(ubuntu_publisher::prepare_linked_archive(
                state,
                &review.identities[index],
                &staged,
                stamp.bytes,
                digest,
                source,
                progress,
            )?);
        } else if let Some(options) = options {
            imports.push(ubuntu_publisher::prepare_import(
                state,
                &review.identities[index],
                &staged,
                (stamp.bytes, digest),
                architecture,
                options.offline,
                progress,
            )?);
        }
    }
    Ok(StagedPackages {
        files,
        imports,
        archives,
    })
}

impl StagedPackages {
    fn archive(&self, index: usize) -> PathBuf {
        self.files.path().join(format!("{index}.deb"))
    }

    fn begin(&self, state: &State, review: &Review, downgrades: &[Downgrade]) -> Result<()> {
        let mut tracked = tracked(state)?;
        tracked.extend(review.identities.iter().map(Package::tracking_key));
        save_tracked(state, &tracked)?;
        for (package, import) in review.identities.iter().zip(&self.imports) {
            if !downgrades.iter().any(|change| {
                change.name == package.name && change.architecture == package.architecture
            }) {
                ubuntu_publisher::invalidate(state, package, import)?;
            }
        }
        Ok(())
    }
}

fn selected_downgrades(reviewed: &[Package], installed: &[Package]) -> Vec<Downgrade> {
    reviewed
        .iter()
        .filter_map(|selected| {
            let present = installed.iter().find(|package| {
                package.name == selected.name && package.architecture == selected.architecture
            })?;
            (crate::local_deb::debian_cmp(&present.version, &selected.version)
                == std::cmp::Ordering::Greater)
                .then(|| Downgrade {
                    name: selected.name.clone(),
                    architecture: selected.architecture.clone(),
                    installed_version: present.version.clone(),
                    selected_version: selected.version.clone(),
                })
        })
        .collect()
}

fn install_locked(
    state: &State,
    review: &Review,
    release: Release,
    configuration: Configuration,
    feeds: InstallFeeds<'_>,
    confirm: InstallConfirmations<'_>,
    progress: impl Fn(&str),
) -> Result<String> {
    require_configuration_clear(state)?;
    let offline = matches!(
        &feeds,
        InstallFeeds::Local(InstallOptions { offline: true, .. })
    );
    if offline {
        ensure!(
            !review.downloaded_publisher()
                && matches!(
                    &feeds,
                    InstallFeeds::Local(InstallOptions {
                        dependencies: PublisherDependencies::Disabled,
                        bundled_update: None,
                        ..
                    })
                ),
            "Installing without downloads cannot fetch or verify a publisher feed."
        );
        ensure!(
            saved_container_id(&state.directory().join("container"))?.is_some(),
            "Set up this Ubuntu release before installing without downloads."
        );
    }
    let companion_sources = feeds.companion_sources(state, review)?;
    let local_install = matches!(feeds, InstallFeeds::Local(_));
    let mut archive_sources = if local_install {
        companion_sources.clone()
    } else {
        BTreeMap::new()
    };
    if let InstallFeeds::Local(InstallOptions {
        bundled_update: Some(bundle),
        ..
    }) = &feeds
    {
        ensure!(
            matches!(review.identities.as_slice(), [package] if package.name == bundle.package)
                && bundle.bundled_key.is_some(),
            "The bundled update feed does not belong to the selected Debian package."
        );
        ensure!(
            archive_sources.get(&0).is_none_or(|source| {
                source.repository == bundle.repository
                    && source.suite == bundle.suite
                    && source.component == bundle.component
                    && source.fingerprint == bundle.fingerprint
            }),
            "Choose the same publisher source for updates and dependencies, or disable publisher dependencies."
        );
        archive_sources.insert(0, bundle.as_ref().clone());
    }
    if let Some(download) = &review.downloaded_publisher {
        ensure!(
            local_install
                && matches!(review.identities.as_slice(), [package] if package.name == download.source.package)
                && archive_sources
                    .get(&0)
                    .is_none_or(|source| source == &download.source),
            "The selected publisher repository does not match Mozilla’s signed feed for this package."
        );
        archive_sources.insert(0, download.source.clone());
    }
    let staged = stage_packages_with_sources(
        state,
        review,
        Architecture::native()?,
        match &feeds {
            InstallFeeds::Local(options) => Some(options),
            InstallFeeds::Update { .. } => None,
        },
        &archive_sources,
        &progress,
    )?;
    let mut recovery_publishers = match feeds {
        InstallFeeds::Local(_) => review
            .identities
            .iter()
            .zip(&staged.imports)
            .filter_map(|(package, import)| import.recovery_binding(package))
            .collect(),
        InstallFeeds::Update { update, .. } => {
            let ([package], [archive]) = (review.identities.as_slice(), staged.archives.as_slice())
            else {
                anyhow::bail!("The publisher update must stage exactly one Debian archive.");
            };
            vec![update.recovery_binding(package, archive.size, &archive.digest)?]
        }
    };

    if !offline {
        prepare_podman(&progress)?;
    }
    let mut guest = Guest::open(state, release, !offline, &progress)?
        .context("Open the Ubuntu environment.")?;
    let mut protected_mozilla = protect_installed_mozilla(state, &guest)?;
    let pending_mozilla: Vec<_> = MozillaApp::ALL
        .into_iter()
        .filter(|app| !protected_mozilla.contains(app))
        .filter(|app| {
            publisher_feed::builtin(app.package()).is_some_and(|source| {
                recovery_publishers
                    .iter()
                    .any(|binding| binding.verified_against(&source))
            })
        })
        .collect();
    protected_mozilla.extend_from_slice(&pending_mozilla);
    if let Some(architecture) = review.compat_architecture {
        guest.enable_compat_architecture(architecture, &progress)?;
    }
    let names: BTreeSet<String> = review
        .identities
        .iter()
        .map(|package| package.name.clone())
        .collect();
    if !offline {
        progress("Checking Ubuntu’s signed package repositories.");
        guest.refresh()?;
    }
    let mut installed = guest.packages()?;
    if offline && configuration == Configuration::Interactive {
        ensure!(
            viewer_available() && configuration_display_ready(&installed),
            "Set up Ubuntu’s graphical configuration tools before showing package questions without downloads."
        );
    }
    if !offline
        && !installed
            .iter()
            .any(|package| package.name == "ca-certificates")
    {
        progress("Installing Ubuntu’s HTTPS certificates.");
        guest.apt([
            "--no-remove",
            "--no-install-recommends",
            "install",
            "ca-certificates",
        ])?;
        if local_install {
            installed = guest.packages()?;
        }
    }

    let downgrades = if local_install {
        selected_downgrades(&review.identities, &installed)
    } else {
        Vec::new()
    };
    ensure!(
        downgrades.is_empty() || confirm.downgrades.is_some(),
        "Approval is required to install an older version of an Ubuntu package."
    );
    let destination = guest.package_staging_directory()?;
    let mut created_mozilla_pins = Vec::new();
    let result: Result<()> = (|| {
        guest.exec(&["/usr/bin/chmod", "0755", &destination])?;
        let rollback_options: &[&str] = if downgrades.is_empty() {
            &["-o", "APT::Get::allow-downgrades=false"]
        } else {
            &[
                "--allow-downgrades",
                "-o",
                "APT::Ignore-Hold=false",
                "-o",
                "APT::Get::allow-change-held-packages=false",
            ]
        };
        let mut args: Vec<_> = rollback_options
            .iter()
            .copied()
            .chain(["--reinstall", "install"])
            .map(str::to_owned)
            .collect();
        for index in 0..review.files.len() {
            let name = format!("{index}.deb");
            let target = format!("{destination}/{name}");
            guest.copy_into(
                &staged.archive(index),
                &target,
                "Copy the reviewed package into Ubuntu",
            )?;
            args.push(target);
        }
        let publishers: Vec<_> = companion_sources
            .iter()
            .map(|(index, source)| (&review.identities[*index], source))
            .collect();
        for app in pending_mozilla {
            if mozilla_source::ensure_pin(&guest, app)? {
                created_mozilla_pins.push(app);
            }
        }
        let plan = companions::prepare(
            &guest,
            state,
            &publishers,
            &review.identities,
            (staged.files.path(), &destination),
            &args,
            &progress,
        )?;
        let companions = plan
            .as_ref()
            .map_or(&[][..], |plan| plan.selected.as_slice());
        let mut recovery_archives = staged.archives.clone();
        recovery_archives.extend(companions.iter().map(|item| item.archive.clone()));
        recovery_publishers.extend(companions.iter().map(|item| item.binding.clone()));
        let options = plan
            .as_ref()
            .map_or(&[][..], |plan| plan.options.as_slice());
        let removals = guest.approve_install_changes(
            options.iter().chain(&args).map(String::as_str),
            &downgrades,
            confirm,
            &protected_mozilla,
            &progress,
        );
        let removals = if offline {
            removals.context(OFFLINE_INSTALL_FAILED)?
        } else {
            removals?
        };
        let protection =
            guest.removal_options(&removals, Some((staged.files.path(), &destination)))?;
        if offline {
            progress("Checking that Ubuntu has every required package file.");
            let install: Vec<_> = protection.iter().chain(&args).map(String::as_str).collect();
            let cache = apt_archives::offline_install_cache(&guest, &destination, &install)
                .context(OFFLINE_INSTALL_FAILED)?;
            args.extend(cache);
            // --no-download also disables APT's local .deb acquisition.
            let methods = format!("{destination}/local-methods");
            guest.exec(&[
                "/bin/sh",
                "-ec",
                r#"
/usr/bin/install -d -m 0755 -- "$1"
for method in file copy store; do
    /usr/bin/ln -s -- "/usr/lib/apt/methods/$method" "$1/$method"
done
"#,
                "arch-deb-local-methods",
                &methods,
            ])?;
            args.extend([
                "-o".to_owned(),
                format!("Dir::Bin::Methods={methods}"),
                "-o".to_owned(),
                "APT::Get::Fix-Missing=false".to_owned(),
            ]);
            guest
                .apt(
                    ["--download-only"]
                        .into_iter()
                        .chain(protection.iter().chain(&args).map(String::as_str)),
                )
                .context(OFFLINE_INSTALL_FAILED)?;
        }
        let exact_archives = recovery_archives.iter().filter(|archive| {
            offline
                || recovery_publishers.iter().any(|binding| {
                    binding.verified()
                        && binding.matches(
                            &archive.name,
                            &archive.architecture,
                            &archive.version,
                            archive.size,
                            &archive.digest,
                        )
                })
        });
        let staging = (staged.files.path(), destination.as_str());
        let (archive_guard, archive_witness) = if downgrades.is_empty() {
            (
                companions::stage_archive_guard(&guest, staging, exact_archives)?,
                None,
            )
        } else {
            (
                companions::stage_rollback_archive_guard(
                    &guest,
                    staging,
                    &recovery_archives,
                    &downgrades,
                )?,
                Some(format!("{destination}/rollback-archives-approved")),
            )
        };
        let root_count = staged.archives.len();
        recovery_archives::retain(state, &recovery_archives, |index| {
            if index < root_count {
                staged.archive(index)
            } else {
                companions[index - root_count].path.clone()
            }
        })?;
        // Record the request just before APT so a partial install remains manageable.
        staged.begin(state, review, &downgrades)?;
        progress("Installing the packages and their dependencies in Ubuntu.");
        guest.package_transaction(
            state,
            configuration,
            PackageTransaction {
                removals: &removals,
                archives: &recovery_archives,
                publishers: &recovery_publishers,
                staging: Some(&destination),
                archive_witness: archive_witness.as_deref(),
            },
            protection
                .iter()
                .chain(&archive_guard)
                .chain(options)
                .chain(&args)
                .map(String::as_str),
            &progress,
        )?;
        let installed = guest.packages()?;
        require_configured(review, &installed)?;
        if let Some(plan) = plan {
            plan.require_configured(&installed)?;
        }
        Ok(())
    })();
    let cleanup = guest.clean_configuration_staging(state, &destination);
    if let Err(error) = result {
        if let Err(cleanup) =
            revert_unused_mozilla_preferences(state, &guest, &created_mozilla_pins)
        {
            return Err(error.context(format!(
                "Could not reconcile the Mozilla APT preferences. {cleanup:#}"
            )));
        }
        return Err(error);
    }
    cleanup.context("The packages were installed. Cleaning up Ubuntu’s staging files failed.")?;
    let repair_code = !offline && names.contains("code");
    let mut message = format!(
        "Installed {} in {release}.",
        names.into_iter().collect::<Vec<_>>().join(", ")
    );
    for rollback in downgrades {
        message.push_str(&format!(
            "\nRolled back {} ({}) from {} to {}.",
            rollback.name,
            rollback.architecture,
            rollback.installed_version,
            rollback.selected_version
        ));
    }
    staged.finish_imports(review, &mut message);
    if repair_code {
        vscode_source::repair_after_transaction(&guest, &mut message);
    }
    Ok(message)
}

fn require_configured(review: &Review, packages: &[Package]) -> Result<()> {
    for requested in &review.identities {
        ensure!(
            packages
                .iter()
                .any(|installed| installed.matches_payload(requested)),
            "Ubuntu did not configure {} {}.",
            requested.name,
            requested.version
        );
    }
    Ok(())
}

impl StagedPackages {
    fn finish_imports(self, review: &Review, message: &mut String) {
        for (package, import) in review.identities.iter().zip(self.imports) {
            match import.discovery {
                Some(Ok(true)) => message.push_str(&format!(
                    "\n{} is linked to its signed publisher feed.",
                    package.name
                )),
                Some(Ok(false)) => message.push_str(&format!(
                    "\nThe selected {} file did not match its publisher’s signed feed.",
                    package.name
                )),
                Some(Err(error)) => message.push_str(&format!(
                    "\nCould not link the publisher feed for {}. {error:#}",
                    package.name
                )),
                None => {}
            }
        }
    }
}

pub(crate) fn installed() -> Result<Vec<Package>> {
    let mut result = Vec::new();
    for release in Release::ALL {
        if !State::ubuntu_directory(release)?.try_exists()? {
            continue;
        }
        let state = State::open_ubuntu(release)?;
        let tracked = tracked(&state)?;
        if tracked.is_empty() {
            continue;
        }
        let Some(id) = saved_container_id(&state.directory().join("container"))? else {
            continue;
        };
        require_rootless()?;
        let runtime = Guest::inspect_runtime(&id)?;
        if runtime.systemd && !runtime.running {
            result.extend(
                services::cached_inventory(&state, &id)?
                    .into_iter()
                    .filter(|package| tracked.contains(&package.tracking_key())),
            );
            continue;
        }
        let guest = match Guest::start_with_runtime(id.clone(), release, runtime) {
            Ok(guest) => guest,
            Err(error) => {
                let error = restart::record_failed_start(&state, release, id, error);
                if error.is::<RestartRecovery>() {
                    continue;
                }
                return Err(error);
            }
        };
        restart::clear(&state)?;
        let inventory = managed_inventory(&state, &guest, &tracked)?;
        if guest.systemd {
            services::save_inventory(&state, &guest, &inventory)?;
        }
        result.extend(inventory);
    }
    Ok(result)
}

fn managed_inventory(
    state: &State,
    guest: &Guest,
    tracked: &BTreeSet<String>,
) -> Result<Vec<Package>> {
    let packages = guest.packages()?;
    let graphics_ready = launch_graphics_ready(&packages);
    packages
        .into_iter()
        .filter(|package| tracked.contains(&package.tracking_key()))
        .map(|package| annotate_package(package, state, guest, graphics_ready, true))
        .collect()
}

pub(crate) fn environment_releases() -> Result<Vec<Release>> {
    let mut releases = Vec::new();
    for release in Release::ALL {
        let record = State::ubuntu_directory(release)?.join("container");
        if matches!(saved_container_id(&record), Ok(Some(_))) {
            releases.push(release);
        }
    }
    Ok(releases)
}

pub(crate) fn installed_package(
    release: Release,
    name: &str,
    architecture: &str,
) -> Result<Package> {
    ensure!(
        valid_package_name(name)
            && supported_package_architecture(Architecture::native()?, architecture),
        "Invalid Debian package identity."
    );
    let state = State::open_ubuntu_for_menu(release)?;
    ensure!(
        tracked(&state)?.contains(&tracking_key(name, architecture)),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    let guest = Guest::open(&state, release, false, &|_| {})?
        .context("The Ubuntu environment is unavailable.")?;
    let packages = guest.packages()?;
    let graphics_ready = launch_graphics_ready(&packages);
    let package = packages
        .into_iter()
        .find(|package| package.name == name && package.architecture == architecture)
        .with_context(|| format!("{name} [{architecture}] is no longer installed in {release}."))?;
    annotate_package(package, &state, &guest, graphics_ready, false)
}

fn annotate_package(
    mut package: Package,
    state: &State,
    guest: &Guest,
    graphics_ready: bool,
    include_icons: bool,
) -> Result<Package> {
    let mut inventory =
        desktop_inventory(&package, None, |args| guest.exec(args)).with_context(|| {
            format!(
                "Read the graphical launchers for {} in Ubuntu.",
                package.name
            )
        })?;
    if include_icons {
        let mut icons = BTreeMap::new();
        for entry in &mut inventory.entries {
            if let Some(reference) = entry.icon_reference.take() {
                entry.icon = icons
                    .entry(reference)
                    .or_insert_with_key(|reference| {
                        icon_guest::read(guest, reference, &inventory.owned_icons)
                    })
                    .clone();
            }
        }
    }
    package.menu_entries = inventory.entries;
    package.link_handlers = inventory.links;
    package.launchable = !package.menu_entries.is_empty();
    package.graphics_ready = graphics_ready;
    if let Ok(Some((publisher, verified))) = ubuntu_publisher::source(state, &package) {
        package.publisher = Some(publisher);
        package.publisher_verified = verified;
    }
    Ok(package)
}

pub(crate) fn check_publisher(package: &Package) -> Result<PublisherCheck> {
    with_installed_publisher(package, |state| {
        ubuntu_publisher::check(state, package, Architecture::native()?)
    })
}

pub(crate) fn check_publisher_with_refresh(
    package: &Package,
    refresh: &mut publisher_feed::UpdateRefresh,
) -> Result<PublisherCheck> {
    with_installed_publisher(package, |state| {
        ubuntu_publisher::check_with_refresh(state, package, Architecture::native()?, Some(refresh))
    })
}

pub(crate) use vscode_source::{
    arch_update_release as vscode_arch_update_release, arch_update_uri as vscode_arch_update_uri,
};

pub(crate) fn check_vscode_menu_update(
    release: Release,
    arch_desktop_request: bool,
) -> Result<(Package, PublisherCheck)> {
    let architecture = Architecture::native()?;
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    ensure!(
        tracked(&state)?.contains(&tracking_key("code", architecture.as_str())),
        "Visual Studio Code is no longer managed in {release}."
    );
    let guest = Guest::open(&state, release, false, &|_| {})?
        .context("The Ubuntu environment is unavailable.")?;
    let package = guest
        .packages()?
        .into_iter()
        .find(|package| package.name == "code" && package.architecture == architecture.as_str())
        .with_context(|| format!("Visual Studio Code is no longer installed in {release}."))?;
    ensure!(
        !arch_desktop_request || arch_desktop::enabled(state.directory(), &package),
        "Visual Studio Code is no longer using the Arch desktop in {release}."
    );
    ensure!(
        vscode_source::verified_installation(&state, &package)?.is_some(),
        "This Ubuntu installation is no longer linked to Microsoft’s verified Code package."
    );
    drop(guest);
    let update = ubuntu_publisher::check(&state, &package, architecture)?;
    Ok((package, update))
}

pub(crate) fn configure_publisher(package: &Package, source: Source) -> Result<PublisherCheck> {
    with_installed_publisher(package, |state| {
        ubuntu_publisher::configure(state, package, Architecture::native()?, source)
    })
}

pub(crate) fn publisher_hint(package: &Package) -> Result<Option<RepositoryHint>> {
    ubuntu_publisher::hint(&State::open_ubuntu(package.release)?, package)
}

pub(crate) fn publisher_source(package: &Package) -> Result<Option<Source>> {
    ubuntu_publisher::configured_source(&State::open_ubuntu(package.release)?, package)
}

fn with_installed_publisher<T>(
    package: &Package,
    resolve: impl FnOnce(&State) -> Result<T>,
) -> Result<T> {
    let state = State::open_ubuntu(package.release)?;
    require_configuration_clear(&state)?;
    ensure!(
        tracked(&state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    let guest = Guest::open(&state, package.release, false, &|_| {})?
        .context("The Ubuntu environment is unavailable.")?;
    require_installed(&guest, package)?;
    drop(guest);
    resolve(&state)
}

#[cfg(test)]
fn apply_publisher_update(
    package: &Package,
    update: &PublisherUpdate,
    configuration: Configuration,
    progress: impl Fn(&str),
) -> Result<String> {
    apply_publisher_update_with_confirmation(package, update, configuration, None, progress)
}

pub(crate) fn apply_publisher_update_with_confirmation(
    package: &Package,
    update: &PublisherUpdate,
    configuration: Configuration,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    apply_publisher_update_with_dependencies(
        package,
        update,
        configuration,
        false,
        confirm_removals,
        progress,
    )
}

pub(crate) fn apply_publisher_update_with_dependencies(
    package: &Package,
    update: &PublisherUpdate,
    configuration: Configuration,
    use_dependencies: bool,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(package.release)?;
    require_configuration_clear(&state)?;
    ensure!(
        tracked(&state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    let guest = Guest::open(&state, package.release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    require_installed(&guest, package)?;
    drop(guest);
    let work = tempfile::tempdir_in(state.directory())
        .context("Prepare a private Ubuntu publisher download")?;
    progress("Preparing the approved publisher update.");
    let archive = ubuntu_publisher::download(&state, package, update, work.path())?;
    let review = review_files(&[archive])?;
    ensure!(
        matches!(review.identities.as_slice(), [verified] if verified.name == package.name
        && verified.version == update.version && verified.architecture == update.architecture),
        "The publisher's package metadata does not match the approved update."
    );
    install_locked(
        &state,
        &review,
        package.release,
        configuration,
        InstallFeeds::Update {
            update,
            use_dependencies,
        },
        InstallConfirmations {
            removals: confirm_removals,
            downgrades: None,
        },
        progress,
    )
}

#[cfg(test)]
fn update(release: Release, progress: impl Fn(&str)) -> Result<String> {
    update_with_configuration(release, Configuration::Defaults, None, progress)
}

fn protect_installed_mozilla(state: &State, guest: &Guest) -> Result<Vec<MozillaApp>> {
    let managed = tracked(state)?;
    let has_managed_mozilla = managed.iter().any(|selector| {
        let name = selector.split(':').next().unwrap_or(selector);
        MozillaApp::for_package(name).is_some()
    });
    let mut protected = Vec::new();
    if !has_managed_mozilla {
        return Ok(protected);
    }
    for package in guest.packages()? {
        let Some(app) = MozillaApp::for_package(&package.name) else {
            continue;
        };
        if !managed.contains(&package.tracking_key()) || protected.contains(&app) {
            continue;
        }
        let Some(source) = publisher_feed::builtin(app.package()) else {
            continue;
        };
        if ubuntu_publisher::verified_source_digest(state.directory(), &package, &source)?.is_some()
        {
            mozilla_source::ensure_pin(guest, app)?;
            protected.push(app);
        }
    }
    Ok(protected)
}

fn revert_unused_mozilla_preferences(
    state: &State,
    guest: &Guest,
    created: &[MozillaApp],
) -> Result<()> {
    if !created.is_empty() && !state.directory().join(CONFIGURATION_PENDING).try_exists()? {
        let installed = protect_installed_mozilla(state, guest)?;
        for &app in created.iter().filter(|app| !installed.contains(app)) {
            mozilla_source::remove_pin(guest, app)?;
        }
    }
    Ok(())
}

fn reconcile_mozilla_removals(
    guest: &Guest,
    removals: &[Removal],
    present: &[Package],
) -> Result<()> {
    for app in MozillaApp::ALL {
        if removals.iter().any(|removal| removal.name == app.package())
            && !present.iter().any(|package| package.name == app.package())
        {
            mozilla_source::remove_pin(guest, app)?;
        }
    }
    Ok(())
}

pub(crate) fn update_with_configuration(
    release: Release,
    configuration: Configuration,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    let mut guest = Guest::open(&state, release, false, &progress)?
        .context("Install an application in Ubuntu first.")?;
    let protected_mozilla = protect_installed_mozilla(&state, &guest)?;
    progress("Checking Ubuntu’s signed package repositories.");
    guest.refresh()?;
    let command = ["dist-upgrade"];
    let managed = tracked(&state)?;
    let simulation = guest.simulate_package_changes(command, &progress)?;
    mozilla_source::require_no_transition(&simulation, &protected_mozilla)?;
    let removals = ubuntu_apt_plan::planned_removals(&simulation, &guest.packages()?)?;
    if !removals.is_empty() {
        let confirm = confirm_removals.context("APT needs approval to remove Ubuntu packages.")?;
        if !confirm(&removals) {
            return Err(ubuntu_apt_plan::RemovalCancelled.into());
        }
    }
    let requests =
        apt_archives::planned_managed_archives(&simulation, &managed, Architecture::native()?)?;
    let work = tempfile::tempdir_in(state.directory())?;
    let staging = guest.package_staging_directory()?;
    let result = (|| {
        let protection = guest.removal_options(&removals, Some((work.path(), &staging)))?;
        let staged = if requests.is_empty() {
            None
        } else {
            progress("Saving the exact update archives for installed apps.");
            Some(apt_archives::stage(
                &guest,
                (work.path(), &staging),
                &requests,
            )?)
        };
        let archives = staged
            .as_ref()
            .map_or(&[][..], |staged| staged.archives.as_slice());
        let guard = companions::stage_managed_update_archive_guard(
            &guest,
            (work.path(), &staging),
            archives,
            &managed,
        )?;
        if let Some(staged) = &staged {
            staged.retain(&state)?;
        }
        let witness =
            (!archives.is_empty()).then(|| format!("{staging}/environment-archives-approved"));
        progress("Applying available updates in the Ubuntu environment.");
        guest.package_transaction(
            &state,
            configuration,
            PackageTransaction {
                removals: &removals,
                archives,
                publishers: &[],
                staging: Some(&staging),
                archive_witness: witness.as_deref(),
            },
            protection
                .iter()
                .chain(&guard)
                .map(String::as_str)
                .chain(
                    staged
                        .as_ref()
                        .into_iter()
                        .flat_map(apt_archives::Staged::options),
                )
                .chain(command),
            &progress,
        )
    })();
    let cleanup = guest.clean_configuration_staging(&state, &staging);
    result?;
    cleanup.context("Ubuntu was updated. Cleaning up its staging files failed.")?;
    let mut message = format!("{release} update finished.");
    if requests.iter().any(|archive| archive.name == "code") {
        vscode_source::repair_after_transaction(&guest, &mut message);
    }
    Ok(message)
}

pub(crate) fn recovery_releases() -> Result<Vec<Release>> {
    let mut pending = Vec::new();
    for release in Release::ALL {
        if State::ubuntu_directory(release)?
            .join(CONFIGURATION_PENDING)
            .try_exists()?
        {
            pending.push(release);
        }
    }
    Ok(pending)
}

pub(crate) fn resume_configuration_with_mode(
    release: Release,
    configuration: Configuration,
    progress: impl Fn(&str),
) -> Result<String> {
    resume_configuration_with_archives(release, configuration, &[], progress)
}

pub(crate) fn resume_configuration_with_archives(
    release: Release,
    configuration: Configuration,
    archives: &[PathBuf],
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    ensure!(
        state.directory().join(CONFIGURATION_PENDING).try_exists()?,
        "This Ubuntu environment has no recorded interrupted package transaction."
    );
    let mut guest = Guest::open(&state, release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    progress("Resuming Ubuntu package configuration.");
    let abandoned = configuration_record(&state)?.session.is_some();
    let _display_lock = (abandoned || configuration == Configuration::Interactive)
        .then(|| lock_display(&state))
        .transpose()?;
    if abandoned {
        progress("Stopping the previous private package configuration session.");
        guest.settle_configuration_session(&state, true)?;
    }
    if configuration == Configuration::Interactive {
        let packages = guest.packages()?;
        ensure!(
            viewer_available() && configuration_display_ready(&packages),
            "The Ubuntu configuration window needs graphical tools that were not set up before the install was interrupted. Resume configuration with Show package configuration unchecked."
        );
    }
    let supplied = if archives.is_empty() {
        Vec::new()
    } else {
        guest.approve_recovery_archives(&state, archives, &progress)?
    };
    let observed = guest.observe_recovery_archives(&state)?;
    let repair = guest.stage_archive_repair(&state, &supplied, &progress)?;
    let command = recovery_command(configuration, repair.as_ref());
    let result = match configuration {
        Configuration::Defaults => checked_output(
            podman().args(["exec", &guest.id]).args(command),
            "Resume Ubuntu package configuration",
        )
        .map(drop),
        Configuration::Interactive => guest.configure_in_display(
            &state,
            &command,
            repair
                .as_ref()
                .map(|repair| repair.staged.directory.as_str()),
            &progress,
        ),
    };
    let cleanup = repair
        .as_ref()
        .map(|repair| guest.clean_configuration_staging(&state, &repair.staged.directory))
        .transpose();
    result?;
    let replayed = if let Some(repair) = &repair {
        let replayed = guest.replayed_archives(&repair.proof)?;
        ensure!(
            replayed.len() == repair.staged.archives.len(),
            "Ubuntu did not record the expected archive unpack. Choose Resume configuration to check the remaining packages."
        );
        replayed
    } else {
        Vec::new()
    };
    guest.finish_configuration(
        &state,
        &[],
        FinishedArchives::Recovery {
            observed: &observed,
            replayed: &replayed,
        },
    )?;
    cleanup.context("Could not clean up the Ubuntu recovery staging directory")?;
    Ok(format!(
        "Finished resuming package configuration in {release}."
    ))
}

struct StagedExactArchives {
    directory: String,
    archives: Vec<recovery_archives::Archive>,
    paths: Vec<String>,
    guard: [String; 4],
}

struct StagedArchiveRepair {
    staged: StagedExactArchives,
    proof: ArchiveReplay,
    log_option: String,
}

enum ExactArchiveMode {
    Repair,
    Reinstall,
}

impl ExactArchiveMode {
    fn policy_file(&self) -> &'static str {
        match self {
            Self::Repair => "repair-only",
            Self::Reinstall => "reinstall-only",
        }
    }
}

struct PackageTransaction<'a> {
    removals: &'a [Removal],
    archives: &'a [recovery_archives::Archive],
    publishers: &'a [ubuntu_publisher::RecoveryBinding],
    staging: Option<&'a str>,
    archive_witness: Option<&'a str>,
}

enum FinishedArchives<'a> {
    Transaction(&'a [recovery_archives::Archive]),
    Recovery {
        observed: &'a [recovery_archives::Archive],
        replayed: &'a [recovery_archives::Archive],
    },
}

struct ConfigurationHints {
    before_start: &'static str,
    interrupted: &'static str,
    unsuccessful: &'static str,
}

const TRANSACTION_HINTS: ConfigurationHints = ConfigurationHints {
    before_start: "The Ubuntu configuration window closed before the transaction started. Open the package again to install it.",
    interrupted: "The Ubuntu configuration window closed before the transaction finished. Choose Resume configuration to continue.",
    unsuccessful: "Choose Resume configuration to retry any unfinished setup.",
};

const RECONFIGURE_HINTS: ConfigurationHints = ConfigurationHints {
    before_start: "The Ubuntu configuration window closed before reconfiguration started.",
    interrupted: "The Ubuntu configuration window closed before reconfiguration finished.",
    unsuccessful: "The installed package's setup did not finish successfully.",
};

const RECONFIGURATION_FORMAT: &str =
    "${db:Status-Status}\t${Package}\t${Version}\t${Architecture}\t${binary:Package}\n";
const RECONFIGURE_INSTALLED_PACKAGE: &str = r#"
actual=$(/usr/bin/dpkg-query --show --showformat "$2" -- "$1")
if [ "$actual" != "$3" ]; then
    printf '%s\n' 'The installed Ubuntu package changed before reconfiguration.' >&2
    exit 1
fi
exec /usr/sbin/dpkg-reconfigure --frontend=gnome --priority=low -- "$4"
"#;

fn recovery_command(
    configuration: Configuration,
    repair: Option<&StagedArchiveRepair>,
) -> Vec<&str> {
    let configure = match configuration {
        Configuration::Defaults => {
            "DEBIAN_FRONTEND=noninteractive LC_ALL=C /usr/bin/dpkg --force-confdef --force-confold --configure -a; exec \"$@\""
        }
        Configuration::Interactive => "/usr/bin/dpkg --configure -a; exec \"$@\"",
    };
    // dpkg clears interrupted bookkeeping where it can. APT then supplies any
    // missing dependencies and retries unconfigured packages without removals.
    let mut command = vec!["/bin/sh", "-c", configure, "arch-deb-repair"];
    let mut args = vec!["--no-remove", "--fix-broken"];
    if let Some(repair) = repair {
        args.extend(repair.staged.guard.iter().map(String::as_str));
        args.extend([
            "--reinstall",
            "--only-upgrade",
            "-o",
            "APT::Get::AutomaticRemove=false",
            // Exact replays target an existing version. Leave its previous APT mark in place.
            "-o",
            "APT::Get::Mark-Auto=true",
            "-o",
            repair.log_option.as_str(),
            "install",
            "--",
        ]);
        args.extend(repair.staged.paths.iter().map(String::as_str));
    } else {
        args.push("install");
    }
    command.extend(apt_command(configuration, args));
    command
}

/// Check the receipts without starting Ubuntu or contacting its publisher.
pub(crate) fn reinstall_available(package: &Package) -> Result<bool> {
    if !valid_package_name(&package.name)
        || !ubuntu_apt_plan::valid_architecture(&package.architecture)
        || deb::validate_version(&package.version).is_err()
    {
        return Ok(false);
    }
    let directory = State::ubuntu_directory(package.release)?;
    let archives = recovery_archives::installed_at(&directory)?;
    let saved = archives.iter().find(|archive| archive.matches(package));
    if let Some(archive) = saved
        && recovery_archives::has_object(&directory, archive)?
    {
        return Ok(true);
    }
    ubuntu_publisher::has_recovery_source(
        &directory,
        package,
        saved.map(|archive| (archive.size, archive.digest.as_str())),
    )
}

pub(crate) fn reconfigure(package: &Package, progress: impl Fn(&str)) -> Result<String> {
    ensure!(
        valid_package_name(&package.name)
            && supported_package_architecture(Architecture::native()?, &package.architecture),
        "Invalid Debian package identity."
    );
    deb::validate_version(&package.version).context("Invalid installed Debian package version.")?;
    let state = State::open_ubuntu(package.release)?;
    ensure!(
        tracked(&state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    require_configuration_clear(&state)?;
    let _display_lock = lock_display(&state)?;
    let mut guest = Guest::open(&state, package.release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    guest.reconfiguration_target(package)?;
    ensure!(
        guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty(),
        "Ubuntu has pending package changes. Finish them before reconfiguring the app."
    );

    mark_configuration(&state)?;
    let applied = (|| {
        guest.prepare_package_configuration(&progress)?;
        let target = guest.reconfiguration_target(package)?;
        let qualified = format!("{}:{}", package.name, package.architecture);
        let expected = format!(
            "installed\t{}\t{}\t{}\t{target}",
            package.name, package.version, package.architecture
        );
        progress(&format!("Reconfiguring {} in Ubuntu.", package.name));
        guest.configure_in_display_for(
            &state,
            &[
                "/bin/sh",
                "-ec",
                RECONFIGURE_INSTALLED_PACKAGE,
                "arch-deb-reconfigure",
                &qualified,
                RECONFIGURATION_FORMAT,
                &expected,
                &target,
            ],
            None,
            &progress,
            &RECONFIGURE_HINTS,
        )?;
        guest.reconfiguration_target(package)?;
        Ok(())
    })();
    let settled = guest.finish_reconfiguration(&state, &progress);
    match (applied, settled) {
        (Ok(()), Ok(())) => Ok(format!(
            "Reconfigured {} in {}.",
            package.name, package.release
        )),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(settle_error)) => Err(error.context(format!("{settle_error:#}"))),
    }
}

fn reconfiguration_target(output: &str, package: &Package, qualified_name: &str) -> Result<String> {
    let mut fields = output.trim_end_matches('\n').split('\t');
    if fields.by_ref().take(4).eq([
        "installed",
        &package.name,
        &package.version,
        &package.architecture,
    ]) && let Some(target) = fields.next()
        && (target == package.name || target == qualified_name)
        && fields.next().is_none()
    {
        return Ok(target.to_owned());
    }
    anyhow::bail!(
        "{} changed after it was selected. Refresh the installed packages.",
        package.name
    );
}

pub(crate) fn reinstall(
    package: &Package,
    configuration: Configuration,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        valid_package_name(&package.name)
            && supported_package_architecture(Architecture::native()?, &package.architecture),
        "Invalid Debian package identity."
    );
    deb::validate_version(&package.version).context("Invalid installed Debian package version.")?;
    let state = State::open_ubuntu(package.release)?;
    let managed = tracked(&state)?;
    ensure!(
        managed.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    require_configuration_clear(&state)?;
    let mut guest = Guest::open(&state, package.release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    require_installed(&guest, package)?;
    ensure!(
        guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty(),
        "Ubuntu has pending package changes. Finish them before reinstalling the app."
    );
    if configuration == Configuration::Interactive {
        let packages = guest.packages()?;
        ensure!(
            viewer_available() && configuration_display_ready(&packages),
            "Ubuntu’s package configuration window has not been set up yet. Reinstall with Show package configuration unchecked."
        );
    }

    let saved = recovery_archives::installed(&state)?;
    let work = tempfile::tempdir_in(state.directory())?;
    let local = work.path().join("0.deb");
    let (archive, fetched) = original_archive(
        &state,
        package,
        saved.iter().find(|archive| archive.matches(package)),
        &local,
        work.path(),
        &progress,
    )?
    .context("The exact installed Debian archive is unavailable.")?;
    ubuntu_publisher::require_saved_archive(&state, package, archive.size, &archive.digest)?;
    if fetched {
        recovery_archives::retain(&state, std::slice::from_ref(&archive), |_| local.clone())?;
        // This download was verified against the receipt of the already installed version.
        recovery_archives::remember(
            &state,
            std::slice::from_ref(&archive),
            std::slice::from_ref(package),
        )?;
    }

    let staged =
        guest.stage_exact_archives(work.path(), vec![archive], ExactArchiveMode::Reinstall)?;
    let result = (|| {
        progress(&format!(
            "Reinstalling {} {} in Ubuntu.",
            package.name, package.version
        ));
        guest.package_transaction(
            &state,
            configuration,
            PackageTransaction {
                removals: &[],
                archives: &staged.archives,
                publishers: &[],
                staging: Some(&staged.directory),
                archive_witness: None,
            },
            staged.guard.iter().map(String::as_str).chain([
                "--reinstall",
                "--no-remove",
                "--only-upgrade",
                "--no-install-recommends",
                "-o",
                "Dir::Etc::sourcelist=/dev/null",
                "-o",
                "Dir::Etc::sourceparts=-",
                "-o",
                "APT::Get::AutomaticRemove=false",
                "-o",
                "APT::Get::allow-downgrades=false",
                "-o",
                "APT::Ignore-Hold=false",
                "-o",
                "APT::Get::allow-change-held-packages=false",
                "install",
                "--",
                staged.paths[0].as_str(),
            ]),
            &progress,
        )?;
        guest
            .exec(&[
                "/usr/bin/test",
                "-f",
                &format!("{}/reinstall-approved", staged.directory),
            ])
            .context("APT did not reinstall the exact approved Ubuntu package.")?;
        require_installed(&guest, package)
    })();
    let cleanup = guest.clean_configuration_staging(&state, &staged.directory);
    result?;
    cleanup.context("The app was reinstalled. Cleaning up Ubuntu’s staging files failed.")?;
    Ok(format!(
        "Reinstalled {} {} in {}.",
        package.name, package.version, package.release
    ))
}

fn original_archive(
    state: &State,
    package: &Package,
    saved: Option<&recovery_archives::Archive>,
    destination: &Path,
    work: &Path,
    progress: &impl Fn(&str),
) -> Result<Option<(recovery_archives::Archive, bool)>> {
    if let Some(archive) = saved {
        match recovery_archives::copy_verified(state, archive, destination) {
            Ok(()) => return Ok(Some((archive.clone(), false))),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|cause| cause.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    let Some(download) = ubuntu_publisher::fetch_recovery_archive(
        state,
        package,
        saved.map(|archive| (archive.size, archive.digest.as_str())),
        work,
        progress,
    )?
    else {
        return Ok(None);
    };
    let archive = recovery_archives::Archive::new(package, download.size, download.sha256);
    fs::rename(download.path, destination)?;
    recovery_archives::require_identity(&archive, destination)?;
    Ok(Some((archive, true)))
}

#[cfg(test)]
fn remove(package: &Package, progress: impl Fn(&str)) -> Result<String> {
    remove_with_confirmation(package, None, progress)
}

pub(crate) fn remove_with_confirmation(
    package: &Package,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    let release = package.release;
    let name = &package.name;
    ensure!(
        valid_package_name(name)
            && supported_package_architecture(Architecture::native()?, &package.architecture),
        "Invalid Debian package identity."
    );
    let state = State::open_ubuntu(release)?;
    ensure!(
        tracked(&state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    require_configuration_clear(&state)?;
    let mut guest = Guest::open(&state, release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    let installed = guest.packages()?;
    ensure!(
        installed
            .iter()
            .any(|installed| installed.matches_payload(package)),
        "{} changed after it was selected. Refresh the installed packages.",
        name
    );
    let selector = package.selector();
    let command = ["remove", "--", selector.as_str()];
    progress("Checking which Ubuntu packages need to be removed.");
    let simulation = guest.exec(&apt_command(
        Configuration::Defaults,
        ["--simulate"]
            .into_iter()
            .chain(ubuntu_apt_plan::REMOVAL_OPTIONS)
            .chain(command),
    ))?;
    let removals =
        ubuntu_apt_plan::approve_uninstall(&simulation, &installed, package, confirm_removals)?;
    guest.apply_removals(&state, &removals, &command, false, &progress)?;
    Ok(format!("Removed {name} from {release}."))
}

pub(crate) fn remove_unused_with_confirmation(
    release: Release,
    confirm_removals: ConfirmRemovals<'_>,
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    let mut guest = Guest::open(&state, release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    // The autoremove verb enables automatic removal in APT. Use the same
    // arguments for the preview and the guarded transaction.
    let command = [
        "--no-download",
        "-o",
        "APT::Get::Fix-Broken=false",
        "-o",
        "APT::Ignore-Hold=false",
        "-o",
        "APT::Get::force-yes=false",
        "-o",
        "APT::Get::allow-change-held-packages=false",
        "-o",
        "APT::Get::allow-remove-essential=false",
        "autoremove",
    ];
    progress("Checking for unused packages in Ubuntu.");
    let simulation = guest.exec(&apt_command(
        Configuration::Defaults,
        ["--simulate"]
            .into_iter()
            .chain(ubuntu_apt_plan::REMOVAL_OPTIONS)
            .chain(command),
    ))?;
    let removals = ubuntu_apt_plan::planned_unused_removals(&simulation, &guest.packages()?)?;
    if removals.is_empty() {
        return Ok(format!("No unused packages to remove from {release}."));
    }
    if !confirm_removals(&removals) {
        return Err(ubuntu_apt_plan::RemovalCancelled.into());
    }
    guest.apply_removals(&state, &removals, &command, true, &progress)?;
    Ok(match removals.len() {
        1 => format!("Removed 1 unused package from {release}."),
        count => format!("Removed {count} unused packages from {release}."),
    })
}

fn require_removed(removals: &[Removal], installed: &[Package]) -> Result<()> {
    for removal in removals {
        ensure!(
            removal_is_absent(removal, installed),
            "Ubuntu still reports {} [{}] as installed.",
            removal.name,
            removal.architecture
        );
    }
    Ok(())
}

fn removal_is_absent(removal: &Removal, installed: &[Package]) -> bool {
    !installed
        .iter()
        .any(|package| package.name == removal.name && package.architecture == removal.architecture)
}

fn reconcile_removals(state: &State, removals: &[Removal], installed: &[Package]) -> Result<()> {
    let removed: Vec<_> = removals
        .iter()
        .filter(|removal| removal_is_absent(removal, installed))
        .collect();
    if removed.is_empty() {
        return Ok(());
    }
    let surviving_keys: BTreeSet<_> = installed.iter().map(Package::tracking_key).collect();
    let mut tracked = tracked(state)?;
    let original_count = tracked.len();
    for removal in &removed {
        let key = tracking_key(&removal.name, &removal.architecture);
        if !surviving_keys.contains(&key) {
            tracked.remove(&key);
            arch_desktop::forget(state, &key)?;
        }
    }
    if tracked.len() != original_count {
        save_tracked(state, &tracked)?;
    }
    recovery_archives::forget(state, &removed)?;
    for removal in removed {
        ubuntu_publisher::forget_identity(state, &removal.name, &removal.architecture)?;
    }
    Ok(())
}

pub(crate) fn viewer_available() -> bool {
    viewer_path().is_file()
}

pub(crate) fn displays_open() -> bool {
    OPEN_DISPLAYS.load(Ordering::Relaxed) != 0
}

pub(crate) fn private_display_open(release: Release) -> bool {
    State::ubuntu_directory(release)
        .ok()
        .and_then(|directory| app_display(&directory))
        .is_some_and(|display| display.endpoint.mode != SessionKind::HostWayland)
}

pub(crate) fn reuse_display(release: Release, preference: SessionPreference) -> Result<bool> {
    reusable_display(release, preference, Some(WindowSharing::default()))
}

pub(crate) fn reuse_link_display(release: Release) -> Result<bool> {
    reusable_display(release, SessionPreference::Automatic, None)
}

pub(crate) fn terminal_display(release: Release) -> Result<Option<SessionKind>> {
    find_display_mode(
        release,
        SessionPreference::Automatic,
        Some(WindowSharing::default()),
    )
}

pub(crate) fn reuse_microphone_display(release: Release) -> Result<bool> {
    reusable_display(
        release,
        SessionPreference::X11,
        Some(WindowSharing {
            microphone: true,
            ..WindowSharing::default()
        }),
    )
}

pub(crate) fn reuse_clipboard_display(release: Release, microphone: bool) -> Result<bool> {
    reusable_display(
        release,
        SessionPreference::X11,
        Some(WindowSharing {
            microphone,
            clipboard: true,
            ..WindowSharing::default()
        }),
    )
}

pub(crate) fn hardware_graphics_available(release: Release) -> bool {
    release == Release::Resolute && gpu::available_render_node().is_some()
}

pub(crate) fn reuse_hardware_graphics_display(release: Release) -> Result<bool> {
    reusable_display(
        release,
        SessionPreference::X11,
        Some(WindowSharing {
            hardware_graphics: true,
            ..WindowSharing::default()
        }),
    )
}

fn reusable_display(
    release: Release,
    preference: SessionPreference,
    sharing: Option<WindowSharing>,
) -> Result<bool> {
    Ok(find_display_mode(release, preference, sharing)?.is_some())
}

fn find_display_mode(
    release: Release,
    preference: SessionPreference,
    sharing: Option<WindowSharing>,
) -> Result<Option<SessionKind>> {
    let directory = State::ubuntu_directory(release)?;
    let Some(display) = app_display(&directory).filter(|display| !display.is_closing()) else {
        return Ok(None);
    };
    display.reuse_mode(release, preference, sharing).map(Some)
}

#[derive(Clone)]
struct DisplayEndpoint {
    directory: String,
    mode: SessionKind,
    browser: bool,
    printing: bool,
}

impl DisplayEndpoint {
    fn browser_data_dirs(&self) -> String {
        format!(
            "XDG_DATA_DIRS=/usr/local/share:/usr/share:{}/web-share",
            self.directory
        )
    }

    fn print_socket(&self) -> String {
        format!("{}/print.sock", self.directory)
    }
}

struct AppDisplay {
    guest_id: String,
    endpoint: DisplayEndpoint,
    audio: bool,
    sharing: WindowSharing,
    closing: AtomicBool,
    host_launches: AtomicUsize,
    code_update: Option<CodeUpdateGate>,
    code_runtimes: vscode_source::RuntimeViews,
    crontab: Mutex<Option<GuestDisplayProcess>>,
}

#[derive(Clone, Copy, Default)]
struct WindowSharing {
    microphone: bool,
    clipboard: bool,
    hardware_graphics: bool,
}

impl AppDisplay {
    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    fn terminal_crontab_path(&self, guest: &Guest) -> Result<Option<String>> {
        let mut process = self.crontab.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(broker) = process.as_mut()
            && broker.child.try_wait()?.is_some()
        {
            *process = None;
        }
        if process.is_none() {
            *process = crontab::start(guest, &self.endpoint)?;
        }
        Ok(process
            .as_ref()
            .map(|_| crontab::path_prefix(&self.endpoint)))
    }

    fn stop_crontab(&self) {
        let process = self
            .crontab
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(process);
    }

    fn reuse_mode(
        &self,
        release: Release,
        preference: SessionPreference,
        sharing: Option<WindowSharing>,
    ) -> Result<SessionKind> {
        let mode = preference.resolve(Some(self.endpoint.mode));
        if self.endpoint.mode != mode {
            anyhow::bail!(
                "{release} is already using {} windows. Close them before launching with {}.",
                self.endpoint.mode.name(),
                mode.name(),
            );
        }
        if let Some(sharing) = sharing {
            self.require_sharing(sharing)?;
        }
        Ok(mode)
    }

    fn require_sharing(&self, requested: WindowSharing) -> Result<()> {
        ensure!(
            requested.hardware_graphics == self.sharing.hardware_graphics,
            "Close the current private Ubuntu window before changing AMD graphics access."
        );
        ensure!(
            requested.clipboard == self.sharing.clipboard,
            "Close the current private Ubuntu window before changing clipboard sharing."
        );
        ensure!(
            requested.microphone == self.sharing.microphone,
            if requested.microphone {
                "Close the current private Ubuntu window before launching with microphone access."
            } else {
                "Close the Ubuntu window with microphone access before using the standard Launch action."
            }
        );
        Ok(())
    }
}

fn app_displays() -> MutexGuard<'static, BTreeMap<PathBuf, Arc<AppDisplay>>> {
    APP_DISPLAYS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn app_display(directory: &Path) -> Option<Arc<AppDisplay>> {
    app_displays().get(directory).cloned()
}

// Only its viewer worker owns this guard. The display flock keeps other
// processes and package configuration out until that worker has finished.
struct PublishedDisplay(PathBuf);

impl PublishedDisplay {
    fn new(directory: &Path, display: Arc<AppDisplay>) -> Self {
        let previous = app_displays().insert(directory.to_owned(), display);
        debug_assert!(previous.is_none());
        Self(directory.to_owned())
    }
}

impl Drop for PublishedDisplay {
    fn drop(&mut self) {
        app_displays().remove(&self.0);
    }
}

struct ActiveDisplay;

impl ActiveDisplay {
    fn new() -> Self {
        OPEN_DISPLAYS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for ActiveDisplay {
    fn drop(&mut self) {
        OPEN_DISPLAYS.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn graphics_installed(packages: &[Package]) -> bool {
    GRAPHICS_PACKAGES.iter().all(|name| {
        packages.iter().any(|package| {
            package.name == *name
                || (*name == "dbus-daemon"
                    && package.release == Release::Jammy
                    && package.name == "dbus")
        })
    })
}

fn configuration_tools_installed(packages: &[Package]) -> bool {
    CONFIGURATION_PACKAGES
        .iter()
        .all(|name| packages.iter().any(|package| package.name == *name))
}

fn configuration_display_ready(packages: &[Package]) -> bool {
    graphics_installed(packages) && configuration_tools_installed(packages)
}

pub(crate) fn audio_installed(packages: &[Package]) -> bool {
    ubuntu_audio::PACKAGES
        .iter()
        .all(|name| packages.iter().any(|package| package.name == *name))
}

pub(crate) fn launch_graphics_ready(packages: &[Package]) -> bool {
    graphics_installed(packages)
        && desktop_launcher_installed(packages)
        && keyring_installed(packages)
        && desktop_portals_installed(packages)
        && (ubuntu_audio::player().is_none() || audio_installed(packages))
}

fn keyring_installed(packages: &[Package]) -> bool {
    packages
        .iter()
        .any(|package| package.name == KEYRING_PACKAGE)
}

fn desktop_launcher_installed(packages: &[Package]) -> bool {
    Architecture::native().is_ok_and(|native| {
        packages.iter().any(|package| {
            package.name == desktop_action::PACKAGE && package.architecture == native.as_str()
        })
    })
}

fn desktop_portals_installed(packages: &[Package]) -> bool {
    DESKTOP_PORTAL_PACKAGES
        .iter()
        .all(|name| packages.iter().any(|package| package.name == *name))
}

fn require_installed(guest: &Guest, package: &Package) -> Result<()> {
    ensure!(
        guest
            .packages()?
            .iter()
            .any(|installed| installed.matches_payload(package)),
        "{} changed after it was selected. Refresh the installed packages.",
        package.name
    );
    Ok(())
}

pub(crate) fn list_documents(release: Release, progress: impl Fn(&str)) -> Result<Vec<Document>> {
    with_documents(release, &progress, |guest, _| {
        ubuntu_files::list_with(&|args| guest.document_command(args))
    })
}

pub(crate) fn import_document(
    release: Release,
    host: &Path,
    progress: impl Fn(&str),
) -> Result<Document> {
    with_documents(release, &progress, |guest, _| {
        progress("Copying the selected document into Ubuntu.");
        ubuntu_files::import_with(&|args| guest.document_command(args), host)
    })
}

pub(crate) fn import_folder(
    release: Release,
    host: &Path,
    progress: impl Fn(&str),
) -> Result<Document> {
    with_documents(release, &progress, |guest, state| {
        progress("Copying the selected folder into Ubuntu.");
        ubuntu_files::import_folder_with(
            &|args| guest.document_command(args),
            host,
            state.directory(),
        )
    })
}

pub(crate) fn export_document(
    release: Release,
    name: &str,
    destination: &Path,
    progress: impl Fn(&str),
) -> Result<()> {
    with_documents(release, &progress, |guest, _| {
        progress("Saving a copy of the Ubuntu document.");
        ubuntu_files::export_with(&|args| guest.document_command(args), name, destination)
    })
}

pub(crate) fn export_folder(
    release: Release,
    name: &str,
    destination_parent: &Path,
    progress: impl Fn(&str),
) -> Result<PathBuf> {
    with_documents(release, &progress, |guest, _| {
        progress("Saving a copy of the Ubuntu folder.");
        ubuntu_files::export_folder_with(
            &|args| guest.document_command(args),
            name,
            destination_parent,
        )
    })
}

pub(crate) fn prepare_print_document(
    release: Release,
    name: &str,
    progress: impl Fn(&str),
) -> Result<tempfile::NamedTempFile> {
    with_documents(release, &progress, |guest, state| {
        progress("Preparing a private PDF copy on Arch.");
        ubuntu_files::print_copy_with(
            &|args| guest.document_command(args),
            name,
            state.directory(),
        )
    })
}

fn with_documents<T>(
    release: Release,
    progress: &impl Fn(&str),
    operation: impl FnOnce(&Guest, &State) -> Result<T>,
) -> Result<T> {
    let state = State::open_ubuntu(release)?;
    let guest = Guest::open(&state, release, false, progress)?
        .context("The Ubuntu environment is unavailable.")?;
    guest.ensure_app_user()?;
    operation(&guest, &state)
}

pub(crate) fn launch_with_microphone(package: &Package, progress: impl Fn(&str)) -> Result<String> {
    launch_target(
        package,
        LaunchTarget::Shared(WindowSharing {
            microphone: true,
            ..WindowSharing::default()
        }),
        SessionPreference::X11,
        &progress,
    )
}

pub(crate) fn launch_with_clipboard(
    package: &Package,
    microphone: bool,
    progress: impl Fn(&str),
) -> Result<String> {
    launch_target(
        package,
        LaunchTarget::Shared(WindowSharing {
            microphone,
            clipboard: true,
            ..WindowSharing::default()
        }),
        SessionPreference::X11,
        &progress,
    )
}

pub(crate) fn launch_with_hardware_graphics(
    package: &Package,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        package.release == Release::Resolute,
        "AMD graphics access requires Ubuntu 26.04 LTS."
    );
    launch_target(
        package,
        LaunchTarget::Shared(WindowSharing {
            hardware_graphics: true,
            ..WindowSharing::default()
        }),
        SessionPreference::X11,
        &progress,
    )
}

pub(crate) fn launch_in(
    package: &Package,
    preference: SessionPreference,
    progress: impl Fn(&str),
) -> Result<String> {
    launch_target(package, LaunchTarget::Default, preference, &progress)
}

pub(crate) fn arch_desktop_supported(package: &Package) -> bool {
    package.menu_entries.iter().any(|entry| !entry.terminal)
}

pub(crate) fn arch_desktop_enabled(package: &Package) -> bool {
    arch_desktop_supported(package)
        && State::ubuntu_directory(package.release)
            .is_ok_and(|directory| arch_desktop::enabled(&directory, package))
}

pub(crate) fn arch_desktop_runtime_available() -> bool {
    arch_desktop::available()
}

pub(crate) fn configure_arch_desktop(
    package: &Package,
    enable: bool,
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(package.release)?;
    ensure!(
        tracked(&state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    if enable {
        ensure!(
            arch_desktop_supported(package),
            "This application requires its Ubuntu session."
        );
        require_configuration_clear(&state)?;
        let guest = Guest::open(&state, package.release, false, &progress)?
            .context("The Ubuntu compatibility environment is unavailable.")?;
        require_installed(&guest, package)?;
        arch_desktop::prepare(&state, &guest, &progress)?;
    }
    arch_desktop::set_enabled(&state, package, enable)?;
    Ok(if enable {
        format!(
            "{} now opens with your Arch desktop and keychain.",
            package.name
        )
    } else {
        format!("{} now opens in its Ubuntu session.", package.name)
    })
}

pub(crate) fn launch_entry(
    package: &Package,
    entry: &str,
    preference: SessionPreference,
    progress: impl Fn(&str),
) -> Result<String> {
    launch_target(package, LaunchTarget::Entry(entry), preference, &progress)
}

pub(crate) fn launch_entry_action(
    package: &Package,
    entry: &str,
    action: &str,
    preference: SessionPreference,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(valid_action_id(action), "Invalid Ubuntu launcher action.");
    launch_target(
        package,
        LaunchTarget::Action { entry, action },
        preference,
        &progress,
    )
}

pub(crate) fn launch_entry_files(
    package: &Package,
    entry: &str,
    preference: SessionPreference,
    files: &[PathBuf],
    progress: impl Fn(&str),
) -> Result<String> {
    let uses_arch = preference == SessionPreference::Automatic && arch_desktop_enabled(package);
    let folders = selected_folders(files, uses_arch)?;
    launch_target(
        package,
        LaunchTarget::Files {
            entry,
            files,
            folders: &folders,
        },
        preference,
        &progress,
    )
}

fn selected_folders(files: &[PathBuf], uses_arch: bool) -> Result<Vec<bool>> {
    files
        .iter()
        .map(|path| {
            if uses_arch {
                fs::metadata(path)
            } else {
                fs::symlink_metadata(path)
            }
            .map(|metadata| metadata.is_dir())
        })
        .collect::<std::io::Result<Vec<_>>>()
        .context("Check the selected files and folders on Arch")
}

pub(crate) fn launch_arch_shortcut(
    target: &crate::ubuntu_menu::Target,
    files: &[PathBuf],
    progress: &impl Fn(&str),
) -> Result<Option<String>> {
    if target.mode != SessionPreference::Automatic {
        return Ok(None);
    }
    let key = tracking_key(&target.package, &target.architecture);
    let directory = State::ubuntu_directory(target.release)?;
    if !arch_desktop::enabled_for(&directory, &key) {
        return Ok(None);
    }
    let state = State::open_ubuntu_for_menu(target.release)?;
    if !arch_desktop::enabled_for(state.directory(), &key) {
        return Ok(None);
    }
    ensure!(
        tracked(&state)?.contains(&key),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    require_configuration_clear(&state)?;
    let guest = Guest::open_for_arch_desktop(&state, target.release)?
        .context("The Ubuntu compatibility environment is unavailable.")?;
    let (package, entry, stock_opener) = guest.arch_shortcut(target)?;
    let folders = selected_folders(files, true)?;
    let request = if files.is_empty() {
        LaunchTarget::Entry(&target.entry)
    } else {
        LaunchTarget::Files {
            entry: &target.entry,
            files,
            folders: &folders,
        }
    };
    let app = if let Some(entry) = entry {
        if !files.is_empty() {
            let directories = folders.iter().filter(|&&folder| folder).count();
            require_document_support(&entry, files.len(), directories)?;
        }
        PreparedApplication {
            package: &package,
            target: request,
            entry: format!("{DESKTOP_ENTRY_DIRECTORY}{}", entry.file),
            terminal: entry.terminal,
            document: None,
        }
    } else {
        PreparedApplication::for_installed(&guest, &package, request)?
    };
    if app.terminal {
        return Ok(None);
    }
    open_on_arch(&state, &guest, &app, Some(stock_opener), progress).map(Some)
}

pub(crate) fn launch_entry_link(
    package: &Package,
    entry: &str,
    link: &AppLink,
    progress: impl Fn(&str),
) -> Result<String> {
    launch_target(
        package,
        LaunchTarget::Link { entry, link },
        SessionPreference::Automatic,
        &progress,
    )
}

pub(crate) fn launch_document_in(
    package: &Package,
    name: &str,
    preference: SessionPreference,
    progress: impl Fn(&str),
) -> Result<String> {
    launch_target(package, LaunchTarget::Document(name), preference, &progress)
}

pub(crate) fn launch_folder_in(
    package: &Package,
    name: &str,
    preference: SessionPreference,
    progress: impl Fn(&str),
) -> Result<String> {
    launch_target(package, LaunchTarget::Folder(name), preference, &progress)
}

pub(crate) fn launch_terminal(release: Release, progress: impl Fn(&str)) -> Result<String> {
    let audio_warning = launch_window(
        release,
        WindowRequest::Shell,
        SessionPreference::Automatic,
        &progress,
    )?;
    let mut message = format!("Opened a terminal in {release}.");
    if let Some(error) = audio_warning {
        message.push_str(&format!("\nSound playback is unavailable. {error:#}"));
    }
    Ok(message)
}

#[derive(Clone, Copy)]
enum LaunchTarget<'a> {
    Default,
    Shared(WindowSharing),
    Entry(&'a str),
    Action {
        entry: &'a str,
        action: &'a str,
    },
    Document(&'a str),
    Folder(&'a str),
    Files {
        entry: &'a str,
        files: &'a [PathBuf],
        folders: &'a [bool],
    },
    Link {
        entry: &'a str,
        link: &'a AppLink,
    },
}

impl LaunchTarget<'_> {
    fn sharing(self) -> WindowSharing {
        match self {
            Self::Shared(sharing) => sharing,
            _ => WindowSharing::default(),
        }
    }
}

#[derive(Clone, Copy)]
enum WindowRequest<'a> {
    Application(&'a Package, LaunchTarget<'a>),
    Shell,
}

fn launch_target(
    package: &Package,
    target: LaunchTarget<'_>,
    preference: SessionPreference,
    progress: &impl Fn(&str),
) -> Result<String> {
    if preference == SessionPreference::Automatic
        && !matches!(
            target,
            LaunchTarget::Shared(_) | LaunchTarget::Document(_) | LaunchTarget::Folder(_)
        )
        && arch_desktop_enabled(package)
    {
        let state = State::open_ubuntu(package.release)?;
        if arch_desktop::enabled(state.directory(), package) {
            ensure!(
                tracked(&state)?.contains(&package.tracking_key()),
                "This package is not managed by Arch DEB in Ubuntu."
            );
            require_configuration_clear(&state)?;
            let guest = Guest::open_for_arch_desktop(&state, package.release)?
                .context("The Ubuntu compatibility environment is unavailable.")?;
            let app = PreparedApplication::new(&guest, package, target)?;
            if !app.terminal {
                return open_on_arch(&state, &guest, &app, None, progress);
            }
        }
    }
    let audio_warning = launch_window(
        package.release,
        WindowRequest::Application(package, target),
        preference,
        progress,
    )?;
    let mut message = match target {
        LaunchTarget::Document(name) | LaunchTarget::Folder(name) => format!(
            "Opened {name} with {} in {}.",
            package.name, package.release
        ),
        LaunchTarget::Default | LaunchTarget::Entry(_) => {
            format!("Opened {} in {}.", package.name, package.release)
        }
        LaunchTarget::Action { .. } => {
            format!(
                "Sent the launcher action to {} in {}.",
                package.name, package.release
            )
        }
        LaunchTarget::Shared(sharing) => {
            let access = match (
                sharing.hardware_graphics,
                sharing.microphone,
                sharing.clipboard,
            ) {
                (true, _, _) => " with AMD graphics",
                (false, true, true) => " with microphone and clipboard sharing",
                (false, true, false) => " with microphone access",
                (false, false, true) => " with clipboard sharing",
                (false, false, false) => "",
            };
            format!("Opened {} in {}{access}.", package.name, package.release)
        }
        LaunchTarget::Files { files, .. } => {
            let detail = if files.len() == 1 {
                "a copy".to_owned()
            } else {
                format!("{} copies", files.len())
            };
            format!(
                "Opened {detail} with {} in {}. Find the copied files in Ubuntu’s Host files folder.",
                package.name, package.release
            )
        }
        LaunchTarget::Link { .. } => format!(
            "Opened the link with {} in {}.",
            package.name, package.release
        ),
    };
    if let Some(error) = audio_warning {
        message.push_str(&format!("\nSound playback is unavailable. {error:#}"));
    }
    Ok(message)
}

fn open_on_arch(
    state: &State,
    guest: &Guest,
    app: &PreparedApplication<'_>,
    stock_opener: Option<bool>,
    progress: &impl Fn(&str),
) -> Result<String> {
    progress("Opening the app with your Arch desktop and keychain.");
    let code_bundle =
        match vscode_source::prepare_arch_desktop_bundle(guest, state, app.package, &app.entry) {
            Ok(bundle) => bundle,
            Err(_) => {
                progress("Use Arch DEB Installer to check for signed Visual Studio Code updates.");
                None
            }
        };
    arch_desktop::launch(state, guest, app, code_bundle.as_ref(), stock_opener)?;
    Ok(format!("Opened {} on the Arch desktop.", app.package.name))
}

fn launch_window(
    release: Release,
    request: WindowRequest<'_>,
    preference: SessionPreference,
    progress: &impl Fn(&str),
) -> Result<Option<anyhow::Error>> {
    let deadline = Instant::now() + Duration::from_secs(6);
    let (state, display, mode) = loop {
        let state = State::open_ubuntu(release)?;
        if let WindowRequest::Application(package, _) = request {
            ensure!(
                tracked(&state)?.contains(&package.tracking_key()),
                "This package is not managed by Arch DEB in Ubuntu."
            );
        }
        match app_display(state.directory()) {
            Some(display) if display.is_closing() => {
                // The viewer worker needs the state lock to finish cleanup.
                drop(state);
                ensure!(
                    Instant::now() < deadline,
                    "{release} is still closing its private window. Try opening the application again."
                );
                thread::sleep(Duration::from_millis(50));
            }
            Some(display) => {
                let sharing = match request {
                    WindowRequest::Application(_, LaunchTarget::Link { .. }) => None,
                    WindowRequest::Application(_, target) => Some(target.sharing()),
                    WindowRequest::Shell => Some(WindowSharing::default()),
                };
                let mode = display.reuse_mode(release, preference, sharing)?;
                break (state, LaunchDisplay::Existing(display), mode);
            }
            None => {
                let lock = lock_display(&state)?;
                break (state, LaunchDisplay::New(lock), preference.cold());
            }
        }
    };
    let guest = Guest::open(&state, release, false, progress)?
        .context("The Ubuntu environment is unavailable.")?;
    let launch = match request {
        WindowRequest::Application(package, target) => {
            PreparedLaunch::Application(PreparedApplication::new(&guest, package, target)?)
        }
        WindowRequest::Shell => PreparedLaunch::Shell,
    };
    match display {
        LaunchDisplay::Existing(display) => {
            ensure!(
                guest.id == display.guest_id,
                "The active Ubuntu window belongs to a different container. Close it and try again."
            );
            if launch.needs_terminal() {
                launch.prepare_session_packages(&state, &guest, mode, false, progress)?;
                launch.revalidate_after_setup(&guest)?;
            }
            launch.open(&state, &guest, &display, progress)?;
            if mode == SessionKind::HostWayland {
                display.host_launches.fetch_add(1, Ordering::Release);
            }
            Ok(None)
        }
        LaunchDisplay::New(lock) => launch_new_window(&state, guest, lock, launch, mode, progress),
    }
}

enum LaunchDisplay {
    Existing(Arc<AppDisplay>),
    New(File),
}

enum PreparedLaunch<'a> {
    Application(PreparedApplication<'a>),
    Shell,
}

impl PreparedLaunch<'_> {
    fn sharing(&self) -> WindowSharing {
        match self {
            Self::Application(app) => app.target.sharing(),
            Self::Shell => WindowSharing::default(),
        }
    }

    fn needs_terminal(&self) -> bool {
        match self {
            Self::Application(app) => app.terminal,
            Self::Shell => true,
        }
    }

    fn prepare_session_packages(
        &self,
        state: &State,
        guest: &Guest,
        mode: SessionKind,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        if self.needs_terminal() {
            guest.prepare_terminal(state, mode, refreshed, progress)
        } else {
            Ok(refreshed)
        }
    }

    fn revalidate_after_setup(&self, guest: &Guest) -> Result<()> {
        if let Self::Application(app) = self {
            require_installed(guest, app.package)?;
            let (entry, terminal) = PreparedApplication::resolve(guest, app.package, app.target)?;
            ensure!(
                entry == app.entry && terminal == app.terminal,
                "The Ubuntu application launcher changed. Refresh the installed packages."
            );
        }
        Ok(())
    }

    fn open(
        &self,
        state: &State,
        guest: &Guest,
        display: &AppDisplay,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        ensure!(
            !display.is_closing(),
            "The private Ubuntu window closed. Open it again."
        );
        match self {
            Self::Application(app) => app.open(state, guest, display, progress),
            Self::Shell => {
                let crontab_path = display.terminal_crontab_path(guest).unwrap_or_else(|_| {
                    progress(
                        "The Ubuntu terminal could not prepare access to your scheduled jobs.",
                    );
                    None
                });
                progress("Opening the compatibility terminal.");
                guest.open_terminal(&display.endpoint, display.audio, crontab_path.as_deref())
            }
        }
    }
}

struct PreparedApplication<'a> {
    package: &'a Package,
    target: LaunchTarget<'a>,
    entry: String,
    terminal: bool,
    document: Option<String>,
}

impl<'a> PreparedApplication<'a> {
    fn new(guest: &Guest, package: &'a Package, target: LaunchTarget<'a>) -> Result<Self> {
        require_installed(guest, package)?;
        Self::for_installed(guest, package, target)
    }

    fn for_installed(
        guest: &Guest,
        package: &'a Package,
        target: LaunchTarget<'a>,
    ) -> Result<Self> {
        let (entry, terminal) = Self::resolve(guest, package, target)?;
        if terminal && !package.menu_entries.is_empty() {
            ensure!(
                package.menu_entries.iter().any(|reviewed| {
                    reviewed.terminal
                        && entry.strip_prefix(DESKTOP_ENTRY_DIRECTORY)
                            == Some(reviewed.file.as_str())
                }),
                "The Ubuntu application now needs a terminal. Refresh the installed packages."
            );
        }
        let selection = match target {
            LaunchTarget::Document(name) => Some((name, false)),
            LaunchTarget::Folder(name) => Some((name, true)),
            _ => None,
        };
        let document = if let Some((name, folder)) = selection {
            let path = ubuntu_files::guest_path(name)?;
            guest.ensure_app_user()?;
            let command = |args: &[&str]| guest.document_command(args);
            if folder {
                ubuntu_files::check_folder_with(&command, name)?;
            } else {
                ubuntu_files::check_with(&command, name)?;
            }
            Some(path)
        } else {
            None
        };
        Ok(Self {
            package,
            target,
            entry,
            terminal,
            document,
        })
    }

    fn resolve(
        guest: &Guest,
        package: &Package,
        target: LaunchTarget<'_>,
    ) -> Result<(String, bool)> {
        let exec = |args: &[&str]| guest.exec(args);
        let entry = match target {
            LaunchTarget::Files {
                entry,
                files,
                folders,
            } => {
                let directory_count = folders.iter().filter(|folder| **folder).count();
                selected_file_entry(package, entry, files.len(), directory_count, exec)?
            }
            LaunchTarget::Entry(entry) => selected_desktop_entry(package, Some(entry), exec)?,
            LaunchTarget::Action { entry, action } => {
                let entry = selected_desktop_entry(package, Some(entry), exec)?;
                ensure!(
                    entry.actions.iter().any(|candidate| candidate.id == action),
                    "{} no longer provides the selected launcher action in Ubuntu.",
                    entry.name
                );
                entry
            }
            LaunchTarget::Link { entry, link } => {
                return Ok((selected_link_entry(package, entry, link, exec)?, false));
            }
            _ => selected_desktop_entry(package, None, exec)?,
        };
        Ok((
            format!("{DESKTOP_ENTRY_DIRECTORY}{}", entry.file),
            entry.terminal,
        ))
    }

    fn open(
        &self,
        state: &State,
        guest: &Guest,
        display: &AppDisplay,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        let still_open = || {
            ensure!(
                !display.is_closing(),
                "The private Ubuntu window closed. Open the application again."
            );
            Ok(())
        };
        let adapted = if let Some(gate) = &display.code_update {
            match display
                .code_runtimes
                .launcher(guest, state, self.package, &self.entry)
            {
                Ok(entry) => entry.filter(|_| gate.arm()),
                Err(_) => {
                    progress(
                        "Use Arch DEB Installer to check for signed Visual Studio Code updates.",
                    );
                    None
                }
            }
        } else {
            None
        };
        let entry = adapted.as_deref().unwrap_or(&self.entry);
        if let LaunchTarget::Link { link, .. } = self.target {
            progress("Opening the link in the application.");
            still_open()?;
            return guest.open_application_link(&display.endpoint, entry, link, display.audio);
        }
        if let LaunchTarget::Action { action, .. } = self.target {
            progress("Sending the action to the Ubuntu application.");
            still_open()?;
            return guest.launch_desktop_command(
                &display.endpoint,
                display.audio,
                self.terminal,
                desktop_action::command(entry, desktop_action::Request::Action(action)),
            );
        }
        let paths = if let LaunchTarget::Files { files, folders, .. } = self.target {
            progress("Copying the selection into Ubuntu’s Host files folder.");
            ubuntu_files::import_many_with(
                &|args| guest.document_command(args),
                files,
                folders,
                state.directory(),
            )?
            .iter()
            .map(|document| ubuntu_files::guest_path(&document.name))
            .collect::<Result<Vec<_>>>()?
        } else {
            self.document.iter().cloned().collect()
        };
        if self.terminal {
            progress("Opening the application in the Ubuntu terminal.");
        } else {
            progress("Opening the application.");
        }
        let opened = still_open().and_then(|()| {
            guest.open_application(
                &display.endpoint,
                entry,
                &paths,
                display.audio,
                self.terminal,
            )
        });
        if matches!(self.target, LaunchTarget::Files { .. }) {
            opened.context("The copies are in Ubuntu’s Host files folder.")
        } else {
            opened
        }
    }
}

fn launch_new_window(
    state: &State,
    mut guest: Guest,
    display_lock: File,
    launch: PreparedLaunch<'_>,
    mode: SessionKind,
    progress: &impl Fn(&str),
) -> Result<Option<anyhow::Error>> {
    let release = guest.release;
    let sharing = launch.sharing();
    let input = sharing
        .microphone
        .then(|| {
            ubuntu_audio::microphone_command()
                .context("The default Arch audio input is unavailable.")
        })
        .transpose()?;
    let mut refreshed = if mode == SessionKind::HostWayland {
        guest.prepare_host_wayland(state, progress)?
    } else {
        prepare_viewer(progress)?;
        guest.prepare_graphics(progress)?
    };
    refreshed = guest.prepare_desktop_launcher(state, refreshed, progress)?;
    refreshed = guest.prepare_keyring(state, refreshed, progress)?;
    let mut wallet = wallet::read_binding(state).unwrap_or_else(|_| {
        progress("The desktop wallet is unavailable. Ubuntu can ask for its keyring password.");
        None
    });
    if wallet.is_some() {
        match keyring_unlock::prepare(&guest, state, refreshed, progress) {
            Ok(updated) => refreshed = updated,
            Err(error) => {
                if require_configuration_clear(state).is_err() {
                    return Err(error);
                }
                wallet = None;
                progress("Ubuntu can ask for its keyring password in the private window.");
            }
        }
    }
    if mode == SessionKind::Wayland {
        refreshed = guest.prepare_wayland(state, refreshed, progress)?;
    }
    if sharing.hardware_graphics {
        refreshed = guest.prepare_hardware_graphics(state, refreshed, progress)?;
    }
    refreshed = launch.prepare_session_packages(state, &guest, mode, refreshed, progress)?;
    match guest.prepare_desktop_portals(state, refreshed, progress) {
        Ok(updated) => refreshed = updated,
        Err(error) => {
            if require_configuration_clear(state).is_err() {
                return Err(error);
            }
            progress(
                "The Ubuntu desktop portal is unavailable. Apps can still open links through their usual browser handler.",
            );
        }
    }
    let player = (|| {
        let player = ubuntu_audio::player();
        ensure!(
            player.is_some() || sharing.microphone,
            "Arch’s audio session or playback command is unavailable."
        );
        guest.prepare_audio(state, refreshed, progress)?;
        Ok(player)
    })();
    launch.revalidate_after_setup(&guest)?;
    let mut desktop = guest.start_display_with_sharing(mode, sharing)?;
    guest.stop_on_drop = !guest.systemd;
    let compositor = if mode == SessionKind::Wayland {
        match guest.start_wayland(&desktop) {
            Ok(compositor) => Some(compositor),
            Err(error) => {
                guest.clean_desktop(&mut desktop);
                return Err(error);
            }
        }
    } else {
        None
    };
    if let Err(error) = guest.start_keyring(&mut desktop) {
        drop(compositor);
        guest.clean_desktop(&mut desktop);
        return Err(error);
    }
    if let Some(wallet) = wallet {
        match wallet.read() {
            Ok(Some(password)) => {
                if keyring_unlock::unlock(&guest, &desktop.endpoint, password.as_bytes()).is_err() {
                    progress(
                        "The saved password did not unlock the Ubuntu keyring. Ubuntu can prompt for it.",
                    );
                }
            }
            Ok(None) => (),
            Err(_) => progress(
                "The desktop wallet is unavailable. Ubuntu can ask for its keyring password.",
            ),
        }
    }
    let (playback, audio_warning) =
        match player.and_then(|player| guest.start_audio(&desktop, player, sharing.microphone)) {
            Ok(playback) => (Some(playback), None),
            Err(error) if sharing.microphone => {
                drop(compositor);
                guest.clean_desktop(&mut desktop);
                return Err(error.context("Prepare microphone access in Ubuntu"));
            }
            Err(error) => (None, Some(error)),
        };
    let browser = guest.start_browser(&mut desktop.endpoint).ok().flatten();
    let notifications = guest.start_notifications(&desktop.endpoint).ok().flatten();
    let printing = match guest.start_printing(state, &mut desktop.endpoint) {
        Ok(printing) => printing,
        Err(_) => {
            progress("Printing through Arch is unavailable in this Ubuntu window.");
            None
        }
    };
    let session = Arc::new(AppDisplay {
        guest_id: guest.id.clone(),
        endpoint: desktop.endpoint.clone(),
        audio: playback.is_some(),
        sharing,
        closing: AtomicBool::new(false),
        host_launches: AtomicUsize::new(0),
        code_update: browser.as_ref().and_then(BrowserRelay::code_update_gate),
        code_runtimes: vscode_source::RuntimeViews::default(),
        crontab: Mutex::new(None),
    });
    let open_viewer = || {
        let relay = guest.display_relay(&desktop);
        if sharing.clipboard {
            Display::open_with_clipboard(relay)
        } else {
            Display::open(relay)
        }
    };
    let connection =
        (|| {
            if mode == SessionKind::HostWayland {
                let mut host_window = guest.start_host_wayland(&desktop)?;
                launch.open(state, &guest, &session, progress)?;
                host_window.wait_for_window()?;
                return Ok((LaunchConnection::HostWayland(host_window), None));
            }
            let mut display = open_viewer()?;
            // A D-Bus activated app can request a graphical keyring prompt
            // before returning from activation. Show the viewer first.
            launch.open(state, &guest, &session, progress)?;
            if let Some(input) = input {
                // Guest desktop activation may wait for D-Bus. Start recording
                // after activation so a window closed during launch grants no input.
                ensure!(
                    display.connected()?,
                    "The private Ubuntu window closed before microphone access began."
                );
                let mut receive = guest.user_command(false);
                receive.arg("--interactive").arg(&guest.id).args(
                    ubuntu_audio::microphone_feed_args(&desktop.endpoint.directory),
                );
                let microphone = Microphone::open(input, receive)
                    .context("Share microphone input with Ubuntu")?;
                Ok((LaunchConnection::Private(display), Some(microphone)))
            } else {
                Ok((LaunchConnection::Private(display), None))
            }
        })();
    let (mut display, input) = match connection {
        Ok(connection) => connection,
        Err(error) => {
            session.stop_crontab();
            drop(printing);
            drop(notifications);
            drop(browser);
            drop(playback);
            drop(compositor);
            guest.clean_desktop(&mut desktop);
            session.code_runtimes.clean(&guest);
            return Err(error);
        }
    };
    let active = ActiveDisplay::new();
    let published = PublishedDisplay::new(state.directory(), session.clone());
    thread::Builder::new()
        .name("ubuntu-display".into())
        .spawn(move || {
            let state = match &mut display {
                LaunchConnection::Private(display) if input.is_some() => {
                    while display.connected().unwrap_or(false) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    session.closing.store(true, Ordering::Release);
                    None
                }
                LaunchConnection::Private(display) => {
                    let _ = display.wait();
                    session.closing.store(true, Ordering::Release);
                    None
                }
                LaunchConnection::HostWayland(display) => loop {
                    let launched = session.host_launches.load(Ordering::Acquire);
                    display.wait();
                    // A warm launch owns the state lock until it has sent the
                    // application command. Allow the new client time to connect.
                    let state = State::open_ubuntu(release);
                    if state.is_ok()
                        && (session.host_launches.load(Ordering::Acquire) != launched
                            || display.has_windows())
                    {
                        continue;
                    }
                    session.closing.store(true, Ordering::Release);
                    break Some(state);
                },
            };
            drop(printing);
            drop(notifications);
            drop(browser);
            drop(input);
            // Keep the display alive until any operation holding the release
            // lock has finished.
            let state = state.unwrap_or_else(|| State::open_ubuntu(release));
            session.stop_crontab();
            drop(display);
            drop(playback);
            drop(compositor);
            if state.is_ok() {
                guest.clean_desktop(&mut desktop);
                session.code_runtimes.clean(&guest);
            } else {
                guest.stop_on_drop = false;
            }
            drop(guest);
            drop(published);
            drop(display_lock);
            drop(active);
        })
        .context("Keep the compatibility window session running")?;
    Ok(audio_warning)
}

enum LaunchConnection {
    Private(Display),
    HostWayland(crate::ubuntu_host_wayland::Session),
}

pub(crate) fn lock_display(state: &State) -> Result<File> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state.directory().join("display.lock"))?;
    lock.try_lock().context(
        "Close the open Ubuntu window for this release before starting another graphical session.",
    )?;
    Ok(lock)
}

pub(crate) fn prepare_viewer(progress: &impl Fn(&str)) -> Result<()> {
    if !viewer_available() {
        progress("Installing TigerVNC from Arch’s official repositories.");
        Pacman::desktop(None)?.mutate_desktop(&[
            "-S".as_ref(),
            "--needed".as_ref(),
            "--".as_ref(),
            "extra/tigervnc".as_ref(),
        ])?;
    }
    Ok(())
}

pub(crate) fn mark_configuration(state: &State) -> Result<()> {
    record_configuration(state, &[], &[])
}

fn require_configuration_clear(state: &State) -> Result<()> {
    ensure!(
        !state.directory().join(CONFIGURATION_PENDING).try_exists()?,
        "Choose Resume configuration before making another Ubuntu package change."
    );
    Ok(())
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct ConfigurationRecord {
    removals: Vec<Removal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    removed_user_units: Vec<RemovedUserUnits>,
    archives: Vec<recovery_archives::Archive>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    archive_baselines: Vec<ArchiveBaseline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    publishers: Vec<ubuntu_publisher::RecoveryBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    archive_replays: Vec<ArchiveReplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<ConfigurationSession>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct RemovedUserUnits {
    package: Removal,
    units: Vec<String>,
}

struct RecoveryApproval {
    saved: Option<recovery_archives::Archive>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
struct ArchiveReplay {
    container: String,
    directory: String,
    archives: Vec<recovery_archives::Archive>,
}

impl ArchiveReplay {
    fn log(&self) -> String {
        format!("{}/dpkg.log", self.directory)
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct ArchiveBaseline {
    name: String,
    architecture: String,
    // A null version records a known absence. Legacy journals have no baseline.
    previous_version: Option<String>,
}

impl ArchiveBaseline {
    fn key(&self) -> (&str, &str) {
        (&self.name, &self.architecture)
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct ConfigurationSession {
    container: String,
    boot_id: String,
    directory: String,
    display: String,
    staging: Option<String>,
}

impl ConfigurationSession {
    fn validate(&self) -> Result<()> {
        ensure!(
            valid_id(&self.container)
                && self.boot_id.len() == 36
                && self
                    .boot_id
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
                && private_guest_directory(&self.directory, CONFIGURATION_DIRECTORY)
                && private_guest_directory(&self.display, DISPLAY_DIRECTORY)
                && self
                    .staging
                    .as_ref()
                    .is_none_or(|path| private_guest_directory(path, SERVICE_STAGING_DIRECTORY)),
            "The Ubuntu configuration record contains an invalid private session."
        );
        Ok(())
    }

    fn unit(&self) -> Result<String> {
        let suffix = self
            .directory
            .strip_prefix(CONFIGURATION_DIRECTORY)
            .context("Read the Ubuntu configuration identifier")?;
        Ok(format!("arch-deb-config-{suffix}.service"))
    }
}

fn host_boot_id() -> Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

impl ConfigurationRecord {
    fn approved_removal(&self, package: &Package) -> bool {
        self.removals.iter().any(|entry| {
            entry.name == package.name
                && entry.architecture == package.architecture
                && entry.version == package.version
        })
    }

    fn approve_archive_recovery(
        &self,
        state: &State,
        package: &Package,
        managed: &BTreeSet<String>,
        active: &[recovery_archives::Archive],
    ) -> Result<Option<RecoveryApproval>> {
        let pending = self
            .archives
            .iter()
            .find(|archive| archive.matches(package));
        let active = active.iter().find(|archive| archive.matches(package));
        if managed.contains(&package.tracking_key())
            || self.approved_removal(package)
            || pending.is_some()
        {
            return Ok(Some(RecoveryApproval {
                saved: pending.or(active).cloned(),
            }));
        }
        if !self.archive_baselines.iter().any(|baseline| {
            baseline.key() == (package.name.as_str(), package.architecture.as_str())
                && baseline.previous_version.as_deref() == Some(package.version.as_str())
        }) {
            return Ok(None);
        }
        // A failed upgrade can leave the dependency half-installed at its old
        // version. Older installations saved its signed receipt without an archive index.
        for binding in &self.publishers {
            if let Some((size, digest)) = binding.prior_companion_receipt(state, package)? {
                let prior = recovery_archives::Archive::new(package, size, digest);
                ensure!(
                    active.is_none_or(|active| *active == prior),
                    "The saved archive and signed publisher receipts for {} disagree.",
                    package.name
                );
                return Ok(Some(RecoveryApproval { saved: Some(prior) }));
            }
        }
        Ok(None)
    }

    fn keep_recovery_archives(
        &mut self,
        state: &State,
        archives: &[recovery_archives::Archive],
        path: impl Fn(usize) -> PathBuf,
    ) -> Result<()> {
        self.review_recovery_archives(archives)?;
        recovery_archives::retain(state, archives, path)?;
        save_configuration_record(state, self)
    }

    fn review_recovery_archives(&mut self, archives: &[recovery_archives::Archive]) -> Result<()> {
        for archive in archives {
            if self
                .archives
                .iter()
                .any(|pending| pending.key() == archive.key() && pending != archive)
            {
                self.archive_baselines
                    .retain(|baseline| baseline.key() != archive.key());
            }
        }
        self.archives
            .retain(|prior| !archives.iter().any(|archive| archive.key() == prior.key()));
        self.archives.extend_from_slice(archives);
        self.publishers.retain(|binding| {
            self.archives
                .iter()
                .any(|archive| binding_matches_archive(binding, archive))
        });
        recovery_archives::validate(&self.archives)
    }

    fn recovery_archives(
        &self,
        configured: &[Package],
        unpacked: &[Package],
        saved: &[recovery_archives::Archive],
        replayed: &[recovery_archives::Archive],
    ) -> (Vec<recovery_archives::Archive>, Vec<Removal>) {
        let mut observed = Vec::new();
        let mut ambiguous = Vec::new();
        for archive in &self.archives {
            let partially_configured = unpacked.iter().any(|package| archive.matches(package));
            if !partially_configured && !configured.iter().any(|package| archive.matches(package)) {
                continue;
            }
            let prior = saved.iter().find(|saved| saved.key() == archive.key());
            let changed_version = self.archive_baselines.iter().any(|baseline| {
                baseline.key() == archive.key()
                    && baseline.previous_version.as_deref() != Some(archive.version.as_str())
            });
            if changed_version || prior == Some(archive) || replayed.contains(archive) {
                observed.push(archive.clone());
            } else if partially_configured
                && prior.is_some_and(|prior| prior.version == archive.version)
            {
                // A same-version unpack may have left either archive's bytes in place.
                ambiguous.push(Removal {
                    name: archive.name.clone(),
                    architecture: archive.architecture.clone(),
                    version: archive.version.clone(),
                });
            }
        }
        (observed, ambiguous)
    }
}

fn replay_unpacked(log: &str, archive: &recovery_archives::Archive) -> bool {
    let package = format!("{}:{}", archive.name, archive.architecture);
    let upgrade = format!("upgrade {package} {0} {0}", archive.version);
    let unpacked = format!("status unpacked {package} {}", archive.version);
    let mut upgrading = false;
    // A durable partial line cannot attest to a completed dpkg status event.
    for line in log.split_inclusive('\n') {
        if let Some(event) = line
            .strip_suffix('\n')
            .and_then(|line| line.splitn(3, ' ').nth(2))
        {
            if upgrading && event == unpacked {
                return true;
            }
            upgrading |= event == upgrade;
        }
    }
    false
}

fn binding_matches_archive(
    binding: &ubuntu_publisher::RecoveryBinding,
    archive: &recovery_archives::Archive,
) -> bool {
    binding.matches(
        &archive.name,
        &archive.architecture,
        &archive.version,
        archive.size,
        &archive.digest,
    )
}

fn remember_recovered_archives(
    state: &State,
    record: &ConfigurationRecord,
    observed: &[recovery_archives::Archive],
    replayed: &[recovery_archives::Archive],
    installed: &[Package],
) -> Result<()> {
    let mut archives = observed.to_vec();
    for archive in replayed {
        ensure!(
            installed.iter().any(|package| archive.matches(package)),
            "Ubuntu did not configure the recovered package {} {} ({}).",
            archive.name,
            archive.version,
            archive.architecture
        );
        archives.retain(|observed| observed.key() != archive.key());
        archives.push(archive.clone());
    }
    remember_archive_receipts(state, record, &archives, installed, true)
}

fn remember_archive_receipts(
    state: &State,
    record: &ConfigurationRecord,
    archives: &[recovery_archives::Archive],
    installed: &[Package],
    recovered: bool,
) -> Result<()> {
    for archive in archives {
        let Some(package) = installed.iter().find(|package| archive.matches(package)) else {
            continue;
        };
        if !ubuntu_publisher::remember_recovery_binding(
            state,
            package,
            archive.size,
            &archive.digest,
            &record.publishers,
            installed,
        )? && recovered
        {
            ubuntu_publisher::remember_recovered_archive(
                state,
                package,
                archive.size,
                &archive.digest,
            )?;
        }
    }
    recovery_archives::remember(state, archives, installed)
}

fn record_configuration(
    state: &State,
    removals: &[Removal],
    archives: &[recovery_archives::Archive],
) -> Result<()> {
    let path = state.directory().join(CONFIGURATION_PENDING);
    if path.try_exists()? {
        ensure!(
            removals.is_empty() && archives.is_empty(),
            "Choose Resume configuration before making another Ubuntu package change."
        );
        return Ok(());
    }
    save_configuration_record(
        state,
        &ConfigurationRecord {
            removals: removals.to_vec(),
            archives: archives.to_vec(),
            ..ConfigurationRecord::default()
        },
    )
}

fn save_configuration_record(state: &State, record: &ConfigurationRecord) -> Result<()> {
    let mut file = NamedTempFile::new_in(state.directory())?;
    if !record.removals.is_empty()
        || !record.archives.is_empty()
        || !record.archive_replays.is_empty()
        || record.session.is_some()
    {
        serde_json::to_writer(&mut file, record)?;
        ensure!(
            file.as_file().metadata()?.len() <= MAX_REMOVAL_RECORD_BYTES,
            "The Ubuntu package recovery record exceeds its size limit."
        );
    }
    file.as_file().sync_all()?;
    file.persist(state.directory().join(CONFIGURATION_PENDING))?;
    File::open(state.directory())?.sync_all()?;
    Ok(())
}

fn configuration_record(state: &State) -> Result<ConfigurationRecord> {
    let file = match File::open(state.directory().join(CONFIGURATION_PENDING)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ConfigurationRecord::default());
        }
        Err(error) => return Err(error).context("Read the Ubuntu configuration recovery marker"),
    };
    let mut contents = Vec::new();
    file.take(MAX_REMOVAL_RECORD_BYTES + 1)
        .read_to_end(&mut contents)
        .context("Read the Ubuntu package removal review")?;
    ensure!(
        contents.len() as u64 <= MAX_REMOVAL_RECORD_BYTES,
        "The Ubuntu package removal review exceeds its size limit."
    );
    decode_configuration_record(&contents)
}

fn decode_configuration_record(contents: &[u8]) -> Result<ConfigurationRecord> {
    // Older versions used an empty marker, then a list of approved removals.
    if contents.is_empty() {
        return Ok(ConfigurationRecord::default());
    }
    let record: ConfigurationRecord = if contents.starts_with(b"[") {
        ConfigurationRecord {
            removals: serde_json::from_slice(contents)
                .context("Read the Ubuntu package removal review")?,
            ..ConfigurationRecord::default()
        }
    } else {
        serde_json::from_slice(contents).context("Read the Ubuntu package recovery record")?
    };
    ensure!(
        record.removals.iter().all(Removal::valid)
            && record.removals.windows(2).all(|pair| {
                (&pair[0].name, &pair[0].architecture) < (&pair[1].name, &pair[1].architecture)
            }),
        "The saved Ubuntu package removal review contains an invalid or duplicate package."
    );
    let mut unit_owners = BTreeSet::new();
    ensure!(
        record.removed_user_units.iter().all(|entry| {
            record.removals.contains(&entry.package)
                && unit_owners.insert(&entry.package)
                && !entry.units.is_empty()
                && entry
                    .units
                    .iter()
                    .all(|unit| user_services::valid_unit_name(unit))
                && entry.units.windows(2).all(|pair| pair[0] < pair[1])
        }),
        "The saved Ubuntu package removal review contains invalid user service information."
    );
    recovery_archives::validate(&record.archives)?;
    let mut replay_directories = BTreeSet::new();
    for replay in &record.archive_replays {
        ensure!(
            valid_id(&replay.container)
                && private_guest_directory(&replay.directory, ARCHIVE_REPLAY_DIRECTORY)
                && replay_directories.insert(&replay.directory)
                && !replay.archives.is_empty(),
            "The saved Ubuntu archive replay has an invalid or duplicate scope."
        );
        recovery_archives::validate(&replay.archives)?;
    }
    let mut baseline_identities = BTreeSet::new();
    ensure!(
        record.archive_baselines.iter().all(|baseline| {
            baseline_identities.insert(baseline.key())
                && record
                    .archives
                    .iter()
                    .any(|archive| archive.key() == baseline.key())
                && baseline
                    .previous_version
                    .as_ref()
                    .is_none_or(|version| deb::validate_version(version).is_ok())
        }),
        "The saved Ubuntu archive recovery record contains an invalid or duplicate baseline."
    );
    for binding in &record.publishers {
        binding.validate()?;
        ensure!(
            record
                .archives
                .iter()
                .any(|archive| binding_matches_archive(binding, archive)),
            "The saved Ubuntu publisher recovery record has no matching archive."
        );
    }
    ensure!(
        record.archives.iter().all(|archive| {
            record
                .publishers
                .iter()
                .filter(|binding| binding_matches_archive(binding, archive))
                .count()
                <= 1
        }),
        "The saved Ubuntu publisher recovery record contains a duplicate archive."
    );
    if let Some(session) = &record.session {
        session.validate()?;
    }
    Ok(record)
}

pub(crate) fn clear_configuration(state: &State) -> Result<()> {
    match fs::remove_file(state.directory().join(CONFIGURATION_PENDING)) {
        Ok(()) => File::open(state.directory())?
            .sync_all()
            .map_err(Into::into),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Clear the Ubuntu configuration recovery marker"),
    }
}

pub(crate) fn shell_quote(argument: &str) -> String {
    format!("'{}'", argument.replace('\'', "'\"'\"'"))
}

pub(crate) fn private_guest_directory(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

pub(crate) fn apt_command<'a>(
    configuration: Configuration,
    args: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
    let mut command = vec!["/usr/bin/env"];
    match configuration {
        Configuration::Defaults => command.extend(["DEBIAN_FRONTEND=noninteractive", "LC_ALL=C"]),
        Configuration::Interactive => command.extend([
            "DEBIAN_FRONTEND=gnome",
            "DEBIAN_PRIORITY=low",
            "LC_ALL=C.UTF-8",
        ]),
    }
    command.extend([
        "/usr/bin/apt-get",
        "-y",
        "-o",
        "APT::Update::Error-Mode=any",
        "-o",
        "Acquire::AllowInsecureRepositories=false",
        "-o",
        "Acquire::AllowDowngradeToInsecureRepositories=false",
        "-o",
        "APT::Get::AllowUnauthenticated=false",
    ]);
    if configuration == Configuration::Defaults {
        command.extend([
            "-o",
            "Dpkg::Options::=--force-confdef",
            "-o",
            "Dpkg::Options::=--force-confold",
        ]);
    }
    command.extend(args);
    command
}

pub(crate) fn valid_package_name(name: &str) -> bool {
    name.len() >= 2
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+.-".contains(&byte)
        })
}

pub(crate) fn tracked(state: &State) -> Result<BTreeSet<String>> {
    tracked_in(state.directory())
}

fn tracked_in(directory: &Path) -> Result<BTreeSet<String>> {
    let path = directory.join("packages.json");
    match File::open(path) {
        Ok(file) => Ok(serde_json::from_reader(file)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error).context("Read the imported Ubuntu package list"),
    }
}

pub(crate) fn save_tracked(state: &State, packages: &BTreeSet<String>) -> Result<()> {
    let mut file = NamedTempFile::new_in(state.directory())?;
    serde_json::to_writer(&mut file, packages)?;
    file.as_file().sync_all()?;
    file.persist(state.directory().join("packages.json"))?;
    File::open(state.directory())?.sync_all()?;
    Ok(())
}

struct Guest {
    id: String,
    release: Release,
    systemd: bool,
    stop_on_drop: bool,
}

#[derive(Clone, Copy)]
struct GuestRuntime {
    running: bool,
    systemd: bool,
}

struct GuestDesktop {
    endpoint: DisplayEndpoint,
    xvnc: Option<GuestDisplayProcess>,
    session_bus: Option<GuestDisplayProcess>,
    keyring: Option<GuestDisplayProcess>,
    render_alias: Option<(gpu::RenderNode, String)>,
}

struct GuestDisplayProcess {
    child: Child,
}

impl Drop for GuestDisplayProcess {
    fn drop(&mut self) {
        if let Some(mut input) = self.child.stdin.take() {
            let _ = input.write_all(b"\n");
        }
        let expires = Instant::now() + Duration::from_secs(2);
        while Instant::now() < expires {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct GuestAudioServer {
    child: Child,
    exit: Command,
}

impl Drop for GuestAudioServer {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        if self.exit.status().is_ok_and(|status| status.success()) {
            let expires = Instant::now() + Duration::from_secs(1);
            while Instant::now() < expires {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Guest {
    fn open_for_arch_desktop(state: &State, release: Release) -> Result<Option<Self>> {
        let Some(id) = saved_container_id(&state.directory().join("container"))? else {
            return Ok(None);
        };
        require_rootless()?;
        let runtime = Self::inspect_runtime(&id)?;
        if !runtime.running || restart::pending_for(state, &id)? {
            let started = Self::start_with_runtime(id.clone(), release, runtime);
            return Self::finish_open(state, release, id, started);
        }
        // With the guest already running, a native launch only needs to read
        // the package files. It uses Arch's hostname and desktop services.
        Ok(Some(Self {
            id,
            release,
            systemd: runtime.systemd,
            stop_on_drop: false,
        }))
    }

    fn open(
        state: &State,
        release: Release,
        create: bool,
        progress: &impl Fn(&str),
    ) -> Result<Option<Self>> {
        let record = state.directory().join("container");
        let id = match saved_container_id(&record)? {
            Some(id) => id,
            None if !create => return Ok(None),
            None => {
                runtime::require_new_container()?;
                progress(&format!(
                    "Downloading and verifying the {release} base image."
                ));
                let work = tempfile::Builder::new()
                    .prefix("base-image-")
                    .tempdir_in(state.directory())
                    .context("Prepare storage for the verified Ubuntu base image")?;
                let architecture = Architecture::native()?;
                let image = crate::ubuntu_image::download(work.path(), release, architecture)?;
                let image_id = run(
                    podman_image_work(work.path())
                        .args(["import", "--arch", architecture.as_str(), "--os", "linux"])
                        .arg(image),
                    "Import the verified Ubuntu base image",
                )?;
                let image_id = image_id.trim();
                ensure!(
                    image_id.strip_prefix("sha256:").is_some_and(valid_id),
                    "Podman returned an invalid image identifier."
                );
                progress("Preparing the isolated Ubuntu environment.");
                let id = Self::create_container(image_id, release, false)?;
                let prepared = (|| {
                    let guest = Self::start(id.clone(), release)?;
                    guest.exec(&["/bin/sh", "-c", "printf '#!/bin/sh\\nexit 101\\n' > /usr/sbin/policy-rc.d && chmod 0755 /usr/sbin/policy-rc.d"])?;
                    let mut file = NamedTempFile::new_in(state.directory())?;
                    writeln!(file, "{id}")?;
                    file.as_file().sync_all()?;
                    file.persist(record)?;
                    Ok(Some(guest))
                })();
                if prepared.is_err() {
                    let _ = run(
                        podman().args(["rm", &id]),
                        "Remove the incomplete Ubuntu container",
                    );
                }
                return prepared;
            }
        };
        require_rootless()?;
        let started = Self::start(id.clone(), release);
        Self::finish_open(state, release, id, started)
    }

    fn finish_open(
        state: &State,
        release: Release,
        id: String,
        started: Result<Self>,
    ) -> Result<Option<Self>> {
        match started {
            Ok(guest) => {
                restart::clear(state)?;
                Ok(Some(guest))
            }
            Err(error) => Err(restart::record_failed_start(state, release, id, error)),
        }
    }

    fn hostname(release: Release) -> String {
        format!("arch-deb-ubuntu-{}", release.as_str().replace('.', "-"))
    }

    fn create_container(image: &str, release: Release, systemd: bool) -> Result<String> {
        Self::create_container_on_network(
            image,
            release,
            systemd,
            "pasta:--no-map-gw,--map-guest-addr,none",
        )
    }

    fn create_container_on_network(
        image: &str,
        release: Release,
        systemd: bool,
        network: &str,
    ) -> Result<String> {
        let hostname = Self::hostname(release);
        let label = format!("org.archdeb.environment=ubuntu-{}", release.as_str());
        let network = format!("--network={network}");
        let mut command = podman();
        command.args([
            "create",
            "--hostname",
            &hostname,
            "--label",
            &label,
            "--pull=never",
            "--userns=nomap",
            &network,
            "--no-hosts",
            "--http-proxy=false",
            "--pid=private",
            "--ipc=private",
            "--uts=private",
            "--security-opt=no-new-privileges",
            "--cap-drop=NET_RAW",
            "--pids-limit=768",
            "--image-volume=ignore",
        ]);
        if systemd {
            command.args([
                "--label",
                "org.archdeb.init=systemd",
                "--cgroupns=private",
                "--systemd=always",
                "--init=false",
                "--entrypoint=/sbin/init",
                image,
            ]);
        } else {
            // A snapshot of a systemd workspace carries its image label and
            // stop signal. The offline verifier must remain an ordinary guest.
            command.args([
                "--label",
                "org.archdeb.init=",
                "--stop-signal=SIGTERM",
                "--init",
                "--entrypoint=/usr/bin/sleep",
                image,
                "infinity",
            ]);
        }
        let id = runtime::run_setup(&mut command, "Create the rootless Ubuntu container")?;
        let id = id.trim();
        ensure!(
            valid_id(id),
            "Podman returned an invalid container identifier."
        );
        Ok(id.to_owned())
    }

    fn start(id: String, release: Release) -> Result<Self> {
        let runtime = Self::inspect_runtime(&id)?;
        Self::start_with_runtime(id, release, runtime)
    }

    fn inspect_runtime(id: &str) -> Result<GuestRuntime> {
        let status = run(
            podman().args([
                "container",
                "inspect",
                "--format",
                "{{.State.Running}}\n{{index .Config.Labels \"org.archdeb.init\"}}",
                id,
            ]),
            "Check the Ubuntu container state",
        )?;
        let (running, init) = status
            .split_once('\n')
            .context("Podman did not report the Ubuntu container runtime.")?;
        let running = match running {
            "true" => true,
            "false" => false,
            _ => anyhow::bail!("Podman returned an invalid Ubuntu container state."),
        };
        let systemd = match init.trim() {
            "" | "<no value>" => false,
            "systemd" => true,
            _ => anyhow::bail!("Podman returned an invalid Ubuntu init mode."),
        };
        Ok(GuestRuntime { running, systemd })
    }

    fn start_with_runtime(id: String, release: Release, runtime: GuestRuntime) -> Result<Self> {
        if !runtime.running {
            runtime::start_container(&id)?;
        }
        if Self::repair_empty_hosts(&id, release).is_err() && runtime.running {
            Self::verify_running(&id)?;
        }
        let guest = Self {
            id,
            release,
            systemd: runtime.systemd,
            stop_on_drop: !runtime.running && !runtime.systemd,
        };
        if runtime.systemd
            && let Err(error) = guest.wait_for_systemd()
        {
            if !runtime.running {
                guest.stop();
            }
            return Err(error);
        }
        Ok(guest)
    }

    fn repair_empty_hosts(id: &str, release: Release) -> Result<()> {
        // Ubuntu Base ships an empty hosts file. Keep Podman's --no-hosts
        // isolation and give the guest only its own loopback identities.
        const REPAIR: &str = r#"
hosts=/etc/hosts
stock_hosts() {
    [ ! -L /etc ] && [ -f "$hosts" ] && [ ! -L "$hosts" ] &&
        [ "$(/usr/bin/stat -c '%u:%g:%a:%s:%h' -- "$hosts")" = '0:0:644:0:1' ] &&
        /usr/bin/awk '$5 == "/etc" || $5 == "/etc/hosts" { mounted = 1 } END { exit mounted }' /proc/self/mountinfo
}
if stock_hosts; then
    replacement=$(/usr/bin/mktemp /etc/.arch-deb-hosts.XXXXXXXX) || exit 0
    trap '/usr/bin/rm -f -- "$replacement"' EXIT
    printf '127.0.0.1 localhost\n127.0.1.1 %s\n::1 localhost ip6-localhost ip6-loopback\n' "$1" > "$replacement" &&
        /usr/bin/chown 0:0 -- "$replacement" &&
        /usr/bin/chmod 0644 -- "$replacement" &&
        stock_hosts &&
        /usr/bin/mv -fT -- "$replacement" "$hosts"
fi
exit 0
"#;
        run(
            podman().args([
                "exec",
                id,
                "/bin/sh",
                "-c",
                REPAIR,
                "arch-deb-hosts",
                &Self::hostname(release),
            ]),
            "Initialize Ubuntu’s local hostname",
        )?;
        Ok(())
    }

    fn wait_for_systemd(&self) -> Result<()> {
        ensure!(
            self.exec(&["/usr/bin/cat", "/proc/1/comm"])?.trim() == "systemd",
            "Ubuntu did not start systemd as its service manager."
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if self
                .exec(&[
                    "/usr/bin/timeout",
                    "2s",
                    "/usr/bin/systemctl",
                    "show",
                    "--property=SystemState",
                    "--value",
                ])
                .is_ok_and(|state| matches!(state.trim(), "running" | "degraded"))
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
        anyhow::bail!("Ubuntu’s system service manager did not become ready.")
    }

    fn verify_running(id: &str) -> Result<()> {
        run(
            podman().args(["exec", id, "/usr/bin/true"]),
            "Check the running Ubuntu container",
        )?;
        Ok(())
    }

    fn exec(&self, args: &[&str]) -> Result<String> {
        run(
            podman().args(["exec", &self.id]).args(args),
            "Run the Ubuntu package manager",
        )
    }

    fn copy_into(&self, source: &Path, destination: &str, context: &str) -> Result<()> {
        run(
            podman()
                .arg("cp")
                .arg(source)
                .arg(format!("{}:{destination}", self.id)),
            context,
        )?;
        Ok(())
    }

    fn package_staging_directory(&self) -> Result<String> {
        let prefix = if self.systemd {
            SERVICE_STAGING_DIRECTORY
        } else {
            "/tmp/arch-deb."
        };
        self.private_staging_directory(prefix)
    }

    fn private_staging_directory(&self, prefix: &str) -> Result<String> {
        let output = self.exec(&["/usr/bin/mktemp", "-d", &format!("{prefix}XXXXXXXX")])?;
        let directory = output.trim();
        ensure!(
            private_guest_directory(directory, prefix),
            "Ubuntu returned an invalid package staging directory."
        );
        Ok(directory.to_owned())
    }

    fn approve_recovery_archives(
        &self,
        state: &State,
        paths: &[PathBuf],
        progress: &impl Fn(&str),
    ) -> Result<Vec<recovery_archives::Archive>> {
        let mut record = configuration_record(state)?;
        let review = review_files(paths)?;
        let incomplete = self.packages_in_states(|status| status == "half-installed")?;
        let managed = tracked(state)?;
        let active = recovery_archives::installed(state)?;
        let mut targets = Vec::with_capacity(review.identities.len());
        for selected in &review.identities {
            let affected = incomplete
                .iter()
                .find(|package| package.matches_payload(selected))
                .with_context(|| format!(
                    "{} {} ({}) does not match a half-installed package in {}. Choose the original .deb for that package.",
                    selected.name, selected.version, selected.architecture, self.release
                ))?;
            let approval = record
                .approve_archive_recovery(state, affected, &managed, &active)?
                .with_context(|| {
                    format!(
                        "{} is outside the recorded Arch DEB package changes in {}.",
                        affected.name, self.release
                    )
                })?;
            targets.push((affected, approval));
        }

        let staged = stage_packages_with_sources(
            state,
            &review,
            Architecture::native()?,
            None,
            &BTreeMap::new(),
            progress,
        )?;
        for (archive, (target, approval)) in staged.archives.iter().zip(targets) {
            ensure!(
                approval.saved.as_ref().is_none_or(|saved| saved == archive),
                "The chosen .deb for {} does not match the original archive’s saved checksum.",
                target.name
            );
            ubuntu_publisher::require_saved_archive(state, target, archive.size, &archive.digest)?;
        }

        record.keep_recovery_archives(state, &staged.archives, |index| staged.archive(index))?;
        Ok(staged.archives)
    }

    fn stage_archive_repair(
        &self,
        state: &State,
        supplied: &[recovery_archives::Archive],
        progress: &impl Fn(&str),
    ) -> Result<Option<StagedArchiveRepair>> {
        let mut record = configuration_record(state)?;
        let incomplete = self.packages_in_states(|status| status == "half-installed")?;
        ensure!(
            supplied
                .iter()
                .all(|archive| incomplete.iter().any(|package| archive.matches(package))),
            "The Ubuntu package state changed after the archive was reviewed. Resume configuration again."
        );
        if incomplete.is_empty() {
            return Ok(None);
        }
        let managed = tracked(state)?;
        let active = recovery_archives::installed(state)?;
        let work = tempfile::tempdir_in(state.directory())?;
        let mut archives = Vec::new();
        let mut fetched = Vec::new();
        let mut fetched_paths = Vec::new();
        for package in &incomplete {
            let Some(approval) =
                record.approve_archive_recovery(state, package, &managed, &active)?
            else {
                continue;
            };
            let saved = approval.saved.as_ref();
            let local = work.path().join(format!("{}.deb", archives.len()));
            if let Some((archive, downloaded)) =
                original_archive(state, package, saved, &local, work.path(), progress)?
            {
                if downloaded {
                    fetched_paths.push(local);
                    fetched.push(archive.clone());
                }
                archives.push(archive);
            } else {
                ensure!(
                    saved.is_none(),
                    "The saved .deb for {} {} ({}) is missing. Choose original .deb files… to supply the archive.",
                    package.name,
                    package.version,
                    package.architecture
                );
            }
        }
        if !fetched.is_empty() {
            record.keep_recovery_archives(state, &fetched, |index| fetched_paths[index].clone())?;
        }
        if archives.is_empty() {
            return Ok(None);
        }

        progress("Restoring half-installed packages from their exact Debian files.");
        record.review_recovery_archives(&archives)?;
        let proof = ArchiveReplay {
            container: self.id.clone(),
            directory: self.private_staging_directory(ARCHIVE_REPLAY_DIRECTORY)?,
            archives: archives.clone(),
        };
        let staged = self
            .stage_exact_archives(work.path(), archives, ExactArchiveMode::Repair)
            .inspect_err(|_| {
                let _ = self.exec(&["/usr/bin/rm", "-rf", "--", &proof.directory]);
            })?;
        record.archive_replays.push(proof.clone());
        if let Err(error) = save_configuration_record(state, &record) {
            let _ = self.exec(&[
                "/usr/bin/rm",
                "-rf",
                "--",
                &proof.directory,
                &staged.directory,
            ]);
            return Err(error);
        }
        let log_option = format!("Dpkg::Options::=--log={}", proof.log());
        Ok(Some(StagedArchiveRepair {
            staged,
            proof,
            log_option,
        }))
    }

    fn replayed_archives(&self, replay: &ArchiveReplay) -> Result<Vec<recovery_archives::Archive>> {
        if replay.container != self.id {
            return Ok(Vec::new());
        }
        // The private directory persists across container restarts. Only the guarded
        // APT command is pointed at this log; the earlier configure pass uses its own.
        let log = self.exec(&[
            "/bin/sh",
            "-ec",
            r#"
test ! -L "$2"
if [ -e "$2" ]; then
    test -f "$2"
    exec /usr/bin/head -c "$1" -- "$2"
fi
"#,
            "arch-deb-replay-log",
            &(MAX_REPLAY_LOG_BYTES + 1).to_string(),
            &replay.log(),
        ])?;
        ensure!(
            log.len() <= MAX_REPLAY_LOG_BYTES,
            "The Ubuntu archive replay log exceeds its size limit."
        );
        Ok(replay
            .archives
            .iter()
            .filter(|archive| replay_unpacked(&log, archive))
            .cloned()
            .collect())
    }

    fn stage_exact_archives(
        &self,
        work: &Path,
        archives: Vec<recovery_archives::Archive>,
        mode: ExactArchiveMode,
    ) -> Result<StagedExactArchives> {
        let directory = self.package_staging_directory()?;
        let result = (|| {
            self.exec(&["/usr/bin/chmod", "0755", &directory])?;
            let mut paths = Vec::with_capacity(archives.len());
            let mut approved = String::new();
            for (index, archive) in archives.iter().enumerate() {
                let filename = format!("{index}.deb");
                let local = work.join(&filename);
                let target = format!("{directory}/{filename}");
                self.copy_into(&local, &target, "Copy the verified Ubuntu recovery archive")?;
                paths.push(target);
                use std::fmt::Write as _;
                writeln!(
                    approved,
                    "{}\t{}\t{}\t{}",
                    archive.name, archive.architecture, archive.version, archive.digest
                )?;
            }
            for (name, mode, contents) in [
                (
                    "companion-guard",
                    "0700",
                    crate::ubuntu_companion_guard::GUARD,
                ),
                ("approved-companions", "0600", approved.as_str()),
                (mode.policy_file(), "0600", ""),
            ] {
                let local = work.join(name);
                fs::write(&local, contents)?;
                let target = format!("{directory}/{name}");
                self.copy_into(&local, &target, "Copy the Ubuntu recovery approval")?;
                self.exec(&["/usr/bin/chmod", mode, &target])?;
            }
            Ok(paths)
        })();
        match result {
            Ok(paths) => Ok(StagedExactArchives {
                guard: crate::ubuntu_companion_guard::options(&directory),
                directory,
                archives,
                paths,
            }),
            Err(error) => {
                let _ = self.exec(&["/usr/bin/rm", "-rf", "--", &directory]);
                Err(error)
            }
        }
    }

    fn approve_install_changes<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
        downgrades: &[Downgrade],
        confirm: InstallConfirmations<'_>,
        protected_mozilla: &[MozillaApp],
        progress: &impl Fn(&str),
    ) -> Result<Vec<Removal>> {
        if downgrades.is_empty() && confirm.removals.is_none() && protected_mozilla.is_empty() {
            return Ok(Vec::new());
        }
        let simulation = self.simulate_package_changes(args, progress)?;
        mozilla_source::require_no_transition(&simulation, protected_mozilla)?;
        let installed = self.packages()?;
        if !downgrades.is_empty() {
            let planned = ubuntu_apt_plan::planned_downgrades(&simulation, &installed)?;
            ensure!(
                planned.len() == downgrades.len()
                    && planned.iter().all(|change| downgrades.contains(change)),
                "APT’s downgrade plan differs from the files selected for this install. Each package to be downgraded needs its own selected .deb."
            );
            let approve = confirm
                .downgrades
                .context("Approval is required for this Ubuntu rollback.")?;
            if !approve(downgrades) {
                return Err(DowngradeCancelled.into());
            }
        }
        let Some(approve_removals) = confirm.removals else {
            return Ok(Vec::new());
        };
        let removals = ubuntu_apt_plan::planned_removals(&simulation, &installed)?;
        if !removals.is_empty() && !approve_removals(&removals) {
            return Err(ubuntu_apt_plan::RemovalCancelled.into());
        }
        Ok(removals)
    }

    fn simulate_package_changes<'a>(
        &self,
        args: impl IntoIterator<Item = &'a str>,
        progress: &impl Fn(&str),
    ) -> Result<String> {
        progress("Checking which Ubuntu packages need to change.");
        self.exec(&apt_command(
            Configuration::Defaults,
            ["--simulate"]
                .into_iter()
                .chain(ubuntu_apt_plan::REMOVAL_OPTIONS)
                .chain(args),
        ))
    }

    fn removal_options(
        &self,
        removals: &[Removal],
        staging: Option<(&Path, &str)>,
    ) -> Result<Vec<String>> {
        if removals.is_empty() {
            return Ok(vec!["--no-remove".to_owned()]);
        }
        let (host, directory) =
            staging.context("No staging directory for the approved Ubuntu removals.")?;
        for (name, mode, contents) in [
            (
                "removal-guard",
                "0700",
                ubuntu_apt_plan::GUARD_SCRIPT.to_owned(),
            ),
            (
                "approved-removals",
                "0600",
                ubuntu_apt_plan::approved_actions(removals),
            ),
        ] {
            let local = host.join(name);
            let target = format!("{directory}/{name}");
            fs::write(&local, contents)?;
            self.copy_into(&local, &target, "Copy the Ubuntu removal approval")?;
            self.exec(&["/usr/bin/chmod", mode, &target])?;
        }
        Ok(ubuntu_apt_plan::REMOVAL_OPTIONS
            .into_iter()
            .map(str::to_owned)
            .chain(ubuntu_apt_plan::guard_args(directory))
            .collect())
    }

    fn apply_removals(
        &mut self,
        state: &State,
        removals: &[Removal],
        command: &[&str],
        removal_only: bool,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        let work = tempfile::tempdir_in(state.directory())?;
        let directory = self.package_staging_directory()?;
        let result = (|| {
            let protection = self.removal_options(removals, Some((work.path(), &directory)))?;
            if removal_only {
                let marker = work.path().join("removal-only");
                fs::write(&marker, "")?;
                self.copy_into(
                    &marker,
                    &format!("{directory}/removal-only"),
                    "Copy the Ubuntu removal policy",
                )?;
            }
            progress("Removing the approved packages from Ubuntu.");
            self.package_transaction(
                state,
                Configuration::Defaults,
                PackageTransaction {
                    removals,
                    archives: &[],
                    publishers: &[],
                    staging: Some(&directory),
                    archive_witness: None,
                },
                protection
                    .iter()
                    .map(String::as_str)
                    .chain(command.iter().copied()),
                progress,
            )
        })();
        let cleanup = self.exec(&["/usr/bin/rm", "-rf", "--", &directory]);
        result?;
        cleanup
            .context("The packages were uninstalled. Cleaning up Ubuntu’s staging files failed.")?;
        Ok(())
    }

    fn apt<'a>(&self, args: impl IntoIterator<Item = &'a str>) -> Result<()> {
        checked_output(
            podman()
                .args(["exec", &self.id])
                .args(apt_command(Configuration::Defaults, args)),
            "Run the Ubuntu package manager",
        )?;
        Ok(())
    }

    fn package_transaction<'a>(
        &mut self,
        state: &State,
        configuration: Configuration,
        transaction: PackageTransaction<'_>,
        args: impl IntoIterator<Item = &'a str>,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        require_configuration_clear(state)?;
        let result = (|| {
            let _display_lock = (configuration == Configuration::Interactive)
                .then(|| lock_display(state))
                .transpose()?;
            if configuration == Configuration::Interactive {
                mark_configuration(state)?;
                self.prepare_package_configuration(progress)?;
            }
            self.record_package_transaction(state, &transaction)?;
            let applied = match configuration {
                Configuration::Defaults => self.apt(args),
                Configuration::Interactive => self.configure_in_display(
                    state,
                    &apt_command(configuration, args),
                    transaction.staging,
                    progress,
                ),
            };
            if let Some(witness) = transaction.archive_witness {
                let witnessed = self.check_archive_witness(state, witness);
                if applied.is_ok() {
                    ensure!(
                        witnessed?,
                        "APT did not apply the reviewed app archives. Check for updates again."
                    );
                }
            }
            applied
        })();
        if let Err(error) = result {
            if let Err(reconciliation) = self.record_interrupted_removals(state) {
                return Err(error.context(format!(
                    "Could not save Ubuntu’s package recovery state. {reconciliation:#}"
                )));
            }
            return Err(error);
        }
        self.finish_configuration(
            state,
            transaction.removals,
            FinishedArchives::Transaction(transaction.archives),
        )
    }

    fn check_archive_witness(&self, state: &State, witness: &str) -> Result<bool> {
        let mut record = configuration_record(state)?;
        // An interactive configuration session may still need to settle before
        // it is safe to decide whether dpkg saw the approved archives.
        if record.session.is_some() {
            return Ok(false);
        }
        let checked = self.exec(&[
            "/bin/sh",
            "-ec",
            "if test -f \"$1\" && test ! -L \"$1\"; then printf verified; fi",
            "arch-deb-update-witness",
            witness,
        ])?;
        if checked == "verified" {
            return Ok(true);
        }
        // APT can return success without dpkg when another transaction already
        // installed the selected versions. Keep any removal reconciliation.
        record.archives.clear();
        record.archive_baselines.clear();
        record.publishers.clear();
        save_configuration_record(state, &record)?;
        Ok(false)
    }

    fn record_package_transaction(
        &self,
        state: &State,
        transaction: &PackageTransaction<'_>,
    ) -> Result<()> {
        let mut record = ConfigurationRecord {
            removals: transaction.removals.to_vec(),
            removed_user_units: self.record_removed_user_units(transaction.removals)?,
            archives: transaction.archives.to_vec(),
            publishers: transaction.publishers.to_vec(),
            ..ConfigurationRecord::default()
        };
        if !record.archives.is_empty() {
            let present = self.packages_in_states(package_may_be_present)?;
            record.archive_baselines = record
                .archives
                .iter()
                .map(|archive| ArchiveBaseline {
                    name: archive.name.clone(),
                    architecture: archive.architecture.clone(),
                    previous_version: present
                        .iter()
                        .find(|prior| {
                            archive.key() == (prior.name.as_str(), prior.architecture.as_str())
                        })
                        .map(|prior| prior.version.clone()),
                })
                .collect();
        }
        save_configuration_record(state, &record)
    }

    fn record_removed_user_units(&self, removals: &[Removal]) -> Result<Vec<RemovedUserUnits>> {
        let mut service_removals = Vec::new();
        if !self.systemd || removals.is_empty() {
            return Ok(service_removals);
        }
        let installed = self.packages()?;
        for removal in removals {
            let Some(package) = installed.iter().find(|package| {
                package.name == removal.name
                    && package.architecture == removal.architecture
                    && package.version == removal.version
            }) else {
                continue;
            };
            let mut units = user_services::owned_units(self, package)?;
            units.sort_unstable();
            units.dedup();
            if !units.is_empty() {
                service_removals.push(RemovedUserUnits {
                    package: removal.clone(),
                    units,
                });
            }
        }
        Ok(service_removals)
    }

    fn stop_removed_user_units(
        &self,
        record: &ConfigurationRecord,
        present: &[Package],
    ) -> Result<()> {
        let units: BTreeSet<_> = record
            .removed_user_units
            .iter()
            .filter(|entry| removal_is_absent(&entry.package, present))
            .flat_map(|entry| entry.units.iter().cloned())
            .collect();
        user_services::remove_units(self, &units.into_iter().collect::<Vec<_>>())
            .context("Clean up the removed Ubuntu packages’ user services")
    }

    fn observe_recovery_archives(&self, state: &State) -> Result<Vec<recovery_archives::Archive>> {
        let record = configuration_record(state)?;
        if record.archives.is_empty() {
            return Ok(Vec::new());
        }
        let status = self.exec(&["/usr/bin/dpkg-query", "--show", "--showformat", DPKG_FORMAT])?;
        let configured = parse_packages(&status, self.release)?;
        let unpacked = parse_package_states(&status, self.release, package_has_unpacked_payload)?;
        let saved = recovery_archives::installed(state)?;
        let mut replayed = Vec::new();
        let mut latest = BTreeSet::new();
        for replay in record.archive_replays.iter().rev() {
            let eligible: Vec<_> = replay
                .archives
                .iter()
                .filter(|archive| {
                    latest.insert(archive.key())
                        && record.archives.contains(archive)
                        && configured
                            .iter()
                            .chain(&unpacked)
                            .any(|package| archive.matches(package))
                })
                .collect();
            if !eligible.is_empty() {
                replayed.extend(
                    self.replayed_archives(replay)?
                        .into_iter()
                        .filter(|archive| eligible.contains(&archive)),
                );
            }
        }
        let (observed, ambiguous) =
            record.recovery_archives(&configured, &unpacked, &saved, &replayed);
        if !ambiguous.is_empty() {
            recovery_archives::forget(state, &ambiguous.iter().collect::<Vec<_>>())?;
        }
        Ok(observed)
    }

    fn finish_configuration(
        &self,
        state: &State,
        removals: &[Removal],
        archives: FinishedArchives<'_>,
    ) -> Result<()> {
        let record = configuration_record(state)?;
        ensure!(
            record.session.is_none(),
            "Close the previous Ubuntu configuration session before completing recovery."
        );
        let audit = self.exec(&["/usr/bin/dpkg", "--audit"])?;
        ensure!(
            audit.trim().is_empty(),
            "Ubuntu still has packages to configure. Choose Resume configuration."
        );
        if record.removals.is_empty()
            && record.archives.is_empty()
            && record.archive_replays.is_empty()
            && removals.is_empty()
            && matches!(
                &archives,
                FinishedArchives::Transaction([])
                    | FinishedArchives::Recovery {
                        observed: [],
                        replayed: []
                    }
            )
        {
            clear_configuration(state)?;
            return recovery_archives::prune(state);
        }
        let installed = self.packages()?;
        reconcile_removals(state, &record.removals, &installed)?;
        reconcile_mozilla_removals(self, &record.removals, &installed)?;
        self.stop_removed_user_units(&record, &installed)?;
        match archives {
            FinishedArchives::Transaction(archives) => {
                remember_archive_receipts(state, &record, archives, &installed, false)?;
            }
            FinishedArchives::Recovery { observed, replayed } => {
                remember_recovered_archives(state, &record, observed, replayed, &installed)?;
            }
        }
        // Keep replay evidence until the active receipts above are durable.
        for replay in &record.archive_replays {
            if replay.container == self.id {
                self.exec(&["/usr/bin/rm", "-rf", "--", &replay.directory])
                    .context("Remove the completed Ubuntu archive replay log")?;
            }
        }
        clear_configuration(state)?;
        recovery_archives::prune(state)?;
        require_removed(removals, &installed)
    }

    fn record_interrupted_removals(&self, state: &State) -> Result<()> {
        let record = configuration_record(state)?;
        if record.session.is_some() {
            return Ok(());
        }
        if !record.removals.is_empty() {
            let present = self.packages_in_states(package_may_be_present)?;
            reconcile_removals(state, &record.removals, &present)?;
            reconcile_mozilla_removals(self, &record.removals, &present)?;
            self.stop_removed_user_units(&record, &present)?;
        }
        if self
            .exec(&["/usr/bin/dpkg", "--audit"])
            .is_ok_and(|audit| audit.trim().is_empty())
        {
            if !record.archives.is_empty() {
                let installed = self.packages()?;
                let saved = recovery_archives::installed(state)?;
                let (observed, _) = record.recovery_archives(&installed, &[], &saved, &[]);
                remember_recovered_archives(state, &record, &observed, &[], &installed)?;
            }
            clear_configuration(state)?;
            recovery_archives::prune(state)?;
        }
        Ok(())
    }

    fn prepare_package_configuration(&self, progress: &impl Fn(&str)) -> Result<()> {
        prepare_viewer(progress)?;
        self.prepare_graphics(progress)?;
        if !configuration_tools_installed(&self.packages()?) {
            progress("Installing Ubuntu’s package configuration tools.");
            self.refresh()?;
            self.apt(
                ["--no-remove", "--no-install-recommends", "install"]
                    .into_iter()
                    .chain(CONFIGURATION_PACKAGES.iter().copied()),
            )?;
        }
        Ok(())
    }

    fn reconfiguration_target(&self, package: &Package) -> Result<String> {
        let qualified = format!("{}:{}", package.name, package.architecture);
        let output = self.exec(&[
            "/usr/bin/dpkg-query",
            "--show",
            "--showformat",
            RECONFIGURATION_FORMAT,
            "--",
            &qualified,
        ])?;
        reconfiguration_target(&output, package, &qualified)
    }

    fn finish_reconfiguration(mut self, state: &State, progress: &impl Fn(&str)) -> Result<()> {
        let check = (|| {
            ensure!(
                configuration_record(state)?.session.is_none(),
                "The previous configuration session still needs to stop."
            );
            if !self.systemd && !Self::inspect_runtime(&self.id)?.running {
                // Closing the viewer can stop a non-systemd container to end its
                // maintainer scripts. Check the database in a fresh instance.
                self.stop_on_drop = false;
                self = Self::open(state, self.release, false, progress)?
                    .context("The Ubuntu environment is unavailable.")?;
            }
            ensure!(
                self.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty(),
                "Ubuntu still has packages to configure."
            );
            clear_configuration(state)
        })();
        check.context("Ubuntu package state needs attention. Choose Resume configuration before trying again.")
    }

    fn configure_in_display(
        &mut self,
        state: &State,
        command: &[&str],
        staging: Option<&str>,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        self.configure_in_display_for(state, command, staging, progress, &TRANSACTION_HINTS)
    }

    fn configure_in_display_for(
        &mut self,
        state: &State,
        command: &[&str],
        staging: Option<&str>,
        progress: &impl Fn(&str),
        hints: &ConfigurationHints,
    ) -> Result<()> {
        let mut desktop = self.start_display(SessionKind::X11)?;
        self.stop_on_drop = !self.systemd;
        let result = self.run_configuration_in(state, &desktop, command, staging, progress, hints);
        self.clean_desktop(&mut desktop);
        result
    }

    fn run_configuration_in(
        &self,
        state: &State,
        desktop: &GuestDesktop,
        command: &[&str],
        staging: Option<&str>,
        progress: &impl Fn(&str),
        hints: &ConfigurationHints,
    ) -> Result<()> {
        let path = self.exec(&[
            "/usr/bin/mktemp",
            "-d",
            &format!("{CONFIGURATION_DIRECTORY}XXXXXXXX"),
        ])?;
        let path = path.trim();
        ensure!(
            private_guest_directory(path, CONFIGURATION_DIRECTORY),
            "Ubuntu returned an invalid configuration directory."
        );
        let result_path = format!("{path}/status");
        let result = (|| {
            let mut viewer = Display::open(self.display_relay(desktop))?;
            let _active = ActiveDisplay::new();
            mark_configuration(state)?;
            progress("Answer package questions in the private Ubuntu window.");
            let display = format!("DISPLAY={DISPLAY_NUMBER}");
            let authority = format!("XAUTHORITY={}/Xauthority", desktop.endpoint.directory);
            let environment = [
                display.as_str(),
                authority.as_str(),
                "DEBIAN_FRONTEND=gnome",
                "DEBIAN_PRIORITY=low",
                "LANG=C.UTF-8",
            ];
            let terminal_args: Vec<_> = [
                "/usr/bin/xterm",
                "-T",
                "Ubuntu package configuration",
                "-geometry",
                "106x30",
                "-e",
                "/bin/sh",
                "-c",
                "result=$1; shift; \"$@\"; status=$?; printf '%s\\n' \"$status\" > \"$result.tmp\" && mv -f -- \"$result.tmp\" \"$result\"; exit \"$status\"",
                "arch-deb-configure",
                result_path.as_str(),
            ].into_iter().chain(command.iter().copied()).collect();
            if self.systemd {
                let session = ConfigurationSession {
                    container: self.id.clone(),
                    boot_id: host_boot_id()?,
                    directory: path.to_owned(),
                    display: desktop.endpoint.directory.clone(),
                    staging: staging.map(str::to_owned),
                };
                return self.run_configuration_service(
                    state,
                    session,
                    &environment,
                    &terminal_args,
                    &mut viewer,
                    hints,
                );
            }
            let mut terminal = podman()
                .args(["exec", "--user", "root"])
                .args(environment.into_iter().flat_map(|item| ["--env", item]))
                .arg(&self.id)
                .args(terminal_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("Start Ubuntu package configuration")?;
            let completed = (|| {
                loop {
                    if let Some(exit_status) = terminal.try_wait()? {
                        return self
                            .configuration_result(&result_path, hints)
                            .with_context(|| {
                                format!("The Ubuntu configuration terminal exited ({exit_status}).")
                            });
                    }
                    if !viewer.connected()? {
                        self.stop();
                        anyhow::bail!("{}", hints.interrupted);
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            })();
            let _ = terminal.kill();
            let _ = terminal.wait();
            completed
        })();
        let _ = self.clean_configuration_staging(state, path);
        result
    }

    fn run_configuration_service(
        &self,
        state: &State,
        session: ConfigurationSession,
        environment: &[&str],
        terminal_args: &[&str],
        viewer: &mut Display,
        hints: &ConfigurationHints,
    ) -> Result<()> {
        session.validate()?;
        let directory = &session.directory;
        let unit = session.unit()?;
        let result_path = format!("{directory}/status");
        let script_path = format!("{directory}/terminal");
        let argv = terminal_args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        // The package command waits for a separate start request after the
        // durable record and the systemd start job both exist.
        let script = format!(
            r#"directory={directory}
tries=0
while [ "$tries" -lt 300 ]; do
    [ ! -e "$directory/canceled" ] || exit 125
    if [ -f "$directory/start" ]; then
        [ ! -e "$directory/canceled" ] || exit 125
        exec {argv}
    fi
    /usr/bin/sleep 0.1
    tries=$((tries + 1))
done
exit 125
"#,
            directory = shell_quote(directory)
        );
        self.exec(&[
            "/bin/sh",
            "-ec",
            "umask 077; set -C; printf '%s' \"$2\" > \"$1\"",
            "arch-deb-configuration-script",
            &script_path,
            &script,
        ])?;
        let mut record = configuration_record(state)?;
        ensure!(
            record.session.is_none(),
            "Resume the previous Ubuntu package configuration session first."
        );
        record.session = Some(session);
        save_configuration_record(state, &record)?;
        let environment: Vec<_> = environment
            .iter()
            .map(|value| format!("--setenv={value}"))
            .collect();
        let arguments: Vec<_> = [
            "/usr/bin/systemd-run",
            "--quiet",
            "--collect",
            "--unit",
            unit.as_str(),
            "--service-type=exec",
            "--property=KillMode=control-group",
            "--property=TimeoutStopSec=5s",
            "--property=Restart=no",
        ]
        .into_iter()
        .chain(environment.iter().map(String::as_str))
        .chain(["--", "/bin/sh", script_path.as_str()])
        .collect();
        let result = (|| {
            self.exec(&arguments)
                .context("Start Ubuntu’s configuration service")?;
            ensure!(viewer.connected()?, "{}", hints.before_start);
            let session = record
                .session
                .as_ref()
                .context("Read the active Ubuntu configuration session")?;
            self.exec(&[
                "/usr/bin/touch",
                "--",
                &format!("{}/start", session.directory),
            ])?;
            loop {
                let active = self.exec(&[
                    "/usr/bin/systemctl",
                    "list-units",
                    "--plain",
                    "--no-legend",
                    "--no-pager",
                    "--state=active,activating,deactivating",
                    "--",
                    &unit,
                ])?;
                if active.trim().is_empty() {
                    return self.configuration_result(&result_path, hints);
                }
                ensure!(viewer.connected()?, "{}", hints.interrupted);
                thread::sleep(Duration::from_millis(300));
            }
        })();
        self.settle_configuration_session(state, false)?;
        if result.is_err() && self.configuration_result(&result_path, hints).is_ok() {
            // A completed APT transaction can write its status just as the
            // viewer disconnects. Give the recorded package result priority.
            return Ok(());
        }
        result
    }

    fn settle_configuration_session(&self, state: &State, abandoned: bool) -> Result<()> {
        let mut record = configuration_record(state)?;
        let Some(session) = record.session.take() else {
            return Ok(());
        };
        if session.container == self.id {
            ensure!(
                self.systemd,
                "The recorded Ubuntu configuration session requires systemd."
            );
            self.exec(&[
                "/bin/sh", "-ec",
                r#"
if [ -d "$2" ]; then /usr/bin/touch -- "$2/canceled"; fi
/usr/bin/systemctl stop -- "$1" || test "$(/usr/bin/systemctl show -p LoadState --value -- "$1")" = not-found
"#,
                "arch-deb-stop-configuration", &session.unit()?, &session.directory,
            ]).context("Stop the previous Ubuntu configuration session before continuing package changes")?;
        } else {
            let backup = state
                .directory()
                .join(format!("container-before-repair-{}", session.container));
            ensure!(
                saved_container_id(&backup)?.as_deref() == Some(&session.container)
                    && (host_boot_id()? != session.boot_id
                        || !Self::inspect_runtime(&session.container)?.running),
                "The Ubuntu container changed while package configuration was pending. Its original runtime must be stopped before resuming."
            );
        }
        if abandoned {
            let mut paths = vec![
                "/usr/bin/rm",
                "-rf",
                "--",
                session.directory.as_str(),
                session.display.as_str(),
            ];
            paths.extend(session.staging.as_deref());
            self.exec(&paths)
                .context("Remove the interrupted Ubuntu configuration staging files")?;
        }
        save_configuration_record(state, &record)
    }

    fn clean_configuration_staging(&self, state: &State, path: &str) -> Result<()> {
        if configuration_record(state)?.session.is_none() {
            self.exec(&["/usr/bin/rm", "-rf", "--", path])?;
        }
        Ok(())
    }

    fn configuration_result(&self, path: &str, hints: &ConfigurationHints) -> Result<()> {
        let record = self.exec(&["/usr/bin/cat", "--", path]).context(
            "The Ubuntu configuration terminal ended before recording a package result.",
        )?;
        let status: u8 = record
            .trim()
            .parse()
            .context("Read the Ubuntu configuration exit status")?;
        ensure!(
            status == 0,
            "Ubuntu configuration exited with status {status}. {}",
            hints.unsuccessful
        );
        Ok(())
    }

    fn refresh(&self) -> Result<()> {
        vscode_source::repair_empty_keyring(self)?;
        self.apt(["update"])?;
        Ok(())
    }

    fn enable_compat_architecture(
        &self,
        architecture: &str,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        if architecture == "armhf" {
            self.filter_armhf_native_sources()?;
        }
        progress(&format!("Enabling {architecture} packages in Ubuntu."));
        self.exec(&["/usr/bin/dpkg", "--add-architecture", architecture])
            .with_context(|| format!("Enable Ubuntu’s {architecture} package architecture"))?;
        if architecture == "armhf" {
            let targets = self.exec(&[
                "/usr/bin/apt-get",
                "indextargets",
                "--no-release-info",
                "--format",
                "$(URI)",
                "Architecture: armhf",
            ])?;
            if let Some(source) = armhf_ports_source(self.release, &targets) {
                progress("Adding the signed Ubuntu Ports source for 32-bit ARM packages.");
                self.exec(&[
                    "/bin/sh",
                    "-c",
                    PUBLISH_ARMHF_SOURCES,
                    "arch-deb-armhf-sources",
                    ARMHF_SOURCES,
                    &source,
                ])
                .context("Configure Ubuntu Ports for armhf packages")?;
            }
        }
        Ok(())
    }

    fn filter_armhf_native_sources(&self) -> Result<()> {
        let contents = self.exec(&[
            "/bin/sh",
            "-c",
            "if [ -f \"$1\" ] && [ ! -L \"$1\" ]; then exec /usr/bin/head -c \"$2\" -- \"$1\"; fi",
            "arch-deb-ubuntu-sources",
            UBUNTU_SOURCES,
            &(MAX_UBUNTU_SOURCES + 1).to_string(),
        ])?;
        ensure!(
            contents.len() <= MAX_UBUNTU_SOURCES,
            "Ubuntu’s default APT sources file is too large."
        );
        if let Some(filtered) = exclude_armhf_from_native_sources(&contents) {
            self.exec(&[
                "/bin/sh",
                "-c",
                FILTER_UBUNTU_SOURCES,
                "arch-deb-filter-armhf",
                UBUNTU_SOURCES,
                &contents,
                &filtered,
            ])
            .context("Keep armhf requests off Ubuntu’s native archive mirrors")?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn apt_remove(&self, name: &str) -> Result<()> {
        // dpkg refuses removal when another installed package has a dependency on this one.
        checked_output(
            podman().args(["exec", &self.id, "/usr/bin/dpkg", "--remove", "--", name]),
            "Remove the Ubuntu package",
        )?;
        Ok(())
    }

    fn packages(&self) -> Result<Vec<Package>> {
        let stdout = self.exec(&["/usr/bin/dpkg-query", "--show", "--showformat", DPKG_FORMAT])?;
        parse_packages(&stdout, self.release)
    }

    fn arch_shortcut(
        &self,
        target: &crate::ubuntu_menu::Target,
    ) -> Result<(Package, Option<Entry>, bool)> {
        let selector = format!("{}:{}", target.package, target.architecture);
        let path = format!("{DESKTOP_ENTRY_DIRECTORY}{}", target.entry);
        let limit = format!("--bytes={}", MAX_DESKTOP_ENTRY_BYTES + 1);
        let output = self.exec(&[
            "/bin/sh",
            "-ec",
            READ_ARCH_SHORTCUT,
            "arch-deb-shortcut",
            DPKG_FORMAT,
            &selector,
            &target.package,
            &path,
            READ_GUEST_FILE,
            &limit,
        ])?;
        parse_arch_shortcut(&output, target)
    }

    fn packages_in_states(&self, include: impl Fn(&str) -> bool) -> Result<Vec<Package>> {
        let stdout = self.exec(&["/usr/bin/dpkg-query", "--show", "--showformat", DPKG_FORMAT])?;
        parse_package_states(&stdout, self.release, include)
    }

    fn prepare_graphics(&self, progress: &impl Fn(&str)) -> Result<bool> {
        if graphics_installed(&self.packages()?) {
            return Ok(false);
        }
        progress("Preparing the isolated Ubuntu graphical session.");
        self.refresh()?;
        self.apt(
            ["--no-remove", "--no-install-recommends", "install"]
                .into_iter()
                .chain(GRAPHICS_PACKAGES.iter().copied()),
        )?;
        Ok(true)
    }

    fn prepare_host_wayland(&self, state: &State, progress: &impl Fn(&str)) -> Result<bool> {
        let packages = self.packages()?;
        if HOST_WAYLAND_PACKAGES.iter().all(|name| {
            packages.iter().any(|package| {
                package.name == *name
                    || (*name == "dbus-daemon"
                        && package.release == Release::Jammy
                        && package.name == "dbus")
            })
        }) {
            return Ok(false);
        }
        progress("Preparing the compatibility app session from Ubuntu’s signed repositories.");
        self.install_session_packages(state, false, HOST_WAYLAND_PACKAGES)?;
        Ok(true)
    }

    fn prepare_audio(
        &self,
        state: &State,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<()> {
        if !audio_installed(&self.packages()?) {
            progress("Preparing sound playback from Ubuntu’s signed repositories.");
            self.install_session_packages(state, refreshed, ubuntu_audio::PACKAGES)
                .context("Set up Ubuntu sound playback")?;
        }
        Ok(())
    }

    fn prepare_wayland(
        &self,
        state: &State,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        if self
            .packages()?
            .iter()
            .any(|package| package.name == ubuntu_wayland::PACKAGE)
        {
            return Ok(refreshed);
        }
        progress("Installing Weston from Ubuntu’s signed repositories.");
        self.install_session_packages(state, refreshed, &[ubuntu_wayland::PACKAGE])
            .context("Set up the private Ubuntu Wayland session")?;
        Ok(true)
    }

    fn prepare_hardware_graphics(
        &self,
        state: &State,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        let runtime = run(
            podman().args([
                "container",
                "inspect",
                "--format",
                "{{.OCIRuntime}}",
                &self.id,
            ]),
            "Check the Ubuntu container’s graphics runtime",
        )?;
        ensure!(
            runtime.trim() == "crun",
            "AMD graphics access requires rootless Podman with the crun runtime."
        );
        let installed = self.packages()?;
        if gpu::PACKAGES
            .iter()
            .all(|name| installed.iter().any(|package| &package.name == name))
        {
            return Ok(refreshed);
        }
        require_configuration_clear(state)?;
        progress("Preparing Mesa graphics from Ubuntu’s signed repositories.");
        self.install_session_packages(state, refreshed, gpu::PACKAGES)?;
        Ok(true)
    }

    fn prepare_terminal(
        &self,
        state: &State,
        mode: SessionKind,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        let name = match mode {
            SessionKind::X11 => "xterm",
            SessionKind::Wayland | SessionKind::HostWayland => "foot",
        };
        if self.packages()?.iter().any(|package| package.name == name) {
            return Ok(refreshed);
        }
        require_configuration_clear(state)?;
        progress("Installing the terminal from Ubuntu’s signed repositories.");
        self.install_session_packages(state, refreshed, &[name])
            .context("Set up the private Ubuntu terminal")?;
        Ok(true)
    }

    fn prepare_desktop_launcher(
        &self,
        state: &State,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        if desktop_launcher_installed(&self.packages()?) {
            return Ok(refreshed);
        }
        require_configuration_clear(state)?;
        progress("Installing desktop launcher support from Ubuntu’s signed repositories.");
        self.install_session_packages(state, refreshed, &[desktop_action::PACKAGE])
            .context("Set up Ubuntu desktop launchers")?;
        Ok(true)
    }

    fn prepare_keyring(
        &self,
        state: &State,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        if keyring_installed(&self.packages()?) {
            return Ok(refreshed);
        }
        require_configuration_clear(state)?;
        progress("Installing the Ubuntu password keyring from the signed repositories.");
        self.install_session_packages(state, refreshed, &[KEYRING_PACKAGE])
            .context("Set up Ubuntu’s private password keyring")?;
        Ok(true)
    }

    fn prepare_desktop_portals(
        &self,
        state: &State,
        refreshed: bool,
        progress: &impl Fn(&str),
    ) -> Result<bool> {
        if desktop_portals_installed(&self.packages()?) {
            return Ok(refreshed);
        }
        require_configuration_clear(state)?;
        progress("Preparing desktop portal support from Ubuntu’s signed repositories.");
        self.install_session_packages(state, refreshed, DESKTOP_PORTAL_PACKAGES)
            .context("Set up the private Ubuntu desktop portal")?;
        Ok(true)
    }

    fn install_session_packages(
        &self,
        state: &State,
        refreshed: bool,
        packages: &[&str],
    ) -> Result<()> {
        if !refreshed {
            self.refresh()?;
        }
        let installed = self.apt(
            ["--no-remove", "--no-install-recommends", "install"]
                .into_iter()
                .chain(packages.iter().copied()),
        );
        if installed.is_err()
            && self
                .exec(&["/usr/bin/dpkg", "--audit"])
                .is_ok_and(|audit| !audit.trim().is_empty())
        {
            mark_configuration(state)?;
            return installed
                .context("Ubuntu still has packages to configure. Choose Resume configuration.");
        }
        installed
    }

    fn user_command(&self, detached: bool) -> Command {
        let mut command = podman();
        command.arg("exec");
        if detached {
            command.arg("--detach");
        }
        command.args([
            "--user",
            DESKTOP_USER,
            "--env",
            &format!("HOME={DESKTOP_HOME}"),
            "--workdir",
            DESKTOP_HOME,
        ]);
        command
    }

    fn document_command(&self, args: &[&str]) -> Result<Command> {
        let mut command = self.user_command(false);
        command.args(["--interactive", &self.id]).args(args);
        Ok(command)
    }

    fn desktop_command(&self, detached: bool, directory: &str) -> Command {
        self.desktop_command_with_render_device(detached, directory, None)
    }

    fn desktop_command_with_render_device(
        &self,
        detached: bool,
        directory: &str,
        device: Option<File>,
    ) -> Command {
        let mut command = self.user_command(detached);
        if !detached {
            command.arg("--interactive");
        }
        if let Some(device) = device {
            gpu::preserve_render_fd(&mut command, device);
        }
        command.args([
            "--env",
            &format!("DISPLAY={DISPLAY_NUMBER}"),
            "--env",
            &format!("XAUTHORITY={directory}/Xauthority"),
            "--env",
            &format!("XDG_RUNTIME_DIR={directory}"),
            "--env",
            "XDG_SESSION_TYPE=x11",
            "--env",
            &format!("DBUS_SESSION_BUS_ADDRESS=unix:path={directory}/bus"),
            &self.id,
        ]);
        command
    }

    fn application_command(
        &self,
        endpoint: &DisplayEndpoint,
        detached: bool,
        audio: bool,
    ) -> Command {
        let mut command = self.desktop_command(detached, &endpoint.directory);
        if audio || endpoint.browser || endpoint.printing || endpoint.mode != SessionKind::X11 {
            command.arg("/usr/bin/env");
        }
        if endpoint.mode != SessionKind::X11 {
            let socket = if endpoint.mode == SessionKind::HostWayland {
                crate::ubuntu_host_wayland::SOCKET
            } else {
                ubuntu_wayland::SOCKET
            };
            command.args([
                "--unset=DISPLAY",
                "--unset=XAUTHORITY",
                "--unset=WAYLAND_SOCKET",
                &format!("WAYLAND_DISPLAY={socket}"),
                "XDG_SESSION_TYPE=wayland",
            ]);
        }
        if audio {
            command.args([
                &format!(
                    "PULSE_SERVER={}",
                    ubuntu_audio::pulse_server(&endpoint.directory)
                ),
                &format!(
                    "ALSA_CONFIG_PATH={}",
                    ubuntu_audio::alsa_config(&endpoint.directory)
                ),
            ]);
        }
        if endpoint.browser {
            command.arg(endpoint.browser_data_dirs());
        }
        if endpoint.printing {
            command.arg(format!("CUPS_SERVER={}", endpoint.print_socket()));
        }
        command
    }

    fn start_browser(&self, endpoint: &mut DisplayEndpoint) -> Result<Option<BrowserRelay>> {
        let directory = endpoint.directory.as_str();
        let status = run(
            self.user_command(false).arg(&self.id).args([
                "/bin/sh",
                "-ec",
                ubuntu_browser::GUEST_SETUP,
                "arch-deb-browser-setup",
                directory,
                "1",
            ]),
            "Prepare the Ubuntu browser fallback",
        )?;
        if status.trim() == "disabled" {
            return Ok(None);
        }
        ensure!(
            status.trim() == "enabled",
            "Invalid Ubuntu browser setup result."
        );
        let mut command = self.user_command(false);
        command.args([
            "--interactive",
            &self.id,
            "/bin/sh",
            "-c",
            DISPLAY_SUPERVISOR,
            "arch-deb-browser-supervisor",
            "/bin/sh",
            "-ec",
            ubuntu_browser::GUEST_READ,
            "arch-deb-browser-relay",
            directory,
        ]);
        let relay = BrowserRelay::start(command, self.release, true)?;
        run(
            self.desktop_command(false, directory).args([
                "/usr/bin/env",
                &endpoint.browser_data_dirs(),
                "/usr/bin/dbus-update-activation-environment",
                "XDG_DATA_DIRS",
            ]),
            "Set up the browser fallback for Ubuntu desktop activation",
        )?;
        endpoint.browser = true;
        Ok(Some(relay))
    }

    fn start_notifications(
        &self,
        endpoint: &DisplayEndpoint,
    ) -> Result<Option<notifications::NotificationRelay>> {
        let mut command = self.application_command(endpoint, false, false);
        command.args([
            "/usr/bin/python3",
            "-I",
            "-c",
            notification_guest::GUEST_SERVER,
        ]);
        notifications::NotificationRelay::start(command, self.release)
    }

    fn start_printing(
        &self,
        state: &State,
        endpoint: &mut DisplayEndpoint,
    ) -> Result<Option<PrintRelay>> {
        let configured = run(
            self.user_command(false)
                .args([&self.id, "/bin/sh", "-ec", CHECK_GUEST_PRINT_SETUP]),
            "Check Ubuntu’s printing configuration",
        )?;
        if configured.trim() == "configured" {
            return Ok(None);
        }
        let socket = endpoint.print_socket();
        let mut command = self.user_command(false);
        command.args([
            "--interactive",
            &self.id,
            "/usr/bin/python3",
            "-I",
            "-S",
            "-c",
            print_guest::GUEST_SERVER,
            &socket,
        ]);
        let relay = PrintRelay::start(command, self.release, state.directory())?;
        run(
            self.desktop_command(false, &endpoint.directory).args([
                "/usr/bin/env",
                &format!("CUPS_SERVER={socket}"),
                "/usr/bin/dbus-update-activation-environment",
                "CUPS_SERVER",
            ]),
            "Set up printing for Ubuntu desktop activation",
        )?;
        endpoint.printing = true;
        Ok(Some(relay))
    }

    fn open_application(
        &self,
        endpoint: &DisplayEndpoint,
        entry: &str,
        documents: &[String],
        audio: bool,
        terminal: bool,
    ) -> Result<()> {
        let args = desktop_action::command(entry, desktop_action::Request::Open)
            .chain(documents.iter().map(String::as_str));
        self.launch_desktop_command(endpoint, audio, terminal, args)
    }

    fn launch_desktop_command<'a>(
        &self,
        endpoint: &DisplayEndpoint,
        audio: bool,
        terminal: bool,
        args: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut command = self.application_command(endpoint, false, audio);
        if terminal {
            command.args(["/bin/sh", "-c", OPEN_TERMINAL_APP, "arch-deb-terminal-app"]);
        }
        run(command.args(args), "Launch the Ubuntu application")?;
        Ok(())
    }

    fn open_terminal(
        &self,
        endpoint: &DisplayEndpoint,
        audio: bool,
        crontab_path: Option<&str>,
    ) -> Result<()> {
        let mut command = self.application_command(endpoint, true, audio);
        match endpoint.mode {
            SessionKind::X11 => command.args([
                "/usr/bin/xterm",
                "-T",
                "Ubuntu Terminal",
                "-fa",
                "DejaVu Sans Mono",
                "-fs",
                "11",
                "-e",
            ]),
            SessionKind::Wayland | SessionKind::HostWayland => {
                command.args(["/usr/bin/foot", "-T", "Ubuntu Terminal", "--"])
            }
        };
        command.args(["/bin/bash", "-l"]);
        if let Some(path) = crontab_path {
            // A login shell sets the distro PATH before we add the session command.
            command.args([
                "-c",
                "export PATH=\"$1:$PATH\"; exec /bin/bash -i",
                "arch-deb-terminal",
                path,
            ]);
        }
        run(&mut command, "Open the Ubuntu terminal")?;
        Ok(())
    }

    fn open_application_link(
        &self,
        endpoint: &DisplayEndpoint,
        entry: &str,
        link: &AppLink,
        audio: bool,
    ) -> Result<()> {
        send_application_link(
            self.application_command(endpoint, false, audio)
                .args(desktop_action::command(
                    entry,
                    desktop_action::Request::Link,
                )),
            link,
            "Ubuntu",
        )
    }

    fn start_audio(
        &self,
        desktop: &GuestDesktop,
        player: Option<Player>,
        microphone: bool,
    ) -> Result<(Option<Playback>, GuestAudioServer)> {
        let directory = &desktop.endpoint.directory;
        let mut exit = self.audio_control(directory, "exit");
        exit.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = self
            .desktop_command(false, directory)
            .args([
                "/bin/sh",
                "-c",
                ubuntu_audio::GUEST_SERVER,
                "arch-deb-audio",
                directory,
                if microphone { "microphone" } else { "playback" },
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the private Ubuntu audio server")?;
        let mut server = GuestAudioServer { child, exit };
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            ensure!(
                server.child.try_wait()?.is_none(),
                "The private Ubuntu audio server exited."
            );
            if run(
                &mut self.audio_control(directory, "info"),
                "Check the private Ubuntu audio server",
            )
            .is_ok()
            {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "The private Ubuntu audio server did not become ready."
            );
            thread::sleep(Duration::from_millis(100));
        }

        if microphone {
            let source = run(
                &mut self.audio_control(directory, "get-default-source"),
                "Check the private Ubuntu microphone source",
            )?;
            ensure!(
                source.trim() == ubuntu_audio::MICROPHONE_SOURCE,
                "Ubuntu could not expose the private microphone input."
            );
        }
        let playback = player
            .map(|player| {
                let mut capture = self.user_command(false);
                capture
                    .arg(&self.id)
                    .args(ubuntu_audio::capture_args(directory));
                Playback::open(player, capture)
            })
            .transpose()?;
        run(
            self.application_command(&desktop.endpoint, false, true)
                .args([
                    "/usr/bin/dbus-update-activation-environment",
                    "PULSE_SERVER",
                    "ALSA_CONFIG_PATH",
                ]),
            "Set up audio for Ubuntu desktop activation",
        )?;
        Ok((playback, server))
    }

    fn audio_control(&self, directory: &str, action: &str) -> Command {
        let mut command = self.user_command(false);
        command.args([
            &self.id,
            "/usr/bin/timeout",
            "2s",
            "/usr/bin/pactl",
            "--server",
            &ubuntu_audio::pulse_server(directory),
            action,
        ]);
        command
    }

    fn ensure_app_user(&self) -> Result<()> {
        let identity = ["/usr/bin/id", "-u", "--", DESKTOP_USER];
        if self.exec(&identity).is_err() {
            self.exec(&[
                "/usr/sbin/useradd",
                "--create-home",
                "--user-group",
                "--shell",
                "/bin/sh",
                DESKTOP_USER,
            ])?;
        }
        let uid: u32 = self
            .exec(&identity)?
            .trim()
            .parse()
            .context("Read the Ubuntu application user ID")?;
        let gid: u32 = self
            .exec(&["/usr/bin/id", "-g", "--", DESKTOP_USER])?
            .trim()
            .parse()
            .context("Read the Ubuntu application group ID")?;
        ensure!(
            (1000..65534).contains(&uid) && (1000..65534).contains(&gid),
            "The Ubuntu application user and group must be unprivileged."
        );
        Ok(())
    }

    fn start_display(&self, mode: SessionKind) -> Result<GuestDesktop> {
        self.start_display_with_sharing(mode, WindowSharing::default())
    }

    fn start_display_with_sharing(
        &self,
        mode: SessionKind,
        sharing: WindowSharing,
    ) -> Result<GuestDesktop> {
        let render_node = if sharing.hardware_graphics {
            ensure!(
                mode == SessionKind::X11 && self.release == Release::Resolute,
                "AMD graphics access requires a private X11 window in Ubuntu 26.04 LTS."
            );
            Some(
                gpu::available_render_node()
                    .context("An AMD render device is no longer available on Arch.")?,
            )
        } else {
            None
        };
        self.ensure_app_user()?;
        // Some apps create their first document before the installer’s Files view is opened.
        let _ = ubuntu_files::prepare_with(&|args| self.document_command(args));
        if mode != SessionKind::HostWayland {
            self.exec(&["/usr/bin/install", "-d", "-m", "1777", "/tmp/.X11-unix"])?;
        }
        let prefix = if mode == SessionKind::HostWayland {
            crate::ubuntu_host_wayland::DIRECTORY_PREFIX
        } else {
            DISPLAY_DIRECTORY
        };
        let output = run(
            self.user_command(false).args([
                &self.id,
                "/usr/bin/mktemp",
                "-d",
                &format!("{prefix}XXXXXXXX"),
            ]),
            "Prepare the private Ubuntu display",
        )?;
        let directory = output.trim();
        ensure!(
            private_guest_directory(directory, prefix),
            "Ubuntu returned an invalid display directory."
        );
        let mut desktop = GuestDesktop {
            endpoint: DisplayEndpoint {
                directory: directory.to_owned(),
                mode,
                browser: false,
                printing: false,
            },
            xvnc: None,
            session_bus: None,
            keyring: None,
            render_alias: None,
        };
        let result = if mode == SessionKind::HostWayland {
            self.start_session_bus(&mut desktop)
        } else {
            self.start_display_in(&mut desktop, sharing.clipboard, render_node)
        };
        if result.is_err() {
            self.clean_desktop(&mut desktop);
        }
        result?;
        Ok(desktop)
    }

    fn start_wayland(&self, desktop: &GuestDesktop) -> Result<GuestDisplayProcess> {
        let directory = &desktop.endpoint.directory;
        let child = self
            .desktop_command(false, directory)
            .args([
                "/bin/sh",
                "-c",
                DISPLAY_SUPERVISOR,
                "arch-deb-wayland-supervisor",
                "/bin/sh",
                "-c",
                ubuntu_wayland::GUEST_SERVER,
                "arch-deb-wayland",
                directory,
                "desktop-shell.so",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the private Ubuntu Wayland compositor")?;
        let mut compositor = GuestDisplayProcess { child };
        let socket = format!("{directory}/{}", ubuntu_wayland::SOCKET);
        let expires = Instant::now() + Duration::from_secs(12);
        let failure = loop {
            if let Some(status) = compositor.child.try_wait()? {
                break format!("The private Ubuntu Wayland compositor exited ({status}).");
            }
            if self.display_socket_ready(&socket) {
                return Ok(compositor);
            }
            if Instant::now() >= expires {
                break "The private Ubuntu Wayland compositor did not create its socket."
                    .to_owned();
            }
            thread::sleep(Duration::from_millis(150));
        };
        let log = self
            .exec(&[
                "/usr/bin/tail",
                "-n",
                "12",
                "--",
                &format!("{directory}/weston.log"),
            ])
            .unwrap_or_default();
        anyhow::bail!("{failure}\n{}", log.trim());
    }

    fn start_host_wayland(
        &self,
        desktop: &GuestDesktop,
    ) -> Result<crate::ubuntu_host_wayland::Session> {
        let socket = crate::ubuntu_host_wayland::Session::start(
            podman(),
            &self.id,
            &desktop.endpoint.directory,
            self.release,
        )?;
        let path = format!(
            "{}/{}",
            desktop.endpoint.directory,
            crate::ubuntu_host_wayland::SOCKET
        );
        run(
            self.application_command(&desktop.endpoint, false, false)
                .args(["/usr/bin/test", "-S", &path]),
            "Find the Arch Wayland connection inside the compatibility environment",
        )?;
        run(
            self.application_command(&desktop.endpoint, false, false)
                .args([
                    "/usr/bin/dbus-update-activation-environment",
                    "WAYLAND_DISPLAY",
                    "XDG_SESSION_TYPE",
                    "XDG_RUNTIME_DIR",
                ]),
            "Set up desktop activation for Arch app windows",
        )?;
        Ok(socket)
    }

    fn display_relay(&self, desktop: &GuestDesktop) -> Command {
        let mut command = self.desktop_command(false, &desktop.endpoint.directory);
        command.args([
            "/usr/bin/socat",
            "-",
            &format!("UNIX-CONNECT:{}/rfb", desktop.endpoint.directory),
        ]);
        command
    }

    fn clean_desktop(&self, desktop: &mut GuestDesktop) {
        drop(desktop.keyring.take());
        drop(desktop.session_bus.take());
        drop(desktop.xvnc.take());
        if let Some((node, target)) = desktop.render_alias.take() {
            let _ = self.exec(&[
                "/bin/sh",
                "-ec",
                gpu::REMOVE_ALIAS,
                "arch-deb-remove-render-alias",
                &node.path(),
                &target,
            ]);
        }
        let _ = self.exec(&["/usr/bin/rm", "-rf", "--", &desktop.endpoint.directory]);
    }

    fn start_keyring(&self, desktop: &mut GuestDesktop) -> Result<()> {
        desktop.keyring = Some(self.start_desktop_service(
            &desktop.endpoint,
            &[
                "/usr/bin/gnome-keyring-daemon",
                "--foreground",
                "--components=secrets",
                &format!("--control-directory={}/keyring", desktop.endpoint.directory),
            ],
            "Start the private Ubuntu password keyring",
        )?);
        run(
            self.application_command(&desktop.endpoint, false, false)
                .args([
                    "/usr/bin/gdbus",
                    "wait",
                    "--session",
                    "--timeout=8",
                    "org.freedesktop.secrets",
                ]),
            "Wait for the private Ubuntu password keyring",
        )?;
        Ok(())
    }

    fn start_desktop_service(
        &self,
        endpoint: &DisplayEndpoint,
        args: &[&str],
        operation: &str,
    ) -> Result<GuestDisplayProcess> {
        let child = self
            .application_command(endpoint, false, false)
            .args([
                "/bin/sh",
                "-c",
                DISPLAY_SUPERVISOR,
                "arch-deb-desktop-service",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| operation.to_owned())?;
        Ok(GuestDisplayProcess { child })
    }

    fn start_display_in(
        &self,
        desktop: &mut GuestDesktop,
        clipboard: bool,
        render_node: Option<gpu::RenderNode>,
    ) -> Result<()> {
        let directory = &desktop.endpoint.directory;
        let mut cookie = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut cookie)?;
        let cookie: String = cookie.iter().map(|byte| format!("{byte:02x}")).collect();
        let authority = format!("{directory}/Xauthority");
        run(
            self.desktop_command(false, directory)
                .args(["/usr/bin/touch", &authority]),
            "Create the private Xauthority file",
        )?;
        run(
            self.desktop_command(false, directory)
                .args(["/usr/bin/chmod", "0600", &authority]),
            "Protect the Xauthority file",
        )?;
        run(
            self.desktop_command(false, directory).args([
                "/usr/bin/xauth",
                "-f",
                &authority,
                "add",
                DISPLAY_NUMBER,
                "MIT-MAGIC-COOKIE-1",
                &cookie,
            ]),
            "Authorize the private Ubuntu display",
        )?;
        desktop.xvnc = Some(self.start_xvnc(
            directory,
            &authority,
            clipboard,
            render_node,
            &mut desktop.render_alias,
        )?);
        if render_node.is_some() {
            let renderer = run(
                self.desktop_command(false, directory).args([
                    "/usr/bin/env",
                    "LC_ALL=C",
                    "/usr/bin/timeout",
                    "10s",
                    "/usr/bin/glxinfo",
                    "-B",
                ]),
                "Check AMD rendering in the private Ubuntu X11 window",
            )?;
            ensure!(
                renderer
                    .lines()
                    .any(|line| line.trim() == "Accelerated: yes")
                    && renderer.lines().any(|line| {
                        line.starts_with("OpenGL renderer string:") && line.contains("radeonsi")
                    }),
                "The Ubuntu X11 window could not use the AMD render device. Try the regular Launch action to use software graphics."
            );
        }
        self.start_session_bus(desktop)?;
        let directory = &desktop.endpoint.directory;
        let mut manager = self.desktop_command(true, directory);
        manager.arg("/usr/bin/openbox");
        let needs_window_manager = desktop.endpoint.mode == SessionKind::Wayland;
        let ready = format!("{directory}/window-manager-ready");
        if needs_window_manager {
            // Weston waits for fullscreen configure events from the X11
            // window manager before it creates its Wayland socket.
            manager.args(["--startup", &format!("/usr/bin/touch -- {ready}")]);
        }
        run(&mut manager, "Start the Ubuntu window manager")?;
        if needs_window_manager {
            self.wait_for_display_path(
                "-f",
                &ready,
                "Ubuntu did not finish starting the window manager for Wayland.",
            )?;
        }
        Ok(())
    }

    fn start_session_bus(&self, desktop: &mut GuestDesktop) -> Result<()> {
        let directory = &desktop.endpoint.directory;
        desktop.session_bus = Some(self.start_desktop_service(
            &desktop.endpoint,
            &[
                "/usr/bin/dbus-daemon",
                "--session",
                "--nofork",
                &format!("--address=unix:path={directory}/bus"),
            ],
            "Start the private Ubuntu session bus",
        )?);
        self.wait_for_display_path(
            "-S",
            &format!("{directory}/bus"),
            "Ubuntu did not start the private graphical session bus.",
        )
    }

    fn start_xvnc(
        &self,
        directory: &str,
        authority: &str,
        clipboard: bool,
        render_node: Option<gpu::RenderNode>,
        render_alias: &mut Option<(gpu::RenderNode, String)>,
    ) -> Result<GuestDisplayProcess> {
        let number = DISPLAY_NUMBER.trim_start_matches(':');
        self.exec(&[
            "/bin/sh",
            "-c",
            RESET_X11_DISPLAY,
            "arch-deb-reset-x11-display",
            &format!("/tmp/.X11-unix/X{number}"),
            &format!("/tmp/.X{number}-lock"),
        ])
        .context("Prepare the private Ubuntu X11 display socket")?;
        let socket = format!("{directory}/rfb");
        let device = render_node.map(gpu::RenderNode::open).transpose()?;
        let mut command = self.desktop_command_with_render_device(false, directory, device);
        command.args([
            "/bin/sh",
            "-c",
            DISPLAY_SUPERVISOR,
            "arch-deb-xvnc-supervisor",
            "/bin/sh",
            "-c",
            if render_node.is_some() {
                gpu::WAIT_FOR_ALIAS_AND_LAUNCH
            } else {
                CAPTURE_XVNC_LOG
            },
            "arch-deb-xvnc",
            directory,
        ]);
        if let Some(node) = render_node {
            command.arg(node.path());
        }
        command.args([
            "/usr/bin/Xtigervnc",
            DISPLAY_NUMBER,
            "-auth",
            authority,
            "-nolisten",
            "tcp",
            "-rfbport",
            "-1",
            "-rfbunixpath",
            &socket,
            "-rfbunixmode",
            "0600",
            "-SecurityTypes",
            "None",
            if clipboard {
                "-AcceptCutText=1"
            } else {
                "-AcceptCutText=0"
            },
            if clipboard {
                "-SendCutText=1"
            } else {
                "-SendCutText=0"
            },
            if clipboard {
                "-MaxCutText=262144"
            } else {
                "-MaxCutText=0"
            },
            "-SendPrimary=0",
            "-SetPrimary=0",
            "-AllowOverride=desktop,AcceptPointerEvents",
            "-geometry",
            "1280x800",
            "-depth",
            "24",
            "-desktop",
            &self.release.to_string(),
        ]);
        if self.release == Release::Resolute && render_node.is_none() {
            command.args(["-rendernode", ""]);
        }
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the private Ubuntu X11 display server")?;
        let mut xvnc = GuestDisplayProcess { child };
        let expires = Instant::now() + Duration::from_secs(12);
        loop {
            if xvnc.child.try_wait()?.is_some() || Instant::now() >= expires {
                let log = self
                    .exec(&[
                        "/usr/bin/tail",
                        "-c",
                        "3000",
                        "--",
                        &format!("{directory}/xvnc.log"),
                    ])
                    .unwrap_or_default();
                let detail = log.trim();
                if detail.is_empty() {
                    anyhow::bail!("Ubuntu did not start the private X11 display server.");
                }
                anyhow::bail!("Ubuntu did not start the private X11 display server.\n{detail}");
            }
            if let Some(node) = render_node
                && render_alias.is_none()
                && let Some(target) = self.guest_render_handle(directory, node)?
            {
                *render_alias = Some((node, target.clone()));
                self.exec(&[
                    "/bin/sh",
                    "-ec",
                    gpu::CREATE_ALIAS,
                    "arch-deb-create-render-alias",
                    &node.path(),
                    &target,
                ])
                .context("Attach the temporary AMD render alias in Ubuntu")?;
                run(
                    self.desktop_command(false, directory)
                        .args(["/usr/bin/touch", &format!("{directory}/render.ready")]),
                    "Start the Ubuntu display with its AMD render device",
                )?;
            }
            if self.display_socket_ready(&socket) {
                return Ok(xvnc);
            }
            thread::sleep(Duration::from_millis(150));
        }
    }

    fn guest_render_handle(
        &self,
        directory: &str,
        node: gpu::RenderNode,
    ) -> Result<Option<String>> {
        let pid_path = format!("{directory}/render.pid");
        let pid = run(
            self.desktop_command(false, directory).args([
                "/bin/sh",
                "-ec",
                READ_GUEST_FILE,
                "arch-deb-render-pid",
                "--bytes=16",
                &pid_path,
            ]),
            "Read the Ubuntu display process identifier",
        )?;
        let pid = pid.trim();
        if pid.is_empty() {
            return Ok(None);
        }
        let pid: u32 = pid
            .parse()
            .context("Ubuntu returned an invalid display process identifier")?;
        ensure!(
            pid > 1,
            "Ubuntu returned an invalid display process identifier."
        );
        let handle = format!("/proc/{pid}/fd/3");
        let device = run(
            self.desktop_command(false, directory).args([
                "/usr/bin/stat",
                "-Lc",
                "%t:%T",
                "--",
                &handle,
            ]),
            "Check the AMD render device received by the Ubuntu display",
        )?;
        ensure!(
            device.trim() == node.device_number(),
            "Ubuntu received a different graphics device."
        );
        Ok(Some(handle))
    }

    fn wait_for_display_path(&self, kind: &str, path: &str, failure: &str) -> Result<()> {
        let expires = Instant::now() + Duration::from_secs(12);
        while Instant::now() < expires {
            if self.display_path_ready(kind, path) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(150));
        }
        anyhow::bail!("{failure}");
    }

    fn display_socket_ready(&self, path: &str) -> bool {
        self.display_path_ready("-S", path)
    }

    fn display_path_ready(&self, kind: &str, path: &str) -> bool {
        run(
            self.user_command(false)
                .args([&self.id, "/usr/bin/test", kind, path]),
            "Check the Ubuntu display session",
        )
        .is_ok()
    }

    fn stop(&self) {
        let timeout = if self.systemd { "20" } else { "2" };
        let _ = podman()
            .args(["stop", "--time", timeout, &self.id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[derive(Debug, Default)]
struct DesktopInventory {
    entries: Vec<Entry>,
    links: Vec<LinkHandler>,
    owned_icons: BTreeSet<String>,
}

fn parse_arch_shortcut(
    output: &str,
    target: &crate::ubuntu_menu::Target,
) -> Result<(Package, Option<Entry>, bool)> {
    let (status, rest) = output
        .split_once('\n')
        .context("The Ubuntu package query returned incomplete launcher information.")?;
    let package = parse_packages(status, target.release)?
        .into_iter()
        .find(|item| item.name == target.package && item.architecture == target.architecture)
        .with_context(|| {
            format!(
                "{} is no longer installed in {}.",
                target.package, target.release
            )
        })?;
    let (opener, contents) = rest
        .split_once('\n')
        .context("The Ubuntu package query did not report its desktop opener.")?;
    let stock_opener = match opener {
        "1" => true,
        "0" => false,
        _ => anyhow::bail!("Invalid Ubuntu desktop opener status."),
    };
    let entry = (contents.len() <= MAX_DESKTOP_ENTRY_BYTES)
        .then(|| parse_desktop_entry(contents, &target.entry, &package.name))
        .flatten()
        .and_then(|(entry, _)| entry);
    Ok((package, entry, stock_opener))
}

fn desktop_inventory(
    package: &Package,
    selected: Option<&str>,
    exec: impl Fn(&[&str]) -> Result<String>,
) -> Result<DesktopInventory> {
    let own = [package.selector()];
    let mut inventory = owned_desktop_inventory(package, &own, selected, &exec)?;
    if !inventory.entries.is_empty() || (selected.is_some() && !inventory.links.is_empty()) {
        return Ok(inventory);
    }
    if selected.is_some()
        && !owned_desktop_inventory(package, &own, None, &exec)?
            .entries
            .is_empty()
    {
        return Ok(inventory);
    }

    // APT relationship discovery complements the package's own launchers.
    // Keep the installed package manageable if APT cannot resolve them.
    let dependencies = desktop_dependencies::selectors(package, &exec).unwrap_or_default();
    if !dependencies.is_empty() {
        let mut dependency_inventory =
            owned_desktop_inventory(package, &dependencies, selected, &exec)?;
        for entry in &mut dependency_inventory.entries {
            entry.from_dependency = true;
        }
        inventory.entries = dependency_inventory.entries;
        inventory.links.extend(dependency_inventory.links);
        inventory
            .owned_icons
            .extend(dependency_inventory.owned_icons);
    }
    Ok(inventory)
}

fn owned_desktop_inventory(
    package: &Package,
    owners: &[String],
    selected: Option<&str>,
    exec: &impl Fn(&[&str]) -> Result<String>,
) -> Result<DesktopInventory> {
    let mut args = vec![
        "/usr/bin/env",
        "LC_ALL=C",
        "LANGUAGE=C",
        "/usr/bin/dpkg-query",
        "--listfiles",
        "--",
    ];
    args.extend(owners.iter().map(String::as_str));
    let paths = exec(&args)?;
    let mut lines = paths.lines().peekable();
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();
    let mut inventory = DesktopInventory::default();
    while let Some(path) = lines.next() {
        // An external diversion can leave this path in the old owner's file list.
        let diverted = lines.peek().is_some_and(|line| {
            let line = line.trim_start();
            line.starts_with("locally diverted to: ") || line.starts_with("diverted by ")
        });
        if diverted {
            continue;
        }
        if selected.is_none() && icon_guest::packaged_icon_path(path) {
            inventory.owned_icons.insert(path.to_owned());
        }
        let Some(file) = path.strip_prefix(DESKTOP_ENTRY_DIRECTORY) else {
            continue;
        };
        if selected.is_none_or(|entry| file == entry) && valid_entry_file(file) && seen.insert(file)
        {
            files.push(file);
        }
    }
    let preferred = format!("{}.desktop", package.name);
    files.sort_by_key(|file| *file != preferred);
    let limit = format!("--bytes={}", MAX_DESKTOP_ENTRY_BYTES + 1);
    for file in files {
        let path = format!("{DESKTOP_ENTRY_DIRECTORY}{file}");
        let text = exec(&[
            "/bin/sh",
            "-c",
            READ_GUEST_FILE,
            "arch-deb-desktop-entry",
            &limit,
            &path,
        ])
        .with_context(|| format!("Read {file} in Ubuntu."))?;
        if text.len() <= MAX_DESKTOP_ENTRY_BYTES
            && let Some((entry, link)) = parse_desktop_entry(&text, file, &package.name)
        {
            inventory.entries.extend(entry);
            inventory.links.extend(link);
        }
    }
    // Preserve the graphical default for packages that offer both variants.
    inventory.entries.sort_by_key(|entry| entry.terminal);
    Ok(inventory)
}

fn selected_file_entry(
    package: &Package,
    selected: &str,
    count: usize,
    folders: usize,
    exec: impl Fn(&[&str]) -> Result<String>,
) -> Result<Entry> {
    ensure!(count > 0, "Choose at least one file to open in Ubuntu.");
    let entry = selected_desktop_entry(package, Some(selected), exec)?;
    require_document_support(&entry, count, folders)?;
    Ok(entry)
}

fn require_document_support(entry: &Entry, count: usize, folders: usize) -> Result<()> {
    let documents = entry
        .documents
        .as_ref()
        .with_context(|| format!("{} does not offer to open files in Ubuntu.", entry.name))?;
    ensure!(
        documents.accepts(count),
        "{} opens only one file at a time in Ubuntu.",
        entry.name
    );
    ensure!(
        folders == 0 || documents.accepts_folders(),
        "{} does not offer to open folders in Ubuntu.",
        entry.name
    );
    ensure!(
        folders == count || documents.accepts_files(),
        "{} does not offer to open files in Ubuntu.",
        entry.name
    );
    Ok(())
}

fn selected_link_entry(
    package: &Package,
    selected: &str,
    link: &AppLink,
    exec: impl Fn(&[&str]) -> Result<String>,
) -> Result<String> {
    ensure!(valid_entry_file(selected), "Invalid Ubuntu desktop entry.");
    let inventory = desktop_inventory(package, Some(selected), exec)?;
    ensure!(
        inventory
            .links
            .iter()
            .any(|handler| handler.schemes.iter().any(|scheme| scheme == link.scheme())),
        "{} no longer provides the selected link handler in Ubuntu.",
        package.name
    );
    Ok(format!("{DESKTOP_ENTRY_DIRECTORY}{selected}"))
}

fn selected_desktop_entry(
    package: &Package,
    selected: Option<&str>,
    exec: impl Fn(&[&str]) -> Result<String>,
) -> Result<Entry> {
    ensure!(
        selected.is_none_or(valid_entry_file),
        "Invalid Ubuntu desktop entry."
    );
    desktop_inventory(package, selected, exec)?
        .entries
        .into_iter()
        .next()
        .with_context(|| match selected {
            Some(file) => format!(
                "{} no longer provides the launcher {file} in Ubuntu.",
                package.name
            ),
            None => format!("{} has no application launcher in Ubuntu.", package.name),
        })
}

fn parse_desktop_entry(
    text: &str,
    filename: &str,
    fallback: &str,
) -> Option<(Option<Entry>, Option<LinkHandler>)> {
    const GROUP: &str = "Desktop Entry";
    let file = KeyFile::new();
    file.load_from_data(text, KeyFileFlags::KEEP_TRANSLATIONS)
        .ok()?;
    if file.string(GROUP, "Type").ok()? != "Application" {
        return None;
    }
    let flag = |key| Some(file.has_key(GROUP, key).ok()? && file.boolean(GROUP, key).ok()?);
    if flag("Hidden")? {
        return None;
    }
    let terminal = flag("Terminal")?;
    if terminal && (flag("DBusActivatable")? || file.string(GROUP, "Exec").ok()?.is_empty()) {
        // A terminal entry must have an executable GIO can start in a PTY.
        return None;
    }
    let no_display = flag("NoDisplay")?;
    let name = [
        file.locale_string(GROUP, "Name", None),
        file.string(GROUP, "Name"),
    ]
    .into_iter()
    .flatten()
    .find_map(|name| {
        let name = name.trim();
        (!name.is_empty() && !name.chars().any(char::is_control)).then(|| name.to_owned())
    })
    .unwrap_or_else(|| fallback.to_owned());
    let schemes = link_schemes(&file);
    let link = (!terminal && !schemes.is_empty()).then(|| LinkHandler {
        entry: filename.to_owned(),
        name: name.clone(),
        schemes,
    });
    let menu = (!no_display).then(|| Entry {
        file: filename.to_owned(),
        name,
        metadata: MenuMetadata::parse(&file),
        from_dependency: false,
        documents: document_support(&file),
        terminal,
        actions: desktop_actions(&file),
        icon_reference: file.string(GROUP, "Icon").ok().map(|icon| icon.to_string()),
        icon: None,
    });
    Some((menu, link))
}

pub(crate) fn parse_packages(stdout: &str, release: Release) -> Result<Vec<Package>> {
    parse_package_states(stdout, release, |status| status == "installed")
}

fn package_may_be_present(status: &str) -> bool {
    !matches!(status, "not-installed" | "config-files")
}

fn package_has_unpacked_payload(status: &str) -> bool {
    matches!(
        status,
        "unpacked" | "half-configured" | "triggers-awaited" | "triggers-pending"
    )
}

fn parse_package_states(
    stdout: &str,
    release: Release,
    include: impl Fn(&str) -> bool,
) -> Result<Vec<Package>> {
    let mut packages = Vec::new();
    for line in stdout.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let &[status, name, version, architecture] = fields.as_slice() else {
            anyhow::bail!("Ubuntu returned an invalid package status record.");
        };
        if include(status) {
            ensure!(
                valid_package_name(name),
                "Ubuntu returned an invalid package name."
            );
            deb::validate_version(version)?;
            packages.push(Package {
                name: name.to_owned(),
                version: version.to_owned(),
                architecture: architecture.to_owned(),
                release,
                launchable: false,
                menu_entries: Vec::new(),
                link_handlers: Vec::new(),
                graphics_ready: false,
                publisher: None,
                publisher_verified: false,
            });
        }
    }
    Ok(packages)
}

impl Drop for Guest {
    fn drop(&mut self) {
        if self.stop_on_drop {
            self.stop();
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn send_application_link(command: &mut Command, link: &AppLink, desktop: &str) -> Result<()> {
    // Keep link data out of argv and application diagnostics.
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Start the {desktop} link handler"))?;
    let sent = (|| -> Result<()> {
        let mut stdin = child
            .stdin
            .take()
            .context("Open input for the link handler")?;
        stdin.write_all(link.as_str().as_bytes())?;
        stdin.write_all(b"\n")?;
        Ok(())
    })();
    let status = child
        .wait()
        .with_context(|| format!("Wait for the {desktop} link handler"))?;
    sent.with_context(|| format!("Send the link to the {desktop} application"))?;
    ensure!(
        status.code() != Some(124),
        "The {desktop} application did not respond to the link in time."
    );
    ensure!(
        status.success(),
        "The {desktop} application could not open the link."
    );
    Ok(())
}

fn saved_container_id(record: &Path) -> Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(record)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Read the Ubuntu container identifier"),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 256,
        "Invalid saved Ubuntu container identifier file."
    );
    let mut value = String::new();
    file.take(257).read_to_string(&mut value)?;
    let id = value.trim();
    ensure!(
        value.len() <= 256 && valid_id(id),
        "Invalid saved Ubuntu container identifier."
    );
    Ok(Some(id.to_owned()))
}

fn podman() -> Command {
    let mut command = Command::new(PODMAN);
    // Podman's nomap root mount must stay reachable by the mapped guest IDs.
    command
        .arg("--remote=false")
        .env_remove("CONTAINER_HOST")
        .env_remove("CONTAINER_CONNECTION")
        .env_remove("TMPDIR");
    command
}

fn podman_image_work(directory: &Path) -> Command {
    // Bulk image operations use an owned storage directory. Container startup
    // still uses Podman's ordinary runtime paths for the mapped guest IDs.
    let mut command = podman();
    command.env("TMPDIR", directory);
    command
}

pub(crate) fn runtime_available() -> bool {
    Path::new(PODMAN).is_file()
}

fn prepare_podman(progress: &impl Fn(&str)) -> Result<()> {
    if !runtime_available() {
        progress("Installing Podman and its dependencies from Arch’s repositories.");
        Pacman::desktop(None)?.mutate_desktop(&[
            "-S".as_ref(),
            "--needed".as_ref(),
            "--".as_ref(),
            "extra/podman".as_ref(),
        ])?;
    }
    Ok(())
}

fn require_cgroup_v2() -> Result<()> {
    let version = runtime::run_setup(
        podman().args(["info", "--format", "{{.Host.CgroupsVersion}}"]),
        "Check Podman’s cgroup support",
    )?;
    ensure!(
        version.trim() == "v2",
        "Ubuntu system services require rootless Podman with cgroup v2."
    );
    Ok(())
}

fn run(command: &mut Command, context: &str) -> Result<String> {
    let output = checked_output(command, context)?;
    ensure!(!output.truncated, "{context} exceeded its output limit.");
    String::from_utf8(output.bytes).with_context(|| format!("{context} returned invalid text"))
}

fn checked_output(command: &mut Command, context: &str) -> Result<OutputTail> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| context.to_owned())?;
    let stdout = child.stdout.take().context("Read Podman output")?;
    let stderr = child.stderr.take().context("Read Podman errors")?;
    let (status, stdout, stderr) = std::thread::scope(|scope| -> Result<_> {
        let errors = scope.spawn(move || read_output_tail(stderr));
        let stdout = read_output_tail(stdout);
        let status = child.wait()?;
        let stderr = errors
            .join()
            .map_err(|_| anyhow::anyhow!("Podman output reader stopped"))??;
        Ok((status, stdout?, stderr))
    })?;
    let tail = |bytes: &[u8]| {
        String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(3_000)..])
            .trim()
            .to_owned()
    };
    if !status.success() {
        return Err(CommandFailure {
            operation: context.to_owned(),
            status,
            stdout: tail(&stdout.bytes),
            stderr: tail(&stderr.bytes),
        }
        .into());
    }
    Ok(stdout)
}

#[derive(Debug)]
struct CommandFailure {
    operation: String,
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} failed ({})\n{}\n{}",
            self.operation, self.status, self.stdout, self.stderr
        )
    }
}

impl std::error::Error for CommandFailure {}

struct OutputTail {
    bytes: Vec<u8>,
    truncated: bool,
}

fn read_output_tail(mut source: impl Read) -> io::Result<OutputTail> {
    let mut tail = VecDeque::new();
    let mut truncated = false;
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let discard = (tail.len() + count).saturating_sub(OUTPUT_LIMIT);
        truncated |= discard > 0;
        tail.drain(..discard);
        tail.extend(&buffer[..count]);
    }
    Ok(OutputTail {
        bytes: tail.into(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn reports_only_configured_dpkg_packages() {
        let records = "config-files\tremoved-app\t1.0\tall\n\
                       unpacked\tincomplete-app\t2.0\tamd64\n\
                       installed\tready-app\t1:2.0-1ubuntu1\tamd64\n";
        assert_eq!(
            parse_packages(records, Release::Noble).unwrap(),
            vec![Package {
                name: "ready-app".into(),
                version: "1:2.0-1ubuntu1".into(),
                architecture: "amd64".into(),
                release: Release::Noble,
                launchable: false,
                menu_entries: Vec::new(),
                link_handlers: Vec::new(),
                graphics_ready: false,
                publisher: None,
                publisher_verified: false,
            }]
        );
        assert!(parse_packages("installed\t--force-all\t1.0\tamd64\n", Release::Noble).is_err());
        assert!(parse_packages("installed\tmissing-fields\n", Release::Noble).is_err());
    }

    #[test]
    fn arch_shortcut_checks_the_package_slot_and_desktop_entry() -> Result<()> {
        let target = crate::ubuntu_menu::Target {
            release: Release::Noble,
            package: "test-editor".into(),
            architecture: "all".into(),
            entry: "editor.desktop".into(),
            mode: SessionPreference::Automatic,
        };
        let status = "installed\ttest-editor\t1.0-1\tall\n";
        let desktop = "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor %f\nMimeType=text/plain;\n";
        let (package, entry, opener) =
            parse_arch_shortcut(&format!("{status}1\n{desktop}"), &target)?;
        assert_eq!(package.version, "1.0-1");
        assert!(opener);
        let entry = entry.context("Read the direct editor shortcut")?;
        require_document_support(&entry, 1, 0)?;
        assert!(require_document_support(&entry, 2, 0).is_err());
        assert!(require_document_support(&entry, 1, 1).is_err());
        let (_, entry, opener) = parse_arch_shortcut(&format!("{status}0\n"), &target)?;
        assert!(entry.is_none());
        assert!(!opener);
        assert!(parse_arch_shortcut("unpacked\ttest-editor\t1.0-1\tall\n1\n", &target).is_err());
        assert!(parse_arch_shortcut("installed\ttest-editor\t1.0-1\tamd64\n1\n", &target).is_err());
        Ok(())
    }

    #[test]
    fn retains_incomplete_package_identities_during_removal_recovery() -> Result<()> {
        let records = "config-files\tremoved-app\t1.0\tall\n\
                       half-installed\tdamaged-app\t2.0\tamd64\n\
                       unpacked\tincomplete-app\t2.0\ti386\n\
                       triggers-pending\twaiting-app\t2.0\tall\n\
                       not-installed\tpurged-app\t\t\n";
        let present = parse_package_states(records, Release::Noble, package_may_be_present)?;
        let identities = present
            .iter()
            .map(|package| (package.name.as_str(), package.architecture.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            identities,
            [
                ("damaged-app", "amd64"),
                ("incomplete-app", "i386"),
                ("waiting-app", "all"),
            ]
        );
        Ok(())
    }

    #[test]
    fn reads_legacy_empty_recovery_marker_and_exact_removal_review() -> Result<()> {
        assert!(decode_configuration_record(b"")?.removals.is_empty());
        let packages = [
            Removal {
                name: "removed-app".into(),
                architecture: "amd64".into(),
                version: "1:2.0-1ubuntu1".into(),
            },
            Removal {
                name: "removed-app".into(),
                architecture: "i386".into(),
                version: "1:2.0-1ubuntu1".into(),
            },
        ];
        assert_eq!(
            decode_configuration_record(&serde_json::to_vec(&packages)?)?.removals,
            packages
        );
        let duplicate = [&packages[0], &packages[0]];
        assert!(decode_configuration_record(&serde_json::to_vec(&duplicate)?).is_err());
        assert!(
            decode_configuration_record(
                br#"[{"name":"../invalid","architecture":"all","version":"1.0"}]"#
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn recovers_observed_new_and_upgraded_archives_and_exact_same_version_bytes() -> Result<()> {
        let unpacked = parse_package_states(
            "unpacked\tfirst-app\t1.0\tall\n\
             half-configured\tupgraded-app\t2.0\ti386\n\
             triggers-pending\treinstalled-app\t3.0\tamd64\n\
             half-installed\thalf-installed-app\t1.0\tall\n",
            Release::Noble,
            package_has_unpacked_payload,
        )?;
        let configured = parse_packages(
            "installed\tcommitted-app\t2.0\tall\ninstalled\thalf-installed-app\t1.0\ti386\n",
            Release::Noble,
        )?;
        let incomplete = parse_package_states(
            "half-installed\thalf-installed-app\t1.0\tall\n",
            Release::Noble,
            |status| status == "half-installed",
        )?;
        let record = ConfigurationRecord {
            archives: unpacked
                .iter()
                .chain(configured.iter().take(1))
                .chain(&incomplete)
                .map(|package| recovery_archives::Archive::new(package, 32, "a".repeat(64)))
                .collect(),
            archive_baselines: [
                ("first-app", "all", None),
                ("upgraded-app", "i386", Some("1.0")),
                ("reinstalled-app", "amd64", Some("3.0")),
                ("committed-app", "all", Some("1.0")),
                ("half-installed-app", "all", None),
            ]
            .into_iter()
            .map(|(name, architecture, previous_version)| ArchiveBaseline {
                name: name.into(),
                architecture: architecture.into(),
                previous_version: previous_version.map(str::to_owned),
            })
            .collect(),
            ..ConfigurationRecord::default()
        };
        let record = decode_configuration_record(&serde_json::to_vec(&record)?)?;
        let (observed, ambiguous) = record.recovery_archives(
            &configured,
            &unpacked,
            std::slice::from_ref(&record.archives[2]),
            &[],
        );
        assert_eq!(observed, record.archives[..4]);
        assert!(ambiguous.is_empty());
        Ok(())
    }

    #[test]
    fn recovery_keeps_unrun_same_version_archive_and_drops_ambiguous_partial_receipt() -> Result<()>
    {
        let configured = parse_packages("installed\tsame-version-app\t1.0\tall\n", Release::Noble)?;
        let saved = recovery_archives::Archive::new(&configured[0], 42, "a".repeat(64));
        let pending = recovery_archives::Archive::new(&configured[0], 68, "e".repeat(64));
        let mut record = ConfigurationRecord {
            archives: vec![pending],
            archive_baselines: vec![ArchiveBaseline {
                name: saved.name.clone(),
                architecture: saved.architecture.clone(),
                previous_version: Some(saved.version.clone()),
            }],
            ..ConfigurationRecord::default()
        };
        let saved = std::slice::from_ref(&saved);
        let (observed, ambiguous) = record.recovery_archives(&configured, &[], saved, &[]);
        assert!(observed.is_empty() && ambiguous.is_empty());
        let (observed, ambiguous) = record.recovery_archives(&[], &configured, saved, &[]);
        assert!(observed.is_empty());
        assert_eq!(ambiguous.len(), 1);
        assert_eq!(ambiguous[0].name, "same-version-app");
        // An old receipt can lag a previous update and cannot stand in for a baseline.
        record.archive_baselines.clear();
        let mut stale = saved[0].clone();
        stale.version = "0.9".into();
        let (observed, ambiguous) = record.recovery_archives(&configured, &[], &[stale], &[]);
        assert!(observed.is_empty() && ambiguous.is_empty());
        Ok(())
    }

    #[test]
    fn replay_proof_requires_same_version_upgrade_then_exact_unpack_and_digest() -> Result<()> {
        let configured = parse_packages("installed\treplayed-app\t1.0-1\ti386\n", Release::Noble)?;
        let checked = recovery_archives::Archive::new(&configured[0], 42, "a".repeat(64));
        let upgrade = "2026-12-07 00:00:00 upgrade replayed-app:i386 1.0-1 1.0-1\n";
        let unpack = "2026-12-07 00:00:01 status unpacked replayed-app:i386 1.0-1\n";
        for log in [
            String::new(),
            upgrade.to_owned(),
            format!("{unpack}{upgrade}"),
            format!("{upgrade}{}", unpack.trim_end()),
            format!("{upgrade}{}", unpack.replace(":i386", ":amd64")),
            format!("{upgrade}{}", unpack.replace("1.0-1", "1.0-2")),
        ] {
            assert!(!replay_unpacked(&log, &checked), "{log}");
        }
        assert!(replay_unpacked(&format!("{upgrade}{unpack}"), &checked));

        let mut changed = checked.clone();
        changed.digest = "b".repeat(64);
        let record = ConfigurationRecord {
            archives: vec![changed],
            ..ConfigurationRecord::default()
        };
        let (observed, _) = record.recovery_archives(&configured, &[], &[], &[checked]);
        assert!(
            observed.is_empty(),
            "An older replay cannot prove a new archive digest"
        );
        Ok(())
    }

    #[test]
    fn validates_the_saved_configuration_service_and_guest_paths() -> Result<()> {
        let legacy = decode_configuration_record(br#"{"removals":[],"archives":[]}"#)?;
        assert!(legacy.session.is_none());
        let mut record = serde_json::json!({
            "removals": [],
            "archives": [],
            "session": {
                "container": "a".repeat(64),
                "boot_id": "9ef91f3c-7f47-4b42-abd7-dafc075191d0",
                "directory": "/tmp/arch-deb-config.abcd1234",
                "display": "/tmp/arch-deb-display.5678xXYZ",
                "staging": "/var/tmp/arch-deb.AbcDEF01"
            }
        });
        let decoded = decode_configuration_record(&serde_json::to_vec(&record)?)?;
        assert_eq!(
            decoded.session.unwrap().unit()?,
            "arch-deb-config-abcd1234.service"
        );
        record["session"]["staging"] = serde_json::json!("/var/tmp/arch-deb.../../var/lib/dpkg");
        assert!(decode_configuration_record(&serde_json::to_vec(&record)?).is_err());
        Ok(())
    }

    #[test]
    fn desktop_activation_uses_only_visible_application_entries() {
        let desktop_name = |text: &str| {
            parse_desktop_entry(text, "application.desktop", "fallback")
                .and_then(|(entry, _)| entry.map(|entry| entry.name))
        };
        assert_eq!(
            desktop_name(
                "[Desktop Entry]\nType=Application\nName=Two\\sWords\nExec=app\n\
                 [Desktop Action Hidden]\nHidden=true\nName=Action Name\n"
            ),
            Some("Two Words".to_owned())
        );
        assert_eq!(
            desktop_name("[Desktop Entry]\nType=Application\nName=one\\ntwo\n"),
            Some("fallback".to_owned())
        );
        for flag in ["Hidden", "NoDisplay"] {
            let text = format!(
                "[Desktop Entry]\nType=Application\nTerminal=true\nExec=app\n{flag}=true\n"
            );
            assert_eq!(desktop_name(&text), None);
        }
        for unsupported in [
            "Terminal=true\n",
            "Terminal=true\nExec=app\nDBusActivatable=true\n",
        ] {
            let text = format!("[Desktop Entry]\nType=Application\n{unsupported}");
            assert_eq!(desktop_name(&text), None);
        }
        assert_eq!(desktop_name("[Desktop Entry]\nType=Link\n"), None);
    }

    #[test]
    fn menus_find_owned_desktop_files_and_revalidate_selected_entries() -> Result<()> {
        let package = parse_packages("installed\tapp-suite\t1.0\tamd64\n", Release::Noble)?
            .pop()
            .unwrap();
        let exec = |args: &[&str]| {
            match args {
            [
                "/usr/bin/env",
                "LC_ALL=C",
                "LANGUAGE=C",
                "/usr/bin/dpkg-query",
                "--listfiles",
                "--",
                "app-suite:amd64",
            ] => Ok("/usr/share/applications/org.example.Writer.desktop\n\
                 /usr/local/share/applications/unknown.desktop\n\
                 /usr/share/applications/../unknown.desktop\n\
                 /usr/share/applications/app-suite.desktop\n\
                 /usr/share/applications/diverted.desktop\n\
                 diverted by replacement-app to: /usr/share/applications/diverted.desktop.distrib\n\
                 /usr/share/applications/app-suite-handler.desktop\n\
                 /usr/share/applications/app-suite-terminal.desktop\n\
                 /usr/share/applications/hidden.desktop\n\
                 /usr/share/applications/gone.desktop\n\
                 /usr/share/icons/hicolor/128x128/apps/org.example.Writer.png\n\
                 /usr/share/icons/hicolor/scalable/apps/org.example.Writer.svg\n\
                 /usr/share/pixmaps/diverted.png\n\
                 diverted by replacement-app to: /usr/share/pixmaps/diverted.png.distrib\n\
                 /usr/share/applications/org.example.Writer.desktop\n"
                .to_owned()),
            [
                "/bin/sh",
                "-c",
                READ_GUEST_FILE,
                "arch-deb-desktop-entry",
                _,
                path,
            ] => match *path {
                "/usr/share/applications/gone.desktop" => Ok(String::new()),
                "/usr/share/applications/app-suite.desktop" => {
                    Ok("[Desktop Entry]\nType=Application\nExec=app-suite %f\nMimeType=text/plain;\n".to_owned())
                }
                "/usr/share/applications/org.example.Writer.desktop" => {
                    Ok("[Desktop Entry]\nType=Application\nName=Writer\nIcon=org.example.Writer\nExec=writer %F\nMimeType=text/plain;\nActions=new-window;\n\n[Desktop Action new-window]\nName=New Window\nExec=writer --new-window\n".to_owned())
                }
                "/usr/share/applications/app-suite-handler.desktop" => {
                    Ok("[Desktop Entry]\nType=Application\nName=App Suite Link\nNoDisplay=true\nExec=app-suite %u\nMimeType=x-scheme-handler/fixture-app;\n".to_owned())
                }
                "/usr/share/applications/app-suite-terminal.desktop" => {
                    Ok("[Desktop Entry]\nType=Application\nName=App Suite Terminal\nTerminal=true\nExec=app-suite %f\nMimeType=text/plain;x-scheme-handler/fixture-app;\n".to_owned())
                }
                "/usr/share/applications/hidden.desktop" => {
                    Ok("[Desktop Entry]\nType=Application\nHidden=true\nExec=hidden %u\nMimeType=x-scheme-handler/fixture-app;\n".to_owned())
                }
                _ => panic!("Unexpected desktop file {path}"),
            },
            _ => panic!("Unexpected guest command {args:?}"),
        }
        };
        let inventory = desktop_inventory(&package, None, exec)?;
        assert_eq!(
            inventory.owned_icons,
            BTreeSet::from([
                "/usr/share/icons/hicolor/128x128/apps/org.example.Writer.png".into(),
                "/usr/share/icons/hicolor/scalable/apps/org.example.Writer.svg".into(),
            ]),
        );
        assert_eq!(
            inventory.entries,
            [
                Entry {
                    file: "app-suite.desktop".into(),
                    name: "app-suite".into(),
                    metadata: MenuMetadata::default(),
                    from_dependency: false,
                    terminal: false,
                    actions: Vec::new(),
                    icon_reference: None,
                    icon: None,
                    documents: Some(crate::ubuntu_menu::DocumentSupport {
                        mime_types: vec!["text/plain".into()],
                        multiple: false,
                    }),
                },
                Entry {
                    file: "org.example.Writer.desktop".into(),
                    name: "Writer".into(),
                    metadata: MenuMetadata::default(),
                    from_dependency: false,
                    terminal: false,
                    icon_reference: Some("org.example.Writer".into()),
                    icon: None,
                    actions: vec![crate::ubuntu_menu::MenuAction {
                        id: "new-window".into(),
                        name: "New Window".into(),
                    }],
                    documents: Some(crate::ubuntu_menu::DocumentSupport {
                        mime_types: vec!["text/plain".into()],
                        multiple: true,
                    }),
                },
                Entry {
                    file: "app-suite-terminal.desktop".into(),
                    name: "App Suite Terminal".into(),
                    metadata: MenuMetadata::default(),
                    from_dependency: false,
                    terminal: true,
                    actions: Vec::new(),
                    icon_reference: None,
                    icon: None,
                    documents: Some(crate::ubuntu_menu::DocumentSupport {
                        mime_types: vec!["text/plain".into()],
                        multiple: false,
                    }),
                },
            ]
        );
        assert_eq!(
            selected_desktop_entry(&package, None, exec)?.file,
            "app-suite.desktop"
        );
        assert_eq!(
            selected_desktop_entry(&package, Some("org.example.Writer.desktop"), exec)?.file,
            "org.example.Writer.desktop"
        );
        assert_eq!(
            selected_file_entry(&package, "org.example.Writer.desktop", 33, 0, exec)?.file,
            "org.example.Writer.desktop"
        );
        assert!(selected_file_entry(&package, "app-suite.desktop", 1, 0, exec).is_ok());
        assert!(selected_file_entry(&package, "app-suite.desktop", 2, 0, exec).is_err());
        assert!(selected_file_entry(&package, "app-suite.desktop", 0, 0, exec).is_err());
        assert!(selected_file_entry(&package, "app-suite.desktop", 1, 1, exec).is_err());
        assert!(selected_file_entry(&package, "app-suite-terminal.desktop", 1, 0, exec)?.terminal);
        assert_eq!(
            desktop_inventory(&package, None, exec)?.links,
            [LinkHandler {
                entry: "app-suite-handler.desktop".into(),
                name: "App Suite Link".into(),
                schemes: vec!["fixture-app".into()],
            }]
        );
        let link = AppLink::parse("fixture-app://window/open?section=one%20two")?;
        assert_eq!(
            selected_link_entry(&package, "app-suite-handler.desktop", &link, exec)?,
            "/usr/share/applications/app-suite-handler.desktop"
        );
        for entry in [
            "hidden.desktop",
            "diverted.desktop",
            "app-suite.desktop",
            "app-suite-terminal.desktop",
            "unowned.desktop",
        ] {
            assert!(selected_link_entry(&package, entry, &link, exec).is_err());
        }
        let other = AppLink::parse("unrelated-app://window/open")?;
        assert!(selected_link_entry(&package, "app-suite-handler.desktop", &other, exec).is_err());
        assert!(selected_file_entry(&package, "hidden.desktop", 1, 0, exec).is_err());
        for file in [
            "hidden.desktop",
            "gone.desktop",
            "diverted.desktop",
            "unowned.desktop",
            "../unknown.desktop",
        ] {
            assert!(selected_desktop_entry(&package, Some(file), exec).is_err());
        }
        let changed_entry = |args: &[&str]| {
            if args.last() == Some(&"/usr/share/applications/org.example.Writer.desktop") {
                return Ok(
                    "[Desktop Entry]\nType=Application\nExec=writer\nMimeType=text/plain;\n"
                        .to_owned(),
                );
            }
            exec(args)
        };
        assert!(
            selected_file_entry(&package, "org.example.Writer.desktop", 1, 0, changed_entry)
                .is_err()
        );
        let read_failure = |args: &[&str]| {
            if args.last() == Some(&"/usr/share/applications/org.example.Writer.desktop") {
                anyhow::bail!("guest transport error");
            }
            exec(args)
        };
        let error = desktop_inventory(&package, None, read_failure).unwrap_err();
        assert!(format!("{error:#}").contains("guest transport error"));
        Ok(())
    }

    #[test]
    fn desktop_launchers_follow_the_suite_installed_dependencies() -> Result<()> {
        let packages = concat!(
            "installed\toffice-suite\t2:3.0-1\tall\n",
            "installed\toffice-writer\t2:3.0-1\tamd64\n",
            "installed\toffice-calc\t2:3.0-1\tamd64\n",
            "installed\tunrelated-editor\t1.0\tamd64\n",
        );
        let architecture = Architecture::native()?.as_str();
        let packages = packages.replace("amd64", architecture);
        let suite = parse_packages(&packages, Release::Noble)?.remove(0);
        let writer = format!("office-writer:{architecture}");
        let calc = format!("office-calc:{architecture}");
        let exec = |args: &[&str]| match args {
            ["/usr/bin/dpkg-query", "--show", "--showformat", DPKG_FORMAT] => Ok(packages.clone()),
            [
                "/usr/bin/env",
                _,
                _,
                "/usr/bin/apt-cache",
                ..,
                "depends",
                "office-suite:all=2:3.0-1",
            ] => Ok(
                "office-suite\n  Depends: office-writer (= 2:3.0-1)\n  Depends: office-calc\n"
                    .to_owned(),
            ),
            [
                "/usr/bin/env",
                _,
                _,
                "/usr/bin/dpkg-query",
                "--listfiles",
                "--",
                "office-suite",
            ] => Ok("/usr/share/doc/office-suite/copyright\n".to_owned()),
            [
                "/usr/bin/env",
                _,
                _,
                "/usr/bin/dpkg-query",
                "--listfiles",
                "--",
                first,
                second,
            ] if *first == writer && *second == calc => Ok(concat!(
                "/usr/share/applications/office-writer.desktop\n",
                "/usr/share/applications/office-calc.desktop\n",
            )
            .to_owned()),
            [
                "/bin/sh",
                "-c",
                READ_GUEST_FILE,
                "arch-deb-desktop-entry",
                _,
                path,
            ] => {
                let name = match *path {
                    "/usr/share/applications/office-writer.desktop" => "Writer",
                    "/usr/share/applications/office-calc.desktop" => "Calc",
                    _ => panic!("Unexpected desktop path {path}"),
                };
                Ok(format!(
                    "[Desktop Entry]\nType=Application\nName={name}\nExec=office %f\nMimeType=text/plain;\n"
                ))
            }
            _ => panic!("Unexpected guest command {args:?}"),
        };

        let inventory = desktop_inventory(&suite, None, exec)?;
        assert_eq!(inventory.entries.len(), 2);
        assert!(inventory.entries.iter().all(|entry| entry.from_dependency));
        assert_eq!(
            selected_file_entry(&suite, "office-calc.desktop", 1, 0, exec)?.name,
            "Calc"
        );
        assert!(selected_desktop_entry(&suite, Some("unrelated-editor.desktop"), exec).is_err());
        Ok(())
    }

    #[test]
    fn core_graphics_and_audio_packages_have_independent_readiness() -> Result<()> {
        // Jammy ships the daemon and its activation utility in the dbus provider.
        let records = GRAPHICS_PACKAGES
            .iter()
            .map(|name| if *name == "dbus-daemon" { "dbus" } else { name })
            .map(|name| format!("installed\t{name}\t1.0\tamd64\n"))
            .collect::<String>();
        let mut packages = parse_packages(&records, Release::Jammy)?;
        assert!(graphics_installed(&packages));
        assert!(!audio_installed(&packages));
        assert!(!configuration_display_ready(&packages));
        let records = CONFIGURATION_PACKAGES
            .iter()
            .map(|name| format!("installed\t{name}\t1.0\tamd64\n"))
            .collect::<String>();
        packages.extend(parse_packages(&records, Release::Jammy)?);
        assert!(configuration_display_ready(&packages));
        assert!(!audio_installed(&packages));
        let records = ubuntu_audio::PACKAGES
            .iter()
            .map(|name| format!("installed\t{name}\t1.0\tamd64\n"))
            .collect::<String>();
        packages.extend(parse_packages(&records, Release::Jammy)?);
        assert!(!launch_graphics_ready(&packages));
        let native = Architecture::native()?.as_str();
        let records = format!("installed\t{}\t1.0\t{native}\n", desktop_action::PACKAGE);
        packages.extend(parse_packages(&records, Release::Jammy)?);
        assert!(!launch_graphics_ready(&packages));
        let records = format!("installed\t{KEYRING_PACKAGE}\t1.0\t{native}\n");
        packages.extend(parse_packages(&records, Release::Jammy)?);
        assert!(!launch_graphics_ready(&packages));
        let records = DESKTOP_PORTAL_PACKAGES
            .iter()
            .map(|name| format!("installed\t{name}\t1.0\t{native}\n"))
            .collect::<String>();
        packages.extend(parse_packages(&records, Release::Jammy)?);
        assert!(launch_graphics_ready(&packages));
        Ok(())
    }

    #[test]
    fn published_app_display_is_scoped_until_the_viewer_worker_finishes() -> Result<()> {
        let work = tempdir()?;
        let directory = work.path().join("workspace");
        let other = work.path().join("other-workspace");
        let display = Arc::new(AppDisplay {
            guest_id: "container".into(),
            endpoint: DisplayEndpoint {
                directory: "/tmp/arch-deb-display.testcase".into(),
                mode: SessionKind::Wayland,
                browser: false,
                printing: false,
            },
            audio: true,
            sharing: WindowSharing::default(),
            closing: AtomicBool::new(false),
            host_launches: AtomicUsize::new(0),
            code_update: None,
            code_runtimes: vscode_source::RuntimeViews::default(),
            crontab: Mutex::new(None),
        });

        let publication = PublishedDisplay::new(&directory, display.clone());
        assert!(app_display(&other).is_none());
        let active = app_display(&directory).context("Find the published session")?;
        assert!(Arc::ptr_eq(&active, &display));
        let standard = Some(WindowSharing::default());
        assert_eq!(
            active.reuse_mode(Release::Noble, SessionPreference::Automatic, standard)?,
            SessionKind::Wayland
        );
        assert_eq!(
            active.reuse_mode(Release::Noble, SessionPreference::Wayland, standard)?,
            SessionKind::Wayland
        );
        assert!(
            active
                .reuse_mode(Release::Noble, SessionPreference::X11, standard)
                .unwrap_err()
                .to_string()
                .contains("Close them before launching with private X11.")
        );
        assert!(!active.is_closing());
        display.closing.store(true, Ordering::Release);
        assert!(active.is_closing());
        assert!(app_display(&directory).is_some());
        drop(publication);
        assert!(app_display(&directory).is_none());
        Ok(())
    }

    #[test]
    fn automatic_window_reuse_still_checks_requested_sharing() -> Result<()> {
        let display = AppDisplay {
            guest_id: "container".into(),
            endpoint: DisplayEndpoint {
                directory: "/tmp/arch-deb-display.testcase".into(),
                mode: SessionKind::X11,
                browser: false,
                printing: false,
            },
            audio: true,
            sharing: WindowSharing {
                microphone: true,
                ..WindowSharing::default()
            },
            closing: AtomicBool::new(false),
            host_launches: AtomicUsize::new(0),
            code_update: None,
            code_runtimes: vscode_source::RuntimeViews::default(),
            crontab: Mutex::new(None),
        };
        assert!(
            display
                .reuse_mode(
                    Release::Noble,
                    SessionPreference::Automatic,
                    Some(WindowSharing::default()),
                )
                .unwrap_err()
                .to_string()
                .contains("Close the Ubuntu window with microphone access")
        );
        assert_eq!(
            display.reuse_mode(Release::Noble, SessionPreference::Automatic, None)?,
            SessionKind::X11
        );
        Ok(())
    }

    #[test]
    fn wayland_app_and_activation_commands_remove_x_environment() {
        let guest = Guest {
            id: "container".into(),
            release: Release::Noble,
            systemd: false,
            stop_on_drop: false,
        };
        let mut endpoint = DisplayEndpoint {
            directory: "/tmp/arch-deb-display.testing1".into(),
            mode: SessionKind::Wayland,
            browser: false,
            printing: false,
        };
        for detached in [false, true] {
            let command = guest.application_command(&endpoint, detached, false);
            let mut args = command.get_args();
            let overlay = args.find(|arg| *arg == "/usr/bin/env");
            assert!(overlay.is_some());
            assert!(args.eq([
                "--unset=DISPLAY",
                "--unset=XAUTHORITY",
                "--unset=WAYLAND_SOCKET",
                "WAYLAND_DISPLAY=archdeb-wayland",
                "XDG_SESSION_TYPE=wayland",
            ]));
        }
        endpoint.mode = SessionKind::HostWayland;
        let native = guest.application_command(&endpoint, false, false);
        let native: Vec<_> = native
            .get_args()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        assert!(native.iter().any(|value| value == "--unset=DISPLAY"));
        assert!(native.iter().any(|value| value == "--unset=XAUTHORITY"));
        assert!(
            native
                .iter()
                .any(|value| value == "XDG_SESSION_TYPE=wayland")
        );
        assert!(native.iter().any(|value| {
            value == &format!("WAYLAND_DISPLAY={}", crate::ubuntu_host_wayland::SOCKET)
        }));

        endpoint.mode = SessionKind::X11;
        assert!(
            !guest
                .application_command(&endpoint, false, false)
                .get_args()
                .any(|arg| arg == "--unset=DISPLAY")
        );
    }

    #[test]
    fn browser_fallback_is_only_in_enabled_application_environments() {
        let guest = Guest {
            id: "container".into(),
            release: Release::Noble,
            systemd: false,
            stop_on_drop: false,
        };
        let mut endpoint = DisplayEndpoint {
            directory: "/tmp/arch-deb-display.testing1".into(),
            mode: SessionKind::X11,
            browser: false,
            printing: false,
        };
        let option =
            "XDG_DATA_DIRS=/usr/local/share:/usr/share:/tmp/arch-deb-display.testing1/web-share";
        assert!(
            !guest
                .application_command(&endpoint, false, false)
                .get_args()
                .any(|arg| arg == option)
        );
        endpoint.browser = true;
        for mode in [SessionKind::X11, SessionKind::Wayland] {
            endpoint.mode = mode;
            let command = guest.application_command(&endpoint, false, false);
            let mut overlay = command.get_args().skip_while(|arg| *arg != "/usr/bin/env");
            assert!(overlay.next().is_some());
            assert_eq!(overlay.last(), Some(std::ffi::OsStr::new(option)));
        }
    }

    #[test]
    fn print_socket_is_only_exported_in_its_enabled_session() {
        let guest = Guest {
            id: "container".into(),
            release: Release::Noble,
            systemd: false,
            stop_on_drop: false,
        };
        let mut endpoint = DisplayEndpoint {
            directory: "/tmp/arch-deb-display.testing1".into(),
            mode: SessionKind::X11,
            browser: false,
            printing: false,
        };
        let socket = "CUPS_SERVER=/tmp/arch-deb-display.testing1/print.sock";
        for mode in [SessionKind::X11, SessionKind::Wayland] {
            endpoint.mode = mode;
            for printing in [false, true] {
                endpoint.printing = printing;
                let command = guest.application_command(&endpoint, false, false);
                assert_eq!(command.get_args().any(|arg| arg == socket), printing);
                if printing {
                    assert!(command.get_args().any(|arg| arg == "/usr/bin/env"));
                }
            }
        }
        assert!(
            !guest
                .user_command(false)
                .get_args()
                .any(|arg| arg == socket)
        );
    }

    #[test]
    fn wayland_supervisor_stops_its_child_when_input_closes() -> Result<()> {
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                DISPLAY_SUPERVISOR,
                "arch-deb-wayland-supervisor",
                "/usr/bin/sleep",
                "30",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut compositor = GuestDisplayProcess { child };
        drop(compositor.child.stdin.take());
        let expires = Instant::now() + Duration::from_secs(2);
        while compositor.child.try_wait()?.is_none() {
            ensure!(
                Instant::now() < expires,
                "The compositor did not stop after input closed."
            );
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    #[test]
    fn preserves_native_tracking_keys_and_distinguishes_secondary_architectures() -> Result<()> {
        let packages = parse_packages(
            "installed\tprobe\t1.0\tamd64\ninstalled\tprobe\t1.0\ti386\n",
            Release::Noble,
        )?;
        assert_eq!(packages[0].tracking_key(), "probe");
        assert_eq!(packages[1].tracking_key(), "probe:i386");
        assert!(supported_package_architecture(Architecture::Amd64, "i386"));
        assert!(!supported_package_architecture(Architecture::Arm64, "i386"));
        assert!(supported_package_architecture(Architecture::Arm64, "arm64"));
        assert!(supported_package_architecture(Architecture::Arm64, "armhf"));
        assert!(!supported_package_architecture(
            Architecture::Amd64,
            "armhf"
        ));
        assert!(supported_package_architecture(Architecture::Arm64, "all"));
        assert_eq!(tracking_key("probe", "arm64"), "probe");
        assert_eq!(tracking_key("probe", "armhf"), "probe:armhf");
        assert!(!supported_package_architecture(
            Architecture::Arm64,
            "amd64"
        ));
        assert!(!supported_package_architecture(
            Architecture::Amd64,
            "arm64"
        ));
        Ok(())
    }

    #[test]
    fn detects_explicit_secondary_dependencies_in_install_relationships() {
        for architecture in ["i386", "armhf"] {
            for field in ["pre-depends", "depends", "recommends"] {
                let fields = BTreeMap::from([(
                    field.to_owned(),
                    format!("alternative:any |\n\tlibc6:{architecture} (>= 2.35), base-files"),
                )]);
                assert!(declares_compat_dependencies(&fields, architecture));
            }
        }
        let fields = BTreeMap::from([
            (
                "depends".into(),
                "other:i386-extra, helper (>= 1:i386)".into(),
            ),
            ("suggests".into(), "zlib1g:i386".into()),
            ("conflicts".into(), "obsolete:i386".into()),
            ("description".into(), "Needs i386 packages.".into()),
        ]);
        assert!(!declares_compat_dependencies(&fields, "i386"));
        assert!(!declares_compat_dependencies(&fields, "armhf"));
    }

    #[test]
    fn provisions_only_missing_official_armhf_index_targets() {
        let release = Release::Resolute;
        let mut existing = String::new();
        for suffix in ["", "-updates", "-security", "-backports"] {
            for component in ["main", "restricted", "universe", "multiverse"] {
                let uri = format!(
                    "https://{UBUNTU_PORTS}/dists/resolute{suffix}/{component}/binary-armhf/Packages\n"
                );
                existing.push_str(&uri);
            }
        }
        assert!(armhf_ports_source(release, &existing).is_none());
        let modified = existing.replace(
            "ports.ubuntu.com/ubuntu-ports/dists/resolute-security/universe/binary-armhf/Packages",
            "archive.ubuntu.com/ubuntu/dists/resolute-security/universe/binary-armhf/Packages",
        );
        assert_eq!(
            armhf_ports_source(release, &modified).as_deref(),
            Some(
                "Types: deb\nURIs: http://ports.ubuntu.com/ubuntu-ports\nSuites: resolute-security\nComponents: universe\nArchitectures: armhf\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n"
            )
        );
    }

    #[test]
    fn preserves_native_ubuntu_sources_and_filters_only_armhf() {
        let archive = "# Ubuntu archive\nTypes: deb\nURIs: http://archive.ubuntu.com/ubuntu/\nSuites: resolute resolute-updates resolute-backports\nComponents: main universe restricted multiverse\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n";
        let security = "# Existing architecture override\nTypes: deb deb-src\nURIs: https://security.ubuntu.com/ubuntu/\nSuites: resolute-security\nArchitectures-Remove: i386\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n";
        let ports = "Types: deb\nURIs: http://ports.ubuntu.com/ubuntu-ports/\nSuites: resolute\nArchitectures: armhf\n";
        let custom = "Types: deb\nURIs: https://publisher.example/apt/\nSuites: stable\n";
        let restricted = "Types: deb\nURIs: https://archive.ubuntu.com/ubuntu\nSuites: noble\nArchitectures: arm64\n";
        let input = [archive, security, ports, custom, restricted].join("\n");
        let expected = [
            format!("{archive}Architectures-Remove: armhf\n"),
            security.replace(
                "Architectures-Remove: i386",
                "Architectures-Remove: i386 armhf",
            ),
            ports.to_owned(),
            custom.to_owned(),
            restricted.to_owned(),
        ]
        .join("\n");
        assert_eq!(
            exclude_armhf_from_native_sources(&input),
            Some(expected.clone())
        );
        assert!(exclude_armhf_from_native_sources(&expected).is_none());
    }

    #[test]
    fn prefers_the_single_existing_subsystem_for_a_package_upgrade() -> Result<()> {
        let review = Review {
            files: Vec::new(),
            identities: parse_packages("installed\tprobe\t2.0\tall\n", Release::Noble)?,
            sources: Vec::new(),
            compat_architecture: None,
            downloaded_publisher: None,
        };
        let mut installed = parse_packages("installed\tprobe\t1.0\tamd64\n", Release::Jammy)?;
        installed.extend(parse_packages(
            "installed\tprobe\t1.0\ti386\ninstalled\tother-app\t1.0\tall\n",
            Release::Resolute,
        )?);
        assert_eq!(review.installed_releases(&installed), [Release::Jammy]);
        installed.extend(parse_packages(
            "installed\tprobe\t1.2\tall\n",
            Release::Noble,
        )?);
        assert_eq!(
            review.installed_releases(&installed),
            [Release::Jammy, Release::Noble]
        );
        Ok(())
    }

    #[test]
    fn keeps_the_end_of_long_package_script_output() -> Result<()> {
        let mut log = vec![b'x'; OUTPUT_LIMIT * 2];
        log.extend(b"important final error");
        let tail = read_output_tail(log.as_slice())?;
        assert!(tail.truncated);
        assert_eq!(tail.bytes.len(), OUTPUT_LIMIT);
        assert!(tail.bytes.ends_with(b"important final error"));
        assert!(!read_output_tail("short".as_bytes())?.truncated);
        Ok(())
    }

    #[test]
    fn reads_only_valid_existing_container_records() -> Result<()> {
        let work = tempdir()?;
        let record = work.path().join("container");
        assert!(saved_container_id(&record)?.is_none());
        assert!(!record.exists());
        assert!(saved_container_id(work.path()).is_err());
        let id = "a1".repeat(32);
        fs::write(&record, format!("{id}\n"))?;
        assert_eq!(saved_container_id(&record)?.as_deref(), Some(id.as_str()));
        fs::write(&record, format!("{id}{}", " ".repeat(256)))?;
        assert!(saved_container_id(&record).is_err());
        fs::write(&record, "no valid ID here\n")?;
        assert!(saved_container_id(&record).is_err());
        Ok(())
    }

    #[test]
    fn archive_routing_needs_a_container_and_the_matching_dpkg_slot() -> Result<()> {
        let directory = tempdir()?;
        let path = directory.path();
        let native = BTreeSet::from([tracking_key("fixture-app", "all")]);
        let secondary = BTreeSet::from([tracking_key("fixture-app", "i386")]);
        fs::write(path.join("packages.json"), "[\"fixture-app:i386\"]")?;
        assert!(!tracks_application_in_container(path, &secondary)?);
        fs::write(path.join("container"), "invalid")?;
        assert!(!tracks_application_in_container(path, &secondary)?);

        fs::write(path.join("container"), "a1".repeat(32))?;
        assert!(tracks_application_in_container(path, &secondary)?);
        assert!(!tracks_application_in_container(path, &native)?);
        fs::write(path.join("packages.json"), "[\"fixture-app\"]")?;
        assert!(tracks_application_in_container(path, &native)?);
        assert!(!tracks_application_in_container(path, &secondary)?);
        Ok(())
    }

    #[test]
    fn interactive_apt_leaves_conffile_choices_to_dpkg() {
        let defaults = apt_command(
            Configuration::Defaults,
            ["--no-remove", "install", "/tmp/test.deb"],
        );
        let interactive = apt_command(
            Configuration::Interactive,
            ["--no-remove", "install", "/tmp/test.deb"],
        );
        assert!(defaults.contains(&"Dpkg::Options::=--force-confold"));
        assert!(interactive.contains(&"DEBIAN_FRONTEND=gnome"));
        assert!(
            !interactive
                .iter()
                .any(|argument| argument.contains("--force-conf"))
        );
        assert!(interactive.contains(&"APT::Get::AllowUnauthenticated=false"));
        assert!(interactive.ends_with(&["--no-remove", "install", "/tmp/test.deb"]));
    }

    #[test]
    fn podman_does_not_inherit_a_private_temporary_directory() {
        assert!(
            podman()
                .get_envs()
                .any(|(name, value)| name == "TMPDIR" && value.is_none())
        );
    }

    #[test]
    fn reconfiguration_uses_the_exact_dpkg_package_and_debconf_owner() -> Result<()> {
        let mut packages = parse_packages(
            "installed\tfixture-app\t1.0-1\tamd64\ninstalled\tfixture-app\t1.0-1\ti386\n",
            Release::Noble,
        )?;
        let amd64 = packages.remove(0);
        let i386 = packages.remove(0);
        let native = "installed\tfixture-app\t1.0-1\tamd64\tfixture-app\n";
        let secondary = "installed\tfixture-app\t1.0-1\ti386\tfixture-app:i386\n";
        assert_eq!(
            reconfiguration_target(native, &amd64, "fixture-app:amd64")?,
            "fixture-app"
        );
        assert_eq!(
            reconfiguration_target(secondary, &i386, "fixture-app:i386")?,
            "fixture-app:i386"
        );
        for invalid in [
            native.to_owned(),
            secondary.replace("1.0-1", "2.0-1"),
            secondary.replace("installed", "half-configured"),
            secondary.replace("fixture-app:i386", "another-package"),
            secondary.repeat(2),
        ] {
            assert!(reconfiguration_target(&invalid, &i386, "fixture-app:i386").is_err());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman and a disposable Arch system"]
    fn ubuntu_guest_resolves_its_own_hostname() -> Result<()> {
        const HOSTS: &str = "/etc/hosts";
        const CUSTOM: &str = "127.0.1.1 custom-ubuntu-name\n";
        let (_, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let state = State::open_ubuntu(release)?;
        let guest =
            Guest::open(&state, release, true, &progress)?.context("Create the QA guest.")?;
        let hostname = Guest::hostname(release);
        let expected = format!(
            "127.0.0.1 localhost\n127.0.1.1 {hostname}\n::1 localhost ip6-localhost ip6-loopback\n"
        );
        assert_eq!(guest.exec(&["/usr/bin/cat", HOSTS])?, expected);
        assert_eq!(
            guest
                .exec(&["/usr/bin/timeout", "1s", "/usr/bin/hostname", "--fqdn"])?
                .trim(),
            hostname
        );
        guest.exec(&[
            "/bin/sh",
            "-ec",
            "printf '%s' \"$1\" > /etc/hosts",
            "write-hosts",
            CUSTOM,
        ])?;
        let id = guest.id.clone();
        drop(guest);
        assert!(!Guest::inspect_runtime(&id)?.running);

        let guest =
            Guest::open(&state, release, false, &progress)?.context("Reopen the QA guest.")?;
        assert_eq!(guest.id, id);
        assert_eq!(guest.exec(&["/usr/bin/cat", HOSTS])?, CUSTOM);
        guest.exec(&["/bin/sh", "-ec", ": > /etc/hosts"])?;
        drop(guest);
        assert!(!Guest::inspect_runtime(&id)?.running);

        let guest = Guest::open(&state, release, false, &progress)?
            .context("Reopen the legacy QA guest.")?;
        assert_eq!(guest.id, id);
        assert_eq!(guest.exec(&["/usr/bin/cat", HOSTS])?, expected);
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman, the signed QA fixture, and a disposable Arch system"]
    fn ubuntu_guest_lifecycle() -> Result<()> {
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        assert!(environment_releases()?.is_empty());
        let review = fixture_review(&fixture)?;
        println!("{}", install(&review, release, progress)?);
        let has_app = |version: &str| -> Result<bool> {
            Ok(qa_package(release, "archdeb-parity-app")?.version == version)
        };
        assert!(has_app("1.0-1")?);
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable Ubuntu guest.")?;
            assert!(
                guest
                    .exec(&["/usr/bin/archdeb-parity-app"])?
                    .contains("1.0-1")
            );
            let trace = guest.exec(&["/usr/bin/cat", "/var/lib/archdeb-parity/trace"])?;
            assert!(trace.contains("helper triggered archdeb-parity-refresh"));
            guest.exec(&[
                "/bin/sh",
                "-c",
                "printf '%s\\n' 'owner_setting=kept' > /etc/archdeb-parity.conf",
            ])?;
            guest.exec(&["/usr/bin/mkdir", "-p", "/opt/archdeb-test"])?;
            for (file, target) in [
                ("feed-v2", "feed"),
                ("publisher-key.gpg", "publisher-key.gpg"),
            ] {
                run(
                    podman()
                        .arg("cp")
                        .arg(fixture.join(file))
                        .arg(format!("{}:/opt/archdeb-test/{target}", guest.id)),
                    "Stage signed QA fixture repository",
                )?;
            }
            guest.exec(&["/bin/sh", "-c", "printf '%s\\n' 'deb [signed-by=/opt/archdeb-test/publisher-key.gpg] file:/opt/archdeb-test/feed stable main' > /etc/apt/sources.list.d/archdeb-test.list"])?;
        }
        println!("{}", update(release, progress)?);
        assert!(has_app("2.0-1")?);
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No upgraded Ubuntu guest.")?;
            assert!(
                guest
                    .exec(&["/usr/bin/archdeb-parity-app"])?
                    .contains("2.0-1: owner_setting=kept")
            );
        }
        let app = qa_package(release, "archdeb-parity-app")?;
        let helper = qa_package(release, "archdeb-parity-helper")?;
        let imported = fixture.join("workspace-document.txt");
        let exported = fixture.join("workspace-export.txt");
        fs::write(&imported, "available after uninstall\n")?;
        let document = import_document(release, &imported, progress)?;
        assert!(remove(&helper, progress).is_err());
        println!("{}", remove(&app, progress)?);
        println!("{}", remove(&helper, progress)?);
        assert!(installed()?.is_empty());
        assert_eq!(environment_releases()?, vec![release]);
        assert!(list_documents(release, progress)?.contains(&document));
        export_document(release, &document.name, &exported, progress)?;
        assert_eq!(
            fs::read_to_string(&exported)?,
            "available after uninstall\n"
        );
        println!("{}", update(release, progress)?);
        assert!(installed()?.is_empty());
        println!(
            "Updated Ubuntu and recovered the imported file after removing its last managed package."
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the Ubuntu package transition fixture"]
    fn ubuntu_guest_package_transition() -> Result<()> {
        const APP: &str = "archdeb-transition-app";
        const OLD: &str = "archdeb-transition-engine-old";
        const NEW: &str = "archdeb-transition-engine-new";
        const LEGACY: &str = "archdeb-transition-legacy";
        const DATA: &str = "archdeb-transition-data";
        const UNAFFECTED: &str = "archdeb-transition-unaffected";
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let archives = |directory: &str, version: &str, names: &[&str]| {
            names
                .iter()
                .map(|name| fixture.join(format!("{directory}/{name}_{version}_all.deb")))
                .collect::<Vec<_>>()
        };
        let baseline = review_files(&archives(
            "packages",
            "1.0-1",
            &[APP, OLD, LEGACY, UNAFFECTED],
        ))?;
        println!(
            "{}",
            install_with_configuration(
                &baseline,
                release,
                Configuration::Defaults,
                Some(&|_| panic!("The baseline install should need no removals.")),
                progress,
            )?
        );
        let replacement = review_files(&archives("upgrade", "2.0-1", &[APP, DATA, NEW]))?;
        let guest_id = {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?.context("QA guest")?;
            guest.exec(&[
                "/bin/sh",
                "-c",
                "printf 'owner=custom\\n' > /etc/archdeb-transition-app.conf; printf 'legacy=custom\\n' > /etc/archdeb-transition-engine-old.conf",
            ])?;
            guest.id.clone()
        };

        let reviewed = std::cell::RefCell::new(Vec::new());
        let record = |removals: &[ubuntu_apt_plan::Removal]| {
            *reviewed.borrow_mut() = removals.to_vec();
            false
        };
        let canceled = install_with_configuration(
            &replacement,
            release,
            Configuration::Defaults,
            Some(&record),
            progress,
        )
        .unwrap_err();
        assert!(canceled.is::<ubuntu_apt_plan::RemovalCancelled>());
        assert_eq!(
            reviewed
                .borrow()
                .iter()
                .map(|entry| (
                    entry.name.as_str(),
                    entry.architecture.as_str(),
                    entry.version.as_str()
                ))
                .collect::<Vec<_>>(),
            [(OLD, "all", "1.0-1"), (LEGACY, "all", "1.0-1")]
        );
        assert_eq!(qa_package(release, APP)?.version, "1.0-1");
        assert_eq!(qa_package(release, OLD)?.version, "1.0-1");
        assert_eq!(qa_package(release, LEGACY)?.version, "1.0-1");
        assert!(qa_package(release, DATA).is_err());
        println!(
            "Canceled the exact two-package removal proposal. Verified the original packages stayed installed."
        );

        let change_plan = |removals: &[ubuntu_apt_plan::Removal]| {
            assert_eq!(removals, reviewed.borrow().as_slice());
            // A direct dpkg action in this disposable guest bypasses Arch DEB's lock.
            let guest = Guest {
                id: guest_id.clone(),
                release,
                systemd: false,
                stop_on_drop: false,
            };
            guest
                .apt_remove(LEGACY)
                .expect("change the QA package state");
            true
        };
        let stale = install_with_configuration(
            &replacement,
            release,
            Configuration::Defaults,
            Some(&change_plan),
            progress,
        )
        .unwrap_err();
        assert!(
            format!("{stale:#}").contains("APT no longer proposes every approved package removal"),
            "{stale:#}"
        );
        assert_eq!(qa_package(release, APP)?.version, "1.0-1");
        assert_eq!(qa_package(release, OLD)?.version, "1.0-1");
        assert!(qa_package(release, DATA).is_err());
        let restore = review_files(&archives("packages", "1.0-1", &[LEGACY]))?;
        println!("{}", install(&restore, release, progress)?);
        println!("Rejected a changed APT plan before applying the replacement.");

        let approve =
            |removals: &[ubuntu_apt_plan::Removal]| removals == reviewed.borrow().as_slice();
        println!(
            "{}",
            install_with_configuration(
                &replacement,
                release,
                Configuration::Defaults,
                Some(&approve),
                progress,
            )?
        );
        assert_eq!(qa_package(release, APP)?.version, "2.0-1");
        assert_eq!(qa_package(release, NEW)?.version, "2.0-1");
        assert_eq!(qa_package(release, DATA)?.version, "2.0-1");
        assert_eq!(qa_package(release, UNAFFECTED)?.version, "1.0-1");
        assert!(qa_package(release, OLD).is_err());
        assert!(qa_package(release, LEGACY).is_err());

        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?.context("QA guest")?;
        let managed = tracked(&state)?;
        for name in [OLD, LEGACY] {
            assert!(!managed.contains(name));
            assert!(
                !state
                    .directory()
                    .join(format!("ubuntu-publisher-{name}.all.json"))
                    .exists()
            );
        }
        assert!(managed.contains(UNAFFECTED));
        for (path, expected) in [
            ("/etc/archdeb-transition-app.conf", "owner=custom\n"),
            ("/etc/archdeb-transition-engine-old.conf", "legacy=custom\n"),
            (
                "/usr/share/archdeb-transition/unaffected.txt",
                "unaffected=1\n",
            ),
            ("/usr/share/archdeb-transition/shared.txt", "shared=2\n"),
            ("/usr/lib/archdeb-transition/engine.txt", "engine=new\n"),
        ] {
            assert_eq!(guest.exec(&["/usr/bin/cat", path])?, expected);
        }
        for (path, owner) in [
            ("/usr/share/archdeb-transition/shared.txt", DATA),
            ("/usr/lib/archdeb-transition/engine.txt", NEW),
        ] {
            assert_eq!(
                guest.exec(&["/usr/bin/dpkg-query", "-S", path])?.trim(),
                format!("{owner}: {path}")
            );
        }
        assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        println!(
            "Verified the approved removals, dpkg file ownership, preserved configuration, and unaffected package."
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the Ubuntu package transition fixture"]
    fn ubuntu_guest_reviewed_uninstall() -> Result<()> {
        const APP: &str = "archdeb-transition-app";
        const ENGINE: &str = "archdeb-transition-engine-old";
        const LEGACY: &str = "archdeb-transition-legacy";
        const UNAFFECTED: &str = "archdeb-transition-unaffected";
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let archive = |name| fixture.join(format!("packages/{name}_1.0-1_all.deb"));
        let baseline = [APP, ENGINE, LEGACY, UNAFFECTED].map(archive);
        println!("{}", install(&review_files(&baseline)?, release, progress)?);
        let target = qa_package(release, ENGINE)?;
        let records = |state: &State, name: &str| {
            state
                .directory()
                .join(format!("ubuntu-publisher-{name}.all.json"))
        };
        let guest_id = {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?.context("QA guest")?;
            for name in [APP, ENGINE, LEGACY, UNAFFECTED] {
                assert!(records(&state, name).is_file());
            }
            guest.exec(&["/usr/bin/apt-mark", "auto", UNAFFECTED])?;
            guest.exec(&[
                "/bin/sh",
                "-c",
                r#"set -eu
printf 'owner=custom\n' > /etc/archdeb-transition-app.conf
printf 'legacy=custom\n' > /etc/archdeb-transition-engine-old.conf
printf '%s\n' 'APT::Get::Purge "true";' 'APT::Get::AutomaticRemove "true";' > /etc/apt/apt.conf.d/99archdeb-uninstall-qa"#,
            ])?;
            guest.id.clone()
        };
        let expected = [APP, ENGINE, LEGACY].map(|name| Removal {
            name: name.to_owned(),
            architecture: "all".to_owned(),
            version: "1.0-1".to_owned(),
        });

        let refused = remove(&target, progress).unwrap_err();
        assert!(
            format!("{refused:#}").contains("approval to remove additional Ubuntu packages"),
            "{refused:#}"
        );
        let cancel = |removals: &[Removal]| {
            assert_eq!(removals, expected);
            false
        };
        let canceled = remove_with_confirmation(&target, Some(&cancel), progress).unwrap_err();
        assert!(canceled.is::<ubuntu_apt_plan::RemovalCancelled>());
        for name in [APP, ENGINE, LEGACY, UNAFFECTED] {
            assert_eq!(qa_package(release, name)?.version, "1.0-1");
        }
        println!("Missing approval and cancellation kept all original packages installed.");

        let stale = |removals: &[Removal]| {
            assert_eq!(removals, expected);
            let guest = Guest {
                id: guest_id.clone(),
                release,
                systemd: false,
                stop_on_drop: false,
            };
            guest
                .apt_remove(LEGACY)
                .expect("change the QA package state");
            true
        };
        let changed = remove_with_confirmation(&target, Some(&stale), progress).unwrap_err();
        assert!(
            format!("{changed:#}")
                .contains("APT no longer proposes every approved package removal"),
            "{changed:#}"
        );
        for name in [APP, ENGINE, UNAFFECTED] {
            assert_eq!(qa_package(release, name)?.version, "1.0-1");
        }
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?.context("QA guest")?;
            let directory = guest.package_staging_directory()?;
            let staged = format!("{directory}/legacy.deb");
            // Restore the externally removed fixture without running APT's configured autoremove.
            guest.copy_into(&archive(LEGACY), &staged, "Restore the QA legacy archive")?;
            let result = guest.exec(&["/usr/bin/dpkg", "--install", "--", &staged]);
            guest.exec(&["/usr/bin/rm", "-rf", "--", &directory])?;
            result?;
        }
        println!(
            "The live APT guard rejected a changed uninstall plan before removing the selected package."
        );

        let approve = |removals: &[Removal]| removals == expected;
        println!(
            "{}",
            remove_with_confirmation(&target, Some(&approve), progress)?
        );
        let unaffected = qa_package(release, UNAFFECTED)?;
        assert_eq!(unaffected.version, "1.0-1");
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?.context("QA guest")?;
            let installed = guest.packages()?;
            let managed = tracked(&state)?;
            for name in [APP, ENGINE, LEGACY] {
                assert!(installed.iter().all(|package| package.name != name));
                assert!(!managed.contains(name) && !records(&state, name).exists());
            }
            assert_eq!(managed, BTreeSet::from([UNAFFECTED.to_owned()]));
            assert!(records(&state, UNAFFECTED).is_file());
            for (name, path, contents) in [
                (APP, "/etc/archdeb-transition-app.conf", "owner=custom\n"),
                (
                    ENGINE,
                    "/etc/archdeb-transition-engine-old.conf",
                    "legacy=custom\n",
                ),
            ] {
                assert_eq!(guest.exec(&["/usr/bin/cat", path])?, contents);
                assert_eq!(
                    guest.exec(&[
                        "/usr/bin/dpkg-query",
                        "-W",
                        "--showformat=${db:Status-Status}",
                        name
                    ])?,
                    "config-files"
                );
            }
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        }
        println!(
            "Removed the three approved packages, kept their configuration, and preserved the unrelated automatic package."
        );
        remove_with_confirmation(
            &unaffected,
            Some(&|_| panic!("One selected package should need no additional approval.")),
            progress,
        )?;
        assert!(installed()?.is_empty());
        assert!(recovery_releases()?.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the signed environment upgrade fixture"]
    fn ubuntu_guest_environment_upgrade() -> Result<()> {
        const APP: &str = "archdeb-transition-app";
        const OLD: &str = "archdeb-transition-engine-old";
        const LEGACY: &str = "archdeb-transition-legacy";
        const NEW: &str = "archdeb-transition-engine-new";
        const DATA: &str = "archdeb-transition-data";
        const UNAFFECTED: &str = "archdeb-transition-unaffected";
        const INRELEASE: &str = "/usr/share/archdeb-transition/repository/dists/stable/InRelease";
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let archives = [APP, OLD, LEGACY, UNAFFECTED, "archdeb-transition-source"]
            .map(|name| fixture.join(format!("packages/{name}_1.0-1_all.deb")));
        println!("{}", install(&review_files(&archives)?, release, progress)?);

        let with_guest = |action: &dyn Fn(&Guest) -> Result<()>| -> Result<()> {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?.context("QA guest")?;
            action(&guest)
        };
        with_guest(&|guest| {
            // These are older dependencies, while the app itself stays manually installed.
            guest.exec(&["/usr/bin/apt-mark", "auto", OLD, LEGACY])?;
            // Limit this disposable guest's upgrade to the fixture's signed repository.
            guest.exec(&[
                "/bin/sh",
                "-c",
                r#"set -eu
printf '%s\n' 'Dir::Etc::sourcelist "/etc/apt/sources.list.d/archdeb-transition.sources";' 'Dir::Etc::sourceparts "-";' > /etc/apt/apt.conf.d/99archdeb-qa-source
printf 'owner=custom\n' > /etc/archdeb-transition-app.conf
mv -- "$1" "$1.good"
printf 'invalid signed release\n' > "$1""#,
                "arch-deb-qa-source",
                INRELEASE,
            ])?;
            Ok(())
        })?;
        let rejected = update_with_configuration(
            release,
            Configuration::Defaults,
            Some(&|_| panic!("An invalid repository reached the package review.")),
            progress,
        )
        .unwrap_err();
        assert!(
            format!("{rejected:#}").contains("InRelease"),
            "{rejected:#}"
        );
        assert_eq!(qa_package(release, APP)?.version, "1.0-1");
        println!("Rejected invalid signed repository metadata before planning the upgrade.");
        with_guest(&|guest| {
            guest.exec(&["/usr/bin/mv", "--", &format!("{INRELEASE}.good"), INRELEASE])?;
            Ok(())
        })?;

        let expected = [OLD, LEGACY].map(|name| ubuntu_apt_plan::Removal {
            name: name.to_owned(),
            architecture: "all".to_owned(),
            version: "1.0-1".to_owned(),
        });
        let cancel = |removals: &[ubuntu_apt_plan::Removal]| {
            assert_eq!(removals, expected);
            false
        };
        let result =
            update_with_configuration(release, Configuration::Defaults, Some(&cancel), progress);
        if result.is_ok() {
            with_guest(&|guest| {
                println!(
                    "{}",
                    guest.exec(&["/usr/bin/apt-cache", "policy", APP, OLD, LEGACY, NEW])?
                );
                println!(
                    "{}",
                    guest.exec(&apt_command(
                        Configuration::Defaults,
                        ["--simulate"]
                            .into_iter()
                            .chain(ubuntu_apt_plan::REMOVAL_OPTIONS)
                            .chain(["dist-upgrade"]),
                    ))?
                );
                Ok(())
            })?;
        }
        let canceled =
            result.expect_err("The fixture upgrade should propose removing obsolete dependencies.");
        assert!(canceled.is::<ubuntu_apt_plan::RemovalCancelled>());
        for name in [APP, OLD, LEGACY, UNAFFECTED] {
            assert_eq!(qa_package(release, name)?.version, "1.0-1");
        }
        assert!(qa_package(release, NEW).is_err());
        println!("Canceling the environment upgrade kept the installed packages.");

        let approve = |removals: &[ubuntu_apt_plan::Removal]| removals == expected;
        println!(
            "{}",
            update_with_configuration(release, Configuration::Defaults, Some(&approve), progress)?
        );
        assert_eq!(qa_package(release, APP)?.version, "2.0-1");
        assert_eq!(qa_package(release, UNAFFECTED)?.version, "1.0-1");
        assert!(qa_package(release, OLD).is_err());
        assert!(qa_package(release, LEGACY).is_err());

        with_guest(&|guest| {
            let installed = guest.packages()?;
            for name in [DATA, NEW] {
                assert!(
                    installed
                        .iter()
                        .any(|package| package.name == name && package.version == "2.0-1")
                );
            }
            assert_eq!(
                guest.exec(&["/usr/bin/cat", "/etc/archdeb-transition-app.conf"])?,
                "owner=custom\n"
            );
            let shared = "/usr/share/archdeb-transition/shared.txt";
            assert_eq!(
                guest.exec(&["/usr/bin/dpkg-query", "-S", shared])?.trim(),
                format!("{DATA}: {shared}")
            );
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
            Ok(())
        })?;
        println!(
            "Applied the signed upgrade, removed the exact approved packages, and preserved the edited configuration."
        );
        update_with_configuration(
            release,
            Configuration::Defaults,
            Some(&|_| panic!("An up-to-date environment should need no removals.")),
            progress,
        )?;
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman, the signed QA fixture, and a disposable Arch system"]
    fn ubuntu_guest_documents_roundtrip() -> Result<()> {
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        println!(
            "{}",
            install(&fixture_review(&fixture)?, release, progress)?
        );
        let work = tempfile::tempdir_in(&fixture)?;
        let name = "Arch DEB test document.bin";
        let source = work.path().join(name);
        let destination = work.path().join("exported.bin");
        let bytes = b"hello Ubuntu\0\xff\n";
        fs::write(&source, bytes)?;

        assert!(list_documents(release, progress)?.is_empty());
        let document = import_document(release, &source, progress)?;
        assert_eq!(document.name, name);
        assert_eq!(
            document.kind,
            ubuntu_files::DocumentKind::File(bytes.len() as u64)
        );
        let documents = list_documents(release, progress)?;
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].name, name);
        assert_eq!(documents[0].kind, document.kind);
        export_document(release, name, &destination, progress)?;
        assert_eq!(fs::read(&destination)?, bytes);

        let package = qa_package(release, "archdeb-parity-app")?;
        assert!(!package.graphics_ready);
        with_documents(release, &progress, |guest, _| {
            let path = ubuntu_files::guest_path(name)?;
            let owner = guest.exec(&["/usr/bin/stat", "-c", "%U", "--", &path])?;
            assert_eq!(owner.trim(), DESKTOP_USER);
            Ok(())
        })?;
        println!(
            "Verified a byte-exact document transfer as {DESKTOP_USER} before graphics setup."
        );
        remove(&package, progress)?;
        remove(&qa_package(release, "archdeb-parity-helper")?, progress)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman, the signed QA fixture, and a disposable Arch system"]
    fn ubuntu_guest_folder_roundtrip() -> Result<()> {
        use std::os::unix::fs::symlink;

        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        println!(
            "{}",
            install(&fixture_review(&fixture)?, release, progress)?
        );
        let work = tempfile::tempdir_in(&fixture)?;
        let name = "Sample Rust project";
        let project = work.path().join(name);
        for dir in ["src", "scripts", "bin", "empty"] {
            fs::create_dir_all(project.join(dir))?;
        }
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n",
        )?;
        let original = b"fn main() {}\n";
        let script = project.join("scripts/build");
        fs::write(project.join("src/main.rs"), original)?;
        fs::write(&script, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        symlink("../scripts/build", project.join("bin/build"))?;

        let folder = import_folder(release, &project, progress)?;
        assert_eq!(folder.name, name);
        assert!(folder.is_folder());
        assert!(list_documents(release, progress)?.contains(&folder));
        let edited = b"fn main() { println!(\"Ubuntu\"); }\n";
        let folder_path = ubuntu_files::guest_path(name)?;
        with_documents(release, &progress, |guest, _| {
            let command = |args: &[&str]| guest.document_command(args);
            ubuntu_files::check_folder_with(&command, name)?;
            run(
                &mut command(&[
                    "/bin/sh",
                    "-ec",
                    r#"cd "$1"; test -x bin/build; test -d empty; printf '%s' "$2" > src/main.rs"#,
                    "arch-deb-test-folder",
                    &folder_path,
                    std::str::from_utf8(edited)?,
                ])?,
                "Edit the copied project as the Ubuntu app user",
            )?;
            Ok(())
        })?;

        let saved = export_folder(release, &folder.name, work.path(), progress)?;
        assert_ne!(saved, project);
        assert_eq!(saved.parent(), Some(work.path()));
        assert_eq!(fs::read(saved.join("src/main.rs"))?, edited);
        assert_eq!(fs::read(project.join("src/main.rs"))?, original);
        assert_eq!(
            fs::read_link(saved.join("bin/build"))?,
            Path::new("../scripts/build")
        );
        assert!(saved.join("empty").is_dir());
        assert_ne!(
            fs::metadata(saved.join("scripts/build"))?
                .permissions()
                .mode()
                & 0o100,
            0
        );
        assert_eq!(
            fs::read(saved.join("Cargo.toml"))?,
            fs::read(project.join("Cargo.toml"))?
        );

        let forbidden = work.path().join("Unsafe project");
        fs::create_dir(&forbidden)?;
        symlink("../outside.txt", forbidden.join("outside"))?;
        assert!(import_folder(release, &forbidden, progress).is_err());
        assert!(
            !list_documents(release, progress)?
                .iter()
                .any(|entry| entry.name == "Unsafe project")
        );
        println!(
            "Verified an executable and internal link in a copied project, preserved the original, and rejected an escaping link."
        );

        remove(&qa_package(release, "archdeb-parity-app")?, progress)?;
        remove(&qa_package(release, "archdeb-parity-helper")?, progress)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an X display and TigerVNC viewer in the disposable Arch system"]
    fn ubuntu_guest_graphical_session() -> Result<()> {
        ensure!(
            viewer_available(),
            "Install the QA viewer inside the disposable system first."
        );
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        println!(
            "{}",
            install(&fixture_review(&fixture)?, release, progress)?
        );
        let package = qa_package(release, "archdeb-parity-app")?;
        assert!(package.launchable);
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        let refreshed = guest.prepare_graphics(&progress)?;
        guest.prepare_desktop_launcher(&state, refreshed, &progress)?;
        let mut desktop = guest.start_display(SessionKind::X11)?;
        let (entry, terminal) =
            PreparedApplication::resolve(&guest, &package, LaunchTarget::Default)?;
        guest.open_application(&desktop.endpoint, &entry, &[], false, terminal)?;
        let display = Display::open(guest.display_relay(&desktop))?;
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let guest_windows = run(
                guest
                    .desktop_command(false, &desktop.endpoint.directory)
                    .args(["/usr/bin/xwininfo", "-root", "-tree"]),
                "Check the private Ubuntu window",
            )?;
            let host_windows = run(
                Command::new("/usr/bin/xwininfo").args(["-root", "-tree"]),
                "Check the host viewer window",
            )?;
            if guest_windows.contains("Arch DEB graphical fixture")
                && host_windows.contains(&release.to_string())
            {
                println!("Saw the Ubuntu application and its host viewer for {release}.");
                break;
            }
            ensure!(
                Instant::now() < until,
                "Guest or host window missing:\n{guest_windows}\n{host_windows}"
            );
            thread::sleep(Duration::from_millis(200));
        }
        drop(display);
        guest.clean_desktop(&mut desktop);
        drop(guest);
        drop(state);
        remove(&package, progress)?;
        remove(&qa_package(release, "archdeb-parity-helper")?, progress)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the graphical application-menu fixture"]
    fn ubuntu_guest_menu_lifecycle() -> Result<()> {
        const APP: &str = "archdeb-menu-probe";
        let (fixture, release) = qa_scoped_fixture()?;
        let progress = |message: &str| println!("{message}");
        let action = std::env::var("ARCH_DEB_UBUNTU_QA_MENU_ACTION")?;
        if action == "install" {
            ensure!(
                installed()?.is_empty(),
                "Use a disposable environment with no installed imports."
            );
        }
        match action.as_str() {
            "install" | "upgrade" => {
                let (folder, version, alternate) = if action == "install" {
                    ("packages", "1.0-1", "Secondary")
                } else {
                    ("upgrade", "2.0-1", "Replacement")
                };
                let review =
                    review_files(&[fixture.join(format!("{folder}/{APP}_{version}_all.deb"))])?;
                println!("{}", install(&review, release, progress)?);
                if action == "install" {
                    let state = State::open_ubuntu(release)?;
                    let guest =
                        Guest::open(&state, release, false, &progress)?.context("QA guest")?;
                    guest.prepare_graphics(&progress)?;
                }
                let installed = installed_package(release, APP, "all")?;
                assert_eq!(installed.version, version);
                assert_eq!(
                    installed.menu_entries,
                    [
                        Entry {
                            file: format!("{APP}.desktop"),
                            name: "Arch DEB Menu Primary".to_owned(),
                            metadata: MenuMetadata::default(),
                            from_dependency: false,
                            documents: None,
                            terminal: false,
                            icon_reference: None,
                            icon: None,
                            actions: vec![crate::ubuntu_menu::MenuAction {
                                id: if action == "install" {
                                    "new-window"
                                } else {
                                    "new-replacement-window"
                                }
                                .into(),
                                name: format!("New {alternate} Window"),
                            }],
                        },
                        Entry {
                            file: format!("org.archdeb.Menu{alternate}.desktop"),
                            name: format!("Arch DEB Menu {alternate}"),
                            metadata: MenuMetadata::default(),
                            from_dependency: false,
                            documents: None,
                            terminal: false,
                            actions: Vec::new(),
                            icon_reference: None,
                            icon: None,
                        },
                        Entry {
                            file: "org.archdeb.MenuTerminal.desktop".to_owned(),
                            name: "Arch DEB Menu Terminal".to_owned(),
                            metadata: MenuMetadata::default(),
                            from_dependency: false,
                            documents: None,
                            terminal: true,
                            actions: Vec::new(),
                            icon_reference: None,
                            icon: None,
                        },
                    ]
                );
                println!(
                    "Found the primary and {alternate} graphical entries and the terminal entry in {release}."
                );
            }
            "verify-secondary"
            | "verify-replacement"
            | "verify-action-secondary"
            | "verify-action-replacement" => {
                let expected = action.strip_prefix("verify-").context("QA launch action")?;
                let files = tempdir()?;
                let marker = files.path().join("menu-choice.txt");
                export_document(release, "menu-choice.txt", &marker, progress)?;
                assert_eq!(fs::read_to_string(marker)?, format!("{expected}\n"));
                println!(
                    "Verified the exact guest launcher selected by the application menu: {expected}."
                );
            }
            "uninstall" => {
                println!(
                    "{}",
                    remove(&installed_package(release, APP, "all")?, progress)?
                );
                assert!(installed_package(release, APP, "all").is_err());
                println!("Verified the application is absent after uninstalling.");
            }
            _ => anyhow::bail!("Unknown application-menu QA action."),
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the Open With fixture"]
    fn ubuntu_guest_open_with_lifecycle() -> Result<()> {
        use sha2::{Digest, Sha256};

        const APP: &str = "archdeb-menu-probe";
        const FILE: &str = "draft's café notes.txt";
        let (fixture, release) = qa_scoped_fixture()?;
        let progress = |message: &str| println!("{message}");
        match std::env::var("ARCH_DEB_UBUNTU_QA_OPEN_WITH_ACTION")?.as_str() {
            "install" => {
                ensure!(
                    installed()?.is_empty(),
                    "Use a disposable environment with no installed imports."
                );
                let review =
                    review_files(&[fixture.join(format!("packages/{APP}_1.0-1_all.deb"))])?;
                println!("{}", install(&review, release, progress)?);
                {
                    let state = State::open_ubuntu(release)?;
                    let guest =
                        Guest::open(&state, release, false, &progress)?.context("QA guest")?;
                    guest.prepare_graphics(&progress)?;
                }
                let app = installed_package(release, APP, "all")?;
                assert_eq!(app.menu_entries.len(), 4);
                for (file, expected, terminal) in [
                    ("archdeb-menu-probe.desktop", Some(false), false),
                    ("org.archdeb.MenuSecondary.desktop", Some(true), false),
                    ("org.archdeb.MenuLaunchOnly.desktop", None, false),
                    ("org.archdeb.MenuTerminal.desktop", None, true),
                ] {
                    let entry = app
                        .menu_entries
                        .iter()
                        .find(|entry| entry.file == file)
                        .context("Missing QA launcher")?;
                    assert_eq!(entry.terminal, terminal);
                    assert_eq!(
                        entry.documents.as_ref().map(|support| support.multiple),
                        expected
                    );
                    if let Some(support) = &entry.documents {
                        assert_eq!(support.mime_types, ["text/plain"]);
                    }
                }
            }
            "display-recovery" => qa_display_recovery(release, &progress)?,
            "verify" => {
                let files = tempdir()?;
                let receipt = files.path().join("receipt.txt");
                export_document(release, "open-with-receipt.txt", &receipt, progress)?;
                let receipt = fs::read_to_string(receipt)?;
                let mut lines = receipt.lines();
                assert_eq!(lines.next(), Some("2"));
                for (index, source) in ["first", "second"].into_iter().enumerate() {
                    let (name, digest) = lines
                        .next()
                        .and_then(|line| line.split_once('\t'))
                        .context("Missing QA document receipt")?;
                    let original = format!("{source} Open With document\n");
                    assert_eq!(digest, format!("{:x}", Sha256::digest(original.as_bytes())));
                    let destination = files.path().join(source);
                    export_document(release, name, &destination, progress)?;
                    let edited = if index == 0 {
                        assert_eq!(name, FILE);
                        format!("{original}edited in Ubuntu\n")
                    } else {
                        assert!(
                            name.starts_with("draft's café notes (") && name.ends_with(").txt"),
                            "{name}"
                        );
                        original.clone()
                    };
                    assert_eq!(fs::read_to_string(destination)?, edited);
                    assert_eq!(
                        fs::read_to_string(fixture.join("inputs").join(source).join(FILE))?,
                        original
                    );
                }
                assert!(lines.next().is_none());
                println!(
                    "The exact Ubuntu launcher opened both local files in order, preserved their distinct copies, and edited only the guest copy."
                );
            }
            "uninstall" => {
                println!(
                    "{}",
                    remove(&installed_package(release, APP, "all")?, progress)?
                );
                assert!(installed_package(release, APP, "all").is_err());
            }
            _ => anyhow::bail!("Unknown Open With QA action."),
        }
        Ok(())
    }

    fn qa_display_recovery(release: Release, progress: &impl Fn(&str)) -> Result<()> {
        const LOCK: &str = "/tmp/.X89-lock";
        const SOCKET: &str = "/tmp/.X11-unix/X89";
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, progress)?.context("QA guest")?;
        let mut active = guest.start_display(SessionKind::X11)?;
        let live_pid = guest.exec(&["/usr/bin/cat", LOCK])?;
        // Production obtains a separate display lock. Bypass it here to test the
        // socket-level guard independently in the disposable guest.
        let refusal = guest
            .start_display(SessionKind::X11)
            .err()
            .context("A second X11 listener was accepted")?;
        assert!(format!("{refusal:#}").contains("already in use"));
        assert_eq!(guest.exec(&["/usr/bin/cat", LOCK])?, live_pid);
        assert!(guest.display_socket_ready(&format!("{}/rfb", active.endpoint.directory)));
        guest.clean_desktop(&mut active);
        guest.exec(&["/usr/bin/test", "!", "-e", LOCK])?;
        guest.exec(&["/usr/bin/test", "!", "-e", SOCKET])?;
        println!(
            "A live X11 listener survived a second startup attempt and removed both markers on close."
        );

        let mut unclean = guest.start_display(SessionKind::X11)?;
        let pid: u32 = guest.exec(&["/usr/bin/cat", LOCK])?.trim().parse()?;
        assert!(pid > 1);
        guest.exec(&["/usr/bin/kill", "-KILL", "--", &pid.to_string()])?;
        guest.clean_desktop(&mut unclean);
        guest.exec(&["/usr/bin/test", "-S", SOCKET])?;
        run(
            guest.user_command(false).args([
                &guest.id,
                "/bin/sh",
                "-c",
                "set -e; /usr/bin/chmod u+w -- \"$1\"; printf '%10d\\n' 1 > \"$1\"",
                "arch-deb-qa-stale-display",
                LOCK,
            ]),
            "Write a reused PID into the test display lock",
        )?;
        let old_server = run(
            guest.user_command(false).args([
                &guest.id,
                "/usr/bin/timeout",
                "2s",
                "/usr/bin/Xtigervnc",
                DISPLAY_NUMBER,
                "-nolisten",
                "tcp",
                "-rfbport",
                "-1",
                "-rfbunixpath",
                "/tmp/arch-deb-qa-unmanaged-rfb.sock",
            ]),
            "Reproduce a stale X11 lock containing a reused process ID",
        )
        .unwrap_err();
        assert!(format!("{old_server:#}").contains("Server is already active for display 89"));
        println!("The unmanaged X server rejects a stale lock containing a reused process ID.");

        let mut recovered = guest.start_display(SessionKind::X11)?;
        assert!(guest.display_socket_ready(&format!("{}/rfb", recovered.endpoint.directory)));
        guest.clean_desktop(&mut recovered);
        guest.exec(&["/usr/bin/test", "!", "-e", LOCK])?;
        guest.exec(&["/usr/bin/test", "!", "-e", SOCKET])?;
        println!("The product recovered a stale X11 lock and socket and left no display markers.");
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman, the Wayland probe fixture, private TigerVNC, and a display input driver"]
    fn ubuntu_guest_wayland_app() -> Result<()> {
        const APP: &str = "archdeb-wayland-probe";
        const DOCUMENT: &str = "wayland's café.txt";
        const BYTES: &[u8] = b"Document opened with a Wayland-only application.\r\n";
        let (fixture, release) = qa_fixture()?;
        ensure!(viewer_available(), "Choose the disposable QA viewer first.");
        let progress = |message: &str| println!("{message}");
        let review = review_files(&[fixture.join(format!("packages/{APP}_1.0-1_all.deb"))])?;
        println!("{}", install(&review, release, progress)?);
        let app = qa_package(release, APP)?;
        let files = tempfile::tempdir_in(&fixture)?;
        let source = files.path().join(DOCUMENT);
        fs::write(&source, BYTES)?;
        let document = import_document(release, &source, progress)?;
        println!(
            "{}",
            launch_document_in(&app, &document.name, SessionPreference::Wayland, progress)?
        );
        let expires = Instant::now() + Duration::from_secs(90);
        while displays_open() {
            ensure!(
                Instant::now() < expires,
                "QA did not close the private Wayland viewer."
            );
            thread::sleep(Duration::from_millis(200));
        }

        let answer = files.path().join("answer.txt");
        export_document(release, "wayland-answer.txt", &answer, progress)?;
        assert_eq!(fs::read_to_string(answer)?.trim(), "inside-weston-42");
        let protocols = files.path().join("protocols.txt");
        export_document(release, "wayland-protocols.txt", &protocols, progress)?;
        let protocols = fs::read_to_string(protocols)?;
        assert!(protocols.contains("wl_compositor") && protocols.contains("xdg_wm_base"));
        let opened = files.path().join("opened.txt");
        export_document(release, "wayland-document.txt", &opened, progress)?;
        assert_eq!(fs::read(opened)?, BYTES);
        println!(
            "Verified the Wayland dialog input, native compositor protocols and exact document bytes."
        );
        println!("{}", remove(&app, progress)?);
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman, signed Ubuntu repositories, and the disposable QA fixture"]
    fn ubuntu_guest_playback_pcm() -> Result<()> {
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        install(&fixture_review(&fixture)?, release, progress)?;
        let work = tempfile::tempdir_in(&fixture)?;
        let recorder = work.path().join("capture");
        let recording = work.path().join("capture.pcm");
        fs::write(&recorder, "#!/bin/sh\nexec /usr/bin/cat > \"$0.pcm\"\n")?;
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700))?;

        let state = State::open_ubuntu(release)?;
        let mut guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.stop_on_drop = true;
        let refreshed = guest.prepare_graphics(&progress)?;
        guest.prepare_audio(&state, refreshed, &progress)?;
        let mut desktop = guest.start_display(SessionKind::X11)?;
        let playback = guest.start_audio(&desktop, Some(Player::Recorder(recorder)), false)?;

        let mut tone = guest
            .application_command(&desktop.endpoint, false, true)
            .args([
                "/usr/bin/paplay",
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        let samples: Vec<u8> = (0..48_000)
            .flat_map(|index| {
                let value = if index % 96 < 48 {
                    12_000_i16
                } else {
                    -12_000_i16
                };
                let [low, high] = value.to_le_bytes();
                [low, high, low, high]
            })
            .collect();
        tone.stdin
            .take()
            .context("Open the guest audio sample stream")?
            .write_all(&samples)?;
        ensure!(
            tone.wait()?.success(),
            "Ubuntu could not play the QA sample."
        );
        let expires = Instant::now() + Duration::from_secs(4);
        loop {
            let captured = fs::read(&recording).unwrap_or_default();
            if captured.as_chunks::<4>().0.iter().any(|frame| {
                let left = i16::from_le_bytes([frame[0], frame[1]]);
                let right = i16::from_le_bytes([frame[2], frame[3]]);
                left == right && left.unsigned_abs() > 4000
            }) {
                break;
            }
            ensure!(
                Instant::now() < expires,
                "The host recording did not contain the Ubuntu test tone."
            );
            thread::sleep(Duration::from_millis(100));
        }
        drop(playback);
        assert!(
            !guest
                .audio_control(&desktop.endpoint.directory, "info")
                .status()?
                .success()
        );
        guest.clean_desktop(&mut desktop);
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable amd64 Arch, rootless Podman, and the ELF32 probe fixture"]
    fn ubuntu_guest_multiarch() -> Result<()> {
        ensure!(
            Architecture::native()? == Architecture::Amd64,
            "Run the ELF32 fixture in an amd64 QA system."
        );
        let (_, release) = qa_fixture()?;
        let archive = std::env::var_os("ARCH_DEB_UBUNTU_QA_I386")
            .map(PathBuf::from)
            .context("Set ARCH_DEB_UBUNTU_QA_I386 to the dynamic ELF32 .deb fixture.")?;
        let progress = |message: &str| println!("{message}");
        let review = review_files(&[archive])?;
        assert_eq!(review.identities.len(), 1);
        assert_eq!(review.identities[0].architecture, "i386");
        assert_eq!(review.identities[0].name, "arch-deb-i386-probe");
        println!("{}", install(&review, release, progress)?);
        let package = qa_package(release, "arch-deb-i386-probe")?;
        assert_eq!(package.architecture, "i386");
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable Ubuntu guest.")?;
            assert!(
                guest
                    .packages()?
                    .iter()
                    .any(|p| p.name == "libc6" && p.architecture == "i386")
            );
            assert!(
                guest
                    .exec(&["/usr/bin/arch-deb-i386-probe"])?
                    .contains("verified zlib CRC32")
            );
        }
        remove(&package, progress)?;
        assert!(installed()?.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable ARM64 Arch with AArch32, rootless Podman, and the armhf fixtures"]
    fn ubuntu_guest_armhf_local_packages() -> Result<()> {
        let native = Architecture::native()?;
        ensure!(
            native == Architecture::Arm64 && native.can_run_compat(),
            "Run this test on an ARM64 Arch system that can execute 32-bit ARM programs."
        );
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        ensure!(installed()?.is_empty(), "Use a fresh Ubuntu environment.");
        let dependency =
            fixture.join("dependency/packages/archdeb-multiarch-dependency_1.0-1_arm64.deb");
        let foreign = fixture.join("application/packages/archdeb-armhf-probe_1.0-1_armhf.deb");
        let review = review_files(&[dependency])?;
        assert_eq!(review.compat_architecture, Some("armhf"));
        println!("{}", install(&review, release, progress)?);
        let review = review_files(&[foreign])?;
        assert_eq!(review.compat_architecture, Some("armhf"));
        println!("{}", install(&review, release, progress)?);
        let package = qa_package(release, "archdeb-armhf-probe")?;
        assert_eq!(package.architecture, "armhf");
        assert_eq!(package.tracking_key(), "archdeb-armhf-probe:armhf");
        assert!(package.launchable);
        assert!(package.menu_entries.iter().any(|entry| entry.terminal));
        let native_app = qa_package(release, "archdeb-multiarch-dependency")?;
        assert_eq!(native_app.architecture, "arm64");
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable Ubuntu guest.")?;
            assert_eq!(
                guest
                    .exec(&["/usr/bin/dpkg", "--print-architecture"])?
                    .trim(),
                "arm64"
            );
            assert!(
                guest
                    .exec(&["/usr/bin/dpkg", "--print-foreign-architectures"])?
                    .lines()
                    .any(|architecture| architecture == "armhf")
            );
            let policy = guest.exec(&["/usr/bin/apt-cache", "policy", "zlib1g:armhf"])?;
            assert!(policy.contains("ports.ubuntu.com/ubuntu-ports") && policy.contains("armhf"));
            assert!(
                guest
                    .exec(&["/usr/bin/archdeb-multiarch-dependency"])?
                    .contains("libc.so.6")
            );
            assert!(
                guest
                    .exec(&["/usr/bin/archdeb-armhf-probe"])?
                    .contains("Executed a 32-bit ARM Linux program")
            );
        }
        println!("{}", remove(&package, progress)?);
        assert!(qa_package(release, &package.name).is_err());
        assert_eq!(
            qa_package(release, &native_app.name)?.version,
            native_app.version
        );
        println!("{}", remove(&native_app, progress)?);
        assert!(installed()?.is_empty());
        println!(
            "Verified native and armhf installs, signed Ubuntu Ports dependencies, 32-bit execution and scoped removal."
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires the interactive fixture, TigerVNC and an X test driver on a disposable Arch system"]
    fn ubuntu_guest_interactive_configuration() -> Result<()> {
        ensure!(
            viewer_available(),
            "Install the QA viewer in the disposable system first."
        );
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let first =
            review_files(&[fixture.join("packages/archdeb-interactive-prompt_1.0-1_all.deb")])?;
        println!(
            "{}",
            install_with_configuration(
                &first,
                release,
                Configuration::Interactive,
                None,
                progress
            )?
        );
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No interactive Ubuntu guest.")?;
            let answer = guest.exec(&["/usr/bin/cat", "/var/lib/archdeb-interactive/answer"])?;
            assert_eq!(answer.trim(), "marigold-72");
            let frontend =
                guest.exec(&["/usr/bin/cat", "/var/lib/archdeb-interactive/frontend"])?;
            assert_eq!(frontend.trim(), "gnome");
            guest.exec(&[
                "/bin/sh",
                "-c",
                "printf '%s\\n' 'local-choice=keep-until-prompt' > /etc/archdeb-interactive.conf",
            ])?;
        }
        let second =
            review_files(&[fixture.join("packages/archdeb-interactive-prompt_2.0-1_all.deb")])?;
        println!(
            "{}",
            install_with_configuration(
                &second,
                release,
                Configuration::Interactive,
                None,
                progress
            )?
        );
        let installed = qa_package(release, "archdeb-interactive-prompt")?;
        assert_eq!(installed.version, "2.0-1");
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No upgraded interactive Ubuntu guest.")?;
            assert_eq!(
                guest
                    .exec(&["/usr/bin/cat", "/etc/archdeb-interactive.conf"])?
                    .trim(),
                "publisher-version=2"
            );
            assert_eq!(
                guest
                    .exec(&["/usr/bin/cat", "/etc/archdeb-interactive.conf.dpkg-old"])?
                    .trim(),
                "local-choice=keep-until-prompt"
            );
        }
        assert!(recovery_releases()?.is_empty());
        println!("Verified a GNOME debconf answer and a dpkg conffile choice in {release}.");
        remove(&installed, progress)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires two supervised interactions with Xvfb and a private Ubuntu setup window"]
    fn ubuntu_guest_configuration_recovery() -> Result<()> {
        ensure!(
            viewer_available(),
            "Install the QA viewer in the disposable system first."
        );
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let first =
            review_files(&[fixture.join("packages/archdeb-interactive-prompt_1.0-1_all.deb")])?;
        let interrupted =
            install_with_configuration(&first, release, Configuration::Interactive, None, progress)
                .expect_err("The QA driver should close the first setup window");
        assert!(format!("{interrupted:#}").contains("configuration window closed"));
        assert_eq!(recovery_releases()?, vec![release]);
        println!(
            "Interrupted configuration was detected. Reopening the Ubuntu configuration window."
        );
        println!(
            "{}",
            resume_configuration_with_mode(release, Configuration::Interactive, progress)?
        );
        let installed = qa_package(release, "archdeb-interactive-prompt")?;
        assert_eq!(installed.version, "1.0-1");
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No resumed Ubuntu guest.")?;
            assert_eq!(
                guest
                    .exec(&["/usr/bin/cat", "/var/lib/archdeb-interactive/answer"])?
                    .trim(),
                "marigold-72"
            );
        }
        assert!(recovery_releases()?.is_empty());
        remove(&installed, progress)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires a fresh rootless Ubuntu guest on a disposable Arch system"]
    fn ubuntu_guest_cold_configuration_recovery() -> Result<()> {
        const NAME: &str = "archdeb-cold-recovery";
        const CONFIG: &str = "/etc/archdeb-cold-recovery.conf";
        const ATTEMPTS: &str = "/var/lib/archdeb-cold-recovery/attempts";
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let review = review_files(&[fixture.join("packages/archdeb-cold-recovery_1.0-1_all.deb")])?;
        let failure =
            install(&review, release, progress).expect_err("The first postinst must fail");
        assert!(format!("{failure:#}").contains("exit status 18"));
        assert_eq!(recovery_releases()?, vec![release]);
        let before = {
            let state = State::open_ubuntu(release)?;
            let guest =
                Guest::open(&state, release, false, &progress)?.context("No Ubuntu guest")?;
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.contains(NAME));
            assert_eq!(
                guest.exec(&["/usr/bin/cat", ATTEMPTS])?.trim(),
                "noninteractive"
            );
            guest.exec(&[
                "/bin/sh",
                "-c",
                "printf '%s\\n' 'value=local' > \"$1\"",
                "arch-deb-qa-local-configuration",
                CONFIG,
            ])?;
            let packages = guest.packages()?;
            assert!(!launch_graphics_ready(&packages));
            assert!(!configuration_tools_installed(&packages));
            packages
        };
        let unavailable =
            resume_configuration_with_mode(release, Configuration::Interactive, progress)
                .expect_err("Cold recovery cannot open the configuration window");
        assert!(format!("{unavailable:#}").contains("Show package configuration unchecked"));
        assert_eq!(recovery_releases()?, vec![release]);
        assert!(
            resume_configuration_with_mode(release, Configuration::Defaults, progress).is_err()
        );
        assert_eq!(recovery_releases()?, vec![release]);
        {
            let state = State::open_ubuntu(release)?;
            let guest =
                Guest::open(&state, release, false, &progress)?.context("No Ubuntu guest")?;
            guest.exec(&["/usr/bin/touch", "/var/lib/archdeb-cold-recovery/ready"])?;
        }
        println!(
            "{}",
            resume_configuration_with_mode(release, Configuration::Defaults, progress)?
        );
        let installed = qa_package(release, NAME)?;
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No recovered Ubuntu guest")?;
            assert_eq!(guest.exec(&["/usr/bin/cat", CONFIG])?.trim(), "value=local");
            let attempts = guest.exec(&["/usr/bin/cat", ATTEMPTS])?;
            assert!(attempts.lines().count() >= 3);
            assert!(attempts.lines().all(|line| line == "noninteractive"));
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());
            let after = guest.packages()?;
            let unchanged: Vec<_> = after
                .into_iter()
                .filter(|package| package.name != NAME)
                .collect();
            assert_eq!(unchanged, before);
        }
        assert!(recovery_releases()?.is_empty());
        println!(
            "Recovered the first installation without a viewer, preserved the local configuration, and left other packages untouched in {release}."
        );
        remove(&installed, progress)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires live publisher HTTPS, disposable Arch and a known older official .deb"]
    fn ubuntu_guest_publisher_update() -> Result<()> {
        let (_, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let archive = std::env::var_os("ARCH_DEB_UBUNTU_QA_PUBLISHER_DEB")
            .map(PathBuf::from)
            .context("Choose an older official package that still appears in its signed feed.")?;
        let mut paths = vec![archive];
        if let Some(dependency) = std::env::var_os("ARCH_DEB_UBUNTU_QA_PUBLISHER_DEP") {
            paths.push(PathBuf::from(dependency));
        }
        let review = review_files(&paths)?;
        let initial = &review.identities[0];
        println!("{}", install(&review, release, progress)?);
        let before = qa_package(release, &initial.name)?;
        assert_eq!(before.version, initial.version);
        assert!(before.publisher_verified);
        let publisher = before
            .publisher
            .as_deref()
            .context("The app was not linked to its verified publisher.")?;
        println!("Verified original Ubuntu publisher package {publisher}.");
        let PublisherCheck::Available(update) = check_publisher(&before)? else {
            anyhow::bail!("The verified publisher did not advertise a newer package.");
        };
        println!(
            "Approved signed publisher package {} from {}.",
            update.version, update.repository
        );
        println!(
            "{}",
            apply_publisher_update(&before, &update, Configuration::Defaults, progress)?
        );
        let upgraded = qa_package(release, &initial.name)?;
        assert_eq!(upgraded.version, update.version);
        assert!(matches!(
            check_publisher(&upgraded)?,
            PublisherCheck::Current
        ));
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("Open the upgraded publisher’s Ubuntu environment.")?;
            guest.refresh()?;
        }
        remove(&upgraded, progress)?;
        for dependency in review.identities.iter().skip(1) {
            remove(&qa_package(release, &dependency.name)?, progress)?;
        }
        assert!(installed()?.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the custom signed HTTPS fixture"]
    fn ubuntu_guest_custom_publisher_update() -> Result<()> {
        const NAME: &str = "archdeb-custom-publisher";
        const LEGACY: &str = "archdeb-custom-publisher-legacy";
        const V1: &str = "archdeb-custom-publisher_1.0-1_all.deb";
        let (fixture, release) = qa_fixture()?;
        let repo = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_REPO")?;
        let fingerprint = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_FINGERPRINT")?;
        let key_url = format!("{repo}/publisher-key.gpg");
        let source = Source::new(NAME, &repo, "stable", "main", &key_url, &fingerprint)?;
        let requests = || fs::read_to_string(fixture.join("https.log"));
        let progress = |message: &str| println!("{message}");
        let install_fixture = |variant: &str| -> Result<Package> {
            let review = review_files(&[fixture.join(variant).join(V1)])?;
            println!("{}", install(&review, release, progress)?);
            qa_package(release, NAME)
        };

        let hinted = install_fixture("hint")?;
        let hint = publisher_hint(&hinted)?.context("The archive hint was not retained.")?;
        assert_eq!(hint.repository, repo);
        assert_eq!(hint.suite, "stable");
        assert_eq!(hint.component, "main");
        assert!(hinted.publisher.is_none());
        assert!(matches!(
            check_publisher(&hinted)?,
            PublisherCheck::Unlinked
        ));
        assert!(!requests()?.contains("GET "));
        println!("Package hint was available with no publisher HTTPS requests.");
        remove(&hinted, progress)?;

        let tampered = install_fixture("tampered")?;
        let wrong = Source::new(NAME, &repo, "stable", "main", &key_url, &"0".repeat(40))?;
        assert!(configure_publisher(&tampered, wrong).is_err());
        let result = configure_publisher(&tampered, source.clone());
        assert!(matches!(
            result, Err(ref error) if format!("{error:#}").contains("differs from the package")
        ));
        assert!(qa_package(release, NAME)?.publisher.is_none());
        println!("Rejected a wrong signing fingerprint and altered archive bytes.");

        let before = install_fixture("packages")?;
        assert_eq!(before.version, "1.0-1");
        let PublisherCheck::Available(stale) = configure_publisher(&before, source.clone())? else {
            anyhow::bail!("The signed custom repository did not offer its upgrade.");
        };
        assert!(qa_package(release, NAME)?.publisher_verified);
        assert!(!stale.links_feed);
        assert_eq!(stale.version, "2.0-1");
        assert!(!requests()?.contains("GET /pool/"));

        let changed = install_fixture("tampered")?;
        assert!(!changed.publisher_verified);
        assert!(
            apply_publisher_update(&changed, &stale, Configuration::Defaults, progress).is_err()
        );
        assert!(!requests()?.contains("GET /pool/"));
        let original = install_fixture("packages")?;
        assert!(original.publisher_verified);
        let PublisherCheck::Available(update) = check_publisher(&original)? else {
            anyhow::bail!("The existing pin did not survive local package replacement.");
        };
        assert!(!requests()?.contains("GET /pool/"));
        println!(
            "Verified the exact original, preserved its pin on reinstall, and rejected stale approval."
        );

        let helper = review_files(&[fixture.join(format!("packages/{LEGACY}_1.0-1_all.deb"))])?;
        println!("{}", install(&helper, release, progress)?);
        let expected = [ubuntu_apt_plan::Removal {
            name: LEGACY.to_owned(),
            architecture: "all".to_owned(),
            version: "1.0-1".to_owned(),
        }];
        let cancel = |removals: &[ubuntu_apt_plan::Removal]| {
            assert_eq!(removals, expected);
            false
        };
        let canceled = apply_publisher_update_with_confirmation(
            &original,
            &update,
            Configuration::Defaults,
            Some(&cancel),
            progress,
        )
        .unwrap_err();
        assert!(canceled.is::<ubuntu_apt_plan::RemovalCancelled>());
        assert_eq!(qa_package(release, NAME)?, original);
        assert_eq!(qa_package(release, LEGACY)?.version, "1.0-1");
        assert_eq!(requests()?.matches("GET /pool/").count(), 1);
        println!(
            "Canceling the signed update kept the installed version, publisher verification, and conflicting helper."
        );

        let approve = |removals: &[ubuntu_apt_plan::Removal]| removals == expected;
        println!(
            "{}",
            apply_publisher_update_with_confirmation(
                &original,
                &update,
                Configuration::Defaults,
                Some(&approve),
                progress,
            )?
        );
        let after = qa_package(release, NAME)?;
        assert_eq!(after.version, "2.0-1");
        assert!(after.publisher_verified);
        assert!(qa_package(release, LEGACY).is_err());
        assert_eq!(requests()?.matches("GET /pool/").count(), 2);
        assert!(matches!(check_publisher(&after)?, PublisherCheck::Current));
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No Ubuntu guest after signed upgrade.")?;
            assert_eq!(
                guest
                    .exec(&[
                        "/usr/bin/cat",
                        "/usr/share/archdeb-custom-publisher/installed-payload"
                    ])?
                    .trim(),
                "signed upgrade"
            );
            // Pre-receipt imports can save a pin without making a claim about their bytes.
            ubuntu_publisher::forget(&state, &after)?;
        }
        let legacy = qa_package(release, NAME)?;
        assert!(matches!(
            configure_publisher(&legacy, source)?,
            PublisherCheck::Current
        ));
        let pinned = qa_package(release, NAME)?;
        assert_eq!(pinned.publisher.as_deref(), Some(repo.as_str()));
        assert!(!pinned.publisher_verified);
        println!(
            "Applied the signed upgrade with the approved removal and distinguished a legacy pin from authenticated installed bytes."
        );
        remove(&pinned, progress)?;
        assert!(installed()?.is_empty());
        assert!(publisher_hint(&pinned)?.is_none());
        assert_eq!(requests()?.matches("GET /pool/").count(), 2);
        Ok(())
    }

    #[test]
    #[ignore = "requires disposable Arch, rootless Podman and the custom signed HTTPS fixture"]
    fn ubuntu_guest_reinstall_fetches_exact_signed_original() -> Result<()> {
        const NAME: &str = "archdeb-custom-publisher";
        const ARCHIVE: &str = "archdeb-custom-publisher_1.0-1_all.deb";
        const PAYLOAD: &str = "/usr/share/archdeb-custom-publisher/installed-payload";

        let (fixture, release) = qa_fixture()?;
        let repo = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_REPO")?;
        let fingerprint = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_FINGERPRINT")?;
        let source = Source::new(
            NAME,
            &repo,
            "stable",
            "main",
            &format!("{repo}/publisher-key.gpg"),
            &fingerprint,
        )?;
        let progress = |message: &str| println!("{message}");
        let requests = || fs::read_to_string(fixture.join("https.log"));
        let local_archive = fixture.join("packages").join(ARCHIVE);
        let review = review_files(std::slice::from_ref(&local_archive))?;
        println!("{}", install(&review, release, progress)?);
        let package = qa_package(release, NAME)?;
        assert_eq!(package.version, "1.0-1");
        let PublisherCheck::Available(update) = configure_publisher(&package, source)? else {
            anyhow::bail!("The signed custom repository did not offer its newer release.");
        };
        assert_eq!(update.version, "2.0-1");
        let package = qa_package(release, NAME)?;
        assert!(package.publisher_verified);
        let cached = {
            let state = State::open_ubuntu(release)?;
            let archive = recovery_archives::installed(&state)?
                .into_iter()
                .find(|archive| archive.matches(&package))
                .context("The configured package has no original archive receipt.")?;
            state
                .directory()
                .join("recovery-archives")
                .join(format!("{}.deb", archive.digest))
        };
        fs::remove_file(&cached)?;
        assert!(reinstall_available(&package)?);
        let guest_exec = |args: &[&str]| -> Result<String> {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("The disposable Ubuntu environment is missing.")?;
            guest.exec(args)
        };
        guest_exec(&["/usr/bin/rm", "--", PAYLOAD])?;
        assert!(!requests()?.contains("GET /pool/"));
        println!(
            "{}",
            reinstall(&package, Configuration::Defaults, progress)?
        );
        assert_eq!(qa_package(release, NAME)?, package);
        assert_eq!(fs::read(&cached)?, fs::read(local_archive)?);
        assert_eq!(
            guest_exec(&["/usr/bin/cat", PAYLOAD])?.trim(),
            "signed original"
        );
        let after_remote = requests()?;
        assert_eq!(
            after_remote
                .matches(&format!("GET /pool/{ARCHIVE} "))
                .count(),
            1
        );
        assert_eq!(after_remote.matches("GET /pool/").count(), 1);
        println!(
            "Reinstalled the signed original 1.0-1 by digest; the newer archive was not fetched."
        );

        guest_exec(&["/usr/bin/rm", "--", PAYLOAD])?;
        println!(
            "{}",
            reinstall(&package, Configuration::Defaults, progress)?
        );
        assert_eq!(requests()?, after_remote);
        assert_eq!(
            guest_exec(&["/usr/bin/cat", PAYLOAD])?.trim(),
            "signed original"
        );
        assert!(guest_exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        assert!(recovery_releases()?.is_empty());
        println!(
            "The restored local cache reinstalled 1.0-1 without any publisher HTTPS requests."
        );
        Ok(())
    }

    pub(super) fn qa_fixture() -> Result<(PathBuf, Release)> {
        let (fixture, release) = qa_scoped_fixture()?;
        ensure!(
            !fixture.join("state").exists(),
            "Set XDG_STATE_HOME to a new state directory inside the QA fixture."
        );
        ensure!(
            installed()?.is_empty(),
            "The disposable environment already contains imports."
        );
        Ok((fixture, release))
    }

    fn qa_scoped_fixture() -> Result<(PathBuf, Release)> {
        ensure!(
            runtime_available(),
            "Use a disposable Arch system with Podman already installed."
        );
        let fixture = std::env::var_os("ARCH_DEB_UBUNTU_QA_FIXTURE")
            .map(PathBuf::from)
            .context("Set ARCH_DEB_UBUNTU_QA_FIXTURE to the disposable QA fixture directory.")?;
        let expected_state = fixture.join("state");
        ensure!(
            expected_state.is_absolute()
                && std::env::var_os("XDG_STATE_HOME").as_deref()
                    == Some(expected_state.as_os_str()),
            "Set XDG_STATE_HOME to the state directory inside the QA fixture."
        );
        let release = std::env::var("ARCH_DEB_UBUNTU_QA_RELEASE")
            .ok()
            .map(|release| release.parse::<Release>())
            .transpose()?
            .unwrap_or_default();
        Ok((fixture, release))
    }

    fn fixture_review(fixture: &Path) -> Result<Review> {
        review_files(&[
            fixture.join("packages/archdeb-parity-app_1.0-1_all.deb"),
            fixture.join("packages/archdeb-parity-helper_1.0-1_all.deb"),
        ])
    }

    fn qa_package(release: Release, name: &str) -> Result<Package> {
        installed()?
            .into_iter()
            .find(|package| package.release == release && package.name == name)
            .with_context(|| format!("{name} is missing in {release}"))
    }

    #[test]
    #[ignore = "requires rootless Podman, a disposable Arch system, and signed publisher dependency snapshots"]
    fn ubuntu_guest_publisher_dependencies() -> Result<()> {
        const APP: &str = "archdeb-custom-publisher";
        const COMPANION: &str = "archdeb-publisher-companion";
        const RUNTIME: &str = "archdeb-publisher-runtime";
        const SHADOW: &str = "archdeb-publisher-shadow";
        const APP_BIN: &str = "/usr/bin/archdeb-custom-publisher";
        const ORIGINAL: &str = "1.0-1";
        const UPGRADED: &str = "2.0-1";
        const COLLISION: &str = "9999.1-1";
        let (fixture, release) = qa_fixture()?;
        let repo = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_REPO")?;
        let fingerprint = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_FINGERPRINT")?;
        let source = Source::new(
            APP,
            &repo,
            "stable",
            "main",
            &format!("{repo}/publisher-key.gpg"),
            &fingerprint,
        )?;
        let progress = |message: &str| println!("{message}");
        let requests = || fs::read_to_string(fixture.join("https.log"));
        let live_feed = fixture.join("feed-v2");
        ensure!(
            fs::read_link(&live_feed)? == Path::new("feed-v1"),
            "Start the disposable HTTPS publisher with its feed-v1 snapshot."
        );
        ensure!(
            live_feed
                .join(format!("pool/{SHADOW}_{ORIGINAL}_all.deb"))
                .is_file(),
            "Build the disposable publisher fixture with the distro replacement probe."
        );
        let activate = |snapshot: &str| -> Result<()> {
            ensure!(
                fixture.join(snapshot).is_dir(),
                "Missing publisher QA snapshot {snapshot}."
            );
            let temporary = fixture.join("feed-next");
            std::os::unix::fs::symlink(snapshot, &temporary)?;
            fs::rename(temporary, &live_feed)?;
            Ok(())
        };
        let verify_bundle = |version: &str| -> Result<String> {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No Ubuntu test guest for the signed dependency bundle.")?;
            let packages = guest.packages()?;
            for name in [APP, COMPANION, RUNTIME] {
                assert!(
                    packages
                        .iter()
                        .any(|package| package.name == name && package.version == version)
                );
            }
            assert!(packages.iter().all(|package| package.name != SHADOW));
            assert_eq!(
                guest.exec(&[APP_BIN])?,
                format!(
                    "publisher app {version}\npublisher companion {version}\npublisher runtime {version}\n"
                ),
            );
            let automatic = guest.exec(&["/usr/bin/apt-mark", "showauto", COMPANION, RUNTIME])?;
            assert_eq!(
                automatic.lines().collect::<BTreeSet<_>>(),
                BTreeSet::from([COMPANION, RUNTIME])
            );
            let policy = guest.exec(&[
                "/usr/bin/apt-cache",
                "policy",
                APP,
                COMPANION,
                RUNTIME,
                "bash",
            ])?;
            assert!(
                !policy.contains(&repo),
                "Unexpected persistent publisher source: {policy}"
            );
            assert!(
                !policy.contains(COLLISION),
                "Unexpected publisher bash candidate: {policy}"
            );
            if version == ORIGINAL {
                assert!(
                    !policy.contains(UPGRADED),
                    "Unexpected publisher app or companion candidate: {policy}"
                );
            }
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
            let bash = packages
                .iter()
                .find(|package| package.name == "bash")
                .context("The Ubuntu bash package was removed.")?;
            assert_ne!(bash.version, COLLISION);
            Ok(bash.version.clone())
        };

        let review = review_files(&[fixture.join(format!("packages/{APP}_{ORIGINAL}_all.deb"))])?;
        let error = install(&review, release, progress)
            .expect_err("Ubuntu installed a publisher-only dependency without approval.");
        assert!(format!("{error:#}").contains(COMPANION), "{error:#}");
        assert!(installed()?.is_empty());
        assert!(!requests()?.contains("GET /pool/"));
        println!("Blocked the unapproved publisher dependency before installation.");

        println!(
            "{}",
            install_with_publisher_dependencies(
                &review,
                release,
                Configuration::Defaults,
                PublisherDependencies::Explicit(Box::new(source)),
                None,
                progress,
            )?
        );
        let original = qa_package(release, APP)?;
        assert_eq!(original.version, ORIGINAL);
        assert!(original.publisher_verified);
        verify_bundle(ORIGINAL)?;
        let initial_downloads = requests()?;
        for name in [COMPANION, RUNTIME] {
            assert!(initial_downloads.contains(&format!("GET /pool/{name}_{ORIGINAL}_all.deb")));
        }
        println!(
            "Installed and ran the signed publisher app and two levels of automatic dependencies."
        );

        activate("snapshot-v2")?;
        verify_bundle(ORIGINAL)?;
        println!("{}", update(release, progress)?);
        let distro_bash = verify_bundle(ORIGINAL)?;
        assert_eq!(original, qa_package(release, APP)?);
        println!("A normal signed Ubuntu update did not see the publisher's newer packages.");

        let PublisherCheck::Available(upgrade) = check_publisher(&original)? else {
            anyhow::bail!("The signed publisher did not offer the expected upgrade.");
        };
        assert_eq!(upgrade.version, UPGRADED);
        let error = apply_publisher_update(&original, &upgrade, Configuration::Defaults, progress)
            .expect_err("A publisher update used the unapproved dependencies.");
        assert!(format!("{error:#}").contains(COMPANION), "{error:#}");
        assert_eq!(verify_bundle(ORIGINAL)?, distro_bash);

        activate("feed-tampered")?;
        let error = apply_publisher_update_with_dependencies(
            &original,
            &upgrade,
            Configuration::Defaults,
            true,
            None,
            progress,
        )
        .expect_err("A same-size companion with an invalid signed digest was installed.");
        assert!(
            format!("{error:#}").contains("SHA-256 differs from signed metadata"),
            "{error:#}"
        );
        assert_eq!(original, qa_package(release, APP)?);
        assert_eq!(verify_bundle(ORIGINAL)?, distro_bash);
        assert!(recovery_releases()?.is_empty());
        println!(
            "Rejected the tampered companion SHA-256 and preserved the entire installed bundle."
        );

        activate("snapshot-v2")?;
        println!(
            "{}",
            apply_publisher_update_with_dependencies(
                &original,
                &upgrade,
                Configuration::Defaults,
                true,
                None,
                progress,
            )?
        );
        let updated = qa_package(release, APP)?;
        assert_eq!(updated.version, UPGRADED);
        assert!(updated.publisher_verified);
        assert_eq!(verify_bundle(UPGRADED)?, distro_bash);
        assert!(matches!(
            check_publisher(&updated)?,
            PublisherCheck::Current
        ));
        let downloads = requests()?;
        for name in [COMPANION, RUNTIME] {
            assert!(downloads.contains(&format!("GET /pool/{name}_{UPGRADED}_all.deb")));
        }
        assert!(!downloads.contains("GET /pool/bash_"));
        assert!(!downloads.contains(&format!("GET /pool/{SHADOW}_")));
        println!(
            "Upgraded the signed publisher bundle and kept both publisher bash candidates out of the guest."
        );

        println!("{}", remove(&updated, progress)?);
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No Ubuntu test guest for cleanup.")?;
            let packages = guest.packages()?;
            assert!(packages.iter().all(|package| package.name != APP));
            for name in [COMPANION, RUNTIME] {
                if packages.iter().any(|package| package.name == name) {
                    guest.apt_remove(name)?;
                }
            }
            assert!(
                guest
                    .packages()?
                    .iter()
                    .all(|package| ![APP, COMPANION, RUNTIME].contains(&package.name.as_str()))
            );
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        }
        assert!(installed()?.is_empty());
        assert!(recovery_releases()?.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman, a disposable Arch system, and two signed publisher HTTPS fixtures"]
    fn ubuntu_guest_batch_publisher_dependencies() -> Result<()> {
        const ALPHA: &str = "archdeb-batch-alpha";
        const BETA: &str = "archdeb-batch-beta";
        const LOCAL: &str = "archdeb-batch-local";
        const SHARED: &str = "archdeb-batch-shared";
        const VERSION: &str = "1.0-1";
        const COMPANIONS: [&str; 4] = [
            "archdeb-batch-alpha-companion",
            "archdeb-batch-alpha-runtime",
            "archdeb-batch-beta-companion",
            "archdeb-batch-beta-runtime",
        ];
        let (fixture, release) = qa_fixture()?;
        let progress = |message: &str| println!("{message}");
        let source = |publisher: &str, package: &str| {
            let directory = fixture.join(publisher);
            let url = fs::read_to_string(directory.join("publisher-url"))?;
            let fingerprint = fs::read_to_string(directory.join("publisher-fingerprint"))?;
            let url = url.trim();
            Source::new(
                package,
                url,
                "stable",
                "main",
                &format!("{url}/publisher-key.gpg"),
                fingerprint.trim(),
            )
        };
        let requests =
            |publisher: &str| fs::read_to_string(fixture.join(publisher).join("https.log"));
        let alpha = source("alpha", ALPHA)?;
        let beta = source("beta", BETA)?;
        assert_ne!(alpha.repository, beta.repository);
        assert_ne!(alpha.fingerprint, beta.fingerprint);
        let review = review_files(&[
            fixture.join(format!("alpha/packages/{ALPHA}_{VERSION}_all.deb")),
            fixture.join(format!("local/{LOCAL}_{VERSION}_all.deb")),
            fixture.join(format!("beta/packages/{BETA}_{VERSION}_all.deb")),
        ])?;

        let approve = |index, feed| (index, PublisherSourceApproval::Explicit(Box::new(feed)));
        let wrong = PublisherDependencies::Batch(vec![approve(0, source("beta", ALPHA)?)]);
        let error = install_with_publisher_dependencies(
            &review,
            release,
            Configuration::Defaults,
            wrong,
            None,
            progress,
        )
        .expect_err("A different publisher's signed archive authorized the batch.");
        assert!(
            format!("{error:#}").contains("does not match the approved publisher’s signed package"),
            "{error:#}"
        );
        assert!(installed()?.is_empty());
        for publisher in ["alpha", "beta"] {
            assert!(!requests(publisher)?.contains("GET /pool/"));
        }
        println!(
            "Rejected beta's different signed bytes for the reviewed alpha package before installing the batch."
        );

        let approvals =
            PublisherDependencies::Batch(vec![approve(0, alpha.clone()), approve(2, beta.clone())]);
        println!(
            "{}",
            install_with_publisher_dependencies(
                &review,
                release,
                Configuration::Defaults,
                approvals,
                None,
                progress,
            )?
        );
        for source in [&alpha, &beta] {
            let package = qa_package(release, &source.package)?;
            assert_eq!(package.version, VERSION);
            assert_eq!(
                package.publisher.as_deref(),
                Some(source.repository.as_str())
            );
            assert!(package.publisher_verified);
            assert!(matches!(
                check_publisher(&package)?,
                PublisherCheck::Current
            ));
        }
        let local = qa_package(release, LOCAL)?;
        assert_eq!(local.version, VERSION);
        assert!(local.publisher.is_none() && !local.publisher_verified);
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No Ubuntu guest for the multi-publisher transaction.")?;
            for (label, app) in [("alpha", ALPHA), ("beta", BETA)] {
                assert_eq!(
                    guest.exec(&[&format!("/usr/bin/{app}")])?,
                    format!(
                        "{label} app {VERSION}\n{label} companion {VERSION}\n{label} runtime {VERSION}\n"
                    )
                );
            }
            assert_eq!(
                guest.exec(&["/usr/bin/archdeb-batch-local"])?,
                "ordinary local file 1.0-1\n"
            );
            let packages = guest.packages()?;
            assert!(packages.iter().all(|package| package.name != SHARED));
            let auto_args: Vec<_> = ["/usr/bin/apt-mark", "showauto"]
                .into_iter()
                .chain(COMPANIONS)
                .collect();
            let automatic = guest.exec(&auto_args)?;
            assert_eq!(
                automatic.lines().collect::<BTreeSet<_>>(),
                BTreeSet::from(COMPANIONS)
            );
            let history = guest.exec(&["/usr/bin/cat", "/var/log/apt/history.log"])?;
            let transaction = history
                .lines()
                .rev()
                .find(|line| line.starts_with("Install: "))
                .context("APT did not record the batch installation.")?;
            for name in [ALPHA, BETA, LOCAL].into_iter().chain(COMPANIONS) {
                assert!(
                    transaction.contains(&format!("{name}:")),
                    "{name} was missing from one APT transaction: {transaction}"
                );
            }
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
            println!(
                "The three reviewed applications and both signed dependency chains used one APT transaction."
            );
        }

        for (publisher, own, other) in [("alpha", ALPHA, BETA), ("beta", BETA, ALPHA)] {
            let log = requests(publisher)?;
            for role in ["companion", "runtime"] {
                assert!(log.contains(&format!("GET /pool/{own}-{role}_{VERSION}_all.deb")));
            }
            assert!(!log.contains(&format!("GET /pool/{other}")));
            assert!(!log.contains(&format!("GET /pool/{SHARED}_")));
        }
        println!(
            "Both feeds supplied only their own dependencies, and the ambiguous recommendation was neither downloaded nor installed."
        );

        for name in [ALPHA, BETA, LOCAL] {
            println!("{}", remove(&qa_package(release, name)?, progress)?);
        }
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No Ubuntu guest for batch test cleanup.")?;
            let packages = guest.packages()?;
            for name in COMPANIONS {
                if packages.iter().any(|package| package.name == name) {
                    guest.apt_remove(name)?;
                }
            }
            assert!(
                guest
                    .packages()?
                    .iter()
                    .all(|package| !COMPANIONS.contains(&package.name.as_str()))
            );
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        }
        assert!(installed()?.is_empty());
        assert!(recovery_releases()?.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires rootless Podman and the signed disposable per-app APT update fixture"]
    fn ubuntu_guest_signed_apt_app_update() -> Result<()> {
        const APP: &str = "archdeb-ubuntu-app-update";
        const DATA: &str = "archdeb-ubuntu-app-data";
        const UNRELATED: &str = "archdeb-ubuntu-app-unrelated";
        const SOURCE: &str = "archdeb-ubuntu-app-source";
        const REPOSITORY: &str = "/usr/share/archdeb-ubuntu-app-update/archive";
        const ORIGINAL: &str = "1.0-1";
        const PREVIEWED: &str = "2.0-1";
        const NEWEST: &str = "3.0-1";
        let (fixture, release) = qa_fixture()?;
        let architecture = Architecture::native()?.as_str();
        let progress = |message: &str| println!("{message}");
        let review = review_files(&[
            fixture.join(format!("packages/{APP}_{ORIGINAL}_{architecture}.deb")),
            fixture.join(format!("packages/{DATA}_{ORIGINAL}_{architecture}.deb")),
            fixture.join(format!("packages/{UNRELATED}_{ORIGINAL}_all.deb")),
            fixture.join(format!("packages/{SOURCE}_{ORIGINAL}_all.deb")),
        ])?;
        println!("{}", install(&review, release, progress)?);
        let original = qa_package(release, APP)?;
        let original_data = qa_package(release, DATA)?;
        let unrelated = qa_package(release, UNRELATED)?;
        assert_eq!(
            (original.version.as_str(), original.architecture.as_str()),
            (ORIGINAL, architecture)
        );
        assert_eq!(unrelated.version, ORIGINAL);
        assert!(matches!(
            check_publisher(&original)?,
            PublisherCheck::Unlinked
        ));
        let mut stale_selection = original.clone();
        stale_selection.version = "0.9-1".into();
        let [first, stale, other]: [Result<Option<String>>; 3] = check_apt_updates(
            release,
            &[&original, &stale_selection, &unrelated],
            progress,
        )?
        .try_into()
        .map_err(|rows: Vec<_>| {
            anyhow::anyhow!("Expected three app results, got {}.", rows.len())
        })?;
        let first = first?.context("The signed v2 snapshot did not offer an app update.")?;
        assert_eq!(first, PREVIEWED);
        assert!(
            format!("{:#}", stale.expect_err("The stale selection was checked."))
                .contains("changed")
        );
        assert_eq!(other?.as_deref(), Some(PREVIEWED));
        println!(
            "The configured signed APT repository offered an update for each unlinked application."
        );

        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable Ubuntu environment.")?;
            guest.exec(&[
                "/bin/sh",
                "-ec",
                r#"cd -- "$1"
test "$(readlink current)" = v2
ln -s v3 .next
mv -Tf -- .next current
manifest=v3/dists/stable/InRelease
mv -- "$manifest" "$manifest.good"
printf '%s\n' 'invalid signed APT metadata' > "$manifest""#,
                "archdeb-qa",
                REPOSITORY,
            ])?;
        }
        let invalid = apply_apt_update(&original, &first, Configuration::Defaults, None, progress);
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable Ubuntu environment to restore the signed snapshot.")?;
            let manifest = format!("{REPOSITORY}/v3/dists/stable/InRelease");
            guest.exec(&["/usr/bin/mv", "--", &format!("{manifest}.good"), &manifest])?;
        }
        let error = invalid
            .expect_err("An invalid repository signature authorized the application update.");
        assert!(format!("{error:#}").contains("InRelease"), "{error:#}");
        assert_eq!(qa_package(release, APP)?, original);
        assert_eq!(qa_package(release, DATA)?, original_data);
        assert_eq!(qa_package(release, UNRELATED)?, unrelated);
        println!("Rejected invalid signed metadata before applying the app update.");

        let stale = apply_apt_update(&original, &first, Configuration::Defaults, None, progress)
            .expect_err("The stale approved app version was applied after the signed APT candidate changed.");
        let diagnostic = format!("{stale:#}");
        assert!(
            diagnostic.contains("changed") || diagnostic.contains("no longer"),
            "{diagnostic}"
        );
        assert_eq!(qa_package(release, APP)?, original);
        assert_eq!(qa_package(release, DATA)?, original_data);
        assert_eq!(qa_package(release, UNRELATED)?, unrelated);
        assert!(recovery_releases()?.is_empty());
        println!(
            "A changed signed candidate invalidated the stale approval before installing anything."
        );

        let latest = check_apt_update(&original, progress)?
            .context("The signed v3 snapshot did not offer an app update.")?;
        assert_eq!(latest, NEWEST);
        println!(
            "{}",
            apply_apt_update(&original, &latest, Configuration::Defaults, None, progress)?
        );
        let upgraded = qa_package(release, APP)?;
        assert_eq!(
            (upgraded.version.as_str(), upgraded.architecture.as_str()),
            (NEWEST, architecture)
        );
        assert!(upgraded.publisher.is_none() && !upgraded.publisher_verified);
        let data = qa_package(release, DATA)?;
        assert_eq!(data.version, PREVIEWED);
        assert!(reinstall_available(&upgraded)?);
        assert!(reinstall_available(&data)?);
        assert_eq!(qa_package(release, UNRELATED)?, unrelated);
        assert!(check_apt_update(&upgraded, progress)?.is_none());
        assert_eq!(
            check_apt_update(&unrelated, progress)?.as_deref(),
            Some(PREVIEWED)
        );
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable guest after the signed app upgrade.")?;
            assert_eq!(data.architecture, architecture);
            for (name, version) in [(APP, NEWEST), (DATA, PREVIEWED), (UNRELATED, ORIGINAL)] {
                assert_eq!(
                    guest.exec(&["/usr/bin/cat", &format!("/usr/share/{name}/payload")])?,
                    format!("{name} {version}\n"),
                );
            }
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
            guest.exec(&["/usr/bin/rm", "--", &format!("/usr/share/{DATA}/payload")])?;
        }
        println!("{}", reinstall(&data, Configuration::Defaults, progress)?);
        println!(
            "APT upgraded the approved app and its managed dependency, and the retained dependency archive supports exact offline reinstall."
        );

        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable guest after the exact offline reinstall.")?;
            assert_eq!(
                guest.exec(&["/usr/bin/cat", &format!("/usr/share/{DATA}/payload")])?,
                format!("{DATA} {PREVIEWED}\n")
            );
        }
        for name in [APP, DATA, UNRELATED, SOURCE] {
            println!("{}", remove(&qa_package(release, name)?, progress)?);
        }
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No disposable guest for cleanup.")?;
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        }
        assert!(installed()?.is_empty());
        assert!(recovery_releases()?.is_empty());
        Ok(())
    }
}
