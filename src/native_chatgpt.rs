use std::cmp::Ordering;
use std::fs::{DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use tempfile::tempdir_in;

use crate::desktop_install::user_directory;
use crate::local_deb::Identity;
use crate::publisher_feed::{self, fetch_https, verify_detached};
use crate::vscode::{Pacman, State};

pub(crate) const NAME: &str = "chatgpt-bin";
const REPO: &str = "openai-chatgpt";
const SERVER: &str = "https://persistent.oaistatic.com/codex-app-prod/linux/arch/x86_64";
const MAX_DB: u64 = 1024 * 1024;
const MAX_PKG: u64 = 768 * 1024 * 1024;

pub(crate) struct Candidate {
    pub(crate) version: String,
    filename: String,
    size: u64,
    digest: String,
    dependencies: Vec<String>,
}

pub(crate) fn installed(pacman: &Pacman) -> Result<Option<Identity>> {
    let output = pacman
        .command(Command::new("/usr/bin/pacman"))
        .env("LC_ALL", "C")
        .args(["-Q", "--", NAME])
        .output()
        .context("read installed ChatGPT package")?;
    if output.status.code() == Some(1)
        && String::from_utf8_lossy(&output.stderr).contains("package 'chatgpt-bin' was not found")
    {
        return Ok(None);
    }
    ensure!(
        output.status.success(),
        "pacman could not read the installed ChatGPT version"
    );
    let version = std::str::from_utf8(&output.stdout)?
        .trim()
        .strip_prefix("chatgpt-bin ")
        .filter(|value| valid_version(value))
        .context("unexpected installed ChatGPT package version")?;

    // Offer this route when Arch is already configured with the official repo.
    // Both downloads are still independently checked against the pinned key.
    let mut config = Command::new("/usr/bin/pacman-conf");
    if let Some(root) = &pacman.root {
        config
            .arg("--root")
            .arg(root)
            .arg("--config")
            .arg(root.join("etc/pacman.conf"));
    }
    let server = config.args(["--repo", REPO, "Server"]).output()?;
    if !server.status.success()
        || !String::from_utf8_lossy(&server.stdout)
            .lines()
            .any(|url| url.trim_end_matches('/') == SERVER)
    {
        return Ok(None);
    }
    Ok(Some(Identity {
        name: NAME.into(),
        title: "ChatGPT".into(),
        version: version.to_owned(),
        architecture: "x86_64".into(),
        publisher: Some("OpenAI · native Arch repository".into()),
    }))
}

pub(crate) fn check(current: &str) -> Result<Option<Candidate>> {
    let cache = user_directory("XDG_CACHE_HOME", ".cache")?.join("arch-deb/native-chatgpt");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cache)?;
    let work = tempdir_in(&cache).context("Prepare ChatGPT’s signed repository check")?;
    let db = work.path().join("openai-chatgpt.db");
    let signature = work.path().join("openai-chatgpt.db.sig");
    std::thread::scope(|scope| {
        let database = scope.spawn(|| fetch_https(&format!("{SERVER}/{REPO}.db"), &db, MAX_DB));
        let signature = fetch_https(&format!("{SERVER}/{REPO}.db.sig"), &signature, 16_384);
        database
            .join()
            .map_err(|_| anyhow::anyhow!("publisher index download stopped"))??;
        signature
    })?;
    let source = publisher_feed::builtin("chatgpt").context("missing OpenAI signing profile")?;
    verify_detached(work.path(), &source, &signature, &db)
        .context("verify OpenAI's Arch repository signature")?;
    let candidate = parse_database(&db)?;
    Ok((compare(&candidate.version, current)? == Ordering::Greater).then_some(candidate))
}

pub(crate) fn apply(
    root: Option<&Path>,
    previous_version: &str,
    candidate: &Candidate,
    progress: impl Fn(&str),
) -> Result<String> {
    let pacman = Pacman::desktop(root)?;
    let state = State::open_local(pacman.root.as_deref())?;
    let current =
        installed(&pacman)?.context("The OpenAI Arch installation is no longer available.")?;
    ensure!(
        current.version == previous_version,
        "The installed ChatGPT version changed. Check for updates again."
    );
    ensure!(
        compare(&candidate.version, &current.version)? == Ordering::Greater,
        "The publisher package would not update ChatGPT."
    );
    if !candidate.dependencies.is_empty() {
        let deps = pacman
            .command(Command::new("/usr/bin/pacman"))
            .args(["-T", "--"])
            .args(&candidate.dependencies)
            .output()?;
        ensure!(
            deps.status.success(),
            "The new ChatGPT package needs updated system dependencies. Update Arch first.\n{}",
            String::from_utf8_lossy(&deps.stdout).trim()
        );
    }
    let work =
        tempdir_in(state.directory()).context("Prepare the approved ChatGPT download directory")?;
    let archive = work.path().join(&candidate.filename);
    let signature = work.path().join(format!("{}.sig", candidate.filename));
    progress("Downloading and verifying OpenAI's signed Arch package.");
    fetch_https(
        &format!("{SERVER}/{}.sig", candidate.filename),
        &signature,
        16_384,
    )?;
    fetch_https(
        &format!("{SERVER}/{}", candidate.filename),
        &archive,
        candidate.size,
    )?;
    let mut file = File::open(&archive)?;
    ensure!(
        file.metadata()?.len() == candidate.size,
        "The downloaded ChatGPT package has the wrong size."
    );
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest)?;
    ensure!(
        format!("{:x}", digest.finalize()) == candidate.digest,
        "The ChatGPT package does not match the approved publisher index."
    );
    let source = publisher_feed::builtin("chatgpt").context("missing OpenAI signing profile")?;
    verify_detached(work.path(), &source, &signature, &archive)
        .context("verify OpenAI's Arch package signature")?;
    ensure!(
        installed(&pacman)?.is_some_and(|value| value.version == previous_version),
        "The installed ChatGPT version changed during the download."
    );
    progress("Waiting for administrator approval and pacman.");
    pacman.mutate_desktop(&["-U".as_ref(), "--".as_ref(), archive.as_os_str()])?;
    ensure!(
        installed(&pacman)?.is_some_and(|value| value.version == candidate.version),
        "Pacman did not install the approved ChatGPT version."
    );
    Ok(format!("ChatGPT {} is installed.", candidate.version))
}

fn parse_database(database: &Path) -> Result<Candidate> {
    let decoder = MultiGzDecoder::new(File::open(database)?).take(MAX_DB + 1);
    let mut archive = tar::Archive::new(decoder);
    let mut latest = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file()
            || !entry.path_bytes().starts_with(b"chatgpt-bin-")
            || !entry.path_bytes().ends_with(b"/desc")
        {
            continue;
        }
        ensure!(entry.size() <= 32_768, "oversized OpenAI Arch index record");
        let mut text = String::new();
        entry.read_to_string(&mut text)?;
        let field = |needle: &str| {
            text.split("\n\n").find_map(|section| {
                let (key, value) = section.split_once('\n')?;
                (key == needle).then_some(value.trim_end())
            })
        };
        ensure!(
            field("%NAME%") == Some(NAME) && field("%ARCH%") == Some("x86_64"),
            "unexpected identity in the OpenAI Arch index"
        );
        let version = field("%VERSION%")
            .filter(|value| valid_version(value))
            .context("invalid ChatGPT Arch version")?;
        let filename = format!("{NAME}-{version}-x86_64.pkg.tar.zst");
        ensure!(
            field("%FILENAME%") == Some(filename.as_str()),
            "unexpected ChatGPT Arch filename"
        );
        let size = field("%CSIZE%")
            .context("missing ChatGPT Arch package size")?
            .parse::<u64>()?;
        ensure!(
            (1..=MAX_PKG).contains(&size),
            "ChatGPT Arch package exceeds the download limit"
        );
        let digest = field("%SHA256SUM%")
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .context("missing ChatGPT Arch package SHA-256")?
            .to_ascii_lowercase();
        let dependencies = field("%DEPENDS%")
            .into_iter()
            .flat_map(str::lines)
            .map(str::to_owned)
            .collect();
        ensure!(
            latest.is_none(),
            "unexpected multiple ChatGPT packages in the OpenAI Arch index"
        );
        latest = Some(Candidate {
            version: version.into(),
            filename,
            size,
            digest,
            dependencies,
        });
    }
    latest.context("OpenAI's Arch index did not contain ChatGPT")
}

fn compare(left: &str, right: &str) -> Result<Ordering> {
    let result = Command::new("/usr/bin/vercmp")
        .args([left, right])
        .output()?;
    ensure!(
        result.status.success(),
        "could not compare ChatGPT Arch versions"
    );
    match std::str::from_utf8(&result.stdout)?.trim() {
        "-1" => Ok(Ordering::Less),
        "0" => Ok(Ordering::Equal),
        "1" => Ok(Ordering::Greater),
        _ => bail!("unexpected vercmp result"),
    }
}

fn valid_version(value: &str) -> bool {
    let Some((upstream, release)) = value.split_once('-') else {
        return false;
    };
    value.len() <= 64
        && upstream
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && !release.is_empty()
        && release
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
}
