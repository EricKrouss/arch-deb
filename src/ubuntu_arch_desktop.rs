use std::env;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

use super::*;

const BWRAP: &str = "/usr/bin/bwrap";
const SEPARATE_ARDIA_PROFILE: &[u8] = b"separate-ardia-profile\n";

// Only the application process gets these mounts. APT, dpkg and Ubuntu
// services still run with their own identity and without the Arch session.
const LAUNCH: &str = r#"
id=$1
bwrap=$2
shift 2
podman() {
    /usr/bin/podman --remote=false --root "${CONTAINERS_GRAPHROOT:?}" --runroot "${CONTAINERS_RUNROOT:?}" "$@"
}
root=$(podman mount "$id")
trap 'podman unmount "$id" >/dev/null 2>&1 || :' EXIT
case "$root" in
    "${CONTAINERS_GRAPHROOT:?}/"*) ;;
    *) echo 'Podman returned an invalid compatibility filesystem path.' >&2; exit 1 ;;
esac
# Minimal Ubuntu images may not have installed fonts or icons yet. Optional
# mounts can skip a missing source but cannot create a target in a read-only root.
for path in /etc/fonts /usr/share/fonts /usr/share/icons; do
    if [ -d "$root$path" ] && [ ! -L "$root$path" ]; then
        set -- --ro-bind-try "$path" "$path" "$@"
    fi
done
# The storage path can only be traversed inside Podman's user namespace.
# Mount it at a neutral path before switching the app to its normal UID.
"$bwrap" --bind / / --dev-bind /dev /dev --proc /proc --tmpfs /var/tmp \
    --ro-bind "$root" /var/tmp/arch-deb-runtime \
    -- "$bwrap" --ro-bind /var/tmp/arch-deb-runtime / "$@"
"#;

// The mounted Arch account can name a shell that Ubuntu does not ship.
const LAUNCH_ON_ARCH: &str = r#"
shell=${SHELL:-$(/usr/bin/getent passwd "$(/usr/bin/id -u)" | /usr/bin/cut -d: -f7)}
if [ ! -x "$shell" ]; then
    shell=/bin/bash
fi
export SHELL="$shell"
exec "$@"
"#;

fn preference_file(directory: &Path, key: &str) -> PathBuf {
    directory.join("arch-desktop").join(key)
}

pub(super) fn enabled(directory: &Path, package: &Package) -> bool {
    enabled_for(directory, &package.tracking_key())
}

pub(super) fn enabled_for(directory: &Path, key: &str) -> bool {
    fs::symlink_metadata(preference_file(directory, key)).is_ok_and(|metadata| metadata.is_file())
}

pub(super) fn set_enabled(state: &State, package: &Package, enable: bool) -> Result<()> {
    let key = package.tracking_key();
    let path = preference_file(state.directory(), &key);
    if enable {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(
            path.parent()
                .context("Missing Arch desktop preference directory.")?,
        )?;
        // Ardia Nightly adopts the ordinary Ardia profile when present. Give
        // newly enabled managed Ardia its own profile if both builds exist.
        let separate_profile =
            package.name == crate::ardia_release::PACKAGE && Path::new("/usr/bin/ardia").is_file();
        let preference = if separate_profile {
            SEPARATE_ARDIA_PROFILE
        } else {
            b""
        };
        crate::desktop_install::publish(&path, 0o600, |file| file.write_all(preference))?;
    } else {
        forget(state, &key)?;
    }
    Ok(())
}

pub(super) fn forget(state: &State, key: &str) -> Result<()> {
    match fs::remove_file(preference_file(state.directory(), key)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Remove the Arch desktop preference"),
    }
}

pub(super) fn available() -> bool {
    Path::new(BWRAP).is_file()
}

pub(super) fn prepare(state: &State, guest: &Guest, progress: &impl Fn(&str)) -> Result<()> {
    desktop_paths()?;
    if !available() {
        progress("Installing Bubblewrap from Arch’s repositories.");
        Pacman::desktop(None)?.mutate_desktop(&[
            "-S".as_ref(),
            "--needed".as_ref(),
            "--".as_ref(),
            "extra/bubblewrap".as_ref(),
        ])?;
    }
    guest.prepare_desktop_launcher(state, false, progress)?;
    Ok(())
}

fn directory(variable: &str) -> Result<PathBuf> {
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path != Path::new("/") && path.is_dir())
        .with_context(|| format!("The Arch desktop session requires a valid {variable}."))
}

fn desktop_paths() -> Result<(PathBuf, PathBuf)> {
    let home = directory("HOME")?;
    let runtime = directory("XDG_RUNTIME_DIR")?;
    // These are the Arch user's real credentials before Podman unshare.
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && fs::metadata(&runtime)?.uid() == uid,
        "Open the application from your regular Arch desktop session."
    );
    ensure!(
        env::var_os("WAYLAND_DISPLAY").is_some() || env::var_os("DISPLAY").is_some(),
        "An Arch desktop session is required to launch the application."
    );
    Ok((home, runtime))
}

pub(super) fn launch(
    state: &State,
    guest: &Guest,
    app: &PreparedApplication<'_>,
    code_bundle: Option<&vscode_source::ArchDesktopBundle<'_>>,
    stock_opener: Option<bool>,
) -> Result<()> {
    let (home, runtime) = desktop_paths()?;
    let host_links = super::open_uri::HostLaunchers::prepare(&runtime).unwrap_or_else(|error| {
        eprintln!("Could not set up Arch desktop links. {error:#}");
        None
    });
    let uid = unsafe { libc::getuid() }.to_string();
    let gid = unsafe { libc::getgid() }.to_string();
    let mut command = podman();
    command
        .args([
            "unshare", "/bin/sh", "-ec", LAUNCH, "arch-deb", &guest.id, BWRAP,
        ])
        .args([
            "--unshare-user",
            "--uid",
            &uid,
            "--gid",
            &gid,
            "--new-session",
        ])
        .args([
            "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/run", "--tmpfs", "/home",
        ]);
    for path in ["/dev/dri", "/dev/snd"] {
        command.args(["--dev-bind-try", path, path]);
    }
    if let Some(bundle) = code_bundle {
        command.args([
            "--ro-bind",
            &format!("/var/tmp/arch-deb-runtime{}", bundle.path()),
            vscode_source::MAIN_BUNDLE,
        ]);
    }
    for path in [
        "/sys",
        "/etc/passwd",
        "/etc/group",
        "/etc/machine-id",
        "/etc/resolv.conf",
        "/etc/hosts",
        "/run/dbus",
        "/run/systemd/resolve",
        "/run/udev",
    ] {
        command.args(["--ro-bind-try", path, path]);
    }
    if env::var_os("TZ").is_none() && Path::new("/etc/localtime").is_file() {
        // Ubuntu typically makes /etc/localtime a symlink into its tzdata.
        // Use the Arch timezone file without trying to mount over that link.
        command.args([
            "--ro-bind",
            "/etc/localtime",
            "/run/arch-deb/localtime",
            "--setenv",
            "TZ",
            ":/run/arch-deb/localtime",
        ]);
    }
    for path in ["/tmp", "/mnt", "/media", "/run/media"] {
        command.args(["--bind-try", path, path]);
    }
    for path in [&home, &runtime] {
        command.arg("--bind").arg(path).arg(path);
    }
    for variable in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        if let Ok(path) = directory(variable)
            && !path.starts_with(&home)
            && !path.starts_with(&runtime)
        {
            command.arg("--bind").arg(&path).arg(&path);
        }
    }
    if app.package.name == crate::ardia_release::PACKAGE
        && File::open(preference_file(
            state.directory(),
            &app.package.tracking_key(),
        ))
        .and_then(|file| {
            let mut contents = Vec::new();
            file.take(SEPARATE_ARDIA_PROFILE.len() as u64 + 1)
                .read_to_end(&mut contents)?;
            Ok(contents == SEPARATE_ARDIA_PROFILE)
        })?
    {
        let config = directory("XDG_CONFIG_HOME").unwrap_or_else(|_| home.join(".config"));
        let profile = config.join("arch-deb/ardia");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&profile)?;
        command
            .args(["--setenv", "CHROME_USER_DATA_DIR"])
            .arg(profile);
    }
    if let Some(path) = env::var_os("XAUTHORITY").map(PathBuf::from)
        && path.is_absolute()
        && !path.starts_with(&home)
        && !path.starts_with(&runtime)
        && !path.starts_with("/tmp")
    {
        command.arg("--ro-bind-try").arg(&path).arg(&path);
    }
    command
        .arg("--chdir")
        .arg(&home)
        .args(["--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin"])
        // Podman unshare can supply /var/tmp, which is in the read-only
        // compatibility root. App sockets and temp files belong on Arch.
        .args(["--setenv", "TMPDIR", "/tmp"])
        .args(["--unsetenv", "LD_LIBRARY_PATH", "--unsetenv", "LD_PRELOAD"])
        .args(["--unsetenv", "QT_PLUGIN_PATH", "--unsetenv", "GTK_PATH"])
        .args([
            "--unsetenv",
            "CONTAINERS_GRAPHROOT",
            "--unsetenv",
            "CONTAINERS_RUNROOT",
        ]);
    if let Some(entry) = app.entry.strip_prefix(DESKTOP_ENTRY_DIRECTORY) {
        let launcher = crate::ubuntu_menu::Target {
            release: app.package.release,
            package: app.package.name.clone(),
            architecture: app.package.architecture.clone(),
            entry: entry.to_owned(),
            mode: SessionPreference::Automatic,
        };
        if let Ok(path) = launcher.launcher_path()
            && path.is_file()
        {
            command
                .args(["--setenv", "BAMF_DESKTOP_FILE_HINT"])
                .arg(path);
        }
    }
    if let Some(launchers) = &host_links {
        let stock_opener = stock_opener.unwrap_or_else(|| {
            guest
                .exec(&[
                    "/bin/sh",
                    "-ec",
                    r#"[ -f /usr/bin/xdg-open ] && [ "$(/usr/bin/realpath -e /usr/bin/xdg-open)" = /usr/bin/xdg-open ]"#,
                ])
                .is_ok()
        });
        launchers.mount(&mut command, stock_opener);
    }
    command.args(["--", "/bin/sh", "-ec", LAUNCH_ON_ARCH, "arch-deb-launch"]);
    let request = match app.target {
        LaunchTarget::Action { action, .. } => desktop_action::Request::Action(action),
        LaunchTarget::Link { .. } => desktop_action::Request::Link,
        _ => desktop_action::Request::Open,
    };
    command.args(desktop_action::arch_command(&app.entry, request));
    if let LaunchTarget::Files { files, .. } = app.target {
        for file in files {
            let file = file
                .canonicalize()
                .context("Resolve the selected Arch file")?;
            ensure!(
                [&home, &runtime].iter().any(|path| file.starts_with(path))
                    || ["/tmp", "/mnt", "/media", "/run/media"]
                        .iter()
                        .any(|path| file.starts_with(path)),
                "The application cannot open {} from its compatibility filesystem.",
                file.display()
            );
            command.arg(file);
        }
    }
    if let LaunchTarget::Link { link, .. } = app.target {
        send_application_link(&mut command, link, "Arch")?;
    } else {
        run(&mut command, "Launch the application on Arch")?;
    }
    Ok(())
}
