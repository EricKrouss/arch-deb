use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};

use super::{recovery_archives, valid_package_name};
use crate::local_deb::SourceStamp;
use crate::ubuntu_publisher;
use crate::ubuntu_release::{Architecture, Release};

const MAGIC: &[u8] = b"ARCHDEB-UBUNTU\0\x01";
const TRACKED: &str = "packages.json";
const RECOVERY_DIRECTORY: &str = "recovery-archives";
const RECOVERY_INDEX: &str = "recovery-archives/installed.json";
const RECOVERY_PREFIX: &str = "recovery-archives/";
const MAX_BUNDLE_BYTES: u64 = 1 << 40;
const MAX_HEADER_BYTES: usize = 4 * 1024 * 1024;
const MAX_STATE_FILES: usize = 16_384;
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PUBLISHER_BYTES: u64 = 512 * 1024;
const SHA_BYTES: u64 = 32;

// The magic fixes the version. A checksummed JSON header gives the exact lengths
// and order of the following records. Each record is its bytes and 32 raw SHA-256
// bytes. Hashes protect against corruption. Trust in a backup comes from its origin.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    release: String,
    architecture: String,
    systemd: bool,
    oci_image_bytes: u64,
    state: Vec<StateEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct StateEntry {
    path: String,
    bytes: u64,
}

#[derive(Clone)]
pub(crate) struct BackupReview {
    pub(crate) release: Release,
    pub(crate) architecture: Architecture,
    pub(crate) includes_services: bool,
    pub(crate) path: PathBuf,
    source: SourceStamp,
    header: Manifest,
}

pub(super) struct Bundle {
    pub(super) release: Release,
    pub(super) architecture: Architecture,
    pub(super) systemd: bool,
    pub(super) image: PathBuf,
    pub(super) state: PathBuf,
    _staging: TempDir,
}

#[derive(Clone, Copy)]
enum StateFile<'a> {
    Tracked,
    Publisher {
        name: &'a str,
        architecture: &'a str,
    },
    RecoveryIndex,
    RecoveryObject(&'a str),
}

impl<'a> StateFile<'a> {
    fn parse(path: &'a str) -> Result<Self> {
        if path == TRACKED {
            return Ok(Self::Tracked);
        }
        if path == RECOVERY_INDEX {
            return Ok(Self::RecoveryIndex);
        }
        if let Some(digest) = path
            .strip_prefix(RECOVERY_PREFIX)
            .and_then(|path| path.strip_suffix(".deb"))
            .filter(|digest| valid_digest(digest))
        {
            return Ok(Self::RecoveryObject(digest));
        }
        if let Some((name, architecture)) = path
            .strip_prefix("ubuntu-publisher-")
            .and_then(|path| path.strip_suffix(".json"))
            .and_then(|path| path.rsplit_once('.'))
            && (name.strip_prefix('@').is_some_and(valid_digest)
                || (name.len() <= 200 && valid_package_name(name)))
            && crate::ubuntu_release::is_supported_package_architecture(architecture)
        {
            return Ok(Self::Publisher { name, architecture });
        }
        anyhow::bail!("The Ubuntu backup includes an unsupported state file.")
    }

    fn maximum_bytes(self) -> u64 {
        match self {
            Self::Tracked | Self::RecoveryIndex => MAX_JSON_BYTES,
            Self::Publisher { .. } => MAX_PUBLISHER_BYTES,
            Self::RecoveryObject(_) => MAX_BUNDLE_BYTES,
        }
    }
}

impl Manifest {
    fn validate(&self, header_bytes: usize) -> Result<u64> {
        let _: Release = self.release.parse()?;
        let architecture: Architecture = self.architecture.parse()?;
        ensure!(
            self.oci_image_bytes > 0 && self.state.len() <= MAX_STATE_FILES,
            "The Ubuntu backup has invalid image or state sizes."
        );
        let mut previous = None;
        let mut has_index = false;
        for entry in &self.state {
            let key = order(&entry.path);
            ensure!(
                previous.is_none_or(|previous| previous < key),
                "The Ubuntu backup repeats a state file or lists files out of order."
            );
            previous = Some(key);
            let kind = StateFile::parse(&entry.path)?;
            ensure!(
                (1..=kind.maximum_bytes()).contains(&entry.bytes),
                "The Ubuntu backup has an invalid state file size."
            );
            match kind {
                StateFile::Publisher {
                    architecture: package,
                    ..
                } => {
                    ensure!(
                        compatible(architecture, package),
                        "An Ubuntu publisher record targets a different CPU architecture."
                    );
                }
                StateFile::RecoveryIndex => has_index = true,
                StateFile::RecoveryObject(_) => {
                    ensure!(
                        has_index,
                        "The Ubuntu backup includes an archive without a recovery index."
                    );
                }
                StateFile::Tracked => (),
            }
        }

        let overhead = MAGIC.len() as u64 + 4 + header_bytes as u64 + SHA_BYTES;
        let total = std::iter::once(self.oci_image_bytes)
            .chain(self.state.iter().map(|entry| entry.bytes))
            .try_fold(overhead, |total, bytes| {
                total.checked_add(bytes)?.checked_add(SHA_BYTES)
            })
            .context("The Ubuntu backup is too large.")?;
        ensure!(total <= MAX_BUNDLE_BYTES, "The Ubuntu backup is too large.");
        Ok(total)
    }
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn compatible(architecture: Architecture, package: &str) -> bool {
    package == "all"
        || package == architecture.as_str()
        || package == architecture.compat_architecture()
}

fn order(path: &str) -> (bool, &str) {
    // Check the recovery index before copying any potentially large archive object.
    (
        path.starts_with(RECOVERY_PREFIX) && path != RECOVERY_INDEX,
        path,
    )
}

fn open_regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "Choose a regular Ubuntu backup file."
    );
    Ok(file)
}

fn read_header(file: &mut File, source: SourceStamp) -> Result<Manifest> {
    let mut magic = [0; MAGIC.len()];
    file.read_exact(&mut magic)
        .context("Read the Ubuntu backup format")?;
    ensure!(
        magic == MAGIC,
        "This file is not a supported Ubuntu workspace backup."
    );
    let mut size = [0; 4];
    file.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!(
        (1..=MAX_HEADER_BYTES).contains(&size),
        "The Ubuntu backup header has an invalid size."
    );
    let mut header = vec![0; size];
    file.read_exact(&mut header)?;
    check_digest(file, Sha256::digest(&header).into())
        .context("Verify the Ubuntu backup header")?;
    let manifest: Manifest =
        serde_json::from_slice(&header).context("Read the Ubuntu backup header")?;
    ensure!(
        manifest.validate(size)? == source.bytes,
        "The Ubuntu backup has missing or extra data."
    );
    ensure!(
        SourceStamp::read(file)? == source,
        "The Ubuntu backup changed while it was being read."
    );
    Ok(manifest)
}

pub(super) fn review(source: &Path) -> Result<BackupReview> {
    let mut file = open_regular(source)?;
    let stamp = SourceStamp::read(&file)?;
    let header = read_header(&mut file, stamp)?;
    Ok(BackupReview {
        release: header.release.parse()?,
        architecture: header.architecture.parse()?,
        includes_services: header.systemd,
        path: source.to_owned(),
        source: stamp,
        header,
    })
}

pub(super) fn read(review: &BackupReview, staging_parent: &Path) -> Result<Bundle> {
    let mut file = open_regular(&review.path)?;
    ensure!(
        SourceStamp::read(&file)? == review.source,
        "The selected Ubuntu backup changed. Open it again before restoring."
    );
    let header = read_header(&mut file, review.source)?;
    ensure!(
        header == review.header,
        "The selected Ubuntu backup changed. Open it again before restoring."
    );
    let release = header.release.parse()?;
    let architecture = header.architecture.parse()?;
    let staging = tempfile::Builder::new()
        .prefix(".restore-")
        .tempdir_in(staging_parent)?;
    let state = staging.path().join("state");
    DirBuilder::new().mode(0o700).create(&state)?;
    let image = staging.path().join("image.oci.tar");
    unpack_record(&mut file, &image, header.oci_image_bytes)
        .context("Verify the Ubuntu workspace image")?;
    let mut archives = BTreeMap::new();
    for entry in &header.state {
        let destination = state.join(&entry.path);
        let kind = StateFile::parse(&entry.path)?;
        if matches!(kind, StateFile::RecoveryIndex) {
            DirBuilder::new()
                .mode(0o700)
                .create(state.join(RECOVERY_DIRECTORY))?;
        }
        if let StateFile::RecoveryObject(digest) = kind {
            check_indexed_size(&archives, digest, entry.bytes)?;
        }
        let digest = unpack_record(&mut file, &destination, entry.bytes)
            .with_context(|| format!("Verify Ubuntu backup state {}", entry.path))?;
        match kind {
            StateFile::Tracked => validate_tracked(open_regular(&destination)?, architecture)?,
            StateFile::Publisher { name, architecture } => {
                ubuntu_publisher::validate_portable_record(
                    open_regular(&destination)?,
                    name,
                    architecture,
                )?;
            }
            StateFile::RecoveryIndex => {
                archives = recovery_index(open_regular(&destination)?, architecture)?
            }
            StateFile::RecoveryObject(expected) => verify_object_digest(expected, digest)?,
        }
    }
    let mut extra = [0];
    ensure!(
        file.read(&mut extra)? == 0 && SourceStamp::read(&file)? == review.source,
        "The selected Ubuntu backup changed while it was being restored."
    );
    let recovery = state.join(RECOVERY_DIRECTORY);
    if recovery.is_dir() {
        File::open(recovery)?.sync_all()?;
    }
    File::open(&state)?.sync_all()?;
    Ok(Bundle {
        release,
        architecture,
        systemd: header.systemd,
        image,
        state,
        _staging: staging,
    })
}

struct StateSource {
    root: File,
    recovery: Option<File>,
}

impl StateSource {
    fn open(state: &Path) -> Result<Self> {
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(state)
            .context("Open the Ubuntu workspace state")?;
        let recovery = open_at(&root, RECOVERY_DIRECTORY, libc::O_DIRECTORY)?;
        Ok(Self { root, recovery })
    }

    fn record(&self, path: &str) -> Result<Option<File>> {
        if let Some(basename) = path.strip_prefix(RECOVERY_PREFIX) {
            let Some(directory) = &self.recovery else {
                return Ok(None);
            };
            open_at(directory, basename, 0)
        } else {
            open_at(&self.root, path, 0)
        }
    }
}

fn open_at(directory: &File, basename: &str, flags: libc::c_int) -> Result<Option<File>> {
    ensure!(
        !basename.contains('/') && !matches!(basename, "" | "." | ".."),
        "Invalid Ubuntu state file name."
    );
    let name = CString::new(basename)?;
    // The borrowed directory descriptor and NUL-terminated path outlive openat.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error).with_context(|| format!("Open Ubuntu workspace state {basename}"));
    }
    // openat returned an owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    ensure!(
        flags == libc::O_DIRECTORY || file.metadata()?.is_file(),
        "Ubuntu workspace state {basename} must be a regular file."
    );
    Ok(Some(file))
}

struct StateInput {
    path: String,
    stamp: SourceStamp,
}

pub(super) fn write(
    destination: &Path,
    image: &Path,
    state: &Path,
    release: Release,
    architecture: Architecture,
    systemd: bool,
) -> Result<()> {
    let mut image = open_regular(image)?;
    let image_stamp = SourceStamp::read(&image)?;
    let source = StateSource::open(state)?;
    let mut inputs = Vec::new();
    let mut archives = BTreeMap::new();
    if let Some(file) = source.record(TRACKED)? {
        let stamp = SourceStamp::read(&file)?;
        validate_tracked(file, architecture)?;
        inputs.push(StateInput {
            path: TRACKED.to_owned(),
            stamp,
        });
    }
    if let Some(file) = source.record(RECOVERY_INDEX)? {
        let stamp = SourceStamp::read(&file)?;
        archives = recovery_index(file, architecture)?;
        inputs.push(StateInput {
            path: RECOVERY_INDEX.to_owned(),
            stamp,
        });
    }
    for entry in fs::read_dir(state)? {
        let entry = entry?;
        let Ok(path) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(StateFile::Publisher { name, architecture }) = StateFile::parse(&path) else {
            continue;
        };
        let file = source
            .record(&path)?
            .context("The Ubuntu publisher record disappeared during export.")?;
        let stamp = SourceStamp::read(&file)?;
        ubuntu_publisher::validate_portable_record(file, name, architecture)?;
        inputs.push(StateInput { path, stamp });
        ensure!(
            inputs.len() <= MAX_STATE_FILES,
            "There are too many Ubuntu workspace state files."
        );
    }
    for (digest, bytes) in &archives {
        let path = format!("{RECOVERY_PREFIX}{digest}.deb");
        if let Some(file) = source.record(&path)? {
            let stamp = SourceStamp::read(&file)?;
            ensure!(
                *bytes == stamp.bytes,
                "A saved Ubuntu recovery archive has an incorrect size."
            );
            inputs.push(StateInput { path, stamp });
        }
    }
    inputs.sort_by(|left, right| order(&left.path).cmp(&order(&right.path)));
    let header = Manifest {
        release: release.as_str().to_owned(),
        architecture: architecture.as_str().to_owned(),
        systemd,
        oci_image_bytes: image_stamp.bytes,
        state: inputs
            .iter()
            .map(|entry| StateEntry {
                path: entry.path.clone(),
                bytes: entry.stamp.bytes,
            })
            .collect(),
    };
    let contents = serde_json::to_vec(&header)?;
    ensure!(
        contents.len() <= MAX_HEADER_BYTES,
        "The Ubuntu backup header is too large."
    );
    header.validate(contents.len())?;

    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut output = NamedTempFile::new_in(parent).context("Create the Ubuntu workspace backup")?;
    output.write_all(MAGIC)?;
    output.write_all(&(contents.len() as u32).to_be_bytes())?;
    output.write_all(&contents)?;
    output.write_all(&Sha256::digest(&contents))?;
    pack_record(&mut image, &mut output, image_stamp).context("Save the Ubuntu workspace image")?;
    for input in inputs {
        let mut file = source
            .record(&input.path)?
            .context("Ubuntu workspace state disappeared during export.")?;
        let digest = pack_record(&mut file, &mut output, input.stamp)
            .with_context(|| format!("Save Ubuntu workspace state {}", input.path))?;
        if let StateFile::RecoveryObject(expected) = StateFile::parse(&input.path)? {
            verify_object_digest(expected, digest)?;
        }
    }
    output.as_file().sync_all()?;
    output
        .persist_noclobber(destination)
        .context("Save the Ubuntu backup without replacing an existing file")?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn validate_tracked(file: File, architecture: Architecture) -> Result<()> {
    ensure!(
        file.metadata()?.len() <= MAX_JSON_BYTES,
        "The imported Ubuntu package list is too large."
    );
    let tracked: Vec<String> = serde_json::from_reader(file.take(MAX_JSON_BYTES))
        .context("Read the imported Ubuntu package list")?;
    let mut seen = BTreeSet::new();
    for key in &tracked {
        let (name, foreign) = key
            .split_once(':')
            .map_or((key.as_str(), None), |(name, arch)| (name, Some(arch)));
        ensure!(
            valid_package_name(name)
                && foreign.is_none_or(|arch| arch == architecture.compat_architecture())
                && seen.insert(key),
            "The Ubuntu backup lists an invalid or duplicate imported package."
        );
    }
    Ok(())
}

fn recovery_index(file: File, architecture: Architecture) -> Result<BTreeMap<String, u64>> {
    ensure!(
        file.metadata()?.len() <= MAX_JSON_BYTES,
        "The Ubuntu recovery archive list is too large."
    );
    let records: Vec<recovery_archives::Archive> =
        serde_json::from_reader(file.take(MAX_JSON_BYTES))
            .context("Read the Ubuntu recovery archive list")?;
    recovery_archives::validate(&records)?;
    let mut archives = BTreeMap::new();
    for record in records {
        ensure!(
            compatible(architecture, &record.architecture)
                && (1..=MAX_BUNDLE_BYTES).contains(&record.size)
                && archives.insert(record.digest, record.size).is_none(),
            "The Ubuntu backup lists an incompatible or duplicate recovery archive."
        );
    }
    Ok(archives)
}

fn check_indexed_size(archives: &BTreeMap<String, u64>, digest: &str, bytes: u64) -> Result<()> {
    ensure!(
        archives.get(digest).is_some_and(|size| *size == bytes),
        "An Ubuntu recovery archive does not match the saved recovery index."
    );
    Ok(())
}

fn verify_object_digest(expected: &str, actual: [u8; 32]) -> Result<()> {
    ensure!(
        format!("{:x}", sha2::digest::Output::<Sha256>::from(actual)) == expected,
        "An Ubuntu recovery archive does not match its saved checksum."
    );
    Ok(())
}

fn pack_record(input: &mut File, output: &mut impl Write, stamp: SourceStamp) -> Result<[u8; 32]> {
    ensure!(
        SourceStamp::read(input)? == stamp,
        "Ubuntu workspace data changed during export."
    );
    let digest = transfer(input, output, stamp.bytes)?;
    ensure!(
        SourceStamp::read(input)? == stamp,
        "Ubuntu workspace data changed during export."
    );
    output.write_all(&digest)?;
    Ok(digest)
}

fn unpack_record(input: &mut File, destination: &Path, bytes: u64) -> Result<[u8; 32]> {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    let digest = transfer(input, &mut output, bytes)?;
    check_digest(input, digest)?;
    output.sync_all()?;
    Ok(digest)
}

fn check_digest(input: &mut impl Read, digest: [u8; 32]) -> Result<()> {
    let mut saved = [0; 32];
    input.read_exact(&mut saved)?;
    ensure!(saved == digest, "An Ubuntu backup checksum does not match.");
    Ok(())
}

fn transfer(input: &mut impl Read, output: &mut impl Write, mut bytes: u64) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    while bytes > 0 {
        let len = bytes.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..len];
        input.read_exact(chunk)?;
        output.write_all(chunk)?;
        hash.update(chunk);
        bytes -= len as u64;
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::publisher_feed::Source;

    #[test]
    fn round_trip_keeps_only_approved_workspace_state() -> Result<()> {
        let work = tempdir()?;
        let state = work.path().join("source-state");
        fs::create_dir_all(state.join(RECOVERY_DIRECTORY))?;
        fs::write(state.join(TRACKED), br#"["fixture","fixture:i386"]"#)?;
        let source = Source::new(
            "fixture",
            "https://apt.example.test",
            "stable",
            "main",
            "https://apt.example.test/key",
            &"A".repeat(40),
        )?;
        let publisher = "ubuntu-publisher-fixture.all.json";
        fs::write(
            state.join(publisher),
            serde_json::to_vec(&json!({"pin": source}))?,
        )?;
        let long_name = "a".repeat(201);
        let hashed = format!("ubuntu-publisher-@{:x}.all.json", Sha256::digest(long_name));
        fs::write(state.join(&hashed), b"{}")?;
        let object = b"reviewed archive contents";
        let digest = format!("{:x}", Sha256::digest(object));
        let object_name = format!("{RECOVERY_PREFIX}{digest}.deb");
        fs::write(state.join(&object_name), object)?;
        fs::write(
            state.join(RECOVERY_INDEX),
            serde_json::to_vec(&json!([
                {"name": "fixture", "architecture": "all", "version": "1.0-1", "digest": digest, "size": object.len()},
                {"name": "missing-object", "architecture": "all", "version": "1.0-1", "digest": "4".repeat(64), "size": 17},
            ]))?,
        )?;
        let stale_object = format!("{RECOVERY_PREFIX}{}.deb", "1".repeat(64));
        fs::write(state.join(&stale_object), b"old archive")?;
        for local in [
            "container",
            "lock",
            "display.lock",
            "configuration-pending",
            "ubuntu-app-links.json",
            "desktop-wallet.json",
        ] {
            fs::write(state.join(local), b"local machine only")?;
        }
        let image = work.path().join("image.oci.tar");
        let expected_image = vec![13; 96 * 1024];
        fs::write(&image, &expected_image)?;
        let backup = work.path().join("backup.archdeb-ubuntu");
        write(
            &backup,
            &image,
            &state,
            Release::Noble,
            Architecture::Amd64,
            true,
        )?;
        assert_eq!(fs::metadata(&backup)?.permissions().mode() & 0o777, 0o600);
        let original = fs::read(&backup)?;
        assert!(
            write(
                &backup,
                &image,
                &state,
                Release::Noble,
                Architecture::Amd64,
                false
            )
            .is_err()
        );
        assert_eq!(fs::read(&backup)?, original);

        let review = review(&backup)?;
        assert_eq!(review.release, Release::Noble);
        assert_eq!(review.architecture, Architecture::Amd64);
        assert!(review.includes_services);
        assert_eq!(review.path, backup);
        let bundle = read(&review, work.path())?;
        assert_eq!(bundle.release, review.release);
        assert_eq!(bundle.architecture, review.architecture);
        assert_eq!(bundle.systemd, review.includes_services);
        assert_eq!(fs::read(&bundle.image)?, expected_image);
        for name in [TRACKED, publisher, &hashed, &object_name, RECOVERY_INDEX] {
            assert_eq!(
                fs::read(bundle.state.join(name))?,
                fs::read(state.join(name))?
            );
            assert_eq!(
                fs::metadata(bundle.state.join(name))?.permissions().mode() & 0o777,
                0o600
            );
        }
        for name in [
            "container",
            "lock",
            "display.lock",
            "configuration-pending",
            "ubuntu-app-links.json",
            "desktop-wallet.json",
            &stale_object,
        ] {
            assert!(!bundle.state.join(name).exists());
        }
        let extracted = bundle.state.clone();
        drop(bundle);
        assert!(!extracted.exists());
        Ok(())
    }

    #[test]
    fn rejects_invalid_paths_duplicate_entries_and_trailing_data() -> Result<()> {
        let work = tempdir()?;
        let backup = work.path().join("crafted");
        for name in [
            "../packages.json",
            "/packages.json",
            "packages.json/",
            "lock",
            "container",
            "configuration-pending",
            "ubuntu-publisher-fixture.armhf.json",
            "recovery-archives/a.deb",
        ] {
            write_test_bundle(&backup, &[(name, b"{}")], b"image")?;
            assert!(review(&backup).is_err(), "accepted {name}");
        }
        write_test_bundle(&backup, &[(TRACKED, b"[]"), (TRACKED, b"[]")], b"image")?;
        assert!(review(&backup).is_err());
        let header = br#"{"release":"24.04","release":"22.04","architecture":"amd64","systemd":false,"oci_image_bytes":5,"state":[]}"#;
        let mut input = File::create(&backup)?;
        write_test_header(&mut input, header)?;
        input.write_all(b"image")?;
        input.write_all(&Sha256::digest(b"image"))?;
        assert!(review(&backup).is_err());
        write_test_bundle(&backup, &[], b"image")?;
        OpenOptions::new()
            .append(true)
            .open(&backup)?
            .write_all(&[0])?;
        assert!(review(&backup).is_err());
        write_test_bundle(&backup, &[], b"image")?;
        input.set_len(input.metadata()?.len() - 1)?;
        assert!(review(&backup).is_err());
        Ok(())
    }

    #[test]
    fn rejects_changed_files_corrupt_payloads_and_unindexed_objects() -> Result<()> {
        let work = tempdir()?;
        let backup = work.path().join("archive");
        let staging = work.path().join("staging");
        fs::create_dir(&staging)?;
        write_test_bundle(&backup, &[], b"image")?;
        let consent = review(&backup)?;
        let replacement = work.path().join("replacement");
        fs::copy(&backup, &replacement)?;
        fs::rename(replacement, &backup)?;
        assert!(read(&consent, &staging).is_err());
        let mut data = fs::read(&backup)?;
        let payload = data.len() - 32 - b"image".len();
        data[payload] ^= 1;
        fs::write(&backup, data)?;
        assert!(read(&review(&backup)?, &staging).is_err());

        let name = format!("{RECOVERY_PREFIX}{}.deb", "1".repeat(64));
        write_test_bundle(
            &backup,
            &[(RECOVERY_INDEX, b"[]"), (&name, b"object")],
            b"image",
        )?;
        assert!(read(&review(&backup)?, &staging).is_err());
        let recovery = serde_json::to_vec(&json!([
            {"name": "fixture", "architecture": "all", "version": "1.0-1", "digest": "1".repeat(64), "size": 6},
        ]))?;
        // The object frame hash is correct, but the recovery filename's hash is not.
        write_test_bundle(
            &backup,
            &[(RECOVERY_INDEX, &recovery), (&name, b"object")],
            b"image",
        )?;
        assert!(read(&review(&backup)?, &staging).is_err());
        write_test_bundle(&backup, &[(TRACKED, br#"["fixture","fixture"]"#)], b"image")?;
        assert!(read(&review(&backup)?, &staging).is_err());
        assert_eq!(fs::read_dir(&staging)?.count(), 0);
        Ok(())
    }

    #[test]
    fn rejects_symlinks_and_misattributed_publisher_records() -> Result<()> {
        let work = tempdir()?;
        let state = work.path().join("source-state");
        fs::create_dir(&state)?;
        let image = work.path().join("image");
        fs::write(&image, b"image")?;
        let backup = work.path().join("backup");
        let link = work.path().join("link");
        write_test_bundle(&backup, &[], b"image")?;
        symlink(&backup, &link)?;
        assert!(review(&link).is_err());
        symlink(&image, state.join(TRACKED))?;
        let destination = work.path().join("destination");
        assert!(
            write(
                &destination,
                &image,
                &state,
                Release::Noble,
                Architecture::Amd64,
                false
            )
            .is_err()
        );
        assert!(!destination.exists());
        let source = Source::new(
            "fixture",
            "https://apt.example.test",
            "stable",
            "main",
            "https://apt.example.test/key",
            &"A".repeat(40),
        )?;
        let publisher = serde_json::to_vec(&json!({"pin": source}))?;
        write_test_bundle(
            &backup,
            &[("ubuntu-publisher-another.all.json", &publisher)],
            b"image",
        )?;
        assert!(read(&review(&backup)?, work.path()).is_err());
        Ok(())
    }

    fn write_test_bundle(path: &Path, records: &[(&str, &[u8])], image: &[u8]) -> Result<()> {
        let manifest = Manifest {
            release: "24.04".to_owned(),
            architecture: "amd64".to_owned(),
            systemd: false,
            oci_image_bytes: image.len() as u64,
            state: records
                .iter()
                .map(|(path, data)| StateEntry {
                    path: (*path).to_owned(),
                    bytes: data.len() as u64,
                })
                .collect(),
        };
        let mut file = File::create(path)?;
        write_test_header(&mut file, &serde_json::to_vec(&manifest)?)?;
        for data in std::iter::once(image).chain(records.iter().map(|(_, data)| *data)) {
            file.write_all(data)?;
            file.write_all(&Sha256::digest(data))?;
        }
        Ok(())
    }

    fn write_test_header(file: &mut File, bytes: &[u8]) -> Result<()> {
        file.write_all(MAGIC)?;
        file.write_all(&(bytes.len() as u32).to_be_bytes())?;
        file.write_all(bytes)?;
        file.write_all(&Sha256::digest(bytes))?;
        Ok(())
    }
}
