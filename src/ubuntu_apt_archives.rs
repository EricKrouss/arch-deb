use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256, Sha512};

use super::{
    Architecture, Configuration, Guest, State, apt_command, podman, recovery_archives, run,
    supported_package_architecture, tracking_key, valid_package_name,
};
use crate::deb;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Request<'a> {
    pub(super) name: &'a str,
    pub(super) architecture: &'a str,
    pub(super) version: &'a str,
}

impl Request<'_> {
    fn target(&self) -> String {
        if self.architecture == "all" {
            format!("{}={}", self.name, self.version)
        } else {
            format!("{}:{}={}", self.name, self.architecture, self.version)
        }
    }
}

pub(super) struct Staged {
    pub(super) archives: Vec<recovery_archives::Archive>,
    saved: Vec<PathBuf>,
    cache_option: String,
}

impl Staged {
    pub(super) fn options(&self) -> [&str; 2] {
        ["-o", &self.cache_option]
    }

    pub(super) fn retain(&self, state: &State) -> Result<()> {
        recovery_archives::retain(state, &self.archives, |index| self.saved[index].clone())
    }
}

pub(super) fn planned_managed_archives<'a>(
    simulation: &'a str,
    managed: &BTreeSet<String>,
    native: Architecture,
) -> Result<Vec<Request<'a>>> {
    let mut planned = BTreeMap::new();
    for action in simulation
        .lines()
        .filter_map(|line| line.strip_prefix("Inst "))
    {
        let (selector, action) = action
            .split_once(' ')
            .context("APT returned an incomplete installation record.")?;
        let (name, slot) = selector
            .split_once(':')
            .unwrap_or((selector, native.as_str()));
        if !managed.contains(name)
            && !managed.contains(&tracking_key(name, native.compat_architecture()))
        {
            continue;
        }
        let (_, version, architecture) = install_details(action)?;
        let key = tracking_key(name, architecture);
        if !managed.contains(&key) && !managed.contains(&tracking_key(name, slot)) {
            continue;
        }
        ensure!(
            valid_package_name(name) && supported_package_architecture(native, architecture),
            "APT proposed an unsupported managed package identity."
        );
        deb::validate_version(version).context("APT reported an invalid package version.")?;
        ensure!(
            planned
                .insert(
                    key,
                    Request {
                        name,
                        architecture,
                        version
                    }
                )
                .is_none(),
            "APT proposed multiple archives for the same managed package."
        );
    }
    Ok(planned.into_values().collect())
}

pub(super) fn install_details(action: &str) -> Result<(&str, &str, &str)> {
    let (previous, release) = action
        .split_once('(')
        .context("APT returned an incomplete installation record.")?;
    let version = release
        .split_ascii_whitespace()
        .next()
        .context("APT did not report the planned package version.")?;
    let architecture = release
        .rsplit_once("])")
        .and_then(|(release, _)| release.rsplit_once(" ["))
        .map(|(_, architecture)| architecture)
        .context("APT did not report the planned package architecture.")?;
    Ok((previous.trim(), version, architecture))
}

pub(super) fn stage(
    guest: &Guest,
    (work, staging): (&Path, &str),
    requests: &[Request<'_>],
) -> Result<Staged> {
    let cache = format!("{staging}/archives");
    guest.exec(&["/usr/bin/chmod", "0755", staging])?;
    guest.exec(&[
        "/usr/bin/install",
        "-d",
        "-o",
        "_apt",
        "-m",
        "0755",
        "--",
        &cache,
    ])?;
    let apt_in_cache = |arguments: &[&str]| {
        let mut command = vec![
            "/bin/sh",
            "-ec",
            "cd -- \"$1\"; shift; exec \"$@\"",
            "arch-deb-download",
            cache.as_str(),
        ];
        command.extend(apt_command(
            Configuration::Defaults,
            arguments.iter().copied(),
        ));
        guest.exec(&command)
    };
    let mut remaining: BTreeMap<_, _> = requests
        .iter()
        .map(|request| {
            (
                format!("{}:{}", request.name, request.architecture),
                request.version,
            )
        })
        .collect();
    ensure!(
        remaining.len() == requests.len(),
        "The reviewed APT archive list contains duplicate packages."
    );
    let mut archives = Vec::with_capacity(requests.len());
    let mut saved = Vec::with_capacity(requests.len());
    for batch in requests.chunks(64) {
        let targets: Vec<_> = batch.iter().map(Request::target).collect();
        let mut args = vec!["--print-uris", "download", "--"];
        args.extend(targets.iter().map(String::as_str));
        let output = apt_in_cache(&args)?;
        let downloads = archive_downloads(&output)?;
        ensure!(
            downloads.len() == batch.len(),
            "APT did not select every planned app archive."
        );
        apt_in_cache(&args[1..])?;
        // The named APT transaction reuses these files from its private archive cache.
        for download in downloads {
            let destination = work.join(format!("apt-{}.deb", archives.len()));
            let archive = read_download(guest, &cache, &download, &destination)?;
            let identity = format!("{}:{}", archive.name, archive.architecture);
            ensure!(
                remaining
                    .remove(&identity)
                    .is_some_and(|version| version == archive.version),
                "APT downloaded an unexpected app archive."
            );
            archives.push(archive);
            saved.push(destination);
        }
    }
    ensure!(
        remaining.is_empty(),
        "APT did not download every approved app archive."
    );
    Ok(Staged {
        archives,
        saved,
        cache_option: format!("Dir::Cache::archives={cache}"),
    })
}

pub(super) fn offline_install_cache(
    guest: &Guest,
    staging: &str,
    install: &[&str],
) -> Result<[String; 2]> {
    let cache = format!("{staging}/archives");
    guest.exec(&["/usr/bin/install", "-d", "-m", "0755", "--", &cache])?;
    let config = format!("Dir::Cache::archives={cache}");
    let output = guest.exec(&apt_command(
        Configuration::Defaults,
        [
            "--download-only",
            "--print-uris",
            "-o",
            "Acquire::ForceHash=SHA256",
            "-o",
            &config,
        ]
        .into_iter()
        .chain(install.iter().copied()),
    ))?;
    for line in output.lines().filter(|line| line.starts_with('\'')) {
        let (uri, _) = line[1..]
            .split_once("' ")
            .context("APT returned an invalid offline archive URI.")?;
        if let Some(path) = uri.strip_prefix("file:")
            && install.contains(&path)
        {
            continue;
        }
        let download = archive_download(line)?;
        let (hash, expected) = match download.checksum {
            ArchiveChecksum::Sha256(expected) => ("/usr/bin/sha256sum", expected),
            ArchiveChecksum::Sha512(expected) => ("/usr/bin/sha512sum", expected),
        };
        let original = format!("/var/cache/apt/archives/{}", download.file_name);
        let snapshot = format!("{cache}/{}", download.file_name);
        // APT can reuse a cache entry by size alone. Only give the offline
        // transaction a private copy verified against the package index.
        guest
            .exec(&[
                "/bin/sh",
                "-ec",
                r#"
test -f "$1" && test ! -L "$1"
/usr/bin/cp -- "$1" "$2"
test "$(/usr/bin/stat -c %s -- "$2")" = "$3"
digest=$("$4" < "$2")
test "${digest%% *}" = "$5"
"#,
                "arch-deb-cache-archive",
                &original,
                &snapshot,
                &download.size.to_string(),
                hash,
                &expected.to_ascii_lowercase(),
            ])
            .with_context(|| {
                format!(
                    "Ubuntu’s cache lacks a verified copy of {}",
                    download.file_name
                )
            })?;
    }
    Ok(["-o".to_owned(), config])
}

struct Download<'a> {
    file_name: &'a str,
    size: u64,
    checksum: ArchiveChecksum<'a>,
}

enum ArchiveChecksum<'a> {
    Sha256(&'a str),
    Sha512(&'a str),
}

fn archive_downloads(output: &str) -> Result<Vec<Download<'_>>> {
    let mut names = BTreeSet::new();
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let download = archive_download(line)?;
            ensure!(
                names.insert(download.file_name),
                "APT repeated an app archive filename."
            );
            Ok(download)
        })
        .collect()
}

fn archive_download(line: &str) -> Result<Download<'_>> {
    let mut fields = line.rsplitn(4, ' ');
    let (Some(digest), Some(size), Some(file_name), Some(uri)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        anyhow::bail!("APT did not report the archive’s filename, size and checksum.");
    };
    ensure!(
        uri.starts_with('\'')
            && uri.ends_with('\'')
            && file_name.len() <= 255
            && file_name.ends_with(".deb")
            && file_name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && file_name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._%+~-".contains(&byte)),
        "APT reported an invalid app archive filename."
    );
    let size: u64 = size
        .parse()
        .context("APT reported an invalid archive size.")?;
    ensure!(size > 0, "APT reported an empty app archive.");
    let is_hex = |value: &str, length| {
        value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    let checksum = match digest.split_once(':') {
        Some(("SHA256", value)) if is_hex(value, 64) => ArchiveChecksum::Sha256(value),
        Some(("SHA512", value)) if is_hex(value, 128) => ArchiveChecksum::Sha512(value),
        _ => anyhow::bail!("APT did not report a strong checksum for the app archive."),
    };
    Ok(Download {
        file_name,
        size,
        checksum,
    })
}

fn read_download(
    guest: &Guest,
    cache: &str,
    download: &Download<'_>,
    destination: &Path,
) -> Result<recovery_archives::Archive> {
    let downloaded = format!("{cache}/{}", download.file_name);
    guest.exec(&[
        "/bin/sh",
        "-ec",
        "test -f \"$1\" && test ! -L \"$1\"",
        "arch-deb-check-download",
        &downloaded,
    ])?;
    run(
        podman()
            .args(["cp", &format!("{}:{downloaded}", guest.id)])
            .arg(destination),
        "Read the authenticated app archive from Ubuntu",
    )?;
    let mut file = File::open(destination)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() == download.size,
        "The downloaded Ubuntu app archive did not match APT’s authenticated size."
    );
    let mut digest = Sha256::new();
    let size = io::copy(&mut file, &mut digest)?;
    let digest = format!("{:x}", digest.finalize());
    let matches = match download.checksum {
        ArchiveChecksum::Sha256(expected) => digest.eq_ignore_ascii_case(expected),
        ArchiveChecksum::Sha512(expected) => {
            file.rewind()?;
            let mut sha512 = Sha512::new();
            io::copy(&mut file, &mut sha512)? == size
                && format!("{:x}", sha512.finalize()).eq_ignore_ascii_case(expected)
        }
    };
    ensure!(
        size == download.size && matches,
        "The downloaded Ubuntu app archive did not match APT’s authenticated checksum."
    );
    let control = deb::inspect_file(file)?;
    Ok(recovery_archives::Archive {
        name: control.name,
        architecture: control.architecture,
        version: control.version,
        digest,
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_archives_for_managed_installs_and_architecture_changes() -> Result<()> {
        let managed = BTreeSet::from([
            "fixture-app".into(),
            "runtime:i386".into(),
            "new-managed".into(),
            "unchanged".into(),
        ]);
        let simulation = "+Inst runtime [1.0] (2.0 Ubuntu:noble [amd64])
Inst fixture-app [1.0] (2:2.0~beta-1 Publisher (Stable) [amd64]) [obsolete:i386 ]
Inst runtime:i386 [1.0] (2.0 Ubuntu:noble [i386])
Inst new-managed (2.0 Ubuntu:noble [all])
Inst unmanaged [1.0] (2.0 Ubuntu:noble [all])
Remv obsolete [1.0]
";
        let archives = planned_managed_archives(simulation, &managed, Architecture::Amd64)?;
        assert_eq!(
            archives,
            [
                Request {
                    name: "fixture-app",
                    architecture: "amd64",
                    version: "2:2.0~beta-1"
                },
                Request {
                    name: "new-managed",
                    architecture: "all",
                    version: "2.0"
                },
                Request {
                    name: "runtime",
                    architecture: "i386",
                    version: "2.0"
                },
            ]
        );
        assert_eq!(archives[1].target(), "new-managed=2.0");
        assert_eq!(archives[2].target(), "runtime:i386=2.0");
        assert!(
            planned_managed_archives(
                &format!("{simulation}{simulation}"),
                &managed,
                Architecture::Amd64
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn retains_managed_armhf_slots_separately_from_arm64() -> Result<()> {
        let managed = BTreeSet::from([
            "dual-runtime".into(),
            "dual-runtime:armhf".into(),
            "foreign-app:armhf".into(),
        ]);
        let simulation = "Inst dual-runtime:armhf [1.0] (2.0 Ubuntu:noble [armhf])\n\
                          Inst dual-runtime [1.0] (2.0 Ubuntu:noble [arm64])\n\
                          Inst foreign-app [1.0] (3.0 Ubuntu:noble [arm64])\n\
                          Inst foreign-app:armhf [1.0] (3.0 Ubuntu:noble [armhf])\n";
        let archives = planned_managed_archives(simulation, &managed, Architecture::Arm64)?;
        assert_eq!(
            archives.iter().map(Request::target).collect::<Vec<_>>(),
            [
                "dual-runtime:arm64=2.0",
                "dual-runtime:armhf=2.0",
                "foreign-app:armhf=3.0"
            ]
        );
        let invalid = simulation.replace("(2.0 Ubuntu:noble [armhf])", "(2.0 Ubuntu:noble [i386])");
        assert!(planned_managed_archives(&invalid, &managed, Architecture::Arm64).is_err());
        Ok(())
    }

    #[test]
    fn checks_strong_hashes_and_distinct_safe_apt_cache_filenames() -> Result<()> {
        let sha256 = "aA".repeat(32);
        let first = format!(
            "'file:/source with spaces/first.deb' first_1%3a2.0~beta-1_all.deb 127 SHA256:{sha256}"
        );
        let second = format!(
            "'file:/source/second.deb' second_2.0_i386.deb 128 SHA512:{}",
            "cd".repeat(64)
        );
        let output = format!("{second}\n{first}\n");
        let archives = archive_downloads(&output)?;
        assert_eq!(archives[0].file_name, "second_2.0_i386.deb");
        assert!(matches!(archives[0].checksum, ArchiveChecksum::Sha512(_)));
        assert_eq!(archives[1].file_name, "first_1%3a2.0~beta-1_all.deb");
        assert_eq!(archives[1].size, 127);
        assert!(matches!(archives[1].checksum, ArchiveChecksum::Sha256(value) if value == sha256));
        for invalid in [
            first.replace("SHA256:", "MD5Sum:"),
            first.replace("127", "0"),
            first.replace("first_", "../first_"),
            first.replace("first_", "--first_"),
            format!("{first}\n{first}"),
        ] {
            assert!(archive_downloads(&invalid).is_err());
        }
        Ok(())
    }
}
