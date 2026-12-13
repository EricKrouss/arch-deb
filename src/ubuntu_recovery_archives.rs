use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, tempdir_in};

use super::{Architecture, Package, State, valid_package_name};
use crate::deb;
use crate::local_deb::{SourceStamp, copy_deb};
use crate::ubuntu_apt_plan::{Removal, valid_architecture};

const CACHE: &str = "recovery-archives";
const INDEX: &str = "installed.json";
const INDEX_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Archive {
    pub(super) name: String,
    pub(super) architecture: String,
    pub(super) version: String,
    pub(super) digest: String,
    pub(super) size: u64,
}

impl Archive {
    pub(super) fn new(package: &Package, size: u64, digest: String) -> Self {
        Self {
            name: package.name.clone(),
            architecture: package.architecture.clone(),
            version: package.version.clone(),
            digest,
            size,
        }
    }

    pub(super) fn valid(&self) -> bool {
        valid_package_name(&self.name)
            && valid_architecture(&self.architecture)
            && deb::validate_version(&self.version).is_ok()
            && valid_digest(&self.digest)
            && self.size > 0
    }

    pub(super) fn matches(&self, package: &Package) -> bool {
        self.name == package.name
            && self.architecture == package.architecture
            && self.version == package.version
    }

    pub(super) fn key(&self) -> (&str, &str) {
        (&self.name, &self.architecture)
    }

    fn object(&self) -> String {
        format!("{}.deb", self.digest)
    }
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn validate(records: &[Archive]) -> Result<()> {
    let mut identities = BTreeSet::new();
    ensure!(
        records
            .iter()
            .all(|archive| archive.valid() && identities.insert(archive.key())),
        "Invalid or duplicate identity in the Ubuntu recovery archive list."
    );
    Ok(())
}

pub(super) fn retain(
    state: &State,
    records: &[Archive],
    source: impl Fn(usize) -> PathBuf,
) -> Result<()> {
    validate(records)?;
    let directory = state.directory().join(CACHE);
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => File::open(state.directory())?.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error).context("Create the Ubuntu recovery archive cache"),
    }
    let work = tempdir_in(&directory)?;
    for (index, archive) in records.iter().enumerate() {
        let source = source(index);
        File::open(&source)?.sync_all()?;
        let link = work.path().join("archive.deb");
        fs::hard_link(source, &link)?;
        fs::rename(&link, directory.join(archive.object()))?;
    }
    File::open(&directory)?.sync_all()?;
    Ok(())
}

pub(super) fn installed(state: &State) -> Result<Vec<Archive>> {
    installed_at(state.directory())
}

pub(super) fn installed_at(directory: &Path) -> Result<Vec<Archive>> {
    let path = directory.join(CACHE).join(INDEX);
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("Read the Ubuntu recovery archive list"),
    };
    let mut data = Vec::new();
    file.take(INDEX_LIMIT + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= INDEX_LIMIT,
        "The Ubuntu recovery archive list is too large."
    );
    let archives: Vec<Archive> =
        serde_json::from_slice(&data).context("Read the Ubuntu recovery archive list")?;
    validate(&archives)?;
    Ok(archives)
}

pub(super) fn has_object(directory: &Path, archive: &Archive) -> Result<bool> {
    let path = directory.join(CACHE).join(archive.object());
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file() && metadata.len() == archive.size),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("Check the saved Ubuntu recovery archive"),
    }
}

pub(super) fn remember(state: &State, reviewed: &[Archive], packages: &[Package]) -> Result<()> {
    let active: Vec<_> = reviewed
        .iter()
        .filter(|archive| packages.iter().any(|package| archive.matches(package)))
        .cloned()
        .collect();
    if active.is_empty() {
        return Ok(());
    }
    let mut archives = installed(state)?;
    let native = Architecture::native()?;
    archives.retain(|previous| {
        !active.iter().any(|archive| {
            archive.key() == previous.key()
                || (archive.name == previous.name
                    && native.alternate_main_architecture(&archive.architecture)
                        == Some(previous.architecture.as_str())
                    && !packages.iter().any(|package| {
                        package.name == previous.name
                            && package.architecture == previous.architecture
                    }))
        })
    });
    archives.extend(active);
    save(state, &archives)
}

pub(super) fn forget(state: &State, removed: &[&Removal]) -> Result<()> {
    let mut archives = installed(state)?;
    let original_count = archives.len();
    archives.retain(|archive| {
        !removed
            .iter()
            .any(|entry| archive.key() == (&entry.name, &entry.architecture))
    });
    if archives.len() != original_count {
        save(state, &archives)?;
    }
    Ok(())
}

fn save(state: &State, archives: &[Archive]) -> Result<()> {
    let directory = state.directory().join(CACHE);
    let mut file = NamedTempFile::new_in(&directory)?;
    serde_json::to_writer(&mut file, archives)?;
    ensure!(
        file.as_file().metadata()?.len() <= INDEX_LIMIT,
        "The Ubuntu recovery archive list is too large."
    );
    file.as_file().sync_all()?;
    file.persist(directory.join(INDEX))?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(super) fn prune(state: &State) -> Result<()> {
    let directory = state.directory().join(CACHE);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("Open the Ubuntu recovery archive cache"),
    };
    let keep: BTreeSet<_> = installed(state)?.iter().map(Archive::object).collect();
    for entry in entries {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && name.strip_suffix(".deb").is_some_and(valid_digest)
            && !keep.contains(name)
        {
            fs::remove_file(entry.path())?;
        }
    }
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(super) fn copy_verified(state: &State, archive: &Archive, destination: &Path) -> Result<()> {
    ensure!(archive.valid(), "Invalid Ubuntu recovery archive identity.");
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.directory().join(CACHE).join(archive.object()))
        .with_context(|| format!("Open the saved recovery archive for {}", archive.name))?;
    let stamp = SourceStamp::read(&source)?;
    ensure!(
        source.metadata()?.is_file() && stamp.bytes == archive.size,
        "The saved recovery archive for {} has the wrong size or file type.",
        archive.name
    );
    let mut file = File::create_new(destination)?;
    ensure!(
        copy_deb(&source, stamp, &mut file)? == archive.digest,
        "The saved recovery archive for {} failed its checksum.",
        archive.name
    );
    require_identity(archive, destination)
}

pub(super) fn require_identity(archive: &Archive, path: &Path) -> Result<()> {
    let file = File::open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o644))?;
    let control = deb::inspect_file(file)?;
    ensure!(
        control.name == archive.name
            && control.architecture == archive.architecture
            && control.version == archive.version,
        "The saved recovery archive for {} has a different package identity.",
        archive.name
    );
    Ok(())
}
