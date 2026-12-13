use std::cmp::Ordering;

use anyhow::{Context, Result, ensure};
use tempfile::tempdir_in;

use super::{
    Architecture, Configuration, Guest, Package, PackageTransaction, Release, State, apt_archives,
    apt_command, companions, mozilla_source, protect_installed_mozilla,
    require_configuration_clear, require_installed, supported_package_architecture, tracked,
    valid_package_name,
};
use crate::deb::validate_version;
use crate::local_deb::debian_cmp;
use crate::publisher_catalog::MozillaApp;
use crate::ubuntu_apt_plan::{self, ConfirmRemovals, Removal, RemovalCancelled};
use crate::ubuntu_publisher;

const UPDATE_OPTIONS: [&str; 11] = [
    "--only-upgrade",
    "-o",
    "APT::Ignore-Hold=false",
    "-o",
    "APT::Get::allow-change-held-packages=false",
    "-o",
    "APT::Get::allow-downgrades=false",
    "-o",
    "APT::Get::allow-remove-essential=false",
    "-o",
    "APT::Get::force-yes=false",
];

pub(crate) fn check_apt_update(
    package: &Package,
    progress: impl Fn(&str),
) -> Result<Option<String>> {
    let (state, guest) = open_target(package, &progress)?;
    let native = Architecture::native()?;
    let protected_mozilla = protect_installed_mozilla(&state, &guest)?;
    let held = refresh_and_holds(&guest, &progress)?;
    checked_candidate(
        &guest,
        package,
        native,
        &held,
        None,
        &protected_mozilla,
        &progress,
    )
}

/// The outer result covers the shared environment and refresh. Per-app results
/// follow the input order, with held apps reporting no eligible candidate.
pub(crate) fn check_apt_updates(
    release: Release,
    packages: &[&Package],
    progress: impl Fn(&str),
) -> Result<Vec<Result<Option<String>>>> {
    if packages.is_empty() {
        return Ok(Vec::new());
    }
    let native = Architecture::native()?;
    let state = State::open_ubuntu(release)?;
    let managed = tracked(&state)?;
    let guest = Guest::open(&state, release, false, &progress)?
        .context("The Ubuntu environment is unavailable.")?;
    let installed = guest.packages()?;
    let eligible: Vec<_> = packages
        .iter()
        .map(|package| {
            ensure!(
                package.release == release,
                "This package belongs to another Ubuntu environment."
            );
            validate_identity(package, native)?;
            ensure!(
                managed.contains(&package.tracking_key()),
                "This package is not managed by Arch DEB in Ubuntu."
            );
            ensure!(
                installed
                    .iter()
                    .any(|current| current.matches_payload(package)),
                "{} changed after it was selected. Refresh the installed packages.",
                package.name
            );
            require_unlinked(&state, package)
        })
        .collect();
    if eligible.iter().all(Result::is_err) {
        return Ok(eligible
            .into_iter()
            .map(|item| item.map(|()| None))
            .collect());
    }

    let protected_mozilla = protect_installed_mozilla(&state, &guest)?;
    let held = refresh_and_holds(&guest, &progress)?;
    Ok(packages
        .iter()
        .zip(eligible)
        .map(|(package, eligible)| {
            eligible?;
            checked_candidate(
                &guest,
                package,
                native,
                &held,
                Some(&installed),
                &protected_mozilla,
                &progress,
            )
        })
        .collect())
}

fn checked_candidate(
    guest: &Guest,
    package: &Package,
    native: Architecture,
    held: &str,
    installed: Option<&[Package]>,
    protected_mozilla: &[MozillaApp],
    progress: &impl Fn(&str),
) -> Result<Option<String>> {
    let Some(version) = candidate(guest, package, native, held)? else {
        return Ok(None);
    };
    let target = format!("{}={version}", package.selector());
    preview(
        guest,
        package,
        &version,
        &target,
        installed,
        protected_mozilla,
        progress,
    )?;
    Ok(Some(version))
}

pub(crate) fn apply_apt_update(
    package: &Package,
    approved_version: &str,
    configuration: Configuration,
    confirm_removals: Option<ConfirmRemovals<'_>>,
    progress: impl Fn(&str),
) -> Result<String> {
    validate_version(approved_version).context("Invalid approved Ubuntu package version.")?;
    ensure!(
        debian_cmp(approved_version, &package.version) == Ordering::Greater,
        "The approved Ubuntu package version is no longer newer than the installed version."
    );
    let (state, mut guest) = open_target(package, &progress)?;
    require_configuration_clear(&state)?;
    let native = Architecture::native()?;
    let protected_mozilla = protect_installed_mozilla(&state, &guest)?;
    let held = refresh_and_holds(&guest, &progress)?;
    ensure!(
        candidate(&guest, package, native, &held)?.as_deref() == Some(approved_version),
        "The Ubuntu APT update changed after it was reviewed. Check for updates again."
    );
    let target = format!("{}={approved_version}", package.selector());
    let plan = preview(
        &guest,
        package,
        approved_version,
        &target,
        None,
        &protected_mozilla,
        &progress,
    )?;
    let removals = &plan.removals;
    if !removals.is_empty() {
        let confirm = confirm_removals.context("APT needs approval to remove Ubuntu packages.")?;
        if !confirm(removals) {
            return Err(RemovalCancelled.into());
        }
    }
    let managed = tracked(&state)?;
    let requests = apt_archives::planned_managed_archives(&plan.simulation, &managed, native)?;
    ensure!(
        requests.iter().any(|request| request.name == package.name
            && request.architecture == plan.architecture
            && request.version == approved_version),
        "APT did not include the exact approved Ubuntu app archive."
    );

    let work = tempdir_in(state.directory())?;
    let staging = guest.package_staging_directory()?;
    let result = (|| {
        let protection = guest.removal_options(removals, Some((work.path(), &staging)))?;
        progress(
            "Downloading the exact app update and any managed dependencies from Ubuntu’s signed APT sources.",
        );
        let staged = apt_archives::stage(&guest, (work.path(), &staging), &requests)?;
        let guard = companions::stage_managed_update_archive_guard(
            &guest,
            (work.path(), &staging),
            &staged.archives,
            &managed,
        )?;
        staged.retain(&state)?;
        let witness = format!("{staging}/environment-archives-approved");
        progress(&format!(
            "Updating {} from Ubuntu’s APT sources.",
            package.name
        ));
        guest.package_transaction(
            &state,
            configuration,
            PackageTransaction {
                removals,
                archives: &staged.archives,
                publishers: &[],
                staging: Some(&staging),
                archive_witness: Some(&witness),
            },
            protection
                .iter()
                .chain(&guard)
                .map(String::as_str)
                .chain(UPDATE_OPTIONS)
                .chain(staged.options())
                .chain(["install", "--", target.as_str()]),
            &progress,
        )?;
        let installed = guest.packages()?;
        for archive in &staged.archives {
            ensure!(
                installed.iter().any(|entry| archive.matches(entry)),
                "Ubuntu did not configure {} {} ({}).",
                archive.name,
                archive.version,
                archive.architecture,
            );
        }
        ubuntu_publisher::forget_identity(&state, &package.name, &package.architecture)
            .context("The app was updated. Clearing the previous archive record failed.")
    })();
    let cleanup = guest.clean_configuration_staging(&state, &staging);
    result?;
    cleanup.context("The app was updated. Cleaning up Ubuntu’s staging files failed.")?;
    let mut message = format!(
        "Updated {} to {} in {}.",
        package.name, approved_version, package.release
    );
    if requests.iter().any(|archive| archive.name == "code") {
        super::vscode_source::repair_after_transaction(&guest, &mut message);
    }
    Ok(message)
}

fn open_target(package: &Package, progress: &impl Fn(&str)) -> Result<(State, Guest)> {
    validate_identity(package, Architecture::native()?)?;
    let state = State::open_ubuntu(package.release)?;
    ensure!(
        tracked(&state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    let guest = Guest::open(&state, package.release, false, progress)?
        .context("The Ubuntu environment is unavailable.")?;
    require_installed(&guest, package)?;
    require_unlinked(&state, package)?;
    Ok((state, guest))
}

fn validate_identity(package: &Package, native: Architecture) -> Result<()> {
    ensure!(
        valid_package_name(&package.name)
            && supported_package_architecture(native, &package.architecture),
        "Invalid Debian package identity."
    );
    Ok(())
}

fn require_unlinked(state: &State, package: &Package) -> Result<()> {
    ensure!(
        ubuntu_publisher::source(state, package)?.is_none(),
        "This package has a signed publisher feed. Check that feed for updates."
    );
    Ok(())
}

fn refresh_and_holds(guest: &Guest, progress: &impl Fn(&str)) -> Result<String> {
    progress("Checking Ubuntu’s signed package repositories.");
    guest.refresh()?;
    guest.exec(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-mark", "showhold"])
}

fn candidate(
    guest: &Guest,
    package: &Package,
    native: Architecture,
    held: &str,
) -> Result<Option<String>> {
    if held
        .lines()
        .any(|line| is_target(line.trim(), package, native))
    {
        return Ok(None);
    }
    let policy = guest.exec(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/apt-cache",
        "policy",
        "--",
        &package.selector(),
    ])?;
    newer_candidate(&policy, &package.version)
}

fn newer_candidate(policy: &str, current: &str) -> Result<Option<String>> {
    let value = |field| {
        let mut matches = policy
            .lines()
            .filter_map(|line| line.trim().strip_prefix(field));
        let first = matches
            .next()
            .context("APT returned an incomplete package policy.")?;
        ensure!(
            matches.next().is_none(),
            "APT returned more than one package policy."
        );
        Ok::<_, anyhow::Error>(first.trim())
    };
    ensure!(
        value("Installed:")? == current,
        "The installed Ubuntu package changed. Refresh the installed packages."
    );
    let candidate = value("Candidate:")?;
    if candidate == "(none)" {
        return Ok(None);
    }
    validate_version(candidate).context("APT returned an invalid candidate version.")?;
    Ok((debian_cmp(candidate, current) == Ordering::Greater).then(|| candidate.to_owned()))
}

struct UpgradePlan {
    simulation: String,
    architecture: String,
    removals: Vec<Removal>,
}

fn preview(
    guest: &Guest,
    package: &Package,
    version: &str,
    target: &str,
    installed: Option<&[Package]>,
    protected_mozilla: &[MozillaApp],
    progress: &impl Fn(&str),
) -> Result<UpgradePlan> {
    progress("Checking which Ubuntu packages need to change.");
    let output = guest.exec(&apt_command(
        Configuration::Defaults,
        ["--simulate"]
            .into_iter()
            .chain(ubuntu_apt_plan::REMOVAL_OPTIONS)
            .chain(UPDATE_OPTIONS)
            .chain(["install", "--", target]),
    ))?;
    mozilla_source::require_no_transition(&output, protected_mozilla)?;
    let architecture =
        selected_upgrade(&output, package, version, Architecture::native()?)?.to_owned();
    let current;
    let installed = match installed {
        Some(installed) => installed,
        None => {
            current = guest.packages()?;
            &current
        }
    };
    let removals = ubuntu_apt_plan::planned_removals(&output, installed)?;
    ensure!(
        !removals
            .iter()
            .any(|entry| entry.name == package.name && entry.architecture == package.architecture),
        "APT proposed removing the Ubuntu package selected for update."
    );
    Ok(UpgradePlan {
        simulation: output,
        architecture,
        removals,
    })
}

fn is_target(selector: &str, package: &Package, native: Architecture) -> bool {
    let (name, architecture) = selector
        .split_once(':')
        .unwrap_or((selector, native.as_str()));
    name == package.name && in_slot(architecture, package, native)
}

fn in_slot(architecture: &str, package: &Package, native: Architecture) -> bool {
    if package.architecture == native.compat_architecture() {
        architecture == package.architecture
    } else {
        (package.architecture == native.as_str() || package.architecture == "all")
            && (architecture == native.as_str() || architecture == "all")
    }
}

fn selected_upgrade<'a>(
    simulation: &'a str,
    package: &Package,
    approved_version: &str,
    native: Architecture,
) -> Result<&'a str> {
    let mut selected = None;
    for line in simulation
        .lines()
        .filter_map(|line| line.strip_prefix("Inst "))
    {
        let Some((selector, action)) = line.split_once(' ') else {
            continue;
        };
        if !is_target(selector, package, native) {
            continue;
        }
        let (old, version, architecture) = apt_archives::install_details(action)?;
        let old = old
            .strip_prefix('[')
            .and_then(|version| version.strip_suffix(']'));
        ensure!(
            selected.is_none()
                && old == Some(package.version.as_str())
                && version == approved_version
                && in_slot(architecture, package, native),
            "APT did not propose the exact approved Ubuntu package upgrade."
        );
        selected = Some(architecture);
    }
    selected.context("APT did not propose upgrading the selected Ubuntu package.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ubuntu_release::Release;

    fn target(architecture: &str) -> Package {
        Package {
            name: "selected-app".into(),
            version: "1.0-1".into(),
            architecture: architecture.into(),
            release: Release::Noble,
            launchable: false,
            menu_entries: Vec::new(),
            link_handlers: Vec::new(),
            graphics_ready: false,
            publisher: None,
            publisher_verified: false,
        }
    }

    #[test]
    fn accepts_only_a_newer_apt_policy_candidate() -> Result<()> {
        let policy = |candidate| {
            format!(
                "selected-app:\n  Installed: 1.0-1\n  Candidate: {candidate}\n  Version table:\n"
            )
        };
        assert_eq!(
            newer_candidate(&policy("1:2.0~beta-1"), "1.0-1")?.as_deref(),
            Some("1:2.0~beta-1")
        );
        for unchanged in ["(none)", "1.0-1", "1.0~beta-1"] {
            assert_eq!(newer_candidate(&policy(unchanged), "1.0-1")?, None);
        }
        assert!(newer_candidate(&policy("2.0-1"), "1.1-1").is_err());
        assert!(newer_candidate(&policy("2.0-1 extra"), "1.0-1").is_err());
        assert!(
            newer_candidate(&format!("{}{}", policy("2.0-1"), policy("3.0-1")), "1.0-1").is_err()
        );
        Ok(())
    }

    #[test]
    fn confirms_exact_upgrade_without_confusing_multiarch_siblings() -> Result<()> {
        let independent = "Inst selected-app [1.0-1] (2.0-1 Ubuntu:24.04/noble [all])\n";
        for (native, secondary, incompatible) in [
            (Architecture::Amd64, "i386", "armhf"),
            (Architecture::Arm64, "armhf", "i386"),
        ] {
            let arch = native.as_str();
            let preview = format!(
                "Inst selected-app:{secondary} [1.0-1] (2.0-1 Ubuntu:24.04/noble [{secondary}])\n\
                 Inst required-data (2.0-1 Ubuntu:24.04/noble [all])\n\
                 Inst selected-app [1.0-1] (2.0-1 Publisher (Stable) [{arch}]) [obsolete:{secondary} ]\n"
            );
            assert_eq!(
                selected_upgrade(&preview, &target(secondary), "2.0-1", native)?,
                secondary
            );
            assert_eq!(
                selected_upgrade(&preview, &target("all"), "2.0-1", native)?,
                arch
            );
            assert_eq!(
                selected_upgrade(independent, &target(arch), "2.0-1", native)?,
                "all"
            );
            assert!(selected_upgrade(independent, &target(secondary), "2.0-1", native).is_err());
            assert!(selected_upgrade(&preview, &target(arch), "3.0-1", native).is_err());
            assert!(
                selected_upgrade(
                    &format!("{independent}{independent}"),
                    &target(arch),
                    "2.0-1",
                    native
                )
                .is_err()
            );
            assert!(
                selected_upgrade(
                    &independent.replace("[1.0-1] ", ""),
                    &target("all"),
                    "2.0-1",
                    native
                )
                .is_err()
            );
            assert!(is_target("selected-app", &target(arch), native));
            assert!(!is_target("selected-app", &target(secondary), native));
            assert!(is_target(
                &format!("selected-app:{secondary}"),
                &target(secondary),
                native
            ));
            assert!(!is_target(
                &format!("selected-app:{incompatible}"),
                &target(incompatible),
                native
            ));
        }
        Ok(())
    }
}
