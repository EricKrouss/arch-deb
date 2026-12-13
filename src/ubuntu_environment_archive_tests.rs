use sha2::{Digest, Sha256};

use super::*;

#[test]
#[ignore = "requires disposable Arch, rootless Podman, and the signed --environment-archive-recovery fixture"]
fn ubuntu_guest_recovers_signed_environment_archives() -> Result<()> {
    const APP: &str = "archdeb-transition-app";
    const SECOND: &str = "archdeb-transition-second-app";
    const OLD: &str = "archdeb-transition-engine-old";
    const LEGACY: &str = "archdeb-transition-legacy";
    const NEW: &str = "archdeb-transition-engine-new";
    const DATA: &str = "archdeb-transition-data";
    const SYSTEM: &str = "archdeb-transition-system";
    const UNAFFECTED: &str = "archdeb-transition-unaffected";
    const SOURCE: &str = "/etc/apt/sources.list.d/archdeb-transition.sources";
    const REPOSITORY: &str = "/usr/share/archdeb-transition/repository";
    const APT_CONF: &str = "/etc/apt/apt.conf.d/99archdeb-qa-source";
    const SENTINEL: &str = "/tmp/archdeb-environment-archive-interrupt";
    const V1: &str = "1.0-1";
    const V2: &str = "2.0-1";

    let (fixture, release) = tests::qa_fixture()?;
    ensure!(
        !fixture.join("state").try_exists()?,
        "Run environment archive recovery with fresh disposable fixture state."
    );
    let native = Architecture::native()?.as_str();
    let apps = [(APP, "all"), (SECOND, native)];
    let progress = |message: &str| println!("{message}");
    let with_guest = |action: &dyn Fn(&Guest) -> Result<()>| -> Result<()> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        action(&guest)
    };
    let reviewed = [
        (APP, "all"),
        (SECOND, native),
        (OLD, "all"),
        (LEGACY, "all"),
        (UNAFFECTED, "all"),
        ("archdeb-transition-source", "all"),
    ]
    .map(|(name, architecture)| fixture.join(format!("packages/{name}_{V1}_{architecture}.deb")));
    println!("{}", install(&review_files(&reviewed)?, release, progress)?);
    let cache = State::ubuntu_directory(release)?.join("recovery-archives");
    let mut expected = Vec::new();
    for (name, architecture) in apps {
        let package = installed_package(release, name, architecture)?;
        assert_eq!(package.version, V1);
        let bytes = fs::read(fixture.join(format!("upgrade/{name}_{V2}_{architecture}.deb")))?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        expected.push((name, architecture, digest, bytes));
    }

    with_guest(&|guest| {
        let staging = guest.package_staging_directory()?;
        let package_path = format!("{staging}/{SYSTEM}_{V1}_all.deb");
        guest.copy_into(
            &fixture.join(format!("packages/{SYSTEM}_{V1}_all.deb")),
            &package_path,
            "Copy the disposable environment-only package",
        )?;
        guest.exec(&["/usr/bin/dpkg", "--install", "--", &package_path])?;
        guest.exec(&["/usr/bin/rm", "--", &package_path])?;
        guest.exec(&["/usr/bin/rmdir", "--", &staging])?;
        guest.exec(&["/usr/bin/apt-mark", "manual", SYSTEM])?;
        guest.exec(&["/usr/bin/apt-mark", "auto", OLD, LEGACY])?;
        guest.exec(&[
            "/bin/sh",
            "-ec",
            r#"printf 'owner=first\n' > /etc/archdeb-transition-app.conf
printf 'owner=second\n' > /etc/archdeb-transition-second-app.conf
printf 'Dir::Etc::sourcelist "%s";\nDir::Etc::sourceparts "-";\n' "$1" > "$2""#,
            "archdeb-qa",
            SOURCE,
            APT_CONF,
        ])?;
        Ok(())
    })?;

    let removals = [OLD, LEGACY].map(|name| Removal {
        name: name.into(),
        architecture: "all".into(),
        version: V1.into(),
    });
    let cancel = |proposed: &[Removal]| {
        assert_eq!(proposed, removals);
        false
    };
    let canceled =
        update_with_configuration(release, Configuration::Defaults, Some(&cancel), progress)
            .expect_err("Declining the approved replacement must cancel the environment upgrade.");
    assert!(canceled.is::<ubuntu_apt_plan::RemovalCancelled>());
    assert!(recovery_releases()?.is_empty());
    for (name, architecture, digest, _) in &expected {
        assert_eq!(installed_package(release, name, architecture)?.version, V1);
        assert!(!cache.join(format!("{digest}.deb")).try_exists()?);
    }
    println!(
        "Canceling the exact old-engine and legacy removal plan kept both apps and left no pending upgrade archive."
    );

    with_guest(&|guest| {
        guest.exec(&["/usr/bin/touch", SENTINEL])?;
        Ok(())
    })?;
    let approve = |proposed: &[Removal]| {
        assert_eq!(proposed, removals);
        true
    };
    let failure =
        update_with_configuration(release, Configuration::Defaults, Some(&approve), progress)
            .expect_err("The opted-in second app must stop its v2 postinst.");
    assert!(
        format!("{failure:#}")
            .contains("Interrupted signed Ubuntu environment fixture configuration."),
        "{failure:#}"
    );
    assert_eq!(recovery_releases()?, [release]);
    with_guest(&|guest| {
        let half_configured = guest.packages_in_states(|status| status == "half-configured")?;
        assert!(half_configured.iter().any(|package| package.name == SECOND
            && package.version == V2
            && package.architecture == native));
        Ok(())
    })?;
    {
        let state = State::open_ubuntu(release)?;
        let pending = configuration_record(&state)?;
        assert_eq!(pending.removals, removals);
        assert_eq!(pending.archives.len(), expected.len());
        for (name, architecture, digest, bytes) in &expected {
            let archive = pending
                .archives
                .iter()
                .find(|archive| archive.name == *name && archive.architecture == *architecture)
                .with_context(|| {
                    format!("No approved environment archive was journaled for {name}.")
                })?;
            assert_eq!(archive.version, V2);
            assert_eq!(archive.digest, *digest);
            assert_eq!(archive.size, bytes.len() as u64);
            assert_eq!(fs::read(cache.join(format!("{digest}.deb")))?, *bytes);
        }
    }
    for name in [DATA, NEW, SYSTEM] {
        let bytes = fs::read(fixture.join(format!("upgrade/{name}_{V2}_all.deb")))?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        assert!(!cache.join(format!("{digest}.deb")).try_exists()?);
    }
    println!(
        "The interrupted signed package transaction retained only the two exact managed app archives, with no dependency or unmanaged environment archives."
    );

    with_guest(&|guest| {
        guest.exec(&[
            "/bin/sh",
            "-ec",
            r#"mv -- "$1" "$1.disabled"
mv -- "$2" "$2.offline"
printf '%s\n' 'Dir::Etc::sourcelist "/dev/null";' 'Dir::Etc::sourceparts "-";' > "$3"
rm -- "$4"
test ! -e "$1" && test ! -e "$2""#,
            "archdeb-qa",
            SOURCE,
            REPOSITORY,
            APT_CONF,
            SENTINEL,
        ])?;
        Ok(())
    })?;
    println!(
        "{}",
        resume_configuration_with_mode(release, Configuration::Defaults, progress)?
    );
    assert!(recovery_releases()?.is_empty());
    {
        let state = State::open_ubuntu(release)?;
        let installed_archives = recovery_archives::installed(&state)?;
        for (name, architecture, digest, _) in &expected {
            assert!(
                installed_archives.iter().any(|archive| {
                    archive.name == *name
                        && archive.architecture == *architecture
                        && archive.version == V2
                        && archive.digest == *digest
                }),
                "Resume did not publish the exact installed archive for {name}."
            );
        }
        let tracked = tracked(&state)?;
        for untracked in [OLD, LEGACY, DATA, NEW, SYSTEM] {
            assert!(!tracked.contains(untracked));
        }
    }
    for (name, architecture, _, _) in expected {
        let installed = installed_package(release, name, architecture)?;
        assert_eq!(installed.version, V2);
        assert!(installed.publisher.is_none());
        assert!(reinstall_available(&installed)?);
        let payload = format!("/usr/share/{name}/payload");
        with_guest(&|guest| {
            guest.exec(&["/usr/bin/rm", "--", &payload])?;
            Ok(())
        })?;
        println!(
            "{}",
            reinstall(&installed, Configuration::Defaults, progress)?
        );
        with_guest(&|guest| {
            assert_eq!(
                guest.exec(&["/usr/bin/cat", &payload])?.trim(),
                format!("{name} {V2}")
            );
            Ok(())
        })?;
        assert_eq!(installed_package(release, name, architecture)?, installed);
    }
    with_guest(&|guest| {
        let packages = guest.packages()?;
        for name in [DATA, NEW, SYSTEM] {
            assert!(
                packages
                    .iter()
                    .any(|package| package.name == name && package.version == V2)
            );
        }
        assert!(
            !packages
                .iter()
                .any(|package| package.name == OLD || package.name == LEGACY)
        );
        let automatic = guest.exec(&["/usr/bin/apt-mark", "showauto"])?;
        assert!(automatic.lines().any(|name| name == DATA));
        assert!(automatic.lines().any(|name| name == NEW));
        let manual = guest.exec(&["/usr/bin/apt-mark", "showmanual"])?;
        for name in [APP, SECOND, SYSTEM] {
            assert!(manual.lines().any(|package| package == name));
        }
        for (path, expected) in [
            ("/etc/archdeb-transition-app.conf", "owner=first"),
            ("/etc/archdeb-transition-second-app.conf", "owner=second"),
            (
                "/etc/archdeb-transition-engine-old.conf",
                "legacy-engine=yes",
            ),
        ] {
            assert_eq!(guest.exec(&["/usr/bin/cat", path])?.trim(), expected);
        }
        assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
        Ok(())
    })?;
    assert_eq!(installed_package(release, UNAFFECTED, "all")?.version, V1);
    assert!(recovery_releases()?.is_empty());
    println!(
        "Offline Resume and both exact app reinstalls preserved the edited conffiles, APT marks, approved replacements, and unmanaged environment upgrade."
    );
    Ok(())
}
