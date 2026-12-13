use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::ubuntu_ports::{self, ServicePort};

use super::restart;
use super::{
    Architecture, DESKTOP_USER, Guest, Package, Release, State, lock_display, managed_inventory,
    podman, prepare_podman, require_configuration_clear, require_rootless, run, runtime_available,
    saved_container_id, tracked, valid_id,
};

const INVENTORY_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ServiceEnvironment {
    pub(crate) release: Release,
    pub(crate) running: bool,
}

#[derive(Deserialize, Serialize)]
struct Inventory {
    container: String,
    packages: Vec<Package>,
}

pub(crate) fn service_environments() -> Result<Vec<ServiceEnvironment>> {
    let mut environments = Vec::new();
    if !runtime_available() {
        ubuntu_ports::close_all();
        return Ok(environments);
    }
    for release in Release::ALL {
        if let Some(id) = saved_container_id(&State::ubuntu_directory(release)?.join("container"))?
        {
            let status = Guest::inspect_runtime(&id)?;
            if !status.running {
                ubuntu_ports::close_release(release);
            }
            if status.systemd {
                environments.push(ServiceEnvironment {
                    release,
                    running: status.running,
                });
            }
        }
    }
    Ok(environments)
}

pub(super) fn save_inventory(state: &State, guest: &Guest, packages: &[Package]) -> Result<()> {
    save_inventory_for(state.directory(), &guest.id, packages)
}

pub(super) fn save_inventory_for(directory: &Path, id: &str, packages: &[Package]) -> Result<()> {
    let mut file = NamedTempFile::new_in(directory)?;
    let inventory = Inventory {
        container: id.to_owned(),
        packages: packages.to_vec(),
    };
    serde_json::to_writer(&mut file, &inventory)?;
    ensure!(
        file.as_file().metadata()?.len() <= INVENTORY_LIMIT,
        "Ubuntu’s saved service environment inventory exceeds its size limit."
    );
    file.as_file().sync_all()?;
    file.persist(directory.join(format!("services-inventory-{id}.json")))?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(super) fn cached_inventory(state: &State, id: &str) -> Result<Vec<Package>> {
    let file = File::open(
        state
            .directory()
            .join(format!("services-inventory-{id}.json")),
    )
    .context("Read the saved Ubuntu service environment inventory")?;
    let mut data = Vec::new();
    file.take(INVENTORY_LIMIT + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= INVENTORY_LIMIT,
        "Ubuntu’s saved service environment inventory exceeds its size limit."
    );
    let inventory: Inventory = serde_json::from_slice(&data)
        .context("Read the saved Ubuntu service environment inventory")?;
    ensure!(
        inventory.container == id,
        "The saved service inventory belongs to a different Ubuntu container. Start services to refresh it."
    );
    Ok(inventory.packages)
}

pub(crate) fn enable_services(release: Release, progress: impl Fn(&str)) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    prepare_podman(&progress)?;
    let _display = lock_display(&state)?;
    super::require_cgroup_v2()?;
    let record = state.directory().join("container");
    let original = Guest::open(&state, release, true, &progress)?
        .context("Open the Ubuntu environment for service setup")?;
    if original.systemd {
        return Ok(format!("System services are running in {release}."));
    }
    let original_packages = original.packages()?;
    let managed = tracked(&state)?;
    let old = &original.id;
    let original_database = restart::dpkg_digest(old, state.directory())?;
    progress("Preparing a copy of the Ubuntu environment for system services.");
    let result = (|| {
        stop_container(old, "2")?;
        ensure!(
            restart::dpkg_digest(old, state.directory())? == original_database,
            "Ubuntu’s package database changed while the original environment was stopping."
        );
        let image = prepare_image(
            &state,
            old,
            release,
            &original_packages,
            &managed,
            &progress,
        )?;
        let candidate = match Guest::create_container(&image, release, true) {
            Ok(candidate) => candidate,
            Err(error) => {
                discard_image(&image);
                return Err(error);
            }
        };
        let ready = (|| {
            let expected = restart::dpkg_digest(&candidate, state.directory())?;
            progress("Starting Ubuntu’s system service manager.");
            let guest = Guest::start(candidate.clone(), release)?;
            ensure!(
                guest
                    .exec(&["/usr/bin/dpkg", "--print-architecture"])?
                    .trim()
                    == Architecture::native()?.as_str(),
                "The service environment has the wrong system architecture."
            );
            ensure!(
                restart::dpkg_digest(&candidate, state.directory())? == expected,
                "Ubuntu’s package database changed while system services were starting."
            );
            ensure!(
                saved_container_id(&record)?.as_deref() == Some(old),
                "The Ubuntu container changed during service setup."
            );
            ensure!(
                !Guest::inspect_runtime(old)?.running
                    && restart::dpkg_digest(old, state.directory())? == original_database,
                "The original Ubuntu environment changed during service setup."
            );
            save_inventory(
                &state,
                &guest,
                &managed_inventory(&state, &guest, &managed)?,
            )?;
            restart::save_id(
                &state
                    .directory()
                    .join(format!("container-before-services-{old}")),
                old,
            )?;
            File::open(state.directory())?.sync_all()?;
            restart::save_id(&record, &candidate)?;
            Ok::<(), anyhow::Error>(())
        })();
        if ready.is_err() {
            discard_container(&candidate);
            discard_image(&image);
        }
        ready
    })();
    if let Err(error) = result {
        let error = if !original.stop_on_drop
            && let Err(restart_error) = Guest::start(old.clone(), release)
        {
            error.context(format!(
                "Could not restart the original container. {restart_error:#}"
            ))
        } else {
            error
        };
        return Err(error.context(format!("The original {release} container was kept")));
    }
    let mut message = format!("System services are running in {release}.");
    if let Err(error) = File::open(state.directory()).and_then(|directory| directory.sync_all()) {
        message.push_str(&format!(
            "\nSaving the Ubuntu workspace reported an error. {error}"
        ));
    }
    Ok(message)
}

fn prepare_image(
    state: &State,
    original: &str,
    release: Release,
    original_packages: &[Package],
    managed: &std::collections::BTreeSet<String>,
    progress: &impl Fn(&str),
) -> Result<String> {
    let base = commit_snapshot(state, original, true)?;
    let result = (|| {
        let id = Guest::create_container(&base, release, false)?;
        let image = (|| {
            let prepared = Guest::start(id.clone(), release)?;
            progress("Installing systemd and D-Bus from Ubuntu’s signed repositories.");
            prepared.refresh()?;
            prepared.apt([
                "--no-remove",
                "--no-install-recommends",
                "install",
                "systemd-sysv",
                "dbus",
            ])?;
            ensure!(
                prepared
                    .exec(&["/usr/bin/dpkg", "--audit"])?
                    .trim()
                    .is_empty(),
                "Ubuntu could not complete the service manager setup."
            );
            require_existing_packages(original_packages, &prepared.packages()?, managed)?;
            remove_installer_policy(&prepared)?;
            commit_snapshot(state, &id, true)
        })();
        discard_container(&id);
        image
    })();
    discard_image(&base);
    result
}

pub(crate) fn start_services(release: Release, progress: impl Fn(&str)) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    let id = service_container(&state)?;
    require_rootless()?;
    progress("Starting Ubuntu’s system services.");
    let guest = Guest::start(id.clone(), release)
        .map_err(|error| restart::record_failed_start(&state, release, id, error))?;
    restart::clear(&state)?;
    save_inventory(
        &state,
        &guest,
        &managed_inventory(&state, &guest, &tracked(&state)?)?,
    )?;
    Ok(format!("System services are running in {release}."))
}

pub(crate) fn stop_services(release: Release, progress: impl Fn(&str)) -> Result<String> {
    let state = State::open_ubuntu(release)?;
    let _display = lock_display(&state)?;
    require_configuration_clear(&state)?;
    require_rootless()?;
    let id = service_container(&state)?;
    ubuntu_ports::close_release(release);
    progress("Stopping Ubuntu’s system services.");
    stop_container(&id, "20")?;
    Ok(format!("Stopped system services in {release}."))
}

pub(crate) fn forward_service_port(
    release: Release,
    local_port: u16,
    ubuntu_port: u16,
    progress: impl Fn(&str),
) -> Result<ServicePort> {
    ensure!(
        ubuntu_port != 0,
        "Enter the TCP port used by the Ubuntu service."
    );
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    require_rootless()?;
    let id = saved_container_id(&state.directory().join("container"))?
        .context("This Ubuntu environment has not been installed.")?;
    let runtime = Guest::inspect_runtime(&id)?;
    ensure!(
        runtime.systemd && runtime.running,
        "Start system services in this Ubuntu environment before forwarding a port."
    );
    let guest = Guest::start_with_runtime(id.clone(), release, runtime)?;
    if !guest
        .packages()?
        .iter()
        .any(|package| package.name == "socat")
    {
        progress("Installing Ubuntu’s TCP relay from its signed repositories.");
        guest.install_session_packages(&state, false, &["socat"])?;
    }
    guest.ensure_app_user()?;
    progress("Opening the local Arch port.");
    ubuntu_ports::open(release, local_port, ubuntu_port, move || {
        service_port_command(&id, ubuntu_port)
    })
}

fn service_port_command(id: &str, ubuntu_port: u16) -> Command {
    let mut command = podman();
    command.args([
        "exec",
        "--interactive",
        "--detach-keys=",
        "--user",
        DESKTOP_USER,
        id,
        "/usr/bin/socat",
        "-t",
        "10",
        "-",
        &format!("TCP4:127.0.0.1:{ubuntu_port}"),
    ]);
    command
}

fn service_container(state: &State) -> Result<String> {
    let id = saved_container_id(&state.directory().join("container"))?
        .context("This Ubuntu environment has not been installed.")?;
    ensure!(
        Guest::inspect_runtime(&id)?.systemd,
        "System services have not been enabled for this Ubuntu environment."
    );
    Ok(id)
}

pub(super) fn commit_snapshot(state: &State, id: &str, pause: bool) -> Result<String> {
    // Image layer copies can outgrow the system temporary filesystem.
    // Only commit uses this private directory. Container startup needs
    // its temporary paths to remain reachable from the guest user namespace.
    let work = tempfile::Builder::new()
        .prefix("snapshot-")
        .tempdir_in(state.directory())
        .context("Prepare temporary Ubuntu snapshot storage")?;
    let pause = if pause {
        "--pause=true"
    } else {
        "--pause=false"
    };
    let image = run(
        podman()
            .env("TMPDIR", work.path())
            .args(["commit", "--quiet", pause, id]),
        "Save a local copy of the Ubuntu environment",
    )?;
    let image = image.trim();
    ensure!(
        valid_id(image.strip_prefix("sha256:").unwrap_or(image)),
        "Podman returned an invalid Ubuntu image identifier."
    );
    Ok(image.to_owned())
}

fn discard_container(id: &str) {
    let _ = run(
        podman().args(["rm", "--force", id]),
        "Remove the temporary Ubuntu container",
    );
}

fn discard_image(image: &str) {
    let _ = run(
        podman().args(["image", "rm", image]),
        "Remove the temporary Ubuntu image",
    );
}

fn stop_container(id: &str, timeout: &str) -> Result<()> {
    run(
        podman().args(["stop", "--ignore", "--time", timeout, id]),
        "Stop the Ubuntu container",
    )?;
    ensure!(
        !Guest::inspect_runtime(id)?.running,
        "The Ubuntu container is still running."
    );
    Ok(())
}

fn require_existing_packages(
    before: &[Package],
    after: &[Package],
    managed: &std::collections::BTreeSet<String>,
) -> Result<()> {
    for original in before {
        ensure!(
            after.iter().any(|current| current.name == original.name
                && current.architecture == original.architecture
                && (!managed.contains(&original.tracking_key())
                    || current.version == original.version)),
            "Preparing system services would change or remove the installed package {} {} ({}).",
            original.name,
            original.version,
            original.architecture
        );
    }
    Ok(())
}

fn remove_installer_policy(guest: &Guest) -> Result<()> {
    // Remove only Arch DEB's original startup suppression, leaving any policy
    // supplied by the Ubuntu administrator or another package in place.
    guest.exec(&[
        "/bin/sh",
        "-ec",
        r#"
policy=/usr/sbin/policy-rc.d
if [ -f "$policy" ] && [ ! -L "$policy" ]; then
    expected=$(printf '#!/bin/sh\nexit 101\n' | /usr/bin/sha256sum)
    actual=$(/usr/bin/sha256sum < "$policy")
    if [ "$actual" = "$expected" ]; then /usr/bin/rm -- "$policy"; fi
fi
"#,
    ])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_connection_uses_the_selected_container_and_ubuntu_loopback() {
        let id = "a1".repeat(32);
        let command = service_port_command(&id, 8080);
        assert!(command.get_args().eq([
            "--remote=false",
            "exec",
            "--interactive",
            "--detach-keys=",
            "--user",
            DESKTOP_USER,
            &id,
            "/usr/bin/socat",
            "-t",
            "10",
            "-",
            "TCP4:127.0.0.1:8080",
        ]));
    }
}
