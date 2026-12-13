use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(test)]
use tempfile::tempdir;
use tempfile::{NamedTempFile, tempdir_in};

use crate::deb::{self, Deb};
use crate::local_payload;
use crate::pack::{self, NativeArchitecture, NativePackage};
use crate::publisher_updates::{InstalledPublisher, verified_installed_publisher};
use crate::vendor_profile;
use crate::vscode::{Pacman, State};

pub(crate) use crate::publisher_updates::{
    DiscoveredFeed, FeedDiscovery, Update, UpdateCheck, apply_update, check_update, configure_feed,
};

const PACMAN: &str = "/usr/bin/pacman";
const PREFIX: &str = "arch-deb-local-";
const RECORDS: &str = "usr/share/arch-deb/local";
const MAX_LOCAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub name: String,
    pub title: String,
    pub version: String,
    pub architecture: String,
    pub publisher: Option<String>,
}

impl Identity {
    pub(crate) fn uses_vscode_profile(&self, root: Option<&Path>) -> bool {
        self.name == "code"
            && self.architecture == "amd64"
            && crate::vscode::native_desktop_profile_available(root)
    }
}

pub(crate) struct Review {
    pub identity: Identity,
    source: SourceStamp,
    pub installed: Option<String>,
    pub existing: Option<String>,
    pub blocked: Option<String>,
    pub(crate) mozilla_snap_transition: Option<crate::publisher_catalog::MozillaApp>,
    arch_installed: bool,
    requires_ubuntu: bool,
}

impl Review {
    pub(crate) fn requires_ubuntu(&self) -> bool {
        self.requires_ubuntu
    }

    pub(crate) fn has_arch_installation(&self) -> bool {
        self.arch_installed
    }

    pub(crate) fn verify_source(&self, path: &Path) -> Result<()> {
        ensure!(
            SourceStamp::read(&open_deb(path)?)? == self.source,
            "The selected .deb changed during review. Open it again before installing."
        );
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct UbuntuPayloadFallback(String);

impl fmt::Display for UbuntuPayloadFallback {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(&self.0)
    }
}

impl std::error::Error for UbuntuPayloadFallback {}

enum NativeBlock {
    Compatibility(Error),
    Policy(Error),
}

impl NativeBlock {
    fn into_error(self) -> Error {
        match self {
            Self::Compatibility(error) | Self::Policy(error) => error,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceStamp {
    device: u64,
    inode: u64,
    pub(crate) bytes: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl SourceStamp {
    pub(crate) fn read(file: &File) -> Result<Self> {
        let metadata = file.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

pub(crate) fn identify(path: &Path) -> Result<Identity> {
    Ok(identity(&deb::inspect_file(open_deb(path)?)?))
}

pub(crate) fn review(root: Option<&Path>, path: &Path) -> Result<Review> {
    let pacman = Pacman::desktop(root)?;
    let input = open_deb(path)?;
    let source = SourceStamp::read(&input)?;
    let package = deb::read_file(input.try_clone()?)?;
    ensure!(
        SourceStamp::read(&input)? == source,
        "The selected .deb changed during review. Open it again before installing."
    );
    let identity = identity(&package);
    let packages = installed_packages(&pacman)?;
    let installed =
        managed_from(&pacman, &identity.name, &packages)?.map(|(identity, _)| identity.version);
    let existing = if installed.is_none() {
        existing_provider(&pacman, &identity.name)?
    } else {
        None
    };
    let native_chatgpt = identity.name == "chatgpt"
        && installed.is_none()
        && crate::native_chatgpt::installed(&pacman)?.is_some();
    let arch_installed = installed.is_some()
        || existing.is_some()
        || native_chatgpt
        || package_versions(&packages).any(|(name, _)| name == identity.name);
    let block = native_block(
        &package,
        installed.as_deref(),
        native_chatgpt,
        std::env::consts::ARCH,
    );
    let requires_ubuntu = recommend_ubuntu(&package, block.as_ref(), arch_installed);
    let blocked = block.map(|block| format!("{:#}", block.into_error()));
    let mozilla_snap_transition = crate::publisher_catalog::mozilla_snap_transition(
        &package.name,
        &package.version,
        &package.fields,
    );
    Ok(Review {
        identity,
        source,
        installed,
        existing,
        blocked,
        mozilla_snap_transition,
        arch_installed,
        requires_ubuntu,
    })
}

fn native_block(
    package: &Deb,
    installed: Option<&str>,
    native_chatgpt: bool,
    host: &str,
) -> Option<NativeBlock> {
    dependencies(package, host)
        .and_then(|_| {
            native_install_policy(package, installed, native_chatgpt).map_err(NativeBlock::Policy)
        })
        .err()
}

fn native_install_policy(
    package: &Deb,
    installed: Option<&str>,
    native_chatgpt: bool,
) -> Result<()> {
    ensure!(
        !native_chatgpt,
        "ChatGPT is already installed from OpenAI's Arch repository. Select it in the installed apps list and choose Update."
    );
    if let Some(current) = installed {
        downgrade(&package.version, current)?;
    }
    Ok(())
}

fn recommend_ubuntu(package: &Deb, block: Option<&NativeBlock>, arch_installed: bool) -> bool {
    !arch_installed
        && matches!(block, Some(NativeBlock::Compatibility(_)))
        && crate::ubuntu::valid_package_name(&package.name)
        && crate::ubuntu_release::Architecture::native().is_ok_and(|native| {
            crate::ubuntu::supported_package_architecture(native, &package.architecture)
        })
}

fn existing_provider(pacman: &Pacman, name: &str) -> Result<Option<String>> {
    if name == "code" {
        return pacman.file_provider("usr/bin/code");
    }
    let Some(profile) = vendor_profile::get(name) else {
        return Ok(None);
    };
    Ok(pacman
        .file_provider(profile.layout.desktop_entry)?
        .filter(|owner| owner != &format!("{PREFIX}{name}")))
}

pub(crate) fn removable_provider(review: &Review) -> Option<&str> {
    let profile = vendor_profile::get(&review.identity.name)?;
    review
        .existing
        .as_deref()
        .filter(|owner| *owner == profile.existing_package && review.blocked.is_none())
}

pub(crate) fn remove_existing(root: Option<&Path>, path: &Path, selected: &Review) -> Result<()> {
    let pacman = Pacman::desktop(root)?;
    let _lock = State::open_local(pacman.root.as_deref())?;
    let owner =
        removable_provider(selected).context("The existing package cannot be removed here.")?;
    let current = review(root, path)?;
    ensure!(
        current.source == selected.source && removable_provider(&current) == Some(owner),
        "The existing installation or the selected file changed. Review the file again."
    );
    pacman.mutate_desktop(&["-R".as_ref(), "--".as_ref(), owner.as_ref()])?;
    ensure!(
        existing_provider(&pacman, &selected.identity.name)?.is_none(),
        "The existing application files are still present."
    );
    Ok(())
}

pub(crate) fn install(
    root: Option<&Path>,
    path: &Path,
    review: &Review,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        review.blocked.is_none() && review.existing.is_none(),
        "Review this package's compatibility before installing."
    );
    install_approved(root, path, Approval::Local(review, None), progress)
}

pub(crate) fn discover_feed(
    root: Option<&Path>,
    path: &Path,
    review: &Review,
) -> Result<FeedDiscovery> {
    crate::publisher_updates::discover_feed(root, &review.identity, review.source.bytes, || {
        let input = open_deb(path)?;
        ensure!(
            SourceStamp::read(&input)? == review.source,
            "The selected file changed after review."
        );
        let mut digest = Sha256::new();
        let bytes = std::io::copy(
            &mut (&input).take(review.source.bytes.saturating_add(1)),
            &mut digest,
        )?;
        ensure!(
            bytes == review.source.bytes && SourceStamp::read(&input)? == review.source,
            "The selected file changed during publisher verification."
        );
        Ok(format!("{:x}", digest.finalize()))
    })
}

pub(crate) fn install_discovered(
    root: Option<&Path>,
    path: &Path,
    review: &Review,
    feed: Option<&DiscoveredFeed>,
    progress: impl Fn(&str),
) -> Result<String> {
    let Some(feed) = feed else {
        return install(root, path, review, progress);
    };
    ensure!(
        review.blocked.is_none() && review.existing.is_none(),
        "Review this package's compatibility before installing."
    );
    install_approved(root, path, Approval::Local(review, Some(feed)), progress)
}

pub(crate) fn install_publisher(
    root: Option<&Path>,
    path: &Path,
    update: PublisherInstall<'_>,
    progress: impl Fn(&str),
) -> Result<String> {
    install_approved(root, path, Approval::Publisher(update), progress)
}

#[derive(Clone, Copy)]
pub(crate) struct PublisherInstall<'a> {
    pub name: &'a str,
    pub architecture: &'a str,
    pub from_version: &'a str,
    pub from_sha256: &'a str,
    pub version: &'a str,
    pub sha256: &'a str,
}

enum Approval<'a> {
    Local(&'a Review, Option<&'a DiscoveredFeed>),
    Publisher(PublisherInstall<'a>),
}

fn install_approved(
    root: Option<&Path>,
    path: &Path,
    approval: Approval<'_>,
    progress: impl Fn(&str),
) -> Result<String> {
    let pacman = Pacman::desktop(root)?;
    let state = State::open_local(pacman.root.as_deref())?;
    let (name, version, debian_architecture) = match approval {
        Approval::Local(review, _) => (
            review.identity.name.as_str(),
            review.identity.version.as_str(),
            review.identity.architecture.as_str(),
        ),
        Approval::Publisher(update) => (update.name, update.version, update.architecture),
    };
    let previous = managed(&pacman, name)?;
    if let Approval::Publisher(update) = approval {
        require_publisher_current(&pacman, previous.as_ref(), update)?;
    }
    let work =
        tempdir_in(state.directory()).context("Prepare the private native package directory")?;
    let mut staged = NamedTempFile::new_in(work.path())?;
    progress("Verifying the reviewed package file.");
    let digest = stage(path, staged.as_file_mut(), &approval)?;
    let package = deb::read_file(staged.reopen()?)?;
    let identity = identity(&package);
    ensure!(
        identity.name == name
            && identity.version == version
            && identity.architecture == debian_architecture,
        "The selected .deb no longer matches the reviewed package."
    );
    let discovered = match approval {
        Approval::Local(_, feed) => feed,
        Approval::Publisher(_) => None,
    };
    if let Some(feed) = discovered {
        feed.require_match(&state, &identity, &digest)?;
    }
    let (architecture, deps) =
        dependencies(&package, std::env::consts::ARCH).map_err(NativeBlock::into_error)?;
    if let Some((installed, _)) = &previous {
        downgrade(&identity.version, &installed.version)?;
    }
    let revision = previous
        .as_ref()
        .map_or(0, |(_, revision)| *revision)
        .checked_add(1)
        .context("native package revision is exhausted")?;
    let native = format!("{PREFIX}{}", identity.name);
    let version = format!("{revision}-1");
    let desc = identity
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut extra = String::new();
    for dep in deps {
        writeln!(extra, "depend = {dep}")?;
    }
    writeln!(extra, "xdata = deb-sha256={digest}")?;
    let record_path = native_record_path(&identity.name);
    let record = serde_json::to_vec(&InstalledRecord {
        identity: identity.clone(),
        sha256: Some(digest),
    })?;
    progress("Preparing the native Arch package.");
    let prepared = pack::write_package(
        NativePackage {
            architecture,
            name: &native,
            version: &version,
            deb_version: &identity.version,
            description: &desc,
            url: "",
            extra: &extra,
        },
        work.path(),
        |output, mtree| {
            let size = local_payload::copy_payload(
                package.data,
                &identity.name,
                architecture,
                output,
                mtree,
            )?;
            crate::vscode_payload::append_file(
                output,
                mtree,
                &record_path,
                record.len() as u64,
                0o644,
                record.as_slice(),
            )?;
            Ok(size + record.len() as u64)
        },
    );
    let archive = match prepared {
        Ok(archive) => archive,
        Err(error) => {
            if let Approval::Local(review, _) = approval
                && error.is::<local_payload::NativePayloadIncompatible>()
                && root.is_none()
                && previous.is_none()
                && can_offer_payload_fallback(path, review)?
            {
                return Err(UbuntuPayloadFallback(error.to_string()).into());
            }
            return Err(error);
        }
    };
    let current = managed(&pacman, &identity.name)?;
    ensure!(
        current.as_ref().map(|(_, revision)| revision)
            == previous.as_ref().map(|(_, revision)| revision),
        "The installed package changed while preparing this file. Review it again."
    );
    if let Approval::Publisher(update) = approval {
        require_publisher_current(&pacman, current.as_ref(), update)?;
    }
    progress("Waiting for administrator approval and pacman.");
    pacman.mutate_desktop(&["-U".as_ref(), "--".as_ref(), archive.as_os_str()])?;
    ensure!(
        managed(&pacman, &identity.name)?.is_some_and(|(_, installed)| installed == revision),
        "Pacman did not finish installing the reviewed package."
    );
    let message = format!("{} {} is installed.", identity.title, identity.version);
    if let Some(feed) = discovered {
        return Ok(match feed.remember(&state) {
            Ok(()) => format!(
                "{message} Updates are linked to {}’s signed feed.",
                feed.publisher
            ),
            Err(error) => format!("{message} The verified feed could not be saved. {error:#}"),
        });
    }
    Ok(message)
}

fn can_offer_payload_fallback(path: &Path, approved: &Review) -> Result<bool> {
    let identity = &approved.identity;
    if approved.has_arch_installation()
        || vendor_profile::get(&identity.name).is_some()
        || crate::publisher_feed::builtin(&identity.name).is_some()
        || !crate::ubuntu_release::Architecture::native().is_ok_and(|native| {
            crate::ubuntu::supported_package_architecture(native, &identity.architecture)
        })
    {
        return Ok(false);
    }
    approved.verify_source(path)?;
    // A native installation may have appeared while we were reading the archive.
    let current = review(None, path)?;
    approved.verify_source(path)?;
    Ok(!current.has_arch_installation() && current.blocked.is_none())
}

fn require_publisher_current(
    pacman: &Pacman,
    current: Option<&(Identity, u64)>,
    update: PublisherInstall<'_>,
) -> Result<()> {
    let (installed, revision) = current.context("The app is no longer installed.")?;
    ensure!(
        installed.version == update.from_version
            && debian_cmp(update.version, &installed.version) == Ordering::Greater
            && digest_for(pacman, update.name, *revision)?.as_deref() == Some(update.from_sha256),
        "The installed release changed while preparing the update. Check again."
    );
    Ok(())
}

fn stage(path: &Path, staged: &mut File, approval: &Approval<'_>) -> Result<String> {
    let input = open_deb(path)?;
    let source = SourceStamp::read(&input)?;
    if let Approval::Local(review, _) = approval {
        ensure!(
            source == review.source,
            "The selected .deb changed after review. Open it again before installing."
        );
    }
    let digest = copy_deb(&input, source, staged)?;
    if let Approval::Publisher(update) = approval {
        ensure!(
            digest == update.sha256,
            "The staged package differs from the publisher’s signed package index."
        );
    }
    Ok(digest)
}

pub(crate) fn copy_deb(input: &File, source: SourceStamp, staged: &mut File) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 256 * 1024];
    let mut bounded = input.take(source.bytes.saturating_add(1));
    let mut bytes = 0;
    loop {
        let count = bounded.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        let chunk = &buffer[..count];
        staged.write_all(chunk)?;
        digest.update(chunk);
    }
    ensure!(
        bytes == source.bytes && SourceStamp::read(input)? == source,
        "The selected .deb changed while preparing it. Open it again before installing."
    );
    Ok(format!("{:x}", digest.finalize()))
}

pub(crate) fn remove(root: Option<&Path>, name: &str) -> Result<String> {
    let pacman = Pacman::desktop(root)?;
    let _lock = State::open_local(pacman.root.as_deref())?;
    let (identity, _) = managed(&pacman, name)?.context("This package is no longer installed.")?;
    remove_managed(&pacman, &identity)
}

pub(crate) fn remove_from_menu(review: &crate::native_menu::Removal) -> Result<String> {
    let crate::native_menu::Owner::Local(name) = &review.target.owner else {
        anyhow::bail!("Invalid Arch DEB package review.");
    };
    let pacman = Pacman::desktop(None)?;
    let _lock = State::open_local(None)?;
    let (identity, revision) =
        managed(&pacman, name)?.context("This package is no longer installed.")?;
    review.require_current(&pacman, &revision.to_string())?;
    remove_managed(&pacman, &identity)
}

pub(crate) fn menu_installation(pacman: &Pacman, name: &str) -> Result<(String, String)> {
    let (identity, revision) =
        managed(pacman, name)?.context("This package is no longer installed.")?;
    Ok((identity.title, revision.to_string()))
}

pub(crate) fn native_package_name(name: &str) -> String {
    format!("{PREFIX}{name}")
}

pub(crate) fn native_record_path(name: &str) -> String {
    format!("{RECORDS}/{name}.json")
}

fn remove_managed(pacman: &Pacman, identity: &Identity) -> Result<String> {
    let native = native_package_name(&identity.name);
    pacman.mutate_desktop(&["-R".as_ref(), "--".as_ref(), native.as_ref()])?;
    ensure!(
        managed(pacman, &identity.name)?.is_none(),
        "Pacman still reports the package as installed."
    );
    Ok(format!("{} was uninstalled.", identity.title))
}

pub(crate) fn installed(root: Option<&Path>) -> Result<Vec<Identity>> {
    let pacman = Pacman::desktop(root)?;
    Ok(installed_apps(&pacman, None)?.packages)
}

#[derive(Default)]
pub(crate) struct InstalledApps {
    pub(crate) packages: Vec<Identity>,
    pub(crate) publishers: BTreeMap<String, InstalledPublisher>,
}

pub(crate) fn installed_for_display(root: Option<&Path>) -> Result<InstalledApps> {
    let pacman = Pacman::desktop(root)?;
    let directory = State::local_directory(pacman.root.as_deref()).ok();
    installed_apps(&pacman, directory.as_deref())
}

fn installed_apps(pacman: &Pacman, directory: Option<&Path>) -> Result<InstalledApps> {
    let mut apps = InstalledApps::default();
    for (name, version) in managed_packages(&installed_packages(pacman)?) {
        if let Some(record) = installed_record(pacman, name)? {
            if let Some(directory) = directory
                && let Ok(Some(publisher)) = verified_installed_publisher(directory, name, || {
                    digest_from_record(
                        pacman,
                        name,
                        native_revision(version)?,
                        record.sha256.as_deref(),
                    )
                })
            {
                apps.publishers.insert(name.to_owned(), publisher);
            }
            apps.packages.push(record.identity);
        }
    }
    if let Some(native) = crate::native_chatgpt::installed(pacman)? {
        apps.packages.push(native);
    }
    apps.packages.sort_by(|left, right| {
        left.title
            .cmp(&right.title)
            .then(left.name.cmp(&right.name))
    });
    Ok(apps)
}

pub(crate) fn installed_digest(root: Option<&Path>, name: &str) -> Result<Option<String>> {
    let pacman = Pacman::desktop(root)?;
    let Some((_, revision)) = managed(&pacman, name)? else {
        return Ok(None);
    };
    digest_for(&pacman, name, revision)
}

fn digest_for(pacman: &Pacman, name: &str, revision: u64) -> Result<Option<String>> {
    let record = installed_record(pacman, name)?;
    digest_from_record(
        pacman,
        name,
        revision,
        record.as_ref().and_then(|record| record.sha256.as_deref()),
    )
}

fn digest_from_record(
    pacman: &Pacman,
    name: &str,
    revision: u64,
    sha256: Option<&str>,
) -> Result<Option<String>> {
    if let Some(sha256) = sha256 {
        validate_digest(sha256)?;
        return Ok(Some(sha256.to_owned()));
    }
    let database = if let Some(root) = &pacman.root {
        root.join("var/lib/pacman")
    } else {
        let output = Command::new("/usr/bin/pacman-conf")
            .arg("DBPath")
            .output()?;
        ensure!(
            output.status.success(),
            "Cannot locate the pacman database."
        );
        let path = PathBuf::from(std::str::from_utf8(&output.stdout)?.trim());
        ensure!(path.is_absolute(), "Invalid pacman database path.");
        path
    };
    let file = File::open(
        database
            .join("local")
            .join(format!("{PREFIX}{name}-{revision}-1"))
            .join("desc"),
    )?;
    let mut desc = String::new();
    file.take(1024 * 1024).read_to_string(&mut desc)?;
    let digest = desc
        .lines()
        .skip_while(|line| *line != "%XDATA%")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix("deb-sha256="));
    if let Some(digest) = digest {
        validate_digest(digest)?;
    }
    Ok(digest.map(str::to_owned))
}

fn validate_digest(digest: &str) -> Result<()> {
    ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "Invalid Debian archive hash in the installed package record."
    );
    Ok(())
}

fn managed(pacman: &Pacman, name: &str) -> Result<Option<(Identity, u64)>> {
    managed_from(pacman, name, &installed_packages(pacman)?)
}

fn managed_from(pacman: &Pacman, name: &str, packages: &str) -> Result<Option<(Identity, u64)>> {
    if let Some((_, version)) = managed_packages(packages).find(|(candidate, _)| *candidate == name)
    {
        let identity = installed_identity(pacman, name)?
            .context("An existing pacman package uses this name without an Arch DEB record.")?;
        Ok(Some((identity, native_revision(version)?)))
    } else {
        Ok(None)
    }
}

fn native_revision(version: &str) -> Result<u64> {
    Ok(version
        .strip_suffix("-1")
        .context("Unexpected native package revision.")?
        .parse()?)
}

fn installed_packages(pacman: &Pacman) -> Result<String> {
    let output = pacman
        .command(Command::new(PACMAN))
        .env("LC_ALL", "C")
        .arg("-Q")
        .output()?;
    ensure!(
        output.status.success(),
        "pacman could not read installed packages: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn package_versions(packages: &str) -> impl Iterator<Item = (&str, &str)> {
    packages.lines().filter_map(|line| line.split_once(' '))
}

fn managed_packages(packages: &str) -> impl Iterator<Item = (&str, &str)> {
    package_versions(packages).filter_map(|(name, version)| {
        let name = name.strip_prefix(PREFIX)?;
        valid_name(name).then_some((name, version))
    })
}

fn installed_identity(pacman: &Pacman, name: &str) -> Result<Option<Identity>> {
    Ok(installed_record(pacman, name)?.map(|record| record.identity))
}

#[derive(Serialize, Deserialize)]
struct InstalledRecord {
    #[serde(flatten)]
    identity: Identity,
    #[serde(default)]
    sha256: Option<String>,
}

fn installed_record(pacman: &Pacman, name: &str) -> Result<Option<InstalledRecord>> {
    let path = pacman
        .root
        .as_deref()
        .unwrap_or(Path::new("/"))
        .join(native_record_path(name));
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let record: InstalledRecord = serde_json::from_reader(file.take(65_536))?;
    ensure!(
        record.identity.name == name,
        "The installed Arch DEB record disagrees with pacman."
    );
    Ok(Some(record))
}

pub(crate) fn open_deb(path: &Path) -> Result<File> {
    const O_NONBLOCK: i32 = 0o4000;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Choose a regular .deb file.");
    ensure!(
        metadata.len() <= MAX_LOCAL_BYTES,
        "The selected .deb exceeds the local package size limit."
    );
    Ok(file)
}

fn identity(package: &Deb) -> Identity {
    let text = |field| {
        package
            .fields
            .get(field)
            .and_then(|value| value.lines().next())
            .map(|line| {
                line.chars()
                    .filter(|character| !character.is_control())
                    .take(140)
                    .collect::<String>()
            })
            .filter(|value| !value.trim().is_empty())
    };
    Identity {
        name: package.name.clone(),
        title: if package.name == "code" {
            "Visual Studio Code".to_owned()
        } else {
            vendor_profile::get(&package.name)
                .map(|profile| profile.title.to_owned())
                .or_else(|| text("description"))
                .unwrap_or_else(|| package.name.clone())
        },
        version: package.version.clone(),
        architecture: package.architecture.clone(),
        publisher: text("maintainer"),
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    (2..=100).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+.-".contains(&byte)
        })
}

fn dependencies(
    package: &Deb,
    host: &str,
) -> Result<(NativeArchitecture, BTreeSet<String>), NativeBlock> {
    if !valid_name(&package.name) || package.version.len() > 256 {
        return Err(NativeBlock::Policy(anyhow!(
            "This package identity needs a separate installer."
        )));
    }
    if package.name == "code" {
        if host == "aarch64" && matches!(package.architecture.as_str(), "arm64" | "armhf") {
            return Err(NativeBlock::Compatibility(anyhow!(
                "This Visual Studio Code package uses the Ubuntu installation."
            )));
        }
        return Err(NativeBlock::Policy(anyhow!(
            "This package identity needs a separate installer."
        )));
    }
    let architecture = NativeArchitecture::for_host(host).ok_or_else(|| {
        NativeBlock::Compatibility(anyhow!(
            "Direct installation is unavailable for this Arch system architecture."
        ))
    })?;
    if architecture == NativeArchitecture::Aarch64
        && (vendor_profile::get(&package.name).is_some() || package.name == "chatgpt")
    {
        return Err(NativeBlock::Compatibility(anyhow!(
            "This publisher package uses the Ubuntu installation on ARM64."
        )));
    }
    reviewed_dependencies(package, architecture)
        .map(|dependencies| (architecture, dependencies))
        .map_err(NativeBlock::Compatibility)
}

fn reviewed_dependencies(
    package: &Deb,
    architecture: NativeArchitecture,
) -> Result<BTreeSet<String>> {
    ensure!(
        package.architecture == architecture.debian_name() || package.architecture == "all",
        "This .deb targets {}. This Arch system uses {} packages.",
        package.architecture,
        architecture.debian_name()
    );
    for field in ["essential", "protected", "multi-arch"] {
        ensure!(
            package.fields.get(field).is_none_or(|value| value == "no"),
            "Debian {field} packages need a distribution-specific installer."
        );
    }
    let profile = vendor_profile::get(&package.name);
    for field in ["pre-depends", "breaks", "replaces", "conflicts", "provides"] {
        let reviewed = profile.and_then(|profile| match field {
            "pre-depends" => profile.pre_depends,
            "provides" => profile.provides,
            _ => None,
        });
        let declared = package
            .fields
            .get(field)
            .map(String::as_str)
            .filter(|value| !value.is_empty());
        ensure!(
            declared == reviewed,
            "Debian {field} needs a compatibility profile."
        );
    }
    if let Some(profile) = profile {
        profile.validate_control(package)?;
    } else if !package.maintainer_files.is_empty() {
        ensure!(
            package.name == "chatgpt"
                && package.maintainer_files.len() == CHATGPT_SETUP.len()
                && CHATGPT_SETUP.iter().all(|(name, digest)| package
                    .maintainer_files
                    .get(*name)
                    .is_some_and(|actual| actual == digest)),
            "Debian setup files need a compatibility profile: {}.",
            package
                .maintainer_files
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut result = BTreeSet::new();
    for relationship in package
        .fields
        .get("depends")
        .into_iter()
        .flat_map(|value| value.split(','))
    {
        if profile.is_some_and(|profile| profile.debian_dependencies.contains(&relationship.trim()))
        {
            continue;
        }
        let mapped = relationship
            .split('|')
            .find_map(|option| native_requirement(option, architecture))
            .with_context(|| format!("No reviewed Arch dependency for {}.", relationship.trim()))?;
        result.insert(mapped);
    }
    if let Some(profile) = profile {
        result.extend(
            profile
                .native_dependencies
                .iter()
                .map(|&name| name.to_owned()),
        );
    }
    if package.name == "chatgpt" {
        result.extend([
            "desktop-file-utils".to_owned(),
            "shared-mime-info".to_owned(),
        ]);
    }
    Ok(result)
}

fn native_requirement(option: &str, architecture: NativeArchitecture) -> Option<String> {
    let option = option.trim();
    let (name, constraint) = option
        .split_once(char::is_whitespace)
        .unwrap_or((option, ""));
    let target = match architecture {
        NativeArchitecture::X86_64 => arch_dependency(name),
        NativeArchitecture::Aarch64 => arm_dependency(name),
    }?;
    if constraint.is_empty() {
        return Some(target.to_owned());
    }
    // Compare upstream release digits across the translated packages, leaving
    // Debian's package revision and epoch out of the native relation.
    let minimum = constraint
        .trim()
        .strip_prefix("(>= ")?
        .strip_suffix(')')?
        .trim();
    let (_, minimum, _) = debian_parts(minimum);
    let floor = minimum.split('~').next()?;
    if floor.is_empty()
        || !floor.as_bytes()[0].is_ascii_digit()
        || !floor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+".contains(&byte))
    {
        return None;
    }
    Some(format!("{target}>={floor}"))
}

fn arm_dependency(name: &str) -> Option<&'static str> {
    // Arch Linux ARM ships the GCC runtimes as separate core packages.
    Some(match name {
        "bash" => "bash",
        "libc6" => "glibc",
        "libgcc-s1" => "libgcc",
        "libstdc++6" => "libstdc++",
        "libatomic1" => "libatomic",
        "libglib2.0-0" | "libglib2.0-0t64" => "glib2",
        "libgtk-4-1" => "gtk4",
        "zlib1g" => "zlib",
        _ => return None,
    })
}

fn arch_dependency(name: &str) -> Option<&'static str> {
    Some(match name {
        "bash" => "bash",
        "ca-certificates" => "ca-certificates",
        "curl" | "libcurl4" | "libcurl4t64" | "libcurl3-gnutls" | "libcurl3-nss" => "curl",
        "fonts-liberation" => "ttf-liberation",
        "git" => "git",
        "libasound2" | "libasound2t64" => "alsa-lib",
        "libatk-bridge2.0-0" | "libatk1.0-0" | "libatspi2.0-0" | "libatk1.0-0t64" => "at-spi2-core",
        "libatomic1" => "libatomic",
        "libayatana-appindicator3-1" => "libayatana-appindicator",
        "libc6" => "glibc",
        "libcairo2" | "libcairo-gobject2" => "cairo",
        "libcups2" | "libcups2t64" => "libcups",
        "libdbus-1-3" => "dbus",
        "libdrm2" => "libdrm",
        "libexpat1" => "expat",
        "libfontconfig1" => "fontconfig",
        "libfreetype6" => "freetype2",
        "libgbm1" => "mesa",
        "libgcc-s1" | "libstdc++6" => "gcc-libs",
        "libgdk-pixbuf-2.0-0" => "gdk-pixbuf2",
        "libgl1" | "libegl1" | "libglx0" => "libglvnd",
        "libglib2.0-0" | "libglib2.0-0t64" | "libglib2.0-bin" => "glib2",
        "libgtk-3-0" | "libgtk-3-0t64" => "gtk3",
        "libgtk-4-1" => "gtk4",
        "libnotify4" => "libnotify",
        "libnspr4" => "nspr",
        "libnss3" => "nss",
        "libpango-1.0-0" | "libpangocairo-1.0-0" | "libpangoft2-1.0-0" => "pango",
        "libsecret-1-0" => "libsecret",
        "libssl3" | "libssl3t64" => "openssl-3",
        "libtss2-esys-3.0.2-0"
        | "libtss2-mu0"
        | "libtss2-mu-4.0.1-0t64"
        | "libtss2-tcti-device0" => "tpm2-tss",
        "libudev1" => "systemd-libs",
        "libusb-1.0-0" => "libusb",
        "libvulkan1" => "vulkan-icd-loader",
        "libx11-6" | "libx11-xcb1" => "libx11",
        "libxcb1" | "libxcb-dri3-0" | "libxcb-shm0" | "libxcb-render0" => "libxcb",
        "libxcomposite1" => "libxcomposite",
        "libxdamage1" => "libxdamage",
        "libxext6" => "libxext",
        "libxfixes3" => "libxfixes",
        "libxi6" => "libxi",
        "libxkbcommon0" | "libxkbcommon-x11-0" => "libxkbcommon",
        "libxkbfile1" => "libxkbfile",
        "libxrandr2" => "libxrandr",
        "libxrender1" => "libxrender",
        "libxshmfence1" => "libxshmfence",
        "libxss1" => "libxss",
        "libxtst6" => "libxtst",
        "mesa-vulkan-drivers" | "vulkan-icd" => "vulkan-driver",
        "wget" => "wget",
        "xdg-utils" => "xdg-utils",
        "xz-utils" => "xz",
        "zlib1g" => "zlib",
        _ => return None,
    })
}

// The reviewed Ubuntu hooks only configure APT, desktop caches, and an
// AppArmor exception. Arch serves the runtime without applying those hooks.
const CHATGPT_SETUP: &[(&str, &str)] = &[
    (
        "conffiles",
        "785ee2f4e90e63bf8bb6106e5815731187ad2ca4dc7c4fd1a83d6d478f7e8acc",
    ),
    (
        "postinst",
        "1b689f7781cb2761fb5f9f5570978b4cb704586830dabc6a846d885ee66ce9cd",
    ),
    (
        "postrm",
        "b6b61e5a3913e4e77916850a7b7912f49cafbff38974f8ae0d6c31b4bf0123d7",
    ),
    (
        "prerm",
        "5f483cd80739769031132a8f293685c113f12bd568d6c9da597caf5c620d2093",
    ),
];

fn downgrade(candidate: &str, current: &str) -> Result<()> {
    if debian_cmp(candidate, current) == Ordering::Less {
        bail!("This file is older than the installed release {current}.");
    }
    Ok(())
}

fn debian_parts(version: &str) -> (&str, &str, &str) {
    let (epoch, rest) = version.split_once(':').unwrap_or(("0", version));
    let (base, revision) = rest.rsplit_once('-').unwrap_or((rest, "0"));
    (epoch, base, revision)
}

pub(crate) fn debian_cmp(left: &str, right: &str) -> Ordering {
    let (left_epoch, left_base, left_revision) = debian_parts(left);
    let (right_epoch, right_base, right_revision) = debian_parts(right);
    numeric_cmp(left_epoch.as_bytes(), right_epoch.as_bytes())
        .then_with(|| component_cmp(left_base.as_bytes(), right_base.as_bytes()))
        .then_with(|| component_cmp(left_revision.as_bytes(), right_revision.as_bytes()))
}

fn numeric_cmp(left: &[u8], right: &[u8]) -> Ordering {
    fn significant(bytes: &[u8]) -> &[u8] {
        let zeroes = bytes.iter().take_while(|byte| **byte == b'0').count();
        &bytes[zeroes..]
    }
    let (left, right) = (significant(left), significant(right));
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn component_cmp(mut left: &[u8], mut right: &[u8]) -> Ordering {
    fn non_digit(bytes: &[u8]) -> Option<u8> {
        bytes.first().copied().filter(|byte| !byte.is_ascii_digit())
    }
    fn order(byte: Option<u8>) -> i32 {
        match byte {
            Some(b'~') => -1,
            None => 0,
            Some(byte) if byte.is_ascii_alphabetic() => i32::from(byte),
            Some(byte) => i32::from(byte) + 256,
        }
    }
    while !left.is_empty() || !right.is_empty() {
        while non_digit(left).is_some() || non_digit(right).is_some() {
            let (l, r) = (non_digit(left), non_digit(right));
            let order = order(l).cmp(&order(r));
            if order != Ordering::Equal {
                return order;
            }
            left = &left[usize::from(l.is_some())..];
            right = &right[usize::from(r.is_some())..];
        }
        let l = left.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let r = right
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let order = numeric_cmp(&left[..l], &right[..r]);
        if order != Ordering::Equal {
            return order;
        }
        left = &left[l..];
        right = &right[r..];
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    fn application() -> Deb {
        Deb {
            name: "test-app".into(),
            version: "1".into(),
            architecture: "all".into(),
            fields: Default::default(),
            maintainer_files: Default::default(),
            data: Box::new(std::io::empty()),
        }
    }

    #[test]
    fn recommends_ubuntu_for_known_compatibility_blocks() {
        let mut package = application();
        assert!(native_block(&package, None, false, "x86_64").is_none());
        assert!(native_block(&package, None, false, "aarch64").is_none());
        package
            .fields
            .insert("depends".into(), "debian-only".into());
        let block = native_block(&package, None, false, "x86_64").unwrap();
        assert!(recommend_ubuntu(&package, Some(&block), false));
        assert!(!recommend_ubuntu(&package, Some(&block), true));
        assert_eq!(
            format!("{:#}", block.into_error()),
            "No reviewed Arch dependency for debian-only."
        );

        package.fields.clear();
        package
            .maintainer_files
            .insert("postinst".into(), "digest".into());
        let block = native_block(&package, None, false, "x86_64").unwrap();
        assert!(recommend_ubuntu(&package, Some(&block), false));
        assert_eq!(
            format!("{:#}", block.into_error()),
            "Debian setup files need a compatibility profile: postinst."
        );

        package.maintainer_files.clear();
        package.architecture = "i386".into();
        let block = native_block(&package, None, false, "x86_64").unwrap();
        assert_eq!(
            recommend_ubuntu(&package, Some(&block), false),
            cfg!(target_arch = "x86_64")
        );
        package.architecture = "s390x".into();
        let block = native_block(&package, None, false, "x86_64").unwrap();
        assert!(!recommend_ubuntu(&package, Some(&block), false));
    }

    #[test]
    fn arm64_uses_reviewed_native_dependencies_without_extending_vendor_profiles() -> Result<()> {
        let mut package = application();
        package.architecture = "arm64".into();
        package.fields.insert(
            "depends".into(),
            "libc6 (>= 2.34), libgcc-s1, libstdc++6 (>= 13), zlib1g, libgtk-4-1".into(),
        );
        let (architecture, dependencies) =
            super::dependencies(&package, "aarch64").map_err(NativeBlock::into_error)?;
        assert_eq!(architecture, NativeArchitecture::Aarch64);
        assert_eq!(
            dependencies,
            ["glibc>=2.34", "gtk4", "libgcc", "libstdc++>=13", "zlib"]
                .map(str::to_owned)
                .into_iter()
                .collect()
        );
        assert!(native_block(&package, None, false, "x86_64").is_some());
        package.architecture = "armhf".into();
        assert!(native_block(&package, None, false, "aarch64").is_some());
        package.architecture = "arm64".into();
        for vendor in [
            "google-chrome-stable",
            "brave-browser",
            "spotify-client",
            "chatgpt",
        ] {
            package.name = vendor.into();
            assert!(matches!(
                native_block(&package, None, false, "aarch64"),
                Some(NativeBlock::Compatibility(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn leaves_install_policy_blocks_on_the_native_path() {
        let mut package = application();
        let block = native_block(&package, Some("2"), false, "x86_64").unwrap();
        assert!(!recommend_ubuntu(&package, Some(&block), false));
        assert_eq!(
            format!("{:#}", block.into_error()),
            "This file is older than the installed release 2."
        );

        package.name = "chatgpt".into();
        let block = native_block(&package, None, true, "x86_64").unwrap();
        assert!(!recommend_ubuntu(&package, Some(&block), false));
        assert_eq!(
            format!("{:#}", block.into_error()),
            "ChatGPT is already installed from OpenAI's Arch repository. Select it in the installed apps list and choose Update."
        );

        package.name = "code".into();
        let block = native_block(&package, None, false, "x86_64").unwrap();
        assert!(!recommend_ubuntu(&package, Some(&block), false));
    }

    #[test]
    fn routes_arm_code_without_relaxing_the_native_code_profile() {
        let mut package = application();
        package.name = "code".into();
        package.architecture = "amd64".into();
        let alternate_root = Some(Path::new("/some/arch/root"));
        assert!(identity(&package).uses_vscode_profile(alternate_root));
        assert_eq!(
            identity(&package).uses_vscode_profile(None),
            cfg!(target_arch = "x86_64")
        );
        assert!(matches!(
            native_block(&package, None, false, "x86_64"),
            Some(NativeBlock::Policy(_))
        ));
        for architecture in ["arm64", "armhf"] {
            package.architecture = architecture.into();
            let code = identity(&package);
            assert_eq!(code.title, "Visual Studio Code");
            assert!(!code.uses_vscode_profile(alternate_root));
            assert!(!code.uses_vscode_profile(None));
            assert!(matches!(
                native_block(&package, None, false, "aarch64"),
                Some(NativeBlock::Compatibility(_))
            ));
            assert!(matches!(
                native_block(&package, None, false, "x86_64"),
                Some(NativeBlock::Policy(_))
            ));
        }
    }

    #[test]
    fn staging_rejects_a_replaced_reviewed_file() -> Result<()> {
        let directory = tempdir()?;
        let source = directory.path().join("app.deb");
        std::fs::write(&source, "reviewed package")?;
        let review = Review {
            identity: Identity {
                name: "app".into(),
                title: "App".into(),
                version: "1".into(),
                architecture: "amd64".into(),
                publisher: None,
            },
            source: SourceStamp::read(&open_deb(&source)?)?,
            installed: None,
            existing: None,
            blocked: None,
            mozilla_snap_transition: None,
            arch_installed: false,
            requires_ubuntu: false,
        };
        let mut staged = NamedTempFile::new_in(directory.path())?;
        let approval = Approval::Local(&review, None);
        review.verify_source(&source)?;
        let expected = format!("{:x}", Sha256::digest(b"reviewed package"));
        assert_eq!(stage(&source, staged.as_file_mut(), &approval)?, expected);
        let replacement = directory.path().join("replacement");
        std::fs::write(&replacement, "different bytes!")?;
        std::fs::rename(replacement, &source)?;
        assert!(review.verify_source(&source).is_err());
        assert!(stage(&source, staged.as_file_mut(), &approval).is_err());
        Ok(())
    }

    #[test]
    fn staging_rejects_bytes_that_do_not_match_publisher_digest() -> Result<()> {
        let directory = tempdir()?;
        let source = directory.path().join("app.deb");
        std::fs::write(&source, "different bytes!")?;
        let digest = format!("{:x}", Sha256::digest(b"reviewed package"));
        let approval = Approval::Publisher(PublisherInstall {
            name: "app",
            architecture: "amd64",
            from_version: "1",
            from_sha256: &digest,
            version: "2",
            sha256: &digest,
        });
        let mut staged = NamedTempFile::new_in(directory.path())?;
        assert!(stage(&source, staged.as_file_mut(), &approval).is_err());
        Ok(())
    }

    #[test]
    fn orders_debian_versions() {
        for (earlier, later) in [
            ("1.0~rc1", "1.0"),
            ("1.99", "1.100"),
            ("9.99", "1:1.0"),
            ("1.0-9", "1.0-10"),
            ("1.0a", "1.0+"),
        ] {
            assert_eq!(debian_cmp(earlier, later), Ordering::Less);
            assert_eq!(debian_cmp(later, earlier), Ordering::Greater);
        }
        assert_eq!(debian_cmp("1.02", "0:1.2-0"), Ordering::Equal);
    }

    #[test]
    fn retains_native_dependency_floors() {
        let requirement = |value| native_requirement(value, NativeArchitecture::X86_64);
        assert_eq!(
            requirement("libc6 (>= 9999)").as_deref(),
            Some("glibc>=9999")
        );
        assert_eq!(
            requirement("libssl3 (>= 3.0.0)").as_deref(),
            Some("openssl-3>=3.0.0")
        );
        assert_eq!(
            requirement("libnspr4 (>= 2:4.9-2~)").as_deref(),
            Some("nspr>=4.9")
        );
        assert!(requirement("libc6 (= 2.28)").is_none());
    }
}
