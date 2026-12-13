use super::*;

#[test]
#[ignore = "requires rootless Podman and a disposable Arch system with the reinstall fixture"]
fn ubuntu_guest_installs_an_approved_older_archive() -> Result<()> {
    const APP: &str = "archdeb-reinstall-app";
    const CONFIG: &str = "/etc/archdeb-reinstall.conf";
    let (fixture, release) = super::tests::qa_fixture()?;
    let progress = |message: &str| println!("{message}");
    let newer = review_files(&[fixture.join("upgrade/archdeb-reinstall-app_2.0-1_all.deb")])?;
    let older = review_files(&[fixture.join("packages/archdeb-reinstall-app_1.0-1_all.deb")])?;
    install(&newer, release, progress)?;
    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("Open the disposable Ubuntu environment")?;
        guest.exec(args)
    };
    exec(&[
        "/bin/sh",
        "-ec",
        "printf '%s\\n' setting=owner > \"$1\"",
        "arch-deb-test",
        CONFIG,
    ])?;
    let apply = |confirm| {
        install_with_reviewed_changes(
            &older,
            release,
            Configuration::Defaults,
            InstallOptions::default(),
            None,
            confirm,
            progress,
        )
    };
    assert!(apply(None).is_err());
    let expected = [Downgrade {
        name: APP.into(),
        architecture: "all".into(),
        installed_version: "2.0-1".into(),
        selected_version: "1.0-1".into(),
    }];
    let decline = |changes: &[Downgrade]| {
        assert_eq!(changes, expected);
        false
    };
    let cancelled = apply(Some(&decline)).unwrap_err();
    assert!(cancelled.is::<DowngradeCancelled>());
    assert_eq!(installed_package(release, APP, "all")?.version, "2.0-1");
    assert!(recovery_releases()?.is_empty());

    let approve = |changes: &[Downgrade]| {
        assert_eq!(changes, expected);
        true
    };
    println!("{}", apply(Some(&approve))?);
    let restored = installed_package(release, APP, "all")?;
    assert_eq!(restored.version, "1.0-1");
    assert!(reinstall_available(&restored)?);
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "setting=owner");
    assert_eq!(
        exec(&["/usr/bin/archdeb-reinstall-app"])?.trim(),
        "restored payload 1.0-1"
    );
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    remove(&restored, progress)?;
    Ok(())
}

#[test]
#[ignore = "requires rootless Podman and a disposable Arch system with the reinstall fixture"]
fn ubuntu_guest_reinstall_configured_package() -> Result<()> {
    const APP: &str = "archdeb-reinstall-app";
    const CONFIG: &str = "/etc/archdeb-reinstall.conf";
    const RECEIPT: &str = "/var/lib/archdeb-reinstall/configure";
    const NEIGHBOR: &str = "/usr/share/archdeb-reinstall-neighbor/payload";
    const BINARY: &str = "/usr/bin/archdeb-reinstall-app";
    const FAIL_CONFIGURE: &str = "/var/lib/archdeb-reinstall/fail-configure";

    let fixture = std::env::var_os("ARCH_DEB_UBUNTU_QA_FIXTURE")
        .map(PathBuf::from)
        .context("Set ARCH_DEB_UBUNTU_QA_FIXTURE to the disposable reinstall fixture.")?;
    let qa_state = fixture.join("state");
    ensure!(
        runtime_available()
            && fixture.is_absolute()
            && std::env::var_os("XDG_STATE_HOME").as_deref() == Some(qa_state.as_os_str())
            && !qa_state.try_exists()?,
        "Use a disposable rootless Arch system with XDG_STATE_HOME set to the fixture’s new state directory."
    );
    let release = std::env::var("ARCH_DEB_UBUNTU_QA_RELEASE")
        .ok()
        .map(|release| release.parse::<Release>())
        .transpose()?
        .unwrap_or_default();
    let progress = |message: &str| println!("{message}");
    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(args)
    };
    let review = review_files(&[
        fixture.join("packages/archdeb-reinstall-app_1.0-1_all.deb"),
        fixture.join("packages/archdeb-reinstall-neighbor_1.0-1_all.deb"),
    ])?;
    println!("{}", install(&review, release, progress)?);
    let package = installed_package(release, APP, "all")?;
    assert_eq!(package.version, "1.0-1");
    assert!(reinstall_available(&package)?);
    exec(&[
        "/bin/sh",
        "-ec",
        "printf '%s\\n' setting=owner > \"$1\"; rm -- \"$2\"",
        "archdeb-test",
        CONFIG,
        BINARY,
    ])?;

    let cached_archive = {
        let state = State::open_ubuntu(release)?;
        let archive = recovery_archives::installed(&state)?
            .into_iter()
            .find(|archive| archive.matches(&package))
            .context("The installed package has no archive receipt.")?;
        state
            .directory()
            .join("recovery-archives")
            .join(format!("{}.deb", archive.digest))
    };
    let backup = cached_archive.with_extension("original");
    fs::rename(&cached_archive, &backup)?;
    assert!(!reinstall_available(&package)?);
    assert!(reinstall(&package, Configuration::Defaults, progress).is_err());
    let mut corrupted = fs::read(&backup)?;
    corrupted[0] ^= 1;
    fs::write(&cached_archive, corrupted)?;
    let rejected = reinstall(&package, Configuration::Defaults, progress).unwrap_err();
    assert!(format!("{rejected:#}").contains("checksum"));
    fs::rename(&backup, &cached_archive)?;
    assert!(exec(&["/usr/bin/test", "-x", BINARY]).is_err());
    assert_eq!(exec(&["/usr/bin/cat", RECEIPT])?.lines().count(), 1);
    assert!(recovery_releases()?.is_empty());
    println!("Missing and corrupted archive copies did not initiate a package transaction.");

    println!(
        "{}",
        reinstall(&package, Configuration::Defaults, progress)?
    );
    assert_eq!(exec(&[BINARY])?.trim(), "restored payload 1.0-1");
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "setting=owner");
    assert_eq!(exec(&["/usr/bin/cat", RECEIPT])?.lines().count(), 2);
    assert_eq!(
        exec(&["/usr/bin/cat", NEIGHBOR])?.trim(),
        "unchanged neighbor"
    );
    assert_eq!(
        installed_package(release, APP, "all")?.version,
        package.version
    );
    println!(
        "Exact-version reinstall restored the executable and reran configuration while keeping the edited conffile and neighboring package."
    );

    exec(&["/usr/bin/touch", FAIL_CONFIGURE])?;
    assert!(reinstall(&package, Configuration::Defaults, progress).is_err());
    assert_eq!(recovery_releases()?, [release]);
    exec(&["/usr/bin/rm", "--", FAIL_CONFIGURE])?;
    println!(
        "{}",
        resume_configuration_with_mode(release, Configuration::Defaults, progress)?
    );
    assert!(recovery_releases()?.is_empty());
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "setting=owner");
    assert!(reinstall_available(&installed_package(
        release, APP, "all"
    )?)?);
    println!(
        "A failed reinstall could be resumed without losing configuration or the original archive."
    );

    let candidate = "archdeb-reinstall-app_2.0-1_all.deb";
    let download = tempfile::tempdir_in(&fixture)?;
    let downloaded = download.path().join(candidate);
    fs::copy(fixture.join("upgrade").join(candidate), &downloaded)?;
    let original = fs::read(&downloaded)?;
    let upgrade = review_files(&[downloaded])?;
    exec(&["/usr/bin/touch", FAIL_CONFIGURE])?;
    assert!(install(&upgrade, release, progress).is_err());
    assert_eq!(recovery_releases()?, [release]);
    assert_eq!(
        exec(&[
            "/usr/bin/dpkg-query",
            "--show",
            "--showformat",
            DPKG_FORMAT,
            APP
        ])?
        .trim(),
        "half-configured\tarchdeb-reinstall-app\t2.0-1\tall"
    );
    drop(download);
    exec(&["/usr/bin/rm", "--", FAIL_CONFIGURE])?;
    println!(
        "{}",
        resume_configuration_with_mode(release, Configuration::Defaults, progress)?
    );
    assert!(recovery_releases()?.is_empty());
    let upgraded = installed_package(release, APP, "all")?;
    assert_eq!(upgraded.version, "2.0-1");
    assert!(reinstall_available(&upgraded)?);
    {
        let state = State::open_ubuntu(release)?;
        let receipt = recovery_archives::installed(&state)?
            .into_iter()
            .find(|archive| archive.matches(&upgraded))
            .context("Resume did not retain the exact configured upgrade archive.")?;
        let copy = tempfile::tempdir_in(&fixture)?;
        let archive = copy.path().join("receipt.deb");
        recovery_archives::copy_verified(&state, &receipt, &archive)?;
        assert_eq!(fs::read(archive)?, original);
    }
    exec(&["/usr/bin/rm", "--", BINARY])?;
    println!(
        "{}",
        reinstall(&upgraded, Configuration::Defaults, progress)?
    );
    println!(
        "A resumed upgrade retained the exact v2 bytes and could reinstall after its original download was removed."
    );
    assert!(!reinstall_available(&package)?);
    assert!(reinstall(&package, Configuration::Defaults, progress).is_err());
    assert_eq!(exec(&[BINARY])?.trim(), "restored payload 2.0-1");
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "setting=owner");
    assert_eq!(
        exec(&["/usr/bin/cat", NEIGHBOR])?.trim(),
        "unchanged neighbor"
    );
    println!("A stale reinstall selection could not downgrade the newer installed package.");
    Ok(())
}
