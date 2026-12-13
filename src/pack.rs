use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use tar::{Builder, EntryType, Header};
use tempfile::{NamedTempFile, tempfile_in};

use crate::deb::Deb;
use crate::payload::copy_payload;

pub(crate) const RELATION_FIELDS: &[&str] = &[
    "pre-depends",
    "depends",
    "conflicts",
    "breaks",
    "replaces",
    "provides",
    "enhances",
    "recommends",
    "suggests",
];

pub(crate) fn pack(package: Deb, revision: NonZeroU32, directory: &Path) -> Result<PathBuf> {
    ensure!(package.name.len() <= 100, "Debian package name is too long");
    ensure!(
        package.version.len() <= 256,
        "Debian package version is too long"
    );
    ensure!(
        package.architecture == "amd64",
        "this prototype accepts Debian amd64 packages, got {:?}",
        package.architecture
    );
    ensure!(
        package.maintainer_files.is_empty(),
        "unsupported Debian control files {:?}",
        package.maintainer_files
    );
    for field in RELATION_FIELDS {
        ensure!(
            package.fields.get(*field).is_none_or(String::is_empty),
            "Debian {field} needs a compatibility profile"
        );
    }
    for field in ["essential", "protected", "multi-arch"] {
        ensure!(
            package.fields.get(field).is_none_or(|value| value == "no"),
            "unsupported Debian control field {field}"
        );
    }

    let name = format!("deb-local-{}", package.name);
    let version = format!("{revision}-1");
    let metadata = NativePackage {
        architecture: NativeArchitecture::X86_64,
        name: &name,
        version: &version,
        deb_version: &package.version,
        description: "Self-contained application imported from a Debian package",
        url: "",
        extra: "",
    };
    write_package(metadata, directory, |archive, mtree| {
        copy_payload(package.data, &package.name, archive, mtree)
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NativeArchitecture {
    X86_64,
    #[cfg(feature = "desktop")]
    Aarch64,
}

impl NativeArchitecture {
    pub(crate) const fn pacman_name(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            #[cfg(feature = "desktop")]
            Self::Aarch64 => "aarch64",
        }
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn for_host(host: &str) -> Option<Self> {
        match host {
            "x86_64" => Some(Self::X86_64),
            "aarch64" => Some(Self::Aarch64),
            _ => None,
        }
    }

    #[cfg(feature = "desktop")]
    pub(crate) const fn debian_name(self) -> &'static str {
        match self {
            Self::X86_64 => "amd64",
            Self::Aarch64 => "arm64",
        }
    }
}

pub(crate) struct NativePackage<'a> {
    pub architecture: NativeArchitecture,
    pub name: &'a str,
    pub version: &'a str,
    pub deb_version: &'a str,
    pub description: &'a str,
    pub url: &'a str,
    pub extra: &'a str,
}

pub(crate) fn write_package(
    package: NativePackage<'_>,
    directory: &Path,
    write_payload: impl FnOnce(&mut Builder<File>, &mut String) -> Result<u64>,
) -> Result<PathBuf> {
    let NativePackage {
        architecture,
        name,
        version,
        deb_version,
        description,
        url,
        extra,
    } = package;
    let arch = architecture.pacman_name();
    let output = directory.join(format!("{name}-{version}-{arch}.pkg.tar.gz"));

    // Stage a sanitized tar stream so the package metadata can precede all payload entries.
    let payload = tempfile_in(directory).context("open temporary payload file")?;
    let mut staging = Builder::new(payload);
    let mut mtree = String::new();
    let size = write_payload(&mut staging, &mut mtree)?;
    // Copy the payload entries without the intermediate tar archive's end marker.
    let payload_bytes = staging.get_mut().stream_position()?;
    let mut payload = staging.into_inner()?;

    let mut temporary = NamedTempFile::new_in(directory).context("open temporary package file")?;
    {
        let compressor = GzEncoder::new(temporary.as_file_mut(), Compression::fast());
        let mut archive = Builder::new(compressor);
        let pkginfo = format!(
            "pkgname = {name}\npkgbase = {name}\npkgver = {version}\n\
             pkgdesc = {description}\n\
             url = {url}\nbuilddate = 0\npackager = Local arch-deb import\nsize = {size}\narch = {arch}\n\
             xdata = pkgtype=pkg\nxdata = deb-version={deb_version}\n{extra}"
        );
        let buildinfo = format!(
            "format = 2\npkgname = {name}\npkgbase = {name}\npkgver = {version}\n\
             pkgarch = {arch}\npackager = Local arch-deb import\nbuilddate = 0\n\
             builddir = /build\nstartdir = /build\nbuildtool = arch-deb\nbuildtoolver = {}-1-{arch}\n",
            env!("CARGO_PKG_VERSION")
        );
        let mut manifest = String::from("#mtree\n");
        for (path, data) in [
            (".PKGINFO", pkginfo.as_bytes()),
            (".BUILDINFO", buildinfo.as_bytes()),
        ] {
            writeln!(
                manifest,
                "./{path} type=file uid=0 gid=0 mode=644 time=0.0 size={} sha256digest={:x}",
                data.len(),
                Sha256::digest(data)
            )?;
            append(&mut archive, path, data)?;
        }
        manifest.push_str(&mtree);
        let mut compressed = GzEncoder::new(Vec::new(), Compression::default());
        compressed.write_all(manifest.as_bytes())?;
        append(&mut archive, ".MTREE", &compressed.finish()?)?;

        payload.rewind()?;
        let copied = io::copy(&mut payload.take(payload_bytes), archive.get_mut())?;
        ensure!(copied == payload_bytes, "incomplete staged payload");
        archive.into_inner()?.finish()?;
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&output)
        .with_context(|| format!("publish {}", output.display()))?;
    Ok(output)
}

fn append(archive: &mut Builder<impl Write>, path: &str, data: &[u8]) -> io::Result<()> {
    let mut header = Header::new_ustar();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(data.len() as u64);
    archive.append_data(&mut header, path, data)
}
