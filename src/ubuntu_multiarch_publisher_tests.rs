use super::*;

#[test]
#[ignore = "requires disposable Arch with 32-bit compatibility, rootless Podman and a signed mixed-architecture publisher"]
fn ubuntu_guest_multiarch_publisher_dependencies() -> Result<()> {
    const APP: &str = "archdeb-multiarch-publisher";
    const BRIDGE: &str = "archdeb-multiarch-publisher-bridge";
    const RUNTIME: &str = "archdeb-multiarch-publisher-runtime";
    let architecture = Architecture::native()?;
    ensure!(
        architecture.can_run_compat(),
        "Run this mixed-architecture fixture on compatible Arch hardware."
    );
    let native = architecture.as_str();
    let foreign = architecture.compat_architecture();
    let members = [(APP, "all"), (BRIDGE, native), (RUNTIME, foreign)];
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
    let feed = fixture.join("feed-v2");
    ensure!(
        fs::read_link(&feed)? == Path::new("feed-v1"),
        "Serve the fixture through feed-v2, initially a symlink to feed-v1."
    );
    {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, true, &progress)?
            .context("No disposable Ubuntu guest.")?;
        assert!(
            guest
                .exec(&["/usr/bin/dpkg", "--print-foreign-architectures"])?
                .is_empty()
        );
        assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());
    }
    println!("A fresh Ubuntu environment starts without {foreign} enabled.");

    let verify = |version: &str, archive_dir: &str| -> Result<Package> {
        let root = installed_package(release, APP, "all")?;
        assert_eq!(root.version, version);
        assert!(root.publisher_verified);
        assert_eq!(installed()?.len(), 1);

        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No configured Ubuntu bundle.")?;
        assert_eq!(
            guest
                .exec(&["/usr/bin/dpkg", "--print-foreign-architectures"])?
                .trim(),
            foreign
        );
        let configured = guest.packages()?;
        let saved = recovery_archives::installed(&state)?;
        let scratch = tempfile::tempdir()?;
        for (name, architecture) in members {
            let package = configured
                .iter()
                .find(|package| package.name == name && package.architecture == architecture)
                .with_context(|| format!("Missing configured {name}:{architecture}."))?;
            assert_eq!(package.version, version);
            if name != APP {
                assert!(ubuntu_publisher::linked_companion(
                    &state, package, &source
                )?);
            }
            let archive = saved
                .iter()
                .find(|archive| archive.matches(package))
                .with_context(|| format!("Missing saved archive for {name}:{architecture}."))?;
            let file = format!("{name}_{version}_{architecture}.deb");
            let copy = scratch.path().join(&file);
            recovery_archives::copy_verified(&state, archive, &copy)?;
            assert_eq!(
                fs::read(copy)?,
                fs::read(fixture.join(archive_dir).join(file))?
            );
        }
        let zlib = configured
            .iter()
            .find(|package| package.name == "zlib1g" && package.architecture == foreign)
            .with_context(|| format!("The Ubuntu archive did not supply zlib1g:{foreign}."))?;
        assert_ne!(zlib.version, "9999.1-1");
        assert!(!ubuntu_publisher::linked_companion(&state, zlib, &source)?);
        let automatic = guest.exec(&["/usr/bin/apt-mark", "showauto"])?;
        assert!(automatic.lines().any(|line| line == BRIDGE));
        let runtime_selector = format!("{RUNTIME}:{foreign}");
        assert!(automatic.lines().any(|line| line == runtime_selector));
        assert_eq!(
            guest
                .exec(&["/usr/bin/apt-mark", "showmanual", APP])?
                .trim(),
            APP
        );
        assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());
        let payload = guest.exec(&["/usr/bin/archdeb-multiarch-publisher"])?;
        let expected = members
            .iter()
            .map(|(name, architecture)| format!("{name} {architecture} {version}\n"))
            .collect::<String>();
        assert_eq!(payload, expected);
        Ok(root)
    };

    let review = review_files(&[fixture.join(format!("packages/{APP}_1.0-1_all.deb"))])?;
    println!(
        "{}",
        install_with_publisher_dependencies(
            &review,
            release,
            Configuration::Defaults,
            PublisherDependencies::Explicit(Box::new(source.clone())),
            None,
            progress,
        )?
    );
    let initial = verify("1.0-1", "packages")?;
    println!("Installed the signed app and both companion architectures from a fresh environment.");

    let next = fixture.join("feed-next");
    std::os::unix::fs::symlink("snapshot-v2", &next)?;
    fs::rename(next, &feed)?;
    let PublisherCheck::Available(update) = check_publisher(&initial)? else {
        anyhow::bail!("The mixed-architecture publisher did not offer its signed update.");
    };
    assert_eq!(update.version, "2.0-1");
    println!(
        "{}",
        apply_publisher_update_with_dependencies(
            &initial,
            &update,
            Configuration::Defaults,
            true,
            None,
            progress,
        )?
    );
    let upgraded = verify("2.0-1", "upgrade")?;
    let requests = fs::read_to_string(fixture.join("https.log"))?;
    assert!(requests.contains(&format!("GET /pool/{APP}_2.0-1_all.deb")));
    assert!(!requests.contains(&format!("GET /pool/{APP}_1.0-1_all.deb")));
    for version in ["1.0-1", "2.0-1"] {
        for (name, architecture) in [(BRIDGE, native), (RUNTIME, foreign)] {
            let request = format!("GET /pool/{name}_{version}_{architecture}.deb");
            assert!(
                requests.contains(&request),
                "Missing publisher request {request}."
            );
        }
    }
    assert!(requests.contains(&format!("GET /dists/stable/main/binary-{native}/Packages")));
    assert!(requests.contains(&format!("GET /dists/stable/main/binary-{foreign}/Packages")));
    assert!(!requests.contains(&format!("GET /pool/zlib1g_9999.1-1_{foreign}.deb")));
    println!(
        "Install and update used the exact signed companion archives and Ubuntu supplied zlib1g:{foreign}."
    );

    println!("{}", remove(&upgraded, progress)?);
    assert!(installed()?.is_empty());
    let confirm = |removals: &[Removal]| {
        removals
            .iter()
            .any(|package| package.name == BRIDGE && package.architecture == native)
            && removals
                .iter()
                .any(|package| package.name == RUNTIME && package.architecture == foreign)
    };
    println!(
        "{}",
        remove_unused_with_confirmation(release, &confirm, progress)?
    );
    let state = State::open_ubuntu(release)?;
    let guest =
        Guest::open(&state, release, false, &progress)?.context("No disposable Ubuntu guest.")?;
    assert!(guest.exec(&["/usr/bin/dpkg", "--audit"])?.is_empty());
    assert!(
        guest
            .packages()?
            .iter()
            .all(|package| !members.iter().any(|(name, _)| name == &package.name))
    );
    Ok(())
}
