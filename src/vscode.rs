use std::cmp::Ordering;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(feature = "desktop")]
use std::process::Stdio;
#[cfg(feature = "desktop")]
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, tempdir_in};

#[cfg(feature = "desktop")]
use crate::deb;
use crate::vscode_feed::{self, VerifiedRelease};
use crate::vscode_profile::{self, PACKAGE};

const PACMAN: &str = "/usr/bin/pacman";
#[cfg(feature = "desktop")]
pub(crate) const UPDATE_URI: &str = "arch-deb-update://vscode/stable";

pub(crate) fn run(args: &[OsString]) -> Result<()> {
    let (pacman, args) = match args {
        [flag, root, rest @ ..] if flag == "--root" => (Pacman::alternate(root)?, rest),
        _ => (Pacman { root: None }, args),
    };
    if matches!(args, [action] if action == "status") {
        match pacman.installed()? {
            Some(version) => println!(
                "Microsoft Visual Studio Code {} is installed.",
                vscode_profile::upstream_version(&version)
            ),
            None => println!("Microsoft Visual Studio Code from arch-deb is absent."),
        }
        return Ok(());
    }

    let action = match args {
        [action] if action == "install" => Action::Install(Source::Feed(None)),
        [action] if action == "update" => Action::Update(None),
        [action] if action == "remove" => Action::Remove,
        [action, flag, version] if action == "install" && flag == "--version" => {
            Action::Install(Source::Feed(Some(
                version.to_str().context("VS Code version must be UTF-8")?,
            )))
        }
        _ => bail!(
            "usage: arch-deb vscode [--root DIRECTORY] {{install [--version VERSION]|update|status|remove}}"
        ),
    };

    let message = apply(&pacman, action, Interaction::Terminal, &|message| {
        println!("{message}");
    })?;
    println!("{message}");
    Ok(())
}

#[cfg(feature = "desktop")]
pub(crate) struct DesktopStatus {
    pub version: Option<String>,
    pub existing_provider: Option<String>,
}

#[cfg(feature = "desktop")]
#[derive(Clone)]
pub(crate) struct DesktopReview {
    pub(crate) version: String,
    rollback: Option<RollbackApproval>,
}

#[cfg(feature = "desktop")]
#[derive(Clone)]
struct RollbackApproval {
    root: Option<PathBuf>,
    installed: String,
    sha256: String,
    size: u64,
}

#[cfg(feature = "desktop")]
impl DesktopReview {
    fn verified(
        version: String,
        sha256: String,
        size: u64,
        root: Option<&Path>,
        installed: Option<String>,
    ) -> Result<Self> {
        let rollback = if let Some(installed) = installed
            && vscode_feed::compare_versions(
                &version,
                vscode_profile::upstream_version(&installed),
            )? == Ordering::Less
        {
            Some(RollbackApproval {
                root: root.map(Path::to_owned),
                installed,
                sha256,
                size,
            })
        } else {
            None
        };
        Ok(Self { version, rollback })
    }

    pub(crate) fn rollback_from(&self) -> Option<&str> {
        self.rollback
            .as_ref()
            .map(|approval| vscode_profile::upstream_version(&approval.installed))
    }

    fn approve_rollback(
        &self,
        root: Option<&Path>,
        installed: Option<&str>,
    ) -> Result<&RollbackApproval> {
        let approval = self
            .rollback
            .as_ref()
            .context("This VS Code package was not reviewed for rollback.")?;
        ensure!(
            approval.root.as_deref() == root && installed == Some(approval.installed.as_str()),
            "The installed Visual Studio Code package changed after review. Open the .deb again."
        );
        ensure!(
            vscode_feed::compare_versions(
                &self.version,
                vscode_profile::upstream_version(&approval.installed),
            )? == Ordering::Less,
            "Choose an older Microsoft Visual Studio Code release to roll back."
        );
        Ok(approval)
    }
}

#[cfg(feature = "desktop")]
impl RollbackApproval {
    fn verify_archive(&self, sha256: &str, size: u64) -> Result<()> {
        ensure!(
            size == self.size && sha256 == self.sha256,
            "The signed Visual Studio Code archive changed after review. Open the .deb again."
        );
        Ok(())
    }
}

#[cfg(feature = "desktop")]
pub(crate) enum DesktopAction {
    Install(PathBuf, String),
    Rollback(PathBuf, DesktopReview),
    UpdateTo(String),
    Remove,
    RemoveExisting(String),
}

#[cfg(feature = "desktop")]
pub(crate) fn native_desktop_profile_available(root: Option<&Path>) -> bool {
    root.is_some() || cfg!(target_arch = "x86_64")
}

#[cfg(feature = "desktop")]
pub(crate) fn desktop_status(root: Option<&Path>) -> Result<DesktopStatus> {
    if !native_desktop_profile_available(root) {
        return Ok(DesktopStatus {
            version: None,
            existing_provider: None,
        });
    }
    let pacman = Pacman::desktop(root)?;
    let version = pacman.installed()?;
    let existing_provider = if version.is_none() {
        pacman.existing_provider()?
    } else {
        None
    };
    Ok(DesktopStatus {
        version: version.map(|version| vscode_profile::upstream_version(&version).to_owned()),
        existing_provider,
    })
}

#[cfg(feature = "desktop")]
pub(crate) fn desktop_check_update(root: Option<&Path>) -> Result<Option<String>> {
    ensure!(
        native_desktop_profile_available(root),
        "The native Visual Studio Code profile requires x86-64 Arch."
    );
    let pacman = Pacman::desktop(root)?;
    let state = State::open(pacman.root.as_deref())?;
    let installed = pacman
        .installed()?
        .context("Install the Arch DEB edition of Visual Studio Code first.")?;
    let work = tempdir_in(&state.directory).context("Create a private VS Code update directory")?;
    let release = resolve_release(&state, work.path(), None)?;
    if compare_candidate(&release.version, &installed)? == Ordering::Greater {
        state.record_artifact(&release)?;
        Ok(Some(release.version))
    } else {
        Ok(None)
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn desktop_review(root: Option<&Path>, path: &Path) -> Result<DesktopReview> {
    ensure!(
        native_desktop_profile_available(root),
        "The native Visual Studio Code profile requires x86-64 Arch."
    );
    let pacman = Pacman::desktop(root)?;
    let state = State::open(pacman.root.as_deref())?;
    let work = tempdir_in(&state.directory).context("Create a private VS Code review directory")?;
    let (staged, release) = review_local(path, None, work.path(), &state)?;
    state.record_artifact(&release)?;
    DesktopReview::verified(
        release.version,
        release.sha256,
        fs::metadata(&staged)?.len(),
        pacman.root.as_deref(),
        pacman.installed()?,
    )
}

#[cfg(feature = "desktop")]
pub(crate) fn desktop_apply(
    root: Option<&Path>,
    action: DesktopAction,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        native_desktop_profile_available(root),
        "The native Visual Studio Code profile requires x86-64 Arch."
    );
    let pacman = Pacman::desktop(root)?;
    let action = match &action {
        DesktopAction::Install(path, version) => Action::Install(Source::Local {
            path,
            version,
            rollback: None,
        }),
        DesktopAction::Rollback(path, review) => Action::Rollback(path, review),
        DesktopAction::UpdateTo(version) => Action::Update(Some(version)),
        DesktopAction::Remove => Action::Remove,
        DesktopAction::RemoveExisting(owner) => Action::RemoveExisting(owner),
    };
    apply(&pacman, action, Interaction::Desktop, &progress)
}

#[cfg(feature = "desktop")]
pub(crate) fn desktop_remove_from_menu(
    review: &crate::native_menu::Removal,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        review.target.owner == crate::native_menu::Owner::Code,
        "Invalid Visual Studio Code removal review."
    );
    let pacman = Pacman::desktop(None)?;
    let _lock = State::open(None)?;
    let installed = pacman
        .installed()?
        .context("Visual Studio Code is no longer installed.")?;
    review.require_current(&pacman, &installed)?;
    remove_installed(&pacman, Interaction::Desktop, &progress)
}

enum Action<'a> {
    Install(Source<'a>),
    #[cfg(feature = "desktop")]
    Rollback(&'a Path, &'a DesktopReview),
    Update(Option<&'a str>),
    Remove,
    #[cfg(feature = "desktop")]
    RemoveExisting(&'a str),
}

enum Source<'a> {
    Feed(Option<&'a str>),
    #[cfg(feature = "desktop")]
    Local {
        path: &'a Path,
        version: &'a str,
        rollback: Option<&'a RollbackApproval>,
    },
}

#[derive(Copy, Clone)]
enum Interaction {
    Terminal,
    #[cfg(feature = "desktop")]
    Desktop,
}

fn apply(
    pacman: &Pacman,
    action: Action<'_>,
    interaction: Interaction,
    progress: &impl Fn(&str),
) -> Result<String> {
    let state = State::open(pacman.root.as_deref())?;
    let installed = pacman.installed()?;
    let source = match action {
        Action::Remove => {
            if installed.is_some() {
                return remove_installed(pacman, interaction, progress);
            }
            return Ok("Microsoft Visual Studio Code from arch-deb is absent.".to_owned());
        }
        #[cfg(feature = "desktop")]
        Action::RemoveExisting(owner) => {
            ensure!(
                matches!(owner, "visual-studio-code-bin" | "code"),
                "This installation is managed by another package."
            );
            ensure!(
                installed.is_none() && pacman.existing_provider()?.as_deref() == Some(owner),
                "The existing Visual Studio Code installation changed. Review it again."
            );
            progress("Removing the existing Visual Studio Code package with pacman.");
            pacman.mutate(&["-R".as_ref(), "--".as_ref(), owner.as_ref()], interaction)?;
            ensure!(
                pacman.existing_provider()?.as_deref() != Some(owner),
                "pacman still reports the existing Visual Studio Code package"
            );
            return Ok(
                "The existing package was uninstalled. You can now install the Microsoft build."
                    .to_owned(),
            );
        }
        Action::Install(source) => {
            ensure!(installed.is_none(), already_installed_message(interaction));
            #[cfg(feature = "desktop")]
            if matches!(interaction, Interaction::Desktop)
                && let Some(owner) = pacman.existing_provider()?
            {
                bail!(
                    "The existing code command is owned by {owner}. Review that installation before continuing."
                );
            }
            source
        }
        Action::Update(version) => {
            ensure!(installed.is_some(), not_installed_message(interaction));
            Source::Feed(version)
        }
        #[cfg(feature = "desktop")]
        Action::Rollback(path, review) => {
            let approval = review.approve_rollback(pacman.root.as_deref(), installed.as_deref())?;
            Source::Local {
                path,
                version: &review.version,
                rollback: Some(approval),
            }
        }
    };
    let work = tempdir_in(&state.directory)
        .context("Create a private VS Code download and conversion directory")?;
    progress("Checking Microsoft's signed VS Code Stable feed.");
    let (local_path, release, rollback) = match source {
        Source::Feed(requested) => {
            let release = resolve_release(&state, work.path(), requested)?;
            (None, release, false)
        }
        #[cfg(feature = "desktop")]
        Source::Local {
            path,
            version,
            rollback,
        } => {
            let (staged, release) = review_local(path, Some(version), work.path(), &state)?;
            if let Some(approval) = rollback {
                approval.verify_archive(&release.sha256, fs::metadata(&staged)?.len())?;
            }
            (Some(staged), release, rollback.is_some())
        }
    };
    if let Some(version) = installed.as_deref()
        && !rollback
    {
        match compare_candidate(&release.version, version)? {
            Ordering::Less => bail!(
                "Microsoft's candidate {} is older than the installed {version}",
                release.version
            ),
            Ordering::Equal => {
                return Ok(format!(
                    "Microsoft Visual Studio Code {} is up to date.",
                    vscode_profile::upstream_version(version)
                ));
            }
            Ordering::Greater => {}
        }
    }

    let deb = match local_path {
        Some(path) => path,
        None => {
            progress(&format!(
                "Downloading and verifying Microsoft Visual Studio Code {}.",
                release.version
            ));
            vscode_feed::download(&release, work.path())?
        }
    };
    state.record_artifact(&release)?;
    progress(&format!(
        "Preparing native Arch package {PACKAGE} {}.",
        release.version
    ));
    let archive = vscode_profile::pack(&deb, &release, work.path())?;
    ensure!(
        pacman.installed()? == installed,
        "installed VS Code changed during preparation. Run the command again."
    );
    progress("Applying the package with pacman.");
    pacman.mutate(
        &["-U".as_ref(), "--".as_ref(), archive.as_os_str()],
        interaction,
    )?;
    let expected_version = vscode_profile::native_version(&release.version);
    ensure!(
        pacman.installed()?.as_deref() == Some(expected_version.as_str()),
        "pacman did not install Microsoft Visual Studio Code {}",
        release.version
    );
    Ok(format!(
        "Microsoft Visual Studio Code {} is installed.",
        release.version
    ))
}

fn resolve_release(state: &State, work: &Path, requested: Option<&str>) -> Result<VerifiedRelease> {
    let release = vscode_feed::resolve(work, requested)?;
    state.accept_snapshot(&release)?;
    state.check_artifact(&release)?;
    Ok(release)
}

fn compare_candidate(candidate: &str, installed: &str) -> Result<Ordering> {
    let upstream = vscode_profile::upstream_version(installed);
    let order = vscode_feed::compare_versions(candidate, upstream)?;
    Ok(order.then_with(|| {
        vscode_profile::native_version(candidate)
            .as_str()
            .cmp(installed)
    }))
}

fn remove_installed(
    pacman: &Pacman,
    interaction: Interaction,
    progress: &impl Fn(&str),
) -> Result<String> {
    progress("Removing Visual Studio Code with pacman.");
    pacman.mutate(
        &["-R".as_ref(), "--".as_ref(), PACKAGE.as_ref()],
        interaction,
    )?;
    ensure!(
        pacman.installed()?.is_none(),
        "pacman still reports VS Code as installed"
    );
    #[cfg(feature = "desktop")]
    if matches!(interaction, Interaction::Desktop) {
        return Ok("Visual Studio Code was uninstalled.".to_owned());
    }
    Ok("Microsoft Visual Studio Code from arch-deb is absent.".to_owned())
}

fn already_installed_message(interaction: Interaction) -> &'static str {
    match interaction {
        Interaction::Terminal => {
            "Microsoft Visual Studio Code is already installed by arch-deb. Run arch-deb vscode update."
        }
        #[cfg(feature = "desktop")]
        Interaction::Desktop => {
            "Visual Studio Code is already installed. Choose Update to check for a newer version."
        }
    }
}

fn not_installed_message(interaction: Interaction) -> &'static str {
    match interaction {
        Interaction::Terminal => {
            "Microsoft Visual Studio Code from arch-deb is absent. Run arch-deb vscode install."
        }
        #[cfg(feature = "desktop")]
        Interaction::Desktop => {
            "Visual Studio Code is not installed by arch-deb. Choose Install first."
        }
    }
}

#[cfg(feature = "desktop")]
fn review_local(
    path: &Path,
    reviewed_version: Option<&str>,
    work: &Path,
    state: &State,
) -> Result<(PathBuf, VerifiedRelease)> {
    let staged = vscode_feed::stage_local(path, work)?;
    let package = deb::read(&staged)?;
    ensure!(
        package.name == "code" && package.architecture == "amd64",
        "Choose a Microsoft VS Code Stable .deb for amd64."
    );
    ensure!(
        reviewed_version.is_none_or(|version| package.version == version),
        "The selected .deb changed after review. Open it again to verify the new file."
    );
    let release = vscode_feed::resolve(work, Some(&package.version))?;
    state.accept_snapshot(&release)?;
    state.check_artifact(&release)?;
    vscode_feed::verify_local(&release, &staged)?;
    vscode_profile::validate_control(&package, &release.version)?;
    Ok((staged, release))
}

pub(crate) struct Pacman {
    pub(crate) root: Option<PathBuf>,
}

impl Pacman {
    #[cfg(feature = "desktop")]
    pub(crate) fn desktop(root: Option<&Path>) -> Result<Self> {
        match root {
            Some(root) => Self::alternate(root.as_os_str()),
            None => Ok(Self { root: None }),
        }
    }

    fn alternate(root: &OsStr) -> Result<Self> {
        let root = Path::new(root)
            .canonicalize()
            .context("resolve alternate Arch root")?;
        ensure!(
            root != Path::new("/"),
            "omit --root to use the running Arch installation"
        );
        ensure!(
            root.join("etc/pacman.conf").is_file(),
            "--root needs its own etc/pacman.conf"
        );
        Ok(Self { root: Some(root) })
    }

    pub(crate) fn command(&self, mut command: Command) -> Command {
        if let Some(root) = &self.root {
            command.arg("--root").arg(root);
            command.arg("--config").arg(root.join("etc/pacman.conf"));
            command.arg("--dbpath").arg(root.join("var/lib/pacman"));
            command
                .arg("--cachedir")
                .arg(root.join("var/cache/pacman/pkg"));
            command.arg("--gpgdir").arg(root.join("etc/pacman.d/gnupg"));
            command
                .arg("--hookdir")
                .arg(root.join("etc/pacman.d/hooks"));
            command
                .arg("--logfile")
                .arg(root.join("var/log/pacman.log"));
        }
        command
    }

    pub(crate) fn installed(&self) -> Result<Option<String>> {
        let output = self
            .command(Command::new(PACMAN))
            .env("LC_ALL", "C")
            .args(["-Q", "--", PACKAGE])
            .output()
            .context("query pacman's installed package database")?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            if output.status.code() == Some(1) && reports_missing_package(&error, PACKAGE) {
                return Ok(None);
            }
            bail!("pacman query failed: {}", error.trim());
        }
        let line = std::str::from_utf8(&output.stdout)?.trim();
        let version = line
            .strip_prefix(PACKAGE)
            .and_then(|line| line.strip_prefix(' '))
            .context("unexpected pacman package query result")?;
        let upstream = vscode_profile::upstream_version(version);
        vscode_feed::compare_versions(upstream, upstream)
            .context("unsupported installed VS Code version")?;
        Ok(Some(version.to_owned()))
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn mutate_desktop(&self, arguments: &[&OsStr]) -> Result<()> {
        self.mutate(arguments, Interaction::Desktop)
    }

    #[cfg(feature = "desktop")]
    fn existing_provider(&self) -> Result<Option<String>> {
        self.file_provider("usr/bin/code")
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn file_provider(&self, relative_path: &str) -> Result<Option<String>> {
        let path = self
            .root
            .as_deref()
            .unwrap_or(Path::new("/"))
            .join(relative_path);
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("Inspect /{relative_path}")),
        }
        let output = self
            .command(Command::new(PACMAN))
            .env("LC_ALL", "C")
            .args(["-Qqo", "--"])
            .arg(&path)
            .output()
            .with_context(|| format!("Find the pacman package that owns /{relative_path}"))?;
        let stdout = std::str::from_utf8(&output.stdout)?.trim();
        if output.status.success() {
            ensure!(
                !stdout.is_empty() && stdout.lines().count() == 1,
                "pacman returned an unexpected owner for /{relative_path}"
            );
            return Ok(Some(stdout.to_owned()));
        }
        let error = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(1) && error.contains("No package owns ") {
            return Ok(Some(format!("an unowned file at /{relative_path}")));
        }
        bail!(
            "pacman could not identify the owner of /{relative_path}: {}",
            error.trim()
        );
    }

    fn mutate(&self, arguments: &[&OsStr], interaction: Interaction) -> Result<()> {
        let user = Command::new("/usr/bin/id")
            .arg("-u")
            .output()
            .context("determine user ID")?;
        ensure!(user.status.success(), "could not determine user ID");
        let elevate = user.stdout != b"0\n";
        let command = match (interaction, elevate) {
            (_, false) => Command::new(PACMAN),
            (Interaction::Terminal, true) => {
                let mut sudo = Command::new("/usr/bin/sudo");
                sudo.args(["--", PACMAN]);
                sudo
            }
            #[cfg(feature = "desktop")]
            (Interaction::Desktop, true) => {
                let mut pkexec = Command::new("/usr/bin/pkexec");
                pkexec.args(["--disable-internal-agent", PACMAN]);
                pkexec
            }
        };
        let mut command = self.command(command);
        match interaction {
            Interaction::Terminal => {
                let status = command.args(arguments).status().context("start pacman")?;
                ensure!(
                    status.success(),
                    "pacman did not complete the transaction ({status})"
                );
            }
            #[cfg(feature = "desktop")]
            Interaction::Desktop => {
                let output = command
                    .args(["--noconfirm", "--noprogressbar", "--color", "never"])
                    .args(arguments)
                    .stdin(Stdio::null())
                    .output()
                    .context("Start the authorized pacman transaction")?;
                if !output.status.success() {
                    if elevate && output.status.code() == Some(126) {
                        bail!("Administrator approval was canceled.");
                    }
                    let stdout = output_tail(&output.stdout);
                    let stderr = output_tail(&output.stderr);
                    bail!(
                        "pacman could not complete the transaction ({status}).\n{stdout}\n{stderr}",
                        status = output.status
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "desktop")]
fn output_tail(bytes: &[u8]) -> String {
    let tail = &bytes[bytes.len().saturating_sub(3_000)..];
    String::from_utf8_lossy(tail).trim().to_owned()
}

fn reports_missing_package(stderr: &str, package: &str) -> bool {
    let missing = format!("error: package '{package}' was not found");
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("warning:"))
        .eq([missing.as_str()])
}

pub(crate) struct State {
    directory: PathBuf,
    _lock: File,
}

impl State {
    fn open(root: Option<&Path>) -> Result<Self> {
        Self::open_for(root, "vscode")
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn open_local(root: Option<&Path>) -> Result<Self> {
        Self::open_directory(Self::local_directory(root)?)
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn local_directory(root: Option<&Path>) -> Result<PathBuf> {
        Self::directory_for(root, "local")
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn open_ubuntu(release: crate::ubuntu_release::Release) -> Result<Self> {
        Self::open_directory(Self::ubuntu_directory(release)?)
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn open_ubuntu_for_menu(release: crate::ubuntu_release::Release) -> Result<Self> {
        let directory = Self::ubuntu_directory(release)?;
        let lock = Self::lock_file(&directory)?;
        ensure!(
            wait_for_menu_lock(&lock, Duration::from_secs(2)).context("Lock Arch DEB state")?,
            "Another operation is using the {release} workspace. Wait for it to finish, then try again."
        );
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn ubuntu_directory(release: crate::ubuntu_release::Release) -> Result<PathBuf> {
        Self::directory_for(None, &format!("ubuntu-{}", release.as_str()))
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    fn open_for(root: Option<&Path>, application: &str) -> Result<Self> {
        Self::open_directory(Self::directory_for(root, application)?)
    }

    fn directory_for(root: Option<&Path>, application: &str) -> Result<PathBuf> {
        let state_home = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join(".local/state"))
            })
            .context("set HOME or an absolute XDG_STATE_HOME for Arch DEB state")?;
        let scope = root.map_or_else(
            || "system".to_owned(),
            |path| {
                format!(
                    "root-{:x}",
                    Sha256::digest(path.as_os_str().as_encoded_bytes())
                )
            },
        );
        Ok(state_home.join("arch-deb").join(application).join(scope))
    }

    pub(crate) fn open_directory(directory: PathBuf) -> Result<Self> {
        let lock = Self::lock_file(&directory)?;
        lock.lock().context("lock Arch DEB state")?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    fn lock_file(directory: &Path) -> io::Result<File> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("lock"))
    }

    fn accept_snapshot(&self, release: &VerifiedRelease) -> Result<()> {
        let snapshot = self.directory.join("snapshot");
        if let Some(record) = read_record(&snapshot)? {
            let (timestamp, digest) = record
                .split_once(' ')
                .context("invalid stored Microsoft feed snapshot")?;
            let timestamp = timestamp
                .parse::<u64>()
                .context("invalid stored Microsoft feed date")?;
            ensure!(
                release.released_at > timestamp
                    || (release.released_at == timestamp && release.snapshot_sha256 == digest),
                "Microsoft feed snapshot predates or conflicts with the last verified snapshot"
            );
        }
        self.record(
            &snapshot,
            &format!("{} {}", release.released_at, release.snapshot_sha256),
        )
    }

    fn check_artifact(&self, release: &VerifiedRelease) -> Result<()> {
        let path = self
            .directory
            .join(format!("code-{}.sha256", release.version));
        if let Some(digest) = read_record(&path)? {
            ensure!(
                digest == release.sha256,
                "Microsoft changed the signed package bytes for VS Code {}",
                release.version
            );
        }
        Ok(())
    }

    fn record_artifact(&self, release: &VerifiedRelease) -> Result<()> {
        let path = self
            .directory
            .join(format!("code-{}.sha256", release.version));
        self.record(&path, &release.sha256)
    }

    fn record(&self, path: &Path, value: &str) -> Result<()> {
        let mut file = NamedTempFile::new_in(&self.directory)?;
        writeln!(file, "{value}")?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(feature = "desktop")]
fn wait_for_menu_lock(lock: &File, timeout: Duration) -> io::Result<bool> {
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(true),
            Err(fs::TryLockError::WouldBlock) => (),
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

fn read_record(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(record) => Ok(Some(record.trim_end().to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "desktop")]
    use super::{DesktopReview, Duration, Path, State, wait_for_menu_lock};
    use super::{PACKAGE, reports_missing_package};

    #[cfg(feature = "desktop")]
    #[test]
    fn menu_state_lock_times_out_and_retries_after_release() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let owner = State::open_directory(directory.path().to_path_buf())?;
        let menu = State::lock_file(directory.path())?;
        assert!(!wait_for_menu_lock(&menu, Duration::from_millis(25))?);

        std::thread::scope(|scope| -> anyhow::Result<()> {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                drop(owner);
            });
            assert!(wait_for_menu_lock(&menu, Duration::from_secs(2))?);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn recognizes_an_absent_native_package_after_pacman_warnings() {
        let missing = format!("error: package '{PACKAGE}' was not found");
        let warning = "warning: bash: unknown key '%INSTALLED_DB%' in local database";
        assert!(reports_missing_package(&missing, PACKAGE));
        assert!(reports_missing_package(
            &format!("{warning}\n{missing}\n"),
            PACKAGE
        ));
        assert!(!reports_missing_package(warning, PACKAGE));
        assert!(!reports_missing_package(
            &format!("{missing}\nerror: failed to read the local database"),
            PACKAGE
        ));
        assert!(!reports_missing_package(&missing, "different-package"));
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn desktop_packaging_revision_can_update_the_same_microsoft_release() -> anyhow::Result<()> {
        use std::cmp::Ordering;

        let version = "1.149.0-1796167719";
        assert_eq!(
            super::compare_candidate(version, "1.149.0-1796167719.1")?,
            Ordering::Greater
        );
        assert_eq!(
            super::compare_candidate(version, "1.149.0-1796167719.2")?,
            Ordering::Equal
        );
        Ok(())
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn rollback_requires_an_older_upstream_release() -> anyhow::Result<()> {
        let candidate = "1.148.0-1795526052";
        let digest = "a".repeat(64);
        for installed in [
            None,
            Some("1.147.0-1795000000.1"),
            Some("1.148.0-1795526052.1"),
        ] {
            let review = DesktopReview::verified(
                candidate.to_owned(),
                digest.clone(),
                256,
                None,
                installed.map(str::to_owned),
            )?;
            assert!(review.rollback_from().is_none());
            assert!(review.approve_rollback(None, installed).is_err());
        }

        let installed = "1.149.0-1796167719.1";
        let mut review = DesktopReview::verified(
            candidate.to_owned(),
            digest,
            256,
            None,
            Some(installed.to_owned()),
        )?;
        assert_eq!(review.version, candidate);
        assert_eq!(review.rollback_from(), Some("1.149.0-1796167719"));
        assert!(review.approve_rollback(None, Some(installed)).is_ok());
        review.version = "1.149.0-1796167719".into();
        assert!(review.approve_rollback(None, Some(installed)).is_err());
        Ok(())
    }

    #[cfg(feature = "desktop")]
    #[test]
    fn rollback_approval_binds_pacman_root_full_version_and_archive_bytes() -> anyhow::Result<()> {
        let root = Some(Path::new("/first-arch-root"));
        let installed = "1.149.0-1796167719.1";
        let digest = "a".repeat(64);
        let review = DesktopReview::verified(
            "1.148.0-1795526052".into(),
            digest.clone(),
            256,
            root,
            Some(installed.to_owned()),
        )?;
        let approval = review.approve_rollback(root, Some(installed))?;
        approval.verify_archive(&digest, 256)?;
        assert!(approval.verify_archive(&digest, 255).is_err());
        assert!(approval.verify_archive(&"b".repeat(64), 256).is_err());

        // The legacy CLI build can have the same upstream version without the desktop revision.
        assert!(
            review
                .approve_rollback(root, Some("1.149.0-1796167719"))
                .is_err()
        );
        assert!(review.approve_rollback(root, None).is_err());
        assert!(review.approve_rollback(None, Some(installed)).is_err());
        assert!(
            review
                .approve_rollback(Some(Path::new("/other-arch-root")), Some(installed))
                .is_err()
        );
        Ok(())
    }
}
