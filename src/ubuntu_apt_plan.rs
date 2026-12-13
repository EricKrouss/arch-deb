use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::deb::validate_version;
use crate::local_deb::debian_cmp;
use crate::ubuntu::{Package, valid_package_name};
use crate::ubuntu_release::Architecture;

const MAX_PLAN_BYTES: usize = 1024 * 1024;
pub(crate) const REMOVAL_OPTIONS: [&str; 6] = [
    "-o",
    "APT::Get::Remove=true",
    "-o",
    "APT::Get::Purge=false",
    "-o",
    "APT::Get::AutomaticRemove=false",
];

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct Removal {
    pub name: String,
    pub architecture: String,
    pub version: String,
}

pub(crate) type ConfirmRemovals<'a> = &'a dyn Fn(&[Removal]) -> bool;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Downgrade {
    pub name: String,
    pub architecture: String,
    pub installed_version: String,
    pub selected_version: String,
}

pub(crate) type ConfirmDowngrades<'a> = &'a dyn Fn(&[Downgrade]) -> bool;

#[derive(Debug)]
pub(crate) struct DowngradeCancelled;

impl fmt::Display for DowngradeCancelled {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("Ubuntu package rollback canceled.")
    }
}

impl std::error::Error for DowngradeCancelled {}

impl Downgrade {
    pub(crate) fn valid(&self) -> bool {
        valid_package_name(&self.name)
            && valid_architecture(&self.architecture)
            && validate_version(&self.installed_version).is_ok()
            && validate_version(&self.selected_version).is_ok()
            && debian_cmp(&self.selected_version, &self.installed_version) == Ordering::Less
    }
}

#[derive(Debug)]
pub(crate) struct RemovalCancelled;

impl fmt::Display for RemovalCancelled {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("Ubuntu package changes canceled.")
    }
}

impl std::error::Error for RemovalCancelled {}

impl Removal {
    pub(crate) fn valid(&self) -> bool {
        valid_package_name(&self.name)
            && valid_architecture(&self.architecture)
            && validate_version(&self.version).is_ok()
    }
}

pub(crate) fn approve_uninstall(
    output: &str,
    installed: &[Package],
    requested: &Package,
    confirm: Option<ConfirmRemovals<'_>>,
) -> Result<Vec<Removal>> {
    let removals = planned_removals(output, installed)?;
    ensure!(
        removals.iter().any(|entry| {
            entry.name == requested.name
                && entry.architecture == requested.architecture
                && entry.version == requested.version
        }),
        "APT’s uninstall plan does not include the selected Ubuntu package {} {} ({}).",
        requested.name,
        requested.version,
        requested.architecture,
    );
    if removals.len() > 1 {
        let confirm =
            confirm.context("APT needs approval to remove additional Ubuntu packages.")?;
        if !confirm(&removals) {
            return Err(RemovalCancelled.into());
        }
    }
    Ok(removals)
}

pub(crate) fn planned_removals(output: &str, installed: &[Package]) -> Result<Vec<Removal>> {
    ensure!(
        output.len() <= MAX_PLAN_BYTES,
        "Ubuntu’s APT preview exceeded its size limit."
    );
    let mut removals = BTreeSet::new();
    for line in output.lines() {
        let mut fields = line.split_ascii_whitespace();
        match fields.next() {
            Some("Purg") => bail!("Ubuntu’s APT preview proposed purging package configuration."),
            Some("Remv") => {}
            _ => continue,
        }
        let selector = fields
            .next()
            .context("Ubuntu returned an incomplete APT removal record.")?;
        let version = fields
            .next()
            .and_then(|value| value.strip_prefix('[')?.strip_suffix(']'))
            .context("Ubuntu’s APT removal record has no installed version.")?;
        validate_version(version).context("Ubuntu returned an invalid removal version.")?;
        let (name, architecture) = match selector.split_once(':') {
            Some((name, architecture)) => (name, Some(architecture)),
            None => (selector, None),
        };
        ensure!(
            valid_package_name(name),
            "Ubuntu returned an invalid removal package name."
        );
        let package = installed_removal(installed, name, architecture, version).with_context(|| {
            format!("Ubuntu’s APT removal for {selector} {version} did not match one installed package.")
        })?;
        let removal = Removal {
            name: package.name.clone(),
            architecture: package.architecture.clone(),
            version: package.version.clone(),
        };
        ensure!(
            removals.insert(removal),
            "Ubuntu returned a duplicate APT removal record for {selector}."
        );
    }
    Ok(removals.into_iter().collect())
}

pub(crate) fn planned_unused_removals(output: &str, installed: &[Package]) -> Result<Vec<Removal>> {
    let removals = planned_removals(output, installed)?;
    ensure!(
        !output
            .lines()
            .any(|line| matches!(line.split_ascii_whitespace().next(), Some("Inst" | "Conf"))),
        "APT proposed installing or configuring packages while removing unused dependencies."
    );
    Ok(removals)
}

pub(crate) fn planned_downgrades(output: &str, installed: &[Package]) -> Result<Vec<Downgrade>> {
    ensure!(
        output.len() <= MAX_PLAN_BYTES,
        "Ubuntu’s APT preview exceeded its size limit."
    );
    let native = Architecture::native()?.as_str();
    let mut downgrades = BTreeMap::new();
    for line in output.lines() {
        let mut line = line.trim_start().splitn(2, char::is_whitespace);
        if line.next() != Some("Inst") {
            continue;
        }
        let (selector, details) = line
            .next()
            .and_then(|line| line.trim_start().split_once(char::is_whitespace))
            .context("APT returned an incomplete installation record.")?;
        let (name, slot) = selector
            .split_once(':')
            .map_or((selector, None), |(name, slot)| (name, Some(slot)));
        ensure!(
            valid_package_name(name) && slot.is_none_or(valid_architecture),
            "APT returned an invalid package selector."
        );
        let (previous, candidate) = details
            .split_once('(')
            .context("APT returned an incomplete installation record.")?;
        let (candidate, _) = candidate
            .rsplit_once("])")
            .context("APT did not report the selected package architecture.")?;
        let (candidate, architecture) = candidate
            .rsplit_once(" [")
            .context("APT did not report the selected package architecture.")?;
        let version = candidate
            .split_ascii_whitespace()
            .next()
            .context("APT did not report the selected package version.")?;
        validate_version(version).context("APT returned an invalid selected package version.")?;
        ensure!(
            valid_architecture(architecture),
            "APT returned an invalid selected package architecture."
        );
        let previous = previous.trim();
        if previous.is_empty() {
            continue;
        }
        let previous = previous
            .strip_prefix('[')
            .and_then(|version| version.strip_suffix(']'))
            .context("APT returned an invalid installed version record.")?;
        validate_version(previous).context("APT returned an invalid installed package version.")?;
        if debian_cmp(version, previous) != Ordering::Less {
            continue;
        }
        // APT's native selector can refer to an architecture-independent package.
        let slot = if architecture == "all" && slot == Some(native) {
            Some("all")
        } else {
            slot
        };
        let package = installed_removal(installed, name, slot, previous).with_context(|| {
            format!("APT’s rollback for {selector} did not match one installed package.")
        })?;
        ensure!(
            package.architecture == architecture,
            "APT proposed changing the architecture of {selector} during rollback."
        );
        let entry = Downgrade {
            name: name.to_owned(),
            architecture: architecture.to_owned(),
            installed_version: previous.to_owned(),
            selected_version: version.to_owned(),
        };
        ensure!(
            downgrades.insert((name, architecture), entry).is_none(),
            "APT returned duplicate rollback records for {selector}."
        );
    }
    Ok(downgrades.into_values().collect())
}

fn installed_removal<'a>(
    installed: &'a [Package],
    name: &str,
    architecture: Option<&str>,
    version: &str,
) -> Option<&'a Package> {
    let matching = |package: &&Package| {
        package.name == name
            && package.version == version
            && valid_architecture(&package.architecture)
    };
    if let Some(architecture) = architecture {
        return one(installed
            .iter()
            .filter(matching)
            .filter(|package| package.architecture == architecture));
    }

    // APT abbreviates native and architecture-independent package names in simulations.
    let native = Architecture::native().ok().map(Architecture::as_str);
    let mut abbreviated = installed.iter().filter(matching).filter(|package| {
        package.architecture == "all" || Some(package.architecture.as_str()) == native
    });
    match abbreviated.next() {
        Some(package) if abbreviated.next().is_none() => Some(package),
        Some(_) => None,
        None => one(installed.iter().filter(matching)),
    }
}

fn one<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let item = items.next()?;
    items.next().is_none().then_some(item)
}

pub(crate) fn valid_architecture(architecture: &str) -> bool {
    architecture.split('-').all(|part| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

pub(crate) fn approved_actions(removals: &[Removal]) -> String {
    let mut sorted = removals.iter().collect::<Vec<_>>();
    sorted.sort_unstable();
    let mut actions = String::new();
    for removal in sorted {
        let _ = writeln!(
            actions,
            "{}\t{}\t{}",
            removal.name, removal.architecture, removal.version
        );
    }
    actions
}

pub(crate) fn guard_args(directory: &str) -> [String; 4] {
    // The caller validates the generated guest directory before passing it to APT.
    let guard = format!("{directory}/removal-guard");
    [
        "-o".into(),
        format!("DPkg::Pre-Install-Pkgs::={guard}"),
        "-o".into(),
        format!("DPkg::Tools::Options::{guard}::Version=3"),
    ]
}

// APT calls this with its final dpkg action list while it holds the frontend
// lock. Protocol 3 reports the old architecture for removals, including all.
pub(crate) const GUARD_SCRIPT: &str = r#"#!/bin/sh
set -eu
export LC_ALL=C
approved=${0%/*}/approved-removals
policy=${0%/*}/removal-only
if [ "${APT_HOOK_INFO_FD:-0}" != 0 ] || [ ! -f "$approved" ] || [ -L "$approved" ]; then
    printf '%s\n' 'Ubuntu’s APT removal guard could not read the approved plan.' >&2
    exit 42
fi
removal_only=0
if [ -e "$policy" ] || [ -L "$policy" ]; then
    if [ ! -f "$policy" ] || [ -L "$policy" ] || [ -s "$policy" ]; then
        printf '%s\n' 'Ubuntu’s APT removal guard could not read the removal-only policy.' >&2
        exit 42
    fi
    removal_only=1
fi
exec /usr/bin/awk -v approved="$approved" -v removal_only="$removal_only" '
function fail(message) {
    print "Ubuntu’s APT removal guard: " message > "/dev/stderr"
    failed = 1
    exit 42
}
function package_name(value) { return value ~ /^[a-z0-9][a-z0-9+.-]+$/ }
function architecture(value) { return value ~ /^[a-z0-9]+(-[a-z0-9]+)*$/ }
function version(value) { return value ~ /^[0-9][A-Za-z0-9.+:~-]*$/ }
function multiarch(value) { return value ~ /^(same|foreign|allowed|none|no)$/ }
function package_version(value, arch, multi) {
    return multiarch(multi) && ((value == "-" && arch == "-") || (version(value) && architecture(arch)))
}
BEGIN {
    while ((result = getline entry < approved) > 0) {
        if (length(entry) > 4096 || expected_count >= 32768 || split(entry, fields, "\t") != 3 || !package_name(fields[1]) || !architecture(fields[2]) || !version(fields[3]))
            fail("The approved plan contains an invalid package identity.")
        key = fields[1] SUBSEP fields[2] SUBSEP fields[3]
        if (key in expected)
            fail("The approved plan contains a duplicate removal.")
        expected[key] = 1
        ++expected_count
    }
    if (result < 0)
        fail("The approved plan could not be read.")
    close(approved)
}
NR == 1 {
    if ($0 != "VERSION 3")
        fail("The final APT action list used an unsupported protocol.")
    next
}
{
    if (NR > 131072 || length($0) > 16384)
        fail("The final APT action list exceeded its size limit.")
}
!actions {
    if ($0 == "") {
        if (removal_only == 1 && !purge_disabled)
            fail("APT did not confirm that package configuration will be kept.")
        actions = 1
    } else if ($0 !~ /^[^=]+=/) {
        fail("The final APT action list contains invalid configuration.")
    } else if (tolower($0) ~ /^apt::get::purge=/) {
        if (tolower($0) !~ /^apt::get::purge=(false|no|0)$/)
            fail("APT proposed purging package configuration.")
        purge_disabled = 1
    }
    next
}
{
    if (NF < 9 || !package_name($1) || !package_version($2, $3, $4) || $5 !~ /^[<=>]$/ || !package_version($6, $7, $8))
        fail("The final APT action list contains an invalid package record.")
    if ($9 == "**REMOVE**") {
        if (NF != 9 || $2 == "-" || $5 != ">" || $6 != "-")
            fail("The final APT action list contains an invalid removal.")
        key = $1 SUBSEP $3 SUBSEP $2
        if (!(key in expected) || (key in seen))
            fail("APT proposed a new, duplicate, or changed package removal.")
        seen[key] = 1
        ++actual_count
    } else if (removal_only == 1) {
        fail("APT proposed an action other than removing approved packages.")
    } else if (($9 == "**CONFIGURE**" && NF != 9) || ($9 != "**CONFIGURE**" && $9 !~ /^\//)) {
        fail("The final APT action list contains an unknown action.")
    }
}
END {
    if (failed)
        exit 42
    if (!actions)
        fail("The final APT action list was incomplete.")
    if (actual_count != expected_count)
        fail("APT no longer proposes every approved package removal.")
}
'
"#;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::*;
    use crate::ubuntu_release::Release;

    fn installed(name: &str, architecture: &str, version: &str) -> Package {
        Package {
            name: name.into(),
            architecture: architecture.into(),
            version: version.into(),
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
    fn matches_version_and_architecture_in_apt_preview() -> Result<()> {
        let native = Architecture::native()?.as_str();
        let installed = [
            installed("shared-lib", native, "1:2.0-1"),
            installed("shared-lib", "i386", "1:2.0-1"),
            installed("application-data", "all", "3.0~rc1-1"),
        ];
        let removals = planned_removals(
            "The following packages will be REMOVED:\n  application-data shared-lib:i386\n\
             Remv shared-lib:i386 [1:2.0-1] [other-package:amd64 ]\n\
             Inst other-package (4.0 Ubuntu:24.04/noble [amd64])\n\
             Remv shared-lib [1:2.0-1]\n\
             Remv application-data [3.0~rc1-1]\n",
            &installed,
        )?;
        let mut expected = [
            format!("shared-lib\t{native}\t1:2.0-1\n"),
            "shared-lib\ti386\t1:2.0-1\n".into(),
            "application-data\tall\t3.0~rc1-1\n".into(),
        ];
        expected.sort_unstable();
        assert_eq!(approved_actions(&removals), expected.concat());
        assert!(
            planned_removals("0 upgraded, 0 newly installed, 0 to remove\n", &installed)?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn rollback_preview_matches_native_foreign_and_all_packages() -> Result<()> {
        let architecture = Architecture::native()?;
        let native = architecture.as_str();
        let foreign = architecture.compat_architecture();
        let installed = [
            installed("video-editor", native, "1.149.0-1796167719"),
            installed("video-editor", foreign, "1.149.0-1796167719"),
            installed("application-data", "all", "1:2.0-1"),
        ];
        let simulation = format!(
            "The following packages will be DOWNGRADED:\n\
             Inst video-editor [1.149.0-1796167719] (1.148.0-1795526052 stable, local-deb [{native}])\n\
             Inst video-editor:{foreign} [1.149.0-1796167719] (1.148.0-1795526052 local-deb [{foreign}])\n\
             Inst application-data:{native} [1:2.0-1] (1:2.0~rc1-1 local-deb [all]) [old-app ]\n\
             Inst new-dependency (1.0 Ubuntu [{native}])\n\
             Conf video-editor (1.148.0-1795526052 local-deb [{native}])\n\
             Remv legacy-data [1.0]"
        );
        let downgrades = planned_downgrades(&simulation, &installed)?;
        let identities: Vec<_> = downgrades
            .iter()
            .map(|entry| (entry.name.as_str(), entry.architecture.as_str()))
            .collect();
        let mut expected = [
            ("application-data", "all"),
            ("video-editor", native),
            ("video-editor", foreign),
        ];
        expected.sort_unstable();
        assert_eq!(identities, expected);
        assert!(downgrades.iter().all(Downgrade::valid));
        assert_eq!(downgrades[0].installed_version, "1:2.0-1");
        assert_eq!(downgrades[0].selected_version, "1:2.0~rc1-1");
        assert!(
            planned_downgrades(
                "Inst application-data [1:2.0-1] (1:3.0-1 [all])",
                &installed
            )?
            .is_empty()
        );
        Ok(())
    }

    #[test]
    fn rollback_preview_rejects_bad_records_and_installed_state_drift() -> Result<()> {
        let native = Architecture::native()?.as_str();
        let installed = [installed("video-editor", native, "2.0-1")];
        let valid = format!("Inst video-editor [2.0-1] (1.0-1 local-deb [{native}])");
        for invalid in [
            "Inst".into(),
            valid.replace("[2.0-1]", "[9.0-1]"),
            valid.replace("[2.0-1]", "2.0-1"),
            valid.replace("1.0-1", "invalid!"),
            valid.replace(&format!("[{native}]"), "[all]"),
            valid.replace(&format!("[{native}]"), ""),
            format!("{valid}\n{valid}"),
        ] {
            assert!(
                planned_downgrades(&invalid, &installed).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn uninstall_requires_the_selected_identity_and_approval_for_other_removals() -> Result<()> {
        let native = Architecture::native()?.as_str();
        let packages = [
            installed("shared-lib", native, "1.0-1"),
            installed("shared-lib", "i386", "1.0-1"),
            installed("client-app", "all", "2.0-1"),
        ];
        let requested = &packages[1];
        let single = "Remv shared-lib:i386 [1.0-1]\n";
        assert_eq!(
            approved_actions(&approve_uninstall(
                single,
                &packages,
                requested,
                Some(&|_| panic!("A single selected removal should need no second approval.")),
            )?),
            "shared-lib\ti386\t1.0-1\n"
        );
        let multiple = "Remv shared-lib:i386 [1.0-1]\nRemv client-app [2.0-1]\n";
        assert!(approve_uninstall(multiple, &packages, requested, None).is_err());
        assert!(
            approve_uninstall(multiple, &packages, requested, Some(&|_| false))
                .unwrap_err()
                .is::<RemovalCancelled>()
        );
        let approve = |plan: &[Removal]| {
            assert_eq!(
                approved_actions(plan),
                "client-app\tall\t2.0-1\nshared-lib\ti386\t1.0-1\n"
            );
            true
        };
        assert_eq!(
            approve_uninstall(multiple, &packages, requested, Some(&approve))?.len(),
            2
        );
        assert!(approve_uninstall("Remv shared-lib [1.0-1]", &packages, requested, None).is_err());
        assert!(approve_uninstall("Remv client-app [2.0-1]", &packages, requested, None).is_err());
        assert!(approve_uninstall("", &packages, requested, None).is_err());
        Ok(())
    }

    #[test]
    fn refuses_unknown_or_ambiguous_apt_records() -> Result<()> {
        let native = Architecture::native()?.as_str();
        let installed = [
            installed("application-data", "all", "1.0-1"),
            installed("application-data", native, "1.0-1"),
        ];
        for invalid in [
            "Remv application-data [1.0-1]",
            "Remv application-data:all [2.0-1]",
            "Remv application-data:s390x [1.0-1]",
            "Remv application-data:all",
            "Remv",
            "Purg application-data:all [1.0-1]",
            "Remv application-data:all [1.0-1]\nRemv application-data:all [1.0-1]",
        ] {
            assert!(planned_removals(invalid, &installed).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn unused_package_preview_requires_only_removal_records() -> Result<()> {
        let installed = [installed("application-data", "all", "1.0-1")];
        let removal = "The following package will be REMOVED:\n  application-data\n\
                       Remv application-data [1.0-1]\n";
        assert_eq!(
            approved_actions(&planned_unused_removals(removal, &installed)?),
            "application-data\tall\t1.0-1\n"
        );
        assert!(planned_unused_removals("0 to remove\n", &installed)?.is_empty());
        for action in [
            "Inst other-package (1.0-1 Ubuntu [amd64])\n",
            "Conf other-package (1.0-1 Ubuntu [amd64])\n",
        ] {
            let preview = format!("{removal}{action}");
            assert!(planned_unused_removals(&preview, &installed).is_err());
            assert_eq!(planned_removals(&preview, &installed)?.len(), 1);
        }
        assert!(planned_unused_removals(&removal.replace("Remv", "Purg"), &installed).is_err());
        Ok(())
    }

    fn guard_allows(plan: &str, protocol: &str) -> Result<bool> {
        guard_allows_with_policy(plan, protocol, None)
    }

    fn guard_allows_with_policy(plan: &str, protocol: &str, policy: Option<&str>) -> Result<bool> {
        let directory = tempfile::tempdir()?;
        let script = directory.path().join("removal-guard");
        fs::write(&script, GUARD_SCRIPT)?;
        fs::write(directory.path().join("approved-removals"), plan)?;
        if let Some(policy) = policy {
            fs::write(directory.path().join("removal-only"), policy)?;
        }
        let mut child = Command::new("/bin/sh")
            .arg(&script)
            .env_remove("APT_HOOK_INFO_FD")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().context("Open APT guard test input")?;
        let _ = input.write_all(protocol.as_bytes());
        drop(input);
        let result = child.wait_with_output()?;
        if !result.status.success() {
            assert_eq!(
                result.status.code(),
                Some(42),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        Ok(result.status.success())
    }

    #[test]
    fn removal_only_guard_checks_every_action_and_requires_nonpurge_config() -> Result<()> {
        let plan = "application-data\tall\t1.0-1\n";
        let removal = "application-data 1.0-1 all none > - - none **REMOVE**\n";
        let header = "VERSION 3\nAPT::Get::Purge=false\nQuiet=1\n\n";
        let valid = format!("{header}{removal}");
        assert!(guard_allows_with_policy(plan, &valid, Some(""))?);
        assert!(!guard_allows_with_policy(plan, &valid, Some("unexpected"))?);
        assert!(!guard_allows_with_policy(plan, header, Some(""))?);
        assert!(!guard_allows_with_policy(
            plan,
            &valid.replace("APT::Get::Purge=false\n", ""),
            Some("")
        )?);
        assert!(!guard_allows_with_policy(
            plan,
            &valid.replace("Purge=false", "Purge=true"),
            Some("")
        )?);
        for action in [
            "other-package - - none < 1.0-1 amd64 none /tmp/unexpected.deb\n",
            "other-package 1.0-1 amd64 none = 1.0-1 amd64 none **CONFIGURE**\n",
        ] {
            let protocol = format!("{valid}{action}");
            assert!(!guard_allows_with_policy(plan, &protocol, Some(""))?);
            assert!(guard_allows(plan, &protocol)?);
        }
        Ok(())
    }

    #[test]
    fn guard_enforces_the_final_apt_removal_set() -> Result<()> {
        let plan = "application-data\tall\t1:2.0~rc1-1\nshared-lib\ti386\t3.0-1\n";
        let header = "VERSION 3\nAPT::Get::Purge=false\nQuiet=1\n\n";
        let first = "shared-lib 3.0-1 i386 same > - - none **REMOVE**\n";
        let second = "application-data 1:2.0~rc1-1 all none > - - none **REMOVE**\n";
        let install = "replacement-app - - none < 3.0-1 amd64 none /tmp/example package.deb\n";
        let valid = format!("{header}{install}{first}{second}");
        assert!(guard_allows(plan, &valid)?);
        assert!(guard_allows("", &format!("{header}{install}"))?);
        for invalid in [
            valid.replace("VERSION 3", "VERSION 2"),
            valid.replace("Purge=false", "Purge=true"),
            valid.replace("all none >", "amd64 none >"),
            valid.replace("3.0-1 i386", "4.0-1 i386"),
            valid.replace("Quiet=1\n\n", "Quiet=1\n"),
            valid.replace("**REMOVE**", "**PURGE**"),
            format!("{valid}{first}"),
            format!("{header}{first}"),
            "".into(),
        ] {
            assert!(!guard_allows(plan, &invalid)?, "{invalid}");
        }
        assert!(!guard_allows("", &valid)?);
        Ok(())
    }
}
