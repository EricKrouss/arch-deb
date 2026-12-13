use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::{
    Architecture, CommandFailure, Guest, Release, State, lock_display, podman, require_rootless,
    run, saved_container_id, valid_id,
};

const MARKER: &str = "container-restart-repair";
const START: &str = "Start the rootless Ubuntu container";
const VERIFY_RUNNING: &str = "Check the running Ubuntu container";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RuntimeFailure {
    MissingFiles,
    StaleRunning,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RestartRecovery {
    pub(crate) release: Release,
    pub(crate) container_id: String,
}

impl fmt::Display for RestartRecovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Podman could not reopen {} because temporary container files are missing. Select this Ubuntu environment and choose Repair Ubuntu.",
            self.release
        )
    }
}

impl std::error::Error for RestartRecovery {}

pub(super) fn record_failed_start(
    state: &State,
    release: Release,
    id: String,
    error: anyhow::Error,
) -> anyhow::Error {
    let Some(failure) = runtime_failure(&error, &id) else {
        return error;
    };
    if inspect_managed(&id, release).ok() != Some(failure == RuntimeFailure::StaleRunning) {
        return error;
    }
    if let Err(write_error) = save_id(&state.directory().join(MARKER), &id) {
        return error.context(format!(
            "Could not save the Ubuntu restart repair. {write_error:#}"
        ));
    }
    error.context(RestartRecovery {
        release,
        container_id: id,
    })
}

pub(super) fn clear(state: &State) -> Result<()> {
    match fs::remove_file(state.directory().join(MARKER)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Clear the Ubuntu restart repair marker"),
    }
}

pub(super) fn pending_for(state: &State, id: &str) -> Result<bool> {
    Ok(saved_container_id(&state.directory().join(MARKER))?.as_deref() == Some(id))
}

pub(crate) fn restart_recoveries() -> Result<Vec<RestartRecovery>> {
    let mut ready = Vec::new();
    for release in Release::ALL {
        let directory = State::ubuntu_directory(release)?;
        if let Some(id) = saved_container_id(&directory.join(MARKER))?
            && saved_container_id(&directory.join("container"))?.as_deref() == Some(&id)
        {
            ready.push(RestartRecovery {
                release,
                container_id: id,
            });
        }
    }
    Ok(ready)
}

pub(crate) fn recover_restart(
    recovery: &RestartRecovery,
    progress: impl Fn(&str),
) -> Result<String> {
    let release = recovery.release;
    let state = State::open_ubuntu(release)?;
    let _display = lock_display(&state)?;
    let record = state.directory().join("container");
    let old = recovery.container_id.as_str();
    require_current(&state, recovery)?;
    require_rootless()?;
    inspect_managed(old, release)?;
    progress("Rechecking the existing Ubuntu container.");
    let failure = match Guest::start(old.to_owned(), release) {
        Ok(guest) => {
            drop(guest);
            clear(&state)?;
            return Ok(format!("Reopened {release} with its existing container."));
        }
        Err(error) => {
            let Some(failure) = runtime_failure(&error, old) else {
                return Err(error.context(format!(
                    "{release} has a different startup error. Its container was kept."
                )));
            };
            failure
        }
    };

    let expected = (failure == RuntimeFailure::MissingFiles)
        .then(|| dpkg_digest(old, state.directory()))
        .transpose()?;
    require_repair_state(old, release, failure)?;
    progress("Saving a local copy of the Ubuntu container and its files.");
    // Podman can report a running state after the OCI process is gone.
    // A copy of a stale container must not attempt to pause that process.
    let image =
        super::services::commit_snapshot(&state, old, failure != RuntimeFailure::StaleRunning)?;
    require_repair_state(old, release, failure)?;
    if let Some(expected) = expected {
        ensure!(
            dpkg_digest(old, state.directory())? == expected,
            "The original Ubuntu package database changed during repair."
        );
    }

    progress("Starting the recovered Ubuntu environment.");
    let replacement =
        Guest::create_container(&image, release, Guest::inspect_runtime(old)?.systemd)?;
    let verified = (|| {
        ensure!(
            !inspect_managed(&replacement, release)?,
            "The replacement Ubuntu container started before it could be verified."
        );
        // In the stale-running case Podman routes cp through a missing process
        // namespace. Read the database in the stopped copy of the exact image
        // instead, before any process can modify it.
        let before_start = dpkg_digest(&replacement, state.directory())?;
        ensure!(
            expected.is_none_or(|digest| digest == before_start),
            "The saved Ubuntu package database did not match the original."
        );
        let guest = Guest::start(replacement.clone(), release)?;
        ensure!(
            guest
                .exec(&["/usr/bin/dpkg", "--print-architecture"])?
                .trim()
                == Architecture::native()?.as_str(),
            "The recovered Ubuntu package manager reported the wrong architecture."
        );
        ensure!(
            dpkg_digest(&replacement, state.directory())? == before_start,
            "The recovered Ubuntu package database changed during startup."
        );
        if guest.systemd {
            super::services::save_inventory(
                &state,
                &guest,
                &super::managed_inventory(&state, &guest, &super::tracked(&state)?)?,
            )?;
        }
        // Keep the original in Podman, alongside its local image.
        require_current(&state, recovery)?;
        require_repair_state(old, release, failure)?;
        if let Some(expected) = expected {
            ensure!(
                dpkg_digest(old, state.directory())? == expected,
                "The original Ubuntu package database changed during repair."
            );
        }
        let backup = state
            .directory()
            .join(format!("container-before-repair-{old}"));
        save_id(&backup, old)?;
        File::open(state.directory())?.sync_all()?;
        save_id(&record, &replacement)?;
        crate::ubuntu_ports::close_release(release);
        Ok::<(), anyhow::Error>(())
    })();
    if let Err(error) = verified {
        let _ = run(
            podman().args(["rm", "--force", &replacement]),
            "Remove the unverified replacement container",
        );
        return Err(error.context(format!("The original {release} container was kept.")));
    }
    let mut message = format!("Repaired {release}. Its original container was kept in Podman.");
    if let Err(error) = File::open(state.directory()).and_then(|directory| directory.sync_all()) {
        message.push_str(&format!(
            "\nSaving the repaired workspace to disk reported an error. {error}"
        ));
    } else if let Err(error) = clear(&state) {
        message.push_str(&format!(
            "\nClearing the repair marker reported an error. {error:#}"
        ));
    }
    Ok(message)
}

fn require_current(state: &State, recovery: &RestartRecovery) -> Result<()> {
    let id = recovery.container_id.as_str();
    ensure!(
        valid_id(id)
            && saved_container_id(&state.directory().join("container"))?.as_deref() == Some(id)
            && saved_container_id(&state.directory().join(MARKER))?.as_deref() == Some(id),
        "The Ubuntu container changed after repair was reviewed. Choose the environment again."
    );
    Ok(())
}

pub(super) fn save_id(path: &Path, id: &str) -> Result<()> {
    let parent = path.parent().context("Locate Ubuntu state")?;
    let mut file = NamedTempFile::new_in(parent)?;
    writeln!(file, "{id}")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub(super) fn inspect_managed(id: &str, release: Release) -> Result<bool> {
    const FIELDS: &str = "{{.Id}}\n{{.State.Status}}\n{{index .Config.Labels \"org.archdeb.environment\"}}\n{{.Config.Hostname}}\n{{len .Mounts}}\n{{.HostConfig.Privileged}}\n{{.HostConfig.UsernsMode}}";
    ensure!(valid_id(id), "Invalid Ubuntu container identifier.");
    let fields = run(
        podman().args(["container", "inspect", "--format", FIELDS, id]),
        "Check the managed Ubuntu container",
    )?;
    let values: Vec<_> = fields.lines().collect();
    ensure!(
        matches!(values.as_slice(), [actual, "configured" | "created" | "exited" | "stopped" | "running", label, hostname, "0", "false", "private"]
            if *actual == id && *label == format!("ubuntu-{}", release.as_str()) && *hostname == Guest::hostname(release)),
        "The container for {release} does not have its expected Arch DEB identity and isolation."
    );
    Ok(values[1] == "running")
}

fn require_repair_state(id: &str, release: Release, failure: RuntimeFailure) -> Result<()> {
    let running = inspect_managed(id, release)?;
    ensure!(
        running == (failure == RuntimeFailure::StaleRunning),
        "The original Ubuntu container changed during repair."
    );
    if running {
        let still_missing = Guest::verify_running(id)
            .err()
            .is_some_and(|error| runtime_failure(&error, id) == Some(failure));
        ensure!(
            still_missing,
            "The original Ubuntu container changed during repair."
        );
    }
    Ok(())
}

pub(super) fn dpkg_digest(id: &str, directory: &Path) -> Result<[u8; 32]> {
    let work = tempfile::Builder::new()
        .prefix("package-status-")
        .tempdir_in(directory)
        .context("Prepare temporary storage for the Ubuntu package database")?;
    let path = work.path().join("status");
    run(
        podman()
            .args(["cp", &format!("{id}:/var/lib/dpkg/status")])
            .arg(&path),
        "Read the Ubuntu package database",
    )?;
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "Ubuntu returned an invalid package database."
    );
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(hash.finalize().into())
}

fn runtime_failure(error: &anyhow::Error, id: &str) -> Option<RuntimeFailure> {
    let failure = error.downcast_ref::<CommandFailure>()?;
    if !valid_id(id) {
        return None;
    }
    let (beginning, suffix, end, kind) = match (failure.operation.as_str(), failure.status.code()) {
        (START, Some(125)) => (
            format!(
                "Error: unable to start container \"{id}\": creating resolv.conf for container {id}: open "
            ),
            Path::new(id).join("userdata/resolv.conf"),
            ": no such file or directory",
            RuntimeFailure::MissingFiles,
        ),
        (VERIFY_RUNNING, Some(127)) => (
            format!("Error: crun: container \x60{id}\x60 does not exist: open \x60"),
            Path::new("crun").join(id).join("status"),
            "\x60: No such file or directory: OCI runtime attempted to invoke a command that was not found",
            RuntimeFailure::StaleRunning,
        ),
        _ => return None,
    };
    failure
        .stderr
        .lines()
        .any(|line| {
            line.strip_prefix(&beginning)
                .and_then(|rest| rest.strip_suffix(end))
                .is_some_and(|path| {
                    Path::new(path).is_absolute() && Path::new(path).ends_with(&suffix)
                })
        })
        .then_some(kind)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn only_missing_runtime_files_from_this_container_trigger_repair() {
        let id = "a".repeat(64);
        let stderr = format!(
            "Error: unable to start container \"{id}\": creating resolv.conf for container {id}: open /run/user/1000/containers/overlay-containers/{id}/userdata/resolv.conf: no such file or directory"
        );
        let error = |stderr: String, operation: &str, code| {
            CommandFailure {
                operation: operation.to_owned(),
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: String::new(),
                stderr,
            }
            .into()
        };
        assert_eq!(
            runtime_failure(&error(stderr.clone(), START, 125), &id),
            Some(RuntimeFailure::MissingFiles)
        );
        assert_eq!(runtime_failure(&error(stderr.clone(), START, 1), &id), None);
        assert_eq!(
            runtime_failure(&error(stderr.clone(), "Run a package script", 125), &id),
            None
        );
        assert_eq!(
            runtime_failure(&error(stderr.clone(), START, 125), &"b".repeat(64)),
            None
        );
        assert_eq!(
            runtime_failure(
                &error(
                    stderr.replace("no such file or directory", "permission denied"),
                    START,
                    125
                ),
                &id
            ),
            None
        );

        let abrupt = format!(
            "Error: crun: container `{id}` does not exist: open `/run/user/1000/crun/{id}/status`: No such file or directory: OCI runtime attempted to invoke a command that was not found"
        );
        assert_eq!(
            runtime_failure(&error(abrupt.clone(), VERIFY_RUNNING, 127), &id),
            Some(RuntimeFailure::StaleRunning)
        );
        assert_eq!(
            runtime_failure(&error(abrupt.clone(), VERIFY_RUNNING, 125), &id),
            None
        );
        assert_eq!(
            runtime_failure(
                &error(abrupt.clone(), "Run the Ubuntu package manager", 127),
                &id
            ),
            None
        );
        assert_eq!(
            runtime_failure(
                &error(abrupt.replace("/crun/", "/unrelated/"), VERIFY_RUNNING, 127),
                &id
            ),
            None
        );
    }
}
