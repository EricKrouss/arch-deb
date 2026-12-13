use super::*;

const APP: &str = "archdeb-publisher-architecture";
const EXECUTABLE: &str = "/usr/bin/archdeb-publisher-architecture";
const CONFFILE: &str = "/etc/archdeb-publisher-architecture.conf";
const LOCAL_CONFIGURATION: &str = "local_override=preserved";

#[test]
#[ignore = "requires rootless Podman and the disposable signed architecture transition publisher fixture"]
fn ubuntu_guest_signed_publisher_update_changes_main_architecture() -> Result<()> {
    let native = Architecture::native()?.as_str();
    let (fixture, release) = tests::qa_fixture()?;
    let repository = fs::read_to_string(fixture.join("publisher-url"))?;
    let fingerprint = fs::read_to_string(fixture.join("publisher-fingerprint"))?;
    let repository = repository.trim();
    let source = Source::new(
        APP,
        repository,
        "stable",
        "main",
        &format!("{repository}/publisher-key.gpg"),
        fingerprint.trim(),
    )?;
    let feed = fixture.join("feed-v2");
    ensure!(fs::read_link(&feed)? == Path::new("snapshot-v1"));
    let progress = |message: &str| println!("{message}");
    let archive = |version: &str, architecture: &str| {
        fixture.join(format!("packages/{APP}_{version}_{architecture}.deb"))
    };
    let verify = |version: &str,
                  architecture: &str,
                  configuration: &str|
     -> Result<(Package, recovery_archives::Archive)> {
        let package = installed_package(release, APP, architecture)?;
        assert_eq!(package.version, version);
        assert!(package.publisher_verified);
        assert_eq!(publisher_source(&package)?, Some(source.clone()));
        assert_eq!(installed()?.len(), 1);
        assert!(package.launchable);
        assert_eq!(package.menu_entries.len(), 1);

        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        let configured = guest.packages()?;
        assert_eq!(configured.iter().filter(|item| item.name == APP).count(), 1);
        assert!(configured.iter().any(|item| item.matches_payload(&package)));
        assert_eq!(
            guest.exec(&[EXECUTABLE])?,
            format!("{version} {architecture}\n{configuration}\n")
        );
        assert_eq!(
            guest
                .exec(&["/usr/bin/apt-mark", "showmanual", APP])?
                .trim(),
            APP
        );
        assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());

        let receipts: Vec<_> = recovery_archives::installed(&state)?
            .into_iter()
            .filter(|record| record.name == APP)
            .collect();
        let [saved] = receipts.as_slice() else {
            anyhow::bail!("Expected one recovery archive for {APP}.");
        };
        assert!(saved.matches(&package));
        let scratch = tempfile::tempdir()?;
        let copy = scratch.path().join("receipt.deb");
        recovery_archives::copy_verified(&state, saved, &copy)?;
        assert_eq!(fs::read(copy)?, fs::read(archive(version, architecture))?);
        Ok((package, saved.clone()))
    };

    let review = review_files(&[archive("1.0-1", "all")])?;
    println!("{}", install(&review, release, progress)?);
    let initial = installed_package(release, APP, "all")?;
    assert!(matches!(
        configure_publisher(&initial, source.clone())?,
        PublisherCheck::Current
    ));
    let (mut package, mut old_archive) = verify("1.0-1", "all", "publisher_default=1.0-1")?;
    {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(&[
            "/bin/sh",
            "-ec",
            "printf '%s\\n' \"$1\" > \"$2\"",
            "archdeb-publisher-architecture-test",
            LOCAL_CONFIGURATION,
            CONFFILE,
        ])?;
    }

    for (snapshot, version, architecture) in [
        ("snapshot-v2", "2.0-1", native),
        ("snapshot-v3", "3.0-1", "all"),
    ] {
        let next = fixture.join("feed-next");
        std::os::unix::fs::symlink(snapshot, &next)?;
        fs::rename(next, &feed)?;
        let PublisherCheck::Available(update) = check_publisher(&package)? else {
            anyhow::bail!("The publisher did not offer the signed {architecture} update.");
        };
        assert_eq!(update.version, version);
        assert_eq!(update.architecture, architecture);
        assert!(!update.links_feed);
        println!(
            "{}",
            apply_publisher_update(&package, &update, Configuration::Defaults, progress)?
        );
        let (updated, saved) = verify(version, architecture, LOCAL_CONFIGURATION)?;
        assert!(installed_package(release, APP, &package.architecture).is_err());
        {
            let state = State::open_ubuntu(release)?;
            assert!(
                !state
                    .directory()
                    .join(format!(
                        "ubuntu-publisher-{APP}.{}.json",
                        package.architecture
                    ))
                    .try_exists()?
            );
            assert!(!recovery_archives::has_object(
                state.directory(),
                &old_archive
            )?);
        }

        let requests = fs::read_to_string(fixture.join("https.log"))?;
        let request = format!("GET /pool/{APP}_{version}_{architecture}.deb ");
        assert_eq!(requests.matches(&request).count(), 1);
        for stale in [&package, &updated] {
            assert!(
                apply_publisher_update(stale, &update, Configuration::Defaults, progress).is_err()
            );
        }
        assert_eq!(fs::read_to_string(fixture.join("https.log"))?, requests);
        println!(
            "Verified the signed {} -> {architecture} update to {version} and rejected stale approval.",
            package.architecture
        );
        package = updated;
        old_archive = saved;
    }

    assert!(matches!(
        check_publisher(&package)?,
        PublisherCheck::Current
    ));
    println!("{}", remove(&package, progress)?);
    assert!(installed()?.is_empty());
    let state = State::open_ubuntu(release)?;
    assert!(
        !state
            .directory()
            .join(format!("ubuntu-publisher-{APP}.all.json"))
            .try_exists()?
    );
    assert!(!recovery_archives::has_object(
        state.directory(),
        &old_archive
    )?);
    let guest =
        Guest::open(&state, release, false, &progress)?.context("No disposable Ubuntu guest.")?;
    assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());
    assert_eq!(
        guest.exec(&["/usr/bin/cat", CONFFILE])?.trim(),
        LOCAL_CONFIGURATION
    );
    Ok(())
}
