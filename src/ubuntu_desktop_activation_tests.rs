use super::*;

#[test]
#[ignore = "requires disposable Arch, rootless Podman, TigerVNC, and the desktop activation fixture"]
fn ubuntu_guest_desktop_activation() -> Result<()> {
    const PACKAGE: &str = "archdeb-desktop-activation";
    const APP: &str = "org.archdeb.DesktopActivation.desktop";
    const LINK: &str = "org.archdeb.ActivationLink.desktop";
    const DIRECT: &str = "org.archdeb.DirectActivation.desktop";
    const MISSING: &str = "org.archdeb.MissingActivation.desktop";
    const CONTENTS: &str = "Private document opened by the D-Bus application.\n";
    const URI: &str = "archdeb-fixture://open?token=local%20fixture";

    let (fixture, release) = tests::qa_fixture()?;
    let progress = |message: &str| println!("{message}");
    let archive = fixture.join(format!("packages/{PACKAGE}_1.0-1_all.deb"));
    install(&review_files(&[archive])?, release, progress)?;
    let package = installed()?
        .into_iter()
        .find(|package| package.name == PACKAGE && package.release == release)
        .context("Find the installed desktop activation fixture")?;
    assert!(package.menu_entries.iter().any(|entry| entry.file == APP));
    assert!(package.menu_entries.iter().all(|entry| entry.file != LINK));
    let state = State::open_ubuntu(release)?;
    let guest = Guest::open(&state, release, false, &progress)?
        .context("Open the disposable Ubuntu environment")?;
    let refreshed = guest.prepare_graphics(&progress)?;
    guest.prepare_desktop_launcher(&state, refreshed, &progress)?;
    let mut desktop = guest.start_display(SessionKind::X11)?;
    let viewer = Display::open(guest.display_relay(&desktop))?;
    let display = AppDisplay {
        guest_id: guest.id.clone(),
        endpoint: desktop.endpoint.clone(),
        audio: false,
        sharing: WindowSharing::default(),
        closing: AtomicBool::new(false),
        host_launches: AtomicUsize::new(0),
        code_update: None,
        code_runtimes: vscode_source::RuntimeViews::default(),
        crontab: Mutex::new(None),
    };
    let sources = [fixture.join("draft's café #1.txt")];
    let link = AppLink::parse(URI)?;
    let open = |target| {
        PreparedApplication::new(&guest, &package, target)?
            .open(&state, &guest, &display, &progress)
    };
    let result = || -> Result<()> {
        let owner = run(
            guest
                .application_command(&display.endpoint, false, false)
                .args([
                    "/usr/bin/gdbus",
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.DBus",
                    "--object-path",
                    "/org/freedesktop/DBus",
                    "--method",
                    "org.freedesktop.DBus.NameHasOwner",
                    "org.archdeb.DesktopActivation",
                ]),
            "Verify the application service starts cold",
        )?;
        assert_eq!(owner.trim(), "(false,)");
        open(LaunchTarget::Entry(APP))?;
        fs::write(&sources[0], CONTENTS)?;
        open(LaunchTarget::Files {
            entry: APP,
            files: &sources,
            folders: &[false],
        })?;
        assert_eq!(fs::read_to_string(&sources[0])?, CONTENTS);
        open(LaunchTarget::Link {
            entry: LINK,
            link: &link,
        })?;

        let receipt =
            guest.exec(&["/usr/bin/cat", "/home/archdeb-app/desktop-activation.jsonl"])?;
        let calls = receipt
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["app"], "org.archdeb.DesktopActivation");
        assert_eq!(calls[0]["method"], "Activate");
        assert_eq!(calls[1]["app"], "org.archdeb.DesktopActivation");
        assert_eq!(calls[1]["method"], "Open");
        assert_eq!(
            calls[1]["paths"],
            serde_json::json!(["/home/archdeb-app/Host files/draft's café #1.txt"])
        );
        assert_eq!(calls[1]["data"], serde_json::json!([CONTENTS]));
        assert_eq!(calls[2]["app"], "org.archdeb.ActivationLink");
        assert_eq!(calls[2]["method"], "Open");
        assert_eq!(calls[2]["uris"], serde_json::json!([URI]));
        for call in calls {
            assert_eq!(call["session"], "x11");
            assert!(call["uid"].as_u64().is_some_and(|uid| uid > 0));
        }

        let started = Instant::now();
        let error = open(LaunchTarget::Entry(MISSING)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(18));
        assert!(format!("{error:#}").contains("org.archdeb.MissingActivation"));
        let direct_receipt = "/home/archdeb-app/direct-activation.json";
        assert!(
            guest
                .exec(&["/usr/bin/test", "-f", direct_receipt])
                .is_err()
        );
        open(LaunchTarget::Entry(DIRECT))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let receipt = loop {
            if let Ok(receipt) = guest.exec(&["/usr/bin/cat", direct_receipt])
                && !receipt.is_empty()
            {
                break receipt;
            }
            ensure!(
                Instant::now() < deadline,
                "The direct launcher did not start."
            );
            thread::sleep(Duration::from_millis(50));
        };
        let arguments = serde_json::from_str::<Vec<String>>(&receipt)?;
        assert_eq!(
            arguments,
            [
                "two words",
                "%",
                "/usr/share/applications/org.archdeb.DirectActivation.desktop"
            ]
        );
        println!(
            "Verified cold D-Bus Activate, warm Open of copied bytes, cold custom Open, missing-service diagnostics, and exact direct Exec expansion."
        );
        Ok(())
    }();
    drop(viewer);
    guest.clean_desktop(&mut desktop);
    drop(guest);
    drop(state);
    result?;
    remove(&package, progress)?;
    Ok(())
}
