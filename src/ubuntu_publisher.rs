use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(test)]
use tempfile::tempdir;
use tempfile::{NamedTempFile, tempdir_in};

use crate::ardia_release;
use crate::desktop_install::user_directory;
use crate::local_deb::{SourceStamp, debian_cmp};
use crate::publisher_feed::{self, Release, Source, VersionNotListed};
use crate::ubuntu::Package;
use crate::ubuntu_release::{Architecture, is_supported_package_architecture};
use crate::ubuntu_repository_hints::{self, RepositoryHint};
use crate::vscode::State;

// Allow the bounded public key in the hint, the confirmed pin and the receipt.
const MAX_RECORD_BYTES: u64 = 512 * 1024;
const CACHE_DIRECTORY: &str = "ubuntu-publisher-cache";

// An explicitly pinned source can be checked even when the publisher no longer
// lists the installed package. Verification of the installed bytes is separate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    pin: Option<Source>,
    artifact: Option<Artifact>,
}

impl Record {
    fn sources(&self) -> impl Iterator<Item = &Source> {
        self.pin.iter().chain(
            self.artifact
                .iter()
                .filter_map(|artifact| artifact.verified_by.as_ref()),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Artifact {
    version: String,
    sha256: String,
    size: u64,
    verified_by: Option<Source>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verified_ardia: bool,
    hint: Option<RepositoryHint>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Current(Box<Record>),
    Legacy {
        source: Box<Source>,
        version: String,
        architecture: String,
        sha256: String,
        size: u64,
    },
}

pub(crate) struct Import {
    record: Record,
    pub(crate) discovery: Option<Result<bool>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryBinding {
    name: String,
    architecture: String,
    pin: Option<Source>,
    artifact: Artifact,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    companion: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaces_architecture: Option<String>,
}

impl RecoveryBinding {
    pub(crate) fn companion(
        candidate: &publisher_feed::CompanionCandidate,
        source: &Source,
    ) -> Self {
        let mut source = source.clone();
        source.package = candidate.name.clone();
        let release = &candidate.release;
        Self {
            name: candidate.name.clone(),
            architecture: release.architecture.clone(),
            pin: None,
            artifact: Artifact {
                version: release.version.clone(),
                sha256: release.sha256.to_ascii_lowercase(),
                size: release.size,
                verified_by: Some(source),
                verified_ardia: false,
                hint: None,
            },
            companion: true,
            replaces_architecture: None,
        }
    }

    pub(crate) fn prior_companion_receipt(
        &self,
        state: &State,
        package: &Package,
    ) -> Result<Option<(u64, String)>> {
        if !self.companion
            || self.name != package.name
            || self.architecture != package.architecture
            || debian_cmp(&self.artifact.version, &package.version) != Ordering::Greater
        {
            return Ok(None);
        }
        let record = load(state.directory(), &package.name, &package.architecture)?;
        Ok(record
            .artifact
            .filter(|prior| {
                record.pin.is_none()
                    && prior.version == package.version
                    && prior.verified_by.is_some()
                    && prior.verified_by == self.artifact.verified_by
            })
            .map(|prior| (prior.size, prior.sha256.to_ascii_lowercase())))
    }

    pub(crate) fn verified(&self) -> bool {
        self.artifact.verified_by.is_some() || self.artifact.verified_ardia
    }

    pub(super) fn verified_against(&self, source: &Source) -> bool {
        self.artifact.verified_by.as_ref() == Some(source)
    }

    pub(crate) fn matches(
        &self,
        name: &str,
        architecture: &str,
        version: &str,
        size: u64,
        digest: &str,
    ) -> bool {
        self.name == name
            && self.architecture == architecture
            && self.artifact.version == version
            && self.artifact.size == size
            && self.artifact.sha256.eq_ignore_ascii_case(digest)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        validate_record_identity(&self.name, &self.architecture)?;
        ensure!(
            !self.companion
                || (self.pin.is_none()
                    && self.artifact.verified_by.is_some()
                    && self.artifact.hint.is_none()),
            "Invalid signed companion binding in the Ubuntu recovery record."
        );
        if let Some(previous) = &self.replaces_architecture {
            ensure!(
                !self.companion
                    && self.verified()
                    && [Architecture::Amd64, Architecture::Arm64]
                        .into_iter()
                        .any(|native| {
                            native.alternate_main_architecture(&self.architecture)
                                == Some(previous.as_str())
                        }),
                "Invalid replaced architecture in the Ubuntu publisher recovery record."
            );
        }
        validate_sources(
            &self.name,
            self.pin.iter().chain(&self.artifact.verified_by),
        )?;
        self.artifact.validate()?;
        self.artifact.validate_ardia(&self.name, &self.architecture)
    }
}

impl Import {
    pub(crate) fn recovery_binding(&self, package: &Package) -> Option<RecoveryBinding> {
        let artifact = self.record.artifact.as_ref()?;
        Some(RecoveryBinding {
            name: package.name.clone(),
            architecture: package.architecture.clone(),
            pin: self.record.pin.clone(),
            artifact: artifact.clone(),
            companion: false,
            replaces_architecture: None,
        })
    }
}

pub(crate) enum Check {
    Unlinked,
    Current,
    Available(Box<Update>),
}

pub(crate) enum FeedPreview {
    Unknown,
    Unmatched,
    Verified {
        publisher: String,
        repository: String,
    },
}

pub(crate) struct Update {
    pub(crate) version: String,
    pub(crate) architecture: String,
    pub(crate) publisher: String,
    pub(crate) repository: String,
    pub(crate) links_feed: bool,
    scope: PathBuf,
    base_version: String,
    base_architecture: String,
    expected: Record,
    source: UpdateSource,
}

enum UpdateSource {
    Apt {
        source: Box<Source>,
        candidate: Release,
    },
    Ardia(ardia_release::Release),
}

impl RepositoryHint {
    pub(crate) fn bundled_source(&self, package: &str) -> Result<Option<Source>> {
        self.bundled_key
            .as_deref()
            .map(|key| {
                Source::from_bundled_key(
                    package,
                    &self.repository,
                    &self.suite,
                    &self.component,
                    key,
                    self.fingerprint.as_deref(),
                )
            })
            .transpose()
    }
}

pub(crate) fn linked_source(state: &State, package: &Package) -> Result<Source> {
    load(state.directory(), &package.name, &package.architecture)?
        .pin
        .or_else(|| publisher_feed::builtin(&package.name))
        .context("No signed publisher repository is linked to this Ubuntu package.")
}

pub(crate) fn discover_feed(
    directory: Option<&Path>,
    package: &Package,
    input: &File,
    stamp: SourceStamp,
    architecture: Architecture,
) -> Result<FeedPreview> {
    let source = preview_source(directory, package)?;
    if source.is_none() && !ardia_package(package) {
        return Ok(FeedPreview::Unknown);
    }
    let cache = match directory {
        Some(directory) => directory.join(CACHE_DIRECTORY),
        None => {
            user_directory("XDG_CACHE_HOME", ".cache")?.join("arch-deb/ubuntu-publisher-preview")
        }
    };
    if directory.is_none() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cache)
            .context("Prepare the Ubuntu publisher preview cache")?;
    }
    let work = directory.unwrap_or(&cache);
    let (expected_size, expected_hash, publisher, repository) = if let Some(source) = source {
        let Some(expected) = listed_release(&source, work, &cache, package, architecture)? else {
            return Ok(FeedPreview::Unmatched);
        };
        let publisher = catalog_name(&source)
            .unwrap_or(&source.repository)
            .to_owned();
        (expected.size, expected.sha256, publisher, source.repository)
    } else {
        let work = tempdir_in(work).context("Prepare Ardia publisher verification storage")?;
        let expected = ardia_release::exact(work.path(), &package.version)?;
        (
            expected.size,
            expected.sha256,
            ardia_release::PUBLISHER.to_owned(),
            ardia_release::REPOSITORY.to_owned(),
        )
    };
    if expected_size != stamp.bytes {
        return Ok(FeedPreview::Unmatched);
    }

    let mut hasher = Sha256::new();
    let size = io::copy(&mut input.take(stamp.bytes.saturating_add(1)), &mut hasher)?;
    ensure!(
        size == stamp.bytes && SourceStamp::read(input)? == stamp,
        "The selected Debian archive changed during publisher verification."
    );
    if !expected_hash.eq_ignore_ascii_case(&format!("{:x}", hasher.finalize())) {
        return Ok(FeedPreview::Unmatched);
    }
    Ok(FeedPreview::Verified {
        publisher,
        repository,
    })
}

fn preview_source(directory: Option<&Path>, package: &Package) -> Result<Option<Source>> {
    let pinned = directory
        .map(|directory| load(directory, &package.name, &package.architecture))
        .transpose()?
        .and_then(|record| record.pin);
    Ok(pinned.or_else(|| publisher_feed::builtin(&package.name)))
}

fn listed_release(
    source: &Source,
    work: &Path,
    cache: &Path,
    package: &Package,
    architecture: Architecture,
) -> Result<Option<Release>> {
    let work = tempdir_in(work).context("Prepare Ubuntu publisher verification storage")?;
    match publisher_feed::resolve_architecture(
        source,
        work.path(),
        cache,
        Some(&package.version),
        &package.architecture,
        architecture,
    ) {
        Ok(release) => Ok(Some(release)),
        Err(error) if error.is::<VersionNotListed>() => Ok(None),
        Err(error) => Err(error).context("Check the package against its publisher"),
    }
}

pub(crate) fn prepare_import(
    state: &State,
    package: &Package,
    archive: &Path,
    (size, sha256): (u64, String),
    architecture: Architecture,
    offline: bool,
    progress: &impl Fn(&str),
) -> Result<Import> {
    let prior = load(state.directory(), &package.name, &package.architecture)?;
    let previous = prior.artifact.filter(|artifact| {
        offline
            && artifact.version == package.version
            && artifact.size == size
            && artifact.sha256.eq_ignore_ascii_case(&sha256)
    });
    let artifact = Artifact {
        version: package.version.clone(),
        sha256,
        size,
        verified_ardia: previous
            .as_ref()
            .is_some_and(|artifact| artifact.verified_ardia),
        verified_by: previous.and_then(|artifact| artifact.verified_by),
        hint: None,
    };
    prepare_artifact(
        state,
        package,
        archive,
        artifact,
        prior.pin,
        architecture,
        (!offline).then_some(progress),
    )
}

fn prepare_artifact(
    state: &State,
    package: &Package,
    archive: &Path,
    mut artifact: Artifact,
    pin: Option<Source>,
    architecture: Architecture,
    progress: Option<&dyn Fn(&str)>,
) -> Result<Import> {
    let catalog = publisher_feed::builtin(&package.name);
    let mut discovery =
        progress
            .zip(pin.as_ref().or(catalog.as_ref()))
            .map(|(progress, source)| {
                progress(&format!(
                    "Checking the signed publisher feed for {}.",
                    package.name
                ));
                let Some(release) = listed_release(
                    source,
                    state.directory(),
                    &cache(state),
                    package,
                    architecture,
                )?
                else {
                    return Ok(false);
                };
                if !artifact.matches(&release) {
                    return Ok(false);
                }
                artifact.verified_by = Some(source.clone());
                Ok(true)
            });
    if discovery.is_none() && ardia_package(package) {
        discovery = progress.map(|progress| {
            progress("Verifying Ardia’s signed release.");
            let work = tempdir_in(state.directory())?;
            let release = ardia_release::exact(work.path(), &package.version)?;
            artifact.verified_ardia = artifact.matches_ardia(&release);
            Ok(artifact.verified_ardia)
        });
    }
    if pin.is_none() && artifact.verified_by.is_none() && !artifact.verified_ardia {
        artifact.hint = File::open(archive)
            .and_then(|file| {
                ubuntu_repository_hints::from_archive(file, architecture)
                    .map_err(std::io::Error::other)
            })
            .ok()
            .flatten();
        if let Some(hint) = &mut artifact.hint
            && hint.bundled_key.is_some()
            && hint.bundled_source(&package.name).is_err()
        {
            hint.bundled_key = None;
        }
    }
    Ok(Import {
        record: Record {
            pin,
            artifact: Some(artifact),
        },
        discovery,
    })
}

pub(crate) fn prepare_linked_archive(
    state: &State,
    package: &Package,
    archive: &Path,
    size: u64,
    sha256: String,
    source: &Source,
    progress: &impl Fn(&str),
) -> Result<Import> {
    ensure!(
        source.package == package.name,
        "The approved publisher feed belongs to another package."
    );
    let architecture = Architecture::native()?;
    if source.bundled_key.is_some() {
        let hint = ubuntu_repository_hints::from_archive(File::open(archive)?, architecture)?
            .context("The reviewed archive no longer supplies its bundled repository settings.")?;
        ensure!(
            hint.bundled_source(&package.name)?.as_ref() == Some(source),
            "The selected archive does not contain the approved bundled repository key."
        );
    }
    let artifact = Artifact {
        version: package.version.clone(),
        sha256,
        size,
        verified_by: None,
        verified_ardia: false,
        hint: None,
    };
    let mut prepared = prepare_artifact(
        state,
        package,
        archive,
        artifact,
        Some(source.clone()),
        architecture,
        Some(progress),
    )?;
    match prepared.discovery.take() {
        Some(Ok(true)) => prepared.discovery = Some(Ok(true)),
        Some(Err(error)) => return Err(error),
        _ => anyhow::bail!(
            "The selected archive does not match the approved publisher’s signed package."
        ),
    }
    Ok(prepared)
}

pub(crate) fn companion_candidates(
    state: &State,
    source: &Source,
    work: &Path,
    architectures: &[&str],
) -> Result<Vec<publisher_feed::CompanionCandidate>> {
    publisher_feed::companion_candidates(source, work, &cache(state), architectures)
}

pub(crate) fn linked_companion(state: &State, package: &Package, source: &Source) -> Result<bool> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    let mut comparable = source.clone();
    comparable.package = package.name.clone();
    Ok(record.pin.is_none() && verified(&record, package, &comparable))
}

impl Artifact {
    fn validate(&self) -> Result<()> {
        crate::deb::validate_version(&self.version)?;
        ensure!(
            self.size > 0
                && self.sha256.len() == 64
                && self.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid checksum in the saved Ubuntu publisher record."
        );
        Ok(())
    }

    fn matches(&self, release: &Release) -> bool {
        self.version == release.version
            && self.size == release.size
            && self.sha256 == release.sha256
    }

    fn matches_ardia(&self, release: &ardia_release::Release) -> bool {
        self.version == release.version
            && self.size == release.size
            && self.sha256.eq_ignore_ascii_case(&release.sha256)
    }

    fn validate_ardia(&self, name: &str, architecture: &str) -> Result<()> {
        ensure!(
            !self.verified_ardia
                || (name == ardia_release::PACKAGE
                    && architecture == ardia_release::ARCHITECTURE
                    && self.verified_by.is_none()
                    && self.hint.is_none()),
            "Invalid Ardia release receipt in the saved Ubuntu publisher record."
        );
        Ok(())
    }
}

pub(crate) fn invalidate(state: &State, package: &Package, import: &Import) -> Result<()> {
    let Some(pin) = &import.record.pin else {
        return forget(state, package);
    };
    // A cancelled local reinstall may leave newly unpacked bytes at the same version.
    save(
        state.directory(),
        &package.name,
        &package.architecture,
        &Record {
            pin: Some(pin.clone()),
            artifact: None,
        },
    )
}

pub(crate) fn require_saved_archive(
    state: &State,
    package: &Package,
    size: u64,
    sha256: &str,
) -> Result<()> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    if let Some(artifact) = record
        .artifact
        .filter(|item| item.version == package.version)
    {
        ensure!(
            artifact.size == size && artifact.sha256.eq_ignore_ascii_case(sha256),
            "The chosen .deb for {} does not match the original archive’s saved checksum.",
            package.name
        );
    }
    Ok(())
}

pub(crate) struct RecoveryDownload {
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

pub(crate) fn has_recovery_source(
    directory: &Path,
    package: &Package,
    saved: Option<(u64, &str)>,
) -> Result<bool> {
    let record = load(directory, &package.name, &package.architecture)?;
    Ok(recovery_source(&record, package, saved)?.is_some())
}

fn recovery_source<'a>(
    record: &'a Record,
    package: &Package,
    saved: Option<(u64, &'a str)>,
) -> Result<Option<(&'a Source, u64, &'a str)>> {
    let artifact = record
        .artifact
        .as_ref()
        .filter(|item| item.version == package.version);
    let Some(source) = record
        .pin
        .as_ref()
        .or_else(|| artifact.and_then(|item| item.verified_by.as_ref()))
    else {
        return Ok(None);
    };
    let Some((size, digest)) =
        saved.or_else(|| artifact.map(|item| (item.size, item.sha256.as_str())))
    else {
        return Ok(None);
    };
    ensure!(
        artifact.is_none_or(|item| item.size == size && item.sha256.eq_ignore_ascii_case(digest)),
        "The saved archive checksums for this package disagree."
    );
    Ok(Some((source, size, digest)))
}

pub(crate) fn fetch_recovery_archive(
    state: &State,
    package: &Package,
    saved: Option<(u64, &str)>,
    work: &Path,
    progress: &impl Fn(&str),
) -> Result<Option<RecoveryDownload>> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    if ardia_package(package)
        && active_source(&record, package).is_none()
        && let Some(artifact) = record
            .artifact
            .as_ref()
            .filter(|artifact| artifact.version == package.version && artifact.verified_ardia)
    {
        let result = (|| -> Result<RecoveryDownload> {
            progress("Checking the signed release for the original Ardia archive.");
            let release = ardia_release::exact(work, &package.version)?;
            ensure!(
                artifact.matches_ardia(&release)
                    && saved.is_none_or(|(size, hash)| {
                        release.size == size && release.sha256.eq_ignore_ascii_case(hash)
                    }),
                "The signed release lists different bytes from the saved archive receipt."
            );
            let path = ardia_release::download(work, &release)?;
            Ok(RecoveryDownload {
                path,
                size: release.size,
                sha256: release.sha256,
            })
        })();
        return result
            .map(Some)
            .context("Recover Ardia from its signed release");
    }
    let Some((source, size, digest)) = recovery_source(&record, package, saved)? else {
        return Ok(None);
    };
    let result: Result<RecoveryDownload> = (|| {
        progress(&format!(
            "Checking the approved publisher feed for {} {} ({}).",
            package.name, package.version, package.architecture
        ));
        let archive = publisher_feed::resolve_architecture(
            source,
            work,
            &cache(state),
            Some(&package.version),
            &package.architecture,
            Architecture::native()?,
        )?;
        ensure!(
            archive.size == size && archive.sha256.eq_ignore_ascii_case(digest),
            "The signed publisher index lists different bytes for this version than the saved archive receipt."
        );
        progress(&format!(
            "Downloading the original signed archive for {} {}.",
            package.name, package.version
        ));
        let path = publisher_feed::download(source, &archive, work)?;
        Ok(RecoveryDownload {
            path,
            size,
            sha256: archive.sha256.to_ascii_lowercase(),
        })
    })();
    result.map(Some).map_err(|error| anyhow::anyhow!(
        "Could not recover {} {} ({}) in {} from its approved publisher feed.\n{error:#}\n\nChoose original .deb files… to supply the archive.",
        package.name, package.version, package.architecture, package.release
    ))
}

pub(crate) fn remember_recovered_archive(
    state: &State,
    package: &Package,
    size: u64,
    sha256: &str,
) -> Result<()> {
    let mut record = load(state.directory(), &package.name, &package.architecture)?;
    if record.artifact.as_ref().is_some_and(|item| {
        item.version == package.version
            && item.size == size
            && item.sha256.eq_ignore_ascii_case(sha256)
    }) {
        return Ok(());
    }
    record.artifact = Some(Artifact {
        version: package.version.clone(),
        sha256: sha256.to_owned(),
        size,
        verified_by: None,
        verified_ardia: false,
        hint: None,
    });
    save(
        state.directory(),
        &package.name,
        &package.architecture,
        &record,
    )
}

pub(crate) fn remember_recovery_binding(
    state: &State,
    package: &Package,
    size: u64,
    digest: &str,
    bindings: &[RecoveryBinding],
    installed: &[Package],
) -> Result<bool> {
    let Some(binding) = bindings.iter().find(|binding| {
        binding.matches(
            &package.name,
            &package.architecture,
            &package.version,
            size,
            digest,
        )
    }) else {
        return Ok(false);
    };
    binding.validate()?;
    save(
        state.directory(),
        &package.name,
        &package.architecture,
        &Record {
            pin: binding.pin.clone(),
            artifact: Some(binding.artifact.clone()),
        },
    )?;
    if let Some(replaced) = &binding.replaces_architecture
        && !installed
            .iter()
            .any(|prior| prior.name == package.name && prior.architecture == *replaced)
    {
        forget_identity(state, &package.name, replaced)?;
    }
    Ok(true)
}

pub(crate) fn hint(state: &State, package: &Package) -> Result<Option<RepositoryHint>> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    Ok(record
        .artifact
        .filter(|item| item.version == package.version)
        .and_then(|item| item.hint))
}

pub(super) fn configured_source(state: &State, package: &Package) -> Result<Option<Source>> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    Ok(active_source(&record, package).cloned())
}

pub(super) fn verified_source_digest(
    directory: &Path,
    package: &Package,
    source: &Source,
) -> Result<Option<String>> {
    let record = load(directory, &package.name, &package.architecture)?;
    if active_source(&record, package) != Some(source) {
        return Ok(None);
    }
    Ok(record
        .artifact
        .filter(|item| item.version == package.version && item.verified_by.as_ref() == Some(source))
        .map(|item| item.sha256))
}

pub(crate) fn source(state: &State, package: &Package) -> Result<Option<(String, bool)>> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    let apt = active_source(&record, package).map(|source| {
        let label = if source.bundled_key.is_some() {
            format!("{} · Bundled key", source.repository)
        } else {
            catalog_name(source).map_or_else(
                || source.repository.clone(),
                |publisher| format!("{publisher} ({})", source.repository),
            )
        };
        (label, verified(&record, package, source))
    });
    Ok(apt.or_else(|| {
        ardia_package(package).then(|| {
            (
                format!(
                    "{} ({})",
                    ardia_release::PUBLISHER,
                    ardia_release::REPOSITORY
                ),
                record.artifact.as_ref().is_some_and(|artifact| {
                    artifact.version == package.version && artifact.verified_ardia
                }),
            )
        })
    }))
}

pub(crate) fn configure(
    state: &State,
    package: &Package,
    architecture: Architecture,
    source: Source,
) -> Result<Check> {
    ensure!(
        package.name == source.package,
        "The feed was requested for a different package."
    );
    check_source(state, package, architecture, source, true, None)
}

pub(crate) fn check(state: &State, package: &Package, architecture: Architecture) -> Result<Check> {
    check_with_refresh(state, package, architecture, None)
}

pub(crate) fn check_with_refresh(
    state: &State,
    package: &Package,
    architecture: Architecture,
    refresh: Option<&mut publisher_feed::UpdateRefresh>,
) -> Result<Check> {
    let record = load(state.directory(), &package.name, &package.architecture)?;
    if let Some(source) = active_source(&record, package) {
        return check_source(state, package, architecture, source.clone(), false, refresh);
    }
    if ardia_package(package) {
        return check_ardia(state, package, record);
    }
    Ok(Check::Unlinked)
}

fn ardia_package(package: &Package) -> bool {
    package.name == ardia_release::PACKAGE && package.architecture == ardia_release::ARCHITECTURE
}

fn check_ardia(state: &State, package: &Package, mut record: Record) -> Result<Check> {
    let work =
        tempdir_in(state.directory()).context("Prepare Ardia update verification storage")?;
    let candidate = ardia_release::latest(work.path())?;
    let ordering = debian_cmp(&candidate.version, &package.version);
    let installed = record
        .artifact
        .as_mut()
        .filter(|artifact| artifact.version == package.version);
    if let Some(installed) = installed
        && !installed.verified_ardia
    {
        let exact = if ordering == Ordering::Equal {
            candidate.clone()
        } else {
            let installed_work = tempdir_in(state.directory())?;
            ardia_release::exact(installed_work.path(), &package.version)?
        };
        ensure!(
            installed.matches_ardia(&exact),
            "The installed Ardia archive differs from the publisher’s signed bytes. Open the original publisher .deb to link updates."
        );
        installed.verified_ardia = true;
        installed.verified_by = None;
        installed.hint = None;
        save(
            state.directory(),
            &package.name,
            &package.architecture,
            &record,
        )?;
    }
    if ordering != Ordering::Greater {
        return Ok(Check::Current);
    }
    let links_feed = !record
        .artifact
        .as_ref()
        .is_some_and(|artifact| artifact.version == package.version && artifact.verified_ardia);
    Ok(Check::Available(Box::new(Update {
        version: candidate.version.clone(),
        architecture: package.architecture.clone(),
        publisher: ardia_release::PUBLISHER.to_owned(),
        repository: ardia_release::REPOSITORY.to_owned(),
        links_feed,
        scope: state.directory().to_path_buf(),
        base_version: package.version.clone(),
        base_architecture: package.architecture.clone(),
        expected: record,
        source: UpdateSource::Ardia(candidate),
    })))
}

fn check_source(
    state: &State,
    package: &Package,
    architecture: Architecture,
    source: Source,
    configure: bool,
    refresh: Option<&mut publisher_feed::UpdateRefresh>,
) -> Result<Check> {
    let mut record = load(state.directory(), &package.name, &package.architecture)?;
    let use_bundled_key = configure && source.bundled_key.is_some();
    if use_bundled_key {
        let hint = record
            .artifact
            .as_ref()
            .filter(|item| item.version == package.version)
            .and_then(|item| item.hint.as_ref())
            .context("The installed package no longer has the reviewed bundled repository key.")?;
        ensure!(
            hint.bundled_source(&package.name)?.as_ref() == Some(&source),
            "The bundled repository changed since you reviewed it. Open Add update feed again."
        );
    }
    let work =
        tempdir_in(state.directory()).context("Prepare Ubuntu publisher verification storage")?;
    let (current, candidate) = publisher_feed::resolve_upgrade(
        &source,
        work.path(),
        &cache(state),
        &package.version,
        &package.architecture,
        architecture,
        refresh,
    )?;
    ensure!(
        !use_bundled_key || current.is_some(),
        "The bundled feed must list the exact installed package before its key can be added."
    );
    let mut changed = false;
    if let Some((installed, exact)) = record
        .artifact
        .as_mut()
        .filter(|installed| installed.version == package.version)
        .zip(current.as_ref())
    {
        ensure!(
            installed.matches(exact),
            "{} {} differs from the package listed at that version in the signed feed. Install the publisher’s original file to link this release.",
            package.name,
            package.version
        );
        if installed.verified_by.as_ref() != Some(&source) {
            installed.verified_ardia = false;
            installed.verified_by = Some(source.clone());
            changed = true;
        }
    }
    if configure && record.pin.as_ref() != Some(&source) {
        record.pin = Some(source.clone());
        changed = true;
    }
    if changed {
        save(
            state.directory(),
            &package.name,
            &package.architecture,
            &record,
        )?;
    }
    if debian_cmp(&candidate.version, &package.version) != Ordering::Greater {
        return Ok(Check::Current);
    }
    let links_feed = !verified(&record, package, &source);
    Ok(Check::Available(Box::new(Update {
        version: candidate.version.clone(),
        architecture: candidate.architecture.clone(),
        publisher: catalog_name(&source)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Publisher signing key {}", source.fingerprint)),
        repository: source.repository.clone(),
        links_feed,
        scope: state.directory().to_path_buf(),
        base_version: package.version.clone(),
        base_architecture: package.architecture.clone(),
        expected: record,
        source: UpdateSource::Apt {
            source: Box::new(source),
            candidate,
        },
    })))
}

pub(crate) fn download(
    state: &State,
    package: &Package,
    update: &Update,
    work: &Path,
) -> Result<PathBuf> {
    verify_update(state, package, update)?;
    match &update.source {
        UpdateSource::Apt { source, candidate } => {
            publisher_feed::download(source, candidate, work)
        }
        UpdateSource::Ardia(candidate) => ardia_release::download(work, candidate),
    }
}

impl Update {
    pub(crate) fn apt_source(&self) -> Option<&Source> {
        match &self.source {
            UpdateSource::Apt { source, .. } => Some(source),
            UpdateSource::Ardia(_) => None,
        }
    }

    pub(crate) fn recovery_binding(
        &self,
        package: &Package,
        size: u64,
        digest: &str,
    ) -> Result<RecoveryBinding> {
        let (matches, expected_size, hash) = match &self.source {
            UpdateSource::Apt { source, candidate } => (
                source.package == package.name,
                candidate.size,
                &candidate.sha256,
            ),
            UpdateSource::Ardia(candidate) => {
                (ardia_package(package), candidate.size, &candidate.sha256)
            }
        };
        ensure!(
            matches
                && self.architecture == package.architecture
                && self.version == package.version
                && expected_size == size
                && hash.eq_ignore_ascii_case(digest),
            "The staged Debian archive differs from the approved publisher update."
        );
        Ok(RecoveryBinding {
            name: package.name.clone(),
            architecture: package.architecture.clone(),
            pin: self.expected.pin.clone(),
            artifact: Artifact {
                version: package.version.clone(),
                sha256: hash.clone(),
                size,
                verified_by: self.apt_source().cloned(),
                verified_ardia: matches!(self.source, UpdateSource::Ardia(_)),
                hint: None,
            },
            companion: false,
            replaces_architecture: (self.base_architecture != package.architecture)
                .then(|| self.base_architecture.clone()),
        })
    }
}

pub(crate) fn forget(state: &State, package: &Package) -> Result<()> {
    forget_identity(state, &package.name, &package.architecture)
}

pub(crate) fn forget_identity(state: &State, name: &str, architecture: &str) -> Result<()> {
    if !is_supported_package_architecture(architecture) {
        return Ok(());
    }
    let path = record_path(state.directory(), name, architecture)?;
    match fs::remove_file(path) {
        Ok(()) => File::open(state.directory())?
            .sync_all()
            .map_err(Into::into),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Remove the saved Ubuntu publisher record"),
    }
}

fn verify_update(state: &State, package: &Package, update: &Update) -> Result<()> {
    let alternate = Architecture::native()?.alternate_main_architecture(&package.architecture);
    let active = active_source(&update.expected, package);
    let exact_source = match &update.source {
        UpdateSource::Apt { source, .. } => {
            source.package == package.name && active == Some(source)
        }
        UpdateSource::Ardia(_) => ardia_package(package) && active.is_none(),
    };
    ensure!(
        state.directory() == update.scope
            && exact_source
            && update.base_version == package.version
            && update.base_architecture == package.architecture
            && (update.architecture == package.architecture
                || alternate == Some(update.architecture.as_str()))
            && load(state.directory(), &package.name, &package.architecture)? == update.expected,
        "The installed Ubuntu package or its publisher source changed. Check for updates again."
    );
    ensure!(
        debian_cmp(&update.version, &package.version) == Ordering::Greater,
        "The reviewed Ubuntu publisher update is not newer than the installed release."
    );
    Ok(())
}

fn active_source<'a>(record: &'a Record, package: &Package) -> Option<&'a Source> {
    record.pin.as_ref().or_else(|| {
        record
            .artifact
            .as_ref()
            .filter(|item| item.version == package.version)
            .and_then(|item| item.verified_by.as_ref())
            .filter(|source| catalog_name(source).is_some())
    })
}

fn verified(record: &Record, package: &Package, source: &Source) -> bool {
    record.artifact.as_ref().is_some_and(|item| {
        item.version == package.version && item.verified_by.as_ref() == Some(source)
    })
}

fn catalog_name(source: &Source) -> Option<&'static str> {
    publisher_feed::publisher_profile(&source.package)
        .filter(|(_, listed)| listed == source)
        .map(|(name, _)| name)
}

fn cache(state: &State) -> PathBuf {
    state.directory().join(CACHE_DIRECTORY)
}

fn validate_record_identity(name: &str, architecture: &str) -> Result<()> {
    ensure!(
        crate::ubuntu::valid_package_name(name),
        "Invalid Ubuntu publisher package name."
    );
    ensure!(
        is_supported_package_architecture(architecture),
        "Unsupported Ubuntu publisher package architecture."
    );
    Ok(())
}

fn validate_sources<'a>(name: &str, sources: impl IntoIterator<Item = &'a Source>) -> Result<()> {
    for source in sources {
        ensure!(
            source.package == name,
            "The saved publisher source belongs to a different Ubuntu package."
        );
        source.validate()?;
    }
    Ok(())
}

fn record_path(directory: &Path, name: &str, architecture: &str) -> Result<PathBuf> {
    validate_record_identity(name, architecture)?;
    let name = record_name(name);
    Ok(directory.join(format!("ubuntu-publisher-{name}.{architecture}.json")))
}

fn record_name(name: &str) -> String {
    if name.len() > 200 {
        format!("@{:x}", Sha256::digest(name.as_bytes()))
    } else {
        name.to_owned()
    }
}

fn load(directory: &Path, name: &str, architecture: &str) -> Result<Record> {
    let path = record_path(directory, name, architecture)?;
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Record::default()),
        Err(error) => return Err(error).context("Read the saved Ubuntu publisher record"),
    };
    let record = read_record(file, architecture)?;
    validate_sources(name, record.sources())?;
    if let Some(artifact) = &record.artifact {
        artifact.validate_ardia(name, architecture)?;
    }
    Ok(record)
}

pub(crate) fn validate_portable_record(file: File, name: &str, architecture: &str) -> Result<()> {
    let record = read_record(file, architecture)?;
    if let Some(artifact) = &record.artifact {
        artifact.validate_ardia(name, architecture)?;
    }
    for source in record.sources() {
        source.validate()?;
        ensure!(
            record_name(&source.package) == name,
            "The saved publisher source belongs to a different Ubuntu package."
        );
    }
    Ok(())
}

fn read_record(file: File, architecture: &str) -> Result<Record> {
    ensure!(
        file.metadata()?.len() <= MAX_RECORD_BYTES,
        "The saved Ubuntu publisher record exceeds its size limit."
    );
    let stored: Stored = serde_json::from_reader(file.take(MAX_RECORD_BYTES))
        .context("Read the saved Ubuntu publisher record")?;
    let record = match stored {
        Stored::Current(record) => *record,
        Stored::Legacy {
            source,
            version,
            architecture: previous,
            sha256,
            size,
        } => {
            ensure!(
                architecture == previous,
                "The publisher record has a different architecture."
            );
            Record {
                pin: None,
                artifact: Some(Artifact {
                    version,
                    sha256,
                    size,
                    verified_by: Some(*source),
                    verified_ardia: false,
                    hint: None,
                }),
            }
        }
    };
    if let Some(artifact) = &record.artifact {
        artifact.validate()?;
    }
    Ok(record)
}

fn save(directory: &Path, name: &str, architecture: &str, record: &Record) -> Result<()> {
    let path = record_path(directory, name, architecture)?;
    let mut file = NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, record)?;
    ensure!(
        file.as_file().metadata()?.len() <= MAX_RECORD_BYTES,
        "The Ubuntu publisher record exceeds its size limit."
    );
    file.as_file().sync_all()?;
    file.persist(path)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ardia_update_binds_identity_and_archive_without_an_apt_source() -> Result<()> {
        let workspace = tempdir()?;
        let state = State::open_directory(workspace.path().join("state"))?;
        let [installed]: [Package; 1] = crate::ubuntu::parse_packages(
            "installed\tardia\t0.2.49\tamd64\n",
            crate::ubuntu_release::Release::Noble,
        )?
        .try_into()
        .expect("one package");
        let expected = Record::default();
        let sha256 = "a".repeat(64);
        let release = ardia_release::Release {
            version: "0.2.50".into(),
            size: 1,
            sha256: sha256.clone(),
        };
        let update = Update {
            version: release.version.clone(),
            architecture: installed.architecture.clone(),
            publisher: ardia_release::PUBLISHER.into(),
            repository: ardia_release::REPOSITORY.into(),
            links_feed: true,
            scope: state.directory().to_owned(),
            base_version: installed.version.clone(),
            base_architecture: installed.architecture.clone(),
            expected,
            source: UpdateSource::Ardia(release),
        };
        verify_update(&state, &installed, &update)?;
        assert!(update.apt_source().is_none());
        let upgraded = Package {
            version: update.version.clone(),
            ..installed.clone()
        };
        let binding = update.recovery_binding(&upgraded, 1, &sha256)?;
        assert!(binding.verified());
        binding.validate()?;
        assert!(update.recovery_binding(&upgraded, 2, &sha256).is_err());
        assert!(
            update
                .recovery_binding(&upgraded, 1, &"b".repeat(64))
                .is_err()
        );
        assert!(verify_update(&state, &upgraded, &update).is_err());
        Ok(())
    }

    #[test]
    fn official_source_receipt_cannot_follow_a_replacement_pin() -> Result<()> {
        let workspace = tempdir()?;
        let mut package = crate::ubuntu::parse_packages(
            "installed\tcode\t1.149.0-1\tarm64\n",
            crate::ubuntu_release::Release::Noble,
        )?
        .pop()
        .context("Read test package")?;
        let source = publisher_feed::builtin("code").context("Read Microsoft catalog source")?;
        let mut record = Record {
            pin: None,
            artifact: Some(Artifact {
                version: package.version.clone(),
                sha256: "a".repeat(64),
                size: 123,
                verified_by: Some(source.clone()),
                verified_ardia: false,
                hint: None,
            }),
        };
        let store = |record: &Record| save(workspace.path(), "code", "arm64", record);
        let receipt =
            |package: &Package| verified_source_digest(workspace.path(), package, &source);
        store(&record)?;
        assert_eq!(receipt(&package)?, Some("a".repeat(64)));

        package.version = "1.150.0-1".into();
        assert!(receipt(&package)?.is_none());
        package.version = "1.149.0-1".into();
        record.pin = Some(Source::new(
            "code",
            "https://example.test/apt",
            "stable",
            "main",
            "https://example.test/key.gpg",
            &"B".repeat(40),
        )?);
        store(&record)?;
        assert!(receipt(&package)?.is_none());
        Ok(())
    }

    #[test]
    fn preview_uses_catalog_or_exact_ubuntu_publisher_pin() -> Result<()> {
        let workspace = tempdir()?;
        let release = crate::ubuntu_release::Release::Noble;
        let mut package =
            crate::ubuntu::parse_packages("installed\tcode\t1.0-1\tarm64\n", release)?
                .pop()
                .unwrap();
        let catalog = publisher_feed::builtin(&package.name);
        let explicit = Source::new(
            &package.name,
            "https://updates.example.test/apt",
            "stable",
            "main",
            "https://updates.example.test/key.gpg",
            &"A".repeat(40),
        )?;
        let pinned = Record {
            pin: Some(explicit.clone()),
            artifact: None,
        };
        save(workspace.path(), &package.name, "amd64", &pinned)?;
        assert_eq!(preview_source(Some(workspace.path()), &package)?, catalog);
        save(workspace.path(), &package.name, "arm64", &pinned)?;
        assert_eq!(
            preview_source(Some(workspace.path()), &package)?,
            Some(explicit)
        );
        assert_eq!(preview_source(None, &package)?, catalog);

        package.name = "unlisted-ubuntu-preview-fixture".into();
        assert!(preview_source(Some(workspace.path()), &package)?.is_none());
        Ok(())
    }

    #[test]
    fn reads_legacy_catalog_binding_in_its_original_release_and_architecture() -> Result<()> {
        let noble = tempdir()?;
        let jammy = tempdir()?;
        let name = "google-chrome-stable";
        let source = publisher_feed::builtin(name).unwrap();
        fs::write(
            record_path(noble.path(), name, "amd64")?,
            serde_json::to_vec(&serde_json::json!({
                "source": source,
                "architecture": "amd64",
                "version": "1:2.0~rc1",
                "sha256": "a".repeat(64),
                "size": 123,
            }))?,
        )?;
        let record = load(noble.path(), name, "amd64")?;
        assert!(record.pin.is_none());
        let artifact = record.artifact.unwrap();
        assert_eq!(artifact.verified_by, Some(source));
        assert_eq!(artifact.version, "1:2.0~rc1");
        assert!(load(noble.path(), name, "arm64")?.artifact.is_none());
        assert!(
            load(noble.path(), "google-chrome-beta", "amd64")?
                .artifact
                .is_none()
        );
        assert!(load(jammy.path(), name, "amd64")?.artifact.is_none());
        assert!(record_path(noble.path(), "../outside", "amd64").is_err());
        Ok(())
    }

    #[test]
    fn saves_specific_armhf_publisher_records() -> Result<()> {
        let workspace = tempdir()?;
        let name = "fixture-app";
        let source = Source::new(
            name,
            "https://example.test/apt",
            "stable",
            "main",
            "https://example.test/key.gpg",
            &"A".repeat(40),
        )?;
        let record = Record {
            pin: Some(source),
            artifact: None,
        };
        save(workspace.path(), name, "armhf", &record)?;
        assert_eq!(load(workspace.path(), name, "armhf")?, record);
        for architecture in ["arm64", "all", "i386"] {
            assert_eq!(
                load(workspace.path(), name, architecture)?,
                Record::default()
            );
        }
        Ok(())
    }
}
