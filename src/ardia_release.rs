use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tempfile::{NamedTempFile, tempdir_in};

use crate::{deb, publisher_feed, vscode_feed};

pub(crate) const PACKAGE: &str = "ardia";
pub(crate) const ARCHITECTURE: &str = "amd64";
pub(crate) const PUBLISHER: &str = "Ardia";
pub(crate) const REPOSITORY: &str = "https://github.com/ardia-browser/ardia";

const LATEST: &str = "https://api.github.com/repos/ardia-browser/ardia/releases/latest";
const RELEASE_CDN: &str = "https://release-assets.githubusercontent.com/";
const MAX_INDEX: u64 = 512 * 1024;
const MAX_MANIFEST: u64 = 4096;
const SIGNATURE_SIZE: u64 = 64;
const MAX_PACKAGE: u64 = 2 * 1024 * 1024 * 1024;

// Ardia's Linux updater pins this Ed25519 key. The release-selection JSON and
// GitHub's own asset checksums do not authenticate the Debian archive.
// https://github.com/ardia-browser/ardia/blob/v0.2.50/scripts/linux/linux-update.pem
const PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----\n\
    MCowBQYDK2VwAyEAOkSSoXgBmSUf34t2Ow31NrpiQ/+wRVXIf5K7Fpoa/yw=\n\
    -----END PUBLIC KEY-----\n";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Release {
    pub(crate) version: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

#[derive(Deserialize)]
struct Selection {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

pub(crate) fn latest(work: &Path) -> Result<Release> {
    let discovery = NamedTempFile::new_in(work)?;
    publisher_feed::fetch_https(LATEST, discovery.path(), MAX_INDEX)
        .context("Find Ardia's latest stable release")?;
    let selected: Selection = serde_json::from_reader(discovery.reopen()?)?;
    exact(work, stable_selection(&selected)?)
}

pub(crate) fn exact(work: &Path, version: &str) -> Result<Release> {
    ensure!(
        valid_version(version),
        "Ardia needs an exact stable release version."
    );
    let scratch = tempdir_in(work)?;
    let stem = format!("Ardia-{version}-linux-update.txt");
    let manifest = scratch.path().join("manifest");
    let signature = scratch.path().join("signature");
    fetch_asset(version, &stem, &manifest, MAX_MANIFEST)?;
    fetch_asset(version, &format!("{stem}.sig"), &signature, SIGNATURE_SIZE)?;
    authenticate(scratch.path(), &manifest, &signature)?;
    parse_manifest(&fs::read_to_string(manifest)?, version)
}

pub(crate) fn download(work: &Path, release: &Release) -> Result<PathBuf> {
    ensure!(
        &exact(work, &release.version)? == release,
        "Ardia's signed release changed after review. Check for updates again."
    );
    let archive = NamedTempFile::new_in(work)?;
    let filename = deb_filename(&release.version);
    fetch_asset(&release.version, &filename, archive.path(), release.size)?;
    vscode_feed::verify_blob(archive.path(), release.size, &release.sha256)?;
    let package = deb::read(archive.path())?;
    ensure!(
        package.name == PACKAGE
            && package.architecture == ARCHITECTURE
            && package.version == release.version,
        "The Ardia Debian package identity disagrees with the signed release."
    );
    let path = work.join(filename);
    archive.persist_noclobber(&path)?;
    Ok(path)
}

fn stable_selection(selection: &Selection) -> Result<&str> {
    ensure!(
        !selection.draft && !selection.prerelease,
        "Ardia has no published stable release at this address."
    );
    selection
        .tag_name
        .strip_prefix('v')
        .filter(|version| valid_version(version))
        .context("Ardia returned an invalid stable release tag.")
}

fn valid_version(version: &str) -> bool {
    let mut parts = version.split('.');
    parts.clone().count() == 3
        && parts.all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
                && part.parse::<u32>().is_ok()
        })
}

fn deb_filename(version: &str) -> String {
    format!("Ardia-{version}-linux-x64.deb")
}

fn parse_manifest(data: &str, version: &str) -> Result<Release> {
    let mut lines = data.lines();
    let Some(declared) = lines
        .next()
        .filter(|line| *line == "ardia-linux-update 1")
        .and_then(|_| lines.next())
        .and_then(|line| line.strip_prefix("version "))
    else {
        anyhow::bail!("Invalid signed Ardia Linux update manifest.");
    };
    ensure!(
        declared == version && valid_version(declared),
        "Ardia's signed release version disagrees with its tag."
    );
    let mut deb = None;
    for line in lines {
        let mut fields = line.split_ascii_whitespace();
        match fields.next() {
            Some("tarball" | "appimage") => continue,
            Some("deb") => (),
            _ => anyhow::bail!("Invalid asset in the signed Ardia release."),
        }
        let (Some(filename), Some(sha256), Some(size), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            anyhow::bail!("Invalid Debian record in the signed Ardia release.");
        };
        let size: u64 = size.parse().context("Invalid Ardia Debian archive size")?;
        ensure!(
            deb.is_none()
                && filename == deb_filename(version)
                && (1..=MAX_PACKAGE).contains(&size)
                && sha256.len() == 64
                && sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "Invalid Debian record in the signed Ardia release."
        );
        deb = Some(Release {
            version: version.to_owned(),
            size,
            sha256: sha256.to_owned(),
        });
    }
    deb.context("Ardia's signed stable release does not contain a Linux x86-64 Debian package.")
}

fn authenticate(work: &Path, manifest: &Path, signature: &Path) -> Result<()> {
    ensure!(
        fs::metadata(signature)?.len() == SIGNATURE_SIZE,
        "Invalid Ardia Ed25519 signature size."
    );
    ensure!(
        fs::metadata(manifest)?.len() <= MAX_MANIFEST,
        "Ardia's signed update manifest exceeds its size limit."
    );
    let key = work.join("key.pem");
    fs::write(&key, PUBLIC_KEY)?;
    let verification = Command::new("/usr/bin/openssl")
        .args(["pkeyutl", "-verify", "-pubin", "-rawin", "-inkey"])
        .arg(key)
        .arg("-in")
        .arg(manifest)
        .arg("-sigfile")
        .arg(signature)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Run OpenSSL to verify Ardia's Ed25519 release signature")?;
    ensure!(
        verification.success(),
        "Ardia's release signature did not match its pinned signing key."
    );
    Ok(())
}

fn fetch_asset(version: &str, name: &str, output: &Path, limit: u64) -> Result<()> {
    let url = format!("{REPOSITORY}/releases/download/v{version}/{name}");
    // The fixed asset endpoint can redirect to GitHub's HTTPS release CDN.
    // Keep the redirect URL and its short-lived query token out of diagnostics.
    let reply = request(&url, output, limit.max(64 * 1024))?;
    match reply.split_once('\n') {
        Some(("200", "")) => (),
        Some(("302", location)) if trusted_release_redirect(location) => {
            ensure!(
                request(location, output, limit)? == "200\n",
                "GitHub did not serve the approved Ardia release asset."
            );
        }
        _ => anyhow::bail!("GitHub did not serve the approved Ardia release asset."),
    }
    ensure!(
        fs::metadata(output)?.len() <= limit,
        "Ardia download exceeds its size limit."
    );
    Ok(())
}

fn trusted_release_redirect(location: &str) -> bool {
    location
        .strip_prefix(RELEASE_CDN)
        .is_some_and(|path| !path.is_empty())
        && location.len() <= 16 * 1024
        && location
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'\\')
}

fn request(url: &str, output: &Path, limit: u64) -> Result<String> {
    let timeout = if limit > MAX_INDEX { "360" } else { "20" };
    let response = Command::new("/usr/bin/curl")
        .args([
            "--disable",
            "--globoff",
            "--proto",
            "=https",
            "--fail",
            "--silent",
            "--connect-timeout",
            "6",
            "--max-time",
            timeout,
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .arg("--output")
        .arg(output)
        .args(["--write-out", "%{http_code}\n%{redirect_url}", "--", url])
        .stdin(Stdio::null())
        .output()
        .context("Run curl to fetch an Ardia release asset")?;
    ensure!(
        response.status.success(),
        "Could not download the approved Ardia release asset (curl {}).",
        response.status
    );
    String::from_utf8(response.stdout).context("GitHub returned malformed download metadata.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "ardia-linux-update 1\n\
        version 0.2.50\n\
        deb Ardia-0.2.50-linux-x64.deb 4bd6e530e59e83f88de5a9b36ad9b6fd708c75115bd8d53ec093c142c7457bab 187539772\n\
        tarball Ardia-0.2.50-linux-x64.tar.xz e44244d15dbcb0beba9e4b56c7612964c7abb131c8bfc85cdbe624250ba2f283 187513012\n\
        appimage Ardia-0.2.50-linux-x64.AppImage 6a8e202375c0539cd5f475b63183b1db379714e3349c89ad03cc609e9e611745 210147832\n";

    #[test]
    fn verifies_real_ardia_manifest_and_rejects_altered_bytes() -> Result<()> {
        const SIGNATURE: &str = "c52cf6d96181a3e0fa57e51ad436c90ce75aed4d5698181089e21b0108e265d0fd3bb7e24147269b8729a7490ecaeeeb14127745ce9be7ba9dcd835ddb2a570b";
        let scratch = tempfile::tempdir()?;
        let manifest = scratch.path().join("manifest");
        let signature = scratch.path().join("signature");
        let bytes = (0..SIGNATURE.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&SIGNATURE[index..index + 2], 16))
            .collect::<Result<Vec<_>, _>>()?;
        fs::write(&signature, bytes)?;
        fs::write(&manifest, MANIFEST)?;
        authenticate(scratch.path(), &manifest, &signature)?;
        let release = parse_manifest(MANIFEST, "0.2.50")?;
        assert_eq!(release.size, 187_539_772);
        assert_eq!(
            release.sha256,
            "4bd6e530e59e83f88de5a9b36ad9b6fd708c75115bd8d53ec093c142c7457bab"
        );
        fs::write(&manifest, MANIFEST.replace("187539772", "187539771"))?;
        assert!(authenticate(scratch.path(), &manifest, &signature).is_err());
        fs::write(&signature, b"wrong size")?;
        assert!(authenticate(scratch.path(), &manifest, &signature).is_err());
        Ok(())
    }

    #[test]
    fn requires_a_stable_tag_and_exact_debian_asset() -> Result<()> {
        let mut selection = Selection {
            tag_name: "v0.2.50".into(),
            draft: false,
            prerelease: false,
        };
        assert_eq!(stable_selection(&selection)?, "0.2.50");
        selection.prerelease = true;
        assert!(stable_selection(&selection).is_err());
        selection.prerelease = false;
        for tag in [
            "v0.2.51-nightly.5",
            "v0.2.050",
            "v0.2",
            "engine-3fd7fde538a3",
            "v0.2.50/..",
        ] {
            selection.tag_name = tag.into();
            assert!(stable_selection(&selection).is_err());
        }
        assert!(parse_manifest(MANIFEST, "0.2.49").is_err());
        assert!(
            parse_manifest(
                &MANIFEST.replace("linux-x64.deb", "linux-arm64.deb"),
                "0.2.50"
            )
            .is_err()
        );
        assert!(parse_manifest(&MANIFEST.replace("\ndeb ", "\ntarball "), "0.2.50").is_err());
        assert!(
            parse_manifest(
                &format!("{MANIFEST}{}\n", MANIFEST.lines().nth(2).unwrap()),
                "0.2.50"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn accepts_only_the_github_release_cdn_redirect() {
        assert!(trusted_release_redirect(
            "https://release-assets.githubusercontent.com/archive?temporary=token"
        ));
        for url in [
            "http://release-assets.githubusercontent.com/archive",
            "https://release-assets.githubusercontent.com.attacker.invalid/archive",
            "https://release-assets.githubusercontent.com@attacker.invalid/archive",
            "https://release-assets.githubusercontent.com/\nhttps://attacker.invalid/archive",
            "https://127.0.0.1/archive",
        ] {
            assert!(!trusted_release_redirect(url));
        }
    }
}
