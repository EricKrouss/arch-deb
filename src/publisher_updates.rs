use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(test)]
use tempfile::tempdir;
use tempfile::{NamedTempFile, tempdir_in};

use crate::local_deb::{self, Identity, PublisherInstall};
use crate::native_chatgpt;
use crate::publisher_feed::{self, PublisherFeed, Release, UpdateRefresh};
use crate::ubuntu_release::Architecture;
use crate::vscode::{Pacman, State};

pub(crate) enum UpdateCheck {
    NeedsSource,
    Current,
    Available(Update),
}

pub(crate) enum FeedDiscovery {
    Unknown,
    Unmatched,
    Verified(Box<DiscoveredFeed>),
}

#[derive(Clone)]
pub(crate) struct DiscoveredFeed {
    pub(crate) publisher: String,
    pub(crate) repository: String,
    source: PublisherFeed,
    scope: PathBuf,
    version: String,
    architecture: String,
    sha256: String,
}

impl DiscoveredFeed {
    pub(crate) fn require_match(
        &self,
        state: &State,
        identity: &Identity,
        digest: &str,
    ) -> Result<()> {
        ensure!(
            self.scope == state.directory()
                && self.source.package == identity.name
                && self.version == identity.version
                && self.architecture == identity.architecture
                && self.sha256 == digest,
            "The selected file no longer matches the verified publisher feed. Review it again."
        );
        Ok(())
    }

    pub(crate) fn remember(&self, state: &State) -> Result<()> {
        if !read_binding(state.directory(), &self.source.package)?
            .is_none_or(|binding| binding.source == self.source)
        {
            anyhow::bail!("The selected publisher source changed while installing the package.");
        }
        write_binding(
            state,
            &self.source.package,
            &Binding {
                source: self.source.clone(),
                installed_digest: Some(self.sha256.clone()),
            },
        )
    }
}

pub(crate) fn discover_feed(
    root: Option<&Path>,
    identity: &Identity,
    file_size: u64,
    hash_file: impl FnOnce() -> Result<String>,
) -> Result<FeedDiscovery> {
    validate_name(&identity.name)?;
    let native = Architecture::native()?;
    if identity.architecture != native.as_str() && identity.architecture != "all" {
        return Ok(FeedDiscovery::Unknown);
    }

    let target = Pacman::desktop(root)?;
    let (source, publisher, cache, scope, work) = {
        let state = State::open_local(target.root.as_deref())?;
        let profile = publisher_feed::publisher_profile(&identity.name);
        let (source, publisher) = match read_binding(state.directory(), &identity.name)? {
            Some(binding) => {
                let label = profile
                    .as_ref()
                    .filter(|(_, known)| *known == binding.source)
                    .map_or_else(
                        || binding.source.repository.clone(),
                        |(name, _)| (*name).to_owned(),
                    );
                (binding.source, label)
            }
            None => match profile {
                Some((name, source)) => (source, name.to_owned()),
                None => return Ok(FeedDiscovery::Unknown),
            },
        };
        let cache = cache_directory(&state, &source)?;
        let work =
            tempdir_in(state.directory()).context("Prepare publisher verification storage")?;
        (
            source,
            publisher,
            cache,
            state.directory().to_path_buf(),
            work,
        )
    };
    let candidate = match publisher_feed::resolve_architecture(
        &source,
        work.path(),
        &cache,
        Some(&identity.version),
        &identity.architecture,
        native,
    ) {
        Ok(candidate) => candidate,
        Err(error) if error.is::<publisher_feed::VersionNotListed>() => {
            return Ok(FeedDiscovery::Unmatched);
        }
        Err(error) => return Err(error),
    };
    if candidate.size != file_size
        || candidate.architecture != identity.architecture
        || candidate.sha256 != hash_file()?
    {
        return Ok(FeedDiscovery::Unmatched);
    }
    Ok(FeedDiscovery::Verified(Box::new(DiscoveredFeed {
        repository: source.repository.clone(),
        source,
        scope,
        publisher,
        version: candidate.version,
        architecture: candidate.architecture,
        sha256: candidate.sha256,
    })))
}

pub(crate) struct Update {
    pub(crate) version: String,
    pub(crate) publisher: String,
    pub(crate) links_feed: bool,
    name: String,
    from_version: String,
    route: Route,
}

enum Route {
    Debian {
        source: Box<PublisherFeed>,
        release: Box<Release>,
        from_digest: String,
    },
    NativeChatGpt(Box<native_chatgpt::Candidate>),
}

#[derive(Serialize, Deserialize)]
struct Binding {
    source: PublisherFeed,
    installed_digest: Option<String>,
}

pub(crate) struct InstalledPublisher {
    pub(crate) name: Option<&'static str>,
    pub(crate) repository: String,
}

pub(crate) fn verified_installed_publisher(
    directory: &Path,
    package: &str,
    archive_digest: impl FnOnce() -> Result<Option<String>>,
) -> Result<Option<InstalledPublisher>> {
    let Some(binding) = read_binding(directory, package)? else {
        return Ok(None);
    };
    if binding.installed_digest.is_none() || binding.installed_digest != archive_digest()? {
        return Ok(None);
    }
    binding.source.validate()?;
    let name = publisher_feed::publisher_profile(package)
        .filter(|(_, known)| *known == binding.source)
        .map(|(name, _)| name);
    Ok(Some(InstalledPublisher {
        name,
        repository: binding.source.repository,
    }))
}

pub(crate) fn configure_feed(
    root: Option<&Path>,
    name: &str,
    source: PublisherFeed,
) -> Result<String> {
    validate_name(name)?;
    ensure!(
        name == source.package,
        "The feed was requested for a different package."
    );
    let target = Pacman::desktop(root)?;
    let root = target.root.as_deref();
    let state = State::open_local(root)?;
    let installed = installed_deb(root, name)?;
    let digest = local_deb::installed_digest(root, name)?
        .context("The installed package has no recorded Debian checksum. Install it from a verified download first.")?;
    let work = tempdir_in(state.directory()).context("Prepare publisher verification storage")?;
    let cache = cache_directory(&state, &source)?;
    let verified = authenticate_installed(&source, &installed, &digest, work.path(), &cache)?;
    if !verified {
        let newest = publisher_feed::resolve_native_latest(
            &source,
            work.path(),
            &cache,
            Architecture::native()?,
        )?;
        ensure!(
            local_deb::debian_cmp(&newest.version, &installed.version) == Ordering::Greater,
            "The publisher index no longer lists your installed version and has no newer package to link."
        );
    }
    write_binding(
        &state,
        name,
        &Binding {
            source,
            installed_digest: verified.then_some(digest),
        },
    )?;
    Ok("Publisher feed verified and saved.".into())
}

pub(crate) fn configured_feed(root: Option<&Path>, name: &str) -> Result<Option<PublisherFeed>> {
    validate_name(name)?;
    ensure!(
        name != native_chatgpt::NAME,
        "This app uses its signed Arch repository."
    );
    let target = Pacman::desktop(root)?;
    let root = target.root.as_deref();
    let state = State::open_local(root)?;
    installed_deb(root, name)?;
    if let Some(binding) = read_binding(state.directory(), name)? {
        binding.source.validate()?;
        Ok(Some(binding.source))
    } else {
        Ok(publisher_feed::builtin(name))
    }
}

pub(crate) fn check_update(root: Option<&Path>, name: &str) -> Result<UpdateCheck> {
    check_update_with_refresh(root, name, &mut UpdateRefresh::default())
}

pub(crate) fn check_update_with_refresh(
    root: Option<&Path>,
    name: &str,
    refresh: &mut UpdateRefresh,
) -> Result<UpdateCheck> {
    if name == native_chatgpt::NAME {
        let target = Pacman::desktop(root)?;
        let current = native_chatgpt::installed(&target)?.context(
            "The ChatGPT installation from the OpenAI Arch repository is no longer available.",
        )?;
        return Ok(match native_chatgpt::check(&current.version)? {
            Some(release) => UpdateCheck::Available(Update {
                version: release.version.clone(),
                publisher: "OpenAI's signed Arch repository".into(),
                links_feed: false,
                name: name.into(),
                from_version: current.version,
                route: Route::NativeChatGpt(Box::new(release)),
            }),
            None => UpdateCheck::Current,
        });
    }
    validate_name(name)?;
    let target = Pacman::desktop(root)?;
    let root = target.root.as_deref();
    let state = State::open_local(root)?;
    let current = installed_deb(root, name)?;
    let binding = read_binding(state.directory(), name)?;
    let source = match binding
        .as_ref()
        .map(|binding| binding.source.clone())
        .or_else(|| publisher_feed::builtin(name))
    {
        Some(source) => source,
        None => return Ok(UpdateCheck::NeedsSource),
    };
    let from_digest = local_deb::installed_digest(root, name)?
        .context("The installed package has no recorded Debian checksum. Install it from a verified download first.")?;
    let work = tempdir_in(state.directory()).context("Prepare publisher verification storage")?;
    let previously_verified = binding
        .as_ref()
        .and_then(|binding| binding.installed_digest.as_ref())
        == Some(&from_digest);
    let (signed_current, release) = refresh.resolve_native(
        &source,
        work.path(),
        &state.directory().join("publisher-cache"),
        (!previously_verified).then_some((&current.version, &current.architecture)),
        Architecture::native()?,
    )?;
    let verified = if previously_verified {
        true
    } else {
        let signed =
            if release.version == current.version && release.architecture == current.architecture {
                Some(&release)
            } else {
                signed_current.as_ref()
            };
        if let Some(signed) = signed {
            require_installed_digest(signed, &from_digest)?;
        }
        let verified = signed.is_some();
        write_binding(
            &state,
            name,
            &Binding {
                source: source.clone(),
                installed_digest: verified.then(|| from_digest.clone()),
            },
        )?;
        verified
    };
    if local_deb::debian_cmp(&release.version, &current.version) != Ordering::Greater {
        return Ok(UpdateCheck::Current);
    }
    let publisher = publisher_feed::publisher_profile(name)
        .filter(|(_, known)| *known == source)
        .map_or_else(
            || source.repository.clone(),
            |(publisher, _)| format!("{publisher}'s signed Debian repository"),
        );
    Ok(UpdateCheck::Available(Update {
        version: release.version.clone(),
        publisher,
        links_feed: !verified,
        name: name.into(),
        from_version: current.version,
        route: Route::Debian {
            source: Box::new(source),
            release: Box::new(release),
            from_digest,
        },
    }))
}

pub(crate) fn apply_update(
    root: Option<&Path>,
    update: &Update,
    progress: impl Fn(&str),
) -> Result<String> {
    let (source, release, from_digest) = match &update.route {
        Route::Debian {
            source,
            release,
            from_digest,
        } => (source, release, from_digest),
        Route::NativeChatGpt(release) => {
            return native_chatgpt::apply(root, &update.from_version, release, progress);
        }
    };
    let target = Pacman::desktop(root)?;
    let root = target.root.as_deref();
    let work = {
        let state = State::open_local(root)?;
        ensure!(
            read_binding(state.directory(), &update.name)?.is_some_and(|binding| {
                &binding.source == source.as_ref()
                    && binding.installed_digest.as_ref()
                        == (!update.links_feed).then_some(from_digest)
            }),
            "This publisher feed has changed. Check for updates again."
        );
        tempdir_in(state.directory())
            .context("Prepare the approved publisher download directory")?
    };
    progress("Downloading the approved package from its publisher.");
    let archive = publisher_feed::download(source, release, work.path())?;
    let message = local_deb::install_publisher(
        root,
        &archive,
        PublisherInstall {
            name: &update.name,
            from_version: &update.from_version,
            from_sha256: from_digest,
            version: &release.version,
            architecture: &release.architecture,
            sha256: &release.sha256,
        },
        progress,
    )?;
    let state = State::open_local(root)?;
    if read_binding(state.directory(), &update.name)?.is_some_and(|binding| {
        &binding.source == source.as_ref()
            && binding.installed_digest.as_ref() == (!update.links_feed).then_some(from_digest)
    }) {
        write_binding(
            &state,
            &update.name,
            &Binding {
                source: source.as_ref().clone(),
                installed_digest: Some(release.sha256.clone()),
            },
        )?;
    }
    Ok(message)
}

fn authenticate_installed(
    source: &PublisherFeed,
    installed: &Identity,
    digest: &str,
    work: &Path,
    cache: &Path,
) -> Result<bool> {
    let signed = match publisher_feed::resolve_architecture(
        source,
        work,
        cache,
        Some(&installed.version),
        &installed.architecture,
        Architecture::native()?,
    )
    .with_context(|| {
        format!(
            "Verify installed {} {} in the signed index",
            installed.title, installed.version
        )
    }) {
        Ok(signed) => signed,
        Err(error) if error.is::<publisher_feed::VersionNotListed>() => return Ok(false),
        Err(error) => return Err(error),
    };
    require_installed_digest(&signed, digest)?;
    Ok(true)
}

fn require_installed_digest(signed: &Release, digest: &str) -> Result<()> {
    ensure!(
        signed.sha256 == digest,
        "The installed file does not match the publisher's signed package index."
    );
    Ok(())
}

fn installed_deb(root: Option<&Path>, name: &str) -> Result<Identity> {
    local_deb::installed(root)?
        .into_iter()
        .find(|package| package.name == name)
        .context("This Arch DEB package is no longer installed.")
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (2..=100).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || b"+.-".contains(&byte)),
        "Invalid package name."
    );
    Ok(())
}

fn cache_directory(state: &State, source: &PublisherFeed) -> Result<PathBuf> {
    let key = Sha256::digest(serde_json::to_vec(source)?);
    Ok(state
        .directory()
        .join("publisher-cache")
        .join(format!("{key:x}")))
}

fn read_binding(directory: &Path, name: &str) -> Result<Option<Binding>> {
    let path = directory.join(format!("publisher-{name}.json"));
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let binding: Binding = serde_json::from_reader(file.take(16_385))
        .with_context(|| format!("read {}", path.display()))?;
    ensure!(
        binding.source.package == name,
        "The saved publisher feed belongs to a different package."
    );
    Ok(Some(binding))
}

fn write_binding(state: &State, name: &str, binding: &Binding) -> Result<()> {
    let mut file = NamedTempFile::new_in(state.directory())?;
    serde_json::to_writer(&mut file, binding)?;
    file.as_file().sync_all()?;
    file.persist(state.directory().join(format!("publisher-{name}.json")))?;
    fs::File::open(state.directory())?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_publisher_needs_the_matching_verified_archive_digest() -> Result<()> {
        let directory = tempdir()?;
        let name = "brave-browser";
        let digest = "a".repeat(64);
        let path = directory.path().join(format!("publisher-{name}.json"));
        let mut binding = Binding {
            source: publisher_feed::builtin(name).unwrap(),
            installed_digest: Some(digest.clone()),
        };
        assert!(
            verified_installed_publisher(directory.path(), name, || {
                panic!("an absent binding should not read the archive digest")
            })?
            .is_none()
        );
        fs::write(&path, serde_json::to_vec(&binding)?)?;

        let publisher =
            verified_installed_publisher(directory.path(), name, || Ok(Some(digest.clone())))?
                .unwrap();
        assert_eq!(publisher.name, Some("Brave Software"));
        assert_eq!(publisher.repository, binding.source.repository);
        assert!(verified_installed_publisher(directory.path(), name, || Ok(None))?.is_none());
        assert!(
            verified_installed_publisher(directory.path(), name, || Ok(Some("b".repeat(64))))?
                .is_none()
        );

        binding.installed_digest = None;
        fs::write(&path, serde_json::to_vec(&binding)?)?;
        assert!(
            verified_installed_publisher(directory.path(), name, || {
                panic!("a feed without an authenticated installed archive cannot mark it verified")
            })?
            .is_none()
        );

        fs::write(&path, b"invalid binding")?;
        assert!(verified_installed_publisher(directory.path(), name, || Ok(Some(digest))).is_err());
        Ok(())
    }

    #[test]
    fn a_matching_custom_feed_does_not_get_the_catalog_publisher_name() -> Result<()> {
        let directory = tempdir()?;
        let name = "brave-browser";
        let digest = "a".repeat(64);
        let source = PublisherFeed::new(
            name,
            "https://example.com/debian",
            "stable",
            "main",
            "https://example.com/pubkey.gpg",
            &"A".repeat(40),
        )?;
        let binding = Binding {
            source,
            installed_digest: Some(digest.clone()),
        };
        fs::write(
            directory.path().join(format!("publisher-{name}.json")),
            serde_json::to_vec(&binding)?,
        )?;
        let publisher =
            verified_installed_publisher(directory.path(), name, || Ok(Some(digest)))?.unwrap();
        assert_eq!(publisher.name, None);
        assert_eq!(publisher.repository, "https://example.com/debian");
        Ok(())
    }
}
