use super::*;

#[test]
#[ignore = "requires rootless Podman and a disposable Arch system with the saved configuration fixture"]
fn ubuntu_guest_remove_saved_configuration() -> Result<()> {
    const TARGET: &str = "archdeb-config-removed";
    const NEIGHBOR: &str = "archdeb-config-neighbor";
    const INSTALLED: &str = "archdeb-config-installed";
    const TARGET_CONFIG: &str = "/etc/archdeb-config-removed.conf";
    const NEIGHBOR_CONFIG: &str = "/etc/archdeb-config-neighbor.conf";
    const INSTALLED_CONFIG: &str = "/etc/archdeb-config-installed.conf";
    const SYSTEM_DATA: &str = "/var/lib/archdeb-config-removed/system-data";
    const FAIL_PURGE: &str = "/var/lib/archdeb-config-removed/fail-purge";
    const TRACE: &str = "/var/lib/archdeb-config-qa/trace";

    let (fixture, release) = tests::qa_fixture()?;
    let progress = |message: &str| println!("{message}");
    let exec = |args: &[&str]| -> Result<String> {
        let state = State::open_ubuntu(release)?;
        let guest = Guest::open(&state, release, false, &progress)?
            .context("No disposable Ubuntu guest.")?;
        guest.exec(args)
    };
    let selected = |name: &str| -> Result<Removal> {
        saved_configurations(release, progress)?
            .into_iter()
            .find(|entry| entry.name == name)
            .with_context(|| format!("There is no saved configuration for {name}."))
    };
    let review = review_files(
        &[TARGET, NEIGHBOR, INSTALLED]
            .map(|name| fixture.join(format!("packages/{name}_1.0-1_all.deb"))),
    )?;
    println!("{}", install(&review, release, progress)?);
    assert!(selected(INSTALLED).is_err());
    exec(&[
        "/bin/sh",
        "-ec",
        "for path do printf '%s\\n' setting=owner > \"$path\"; done",
        "archdeb-test",
        TARGET_CONFIG,
        NEIGHBOR_CONFIG,
        INSTALLED_CONFIG,
    ])?;
    for name in [TARGET, NEIGHBOR] {
        let package = installed_package(release, name, "all")?;
        println!("{}", remove(&package, progress)?);
    }
    for path in [TARGET_CONFIG, NEIGHBOR_CONFIG, INSTALLED_CONFIG] {
        assert_eq!(exec(&["/usr/bin/cat", path])?.trim(), "setting=owner");
    }
    assert_eq!(
        exec(&["/usr/bin/cat", SYSTEM_DATA])?.trim(),
        "1.0-1 generated data"
    );
    let original = selected(TARGET)?;
    let neighbor = selected(NEIGHBOR)?;
    assert_eq!(original.version, "1.0-1");
    assert_eq!(original.architecture, "all");
    println!("Ordinary uninstall retained each edited conffile and package-generated system data.");

    let v2 = review_files(&[fixture.join("upgrade/archdeb-config-removed_2.0-1_all.deb")])?;
    println!("{}", install(&v2, release, progress)?);
    assert!(
        remove_saved_configurations(release, &[neighbor.clone(), original.clone()], progress)
            .is_err()
    );
    assert_eq!(
        exec(&["/usr/bin/cat", NEIGHBOR_CONFIG])?.trim(),
        "setting=owner"
    );
    let replacement = installed_package(release, TARGET, "all")?;
    assert_eq!(replacement.version, "2.0-1");
    println!("{}", remove(&replacement, progress)?);
    let target = selected(TARGET)?;
    assert_eq!(target.version, "2.0-1");
    assert!(remove_saved_configurations(release, &[original], progress).is_err());
    assert_eq!(
        exec(&["/usr/bin/cat", TARGET_CONFIG])?.trim(),
        "setting=owner"
    );
    println!(
        "A stale batch could neither uninstall a reinstalled package nor purge a different residual version."
    );

    exec(&[
        "/bin/sh",
        "-ec",
        "printf '%s\\t%s\\n' \"$1\" purge | /usr/bin/dpkg --set-selections",
        "archdeb-test",
        NEIGHBOR,
    ])?;
    exec(&["/usr/bin/touch", FAIL_PURGE])?;
    let rejected = remove_saved_configurations(release, std::slice::from_ref(&target), progress)
        .expect_err("A failing postrm must report a purge failure.");
    assert!(format!("{rejected:#}").contains(TARGET));
    assert_eq!(selected(TARGET)?, target);
    assert_eq!(selected(NEIGHBOR)?, neighbor);
    assert!(exec(&["/usr/bin/test", "-f", SYSTEM_DATA]).is_ok());
    assert!(!exec(&["/usr/bin/cat", TRACE])?.contains("purge "));
    exec(&["/usr/bin/rm", "--", FAIL_PURGE])?;
    println!(
        "{}",
        remove_saved_configurations(release, std::slice::from_ref(&target), progress)?
    );
    assert!(selected(TARGET).is_err());
    assert!(exec(&["/usr/bin/test", "!", "-e", TARGET_CONFIG]).is_ok());
    assert!(exec(&["/usr/bin/test", "!", "-e", SYSTEM_DATA]).is_ok());
    assert_eq!(selected(NEIGHBOR)?, neighbor);
    assert_eq!(
        exec(&["/usr/bin/cat", NEIGHBOR_CONFIG])?.trim(),
        "setting=owner"
    );
    assert_eq!(
        exec(&["/usr/bin/cat", INSTALLED_CONFIG])?.trim(),
        "setting=owner"
    );
    assert_eq!(
        installed_package(release, INSTALLED, "all")?.version,
        "1.0-1"
    );
    let trace = exec(&["/usr/bin/cat", TRACE])?;
    assert_eq!(
        trace
            .lines()
            .filter(|line| line.starts_with("purge "))
            .collect::<Vec<_>>(),
        ["purge archdeb-config-removed"]
    );
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    assert!(recovery_releases()?.is_empty());
    println!(
        "Retry ran the selected package’s purge script, removed its residual data, and kept the neighboring pending purge and installed package intact."
    );

    println!(
        "{}",
        remove(&installed_package(release, INSTALLED, "all")?, progress)?
    );
    println!(
        "{}",
        remove_saved_configurations(release, &[selected(INSTALLED)?, neighbor], progress)?
    );
    assert!(selected(INSTALLED).is_err());
    assert!(selected(NEIGHBOR).is_err());
    assert!(exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty());
    println!("An explicitly approved two-package cleanup completed both residual purges.");
    Ok(())
}
