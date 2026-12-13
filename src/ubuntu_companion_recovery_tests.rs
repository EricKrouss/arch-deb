use super::*;

#[test]
#[ignore = "requires disposable Arch, rootless Podman and the signed interruption fixture"]
fn ubuntu_guest_recovers_signed_companion_transaction() -> Result<()> {
    const APP: &str = "archdeb-custom-publisher";
    const COMPANION: &str = "archdeb-publisher-companion";
    const RUNTIME: &str = "archdeb-publisher-runtime";
    const MEMBERS: [&str; 3] = [APP, COMPANION, RUNTIME];
    const APP_BIN: &str = "/usr/bin/archdeb-custom-publisher";
    const SENTINEL_DIR: &str = "/var/lib/archdeb-companion-recovery";
    const SENTINEL: &str = "/var/lib/archdeb-companion-recovery/fail-configure";

    let (fixture, release) = tests::qa_fixture()?;
    let repo = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_REPO")?;
    let fingerprint = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_FINGERPRINT")?;
    let source = Source::new(
        APP,
        &repo,
        "stable",
        "main",
        &format!("{repo}/publisher-key.gpg"),
        &fingerprint,
    )?;
    let progress = |message: &str| println!("{message}");
    let seed = review_files(&[fixture.join("seed/archdeb-companion-recovery-seed_1.0-1_all.deb")])?;
    println!("{}", install(&seed, release, progress)?);
    let seeded = installed_package(release, "archdeb-companion-recovery-seed", "all")?;
    println!("{}", remove(&seeded, progress)?);

    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(args)
    };
    let requests = || fs::read_to_string(fixture.join("https.log"));
    let feed = fixture.join("feed-v2");
    ensure!(
        fs::read_link(&feed)? == Path::new("feed-v1"),
        "Serve the signed fixture from its initial feed-v1 snapshot."
    );
    let switch_feed = |snapshot: &str| -> Result<()> {
        let next = fixture.join("feed-next");
        std::os::unix::fs::symlink(snapshot, &next)?;
        fs::rename(next, &feed)?;
        Ok(())
    };
    fs::create_dir(fixture.join("feed-offline"))?;
    let verify_interruption = |version: &str| -> Result<()> {
        assert_eq!(recovery_releases()?, [release]);
        let status = exec(&[
            "/usr/bin/dpkg-query",
            "--show",
            "--showformat",
            DPKG_FORMAT,
            COMPANION,
        ])?;
        assert_eq!(
            status.trim(),
            format!("half-configured\t{COMPANION}\t{version}\tall")
        );
        let state = State::open_ubuntu(release)?;
        let record = configuration_record(&state)?;
        for name in MEMBERS {
            let archive = record
                .archives
                .iter()
                .find(|archive| {
                    archive.name == name
                        && archive.version == version
                        && archive.architecture == "all"
                })
                .with_context(|| {
                    format!("The interrupted transaction did not retain {name} {version}.")
                })?;
            assert!(
                record
                    .publishers
                    .iter()
                    .any(|binding| binding_matches_archive(binding, archive))
            );
            assert!(recovery_archives::has_object(state.directory(), archive)?);
        }
        Ok(())
    };
    let resume_offline = |snapshot: &str| -> Result<()> {
        switch_feed("feed-offline")?;
        let unreachable = Command::new("/usr/bin/curl")
            .args(["--fail", "--silent", "--noproxy", "*", "--max-time", "4"])
            .arg(format!("{repo}/dists/stable/InRelease"))
            .output()?;
        assert!(!unreachable.status.success());
        let previous_requests = requests()?;
        exec(&["/usr/bin/rm", "--", SENTINEL])?;
        println!(
            "{}",
            resume_configuration_with_mode(release, Configuration::Defaults, progress)?
        );
        assert_eq!(requests()?, previous_requests);
        assert!(recovery_releases()?.is_empty());
        switch_feed(snapshot)
    };
    let verify_bundle = |version: &str, directory: &str| -> Result<Package> {
        let packages = installed()?;
        assert_eq!(
            packages.len(),
            1,
            "Only the explicitly installed app belongs in the desktop inventory."
        );
        let root = packages
            .into_iter()
            .next()
            .context("The configured publisher app is missing.")?;
        assert_eq!(root.name, APP);
        assert_eq!(root.version, version);
        assert!(root.publisher_verified);
        {
            let state = State::open_ubuntu(release)?;
            let guest = Guest::open(&state, release, false, &progress)?
                .context("No configured Ubuntu bundle.")?;
            let packages = guest.packages()?;
            let receipts = recovery_archives::installed(&state)?;
            let scratch = tempfile::tempdir_in(&fixture)?;
            for name in MEMBERS {
                let package = packages
                    .iter()
                    .find(|package| package.name == name)
                    .with_context(|| format!("The configured bundle is missing {name}."))?;
                assert_eq!(package.version, version);
                if name != APP {
                    assert!(ubuntu_publisher::linked_companion(
                        &state, package, &source
                    )?);
                }
                let archive = receipts
                    .iter()
                    .find(|archive| archive.matches(package))
                    .with_context(|| format!("No active exact archive receipt for {name}."))?;
                let archive_name = format!("{name}_{version}_all.deb");
                let copy = scratch.path().join(&archive_name);
                recovery_archives::copy_verified(&state, archive, &copy)?;
                assert_eq!(
                    fs::read(copy)?,
                    fs::read(fixture.join(directory).join(archive_name))?
                );
            }
            assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());
        }
        let automatic = exec(&["/usr/bin/apt-mark", "showauto", APP, COMPANION, RUNTIME])?;
        assert_eq!(
            automatic.lines().collect::<BTreeSet<_>>(),
            BTreeSet::from([COMPANION, RUNTIME])
        );
        assert_eq!(exec(&["/usr/bin/apt-mark", "showmanual", APP])?.trim(), APP);
        assert_eq!(
            exec(&[APP_BIN])?,
            format!(
                "publisher app {version}\npublisher companion {version}\npublisher runtime {version}\n"
            )
        );
        Ok(root)
    };

    exec(&["/usr/bin/mkdir", "-p", SENTINEL_DIR])?;
    exec(&["/usr/bin/touch", SENTINEL])?;
    let root = review_files(&[fixture.join(format!("packages/{APP}_1.0-1_all.deb"))])?;
    let interrupted = install_with_publisher_dependencies(
        &root,
        release,
        Configuration::Defaults,
        PublisherDependencies::Explicit(Box::new(source.clone())),
        None,
        progress,
    )
    .expect_err("The signed v1 companion must fail in postinst.");
    assert!(format!("{interrupted:#}").contains("exit status 42"));
    verify_interruption("1.0-1")?;
    resume_offline("feed-v1")?;
    let original = verify_bundle("1.0-1", "packages")?;
    println!(
        "Offline Resume configured the signed v1 bundle, kept all exact archive receipts, and preserved automatic dependency marking."
    );

    switch_feed("snapshot-v2")?;
    let PublisherCheck::Available(update) = check_publisher(&original)? else {
        anyhow::bail!("The recovered publisher app did not offer the signed v2 update.");
    };
    assert_eq!(update.version, "2.0-1");
    exec(&["/usr/bin/touch", SENTINEL])?;
    let interrupted = apply_publisher_update_with_dependencies(
        &original,
        &update,
        Configuration::Defaults,
        true,
        None,
        progress,
    )
    .expect_err("The signed v2 companion must fail in postinst.");
    assert!(format!("{interrupted:#}").contains("exit status 42"));
    verify_interruption("2.0-1")?;
    resume_offline("snapshot-v2")?;
    let upgraded = verify_bundle("2.0-1", "upgrade")?;
    println!(
        "The recovered v1 dependency receipts allowed a signed v2 upgrade. Offline Resume restored the v2 receipts and the app ran with both v2 dependencies."
    );

    println!("{}", remove(&upgraded, progress)?);
    let automatic = exec(&["/usr/bin/apt-mark", "showauto", COMPANION, RUNTIME])?;
    assert_eq!(
        automatic.lines().collect::<BTreeSet<_>>(),
        BTreeSet::from([COMPANION, RUNTIME])
    );
    let review = |removals: &[Removal]| {
        let names: BTreeSet<_> = removals.iter().map(|item| item.name.as_str()).collect();
        names.contains(COMPANION) && names.contains(RUNTIME) && !names.contains("bash")
    };
    println!(
        "{}",
        remove_unused_with_confirmation(release, &review, progress)?
    );
    assert!(installed()?.is_empty());
    let state = State::open_ubuntu(release)?;
    for name in MEMBERS {
        assert!(
            !recovery_archives::installed(&state)?
                .iter()
                .any(|archive| archive.name == name)
        );
    }
    assert!(!requests()?.contains("GET /pool/bash_"));
    assert!(!requests()?.contains("GET /pool/archdeb-publisher-shadow_"));
    println!(
        "Uninstall and reviewed cleanup removed the signed bundle and its archive receipts while protecting Ubuntu's bash."
    );
    Ok(())
}
