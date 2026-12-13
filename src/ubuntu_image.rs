use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, tempdir_in};

use crate::publisher_feed::fetch_https;
use crate::ubuntu_release::{Architecture, Release};
use crate::vscode_feed::verify_pinned_signer;

const RELEASES: &str = "https://cdimage.ubuntu.com/ubuntu-base/releases";
const KEY_URL: &str = "https://archive.ubuntu.com/ubuntu/project/ubuntu-archive-keyring.gpg";
// Ubuntu's image integrity documentation lists this CD Image signing key.
const SIGNER: &str = "843938DF228D22F7B3742BC0D94AA3F0EFE21092";
const MAX_METADATA_BYTES: u64 = 512 * 1024;
const MAX_IMAGE_BYTES: u64 = 128 * 1024 * 1024;

pub(crate) fn download(
    work: &Path,
    release: Release,
    architecture: Architecture,
) -> Result<PathBuf> {
    let release_url = format!("{RELEASES}/{}/release", release.as_str());
    let metadata = tempdir_in(work).context("Create Ubuntu image verification directory")?;
    let keyring = metadata.path().join("ubuntu-archive.gpg");
    let checksums = metadata.path().join("SHA256SUMS");
    let signature = metadata.path().join("SHA256SUMS.gpg");
    fetch_https(KEY_URL, &keyring, MAX_METADATA_BYTES)?;
    fetch_https(
        &format!("{release_url}/SHA256SUMS"),
        &checksums,
        MAX_METADATA_BYTES,
    )?;
    fetch_https(
        &format!("{release_url}/SHA256SUMS.gpg"),
        &signature,
        MAX_METADATA_BYTES,
    )?;
    let verification = Command::new("/usr/bin/gpgv")
        .arg("--homedir")
        .arg(metadata.path())
        .arg("--keyring")
        .arg(&keyring)
        .args(["--status-fd", "1"])
        .arg(&signature)
        .arg(&checksums)
        .stdin(Stdio::null())
        .output()
        .context("Run gpgv to verify Ubuntu Base checksums")?;
    ensure!(
        verification.status.success(),
        "Ubuntu Base checksum signature failed: {}",
        String::from_utf8_lossy(&verification.stderr).trim()
    );
    verify_pinned_signer(std::str::from_utf8(&verification.stdout)?, SIGNER, false)
        .context("Authenticate Ubuntu's image signing key")?;
    let manifest =
        fs::read_to_string(checksums).context("Read authenticated Ubuntu Base checksums")?;
    let image = select_image(&manifest, release, architecture)?;

    let archive = NamedTempFile::new_in(work).context("Stage the Ubuntu Base image")?;
    fetch_https(
        &format!("{release_url}/{}", image.filename),
        archive.path(),
        MAX_IMAGE_BYTES,
    )?;
    let mut digest = Sha256::new();
    io::copy(&mut File::open(archive.path())?, &mut digest)?;
    ensure!(
        format!("{:x}", digest.finalize()) == image.sha256,
        "The Ubuntu Base image {} does not match its signed checksum.",
        image.filename
    );
    let (_, path) = archive
        .keep()
        .context("Retain the verified Ubuntu Base image")?;
    Ok(path)
}

#[derive(Debug, PartialEq, Eq)]
struct Image<'a> {
    filename: &'a str,
    sha256: String,
}

fn select_image(manifest: &str, release: Release, architecture: Architecture) -> Result<Image<'_>> {
    let prefix = format!("ubuntu-base-{}", release.as_str());
    let suffix = format!("-base-{architecture}.tar.gz");
    let mut points = BTreeSet::new();
    let mut latest: Option<(u32, Image<'_>)> = None;
    for line in manifest.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(hash), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        let Some(version_suffix) = name
            .strip_prefix(&prefix)
            .and_then(|name| name.strip_suffix(&suffix))
        else {
            continue;
        };
        let point = if version_suffix.is_empty() {
            0
        } else {
            let Some(digits) = version_suffix.strip_prefix('.') else {
                continue;
            };
            ensure!(
                !digits.is_empty()
                    && !digits.starts_with('0')
                    && digits.bytes().all(|byte| byte.is_ascii_digit()),
                "Invalid Ubuntu Base image point release in {name}."
            );
            digits
                .parse::<u32>()
                .with_context(|| format!("Invalid Ubuntu Base image point release in {name}"))?
        };
        ensure!(
            points.insert(point),
            "The Ubuntu manifest has duplicate entries for {name}."
        );
        ensure!(
            fields.next().is_none()
                && hash.len() == 64
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "The Ubuntu manifest has an invalid checksum for {name}."
        );
        if point >= release.earliest_image_point()
            && latest
                .as_ref()
                .is_none_or(|(previous, _)| *previous < point)
        {
            latest = Some((
                point,
                Image {
                    filename: name,
                    sha256: hash.to_ascii_lowercase(),
                },
            ));
        }
    }
    latest.map(|(_, image)| image).with_context(|| {
        format!("The Ubuntu manifest is missing a supported {release} {architecture} Base image.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_an_exact_unambiguous_image_checksum() {
        let hash = "A".repeat(64);
        let filename = "ubuntu-base-24.04.5-base-amd64.tar.gz";
        let line = format!("{hash} *{filename}");
        let manifest = format!("{hash} *ubuntu-base-24.04.5-base-arm64.tar.gz\n{line}\n");
        let select = |manifest| select_image(manifest, Release::Noble, Architecture::Amd64);
        assert_eq!(
            select(&manifest).unwrap(),
            Image {
                filename,
                sha256: hash.to_lowercase()
            }
        );
        for bad_manifest in [
            format!("{line}\n{line}\n"),
            format!("{line} extra\n"),
            format!("zz *{filename}\n"),
            format!("{hash} *path/{filename}\n"),
            format!("{hash} **{filename}\n"),
            format!("{hash} *ubuntu-base-24.04.05-base-amd64.tar.gz\n"),
            format!("{hash} *ubuntu-base-24.04.4-base-amd64.tar.gz\n"),
            format!("{hash} *ubuntu-base-24.04.5-base-arm64.tar.gz\n"),
        ] {
            assert!(
                select_image(&bad_manifest, Release::Noble, Architecture::Amd64).is_err(),
                "{bad_manifest:?}"
            );
        }
    }

    #[test]
    fn selects_the_highest_numeric_point_in_the_requested_series_and_architecture() {
        let hash = "a".repeat(64);
        let filename = "ubuntu-base-22.04.10-base-arm64.tar.gz";
        let manifest = format!(
            "{hash} *{filename}\n\
                                {hash} *ubuntu-base-22.04.12-base-amd64.tar.gz\n\
                                {hash} *ubuntu-base-24.04.12-base-arm64.tar.gz\n\
                                {hash} *ubuntu-base-22.04.9-base-arm64.tar.gz\n\
                                {hash} *ubuntu-base-22.04.99-base-arm64.tar.gz.zsync\n"
        );
        assert_eq!(
            select_image(&manifest, Release::Jammy, Architecture::Arm64).unwrap(),
            Image {
                filename,
                sha256: hash
            }
        );
    }
}
