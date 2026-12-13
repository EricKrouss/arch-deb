use std::fmt;
use std::str::FromStr;

use anyhow::{Error, Result, bail};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) enum Release {
    Jammy,
    #[default]
    Noble,
    Resolute,
}

impl Release {
    pub(crate) const ALL: [Self; 3] = [Self::Jammy, Self::Noble, Self::Resolute];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Jammy => "22.04",
            Self::Noble => "24.04",
            Self::Resolute => "26.04",
        }
    }

    pub(crate) const fn codename(self) -> &'static str {
        match self {
            Self::Jammy => "jammy",
            Self::Noble => "noble",
            Self::Resolute => "resolute",
        }
    }

    // Keep older signed images from replacing the baseline for a new environment.
    pub(crate) const fn earliest_image_point(self) -> u32 {
        match self {
            Self::Jammy | Self::Noble => 5,
            Self::Resolute => 1,
        }
    }
}

impl FromStr for Release {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "22.04" => Ok(Self::Jammy),
            "24.04" => Ok(Self::Noble),
            "26.04" => Ok(Self::Resolute),
            _ => bail!("Unsupported Ubuntu release {value:?}. Choose 22.04, 24.04, or 26.04 LTS."),
        }
    }
}

impl fmt::Display for Release {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Ubuntu {} LTS", self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReleaseHint {
    Unspecified,
    Suggested(Release),
    Conflicting,
}

impl ReleaseHint {
    pub(crate) fn from_versions<'a>(versions: impl IntoIterator<Item = &'a str>) -> Self {
        let mut suggested = None;
        let mut all_stamped = true;
        for version in versions {
            if let Some(release) = version_release(version) {
                if suggested
                    .replace(release)
                    .is_some_and(|previous| previous != release)
                {
                    return Self::Conflicting;
                }
            } else {
                all_stamped = false;
            }
        }
        match suggested {
            Some(release) if all_stamped => Self::Suggested(release),
            _ => Self::Unspecified,
        }
    }
}

fn version_release(version: &str) -> Option<Release> {
    let version = version
        .split_once(':')
        .map_or(version, |(_, version)| version);
    let revision = version
        .rsplit_once('-')
        .map_or(version, |(_, revision)| revision);

    // Some publishers write the Ubuntu version and its codename together.
    if let Some((build, target)) = revision.split_once("~ubuntu.")
        && decimal(build)
    {
        let (number, codename) = target.split_once('~')?;
        let release: Release = number.parse().ok()?;
        return (release.codename() == codename).then_some(release);
    }

    // Ubuntu's scheme includes +ubuntuYY.MM.N almost-native packages and
    // ubuntuX.YY.MM.N stable updates. A backport can use ~ before the release.
    if let Some((upstream, stamp)) = revision.rsplit_once("+ubuntu")
        && !upstream.is_empty()
    {
        return release_suffix(stamp, false);
    }
    let (base, stamp) = revision.rsplit_once("ubuntu")?;
    if !base.ends_with(|character: char| character.is_ascii_digit() || character == '~') {
        return None;
    }
    let (delta, target) = stamp.split_once(['.', '~'])?;
    if !decimal(delta) {
        return None;
    }
    release_suffix(target, true)
}

fn release_suffix(stamp: &str, require_update: bool) -> Option<Release> {
    Release::ALL.into_iter().find(|release| {
        let Some(suffix) = stamp.strip_prefix(release.as_str()) else {
            return false;
        };
        (!require_update && suffix.is_empty()) || suffix.strip_prefix('.').is_some_and(decimal)
    })
}

fn decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Architecture {
    Amd64,
    Arm64,
}

impl Architecture {
    pub(crate) fn native() -> Result<Self> {
        match std::env::consts::ARCH {
            "x86_64" => Ok(Self::Amd64),
            "aarch64" => Ok(Self::Arm64),
            architecture => bail!("No Ubuntu Base environment is available for {architecture}."),
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Amd64 => "amd64",
            Self::Arm64 => "arm64",
        }
    }

    pub(crate) const fn compat_architecture(self) -> &'static str {
        match self {
            Self::Amd64 => "i386",
            Self::Arm64 => "armhf",
        }
    }

    pub(crate) fn alternate_main_architecture(self, architecture: &str) -> Option<&'static str> {
        if architecture == "all" {
            Some(self.as_str())
        } else if architecture == self.as_str() {
            Some("all")
        } else {
            None
        }
    }

    pub(crate) fn can_run_compat(self) -> bool {
        if self == Self::Amd64 {
            return true;
        }
        static AARCH32: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AARCH32.get_or_init(|| {
            Self::native().ok() == Some(Self::Arm64)
                // ARM64 Linux rejects PER_LINUX32 if 32-bit EL0 is unavailable.
                && std::process::Command::new("/usr/bin/setarch")
                    .args(["linux32", "/usr/bin/true"])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
        })
    }
}

pub(crate) fn is_secondary_architecture(architecture: &str) -> bool {
    matches!(architecture, "i386" | "armhf")
}

pub(crate) fn is_supported_package_architecture(architecture: &str) -> bool {
    matches!(architecture, "all" | "amd64" | "arm64") || is_secondary_architecture(architecture)
}

impl FromStr for Architecture {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "amd64" => Ok(Self::Amd64),
            "arm64" => Ok(Self::Arm64),
            _ => bail!("Unsupported Ubuntu Base architecture {value:?}."),
        }
    }
}

impl fmt::Display for Architecture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_supported_lts_releases() {
        for release in Release::ALL {
            assert_eq!(release.as_str().parse::<Release>().unwrap(), release);
        }
        assert_eq!(Release::default(), Release::Noble);
        assert!("24.04.5".parse::<Release>().is_err());
        assert!("25.10".parse::<Release>().is_err());
    }

    #[test]
    fn recognizes_explicit_ubuntu_release_versions() {
        for (version, release) in [
            ("3.2.2-1ubuntu0.26.04.1", Release::Resolute),
            ("1:2.10.36-3ubuntu0.24.04.1", Release::Noble),
            ("3.1-1ubuntu2~22.04.1", Release::Jammy),
            ("3.1-2~ubuntu0.22.04.1", Release::Jammy),
            ("3.1~ubuntu0.22.04.1", Release::Jammy),
            ("2.66+ubuntu24.04.1", Release::Noble),
            ("2.66+ubuntu24.04", Release::Noble),
            ("5:29.10.1-1~ubuntu.24.04~noble", Release::Noble),
        ] {
            assert_eq!(version_release(version), Some(release), "{version}");
        }
        for version in [
            "3.2.2-1",
            "3.2.2-1ubuntu2.1",
            "3.2.2-1ubuntu0.26.04",
            "3.2.2-1ubuntu0.26.04.1.rpm",
            "3.2.2-1ubuntu0.26.04.1.2",
            "3.2.2-1ubuntu0.26.04a.1",
            "3.2.2-1ubuntu0.25.04.1",
            "3.2.2ubuntu0.26.04.1-1",
            "3.2.2-1notubuntu0.26.04.1",
            "3.2.2-1~ubuntu.26.04~noble",
            "3.2.2-1~ubuntu.26.04~resoluteextra",
        ] {
            assert_eq!(version_release(version), None, "{version}");
        }
    }

    #[test]
    fn package_batch_needs_unanimous_release_versions_for_a_suggestion() {
        let resolute = "1.4.43+dfsg-0ubuntu0.26.04.1";
        let noble = "2.10.36-3ubuntu0.24.04.1";
        assert_eq!(ReleaseHint::from_versions([]), ReleaseHint::Unspecified);
        assert_eq!(
            ReleaseHint::from_versions([resolute, resolute]),
            ReleaseHint::Suggested(Release::Resolute)
        );
        assert_eq!(
            ReleaseHint::from_versions([resolute, "1.4.43-1"]),
            ReleaseHint::Unspecified
        );
        assert_eq!(
            ReleaseHint::from_versions([resolute, "1.4.43-1", noble]),
            ReleaseHint::Conflicting
        );
    }

    #[test]
    fn accepts_only_supported_base_architectures() {
        for architecture in [Architecture::Amd64, Architecture::Arm64] {
            assert_eq!(
                architecture.as_str().parse::<Architecture>().unwrap(),
                architecture
            );
        }
        assert!("i386".parse::<Architecture>().is_err());
        assert!("armhf".parse::<Architecture>().is_err());
        assert!("all".parse::<Architecture>().is_err());
        assert!("amd64/../../".parse::<Architecture>().is_err());
    }
}
