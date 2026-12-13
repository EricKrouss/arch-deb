use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{CommandFailure, podman, run, runtime_available, valid_id};

const ROOTLESS_REQUIRED: &str =
    "The Ubuntu environment must run as your normal user with rootless Podman.";
const SUBORDINATE_IDS_REQUIRED: &str = "Podman needs subordinate user and group ID mappings for your Arch account. Ask your system administrator to check your account’s rootless Podman setup (usually /etc/subuid and /etc/subgid), then retry.";
const MAPPING_HELPER_FAILED: &str = "Podman could not apply the user or group ID mappings for your Arch account. Open Arch DEB from your regular desktop session. If this continues, ask your system administrator to check the newuidmap and newgidmap helpers.";
const USER_NAMESPACE_FAILED: &str = "Podman could not create the user namespace needed for Ubuntu. Open Arch DEB from your regular desktop session. If this continues, ask your system administrator to check whether rootless containers are allowed.";

pub(super) fn require_rootless() -> Result<()> {
    ensure_runtime_available()?;
    // SAFETY: geteuid does not take any arguments or access caller memory.
    let uid = unsafe { libc::geteuid() };
    ensure!(uid != 0, ROOTLESS_REQUIRED);
    // The CLI is always local, and its effective user and storage environment
    // are unchanged within the installer process. Retry failed setup checks.
    static ROOTLESS: Mutex<bool> = Mutex::new(false);
    let mut verified = ROOTLESS.lock().expect("rootless Podman verification lock");
    if *verified {
        return Ok(());
    }
    // Verify the actual local namespace mapping without collecting host-wide
    // Podman diagnostics. In rootless Podman the invoking user maps to UID 0.
    let mapping = run_setup(
        podman().args(["unshare", "/usr/bin/cat", "/proc/self/uid_map"]),
        "Check the rootless Podman setup",
    )?;
    let uid = uid.to_string();
    ensure!(
        mapping
            .lines()
            .any(|line| line.split_whitespace().eq(["0", &uid, "1"])),
        ROOTLESS_REQUIRED
    );
    *verified = true;
    Ok(())
}

pub(super) fn require_new_container() -> Result<()> {
    ensure_runtime_available()?;
    let info = run_setup(
        podman().args(["info", "--format", "{{json .Host}}"]),
        "Check Podman’s user namespace and ID mappings",
    )?;
    check_new_container_info(&info)
}

fn ensure_runtime_available() -> Result<()> {
    ensure!(
        runtime_available(),
        "Install Podman from Arch’s official Extra repository to use the isolated Ubuntu environment."
    );
    Ok(())
}

pub(super) fn run_setup(command: &mut Command, operation: &str) -> Result<String> {
    run(command.env("LC_ALL", "C"), operation).map_err(explain_setup_error)
}

pub(super) fn start_container(id: &str) -> Result<()> {
    let start = || {
        run(
            podman().args(["start", id]),
            "Start the rootless Ubuntu container",
        )
        .map(drop)
    };
    let mut result = start();
    for delay in [100, 250, 500] {
        if !result
            .as_ref()
            .is_err_and(|error| scope_collision(error, id))
        {
            break;
        }
        // An immediately reopened guest can race systemd's scope cleanup.
        thread::sleep(Duration::from_millis(delay));
        result = start();
    }
    result
}

fn scope_collision(error: &anyhow::Error, id: &str) -> bool {
    let Some(failure) = error.downcast_ref::<CommandFailure>() else {
        return false;
    };
    if failure.status.code() != Some(125) || !valid_id(id) {
        return false;
    }
    let start = format!("Error: OCI runtime error: unable to start container \"{id}\":");
    let scope = format!("Unit libpod-{id}.scope was already loaded or has a fragment file");
    failure.stderr.lines().any(|line| {
        line.strip_prefix(&start)
            .is_some_and(|diagnostic| diagnostic.contains(&scope))
    })
}

fn explain_setup_error(error: anyhow::Error) -> anyhow::Error {
    let guidance = error.downcast_ref::<CommandFailure>().and_then(|failure| {
        failure
            .stderr
            .lines()
            .chain(failure.stdout.lines())
            .find_map(setup_guidance)
    });
    if let Some(guidance) = guidance {
        error.context(guidance)
    } else {
        error
    }
}

fn setup_guidance(line: &str) -> Option<&'static str> {
    let line = line.trim();
    if line.contains("nomap requires additional UIDs or GIDs") {
        Some(SUBORDINATE_IDS_REQUIRED)
    } else if (line.contains("newuidmap") || line.contains("newgidmap"))
        && (line.contains("cannot set up namespace using")
            || line.contains("command required for rootless mode with multiple IDs")
            || line.starts_with("newuidmap:")
            || line.starts_with("newgidmap:"))
    {
        Some(MAPPING_HELPER_FAILED)
    } else if line.starts_with("cannot clone:")
        && (line.ends_with("Operation not permitted")
            || line.ends_with("Permission denied")
            || line.ends_with("No space left on device"))
    {
        Some(USER_NAMESPACE_FAILED)
    } else {
        None
    }
}

#[derive(Deserialize)]
struct HostInfo {
    security: SecurityInfo,
    #[serde(rename = "idMappings")]
    id_mappings: Option<IdMappings>,
}

#[derive(Deserialize)]
struct SecurityInfo {
    rootless: bool,
}

#[derive(Deserialize)]
struct IdMappings {
    uidmap: Option<Vec<IdRange>>,
    gidmap: Option<Vec<IdRange>>,
}

#[derive(Deserialize)]
struct IdRange {
    container_id: u32,
    host_id: u32,
    size: u32,
}

fn check_new_container_info(info: &str) -> Result<()> {
    let host: HostInfo =
        serde_json::from_str(info).context("Read Podman’s rootless setup report")?;
    ensure!(host.security.rootless, ROOTLESS_REQUIRED);
    let mappings = host
        .id_mappings
        .context("Podman did not report the effective user and group ID mappings.")?;
    let uid = has_subordinate_ids(mappings.uidmap.as_deref().unwrap_or_default())?;
    let gid = has_subordinate_ids(mappings.gidmap.as_deref().unwrap_or_default())?;
    ensure!(uid && gid, SUBORDINATE_IDS_REQUIRED);
    Ok(())
}

fn has_subordinate_ids(ranges: &[IdRange]) -> Result<bool> {
    if ranges.is_empty() {
        return Ok(false);
    }
    ensure!(
        ranges.iter().any(|range| range.container_id == 0)
            && ranges.iter().all(|range| range.size > 0
                && range.container_id.checked_add(range.size - 1).is_some()
                && range.host_id.checked_add(range.size - 1).is_some()),
        "Podman reported invalid user or group ID mappings."
    );
    // Podman's one-ID fallback maps only namespace ID 0 to the invoking account.
    Ok(ranges
        .iter()
        .any(|range| range.container_id > 0 || range.size > 1))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;

    const SELF_ONLY: &str = r#"[{"container_id":0,"host_id":1000,"size":1}]"#;
    const SUBORDINATE: &str = r#"[{"container_id":0,"host_id":1000,"size":1},{"container_id":1,"host_id":100000,"size":65536}]"#;

    fn report(uidmap: &str, gidmap: &str) -> String {
        format!(
            r#"{{"security":{{"rootless":true}},"idMappings":{{"uidmap":{uidmap},"gidmap":{gidmap}}}}}"#
        )
    }

    #[test]
    fn new_container_needs_effective_subordinate_user_and_group_ranges() {
        check_new_container_info(&report(SUBORDINATE, SUBORDINATE)).unwrap();
        for mappings in [
            report(SELF_ONLY, SUBORDINATE),
            report(SUBORDINATE, SELF_ONLY),
            report(SELF_ONLY, SELF_ONLY),
            report("null", SUBORDINATE),
        ] {
            assert_eq!(
                check_new_container_info(&mappings).unwrap_err().to_string(),
                SUBORDINATE_IDS_REQUIRED
            );
        }
    }

    #[test]
    fn rejects_rootful_or_unusable_runtime_reports() {
        assert_eq!(
            check_new_container_info(r#"{"security":{"rootless":false}}"#)
                .unwrap_err()
                .to_string(),
            ROOTLESS_REQUIRED
        );
        assert!(check_new_container_info(r#"{"security":{"rootless":true}}"#).is_err());
        assert!(check_new_container_info("true").is_err());
        for invalid in [
            r#"[{"container_id":1,"host_id":100000,"size":65536}]"#,
            r#"[{"container_id":0,"host_id":1000,"size":0}]"#,
            r#"[{"container_id":0,"host_id":4294967295,"size":2}]"#,
        ] {
            assert_eq!(
                check_new_container_info(&report(SUBORDINATE, invalid))
                    .unwrap_err()
                    .to_string(),
                "Podman reported invalid user or group ID mappings."
            );
        }
    }

    fn failure(stderr: &str) -> anyhow::Error {
        super::CommandFailure {
            operation: "Read Podman state".into(),
            status: ExitStatus::from_raw(125 << 8),
            stdout: String::new(),
            stderr: stderr.into(),
        }
        .into()
    }

    #[test]
    fn retries_only_a_start_collision_for_the_matching_libpod_scope() {
        let id = "a".repeat(64);
        let other = "b".repeat(64);
        let diagnostic = |container: &str, scope: &str| {
            format!(
                "Error: OCI runtime error: unable to start container \"{container}\": runc: unable to start unit: Unit libpod-{scope}.scope was already loaded or has a fragment file."
            )
        };
        assert!(scope_collision(&failure(&diagnostic(&id, &id)), &id));
        assert!(!scope_collision(&failure(&diagnostic(&id, &other)), &id));
        assert!(!scope_collision(&failure(&diagnostic(&other, &id)), &id));
        assert!(!scope_collision(&failure("Permission denied"), &id));
    }

    #[test]
    fn reports_recognized_host_setup_failures_and_keeps_all_diagnostics() {
        for (detail, guidance) in [
            (
                "cannot clone: Operation not permitted",
                USER_NAMESPACE_FAILED,
            ),
            (
                "Error: cannot set up namespace using \"/usr/bin/newuidmap\": exit status 1",
                MAPPING_HELPER_FAILED,
            ),
            (
                "Error: command required for rootless mode with multiple IDs: exec: \"newgidmap\": executable file not found",
                MAPPING_HELPER_FAILED,
            ),
            (
                "Error: nomap requires additional UIDs or GIDs defined in /etc/subuid and /etc/subgid to function correctly",
                SUBORDINATE_IDS_REQUIRED,
            ),
        ] {
            let error = explain_setup_error(failure(detail));
            assert_eq!(error.to_string(), guidance);
            assert_eq!(
                error.downcast_ref::<CommandFailure>().unwrap().stderr,
                detail
            );
        }
        let original = "Error: open /storage/libpod.sqlite: Permission denied";
        let error = explain_setup_error(failure(original));
        assert_eq!(error.to_string(), failure(original).to_string());
        assert_eq!(
            error.downcast_ref::<CommandFailure>().unwrap().stderr,
            original
        );
    }
}
