use std::cmp::Ordering;
use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};

use crate::deb;
use crate::local_deb::debian_cmp;
use crate::ubuntu_release::{Architecture, is_supported_package_architecture};

use super::{DPKG_FORMAT, Package, parse_packages, valid_package_name};

pub(super) fn selectors(
    package: &Package,
    exec: &impl Fn(&[&str]) -> Result<String>,
) -> Result<Vec<String>> {
    let status = exec(&["/usr/bin/dpkg-query", "--show", "--showformat", DPKG_FORMAT])?;
    let installed = parse_packages(&status, package.release)?;
    let mut slots = BTreeSet::new();
    ensure!(
        installed
            .iter()
            .all(|entry| slots.insert((&entry.name, &entry.architecture))),
        "Ubuntu returned duplicate installed package identities."
    );
    ensure!(
        installed.iter().any(|entry| entry.matches_payload(package)),
        "The selected Ubuntu package changed before its launchers could be read."
    );
    let native = Architecture::native()?.as_str();
    let identity = format!(
        "{}:{}={}",
        package.name, package.architecture, package.version
    );
    // APT can resolve virtual providers and Multi-Arch relationships. Its
    // --installed filter hides those providers, so restrict the cache to dpkg
    // status instead. Check concrete versions against the installed records.
    let depends = exec(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "LANGUAGE=C",
        "/usr/bin/apt-cache",
        "-o",
        "Dir::Etc::sourcelist=/dev/null",
        "-o",
        "Dir::Etc::sourceparts=/dev/null",
        "-o",
        "Dir::State::status=/var/lib/dpkg/status",
        "-o",
        "Dir::Cache::pkgcache=",
        "-o",
        "Dir::Cache::srcpkgcache=",
        "--important",
        "-o",
        "APT::Cache::ShowVersion=true",
        "-o",
        "APT::Cache::Installed=false",
        "-o",
        "APT::Cache::RecurseDepends=false",
        "-o",
        "APT::Cache::ShowOnlyFirstOr=false",
        "depends",
        &identity,
    ])?;
    dependency_selectors(&depends, package, &installed, native)
}

fn dependency_selectors(
    output: &str,
    package: &Package,
    installed: &[Package],
    native: &str,
) -> Result<Vec<String>> {
    let mut lines = output.lines().filter(|line| !line.is_empty()).peekable();
    let heading = lines
        .next()
        .context("Ubuntu did not return its package dependencies.")?;
    ensure!(
        heading == package.name || heading == package.selector(),
        "Ubuntu returned dependencies for a different package."
    );
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut alternatives = BTreeSet::new();
    let mut continues = false;
    while let Some(line) = lines.next() {
        let (kind, target) = line
            .strip_prefix(" |")
            .or_else(|| line.strip_prefix("  "))
            .and_then(|line| line.split_once(": "))
            .context("Ubuntu returned an invalid package dependency.")?;
        ensure!(
            matches!(kind, "Depends" | "PreDepends"),
            "Ubuntu returned an unexpected package relationship."
        );
        let (target, version) = dependency_target(target)?;
        if let Some(virtual_name) = target
            .strip_prefix('<')
            .and_then(|name| name.strip_suffix('>'))
        {
            let (_, architecture) = package_name(virtual_name)?;
            ensure!(
                architecture.is_none_or(valid_dependency_architecture),
                "Ubuntu returned an invalid virtual dependency architecture."
            );
        } else {
            alternatives.extend(installed_targets(installed, target, version, native)?);
        }
        // In the installed-only cache the nested AllTargets candidates
        // already satisfy the relationship, including versioned Provides.
        while let Some(provider) = lines.peek().and_then(|line| line.strip_prefix("    ")) {
            alternatives.extend(installed_targets(installed, provider, None, native)?);
            lines.next();
        }
        continues = line.starts_with(" |");
        if !continues {
            if alternatives.len() == 1
                && let Some(selected) = alternatives.pop_first()
                && selected != package.selector()
                && seen.insert(selected.clone())
            {
                result.push(selected);
            }
            alternatives.clear();
        }
    }
    ensure!(
        !continues,
        "Ubuntu returned an incomplete dependency alternative."
    );
    Ok(result)
}

fn package_name(target: &str) -> Result<(&str, Option<&str>)> {
    let (name, architecture) = target
        .split_once(':')
        .map_or((target, None), |(name, architecture)| {
            (name, Some(architecture))
        });
    ensure!(
        valid_package_name(name),
        "Ubuntu returned an invalid dependency name."
    );
    Ok((name, architecture))
}

fn valid_dependency_architecture(architecture: &str) -> bool {
    matches!(architecture, "any" | "native") || is_supported_package_architecture(architecture)
}

#[derive(Clone, Copy)]
struct Version<'a> {
    comparison: &'a str,
    value: &'a str,
}

fn dependency_target(target: &str) -> Result<(&str, Option<Version<'_>>)> {
    let Some((name, version)) = target.split_once(" (") else {
        return Ok((target, None));
    };
    let version = version
        .strip_suffix(')')
        .and_then(|version| version.split_once(' '))
        .context("Ubuntu returned an invalid package version constraint.")?;
    let (comparison, value) = version;
    ensure!(
        matches!(comparison, "<<" | "<" | "<=" | "=" | ">=" | ">" | ">>"),
        "Ubuntu returned an unknown package version comparison."
    );
    deb::validate_version(value)?;
    Ok((name, Some(Version { comparison, value })))
}

fn installed_targets(
    installed: &[Package],
    target: &str,
    version: Option<Version<'_>>,
    native: &str,
) -> Result<Vec<String>> {
    let (name, architecture) = package_name(target)?;
    ensure!(
        architecture.is_none_or(is_supported_package_architecture),
        "Ubuntu returned an invalid installed dependency architecture."
    );
    Ok(installed
        .iter()
        .filter(|package| {
            package.name == name
                && match architecture {
                    Some(architecture) => package.architecture == architecture,
                    None => package.architecture == native || package.architecture == "all",
                }
                && version.is_none_or(|version| {
                    let order = debian_cmp(&package.version, version.value);
                    match version.comparison {
                        "<<" | "<" => order == Ordering::Less,
                        "<=" => order != Ordering::Greater,
                        "=" => order == Ordering::Equal,
                        ">=" => order != Ordering::Less,
                        ">>" | ">" => order == Ordering::Greater,
                        _ => false,
                    }
                })
        })
        .map(Package::selector)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ubuntu_release::Release;

    const DPKG: &str = concat!(
        "installed\tqa-suite\t1.0\tall\n",
        "installed\tqa-essential\t1.1\tamd64\n",
        "installed\tqa-direct\t1.1\tamd64\n",
        "installed\tqa-alternative\t3.1\tamd64\n",
        "installed\tqa-provider\t1.0\tamd64\n",
        "installed\tqa-mixed\t1.0\ti386\n",
        "installed\tqa-foreign\t1.0\ti386\n",
        "installed\tqa-extra\t1.0\tamd64\n",
        "unpacked\tqa-unconfigured\t1.0\tamd64\n",
    );

    #[test]
    fn follows_only_satisfied_unambiguous_installed_direct_relationships() -> Result<()> {
        let installed = parse_packages(DPKG, Release::Noble)?;
        let suite = &installed[0];
        let output = concat!(
            "qa-suite\n",
            "  PreDepends: qa-essential (>= 2)\n",
            " |Depends: qa-direct (>= 2)\n",
            "  Depends: qa-alternative\n",
            "  Depends: <qa-virtual> (>= 2)\n",
            "    qa-provider\n",
            "  Depends: <qa-mixed:any>\n",
            "    qa-mixed:i386\n",
            "  Depends: <qa-foreign>\n",
            "    qa-foreign:i386\n",
            " |Depends: qa-extra\n",
            "  Depends: qa-direct\n",
            "  Depends: qa-unconfigured\n",
            "  Depends: <qa-missing>\n",
        );
        assert_eq!(
            dependency_selectors(output, suite, &installed, "amd64")?,
            [
                "qa-alternative:amd64",
                "qa-provider:amd64",
                "qa-mixed:i386",
                "qa-foreign:i386"
            ],
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_or_partial_apt_relationships() -> Result<()> {
        let installed = parse_packages(DPKG, Release::Noble)?;
        let suite = &installed[0];
        for output in [
            "<qa-suite>\n",
            "qa-other\n",
            "qa-suite\n  Recommends: qa-extra\n",
            "qa-suite\n |Depends: qa-extra\n",
            "qa-suite\n  Depends: qa-extra:wrong\n",
            "qa-suite\n  Depends: qa-extra (> 1.0\n",
        ] {
            assert!(
                dependency_selectors(output, suite, &installed, "amd64").is_err(),
                "{output}"
            );
        }
        Ok(())
    }
}
