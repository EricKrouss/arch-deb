use std::cmp::Ordering;
use std::collections::BTreeMap;
#[cfg(feature = "desktop")]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(feature = "desktop")]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, tempdir_in};

pub(crate) const REPOSITORY: &str = "https://packages.microsoft.com/repos/code";
pub(crate) const KEY_URL: &str = "https://packages.microsoft.com/keys/microsoft.asc";
// The VS Code setup documentation identifies microsoft.asc for this source.
pub(crate) const SIGNER: &str = "BC528686B50D79E339D3721CEB3E94ADBE1229CF";
const DISTRIBUTION: &str = "dists/stable";
const INDEX_DIRECTORY: &str = "main/binary-amd64";
const INDEX: &str = "main/binary-amd64/Packages.gz";
const MAX_METADATA_BYTES: u64 = 512 * 1024;
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PACKAGE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CLOCK_SKEW: u64 = 10 * 60;
const MAX_RELEASE_AGE: u64 = 30 * 24 * 60 * 60;

struct ExpectedBlob {
    sha256: String,
    size: u64,
}

pub(crate) struct VerifiedRelease {
    pub(crate) version: String,
    pub(crate) sha256: String,
    pub(crate) snapshot_sha256: String,
    pub(crate) released_at: u64,
    artifact_size: u64,
    artifact_path: String,
}

struct ReleaseMetadata {
    published: u64,
    by_hash: bool,
    index: ExpectedBlob,
}

pub(crate) fn resolve(work: &Path, requested: Option<&str>) -> Result<VerifiedRelease> {
    if let Some(version) = requested {
        version_parts(version)?;
    }

    let scratch = tempdir_in(work).context("create Microsoft feed verification directory")?;
    let key = scratch.path().join("microsoft.asc");
    let signed_release = scratch.path().join("InRelease");
    let release = scratch.path().join("Release");
    let release_url = format!("{REPOSITORY}/{DISTRIBUTION}/InRelease");
    fetch(KEY_URL, &key, MAX_METADATA_BYTES)?;
    fetch(&release_url, &signed_release, MAX_METADATA_BYTES)?;
    verify_inrelease(scratch.path(), &key, &signed_release, &release)?;

    let release_text = fs::read_to_string(&release).context("read authenticated InRelease")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let metadata = parse_release(&release_text, now)?;
    let index_file = scratch.path().join("Packages.gz");
    let canonical = format!("{REPOSITORY}/{DISTRIBUTION}/{INDEX}");
    if metadata.by_hash {
        let by_hash = format!(
            "{REPOSITORY}/{DISTRIBUTION}/{INDEX_DIRECTORY}/by-hash/SHA256/{}",
            metadata.index.sha256
        );
        // A missing immutable URL may fall back to the canonical index. The
        // same signed size and digest are mandatory for either response.
        if fetch_status(&by_hash, &index_file, metadata.index.size)? == 404 {
            fetch(&canonical, &index_file, metadata.index.size)?;
        }
    } else {
        fetch(&canonical, &index_file, metadata.index.size)?;
    }
    verify_blob(&index_file, metadata.index.size, &metadata.index.sha256)?;
    let mut records = String::new();
    let mut decoder = MultiGzDecoder::new(File::open(&index_file)?).take(MAX_INDEX_BYTES + 1);
    decoder
        .read_to_string(&mut records)
        .context("read authenticated Microsoft Packages.gz")?;
    ensure!(
        records.len() as u64 <= MAX_INDEX_BYTES,
        "Microsoft Packages.gz exceeds its expanded size limit"
    );
    let (version, artifact_path, artifact) = select_package(&records, requested)?;
    Ok(VerifiedRelease {
        version,
        sha256: artifact.sha256,
        snapshot_sha256: format!("{:x}", Sha256::digest(release_text.as_bytes())),
        released_at: metadata.published,
        artifact_size: artifact.size,
        artifact_path,
    })
}

pub(crate) fn download(release: &VerifiedRelease, work: &Path) -> Result<PathBuf> {
    let output = NamedTempFile::new_in(work).context("create VS Code package staging file")?;
    let url = format!("{REPOSITORY}/{}", release.artifact_path);
    fetch(&url, output.path(), release.artifact_size)?;
    verify_blob(output.path(), release.artifact_size, &release.sha256)?;
    let (_, path) = output.keep().context("retain verified VS Code package")?;
    Ok(path)
}

#[cfg(feature = "desktop")]
pub(crate) fn stage_local(path: &Path, work: &Path) -> Result<PathBuf> {
    // Linux O_NONBLOCK avoids waiting if the selected path is replaced by a FIFO.
    const O_NONBLOCK: i32 = 0o4000;
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Open the selected file {}", path.display()))?;
    let metadata = source.metadata()?;
    ensure!(metadata.is_file(), "Choose a regular VS Code .deb file.");
    ensure!(
        metadata.len() <= MAX_PACKAGE_BYTES,
        "The selected file exceeds the VS Code package size limit."
    );
    let mut output = NamedTempFile::new_in(work).context("Stage the selected .deb")?;
    let bytes = io::copy(&mut source.take(MAX_PACKAGE_BYTES + 1), &mut output)?;
    ensure!(
        bytes <= MAX_PACKAGE_BYTES,
        "The selected file exceeds the VS Code package size limit."
    );
    let (_, path) = output.keep().context("Retain the staged .deb")?;
    Ok(path)
}

#[cfg(feature = "desktop")]
pub(crate) fn verify_local(release: &VerifiedRelease, staged: &Path) -> Result<()> {
    verify_blob(staged, release.artifact_size, &release.sha256)
        .context("The selected .deb differs from the file listed in Microsoft's signed feed")
}

pub(crate) fn compare_versions(left: &str, right: &str) -> Result<Ordering> {
    Ok(version_parts(left)?.cmp(&version_parts(right)?))
}

fn version_parts(version: &str) -> Result<[u64; 4]> {
    let (upstream, revision) = version
        .split_once('-')
        .with_context(|| format!("unsupported Microsoft VS Code version {version:?}"))?;
    let mut pieces = upstream.split('.');
    let number = |value: Option<&str>| -> Result<u64> {
        let value = value
            .filter(|piece| !piece.is_empty() && piece.bytes().all(|b| b.is_ascii_digit()))
            .with_context(|| format!("unsupported Microsoft VS Code version {version:?}"))?;
        value.parse().context("VS Code version component overflow")
    };
    let parts = [
        number(pieces.next())?,
        number(pieces.next())?,
        number(pieces.next())?,
        number(Some(revision))?,
    ];
    ensure!(
        pieces.next().is_none(),
        "unsupported Microsoft VS Code version {version:?}"
    );
    Ok(parts)
}

fn verify_inrelease(home: &Path, key: &Path, signed: &Path, output: &Path) -> Result<()> {
    const CLEAR_SIGNED_HEADER: &[u8] = b"-----BEGIN PGP SIGNED MESSAGE-----";
    let mut header = [0_u8; CLEAR_SIGNED_HEADER.len()];
    File::open(signed)?
        .read_exact(&mut header)
        .context("read Microsoft InRelease clear-signature header")?;
    ensure!(
        header == CLEAR_SIGNED_HEADER,
        "Microsoft InRelease is missing its OpenPGP clear-signature header"
    );

    let keyring = home.join("microsoft.gpg");
    let converted = Command::new("/usr/bin/gpg")
        .args(["--no-options", "--batch", "--no-tty", "--homedir"])
        .arg(home)
        .arg("--output")
        .arg(&keyring)
        .arg("--dearmor")
        .arg(key)
        .stdin(Stdio::null())
        .output()
        .context("run GnuPG to read the Microsoft public key")?;
    ensure!(
        converted.status.success(),
        "could not read Microsoft's OpenPGP key: {}",
        String::from_utf8_lossy(&converted.stderr).trim()
    );

    let verified = Command::new("/usr/bin/gpgv")
        .arg("--homedir")
        .arg(home)
        .arg("--keyring")
        .arg(&keyring)
        .args(["--status-fd", "1", "--output"])
        .arg(output)
        .arg(signed)
        .stdin(Stdio::null())
        .output()
        .context("run gpgv to authenticate Microsoft's InRelease")?;
    ensure!(
        verified.status.success(),
        "Microsoft InRelease signature verification failed: {}",
        String::from_utf8_lossy(&verified.stderr).trim()
    );
    verify_signer(&String::from_utf8_lossy(&verified.stdout))
}

fn verify_signer(status_text: &str) -> Result<()> {
    verify_pinned_signer(status_text, SIGNER, true)
}

pub(crate) fn verify_pinned_signer(
    status_text: &str,
    fingerprint: &str,
    cleartext: bool,
) -> Result<()> {
    let mut trusted = false;
    for line in status_text.lines() {
        let Some(line) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let mut record = line.split_ascii_whitespace();
        match record.next() {
            Some("VALIDSIG") => {
                let fields: Vec<_> = record.collect();
                if fields.len() >= 9 {
                    // The primary fingerprint is the optional tenth field.
                    let primary = fields.get(9).copied().unwrap_or(fields[0]);
                    let approved_digest = matches!(fields[7], "8" | "9" | "10" | "11");
                    let approved_kind = fields[8] == "01" || (!cleartext && fields[8] == "00");
                    trusted |= primary == fingerprint && approved_digest && approved_kind;
                }
            }
            Some("EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" | "SIGEXPIRED" | "BADSIG" | "ERRSIG") => {
                bail!("repository signature or signing key is invalid")
            }
            // KEYEXPIRED can describe an unused subkey in the publisher's
            // keyring. EXPKEYSIG identifies an expired key that signed this.
            Some("KEYEXPIRED") => {}
            _ => {}
        }
    }
    ensure!(
        trusted,
        "repository metadata is missing a valid signature from {fingerprint}"
    );
    Ok(())
}

fn parse_release(text: &str, now: u64) -> Result<ReleaseMetadata> {
    let fields = parse_fields(text)?;
    let field = |name| required(&fields, name);
    ensure!(
        field("origin")? == "code stable"
            && field("label")? == "code stable"
            && field("suite")? == "stable"
            && field("codename")? == "stable"
            && field("architectures")?
                .split_ascii_whitespace()
                .any(|a| a == "amd64")
            && field("components")?
                .split_ascii_whitespace()
                .any(|c| c == "main"),
        "unexpected identity in signed Microsoft InRelease"
    );

    let published = parse_date(field("date")?)?;
    ensure!(
        published <= now.saturating_add(MAX_CLOCK_SKEW),
        "signed Microsoft InRelease has a future date"
    );
    ensure!(
        now.saturating_sub(published) <= MAX_RELEASE_AGE,
        "signed Microsoft InRelease is more than 30 days old"
    );
    if let Some(valid_until) = fields.get("valid-until") {
        let expires = parse_date(valid_until)?;
        ensure!(
            expires >= published && now <= expires,
            "signed Microsoft InRelease has expired"
        );
    }

    let mut index = None;
    for line in field("sha256")?.lines().filter(|line| !line.is_empty()) {
        let mut parts = line.split_ascii_whitespace();
        let sha256 = parts.next().context("missing SHA256 digest in InRelease")?;
        let size = parts.next().context("missing index size in InRelease")?;
        let path = parts.next().context("missing index path in InRelease")?;
        ensure!(
            parts.next().is_none(),
            "malformed SHA256 record in Microsoft InRelease"
        );
        if path == INDEX {
            ensure!(
                index.is_none(),
                "duplicate signed Microsoft Packages.gz entry"
            );
            index = Some(expected_blob(sha256, size, MAX_INDEX_BYTES)?);
        }
    }

    Ok(ReleaseMetadata {
        published,
        by_hash: fields
            .get("acquire-by-hash")
            .is_some_and(|value| value == "yes"),
        index: index
            .context("Microsoft InRelease does not authenticate the amd64 Packages.gz index")?,
    })
}

pub(crate) fn parse_date(value: &str) -> Result<u64> {
    // APT Release dates use UTC rather than localized date formats or offsets.
    let pieces: Vec<_> = value.split_ascii_whitespace().collect();
    let [weekday, day, month, year, clock, zone] = pieces.as_slice() else {
        bail!("unsupported signed Release date {value:?}");
    };
    ensure!(
        matches!(
            *weekday,
            "Mon," | "Tue," | "Wed," | "Thu," | "Fri," | "Sat," | "Sun,"
        ) && matches!(*zone, "UTC" | "GMT" | "+0000"),
        "unsupported signed Release date {value:?}"
    );
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| name == month)
    .with_context(|| format!("invalid month in signed Release date {value:?}"))?;
    let year: u64 = year.parse()?;
    let day: u64 = day.parse()?;
    let leap = u64::from(leap_year(year));
    let month_lengths = [31, 28 + leap, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let time: Vec<_> = clock
        .split(':')
        .map(str::parse::<u64>)
        .collect::<Result<_, _>>()?;
    let [hour, minute, second] = time.as_slice() else {
        bail!("invalid time in signed Release date {value:?}");
    };
    ensure!(
        (1970..=9999).contains(&year)
            && (1..=month_lengths[month]).contains(&day)
            && *hour < 24
            && *minute < 60
            && *second < 60,
        "invalid signed Release date {value:?}"
    );
    let days_before_year = |year: u64| {
        let earlier = year - 1;
        365 * earlier + earlier / 4 - earlier / 100 + earlier / 400
    };
    let days = days_before_year(year) - days_before_year(1970)
        + month_lengths[..month].iter().sum::<u64>()
        + day
        - 1;
    Ok(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn leap_year(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn select_package(text: &str, requested: Option<&str>) -> Result<(String, String, ExpectedBlob)> {
    let normalized = text.replace("\r\n", "\n");
    let mut selected = None::<(String, String, ExpectedBlob)>;
    for paragraph in normalized
        .split("\n\n")
        .filter(|part| !part.trim().is_empty())
    {
        let fields = parse_fields(paragraph)?;
        if required(&fields, "package")? != "code" || required(&fields, "architecture")? != "amd64"
        {
            continue;
        }
        let version = required(&fields, "version")?;
        if requested.is_some_and(|exact| exact != version) {
            continue;
        }
        version_parts(version)?;
        let path = required(&fields, "filename")?;
        ensure!(
            path == format!("pool/main/c/code/code_{version}_amd64.deb"),
            "unsupported Microsoft VS Code package path {path:?}"
        );
        let blob = expected_blob(
            required(&fields, "sha256")?,
            required(&fields, "size")?,
            MAX_PACKAGE_BYTES,
        )?;
        if let Some((previous, previous_path, previous_blob)) = &selected {
            match compare_versions(version, previous)? {
                Ordering::Less => continue,
                Ordering::Equal => {
                    ensure!(
                        version == previous
                            && path == previous_path
                            && blob.sha256 == previous_blob.sha256
                            && blob.size == previous_blob.size,
                        "ambiguous VS Code version in signed Microsoft Packages.gz"
                    );
                    continue;
                }
                Ordering::Greater => {}
            }
        }
        selected = Some((version.to_owned(), path.to_owned(), blob));
    }
    selected.with_context(|| match requested {
        Some(version) => {
            format!("VS Code {version} is not in Microsoft's signed amd64 package index")
        }
        None => {
            "Microsoft's signed package index contains no VS Code stable amd64 release".to_owned()
        }
    })
}

pub(crate) fn parse_fields(text: &str) -> Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::<String, String>::new();
    let mut current = None::<String>;
    for line in text.lines().filter(|line| !line.is_empty()) {
        if line.starts_with([' ', '\t']) {
            let previous = current
                .as_ref()
                .and_then(|name| fields.get_mut(name))
                .context("unexpected line continuation in repository metadata")?;
            previous.push('\n');
            previous.push_str(line.trim());
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .context("invalid repository metadata field")?;
        ensure!(
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "invalid repository metadata field name"
        );
        let name = name.to_ascii_lowercase();
        ensure!(
            fields
                .insert(name.clone(), value.trim().to_owned())
                .is_none(),
            "duplicate repository metadata field {name:?}"
        );
        current = Some(name);
    }
    Ok(fields)
}

fn required<'a>(fields: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str> {
    fields
        .get(name)
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("Microsoft feed metadata is missing {name:?}"))
}

fn expected_blob(digest: &str, size: &str, limit: u64) -> Result<ExpectedBlob> {
    ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid Microsoft feed SHA-256 value"
    );
    let size: u64 = size.parse().context("invalid Microsoft feed object size")?;
    ensure!(
        (1..=limit).contains(&size),
        "Microsoft feed object exceeds its size limit"
    );
    Ok(ExpectedBlob {
        sha256: digest.to_ascii_lowercase(),
        size,
    })
}

pub(crate) fn verify_blob(path: &Path, expected_size: u64, expected_digest: &str) -> Result<()> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() == expected_size,
        "download size differs from signed metadata"
    );
    let mut digest = Sha256::new();
    let bytes = io::copy(&mut file.take(expected_size + 1), &mut digest)?;
    ensure!(
        bytes == expected_size && format!("{:x}", digest.finalize()) == expected_digest,
        "download SHA-256 differs from signed metadata"
    );
    Ok(())
}

fn fetch(url: &str, output: &Path, limit: u64) -> Result<()> {
    let status = fetch_status(url, output, limit)?;
    ensure!(status == 200, "Microsoft returned HTTP {status} for {url}");
    Ok(())
}

fn fetch_status(url: &str, output: &Path, limit: u64) -> Result<u16> {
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
            "15",
            "--max-time",
            "360",
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .arg("--output")
        .arg(output)
        .args(["--write-out", "%{http_code}", "--", url])
        .stdin(Stdio::null())
        .output()
        .context("run curl to fetch Microsoft's VS Code repository")?;
    let status = String::from_utf8_lossy(&response.stdout)
        .parse()
        .unwrap_or(0);
    if response.status.code() == Some(22) && status == 404 {
        return Ok(status);
    }
    ensure!(
        response.status.success(),
        "could not fetch {url}: {}",
        String::from_utf8_lossy(&response.stderr).trim()
    );
    ensure!(status == 200, "Microsoft returned HTTP {status} for {url}");
    ensure!(
        fs::metadata(output)?.len() <= limit,
        "Microsoft download exceeds its size limit"
    );
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_only_the_pinned_active_signer() {
        let valid =
            format!("[GNUPG:] VALIDSIG {SIGNER} 2026-12-04 1796412309 0 4 0 1 8 01 {SIGNER}");
        assert!(verify_signer(&valid).is_ok());
        assert!(verify_signer(&valid.replace(" 8 01 ", " 2 01 ")).is_err());
        assert!(verify_signer(&valid.replace(SIGNER, "wrong-fingerprint")).is_err());
        assert!(verify_signer(&format!("{valid}\n[GNUPG:] REVKEYSIG deadbeef")).is_err());
    }

    #[test]
    fn distinguishes_an_expired_subkey_from_an_expired_signer() {
        let subkey = "1234567890ABCDEF1234567890ABCDEF12345678";
        let valid =
            format!("[GNUPG:] VALIDSIG {subkey} 2026-12-06 1796546904 0 4 0 1 8 01 {SIGNER}");
        assert!(
            verify_signer(&format!(
                "[GNUPG:] NEWSIG\n[GNUPG:] KEYEXPIRED 1771082712\n\
                 [GNUPG:] GOODSIG {subkey} Publisher\n{valid}"
            ))
            .is_ok()
        );
        assert!(
            verify_signer(&format!(
                "[GNUPG:] NEWSIG\n[GNUPG:] EXPKEYSIG {subkey} Publisher\n{valid}"
            ))
            .is_err()
        );
    }

    #[test]
    fn selects_numeric_stable_versions_and_checks_the_exact_index_path() {
        let record = |name: &str, version: &str| {
            format!(
                "Package: {name}\nArchitecture: amd64\nVersion: {version}\n\
                 Filename: pool/main/c/{name}/{name}_{version}_amd64.deb\nSHA256: {}\nSize: 100\n",
                "1".repeat(64)
            )
        };
        let older = record("code", "1.99.0-1");
        let newest = record("code", "1.100.0-1");
        let insiders = record("code-insiders", "1.101.0-1");
        let index = format!("{newest}\n{insiders}\n{older}");
        assert_eq!(select_package(&index, None).unwrap().0, "1.100.0-1");
        assert_eq!(
            select_package(&index, Some("1.99.0-1")).unwrap().0,
            "1.99.0-1"
        );
        assert!(select_package(&index.replace("pool/main/", "../"), None).is_err());
    }
}
