use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use super::{
    Architecture, BackupReview, Guest, Release, State, lock_display, managed_inventory, podman,
    podman_image_work, portable_bundle, portable_oci, prepare_podman, require_cgroup_v2,
    require_configuration_clear, require_rootless, restart, run, runtime, saved_container_id,
    services, supported_package_architecture, tracked,
};

pub(crate) fn read_backup(path: &Path) -> Result<BackupReview> {
    let review = portable_bundle::review(path)?;
    require_architecture(&review)?;
    Ok(review)
}

fn require_architecture(review: &BackupReview) -> Result<()> {
    let native = Architecture::native()?;
    ensure!(
        review.architecture == native,
        "This Ubuntu backup is for {}. This computer uses {native}.",
        review.architecture
    );
    Ok(())
}

pub(crate) fn export_backup(
    release: Release,
    path: &Path,
    progress: impl Fn(&str),
) -> Result<String> {
    ensure!(
        !path.try_exists()?,
        "A file already exists there. Choose a different backup filename."
    );
    let state = State::open_ubuntu(release)?;
    require_configuration_clear(&state)?;
    let id = saved_container_id(&state.directory().join("container"))?
        .with_context(|| format!("{release} has no environment to back up."))?;
    let _display = lock_display(&state).context("Close the Ubuntu app window before exporting")?;
    require_rootless()?;
    restart::inspect_managed(&id, release)?;
    let systemd = Guest::inspect_runtime(&id)?.systemd;
    let architecture = Architecture::native()?;
    let work = tempfile::Builder::new()
        .prefix("backup-")
        .tempdir_in(state.directory())
        .context("Prepare temporary Ubuntu backup storage")?;
    let archive = work.path().join("image.oci");
    let before = restart::dpkg_digest(&id, work.path())?;
    progress("Taking a snapshot of the Ubuntu environment.");
    let snapshot = services::commit_snapshot(&state, &id, true)?;
    let image_id = snapshot.strip_prefix("sha256:").unwrap_or(&snapshot);
    let image = format!("sha256:{image_id}");
    let result = (|| {
        ensure!(
            restart::dpkg_digest(&id, work.path())? == before,
            "Ubuntu’s package database changed while the backup was being taken."
        );
        with_validation_container(&image, release, systemd, |guest| {
            ensure!(
                restart::dpkg_digest(&guest.id, work.path())? == before,
                "The backup does not match the original Ubuntu package database."
            );
            Ok(())
        })?;
        progress("Saving the Ubuntu filesystem and package records.");
        run(
            podman_image_work(work.path())
                .args(["save", "--format", "oci-archive", "--output"])
                .arg(&archive)
                .arg(image_id),
            "Write the Ubuntu filesystem image",
        )?;
        ensure!(
            portable_oci::image_id(&archive, architecture)? == image,
            "The saved Ubuntu image does not match the snapshot."
        );
        portable_bundle::write(
            path,
            &archive,
            state.directory(),
            release,
            architecture,
            systemd,
        )
    })();
    discard_image(&image);
    result?;
    Ok(format!("Saved the {release} backup to {}.", path.display()))
}

pub(crate) fn restore_backup(review: &BackupReview, progress: impl Fn(&str)) -> Result<String> {
    require_architecture(review)?;
    let release = review.release;
    let state = State::open_ubuntu(release)?;
    require_unused(&state, release)?;
    let _display = lock_display(&state)?;
    let parent = state
        .directory()
        .parent()
        .context("Locate the Ubuntu state folder")?;
    progress("Checking the backup and its package files.");
    let bundle = portable_bundle::read(review, parent)?;
    ensure!(
        bundle.release == release,
        "The reviewed Ubuntu release changed."
    );
    let image = portable_oci::image_id(&bundle.image, bundle.architecture)?;
    prepare_podman(&progress)?;
    runtime::require_new_container()?;
    if bundle.systemd {
        require_cgroup_v2()?;
    }
    let existing = image_exists(&image)?;
    let result = (|| {
        if !existing {
            let staging = bundle
                .image
                .parent()
                .context("Locate the staged Ubuntu image")?;
            progress("Loading the Ubuntu filesystem into rootless Podman.");
            run(
                podman_image_work(staging)
                    .args(["load", "--input"])
                    .arg(&bundle.image),
                "Load the Ubuntu backup image",
            )?;
        }
        ensure!(
            image_exists(&image)?,
            "Podman did not load the reviewed Ubuntu image."
        );
        progress("Verifying the restored package database with networking disabled.");
        let inventory = with_validation_container(&image, release, bundle.systemd, |guest| {
            let staged = State::open_directory(bundle.state.clone())?;
            managed_inventory(&staged, guest, &tracked(&staged)?)
        })?;
        let candidate = Guest::create_container(&image, release, bundle.systemd)?;
        let published = (|| {
            if bundle.systemd {
                services::save_inventory_for(&bundle.state, &candidate, &inventory)?;
            }
            restart::save_id(&bundle.state.join("container"), &candidate)?;
            publish(&state, &bundle.state, release)
        })();
        if published.is_err() {
            discard_container(&candidate);
        }
        published.map(|sync_warning| (inventory.len(), sync_warning))
    })();
    if result.is_err() && !existing {
        discard_image(&image);
    }
    let (count, sync_warning) = result?;
    let mut message = format!(
        "Restored {release} with {count} managed {}.",
        if count == 1 { "package" } else { "packages" }
    );
    if bundle.systemd {
        message.push_str(" Use Start services to run its Ubuntu system services.");
    }
    if let Some(error) = sync_warning {
        message.push_str(&format!(
            " Saving the restored Ubuntu state to disk reported an error. {error}"
        ));
    }
    Ok(message)
}

fn with_validation_container<T>(
    image: &str,
    release: Release,
    systemd: bool,
    validate: impl FnOnce(&Guest) -> Result<T>,
) -> Result<T> {
    let id = Guest::create_container_on_network(image, release, false, "none")?;
    let result = (|| {
        let guest = Guest::start(id.clone(), release)?;
        let os_release = guest.exec(&["/usr/bin/cat", "/etc/os-release"])?;
        let field = |name| {
            os_release.lines().find_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key == name).then(|| value.trim_matches('"'))
            })
        };
        ensure!(
            field("ID") == Some("ubuntu") && field("VERSION_ID") == Some(release.as_str()),
            "The backup filesystem does not match {release}."
        );
        let native = Architecture::native()?;
        ensure!(
            guest
                .exec(&["/usr/bin/dpkg", "--print-architecture"])?
                .trim()
                == native.as_str(),
            "The backup package database has a different architecture."
        );
        ensure!(
            guest.exec(&["/usr/bin/dpkg", "--audit"])?.trim().is_empty(),
            "The Ubuntu snapshot has unfinished package configuration."
        );
        ensure!(
            guest.packages()?.iter().all(|package| {
                supported_package_architecture(native, &package.architecture)
                    && (package.architecture != native.compat_architecture()
                        || native.can_run_compat())
            }),
            "The backup includes a package architecture this computer cannot run."
        );
        if systemd {
            let status = guest.exec(&[
                "/usr/bin/dpkg-query",
                "-W",
                "-f",
                "${db:Status-Status}",
                "systemd-sysv",
            ])?;
            ensure!(
                status == "installed",
                "The backup is missing its Ubuntu system service manager."
            );
        }
        validate(&guest)
    })();
    discard_container(&id);
    result
}

fn require_unused(state: &State, release: Release) -> Result<()> {
    let absent = fs::read_dir(state.directory())?.try_fold(true, |unused, entry| {
        let entry = entry?;
        Ok::<_, io::Error>(
            unused
                && matches!(entry.file_name().to_str(), Some("lock" | "display.lock"))
                && entry.file_type()?.is_file(),
        )
    })?;
    ensure!(
        absent,
        "{release} already has an Ubuntu environment or saved package state. Restore requires an unused release."
    );
    Ok(())
}

fn publish(state: &State, staged: &Path, release: Release) -> Result<Option<io::Error>> {
    require_unused(state, release)?;
    // Preserve the lock inodes across the directory exchange so that both
    // already-waiting readers and new readers synchronize with this restore.
    fs::remove_file(staged.join("lock"))?;
    for name in ["lock", "display.lock"] {
        fs::hard_link(state.directory().join(name), staged.join(name))?;
    }
    File::open(staged)?.sync_all()?;
    let staged_parent = File::open(staged.parent().context("Locate the staged Ubuntu backup")?)?;
    let live_parent = File::open(
        state
            .directory()
            .parent()
            .context("Locate the Ubuntu state")?,
    )?;
    let from = CString::new(staged.as_os_str().as_encoded_bytes())?;
    let to = CString::new(state.directory().as_os_str().as_encoded_bytes())?;
    // SAFETY: Both C strings live through renameat2, and both paths refer to
    // real directories on the same filesystem.
    let changed = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if changed != 0 {
        return Err(io::Error::last_os_error()).context("Activate the restored Ubuntu environment");
    }
    let staged_sync = staged_parent.sync_all();
    let live_sync = live_parent.sync_all();
    Ok(staged_sync.and(live_sync).err())
}

fn image_exists(image: &str) -> Result<bool> {
    match podman().args(["image", "exists", image]).status()?.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("Podman could not check for the Ubuntu backup image."),
    }
}

fn discard_container(id: &str) {
    let _ = run(
        podman().args(["rm", "--force", id]),
        "Remove the temporary Ubuntu container",
    );
}

fn discard_image(image: &str) {
    let _ = run(
        podman().args(["image", "rm", "--no-prune", image]),
        "Remove the temporary Ubuntu image",
    );
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn publishes_package_state_and_container_together_under_the_same_locks() -> Result<()> {
        let work = tempfile::tempdir()?;
        let live = work.path().join("system");
        let staged_path = work.path().join("staged");
        let state = State::open_directory(live.clone())?;
        let display = lock_display(&state)?;
        let staged = State::open_directory(staged_path.clone())?;
        fs::write(staged_path.join("container"), "abc")?;
        fs::write(staged_path.join("packages.json"), "[\"test-app\"]")?;
        drop(staged);
        let locks = [
            fs::metadata(live.join("lock"))?.ino(),
            display.metadata()?.ino(),
        ];

        assert!(publish(&state, &staged_path, Release::Noble)?.is_none());
        assert_eq!(fs::read_to_string(live.join("container"))?, "abc");
        assert_eq!(
            fs::read_to_string(live.join("packages.json"))?,
            "[\"test-app\"]"
        );
        assert!(!staged_path.join("container").exists());
        for (name, inode) in ["lock", "display.lock"].into_iter().zip(locks) {
            let lock = OpenOptions::new().write(true).open(live.join(name))?;
            assert_eq!(lock.metadata()?.ino(), inode);
            assert!(lock.try_lock().is_err());
        }
        assert!(require_unused(&state, Release::Noble).is_err());
        Ok(())
    }
}
