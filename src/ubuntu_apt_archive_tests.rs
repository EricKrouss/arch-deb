use sha2::{Digest, Sha256};

use super::*;

#[test]
#[ignore = "requires disposable Arch, rootless Podman, and the --apt-app-update --interrupt-update fixture"]
fn ubuntu_guest_recovers_signed_apt_app_archive() -> Result<()> {
    const APP: &str = "archdeb-ubuntu-app-update";
    const DATA: &str = "archdeb-ubuntu-app-data";
    const NEIGHBOR: &str = "archdeb-ubuntu-app-unrelated";
    const ORIGINAL: &str = "1.0-1";
    const UPDATED: &str = "3.0-1";
    const CONFIG: &str = "/etc/archdeb-ubuntu-app-update.conf";
    const PAYLOAD: &str = "/usr/share/archdeb-ubuntu-app-update/payload";
    const NEIGHBOR_PAYLOAD: &str = "/usr/share/archdeb-ubuntu-app-unrelated/payload";
    const SOURCE: &str = "/etc/apt/sources.list.d/archdeb-ubuntu-app-update.sources";
    const REPOSITORY: &str = "/usr/share/archdeb-ubuntu-app-update/archive";
    const SENTINEL: &str = "/tmp/archdeb-apt-app-update-interrupt";

    let (fixture, release) = tests::qa_fixture()?;
    ensure!(
        !fixture.join("state").try_exists()?,
        "Run signed per-app archive recovery with fresh disposable fixture state."
    );
    let architecture = Architecture::native()?.as_str();
    let progress = |message: &str| println!("{message}");
    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(args)
    };
    let exact_deb = fs::read(
        fixture
            .join("upgrade")
            .join(format!("{APP}_{UPDATED}_{architecture}.deb")),
    )?;
    let digest = format!("{:x}", Sha256::digest(&exact_deb));
    let size = exact_deb.len() as u64;
    let review = review_files(&[
        fixture.join(format!("packages/{APP}_{ORIGINAL}_{architecture}.deb")),
        fixture.join(format!("packages/{NEIGHBOR}_{ORIGINAL}_all.deb")),
        fixture.join(format!(
            "packages/archdeb-ubuntu-app-source_{ORIGINAL}_all.deb"
        )),
    ])?;
    println!("{}", install(&review, release, progress)?);
    let original = installed_package(release, APP, architecture)?;
    let neighbor = installed_package(release, NEIGHBOR, "all")?;
    assert_eq!(original.version, ORIGINAL);
    assert_eq!(neighbor.version, ORIGINAL);
    assert!(matches!(
        check_publisher(&original)?,
        PublisherCheck::Unlinked
    ));
    assert_eq!(
        exec(&["/usr/bin/cat", CONFIG])?.trim(),
        format!("publisher_default={ORIGINAL}")
    );
    exec(&[
        "/bin/sh",
        "-ec",
        r#"printf '%s\n' 'edited=local' > "$1"
cd -- "$2"
test "$(readlink current)" = v2
ln -s v3 .next
mv -Tf -- .next current
touch -- "$3""#,
        "archdeb-qa",
        CONFIG,
        REPOSITORY,
        SENTINEL,
    ])?;
    let approved = check_apt_update(&original, progress)?
        .context("The configured signed APT repository did not offer v3.")?;
    assert_eq!(approved, UPDATED);
    let failure = apply_apt_update(
        &original,
        &approved,
        Configuration::Defaults,
        None,
        progress,
    )
    .expect_err("The opt-in v3 fixture must stop during package configuration.");
    assert!(
        format!("{failure:#}").contains("Interrupted signed per-app APT fixture configuration."),
        "{failure:#}"
    );
    assert_eq!(recovery_releases()?, [release]);
    let status = exec(&[
        "/usr/bin/dpkg-query",
        "-W",
        "-f=${db:Status-Status}\t${Version}\t${Architecture}\n",
        APP,
    ])?;
    assert_eq!(
        status.trim(),
        format!("half-configured\t{UPDATED}\t{architecture}")
    );
    let cache_path = {
        let state = State::open_ubuntu(release)?;
        let pending = configuration_record(&state)?;
        let archive = pending
            .archives
            .iter()
            .find(|archive| {
                archive.name == APP
                    && archive.version == UPDATED
                    && archive.architecture == architecture
            })
            .context("The interrupted APT update did not record its exact approved archive.")?;
        assert_eq!(archive.digest, digest);
        assert_eq!(archive.size, size);
        let path = state
            .directory()
            .join("recovery-archives")
            .join(format!("{digest}.deb"));
        assert_eq!(fs::read(&path)?, exact_deb);
        path
    };
    println!(
        "The signed per-app update stopped with v3 half-configured and its exact SHA-256 archive held in the pending transaction."
    );

    exec(&[
        "/bin/sh",
        "-ec",
        r#"mv -- "$1" "$1.disabled"
mv -- "$2" "$2.offline"
rm -- "$3"
test ! -e "$1" && test ! -e "$2""#,
        "archdeb-qa",
        SOURCE,
        REPOSITORY,
        SENTINEL,
    ])?;
    println!(
        "{}",
        resume_configuration_with_mode(release, Configuration::Defaults, progress)?
    );
    let recovered = installed_package(release, APP, architecture)?;
    assert_eq!(recovered.version, UPDATED);
    assert!(recovered.publisher.is_none());
    assert!(!recovered.publisher_verified);
    assert!(matches!(
        check_publisher(&recovered)?,
        PublisherCheck::Unlinked
    ));
    assert!(recovery_releases()?.is_empty());
    assert!(reinstall_available(&recovered)?);
    {
        let state = State::open_ubuntu(release)?;
        let installed_archives = recovery_archives::installed(&state)?;
        let retained = installed_archives
            .iter()
            .find(|archive| archive.matches(&recovered))
            .context("Resume did not publish the exact installed APT archive.")?;
        assert_eq!(retained.digest, digest);
        assert_eq!(retained.size, size);
        assert!(!tracked(&state)?.contains(DATA));
    }
    assert_eq!(fs::read(&cache_path)?, exact_deb);
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "edited=local");
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    println!(
        "Resume used the saved v3 archive identity with the signed APT source unavailable and kept the installed app unlinked to any publisher feed."
    );

    exec(&["/usr/bin/rm", "--", PAYLOAD])?;
    println!(
        "{}",
        reinstall(&recovered, Configuration::Defaults, progress)?
    );
    assert_eq!(
        exec(&["/usr/bin/cat", PAYLOAD])?.trim(),
        format!("{APP} {UPDATED}")
    );
    assert_eq!(exec(&["/usr/bin/cat", CONFIG])?.trim(), "edited=local");
    assert_eq!(installed_package(release, APP, architecture)?, recovered);
    assert_eq!(installed_package(release, NEIGHBOR, "all")?, neighbor);
    assert_eq!(
        exec(&["/usr/bin/cat", NEIGHBOR_PAYLOAD])?.trim(),
        format!("{NEIGHBOR} {ORIGINAL}")
    );
    assert!(
        exec(&["/usr/bin/apt-mark", "showauto"])?
            .lines()
            .any(|package| package == DATA || package == format!("{DATA}:{architecture}"))
    );
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    assert!(recovery_releases()?.is_empty());
    println!(
        "Exact v3 reinstall restored the removed file from cache, preserved the edited conffile, kept the neighbor unchanged, and left the new dependency automatic."
    );
    Ok(())
}
