use std::collections::BTreeMap;

use crate::publisher_feed::Source;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum MozillaApp {
    Firefox,
    Thunderbird,
}

impl MozillaApp {
    pub(crate) const ALL: [Self; 2] = [Self::Firefox, Self::Thunderbird];

    pub(crate) fn for_package(package: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|app| app.package() == package)
    }

    pub(crate) const fn package(self) -> &'static str {
        match self {
            Self::Firefox => "firefox",
            Self::Thunderbird => "thunderbird",
        }
    }

    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Firefox => "Firefox",
            Self::Thunderbird => "Thunderbird",
        }
    }

    pub(crate) const fn transition_version_prefix(self) -> &'static str {
        match self {
            Self::Firefox => "1:1snap1-0ubuntu",
            Self::Thunderbird => "2:1snap1-0ubuntu",
        }
    }

    const fn suite(self) -> &'static str {
        match self {
            Self::Firefox => "mozilla",
            Self::Thunderbird => "thunderbird-deb",
        }
    }
}

/// Source details and primary fingerprints come from publisher-controlled
/// documentation and live signed Release metadata, never from the input DEB.
pub(crate) fn profile(package: &str) -> Option<(&'static str, Source)> {
    if let Some(app) = MozillaApp::for_package(package) {
        // https://support.mozilla.org/kb/install-firefox-linux
        // https://support.mozilla.org/kb/installing-thunderbird-linux
        let mut source = Source::new(
            app.package(),
            "https://packages.mozilla.org/apt",
            app.suite(),
            "main",
            "https://packages.mozilla.org/apt/repo-signing-key.gpg",
            "35BAA0B33E9EB396F59CA838C0BA5CE6DC6315A3",
        )
        .ok()?;
        if app == MozillaApp::Thunderbird {
            source.origin = Some(app.suite().to_owned());
        }
        return Some(("Mozilla", source));
    }
    let (publisher, origin, repository, component, key_url, fingerprint) = match package {
        // https://brave.com/linux/ and https://brave.com/signing-keys/
        "brave-browser" => (
            "Brave Software",
            "Brave Software",
            "https://brave-browser-apt-release.s3.brave.com",
            "main",
            "https://brave-browser-apt-release.s3.brave.com/brave-browser-archive-keyring.gpg",
            "DBF1A116C220B8C7164F98230686B78420038257",
        ),
        // https://www.google.com/linuxrepositories/
        // Google's stable suite advertises these channels as separate packages.
        "google-chrome-stable"
        | "google-chrome-beta"
        | "google-chrome-canary"
        | "google-chrome-unstable" => (
            "Google",
            "Google LLC",
            "https://dl.google.com/linux/chrome/deb",
            "main",
            "https://dl.google.com/linux/linux_signing_key.pub",
            "EB4C1BFD4F042F6DDDCCEC917721F63BD38B4796",
        ),
        // https://www.spotify.com/de-en/download/linux/
        "spotify-client" => (
            "Spotify",
            "Spotify LTD",
            "https://repository.spotify.com",
            "non-free",
            "https://download.spotify.com/debian/pubkey_5384CE82BA52C83A.asc",
            "E1096BCBFF6D418796DE78515384CE82BA52C83A",
        ),
        // Ubuntu imports use the same Microsoft identity as the native VS Code installer.
        "code" => (
            "Microsoft",
            "code stable",
            crate::vscode_feed::REPOSITORY,
            "main",
            crate::vscode_feed::KEY_URL,
            crate::vscode_feed::SIGNER,
        ),
        _ => return None,
    };
    let mut source = Source::new(
        package,
        repository,
        "stable",
        component,
        key_url,
        fingerprint,
    )
    .ok()?;
    source.origin = Some(origin.to_owned());
    Some((publisher, source))
}

pub(crate) fn mozilla_snap_transition(
    name: &str,
    version: &str,
    fields: &BTreeMap<String, String>,
) -> Option<MozillaApp> {
    let app = MozillaApp::for_package(name)?;
    (version.starts_with(app.transition_version_prefix())
        && ["pre-depends", "depends"]
            .into_iter()
            .filter_map(|field| fields.get(field))
            .flat_map(|dependencies| dependencies.split([',', '|']))
            .any(|dependency| {
                dependency.trim_start().split([' ', '\t', '(', ':']).next() == Some("snapd")
            }))
    .then_some(app)
}

#[cfg(test)]
mod tests {
    use super::{MozillaApp, mozilla_snap_transition, profile};

    #[test]
    fn catalog_keeps_channels_and_package_names_exact() {
        for package in [
            "brave-browser",
            "code",
            "google-chrome-stable",
            "google-chrome-beta",
            "google-chrome-canary",
            "google-chrome-unstable",
            "spotify-client",
        ] {
            let (_, source) = profile(package).unwrap();
            assert_eq!(source.package, package);
            assert_eq!(source.suite, "stable");
            assert_eq!(source.fingerprint.len(), 40);
        }
        assert!(profile("google-chrome").is_none());
        assert!(profile("google-chrome-repo").is_none());
        assert!(profile("brave-browser-beta").is_none());
        assert!(profile("spotify-client-unofficial").is_none());
        assert!(profile("code-insiders").is_none());
    }

    #[test]
    fn mozilla_apps_keep_separate_suites_and_exact_snap_transitions() {
        for (app, suite, version, relationship) in [
            (
                MozillaApp::Firefox,
                "mozilla",
                "1:1snap1-0ubuntu5",
                "pre-depends",
            ),
            (
                MozillaApp::Thunderbird,
                "thunderbird-deb",
                "2:1snap1-0ubuntu3",
                "depends",
            ),
        ] {
            let (publisher, source) = profile(app.package()).unwrap();
            assert_eq!(publisher, "Mozilla");
            assert_eq!(source.package, app.package());
            assert_eq!(source.suite, suite);
            assert_eq!(
                source.fingerprint,
                "35BAA0B33E9EB396F59CA838C0BA5CE6DC6315A3"
            );
            let fields = [(relationship.into(), "debconf, snapd (>= 2.54)".into())].into();
            assert_eq!(
                mozilla_snap_transition(app.package(), version, &fields),
                Some(app)
            );
            assert!(mozilla_snap_transition(app.package(), "161.0~build1", &fields).is_none());
            assert!(mozilla_snap_transition(app.package(), version, &Default::default()).is_none());
            let similar = [(relationship.into(), "snapd-helper (>= 1)".into())].into();
            assert!(mozilla_snap_transition(app.package(), version, &similar).is_none());
            let channel = format!("{}-esr", app.package());
            assert!(profile(&channel).is_none());
            assert!(mozilla_snap_transition(&channel, version, &fields).is_none());
        }
        assert!(
            mozilla_snap_transition(
                "thunderbird",
                "1:1snap1-0ubuntu3",
                &[("depends".into(), "snapd".into())].into(),
            )
            .is_none()
        );
    }
}
