use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir, tempdir_in};
use xz2::{read::XzDecoder, stream::Stream};

use crate::local_deb::debian_cmp;
use crate::ubuntu_release::{Architecture, is_supported_package_architecture};
use crate::vscode_feed::{parse_date, parse_fields, verify_blob, verify_pinned_signer};

const MAX_METADATA: u64 = 512 * 1024;
const MAX_INDEX: u64 = 16 * 1024 * 1024;
const MAX_PACKAGE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RELEASE_AGE: u64 = 90 * 24 * 60 * 60;
const MAX_KEY_AGE: u64 = 24 * 60 * 60;
pub(crate) const MAX_BUNDLED_KEY_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Source {
    pub(crate) package: String,
    pub(crate) repository: String,
    pub(crate) suite: String,
    pub(crate) component: String,
    pub(crate) key_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bundled_key: Option<Vec<u8>>,
    pub(crate) fingerprint: String,
    #[serde(default)]
    pub(crate) origin: Option<String>,
}

pub(crate) type PublisherFeed = Source;

impl Source {
    pub(crate) fn new(
        package: &str,
        repository: &str,
        suite: &str,
        component: &str,
        key_url: &str,
        fingerprint: &str,
    ) -> Result<Self> {
        let source = Self {
            package: package.trim().to_owned(),
            repository: repository.trim().trim_end_matches('/').to_owned(),
            suite: suite.trim().to_owned(),
            component: component.trim().to_owned(),
            key_url: key_url.trim().to_owned(),
            bundled_key: None,
            fingerprint: fingerprint
                .chars()
                .filter(|character| !character.is_ascii_whitespace())
                .flat_map(char::to_uppercase)
                .collect(),
            origin: None,
        };
        source.validate()?;
        Ok(source)
    }

    pub(crate) fn from_bundled_key(
        package: &str,
        repository: &str,
        suite: &str,
        component: &str,
        key: &[u8],
        expected_fingerprint: Option<&str>,
    ) -> Result<Self> {
        let work = key_workspace()?;
        let fingerprint = bundled_fingerprint(work.path(), key)?;
        ensure!(
            expected_fingerprint.is_none_or(|expected| expected == fingerprint),
            "The bundled key does not match the fingerprint in the package's APT source."
        );
        let source = Self {
            package: package.to_owned(),
            repository: repository.to_owned(),
            suite: suite.to_owned(),
            component: component.to_owned(),
            key_url: String::new(),
            bundled_key: Some(key.to_vec()),
            fingerprint,
            origin: None,
        };
        source.validate()?;
        Ok(source)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let alpha_numeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        ensure!(
            (2..=100).contains(&self.package.len())
                && alpha_numeric(self.package.as_bytes()[0])
                && self
                    .package
                    .bytes()
                    .all(|byte| alpha_numeric(byte) || b"+.-".contains(&byte)),
            "Enter a valid Debian package name."
        );
        ensure!(
            safe_segment(&self.suite) && safe_segment(&self.component),
            "Enter a repository suite and component, such as stable and main."
        );
        validate_https(&self.repository)?;
        if let Some(key) = &self.bundled_key {
            ensure!(
                self.key_url.is_empty() && !key.is_empty() && key.len() <= MAX_BUNDLED_KEY_BYTES,
                "Invalid bundled repository public key."
            );
        } else {
            validate_https(&self.key_url)?;
        }
        ensure!(
            matches!(self.fingerprint.len(), 40 | 64)
                && self
                    .fingerprint
                    .bytes()
                    .all(|byte| { byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte) }),
            "Enter the publisher's full OpenPGP fingerprint."
        );
        Ok(())
    }

    fn cache_id(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(self)?)))
    }

    fn snapshot_id(&self) -> Result<String> {
        let trust = (
            &self.repository,
            &self.suite,
            &self.component,
            &self.key_url,
            &self.bundled_key,
            &self.fingerprint,
            &self.origin,
        );
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&trust)?)))
    }
}

pub(crate) fn key_workspace() -> Result<TempDir> {
    let cache = crate::desktop_install::user_directory("XDG_CACHE_HOME", ".cache")?
        .join("arch-deb/publisher-keys");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&cache)
        .context("Create the publisher key cache")?;
    tempdir_in(cache).context("Create a private publisher key workspace")
}

fn bundled_fingerprint(directory: &Path, key: &[u8]) -> Result<String> {
    ensure!(
        !key.is_empty() && key.len() <= MAX_BUNDLED_KEY_BYTES,
        "Invalid bundled repository public key."
    );
    let work = tempdir_in(directory)?;
    let file = work.path().join("bundled-key");
    fs::write(&file, key)?;
    const MAX_KEY_LISTING: u64 = 128 * 1024;
    let mut process = Command::new("/usr/bin/timeout")
        .args([
            "--kill-after=2s",
            "8s",
            "/usr/bin/gpg",
            "--no-options",
            "--batch",
            "--no-tty",
            "--homedir",
        ])
        .arg(work.path())
        .args(["--with-colons", "--show-keys", "--"])
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Read the bundled OpenPGP public key")?;
    let mut listing = Vec::new();
    let read = process
        .stdout
        .take()
        .context("Read the bundled key fingerprint")?
        .take(MAX_KEY_LISTING + 1)
        .read_to_end(&mut listing);
    let status = process.wait()?;
    read?;
    ensure!(
        status.success() && listing.len() as u64 <= MAX_KEY_LISTING,
        "Unable to read the bundled OpenPGP public key."
    );
    let listing = String::from_utf8(listing).context("Read the bundled key fingerprint")?;
    let mut primary_count = 0;
    let mut awaiting_fingerprint = false;
    let mut fingerprint = None;
    for line in listing.lines() {
        let mut fields = line.split(':');
        match fields.next() {
            Some("pub") => {
                primary_count += 1;
                awaiting_fingerprint = true;
            }
            Some("sec" | "ssb") => bail!("A repository key must contain public key material only."),
            Some("sub") => awaiting_fingerprint = false,
            Some("fpr") if awaiting_fingerprint => {
                fingerprint = fields.nth(8);
                awaiting_fingerprint = false;
            }
            _ => {}
        }
    }
    ensure!(
        primary_count == 1,
        "The package must supply exactly one repository public key."
    );
    fingerprint
        .map(str::to_owned)
        .context("The bundled key has no primary fingerprint.")
}

pub(crate) fn builtin(package: &str) -> Option<Source> {
    publisher_profile(package).map(|(_, source)| source)
}

pub(crate) fn publisher_profile(package: &str) -> Option<(&'static str, Source)> {
    if package != "chatgpt" {
        return crate::publisher_catalog::profile(package);
    }
    // Fingerprint and immutable key endpoint from OpenAI's official Linux
    // Arch bootstrap. This key also signs the Debian Release metadata.
    Source::new(
        package,
        "https://persistent.oaistatic.com/codex-app-prod/linux/deb",
        "stable",
        "main",
        "https://persistent.oaistatic.com/codex-app-prod/linux/arch/26.1201.41126/repository-signing-key.gpg",
        "3BFA0E4AE8B8CC16A2D9BA684A3B4A566C4660E4",
    )
    .ok()
    .map(|source| ("OpenAI", source))
}

#[derive(Clone, Debug)]
pub(crate) struct Release {
    pub(crate) version: String,
    pub(crate) sha256: String,
    pub(crate) size: u64,
    pub(crate) architecture: String,
    path: String,
    source_id: String,
}

pub(crate) struct CompanionCandidate {
    pub(crate) name: String,
    pub(crate) release: Release,
    pub(crate) metadata: String,
}

pub(crate) fn companion_candidates(
    source: &Source,
    work: &Path,
    cache: &Path,
    architectures: &[&str],
) -> Result<Vec<CompanionCandidate>> {
    ensure!(
        !architectures.is_empty()
            && architectures
                .iter()
                .all(|&arch| arch != "all" && is_supported_package_architecture(arch)),
        "Unsupported Debian architecture for signed publisher companions."
    );
    let mut candidates = BTreeMap::<_, CompanionCandidate>::new();
    visit_indexes(
        source,
        work,
        cache,
        None,
        |fields| companion_indexes(source, fields, architectures),
        |text, source_id, index| {
            for paragraph in text.split("\n\n").filter(|part| !part.trim().is_empty()) {
                let fields = parse_fields(paragraph)?;
                let name = field(&fields, "package")?;
                let arch = field(&fields, "architecture")?;
                if name == source.package
                    || (arch != index.architecture
                        && arch != "all"
                        && !(index.architecture == "all" && architectures.contains(&arch)))
                {
                    continue;
                }
                ensure!(
                    crate::ubuntu::valid_package_name(name),
                    "Invalid companion package name in the signed index."
                );
                let release = package_release(&fields, source_id)?;
                let key = (name.to_owned(), arch.to_owned(), release.version.clone());
                if let Some(previous) = candidates.get(&key) {
                    ensure!(
                        previous.release.sha256 == release.sha256
                            && previous.release.size == release.size
                            && previous.metadata == paragraph.trim_end(),
                        "Conflicting companion package records in the signed index."
                    );
                } else {
                    candidates.insert(
                        key,
                        CompanionCandidate {
                            name: name.to_owned(),
                            release,
                            metadata: paragraph.trim_end().to_owned(),
                        },
                    );
                }
            }
            Ok(())
        },
    )?;
    Ok(candidates.into_values().collect())
}

#[derive(Debug)]
pub(crate) struct VersionNotListed(String);

impl std::fmt::Display for VersionNotListed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for VersionNotListed {}

struct Index {
    path: String,
    sha256: String,
    size: u64,
    architecture: String,
}

#[derive(Clone, Copy)]
enum CandidateArchitecture<'a> {
    Exact(&'a str),
    Native(Architecture),
}

impl<'a> CandidateArchitecture<'a> {
    fn for_upgrade(installed: &'a str, native: Architecture) -> Self {
        if installed == "all" || installed == native.as_str() {
            Self::Native(native)
        } else {
            Self::Exact(installed)
        }
    }

    fn exact(self) -> Option<&'a str> {
        match self {
            Self::Exact(architecture) => Some(architecture),
            Self::Native(_) => None,
        }
    }

    fn accepts(self, architecture: &str) -> bool {
        match self {
            Self::Exact(expected) => architecture == expected,
            Self::Native(native) => architecture == native.as_str() || architecture == "all",
        }
    }
}

pub(crate) fn resolve_native_latest(
    source: &Source,
    work: &Path,
    cache: &Path,
    native: Architecture,
) -> Result<Release> {
    resolve_target(
        source,
        work,
        cache,
        None,
        native.as_str(),
        CandidateArchitecture::Native(native),
    )
}

pub(crate) fn resolve_architecture(
    source: &Source,
    work: &Path,
    cache: &Path,
    requested: Option<&str>,
    architecture: &str,
    native: Architecture,
) -> Result<Release> {
    resolve_target(
        source,
        work,
        cache,
        requested,
        index_architecture(architecture, native)?,
        CandidateArchitecture::Exact(architecture),
    )
}

pub(crate) fn resolve_upgrade(
    source: &Source,
    work: &Path,
    cache: &Path,
    installed: &str,
    architecture: &str,
    native: Architecture,
    refresh: Option<&mut UpdateRefresh>,
) -> Result<(Option<Release>, Release)> {
    let mut current = None;
    let mut newest = None;
    let index_arch = index_architecture(architecture, native)?;
    let installed_selection = CandidateArchitecture::Exact(architecture);
    let upgrade_selection = CandidateArchitecture::for_upgrade(architecture, native);
    let repository_cache = cache.join("repositories").join(source.snapshot_id()?);
    visit_indexes(
        source,
        work,
        cache,
        refresh.map(|refresh| (repository_cache.as_path(), refresh)),
        |fields| index_metadata(source, fields, index_arch, upgrade_selection.exact()),
        |text, source_id, _index| {
            // The installed archive is a provenance check, even when the next
            // release can use a different Architecture in the same APT slot.
            consider_index(
                &mut current,
                text,
                source,
                source_id,
                Some(installed),
                installed_selection,
            )?;
            consider_index(
                &mut newest,
                text,
                source,
                source_id,
                None,
                upgrade_selection,
            )
        },
    )?;
    Ok((
        current,
        require_candidate(newest, source, None, upgrade_selection)?,
    ))
}

fn index_architecture(architecture: &str, native: Architecture) -> Result<&str> {
    if architecture == "all" {
        return Ok(native.as_str());
    }
    ensure!(
        architecture == native.as_str() || architecture == native.compat_architecture(),
        "Unsupported Debian package architecture for signed publisher updates."
    );
    Ok(architecture)
}

fn resolve_target(
    source: &Source,
    work: &Path,
    cache: &Path,
    requested: Option<&str>,
    index_architecture: &str,
    selection: CandidateArchitecture<'_>,
) -> Result<Release> {
    let mut selected = None;
    visit_indexes(
        source,
        work,
        cache,
        None,
        |fields| index_metadata(source, fields, index_architecture, selection.exact()),
        |text, source_id, _index| {
            consider_index(&mut selected, text, source, source_id, requested, selection)
        },
    )?;
    require_candidate(selected, source, requested, selection)
}

/// A fresh signed repository snapshot per trust configuration for one update check.
#[derive(Default)]
pub(crate) struct UpdateRefresh {
    snapshots: BTreeMap<PathBuf, Snapshot>,
}

impl UpdateRefresh {
    pub(crate) fn resolve_native(
        &mut self,
        source: &Source,
        work: &Path,
        cache: &Path,
        installed: Option<(&str, &str)>,
        native: Architecture,
    ) -> Result<(Option<Release>, Release)> {
        let installed_index = installed
            .map(|(_, arch)| index_architecture(arch, native))
            .transpose()?;
        let metadata_scope = cache.join("repositories").join(source.snapshot_id()?);
        let legacy_scope = cache.join(source.cache_id()?);
        let selection = CandidateArchitecture::Native(native);
        let mut current = None;
        let mut newest = None;
        visit_indexes(
            source,
            work,
            &legacy_scope,
            Some((&metadata_scope, self)),
            |fields| {
                let mut indexes = index_metadata(source, fields, native.as_str(), None)?;
                if let Some(arch) = installed_index.filter(|&arch| arch != native.as_str()) {
                    indexes.extend(index_metadata(source, fields, arch, Some(arch))?);
                }
                Ok(indexes)
            },
            |text, source_id, index| {
                if let Some((version, arch)) = installed
                    && (Some(index.architecture.as_str()) == installed_index
                        || (arch == "all" && index.architecture == "all"))
                {
                    consider_index(
                        &mut current,
                        text,
                        source,
                        source_id,
                        Some(version),
                        CandidateArchitecture::Exact(arch),
                    )?;
                }
                if index.architecture == native.as_str() || index.architecture == "all" {
                    consider_index(&mut newest, text, source, source_id, None, selection)?;
                }
                Ok(())
            },
        )?;
        Ok((current, require_candidate(newest, source, None, selection)?))
    }
}

fn require_candidate(
    selected: Option<Release>,
    source: &Source,
    requested: Option<&str>,
    selection: CandidateArchitecture<'_>,
) -> Result<Release> {
    let architecture = match selection {
        CandidateArchitecture::Exact(architecture) => architecture.to_owned(),
        CandidateArchitecture::Native(native) => format!("{} or all", native.as_str()),
    };
    match (selected, requested) {
        (Some(release), _) => Ok(release),
        (None, Some(version)) => Err(VersionNotListed(format!(
            "The signed publisher index does not list {} {version} for {architecture}.",
            source.package
        ))
        .into()),
        (None, None) => bail!(
            "The signed publisher index does not list {} for {architecture}.",
            source.package
        ),
    }
}

fn visit_indexes(
    source: &Source,
    work: &Path,
    cache: &Path,
    shared: Option<(&Path, &mut UpdateRefresh)>,
    indexes: impl FnOnce(&BTreeMap<String, String>) -> Result<Vec<Index>>,
    mut visit: impl FnMut(&str, &str, &Index) -> Result<()>,
) -> Result<()> {
    source.validate()?;
    let source_id = source.cache_id()?;
    let cache = cache.join(&source_id);
    let _package_lock = lock_cache(&cache)?;
    let scratch = tempdir_in(work)?;
    let scratch = scratch.path();
    let base = format!("{}/dists/{}", source.repository, source.suite);

    let read = |directory| read_snapshot(source, &base, scratch, directory);
    if let Some((directory, refresh)) = shared {
        let _repository_lock = lock_cache(directory)?;
        let snapshot = match refresh.snapshots.entry(directory.to_owned()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(read(directory)?),
        };
        validate_release(
            source,
            &snapshot.fields,
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        )?;
        let repository_unchanged = check_checkpoint(snapshot, directory)?;
        let previous = check_checkpoint(snapshot, &cache)?;
        snapshot.visit(&base, directory, scratch, &source_id, indexes, &mut visit)?;
        if !repository_unchanged {
            write_checkpoint(snapshot, directory)?;
        }
        if !previous {
            write_checkpoint(snapshot, &cache)?;
        }
    } else {
        let snapshot = read(&cache)?;
        let previous = check_checkpoint(&snapshot, &cache)?;
        snapshot.visit(&base, &cache, scratch, &source_id, indexes, &mut visit)?;
        if !previous {
            write_checkpoint(&snapshot, &cache)?;
        }
    }
    Ok(())
}

fn lock_cache(cache: &Path) -> Result<File> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(cache)?;
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(cache.join("lock"))?;
    lock.lock().context("Lock publisher update metadata")?;
    Ok(lock)
}

struct Snapshot {
    fields: BTreeMap<String, String>,
    date: u64,
    checkpoint: String,
}

impl Snapshot {
    fn visit(
        &self,
        base: &str,
        cache: &Path,
        scratch: &Path,
        source_id: &str,
        indexes: impl FnOnce(&BTreeMap<String, String>) -> Result<Vec<Index>>,
        mut visit: impl FnMut(&str, &str, &Index) -> Result<()>,
    ) -> Result<()> {
        for index in indexes(&self.fields)? {
            let cache_name = format!("packages-{}", index.architecture);
            let text =
                authenticated_index(base, &cache.join(cache_name), scratch, &self.fields, &index)?;
            visit(&text, source_id, &index)?;
        }
        Ok(())
    }
}

fn read_snapshot(source: &Source, base: &str, scratch: &Path, cache: &Path) -> Result<Snapshot> {
    let keyring = cache.join("publisher.gpg");
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let key_fresh = fs::metadata(&keyring)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age.as_secs() < MAX_KEY_AGE);
    let release = scratch.join("Release");
    let inrelease = scratch.join("InRelease");

    // Only a missing InRelease selects a detached Release signature.
    let status = fetch_status(&format!("{base}/InRelease"), &inrelease, MAX_METADATA)?;
    let detached = matches!(status, 404 | 410);
    let signature = scratch.join("Release.gpg");
    if detached {
        fetch_https(&format!("{base}/Release"), &release, MAX_METADATA)?;
        fetch_https(&format!("{base}/Release.gpg"), &signature, MAX_METADATA)?;
    }
    let authenticate = |key: &Path| {
        if detached {
            verify_metadata(scratch, key, source, &signature, &release, false)
        } else {
            verify_metadata(scratch, key, source, &inrelease, &release, true)
        }
    };
    if !key_fresh || authenticate(&keyring).is_err() {
        let fresh_key = scratch.join("publisher.gpg");
        prepare_key(scratch, source, &fresh_key)?;
        if !detached && release.exists() {
            fs::remove_file(&release)?;
        }
        authenticate(&fresh_key)?;
        save_verified(&fresh_key, &keyring)?;
    }

    let release_text = fs::read_to_string(&release)?;
    let fields = parse_fields(&release_text)?;
    let date = validate_release(source, &fields, now)?;
    let checkpoint = format!("{date} {:x}\n", Sha256::digest(release_text.as_bytes()));
    Ok(Snapshot {
        fields,
        date,
        checkpoint,
    })
}

fn check_checkpoint(snapshot: &Snapshot, cache: &Path) -> Result<bool> {
    let previous = match fs::read_to_string(cache.join("snapshot")) {
        Ok(previous) => previous,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let (previous_date, _) = previous
        .split_once(' ')
        .context("Invalid cached publisher snapshot")?;
    let previous_date = previous_date.parse::<u64>()?;
    let unchanged = snapshot.checkpoint == previous;
    ensure!(
        snapshot.date > previous_date || (snapshot.date == previous_date && unchanged),
        "Publisher metadata is older than or conflicts with the last verified snapshot."
    );
    Ok(unchanged)
}

fn write_checkpoint(snapshot: &Snapshot, cache: &Path) -> Result<()> {
    let mut file = NamedTempFile::new_in(cache)?;
    file.write_all(snapshot.checkpoint.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(cache.join("snapshot"))?;
    File::open(cache)?.sync_all()?;
    Ok(())
}

fn authenticated_index(
    base: &str,
    cached_index: &Path,
    scratch: &Path,
    fields: &BTreeMap<String, String>,
    index: &Index,
) -> Result<String> {
    if verify_blob(cached_index, index.size, &index.sha256).is_err() {
        let fetched = scratch.join("index");
        let by_hash = fields
            .get("acquire-by-hash")
            .is_some_and(|value| value.eq_ignore_ascii_case("yes"));
        let mut fetched_by_hash = false;
        if by_hash {
            let (directory, _) = index.path.rsplit_once('/').expect("scoped Packages path");
            let url = format!("{base}/{directory}/by-hash/SHA256/{}", index.sha256);
            fetched_by_hash = fetch_status(&url, &fetched, index.size)? == 200;
        }
        if !fetched_by_hash {
            fetch_https(&format!("{base}/{}", index.path), &fetched, index.size)?;
        }
        verify_blob(&fetched, index.size, &index.sha256)?;
        save_verified(&fetched, cached_index)?;
    }
    read_index(cached_index, &index.path)
}

pub(crate) fn download(source: &Source, release: &Release, work: &Path) -> Result<PathBuf> {
    ensure!(
        source.cache_id()? == release.source_id,
        "The reviewed release belongs to a different publisher source."
    );
    let url = archive_url(&source.repository, &release.path)?;
    let output = NamedTempFile::new_in(work).context("Stage the publisher package download")?;
    let status = fetch_validated_url(&url, output.path(), release.size)?;
    ensure!(status == 200, "Publisher returned HTTP {status} for {url}.");
    verify_blob(output.path(), release.size, &release.sha256)?;
    let (_, path) = output
        .keep()
        .context("Retain the verified publisher package")?;
    Ok(path)
}

pub(crate) fn verify_detached(
    work: &Path,
    source: &Source,
    signature: &Path,
    payload: &Path,
) -> Result<()> {
    source.validate()?;
    let scratch = tempdir_in(work)?;
    let keyring = scratch.path().join("publisher.gpg");
    prepare_key(scratch.path(), source, &keyring)?;
    verify_metadata(scratch.path(), &keyring, source, signature, payload, false)
}

fn prepare_key(work: &Path, source: &Source, keyring: &Path) -> Result<()> {
    let download = work.join("public-key");
    if let Some(key) = &source.bundled_key {
        fs::write(&download, key)?;
    } else {
        fetch_https(&source.key_url, &download, MAX_METADATA)?;
    }
    let bytes = fs::read(&download)?;
    if bytes.starts_with(b"-----BEGIN PGP PUBLIC KEY BLOCK-----") {
        let output = Command::new("/usr/bin/gpg")
            .args(["--no-options", "--batch", "--no-tty", "--homedir"])
            .arg(work)
            .arg("--output")
            .arg(keyring)
            .arg("--dearmor")
            .arg(&download)
            .stdin(Stdio::null())
            .output()?;
        ensure!(
            output.status.success(),
            "Unable to read the publisher's OpenPGP key: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    } else {
        fs::write(keyring, bytes)?;
    }
    Ok(())
}

pub(crate) fn pinned_keyring(work: &Path, source: &Source) -> Result<PathBuf> {
    source.validate()?;
    let keyring = work.join("pinned-publisher.gpg");
    prepare_key(work, source, &keyring)?;
    ensure!(
        bundled_fingerprint(work, &fs::read(&keyring)?)? == source.fingerprint,
        "The repository public key does not match the publisher’s pinned fingerprint."
    );
    Ok(keyring)
}

fn verify_metadata(
    work: &Path,
    keyring: &Path,
    source: &Source,
    signed: &Path,
    release: &Path,
    cleartext: bool,
) -> Result<()> {
    let mut command = Command::new("/usr/bin/gpgv");
    command
        .arg("--homedir")
        .arg(work)
        .arg("--keyring")
        .arg(keyring)
        .args(["--status-fd", "1"]);
    if cleartext {
        const HEADER: &[u8] = b"-----BEGIN PGP SIGNED MESSAGE-----";
        let mut header = [0; HEADER.len()];
        File::open(signed)?.read_exact(&mut header)?;
        ensure!(header == HEADER, "Expected a signed InRelease document.");
        command.arg("--output").arg(release).arg(signed);
    } else {
        command.arg(signed).arg(release);
    }
    let result = command.stdin(Stdio::null()).output()?;
    ensure!(
        result.status.success(),
        "Publisher signature verification failed: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    verify_pinned_signer(
        &String::from_utf8_lossy(&result.stdout),
        &source.fingerprint,
        cleartext,
    )
}

fn validate_release(source: &Source, fields: &BTreeMap<String, String>, now: u64) -> Result<u64> {
    let matches_suite = |label| {
        fields
            .get(label)
            .is_some_and(|value| value == &source.suite)
    };
    ensure!(
        matches_suite("suite") || matches_suite("codename"),
        "Signed repository metadata does not match the selected suite."
    );
    if let Some(origin) = &source.origin {
        ensure!(
            fields.get("origin") == Some(origin),
            "Signed repository origin has changed."
        );
    }
    if let Some(components) = fields.get("components") {
        ensure!(
            components
                .split_ascii_whitespace()
                .any(|component| component == source.component),
            "Signed repository metadata does not list the selected component."
        );
    }
    let published = parse_date(field(fields, "date")?)?;
    ensure!(
        published <= now.saturating_add(600) && now.saturating_sub(published) <= MAX_RELEASE_AGE,
        "The signed publisher snapshot is outside its valid date range."
    );
    if let Some(valid_until) = fields.get("valid-until") {
        let expires = parse_date(valid_until)?;
        ensure!(
            expires >= published && now <= expires,
            "The signed publisher snapshot has expired."
        );
    }
    Ok(published)
}

fn index_metadata(
    source: &Source,
    fields: &BTreeMap<String, String>,
    architecture: &str,
    expected_architecture: Option<&str>,
) -> Result<Vec<Index>> {
    let mut indexes = published_indexes(source, fields, &[architecture, "all"])?;
    if expected_architecture.is_some_and(|expected| expected != "all") {
        indexes.retain(|index| index.architecture == architecture);
    }
    ensure!(
        !indexes.is_empty(),
        "No authenticated {architecture} or all Packages index was published."
    );
    Ok(indexes)
}

fn companion_indexes(
    source: &Source,
    fields: &BTreeMap<String, String>,
    architectures: &[&str],
) -> Result<Vec<Index>> {
    let mut architectures = architectures.to_vec();
    architectures.push("all");
    published_indexes(source, fields, &architectures)
}

fn published_indexes(
    source: &Source,
    fields: &BTreeMap<String, String>,
    architectures: &[&str],
) -> Result<Vec<Index>> {
    let candidates: Vec<_> = architectures
        .iter()
        .flat_map(|architecture| {
            let path = format!("{}/binary-{architecture}/Packages", source.component);
            [format!("{path}.gz"), format!("{path}.xz"), path]
        })
        .collect();
    let mut selected: Vec<Option<(usize, Index)>> = architectures.iter().map(|_| None).collect();
    let mut names = BTreeSet::new();
    for line in field(fields, "sha256")?
        .lines()
        .filter(|line| !line.trim().is_empty())
    {
        let mut fields = line.split_ascii_whitespace();
        let (Some(hash), Some(size), Some(path), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            bail!("Malformed SHA256 entry in signed publisher metadata.");
        };
        if let Some(priority) = candidates.iter().position(|candidate| candidate == path) {
            ensure!(
                names.insert(path),
                "Repeated Packages entry in signed publisher metadata."
            );
            if size == "0" {
                ensure!(
                    !path.ends_with(".gz")
                        && !path.ends_with(".xz")
                        && hash.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest([]))),
                    "Invalid empty Packages entry in signed publisher metadata."
                );
                continue;
            }
            let (sha256, size) = blob(hash, size, MAX_INDEX)?;
            let group = priority / 3;
            if selected[group]
                .as_ref()
                .is_none_or(|(previous, _)| priority < *previous)
            {
                selected[group] = Some((
                    priority,
                    Index {
                        path: path.to_owned(),
                        sha256,
                        size,
                        architecture: architectures[group].to_owned(),
                    },
                ));
            }
        }
    }
    Ok(selected
        .into_iter()
        .flatten()
        .map(|(_, index)| index)
        .collect())
}

fn read_index(path: &Path, name: &str) -> Result<String> {
    let file = File::open(path)?;
    let reader: Box<dyn Read> = if name.ends_with(".gz") {
        Box::new(MultiGzDecoder::new(file))
    } else if name.ends_with(".xz") {
        Box::new(XzDecoder::new_stream(
            file,
            Stream::new_stream_decoder(128 * 1024 * 1024, 0)?,
        ))
    } else {
        Box::new(file)
    };
    let mut output = String::new();
    reader.take(MAX_INDEX + 1).read_to_string(&mut output)?;
    ensure!(
        (output.len() as u64) <= MAX_INDEX,
        "Expanded Packages index exceeds its limit."
    );
    Ok(output.replace("\r\n", "\n"))
}

fn consider_index(
    selected: &mut Option<Release>,
    text: &str,
    source: &Source,
    source_id: &str,
    requested: Option<&str>,
    selection: CandidateArchitecture<'_>,
) -> Result<()> {
    if let Some(release) = select_package(text, source, source_id, requested, selection)? {
        consider_candidate(selected, release)?;
    }
    Ok(())
}

fn select_package(
    text: &str,
    source: &Source,
    source_id: &str,
    requested: Option<&str>,
    selection: CandidateArchitecture<'_>,
) -> Result<Option<Release>> {
    let mut selected: Option<Release> = None;
    for paragraph in text.split("\n\n").filter(|part| !part.trim().is_empty()) {
        let fields = parse_fields(paragraph)?;
        if field(&fields, "package")? != source.package {
            continue;
        }
        let architecture = field(&fields, "architecture")?;
        if !selection.accepts(architecture) {
            continue;
        }
        let version = field(&fields, "version")?;
        if requested.is_some_and(|expected| expected != version) {
            continue;
        }
        consider_candidate(&mut selected, package_release(&fields, source_id)?)?;
    }
    Ok(selected)
}

fn package_release(fields: &BTreeMap<String, String>, source_id: &str) -> Result<Release> {
    let version = field(fields, "version")?;
    crate::deb::validate_version(version).context("Invalid Debian version in signed feed")?;
    let filename = field(fields, "filename")?;
    let path = filename.strip_prefix("./").unwrap_or(filename);
    ensure!(
        safe_archive_path(path),
        "Unexpected package path in signed publisher metadata."
    );
    let (sha256, size) = blob(
        field(fields, "sha256")?,
        field(fields, "size")?,
        MAX_PACKAGE,
    )?;
    Ok(Release {
        version: version.to_owned(),
        sha256,
        size,
        architecture: field(fields, "architecture")?.to_owned(),
        path: path.to_owned(),
        source_id: source_id.to_owned(),
    })
}

fn consider_candidate(selected: &mut Option<Release>, candidate: Release) -> Result<()> {
    if let Some(current) = selected {
        match debian_cmp(&candidate.version, &current.version)
            .then_with(|| (candidate.architecture != "all").cmp(&(current.architecture != "all")))
        {
            Ordering::Less => return Ok(()),
            Ordering::Equal => {
                ensure!(
                    candidate.version == current.version
                        && candidate.sha256 == current.sha256
                        && candidate.size == current.size,
                    "Conflicting package records for one release in the signed index."
                );
                return Ok(());
            }
            Ordering::Greater => {}
        }
    }
    *selected = Some(candidate);
    Ok(())
}

fn field<'a>(fields: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str> {
    fields
        .get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("Signed publisher metadata is missing {name}."))
}

fn blob(digest: &str, size: &str, maximum: u64) -> Result<(String, u64)> {
    ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Invalid signed SHA-256 digest."
    );
    let count = size.parse()?;
    ensure!(
        (1..=maximum).contains(&count),
        "Signed object exceeds its size limit."
    );
    Ok((digest.to_ascii_lowercase(), count))
}

pub(crate) fn safe_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+-_~".contains(&byte))
}

fn safe_archive_path(path: &str) -> bool {
    let mut segments = path.rsplit('/');
    let file = segments.next().unwrap_or_default();
    if !file.ends_with(".deb") || !segments.all(safe_segment) {
        return false;
    }
    if safe_segment(file) {
        return true;
    }
    // Some publisher indexes include the Debian epoch in the archive filename.
    file.split_once(':')
        .is_some_and(|(name_and_epoch, version)| {
            safe_segment(name_and_epoch)
                && name_and_epoch
                    .rsplit_once('_')
                    .is_some_and(|(name, epoch)| {
                        !name.is_empty()
                            && !epoch.is_empty()
                            && epoch.bytes().all(|b| b.is_ascii_digit())
                    })
                && version.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && safe_segment(version)
        })
}

fn archive_url(repository: &str, path: &str) -> Result<String> {
    validate_https(repository)?;
    ensure!(
        safe_archive_path(path),
        "Unexpected package path in signed publisher metadata."
    );
    Ok(format!("{}/{path}", repository.trim_end_matches('/')))
}

pub(crate) fn validate_https(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("https://")
        .context("Use an HTTPS publisher URL.")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    ensure!(
        !host.is_empty()
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-:".contains(&byte))
            && (path.is_empty() || path.split('/').all(safe_segment)),
        "Use a plain HTTPS publisher URL without credentials, queries, or relative path elements."
    );
    Ok(())
}

pub(crate) fn fetch_https(url: &str, output: &Path, limit: u64) -> Result<()> {
    let status = fetch_status(url, output, limit)?;
    ensure!(status == 200, "Publisher returned HTTP {status} for {url}.");
    Ok(())
}

fn fetch_status(url: &str, output: &Path, limit: u64) -> Result<u16> {
    validate_https(url)?;
    fetch_validated_url(url, output, limit)
}

fn fetch_validated_url(url: &str, output: &Path, limit: u64) -> Result<u16> {
    let timeout = if limit > MAX_INDEX { "360" } else { "20" };
    let response = Command::new("/usr/bin/curl")
        .args([
            "--disable",
            "--globoff",
            "--proto",
            "=https",
            "--fail",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "6",
            "--max-time",
            timeout,
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .arg("--output")
        .arg(output)
        .args(["--write-out", "%{http_code}", "--", url])
        .stdin(Stdio::null())
        .output()
        .context("Run curl to check the publisher feed")?;
    let status = String::from_utf8_lossy(&response.stdout)
        .parse()
        .unwrap_or(0);
    if response.status.code() == Some(22) && matches!(status, 404 | 410) {
        return Ok(status);
    }
    ensure!(
        response.status.success(),
        "Could not fetch {url}: {}",
        String::from_utf8_lossy(&response.stderr).trim()
    );
    ensure!(status == 200, "Publisher returned HTTP {status} for {url}.");
    ensure!(
        fs::metadata(output)?.len() <= limit,
        "Publisher download exceeds its size limit."
    );
    Ok(status)
}

fn save_verified(source: &Path, destination: &Path) -> Result<()> {
    let mut file = NamedTempFile::new_in(destination.parent().context("Missing cache directory")?)?;
    io::copy(&mut File::open(source)?, &mut file)?;
    file.as_file().sync_all()?;
    file.persist(destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_ubuntu_guests_index_for_architecture_independent_packages() -> Result<()> {
        assert_eq!(index_architecture("all", Architecture::Arm64)?, "arm64");
        assert_eq!(index_architecture("all", Architecture::Amd64)?, "amd64");
        assert_eq!(index_architecture("i386", Architecture::Amd64)?, "i386");
        assert_eq!(index_architecture("armhf", Architecture::Arm64)?, "armhf");
        assert!(index_architecture("i386", Architecture::Arm64).is_err());
        assert!(index_architecture("armhf", Architecture::Amd64).is_err());
        Ok(())
    }

    fn record(package: &str, architecture: &str, version: &str, path: &str) -> String {
        format!(
            "Package: {package}\nArchitecture: {architecture}\nVersion: {version}\nFilename: {path}\nSHA256: {}\nSize: 123\n\n",
            "a".repeat(64),
        )
    }

    #[test]
    fn a_metadata_identity_shares_only_identical_publisher_trust() -> Result<()> {
        let source = Source::new(
            "first-app",
            "https://example.test/debian",
            "stable",
            "main",
            "https://example.test/signer.gpg",
            &"A".repeat(40),
        )?;
        let mut other = source.clone();
        other.package = "second-app".into();
        assert_eq!(source.snapshot_id()?, other.snapshot_id()?);
        assert_ne!(source.cache_id()?, other.cache_id()?);

        for different in [
            Source {
                repository: "https://other.test/debian".into(),
                ..source.clone()
            },
            Source {
                suite: "beta".into(),
                ..source.clone()
            },
            Source {
                component: "extra".into(),
                ..source.clone()
            },
            Source {
                key_url: "https://example.test/new-key.gpg".into(),
                ..source.clone()
            },
            Source {
                fingerprint: "B".repeat(40),
                ..source.clone()
            },
            Source {
                origin: Some("Example".into()),
                ..source.clone()
            },
            Source {
                key_url: String::new(),
                bundled_key: Some(vec![1]),
                ..source.clone()
            },
        ] {
            assert_ne!(source.snapshot_id()?, different.snapshot_id()?);
        }
        Ok(())
    }

    #[test]
    fn a_shared_snapshot_keeps_archive_scope_and_prior_package_checkpoints() -> Result<()> {
        let work = tempfile::tempdir()?;
        let cache = work.path().join("cache");
        let first = Source::new(
            "first-app",
            "https://example.test/debian",
            "stable",
            "main",
            "https://example.test/signer.gpg",
            &"A".repeat(40),
        )?;
        let second = Source {
            package: "second-app".into(),
            ..first.clone()
        };
        let repository = cache.join("repositories").join(first.snapshot_id()?);
        fs::create_dir_all(&repository)?;
        let packages = format!(
            "{}{}{}{}",
            record(
                "first-app",
                "amd64",
                "1.0-1",
                "pool/first-app_1.0-1_amd64.deb"
            ),
            record("first-app", "all", "2.0-1", "pool/first-app_2.0-1_all.deb"),
            record(
                "second-app",
                "amd64",
                "3.0-1",
                "pool/second-app_3.0-1_amd64.deb"
            ),
            record(
                "second-app",
                "amd64",
                "4.0-1",
                "pool/second-app_4.0-1_amd64.deb"
            ),
        );
        fs::write(repository.join("packages-amd64"), &packages)?;
        let utc = gtk::glib::DateTime::now_utc()?;
        let months = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let date = format!(
            "Mon, {} {} {} {:02}:{:02}:{:02} UTC",
            utc.day_of_month(),
            months[usize::try_from(utc.month())? - 1],
            utc.year(),
            utc.hour(),
            utc.minute(),
            utc.second(),
        );
        let published = parse_date(&date)?;
        let release = format!(
            "Suite: stable\nComponents: main\nDate: {date}\nSHA256:\n {:x} {} main/binary-amd64/Packages\n",
            Sha256::digest(packages.as_bytes()),
            packages.len(),
        );
        let checkpoint = format!("{published} {:x}\n", Sha256::digest(release.as_bytes()));
        let mut refresh = UpdateRefresh::default();
        refresh.snapshots.insert(
            repository.clone(),
            Snapshot {
                fields: parse_fields(&release)?,
                date: published,
                checkpoint: checkpoint.clone(),
            },
        );

        let (old, latest) = refresh.resolve_native(
            &first,
            work.path(),
            &cache,
            Some(("1.0-1", "amd64")),
            Architecture::Amd64,
        )?;
        assert_eq!(old.unwrap().version, "1.0-1");
        assert_eq!(latest.version, "2.0-1");
        assert_eq!(latest.architecture, "all");

        let second_id = second.cache_id()?;
        let second_legacy = cache.join(&second_id).join(&second_id);
        fs::create_dir_all(&second_legacy)?;
        fs::write(
            second_legacy.join("snapshot"),
            format!("{} newer\n", published + 1),
        )?;
        let check_second = |refresh: &mut UpdateRefresh| {
            refresh.resolve_native(
                &second,
                work.path(),
                &cache,
                Some(("3.0-1", "amd64")),
                Architecture::Amd64,
            )
        };
        assert!(
            check_second(&mut refresh)
                .unwrap_err()
                .to_string()
                .contains("older than")
        );
        fs::write(
            second_legacy.join("snapshot"),
            format!("{} older\n", published - 1),
        )?;
        let (old, second_latest) = check_second(&mut refresh)?;
        assert_eq!(old.unwrap().version, "3.0-1");
        assert_eq!(second_latest.version, "4.0-1");
        assert_eq!(refresh.snapshots.len(), 1);
        assert_eq!(
            fs::read_to_string(second_legacy.join("snapshot"))?,
            checkpoint
        );
        assert_ne!(latest.source_id, second_latest.source_id);
        assert!(
            download(&second, &latest, work.path())
                .unwrap_err()
                .to_string()
                .contains("different publisher source")
        );

        fs::write(
            repository.join("snapshot"),
            format!("{} newer\n", published + 1),
        )?;
        assert!(
            check_second(&mut refresh)
                .unwrap_err()
                .to_string()
                .contains("older than")
        );
        Ok(())
    }

    #[test]
    fn selects_only_requested_package_architecture_and_exact_version() {
        let source = builtin("chatgpt").unwrap();
        let index = [
            record("chatgpt", "arm64", "1:99", "pool/chatgpt_arm64.deb"),
            record("chatgpt", "armhf", "1.3~rc1", "pool/chatgpt_armhf.deb"),
            record("chatgpt-beta", "amd64", "1:98", "pool/beta.deb"),
            record("chatgpt", "amd64", "1.3~rc1", "pool/candidate.deb"),
            record("chatgpt", "all", "1.3", "pool/stable.deb"),
        ]
        .concat();
        let native_amd64 = CandidateArchitecture::Native(Architecture::Amd64);
        let newest = select_package(&index, &source, "source", None, native_amd64)
            .unwrap()
            .unwrap();
        assert_eq!(newest.version, "1.3");
        assert_eq!(newest.architecture, "all");
        let previous = select_package(&index, &source, "source", Some("1.3~rc1"), native_amd64)
            .unwrap()
            .unwrap();
        assert_eq!(previous.architecture, "amd64");
        assert!(
            select_package(&index, &source, "source", Some("1:99"), native_amd64)
                .unwrap()
                .is_none()
        );
        let arm64 = select_package(
            &index,
            &source,
            "source",
            None,
            CandidateArchitecture::Native(Architecture::Arm64),
        )
        .unwrap()
        .unwrap();
        assert_eq!(arm64.version, "1:99");
        assert_eq!(arm64.architecture, "arm64");
        let armhf = select_package(
            &index,
            &source,
            "source",
            Some("1.3~rc1"),
            CandidateArchitecture::Exact("armhf"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(armhf.path, "pool/chatgpt_armhf.deb");
        let amd64 = select_package(
            &index,
            &source,
            "source",
            None,
            CandidateArchitecture::Exact("amd64"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(amd64.version, "1.3~rc1");
    }

    #[test]
    fn native_arm_feed_prefers_a_matching_binary_and_can_authenticate_an_all_archive() -> Result<()>
    {
        let source = builtin("chatgpt").unwrap();
        let index = [
            record("chatgpt", "amd64", "3.0-1", "pool/amd64.deb"),
            record("chatgpt", "all", "2.0-1", "pool/all.deb"),
            record("chatgpt", "arm64", "2.0-1", "pool/arm64.deb"),
            record("chatgpt", "armhf", "4.0-1", "pool/armhf.deb"),
        ]
        .concat();
        let native = CandidateArchitecture::Native(Architecture::Arm64);
        let arm = select_package(&index, &source, "source", None, native)?.unwrap();
        assert_eq!(arm.architecture, "arm64");
        assert_eq!(arm.path, "pool/arm64.deb");
        assert!(select_package(&index, &source, "source", Some("3.0-1"), native)?.is_none());
        let original = select_package(
            &index,
            &source,
            "source",
            Some("2.0-1"),
            CandidateArchitecture::Exact("all"),
        )?
        .unwrap();
        assert_eq!(original.path, "pool/all.deb");
        Ok(())
    }

    #[test]
    fn main_slot_upgrade_keeps_the_exact_installed_archive_and_prefers_native_on_a_tie()
    -> Result<()> {
        let source = builtin("chatgpt").unwrap();
        for native in [Architecture::Amd64, Architecture::Arm64] {
            let arch = native.as_str();
            let native_index = [
                record("chatgpt", arch, "1.0-1", "pool/original-native.deb"),
                record("chatgpt", arch, "2.0-1", "pool/update-native.deb"),
                record(
                    "chatgpt",
                    native.compat_architecture(),
                    "1:9.0-1",
                    "pool/secondary.deb",
                ),
            ]
            .concat();
            let all_index = [
                record("chatgpt", "all", "1.0-1", "pool/original-all.deb"),
                record("chatgpt", "all", "2.0-1", "pool/update-all.deb"),
            ]
            .concat();
            for indexes in [[&native_index, &all_index], [&all_index, &native_index]] {
                let selected = |requested, selection| -> Result<Release> {
                    let mut release = None;
                    for index in indexes {
                        consider_index(
                            &mut release,
                            index,
                            &source,
                            "source",
                            requested,
                            selection,
                        )?;
                    }
                    Ok(release.unwrap())
                };
                for (installed, path) in [
                    (arch, "pool/original-native.deb"),
                    ("all", "pool/original-all.deb"),
                ] {
                    let old = selected(Some("1.0-1"), CandidateArchitecture::Exact(installed))?;
                    assert_eq!(old.path, path);
                    let latest =
                        selected(None, CandidateArchitecture::for_upgrade(installed, native))?;
                    assert_eq!(latest.path, "pool/update-native.deb");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn upgrades_to_a_newer_all_archive_in_a_native_index_without_switching_the_secondary_slot()
    -> Result<()> {
        let source = builtin("chatgpt").unwrap();
        let native = Architecture::Amd64;
        let index = [
            record("chatgpt", "amd64", "1:2.0~rc1", "pool/native.deb"),
            record("chatgpt", "all", "1:2.0", "pool/all.deb"),
            record("chatgpt", "i386", "2.0-1", "pool/secondary.deb"),
        ]
        .concat();
        for (installed, path) in [("amd64", "pool/all.deb"), ("i386", "pool/secondary.deb")] {
            let selection = CandidateArchitecture::for_upgrade(installed, native);
            let selected = select_package(&index, &source, "source", None, selection)?.unwrap();
            assert_eq!(selected.path, path);
        }
        let secondary = CandidateArchitecture::for_upgrade("i386", native);
        assert_eq!(secondary.exact(), Some("i386"));
        Ok(())
    }

    #[test]
    fn bounded_signed_indexes_support_exact_architectures_and_all() {
        let source = builtin("chatgpt").unwrap();
        let line = |path| format!("{} 123 {path}", "b".repeat(64));
        let fields = BTreeMap::from([(
            "sha256".to_owned(),
            [
                line("main/binary-amd64/Packages.gz"),
                line("main/binary-arm64/Packages.xz"),
                line("main/binary-all/Packages.gz"),
            ]
            .join("\n"),
        )]);
        let arm64 = index_metadata(&source, &fields, "arm64", Some("arm64")).unwrap();
        assert_eq!(arm64.len(), 1);
        assert_eq!(arm64[0].path, "main/binary-arm64/Packages.xz");
        let all = index_metadata(&source, &fields, "amd64", Some("all")).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].path, "main/binary-amd64/Packages.gz");
        assert_eq!(all[1].path, "main/binary-all/Packages.gz");
        let native_arm = index_metadata(&source, &fields, "arm64", None).unwrap();
        assert_eq!(native_arm.len(), 2);
        assert_eq!(native_arm[0].path, "main/binary-arm64/Packages.xz");
        assert_eq!(native_arm[1].path, "main/binary-all/Packages.gz");
    }

    #[test]
    fn companion_indexes_use_supported_architectures_from_one_authenticated_release() -> Result<()>
    {
        let source = builtin("chatgpt").unwrap();
        let entry = |path| format!("{} 123 {path}", "b".repeat(64));
        let amd64 = entry("main/binary-amd64/Packages.gz");
        let i386 = entry("main/binary-i386/Packages.xz");
        let all = entry("main/binary-all/Packages");
        let arm64 = entry("main/binary-arm64/Packages.gz");
        let armhf = entry("main/binary-armhf/Packages.xz");
        let signed = |lines: &[&str]| BTreeMap::from([("sha256".to_owned(), lines.join("\n"))]);
        let select = |metadata: &BTreeMap<_, _>| -> Result<Vec<_>> {
            Ok(companion_indexes(&source, metadata, &["amd64", "i386"])?
                .into_iter()
                .map(|index| (index.architecture, index.path))
                .collect())
        };
        let full = select(&signed(&[&arm64, &i386, &amd64, &all]))?;
        assert_eq!(
            full.iter()
                .map(|(cache, _)| cache.as_str())
                .collect::<Vec<_>>(),
            ["amd64", "i386", "all"]
        );
        assert_eq!(full[1].1, "main/binary-i386/Packages.xz");
        assert_eq!(
            select(&signed(&[&amd64, &all]))?,
            [full[0].clone(), full[2].clone()]
        );
        assert_eq!(select(&signed(&[&arm64]))?, []);
        assert!(select(&signed(&[&amd64, &i386, &i386])).is_err());
        assert!(
            select(&signed(&[
                &amd64,
                "invalid 123 main/binary-i386/Packages.xz"
            ]))
            .is_err()
        );
        assert!(select(&signed(&[&amd64, "invalid 0 main/binary-i386/Packages"])).is_err());
        assert!(select(&BTreeMap::new()).is_err());

        let arm_indexes = companion_indexes(
            &source,
            &signed(&[&amd64, &arm64, &i386, &armhf, &all]),
            &["arm64", "armhf"],
        )?;
        assert_eq!(
            arm_indexes
                .iter()
                .map(|index| index.path.as_str())
                .collect::<Vec<_>>(),
            [
                "main/binary-arm64/Packages.gz",
                "main/binary-armhf/Packages.xz",
                "main/binary-all/Packages"
            ]
        );
        assert!(
            companion_indexes(
                &source,
                &signed(&[&arm64, "invalid 123 main/binary-armhf/Packages.xz"]),
                &["arm64", "armhf"],
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn accepts_the_signed_thunderbird_filename_with_a_debian_epoch() -> Result<()> {
        let source = builtin("thunderbird").unwrap();
        let filename = "pool/thunderbird-deb/thunderbird_1:160.0~build1_amd64_b7bf5afc4b834058eb0f4958f521cae4.deb";
        let release = select_package(
            &record("thunderbird", "amd64", "1:160.0~build1", filename),
            &source,
            "source",
            None,
            CandidateArchitecture::Exact("amd64"),
        )?
        .context("Find the signed Thunderbird release")?;
        assert_eq!(release.path, filename);
        let url = archive_url(&source.repository, &release.path)?;
        assert_eq!(url, format!("https://packages.mozilla.org/apt/{filename}"));
        assert!(validate_https(&url).is_err());
        assert!(!safe_segment("thunderbird:deb"));
        Ok(())
    }

    #[test]
    fn rejects_paths_that_escape_the_pinned_repository() {
        let source = builtin("chatgpt").unwrap();
        for path in [
            "https://another.example/pkg.deb",
            "/pool/pkg.deb",
            "pool/../pkg.deb",
            "pool/%2e%2e/pkg.deb",
            "pool/pkg.deb?token=x",
            "pool/unsafe:directory/pkg_1:2.deb",
            "pool/pkg_1:2.deb?token=x",
            "pool/pkg_1%3A2.deb",
            "pool/../pkg_1:2.deb",
            "pool//pkg_1:2.deb",
            "pool/pkg_a:2.deb",
            "pool/pkg_1:2:3.deb",
        ] {
            assert!(
                select_package(
                    &record("chatgpt", "amd64", "1.3", path),
                    &source,
                    "source",
                    None,
                    CandidateArchitecture::Native(Architecture::Amd64),
                )
                .is_err()
            );
            assert!(archive_url(&source.repository, path).is_err());
        }
    }
}
