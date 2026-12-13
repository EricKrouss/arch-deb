use super::*;

#[test]
#[ignore = "requires rootless Podman and a disposable Arch system with the repeated recovery fixture"]
fn ubuntu_guest_repeated_archive_recovery() -> Result<()> {
    const APP: &str = "archdeb-repeated-recovery";
    const FILE: &str = "archdeb-repeated-recovery_1.0-1_all.deb";
    const CONFIG: &str = "/etc/archdeb-repeated-recovery.conf";
    const BINARY: &str = "/usr/bin/archdeb-repeated-recovery";
    const LAUNCHER: &str = "/usr/share/applications/archdeb-repeated-recovery.desktop";
    const FAIL_REMOVE: &str = "/var/lib/archdeb-repeated-recovery/fail-remove";
    const FAIL_PREINST: &str = "/var/lib/archdeb-repeated-recovery/fail-preinst";
    const FAIL_CONFIGURE: &str = "/var/lib/archdeb-repeated-recovery/fail-configure";

    let (fixture, release) = tests::qa_fixture()?;
    let progress = |message: &str| println!("{message}");
    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(args)
    };
    let dpkg = || {
        exec(&[
            "/usr/bin/dpkg-query",
            "--show",
            "--showformat",
            DPKG_FORMAT,
            APP,
        ])
    };
    let incoming = tempfile::tempdir_in(&fixture)?;
    let supplied = incoming.path().join(FILE);
    fs::copy(fixture.join("packages").join(FILE), &supplied)?;
    let bytes = fs::read(&supplied)?;
    let review = review_files(std::slice::from_ref(&supplied))?;
    println!("{}", install(&review, release, progress)?);
    let package = installed_package(release, APP, "all")?;
    exec(&[
        "/bin/sh",
        "-ec",
        "printf '%s\\n' setting=owner > \"$1\"",
        "archdeb-test",
        CONFIG,
    ])?;
    exec(&["/usr/bin/touch", FAIL_REMOVE])?;
    let removal = remove(&package, progress).expect_err("The package postrm must stop removal.");
    assert!(format!("{removal:#}").contains("exit status 23"));
    assert_eq!(
        dpkg()?.trim(),
        "half-installed\tarchdeb-repeated-recovery\t1.0-1\tall"
    );
    assert_eq!(recovery_releases()?, [release]);
    let archive = {
        let state = State::open_ubuntu(release)?;
        let archive = recovery_archives::installed(&state)?
            .into_iter()
            .find(|archive| archive.matches(&package))
            .context("The original installation must have a saved archive receipt.")?;
        // Emulate an older managed installation without the installed cache.
        let cache = state.directory().join("recovery-archives");
        fs::remove_file(cache.join(format!("{}.deb", archive.digest)))?;
        fs::remove_file(cache.join("installed.json"))?;
        archive
    };
    exec(&["/usr/bin/rm", "--", FAIL_REMOVE])?;

    exec(&["/usr/bin/touch", FAIL_PREINST])?;
    let rejected = resume_configuration_with_archives(
        release,
        Configuration::Defaults,
        std::slice::from_ref(&supplied),
        progress,
    )
    .expect_err("The first approved archive replay must fail before unpack.");
    assert!(format!("{rejected:#}").contains("exit status 17"));
    assert_eq!(
        dpkg()?.trim(),
        "half-installed\tarchdeb-repeated-recovery\t1.0-1\tall"
    );
    {
        let state = State::open_ubuntu(release)?;
        let record = configuration_record(&state)?;
        assert_eq!(record.archives.as_slice(), std::slice::from_ref(&archive));
        assert!(recovery_archives::installed(&state)?.is_empty());
        assert!(!record.archive_replays.is_empty());
        for replay in &record.archive_replays {
            assert_eq!(replay.archives.as_slice(), std::slice::from_ref(&archive));
        }
    }
    println!(
        "The rejected preinst left the package half-installed and created no installed archive receipt."
    );

    drop(incoming);
    exec(&["/usr/bin/rm", "--", FAIL_PREINST])?;
    exec(&["/usr/bin/touch", FAIL_CONFIGURE])?;
    let interrupted = resume_configuration_with_mode(release, Configuration::Defaults, progress)
        .expect_err("The next replay must unpack the original and then fail in postinst.");
    assert!(format!("{interrupted:#}").contains("exit status 18"));
    assert_eq!(
        dpkg()?.trim(),
        "half-configured\tarchdeb-repeated-recovery\t1.0-1\tall"
    );
    let proof = {
        let state = State::open_ubuntu(release)?;
        let record = configuration_record(&state)?;
        assert!(recovery_archives::installed(&state)?.is_empty());
        let attempt = record
            .archive_replays
            .last()
            .context("Missing guarded replay record.")?;
        assert_eq!(attempt.archives.as_slice(), std::slice::from_ref(&archive));
        format!("{}/dpkg.log", attempt.directory)
    };
    let log = exec(&["/usr/bin/cat", &proof])?;
    assert!(log.contains("upgrade archdeb-repeated-recovery:all 1.0-1 1.0-1"));
    assert!(log.contains("status unpacked archdeb-repeated-recovery:all 1.0-1"));
    assert!(resume_configuration_with_mode(release, Configuration::Defaults, progress).is_err());
    assert_eq!(exec(&["/usr/bin/cat", &proof])?, log);
    assert_eq!(recovery_releases()?, [release]);
    println!(
        "A verified unpack survived the failed configure and an additional unsuccessful Resume."
    );

    exec(&["/usr/bin/rm", "--", FAIL_CONFIGURE])?;
    println!(
        "{}",
        resume_configuration_with_mode(release, Configuration::Defaults, progress)?
    );
    assert!(recovery_releases()?.is_empty());
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    assert!(exec(&["/usr/bin/test", "!", "-e", &proof]).is_ok());
    let recovered = installed_package(release, APP, "all")?;
    assert!(reinstall_available(&recovered)?);
    {
        let state = State::open_ubuntu(release)?;
        assert_eq!(
            recovery_archives::installed(&state)?.as_slice(),
            std::slice::from_ref(&archive)
        );
        let verified = tempfile::tempdir_in(&fixture)?;
        let exact = verified.path().join(FILE);
        recovery_archives::copy_verified(&state, &archive, &exact)?;
        assert_eq!(fs::read(exact)?, bytes);
    }
    exec(&["/usr/bin/rm", "--", BINARY, LAUNCHER])?;
    println!(
        "{}",
        reinstall(&recovered, Configuration::Defaults, progress)?
    );
    assert_eq!(
        exec(&[BINARY])?.trim(),
        "restored repeated recovery payload 1.0-1"
    );
    assert!(exec(&["/usr/bin/test", "-f", LAUNCHER]).is_ok());
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "setting=owner");
    println!(
        "The final Resume retained the byte-identical original and Reinstall restored the executable and launcher."
    );
    Ok(())
}
