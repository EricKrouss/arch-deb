use sha2::{Digest, Sha256};

use super::*;

#[test]
#[ignore = "requires disposable Arch, rootless Podman, and the signed --interrupt-upgrade fixture"]
fn ubuntu_guest_recovers_interrupted_signed_upgrade_receipt() -> Result<()> {
    const NAME: &str = "archdeb-custom-publisher";
    const V1: &str = "archdeb-custom-publisher_1.0-1_all.deb";
    const V2: &str = "archdeb-custom-publisher_2.0-1_all.deb";
    const SENTINEL: &str = "/tmp/archdeb-interrupt-signed-upgrade";
    const PAYLOAD: &str = "/usr/share/archdeb-custom-publisher/installed-payload";

    let (fixture, release) = tests::qa_fixture()?;
    ensure!(
        !fixture.join("state").try_exists()?,
        "Run the interrupted signed upgrade test with fresh disposable fixture state."
    );
    let repository = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_REPO")?;
    let fingerprint = std::env::var("ARCH_DEB_UBUNTU_QA_CUSTOM_FINGERPRINT")?;
    let source = Source::new(
        NAME,
        &repository,
        "stable",
        "main",
        &format!("{repository}/publisher-key.gpg"),
        &fingerprint,
    )?;
    let progress = |message: &str| println!("{message}");
    let requests = || fs::read_to_string(fixture.join("https.log"));
    let signed_archive = fs::read(fixture.join("upgrade").join(V2))?;
    let digest = format!("{:x}", Sha256::digest(&signed_archive));
    let size = signed_archive.len() as u64;
    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(args)
    };

    let review = review_files(&[fixture.join("packages").join(V1)])?;
    println!("{}", install(&review, release, progress)?);
    let original = installed_package(release, NAME, "all")?;
    assert_eq!(original.version, "1.0-1");
    let PublisherCheck::Available(update) = configure_publisher(&original, source)? else {
        anyhow::bail!("The signed fixture did not offer its v2 upgrade.");
    };
    assert_eq!(update.version, "2.0-1");
    let original = installed_package(release, NAME, "all")?;
    assert!(original.publisher_verified);
    assert_eq!(original.publisher.as_deref(), Some(repository.as_str()));
    assert!(!requests()?.contains("GET /pool/"));

    exec(&["/usr/bin/touch", SENTINEL])?;
    let failure = apply_publisher_update(&original, &update, Configuration::Defaults, progress)
        .expect_err("The signed v2 postinst must stop while the fixture sentinel exists.");
    println!("The signed upgrade stopped during configuration. {failure:#}");
    assert_eq!(recovery_releases()?, [release]);
    let interrupted = exec(&[
        "/usr/bin/dpkg-query",
        "-W",
        "-f=${db:Status-Status}\t${Version}\t${Architecture}\n",
        NAME,
    ])?;
    assert_eq!(interrupted.trim(), "half-configured\t2.0-1\tall");
    {
        let state = State::open_ubuntu(release)?;
        let pending = configuration_record(&state)?;
        assert!(pending.archives.iter().any(|archive| {
            archive.name == NAME
                && archive.version == "2.0-1"
                && archive.architecture == "all"
                && archive.digest == digest
                && archive.size == size
        }));
    }
    let before_resume = requests()?;
    assert_eq!(
        before_resume.matches(&format!("GET /pool/{V2} ")).count(),
        1
    );
    exec(&["/usr/bin/rm", "--", SENTINEL])?;

    println!(
        "{}",
        resume_configuration_with_mode(release, Configuration::Defaults, progress)?
    );
    assert!(recovery_releases()?.is_empty());
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    let recovered = installed_package(release, NAME, "all")?;
    assert_eq!(recovered.version, "2.0-1");
    assert_eq!(recovered.publisher.as_deref(), Some(repository.as_str()));
    assert!(
        recovered.publisher_verified,
        "Resume lost the signed v2 receipt."
    );
    assert!(reinstall_available(&recovered)?);
    {
        let state = State::open_ubuntu(release)?;
        let installed_archives = recovery_archives::installed(&state)?;
        let retained = installed_archives
            .iter()
            .find(|archive| archive.matches(&recovered))
            .context("Resume did not retain the installed v2 archive receipt.")?;
        assert_eq!(retained.size, size);
        assert_eq!(retained.digest, digest);
        assert_eq!(
            fs::read(
                state
                    .directory()
                    .join("recovery-archives")
                    .join(format!("{digest}.deb"))
            )?,
            signed_archive
        );
    }
    assert_eq!(requests()?, before_resume);
    println!(
        "Resume verified the installed signed v2 receipt and kept its exact archive without publisher requests."
    );

    exec(&["/usr/bin/rm", "--", PAYLOAD])?;
    println!(
        "{}",
        reinstall(&recovered, Configuration::Defaults, progress)?
    );
    assert_eq!(exec(&["/usr/bin/cat", PAYLOAD])?.trim(), "signed upgrade");
    let reinstalled = installed_package(release, NAME, "all")?;
    assert_eq!(reinstalled, recovered);
    assert!(recovery_releases()?.is_empty());
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    assert_eq!(requests()?, before_resume);
    println!(
        "Reinstall restored the v2 payload from the retained archive without publisher requests."
    );
    Ok(())
}
