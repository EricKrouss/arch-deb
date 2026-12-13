use anyhow::{Result, ensure};

use crate::deb::Deb;

pub(crate) struct Profile {
    pub(crate) title: &'static str,
    pub(crate) existing_package: &'static str,
    pub(crate) controls: &'static [(&'static str, &'static str)],
    pub(crate) pre_depends: Option<&'static str>,
    pub(crate) provides: Option<&'static str>,
    pub(crate) debian_dependencies: &'static [&'static str],
    pub(crate) native_dependencies: &'static [&'static str],
    pub(crate) layout: VendorLayout,
}

pub(crate) struct VendorLayout {
    pub(crate) program_root: &'static str,
    pub(crate) commands: &'static [&'static str],
    pub(crate) command_links: &'static [(&'static str, &'static str)],
    pub(crate) asset_names: &'static [&'static str],
    pub(crate) files: &'static [&'static str],
    pub(crate) omitted: &'static [&'static str],
    pub(crate) unprivileged_helper: Option<&'static str>,
    pub(crate) required_files: &'static [&'static str],
    pub(crate) asset_copies: &'static [(&'static str, &'static str)],
    pub(crate) desktop_entry: &'static str,
}

impl Profile {
    pub(crate) fn validate_control(&self, package: &Deb) -> Result<()> {
        ensure!(
            package.architecture == "amd64",
            "This publisher profile requires an amd64 package."
        );
        ensure!(
            package.maintainer_files.len() == self.controls.len()
                && self.controls.iter().all(|(name, digest)| package
                    .maintainer_files
                    .get(*name)
                    .is_some_and(|actual| actual == digest)),
            "{} changed its Debian setup files. Its Arch compatibility profile needs review.",
            package.name
        );
        Ok(())
    }
}

pub(crate) fn get(name: &str) -> Option<&'static Profile> {
    crate::browser_profiles::profile(name).or_else(|| crate::spotify_profile::profile(name))
}
