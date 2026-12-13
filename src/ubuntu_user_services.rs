use std::collections::{BTreeMap, BTreeSet};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{
    CommandFailure, DESKTOP_HOME, DESKTOP_USER, Guest, Package, State, require_configuration_clear,
    require_installed, require_rootless, run, saved_container_id, tracked,
};

const USER_BUS_PACKAGE: &str = "dbus-user-session";
const VENDOR_DIRECTORIES: [&str; 2] = ["/usr/lib/systemd/user/", "/lib/systemd/user/"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UserService {
    pub(crate) name: String,
    pub(crate) active: bool,
    pub(crate) enabled: bool,
    container: String,
    owner: (String, String, String),
    fragment: Fragment,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UserServiceAction {
    Start,
    Stop,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Fragment {
    path: String,
    stamp: String,
}

pub(crate) fn package_user_services(
    package: &Package,
    progress: impl Fn(&str),
) -> Result<Vec<UserService>> {
    let state = State::open_ubuntu(package.release)?;
    let guest = running_guest(&state, package)?;
    progress("Reading the package’s Ubuntu user services.");
    let manager = UserManager::existing(&guest)?;
    let mut services = Vec::new();
    for (name, fragment) in owned_fragments(&guest, package)? {
        let (active, enabled) = if let Some(manager) = &manager {
            let current = manager.unit(&name)?;
            if !current.matches_fragment(&guest, &name, &fragment)? {
                continue;
            }
            (current.running(), current.enabled())
        } else {
            (false, false)
        };
        services.push(UserService {
            name,
            active,
            enabled,
            container: guest.id.clone(),
            owner: (
                package.name.clone(),
                package.architecture.clone(),
                package.version.clone(),
            ),
            fragment,
        });
    }
    Ok(services)
}

pub(crate) fn change_user_service(
    package: &Package,
    reviewed: &UserService,
    action: UserServiceAction,
    progress: impl Fn(&str),
) -> Result<String> {
    let state = State::open_ubuntu(package.release)?;
    require_configuration_clear(&state)?;
    let guest = running_guest(&state, package)?;
    let name = &reviewed.name;
    let revalidate = || -> Result<()> {
        ensure!(
            guest.id == reviewed.container
                && reviewed.owner.0 == package.name
                && reviewed.owner.1 == package.architecture
                && reviewed.owner.2 == package.version
                && valid_unit_name(name)
                && owned_fragments(&guest, package)?.get(name) == Some(&reviewed.fragment),
            "The selected Ubuntu user service changed. Open User services again."
        );
        Ok(())
    };
    revalidate()?;
    match action {
        UserServiceAction::Start => {
            if !guest
                .packages()?
                .iter()
                .any(|pkg| pkg.name == USER_BUS_PACKAGE)
            {
                progress("Installing Ubuntu’s user session support from its signed repositories.");
                guest.install_session_packages(&state, false, &[USER_BUS_PACKAGE])?;
                require_installed(&guest, package)?;
                revalidate()?;
            }
            progress("Starting the Ubuntu app account’s service manager.");
            let manager = UserManager::start(&guest)?;
            let current = manager.unit(name)?;
            current.require_fragment(&guest, name, &reviewed.fragment)?;
            ensure!(current.load == "loaded", "Ubuntu could not load {name}.");
            if current.install == "disabled" || current.install == "enabled-runtime" {
                manager.require_exact_install(name)?;
                manager.command(&["enable", "--now", "--", name])?;
                ensure!(
                    manager.unit(name)?.install == "enabled",
                    "Ubuntu did not enable {name} for future starts."
                );
            } else {
                // Static units and already enabled units only need a start job.
                manager.command(&["start", "--", name])?;
            }
            Ok(format!("Started {name} in {}.", package.release))
        }
        UserServiceAction::Stop => {
            if let Some(manager) = UserManager::existing(&guest)? {
                progress("Stopping the selected Ubuntu user service.");
                let current = manager.unit(name)?;
                current.require_fragment(&guest, name, &reviewed.fragment)?;
                if current.enabled() {
                    manager.require_exact_install(name)?;
                }
                manager.stop(name, &current)?;
            } else {
                ensure!(
                    !reviewed.active && !reviewed.enabled,
                    "Ubuntu’s user service manager is no longer running. Open User services again."
                );
            }
            Ok(format!("Stopped {name} in {}.", package.release))
        }
    }
}

fn running_guest(state: &State, package: &Package) -> Result<Guest> {
    ensure!(
        tracked(state)?.contains(&package.tracking_key()),
        "This package is not managed by Arch DEB in Ubuntu."
    );
    require_rootless()?;
    let id = saved_container_id(&state.directory().join("container"))?
        .context("This Ubuntu environment has not been installed.")?;
    let runtime = Guest::inspect_runtime(&id)?;
    ensure!(
        runtime.systemd,
        "Enable Ubuntu system services in the workspace first."
    );
    ensure!(
        runtime.running,
        "Start system services in the Ubuntu workspace first."
    );
    let guest = Guest::start_with_runtime(id, package.release, runtime)?;
    require_installed(&guest, package)?;
    Ok(guest)
}

pub(super) fn valid_unit_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".service") else {
        return false;
    };
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-')
            })
    };
    name.len() <= 255
        && stem.split_once('@').map_or_else(
            || valid_part(stem),
            |(prefix, instance)| valid_part(prefix) && valid_part(instance),
        )
}

fn vendor_unit(path: &str) -> Option<&str> {
    let name = VENDOR_DIRECTORIES
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))?;
    valid_unit_name(name).then_some(name)
}

fn unit_paths(output: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut lines = output.lines().peekable();
    std::iter::from_fn(move || {
        while let Some(path) = lines.next() {
            let Some(name) = vendor_unit(path) else {
                continue;
            };
            if !lines.peek().is_some_and(|line| {
                let line = line.trim_start();
                line.starts_with("locally diverted to: ") || line.starts_with("diverted by ")
            }) {
                return Some((name, path));
            }
        }
        None
    })
}

fn owned_fragments(guest: &Guest, package: &Package) -> Result<BTreeMap<String, Fragment>> {
    let listing = guest.exec(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/dpkg-query",
        "--listfiles",
        "--",
        &package.selector(),
    ])?;
    let mut fragments = BTreeMap::new();
    for (name, path) in unit_paths(&listing) {
        if let Some(stamp) = file_stamp(guest, path)?
            && let Some((kind, _)) = stamp.split_once('\t')
            && let Ok(mode) = u32::from_str_radix(kind, 16)
            && mode & libc::S_IFMT == libc::S_IFREG
        {
            let prior = fragments.insert(
                name.to_owned(),
                Fragment {
                    path: path.to_owned(),
                    stamp: stamp.clone(),
                },
            );
            ensure!(
                prior.is_none_or(|previous: Fragment| previous.stamp == stamp),
                "Ubuntu provides incompatible vendor files for {name}."
            );
        }
    }
    Ok(fragments)
}

// stat does not dereference the final component. The fingerprint also detects
// changes between desktop review and application of the selected action.
fn file_stamp(guest: &Guest, path: &str) -> Result<Option<String>> {
    let result = guest.exec(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/stat",
        "--format=%f\t%d:%i:%s:%y:%z",
        "--",
        path,
    ]);
    match result {
        Ok(stamp) => Ok(Some(stamp.trim().to_owned())),
        Err(error) if expected_failure(&error, 1, "No such file or directory") => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn owned_units(guest: &Guest, package: &Package) -> Result<Vec<String>> {
    if !guest.systemd {
        return Ok(Vec::new());
    }
    let Some(manager) = UserManager::existing(guest)? else {
        return Ok(Vec::new());
    };
    let mut selected = Vec::new();
    for (name, file) in owned_fragments(guest, package)? {
        if manager.unit(&name)?.matches_fragment(guest, &name, &file)? {
            selected.push(name);
        }
    }
    Ok(selected)
}

pub(super) fn remove_units(guest: &Guest, units: &[String]) -> Result<()> {
    if units.is_empty() || !guest.systemd {
        return Ok(());
    }
    ensure!(
        units.iter().all(|unit| valid_unit_name(unit)),
        "Invalid Ubuntu user service name."
    );
    let Some(manager) = UserManager::existing(guest)? else {
        return Ok(());
    };
    for name in units.iter().collect::<BTreeSet<_>>() {
        let mut still_installed = false;
        for directory in VENDOR_DIRECTORIES {
            still_installed |= file_stamp(guest, &format!("{directory}{name}"))?.is_some();
        }
        if still_installed {
            continue;
        }
        let current = manager.unit(name)?;
        if current.id != *name
            || (!current.fragment.is_empty() && vendor_unit(&current.fragment) != Some(name))
        {
            continue;
        }
        // Recheck the actual unit search path, including user and administrator
        // overrides, before disabling any dangling vendor links or stopping a job.
        if manager.replacement_exists(name)? {
            continue;
        }
        if current.running() {
            manager.command(&["stop", "--", name])?;
        }
        manager.remove_dangling_enablement(name)?;
        ensure!(
            !manager.unit(name)?.running(),
            "Ubuntu did not stop the removed user service {name}."
        );
    }
    Ok(())
}

struct UserManager<'a> {
    guest: &'a Guest,
    runtime: String,
}

impl<'a> UserManager<'a> {
    fn existing(guest: &'a Guest) -> Result<Option<Self>> {
        let result = guest.exec(&["/usr/bin/getent", "passwd", DESKTOP_USER]);
        let entry = match result {
            Ok(entry) => entry,
            Err(error) if expected_failure(&error, 2, "") => return Ok(None),
            Err(error) => return Err(error),
        };
        let fields: Vec<_> = entry.trim_end().split(':').collect();
        let uid = match fields.as_slice() {
            [DESKTOP_USER, _, uid, _, _, _, _] => uid.parse::<u32>().ok(),
            _ => None,
        }
        .filter(|uid| (1000..65534).contains(uid))
        .context("Ubuntu returned an invalid app user ID.")?;
        let runtime = format!("/run/user/{uid}");
        match guest.exec(&["/usr/bin/test", "-S", &format!("{runtime}/bus")]) {
            Ok(_) => Ok(Some(Self { guest, runtime })),
            Err(error) if expected_failure(&error, 1, "") => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn start(guest: &'a Guest) -> Result<Self> {
        guest.ensure_app_user()?;
        guest
            .exec(&[
                "/usr/bin/timeout",
                "15s",
                "/usr/bin/loginctl",
                "enable-linger",
                DESKTOP_USER,
            ])
            .context("Start Ubuntu’s service manager for the app account")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(manager) = Self::existing(guest)? {
                return Ok(manager);
            }
            ensure!(
                Instant::now() < deadline,
                "Ubuntu did not start the app account’s user service manager."
            );
            thread::sleep(Duration::from_millis(150));
        }
    }

    fn run(&self, binary: &str, args: &[&str]) -> Result<String> {
        run(
            self.guest
                .user_command(false)
                .arg(&self.guest.id)
                .args([
                    "/usr/bin/env",
                    "LC_ALL=C",
                    &format!("XDG_RUNTIME_DIR={}", self.runtime),
                    &format!("DBUS_SESSION_BUS_ADDRESS=unix:path={}/bus", self.runtime),
                    "/usr/bin/timeout",
                    "--kill-after=2s",
                    "45s",
                    binary,
                ])
                .args(args),
            "Manage Ubuntu’s selected user service",
        )
    }

    fn command(&self, args: &[&str]) -> Result<String> {
        let mut options = vec!["--user", "--no-pager", "--no-ask-password"];
        options.extend_from_slice(args);
        self.run("/usr/bin/systemctl", &options)
    }

    fn unit(&self, name: &str) -> Result<UnitState> {
        let result = self.command(&[
            "show",
            "--all",
            "--property=Id,FragmentPath,LoadState,ActiveState,UnitFileState",
            "--",
            name,
        ]);
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                let Some(failure) = error.downcast_ref::<CommandFailure>() else {
                    return Err(error);
                };
                if !matches!(failure.status.code(), Some(1 | 4))
                    || !failure
                        .stdout
                        .lines()
                        .any(|line| line == "LoadState=not-found")
                {
                    return Err(error);
                }
                failure.stdout.clone()
            }
        };
        UnitState::parse(&output)
    }

    fn require_exact_install(&self, name: &str) -> Result<()> {
        let effective = self.command(&["cat", "--", name])?;
        ensure!(
            !declares_also(&effective),
            "{name} asks systemd to enable or disable other user units. Manage this service from Ubuntu’s user service manager."
        );
        Ok(())
    }

    fn stop(&self, name: &str, current: &UnitState) -> Result<()> {
        if current.running() {
            self.command(&["stop", "--", name])?;
        }
        if current.enabled() {
            self.command(&["disable", "--no-reload", "--", name])?;
            self.command(&["disable", "--runtime", "--no-reload", "--", name])?;
            self.command(&["daemon-reload"])?;
        }
        let after = self.unit(name)?;
        ensure!(
            !after.running() && !after.enabled(),
            "Ubuntu did not stop and disable {name}."
        );
        Ok(())
    }

    fn replacement_exists(&self, name: &str) -> Result<bool> {
        let search_paths = self.run("/usr/bin/systemd-analyze", &["--user", "unit-paths"])?;
        for directory in search_paths.lines() {
            ensure!(
                directory.starts_with('/') && !directory.chars().any(char::is_control),
                "Ubuntu returned an invalid user unit directory."
            );
            if file_stamp(
                self.guest,
                &format!("{}/{name}", directory.trim_end_matches('/')),
            )?
            .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn remove_dangling_enablement(&self, name: &str) -> Result<()> {
        // Some systemd releases require the vendor fragment to exist before
        // disable can remove any links. The reviewed package is already gone.
        let persistent = format!("{DESKTOP_HOME}/.config/systemd/user");
        let runtime = format!("{}/systemd/user", self.runtime);
        for directory in [&persistent, &runtime] {
            match self.run(
                "/usr/bin/realpath",
                &["--canonicalize-existing", "--", directory],
            ) {
                Ok(canonical) if canonical.trim_end() == directory => {
                    remove_dangling_links(directory, name, |args| self.run("/usr/bin/find", args))?;
                }
                Ok(_) => (),
                Err(error) if expected_failure(&error, 1, "No such file or directory") => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

struct UnitState {
    id: String,
    fragment: String,
    load: String,
    active: String,
    install: String,
}

impl UnitState {
    fn parse(output: &str) -> Result<Self> {
        let fields: BTreeMap<_, _> = output
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let required = |key| {
            fields
                .get(key)
                .map(|value| (*value).to_owned())
                .with_context(|| format!("Ubuntu did not report the user unit’s {key}."))
        };
        Ok(Self {
            id: required("Id")?,
            fragment: required("FragmentPath")?,
            load: required("LoadState")?,
            active: required("ActiveState")?,
            install: required("UnitFileState")?,
        })
    }

    fn matches(&self, name: &str, fragment: &str) -> bool {
        self.id == name
            && vendor_unit(fragment) == Some(name)
            && vendor_unit(&self.fragment) == Some(name)
    }

    fn matches_fragment(&self, guest: &Guest, name: &str, fragment: &Fragment) -> Result<bool> {
        Ok(self.matches(name, &fragment.path)
            && (self.fragment == fragment.path
                || file_stamp(guest, &self.fragment)?.as_deref() == Some(&fragment.stamp)))
    }

    fn require_fragment(&self, guest: &Guest, name: &str, fragment: &Fragment) -> Result<()> {
        ensure!(
            self.matches_fragment(guest, name, fragment)?,
            "Ubuntu’s selected user unit {name} is now missing or overridden. Open User services again."
        );
        Ok(())
    }

    fn running(&self) -> bool {
        !matches!(self.active.as_str(), "inactive" | "failed")
    }

    fn enabled(&self) -> bool {
        matches!(self.install.as_str(), "enabled" | "enabled-runtime")
    }
}

fn expected_failure(error: &anyhow::Error, status: i32, diagnostic: &str) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| {
            failure.status.code() == Some(status) && failure.stderr.contains(diagnostic)
        })
}

fn remove_dangling_links(
    directory: &str,
    name: &str,
    find: impl FnOnce(&[&str]) -> Result<String>,
) -> Result<()> {
    find(&[
        "-P",
        directory,
        "-xdev",
        "-mindepth",
        "2",
        "-maxdepth",
        "2",
        "-type",
        "l",
        "-xtype",
        "l",
        "-name",
        name,
        "(",
        "-path",
        &format!("{directory}/*.wants/{name}"),
        "-o",
        "-path",
        &format!("{directory}/*.requires/{name}"),
        "-o",
        "-path",
        &format!("{directory}/*.upholds/{name}"),
        ")",
        "(",
        "-lname",
        &format!("{}{name}", VENDOR_DIRECTORIES[0]),
        "-o",
        "-lname",
        &format!("{}{name}", VENDOR_DIRECTORIES[1]),
        ")",
        "-delete",
    ])?;
    Ok(())
}

fn declares_also(effective: &str) -> bool {
    let mut install = false;
    let mut logical_line = String::new();
    for line in effective.lines() {
        let line = line.trim();
        if line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(part) = line.strip_suffix('\\') {
            logical_line.push_str(part);
            logical_line.push(' ');
            continue;
        }
        logical_line.push_str(line);
        if logical_line.starts_with('[') {
            install = logical_line == "[Install]";
        } else if install
            && let Some((key, value)) = logical_line.split_once('=')
            && key.trim() == "Also"
            && !value.trim().is_empty()
        {
            return true;
        }
        logical_line.clear();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    #[test]
    fn only_lists_literal_main_units_from_vendor_directories() {
        let paths = "/usr/lib/systemd/user/demo.service\n/lib/systemd/user/lib@local.service\n/usr/lib/systemd/user/template@.service\n/usr/lib/systemd/user/prefix/*.service\n/usr/lib/systemd/user/demo.socket\n/usr/lib/systemd/user/replaced.service\n diverted by another-package to: /usr/lib/systemd/user/other.service\n/etc/systemd/user/local.service\n";
        assert_eq!(
            unit_paths(paths).map(|(name, _)| name).collect::<Vec<_>>(),
            ["demo.service", "lib@local.service"]
        );
        for name in [
            "../../other.service",
            "other?.service",
            "a@b@c.service",
            "a\n.service",
            ".service",
        ] {
            assert!(!valid_unit_name(name), "{name}");
        }
    }

    #[test]
    fn refuses_user_override_and_alias_but_accepts_merged_vendor_path() {
        let output = "Id=demo.service\nFragmentPath=/usr/lib/systemd/user/demo.service\nLoadState=loaded\nActiveState=active\nUnitFileState=static\n";
        let state = UnitState::parse(output).unwrap();
        assert!(state.matches("demo.service", "/lib/systemd/user/demo.service"));
        assert!(state.running());
        assert!(!state.enabled());
        let overridden = output.replace("/usr/lib/systemd/user", "/etc/systemd/user");
        assert!(
            !UnitState::parse(&overridden)
                .unwrap()
                .matches("demo.service", "/lib/systemd/user/demo.service")
        );
        let alias = output.replace("Id=demo.service", "Id=other.service");
        assert!(
            !UnitState::parse(&alias)
                .unwrap()
                .matches("demo.service", "/lib/systemd/user/demo.service")
        );
    }

    #[test]
    fn checks_install_lists_in_effective_unit_and_drop_ins() {
        assert!(!declares_also(
            "[Unit]\nAlso=ignored\n[Install]\nWantedBy=default.target\nAlso=\n"
        ));
        assert!(declares_also("[Install]\nAlso = \\\n sibling.service\n"));
        assert!(declares_also(
            "[Install]\nAlso\\\n # comment\n =sibling.service\n"
        ));
        assert!(declares_also(
            "[Install]\nWantedBy=default.target\n# drop-in\n[Install]\nAlso=sibling.service\n"
        ));
    }

    #[test]
    fn prunes_only_dangling_vendor_links_for_the_removed_service() {
        let scope = tempfile::tempdir().unwrap();
        let root = scope.path();
        let name = format!(
            "archdeb-test-{}.service",
            scope.path().file_name().unwrap().to_str().unwrap()
        );
        let vendor = format!("/usr/lib/systemd/user/{name}");
        let wants = root.join("default.target.wants");
        let requires = root.join("other.target.requires");
        let upholds = root.join("legacy.target.upholds");
        let unrelated = root.join("archive");
        for directory in [&wants, &requires, &upholds, &unrelated] {
            fs::create_dir(directory).unwrap();
        }
        let expected = wants.join(&name);
        let old_layout = requires.join(&name);
        symlink(&vendor, &expected).unwrap();
        symlink(format!("/lib/systemd/user/{name}"), &old_layout).unwrap();
        fs::write(upholds.join(&name), "custom unit").unwrap();
        symlink(&vendor, unrelated.join(&name)).unwrap();
        symlink(&vendor, wants.join("alias.service")).unwrap();
        symlink("/dev/null", root.join(&name)).unwrap();
        symlink("/other/vendor/path", root.join("override.target.wants")).unwrap();
        symlink(&unrelated, root.join("external.target.wants")).unwrap();
        remove_dangling_links(root.to_str().unwrap(), &name, |args| {
            run(
                Command::new("/usr/bin/find").args(args),
                "Remove test unit links",
            )
        })
        .unwrap();
        assert!(expected.symlink_metadata().is_err());
        assert!(old_layout.symlink_metadata().is_err());
        for untouched in [
            upholds.join(&name),
            unrelated.join(&name),
            wants.join("alias.service"),
            root.join(&name),
            root.join("override.target.wants"),
            root.join("external.target.wants"),
        ] {
            assert!(
                untouched.symlink_metadata().is_ok(),
                "{}",
                untouched.display()
            );
        }
    }
}
