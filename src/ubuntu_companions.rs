use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use super::{
    Configuration, Guest, Package, State, apt_command, recovery_archives::Archive, tracked,
};
use crate::local_deb::debian_cmp;
use crate::publisher_feed::{self, CompanionCandidate, Source};
use crate::ubuntu_release::Architecture;
use crate::vscode_feed::parse_fields;
use crate::{deb, ubuntu_apt_plan, ubuntu_companion_guard, ubuntu_publisher};

pub(super) struct Plan {
    pub(super) options: Vec<String>,
    pub(super) selected: Vec<StagedCompanion>,
}

pub(super) struct StagedCompanion {
    pub(super) archive: Archive,
    pub(super) binding: ubuntu_publisher::RecoveryBinding,
    pub(super) path: PathBuf,
}

impl Plan {
    pub(super) fn require_configured(&self, installed: &[Package]) -> Result<()> {
        for StagedCompanion { archive, .. } in &self.selected {
            ensure!(
                installed.iter().any(|package| archive.matches(package)),
                "Ubuntu did not configure {} {} from the signed publisher repository.",
                archive.name,
                archive.version
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Catalog<'a> {
    repository: &'a str,
    suite: &'a str,
    component: &'a str,
    key_url: &'a str,
    fingerprint: &'a str,
    origin: Option<&'a str>,
}

impl<'a> From<&'a Source> for Catalog<'a> {
    fn from(source: &'a Source) -> Self {
        Self {
            repository: &source.repository,
            suite: &source.suite,
            component: &source.component,
            key_url: &source.key_url,
            fingerprint: &source.fingerprint,
            origin: source.origin.as_deref(),
        }
    }
}

struct Candidate<'a> {
    archive: CompanionCandidate,
    source: &'a Source,
    claims: BTreeSet<String>,
}

pub(super) fn prepare(
    guest: &Guest,
    state: &State,
    publishers: &[(&Package, &Source)],
    reviewed_roots: &[Package],
    staging: (&Path, &str),
    package_args: &[String],
    progress: &impl Fn(&str),
) -> Result<Option<Plan>> {
    // Give APT the standard Ubuntu sources first. A linked publisher can supply
    // missing companions but cannot replace an otherwise working Ubuntu plan.
    if publishers.is_empty() || simulate(guest, &[], package_args).is_ok() {
        return Ok(None);
    }

    let (work, directory) = staging;
    let reviewed_names: BTreeSet<_> = reviewed_roots
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    progress("Verifying the publisher’s signed package index for dependencies.");
    let native = Architecture::native()?;
    let mut architectures = vec![native.as_str()];
    let secondary = native.compat_architecture();
    if guest
        .exec(&["/usr/bin/dpkg", "--print-foreign-architectures"])?
        .lines()
        .any(|architecture| architecture == secondary)
    {
        architectures.push(secondary);
    }
    let candidates = verified_candidates(state, publishers, &reviewed_names, work, &architectures)?;
    let names: BTreeSet<_> = candidates
        .iter()
        .flat_map(|candidate| {
            std::iter::once(candidate.archive.name.as_str())
                .chain(candidate.claims.iter().map(String::as_str))
        })
        .collect();
    let mut blocked = distribution_names(guest, staging, &names)?;
    blocked.extend(reviewed_names.into_iter().map(str::to_owned));
    let managed = tracked(state)?;
    let installed_packages = guest.packages()?;
    let mut prior_companions = BTreeMap::<&str, Vec<&Package>>::new();
    for installed in &installed_packages {
        if !names.contains(installed.name.as_str()) {
            continue;
        }
        if managed.contains(&installed.tracking_key()) {
            blocked.insert(installed.name.clone());
        } else {
            prior_companions
                .entry(&installed.name)
                .or_default()
                .push(installed);
        }
    }
    let mut eligible = Vec::new();
    for candidate in candidates {
        if !blocked.contains(&candidate.archive.name)
            && candidate.claims.is_disjoint(&blocked)
            && compatible_with_installed(state, &candidate, &prior_companions)?
        {
            eligible.push(candidate);
        }
    }
    let permitted = unambiguous_candidates(eligible.iter().map(|candidate| {
        (
            Catalog::from(candidate.source),
            candidate.archive.name.as_str(),
            &candidate.claims,
        )
    }));
    let overlaps = permitted.contains(&false);
    let candidates: Vec<_> = eligible
        .into_iter()
        .zip(permitted)
        .filter_map(|(candidate, permitted)| permitted.then_some(candidate))
        .collect();
    let unavailable = if overlaps {
        "Conflicting companion names were excluded because several approved publisher feeds claim them."
    } else {
        "The signed publisher repositories have no eligible companion packages for this Ubuntu installation."
    };
    ensure!(!candidates.is_empty(), unavailable,);

    let index = work.join("Packages");
    let mut metadata = String::new();
    for candidate in &candidates {
        metadata.push_str(&candidate.archive.metadata);
        metadata.push_str("\n\n");
    }
    fs::write(&index, metadata)?;
    let guest_index = format!("{directory}/Packages");
    guest.copy_into(
        &index,
        &guest_index,
        "Copy the verified companion index for APT’s preview",
    )?;
    let preview = simulate(guest, &["--with-source".into(), guest_index], package_args).context(
        if overlaps {
            unavailable
        } else {
            "Resolve the packages using Ubuntu and their approved publisher companions"
        },
    )?;
    let selected = select_candidates(&preview, candidates)?;
    ensure!(
        !selected.is_empty(),
        "APT did not select a companion package from the verified index."
    );

    let mut options = Vec::new();
    let mut verified = Vec::new();
    for (index, selected) in selected.into_iter().enumerate() {
        let candidate = selected.archive;
        let version = &candidate.release;
        progress(&format!(
            "Verifying signed dependency {} {}.",
            candidate.name, version.version
        ));
        let path = publisher_feed::download(selected.source, version, work)?;
        let control = deb::inspect_file(fs::File::open(&path)?)?;
        ensure!(
            control.name == candidate.name
                && control.version == version.version
                && control.architecture == version.architecture,
            "The signed dependency archive does not match the APT preview."
        );
        ensure!(
            relationship_targets(&control.fields) == selected.claims,
            "The signed dependency archive’s Provides or Replaces fields differ from its approved index entry."
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        let staged = format!("{directory}/dependency-{index}.deb");
        guest.copy_into(
            &path,
            &staged,
            "Copy the authenticated dependency into Ubuntu",
        )?;
        options.extend(["--with-source".to_owned(), staged]);
        verified.push(StagedCompanion {
            archive: Archive {
                name: candidate.name.clone(),
                architecture: version.architecture.clone(),
                version: version.version.clone(),
                digest: version.sha256.to_ascii_lowercase(),
                size: version.size,
            },
            binding: ubuntu_publisher::RecoveryBinding::companion(&candidate, selected.source),
            path,
        });
    }
    Ok(Some(Plan {
        options,
        selected: verified,
    }))
}

pub(super) fn stage_archive_guard<'a>(
    guest: &Guest,
    staging: (&Path, &str),
    archives: impl IntoIterator<Item = &'a Archive>,
) -> Result<Vec<String>> {
    stage_archive_guard_with_policy(guest, staging, archives, None)
}

fn stage_archive_guard_with_policy<'a>(
    guest: &Guest,
    (work, directory): (&Path, &str),
    archives: impl IntoIterator<Item = &'a Archive>,
    policy: Option<(&str, &str)>,
) -> Result<Vec<String>> {
    let mut approved = String::new();
    for archive in archives {
        writeln!(
            approved,
            "{}\t{}\t{}\t{}",
            archive.name, archive.architecture, archive.version, archive.digest
        )?;
    }
    if approved.is_empty() && policy.is_none() {
        return Ok(Vec::new());
    }
    let files = [
        ("companion-guard", ubuntu_companion_guard::GUARD, "0700"),
        ("approved-companions", approved.as_str(), "0600"),
    ];
    for (name, contents, mode) in files
        .into_iter()
        .chain(policy.map(|(name, contents)| (name, contents, "0600")))
    {
        let path = work.join(name);
        fs::write(&path, contents)?;
        let target = format!("{directory}/{name}");
        guest.copy_into(&path, &target, "Stage the signed Ubuntu package approval")?;
        guest.exec(&["/usr/bin/chmod", mode, &target])?;
    }
    Ok(Vec::from(ubuntu_companion_guard::options(directory)))
}

pub(super) fn stage_rollback_archive_guard<'a>(
    guest: &Guest,
    staging: (&Path, &str),
    archives: impl IntoIterator<Item = &'a Archive>,
    downgrades: &[ubuntu_apt_plan::Downgrade],
) -> Result<Vec<String>> {
    let archives: Vec<_> = archives.into_iter().collect();
    let mut identities = BTreeSet::new();
    let mut policy = String::new();
    ensure!(!downgrades.is_empty(), "No Ubuntu rollback was approved.");
    for entry in downgrades {
        ensure!(
            entry.valid()
                && identities.insert((entry.name.as_str(), entry.architecture.as_str()))
                && archives
                    .iter()
                    .filter(|archive| {
                        archive.name == entry.name
                            && archive.architecture == entry.architecture
                            && archive.version == entry.selected_version
                    })
                    .count()
                    == 1,
            "The approved Ubuntu rollback for {} does not match a single staged archive.",
            entry.name
        );
        writeln!(
            policy,
            "{}\t{}\t{}\t{}",
            entry.name, entry.architecture, entry.installed_version, entry.selected_version,
        )?;
    }
    stage_archive_guard_with_policy(guest, staging, archives, Some(("apt-rollback", &policy)))
}

pub(super) fn stage_managed_update_archive_guard(
    guest: &Guest,
    staging: (&Path, &str),
    archives: &[Archive],
    managed: &BTreeSet<String>,
) -> Result<Vec<String>> {
    if managed.is_empty() && archives.is_empty() {
        return Ok(Vec::new());
    }
    super::recovery_archives::validate(archives)?;
    let mut policy = format!("{}\n", Architecture::native()?.as_str());
    for key in managed {
        writeln!(policy, "{key}")?;
    }
    stage_archive_guard_with_policy(
        guest,
        staging,
        archives,
        Some(("apt-update-environment", &policy)),
    )
}

fn verified_candidates<'a>(
    state: &State,
    publishers: &[(&Package, &'a Source)],
    reviewed_names: &BTreeSet<&str>,
    work: &Path,
    architectures: &[&str],
) -> Result<Vec<Candidate<'a>>> {
    let mut indexes = BTreeSet::new();
    let mut archives = BTreeMap::<_, Candidate<'a>>::new();
    for (package, source) in publishers {
        ensure!(
            package.name == source.package && reviewed_names.contains(package.name.as_str()),
            "An approved publisher feed did not match the reviewed Ubuntu package."
        );
        let catalog = Catalog::from(*source);
        if !indexes.insert(catalog) {
            continue;
        }
        for archive in ubuntu_publisher::companion_candidates(state, source, work, architectures)? {
            if reviewed_names.contains(archive.name.as_str()) {
                continue;
            }
            let key = (
                catalog,
                archive.name.clone(),
                archive.release.architecture.clone(),
                archive.release.version.clone(),
            );
            if let Some(previous) = archives.get(&key) {
                ensure!(
                    previous.archive.release.sha256 == archive.release.sha256
                        && previous.archive.release.size == archive.release.size
                        && previous.archive.metadata == archive.metadata,
                    "The approved publisher catalog returned conflicting records for {} {}.",
                    archive.name,
                    archive.release.version
                );
                continue;
            }
            let claims = relationship_targets(&parse_fields(&archive.metadata)?);
            archives.insert(
                key,
                Candidate {
                    archive,
                    source,
                    claims,
                },
            );
        }
    }
    Ok(archives.into_values().collect())
}

fn compatible_with_installed(
    state: &State,
    candidate: &Candidate<'_>,
    installed: &BTreeMap<&str, Vec<&Package>>,
) -> Result<bool> {
    let archive = &candidate.archive;
    for name in std::iter::once(&archive.name).chain(&candidate.claims) {
        for package in installed.get(name.as_str()).into_iter().flatten() {
            if !ubuntu_publisher::linked_companion(state, package, candidate.source)? {
                return Ok(false);
            }
            let arch = &archive.release.architecture;
            let same_slot =
                arch == &package.architecture || arch == "all" || package.architecture == "all";
            // APT already knows the installed version. Adding another copy of
            // it as a volatile candidate crashes older APT (Debian #1098702).
            if name == &archive.name
                && same_slot
                && debian_cmp(&archive.release.version, &package.version) != Ordering::Greater
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn unambiguous_candidates<'a>(
    candidates: impl Iterator<Item = (Catalog<'a>, &'a str, &'a BTreeSet<String>)>,
) -> Vec<bool> {
    let candidates: Vec<_> = candidates.collect();
    let mut packages = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    for &(catalog, name, claims) in &candidates {
        add_owner(&mut packages, name, catalog);
        for claim in claims {
            add_owner(&mut aliases, claim.as_str(), catalog);
        }
    }
    candidates
        .into_iter()
        .map(|(catalog, name, claims)| {
            packages[name] == Some(catalog)
                && claims.iter().all(|claim| {
                    packages
                        .get(claim.as_str())
                        .or_else(|| aliases.get(claim.as_str()))
                        == Some(&Some(catalog))
                })
        })
        .collect()
}

fn add_owner<'a>(
    owners: &mut BTreeMap<&'a str, Option<Catalog<'a>>>,
    name: &'a str,
    catalog: Catalog<'a>,
) {
    owners
        .entry(name)
        .and_modify(|owner| {
            if *owner != Some(catalog) {
                *owner = None;
            }
        })
        .or_insert(Some(catalog));
}

fn simulate(guest: &Guest, sources: &[String], args: &[String]) -> Result<String> {
    guest.exec(&apt_command(
        Configuration::Defaults,
        ["--simulate"]
            .into_iter()
            .chain(ubuntu_apt_plan::REMOVAL_OPTIONS)
            .chain(sources.iter().map(String::as_str))
            .chain(args.iter().map(String::as_str)),
    ))
}

fn distribution_names(
    guest: &Guest,
    (work, directory): (&Path, &str),
    candidates: &BTreeSet<&str>,
) -> Result<BTreeSet<String>> {
    if candidates.is_empty() {
        return Ok(BTreeSet::new());
    }
    let names = work.join("publisher-names");
    fs::write(
        &names,
        candidates.iter().copied().collect::<Vec<_>>().join("\n") + "\n",
    )?;
    let guest_names = format!("{directory}/publisher-names");
    guest.copy_into(
        &names,
        &guest_names,
        "Stage companion names for comparison with Ubuntu",
    )?;
    let output = guest.exec(&[
        "/usr/bin/bash",
        "-euo",
        "pipefail",
        "-c",
        r#"
indexes=$(/usr/bin/apt-get indextargets --format '$(FILENAME)' 'Identifier: Packages')
while IFS= read -r index; do
    if [ -n "$index" ]; then /usr/lib/apt/apt-helper cat-file "$index"; fi
done <<< "$indexes" | /usr/bin/awk '
    function emit(name) { if (name in wanted) { print name; delete wanted[name] } }
    NR == FNR { wanted[$1] = 1; next }
    /^Package:/ { emit($2) }
    /^[^[:space:]]/ { provides = ($1 == "Provides:") }
    provides && NF {
        line = $0
        sub(/^Provides:[[:space:]]*/, "", line)
        n = split(line, relations, ",")
        for (i = 1; i <= n; ++i) {
            target = relations[i]
            sub(/^[[:space:]]+/, "", target)
            sub(/[^a-z0-9+.-].*$/, "", target)
            emit(target)
        }
    }
' "$1" -
"#,
        "arch-deb-ubuntu-indexes",
        &guest_names,
    ])?;
    Ok(output.lines().map(str::to_owned).collect())
}

fn relationship_targets(fields: &BTreeMap<String, String>) -> BTreeSet<String> {
    ["provides", "replaces"]
        .into_iter()
        .filter_map(|name| fields.get(name))
        .flat_map(|value| value.split(','))
        .map(|relation| {
            relation
                .trim_start()
                .split(|character: char| {
                    character == ':' || character == '(' || character.is_ascii_whitespace()
                })
                .next()
                .unwrap_or_default()
        })
        .filter(|name| super::valid_package_name(name))
        .map(str::to_owned)
        .collect()
}

fn select_candidates<'a>(
    preview: &str,
    candidates: Vec<Candidate<'a>>,
) -> Result<Vec<Candidate<'a>>> {
    let mut named = BTreeMap::<String, Vec<Candidate<'a>>>::new();
    for candidate in candidates {
        named
            .entry(candidate.archive.name.clone())
            .or_default()
            .push(candidate);
    }
    let mut selected = Vec::new();
    for line in preview
        .lines()
        .filter_map(|line| line.strip_prefix("Inst "))
    {
        let (selector, state) = line
            .split_once(' ')
            .context("APT returned an incomplete installation preview.")?;
        let (name, specified_arch) = selector
            .split_once(':')
            .map_or((selector, None), |(name, arch)| (name, Some(arch)));
        let Some(candidates) = named.get_mut(name) else {
            continue;
        };
        let (_, release) = state
            .split_once('(')
            .context("APT did not report the proposed companion version.")?;
        let version = release
            .split_ascii_whitespace()
            .next()
            .context("APT returned an empty proposed companion version.")?;
        let reported = release
            .rfind("])")
            .and_then(|end| release[..end].rsplit_once(" ["))
            .map(|(_, arch)| arch);
        ensure!(
            specified_arch
                .zip(reported)
                .is_none_or(|(selector, archive)| selector == archive || archive == "all"),
            "APT reported conflicting architectures for the companion {selector}."
        );
        let architecture = reported.or(specified_arch);
        let positions: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                candidate.archive.release.version == version
                    && architecture
                        .is_none_or(|arch| candidate.archive.release.architecture == arch)
            })
            .map(|(index, _)| index)
            .collect();
        let [position] = positions.as_slice() else {
            anyhow::bail!(
                "APT’s proposal for {selector} {version} did not identify one signed companion archive."
            );
        };
        selected.push(candidates.swap_remove(*position));
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_distinct_catalogs_without_arbitrating_collisions() -> Result<()> {
        let first = Source::new(
            "first-app",
            "https://first.example/deb",
            "stable",
            "main",
            "https://first.example/deb/key.gpg",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        )?;
        let mut same_feed = first.clone();
        same_feed.package = "second-app".to_owned();
        let second = Source::new(
            "third-app",
            "https://second.example/deb",
            "stable",
            "main",
            "https://second.example/deb/key.gpg",
            "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
        )?;
        let first = Catalog::from(&first);
        let same_feed = Catalog::from(&same_feed);
        let second = Catalog::from(&second);
        assert_eq!(first, same_feed);
        let none = BTreeSet::new();
        let shared_alias = BTreeSet::from(["shared-virtual".to_owned()]);
        let first_alias = BTreeSet::from(["first-runtime".to_owned()]);
        let candidates = [
            (first, "first-runtime", &none),
            (same_feed, "first-runtime", &none),
            (second, "second-runtime", &none),
            (first, "overlapping-package", &none),
            (second, "overlapping-package", &none),
            (first, "first-provider", &shared_alias),
            (second, "second-provider", &shared_alias),
            (second, "cross-catalog-alias", &first_alias),
            (same_feed, "same-catalog-alias", &first_alias),
        ];
        assert_eq!(
            unambiguous_candidates(candidates.into_iter()),
            [true, true, true, false, false, false, false, false, true]
        );
        Ok(())
    }
}
