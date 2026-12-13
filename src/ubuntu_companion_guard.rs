pub(crate) fn options(directory: &str) -> [String; 4] {
    // The transaction adapter validates its private staging directory for APT.
    let guard = format!("{directory}/companion-guard");
    [
        "-o".into(),
        format!("DPkg::Pre-Install-Pkgs::={guard}"),
        "-o".into(),
        format!("DPkg::Tools::Options::{guard}::Version=3"),
    ]
}

// APT supplies the final archive paths before invoking dpkg. A package identity
// alone cannot distinguish different archives published at the same version.
pub(crate) const GUARD: &str = r#"#!/bin/sh
set -eu
export LC_ALL=C
directory=${0%/*}
approved=$directory/approved-companions
fail() {
    printf '%s\n' "Ubuntu’s APT companion guard: $1" >&2
    exit 42
}
if [ "${APT_HOOK_INFO_FD:-0}" != 0 ] || [ ! -f "$approved" ] || [ -L "$approved" ]; then
    fail 'The approved companion archive list could not be read.'
fi
expected_status=
update_environment=
rollback=
for scope in repair-only reinstall-only apt-update-environment apt-rollback; do
    policy="$directory/$scope"
    if [ -e "$policy" ] || [ -L "$policy" ]; then
        if [ -n "$expected_status$update_environment$rollback" ] ||
            [ ! -f "$policy" ] || [ -L "$policy" ]; then
            fail 'The exact archive policy could not be read.'
        fi
        case "$scope" in
            apt-update-environment|apt-rollback) ;;
            *) [ ! -s "$policy" ] || fail 'The exact archive policy could not be read.' ;;
        esac
        case "$scope" in
            repair-only) expected_status=half-installed ;;
            reinstall-only) expected_status=installed ;;
            apt-update-environment) update_environment=$policy ;;
            apt-rollback) rollback=$policy ;;
        esac
    fi
done

archives=$(/usr/bin/awk -v approved="$approved" -v expected_status="$expected_status" -v update_environment="$update_environment" -v rollback="$rollback" '
function fail(message) {
    print "Ubuntu’s APT companion guard: " message > "/dev/stderr"
    failed = 1
    exit 42
}
function package_name(value) { return value ~ /^[a-z0-9][a-z0-9+.-]+$/ }
function architecture(value) { return value ~ /^[a-z0-9]+(-[a-z0-9]+)*$/ }
function version(value) { return value ~ /^[0-9][A-Za-z0-9.+:~-]*$/ }
function package_version(value, arch, multi) {
    return multi ~ /^(same|foreign|allowed|none|no)$/ && ((value == "-" && arch == "-") || (version(value) && architecture(arch)))
}
function sibling_architecture(arch) {
    if (arch == "amd64") return "i386"
    if (arch == "i386") return "amd64"
    if (arch == "arm64") return "armhf"
    if (arch == "armhf") return "arm64"
    return ""
}
function managed_slot(name, arch) {
    return ((arch == native || arch == "all") ? name : name ":" arch) in managed
}
function read_environment_policy() {
    if ((getline native < update_environment) != 1 || native !~ /^(amd64|arm64)$/)
        fail("The environment archive policy has an invalid native architecture.")
    secondary = sibling_architecture(native)
    while ((result = getline entry < update_environment) > 0) {
        field_count = split(entry, fields, ":")
        foreign_slot = (field_count == 2 && fields[2] == secondary)
        if (length(entry) > 4096 || managed_count >= 32768 || !package_name(fields[1]) ||
            (field_count != 1 && !foreign_slot) || entry in managed)
            fail("The environment archive policy has an invalid managed package identity.")
        managed[entry] = 1
        managed_names[fields[1]] = 1
        ++managed_count
    }
    if (result < 0 || managed_count == 0)
        fail("No managed packages could be read for the environment upgrade.")
    close(update_environment)
}
function read_rollback_policy() {
    while ((result = getline entry < rollback) > 0) {
        if (length(entry) > 4096 || rollback_count >= 32768 || split(entry, fields, "\t") != 4 ||
            !package_name(fields[1]) || !architecture(fields[2]) || !version(fields[3]) || !version(fields[4]))
            fail("The approved rollback contains an invalid package identity.")
        key = fields[1] SUBSEP fields[2]
        if (key in rollback_from || !(key in expected_version) ||
            ("v" fields[4]) != ("v" expected_version[key]) || ("v" fields[3]) == ("v" fields[4]))
            fail("The approved rollback does not match one approved archive.")
        rollback_from[key] = fields[3]
        ++rollback_count
    }
    if (result < 0 || rollback_count == 0)
        fail("No approved Ubuntu rollback could be read.")
    close(rollback)
}
BEGIN {
    if (update_environment != "")
        read_environment_policy()
    while ((result = getline entry < approved) > 0) {
        if (length(entry) > 4096 || expected_count >= 32768 || split(entry, fields, "\t") != 4 || !package_name(fields[1]) || !architecture(fields[2]) || !version(fields[3]) || length(fields[4]) != 64 || fields[4] !~ /^[a-f0-9]+$/)
            fail("The approved list contains an invalid companion archive.")
        key = fields[1] SUBSEP fields[2]
        if (key in expected_version)
            fail("The approved list contains a duplicate companion identity.")
        if (update_environment != "") {
            name = fields[1]
            if (!(name in managed_names) ||
                (fields[2] != "all" && fields[2] != native && fields[2] != secondary))
                fail("The approved environment archive does not match a managed package.")
            if (name in environment_version) {
                if (environment_all[name] || fields[2] == "all" ||
                    ("v" environment_version[name]) != ("v" fields[3]))
                    fail("The approved environment archives do not agree on the package architecture or version.")
                environment_requires_same[name] = 1
            }
            environment_version[name] = fields[3]
            environment_all[name] = (fields[2] == "all")
        }
        protected[fields[1]] = 1
        expected_version[key] = fields[3]
        expected_hash[key] = fields[4]
        ++expected_count
    }
    if (result < 0 || (expected_count == 0 && update_environment == ""))
        fail("No approved companion archive could be read.")
    if (expected_status == "installed" && expected_count != 1)
        fail("Reinstall requires one approved archive.")
    close(approved)
    if (rollback != "")
        read_rollback_policy()
}
NR == 1 {
    if ($0 != "VERSION 3")
        fail("The final APT action list used an unsupported protocol.")
    next
}
{
    if (NR > 131072 || length($0) > 16384)
        fail("The final APT action list exceeded its size limit.")
}
!actions {
    if ($0 == "")
        actions = 1
    else if ($0 !~ /^[^=]+=/)
        fail("The final APT action list contains invalid configuration.")
    next
}
{
    if (NF < 9 || !package_name($1) || !package_version($2, $3, $4) || $5 !~ /^[<=>]$/ || !package_version($6, $7, $8))
        fail("The final APT action list contains an invalid package record.")
    if ($9 == "**REMOVE**") {
        if (NF != 9 || $2 == "-" || $5 != ">" || $6 != "-")
            fail("The final APT action list contains an invalid removal.")
        if (expected_status != "")
            fail("APT proposed removing a package during exact archive installation.")
        # The separate removal hook enforces the approved removals, including any old architecture slot.
        if ((update_environment != "" || rollback != "") && ($1 SUBSEP $3) in expected_version)
            fail("APT proposed removing an approved archive identity.")
        if (update_environment == "" && rollback == "" && ($1 in protected))
            fail("APT proposed removing an approved companion package.")
        next
    }
    if (($9 == "**CONFIGURE**" && NF != 9) || ($9 != "**CONFIGURE**" && $9 !~ /^\//))
        fail("The final APT action list contains an unknown action.")
    if (expected_status != "" && ($5 != "=" || ("v" $2) != ("v" $6) || $3 != $7 || $2 == "-"))
        fail("APT proposed installing or changing a package version during exact archive installation.")
    if (expected_status == "installed" && !($1 in protected))
        fail("APT proposed an unrelated package action during reinstall.")
    if (expected_status == "half-installed" && $9 != "**CONFIGURE**" && !($1 in protected))
        fail("APT proposed an unexpected archive during recovery.")
    key = $1 SUBSEP $7
    if (rollback != "" && $9 != "**CONFIGURE**") {
        if (key in rollback_from) {
            if ($5 != ">" || $3 != $7 || ("v" $2) != ("v" rollback_from[key]))
                fail("The installed Ubuntu version changed after rollback approval.")
        } else if ($5 == ">") {
            fail("APT proposed an additional Ubuntu package downgrade.")
        }
    }
    if (update_environment != "" && !(key in expected_version)) {
        if ($9 == "**CONFIGURE**")
            next
        if (managed_slot($1, $7) || managed_slot($1, $3))
            fail("APT proposed an unapproved archive for a managed Ubuntu package.")
        if ($1 in protected) {
            if (environment_all[$1] || ($7 != native && $7 != secondary) || $8 != "same" ||
                ("v" $6) != ("v" environment_version[$1]) ||
                ($2 != "-" && ($3 != $7 || $4 != "same")))
                fail("APT changed an approved environment architecture or version.")
            if (key in seen)
                fail("APT proposed a duplicate environment sibling archive.")
            seen[key] = 1
            environment_requires_same[$1] = 1
        }
        next
    }
    if (!($1 in protected))
        next
    if (!(key in expected_version) || ("v" expected_version[key]) != ("v" $6))
        fail("APT changed an approved companion architecture or version.")
    if ($9 == "**CONFIGURE**")
        next
    if (key in seen)
        fail("APT proposed a duplicate companion archive.")
    if (update_environment != "" && $8 != "same")
        environment_not_same[$1] = 1
    path = $0
    for (field = 1; field <= 8; ++field)
        sub(/^[^ \t]+[ \t]+/, "", path)
    if (path !~ /^\// || path ~ /[[:cntrl:]]/)
        fail("APT returned an invalid companion archive path.")
    print $1 "\t" $7 "\t" expected_version[key] "\t" expected_hash[key] "\t" path
    seen[key] = 1
    ++actual_count
}
END {
    if (failed)
        exit 42
    if (!actions)
        fail("The final APT action list was incomplete.")
    if (actual_count != expected_count)
        fail("APT no longer proposes every approved companion archive.")
    for (name in environment_requires_same)
        if (name in environment_not_same)
            fail("APT proposed environment siblings for a package that is not Multi-Arch: same.")
}
') || exit 42

[ -n "$archives" ] || exit 0
tab=$(printf '\t')
while IFS="$tab" read -r name architecture version expected_hash archive; do
    if [ ! -f "$archive" ] || [ -L "$archive" ]; then
        fail "APT did not supply a regular archive for $name."
    fi
    digest=$(/usr/bin/sha256sum < "$archive") || fail "Could not hash the companion archive for $name."
    if [ "${digest%% *}" != "$expected_hash" ]; then
        fail "The companion archive for $name did not match the authenticated publisher content."
    fi
    identity=$(/usr/bin/dpkg-deb --show --showformat='${Package}\t${Architecture}\t${Version}' "$archive") ||
        fail "Could not read the companion archive identity for $name."
    if [ "$identity" != "$name$tab$architecture$tab$version" ]; then
        fail "The companion archive for $name did not match its approved package identity."
    fi
    if [ -n "$expected_status" ]; then
        selector=$name
        if [ "$architecture" != all ]; then
            selector="$name:$architecture"
        fi
        status=$(/usr/bin/dpkg-query --show --showformat='${db:Status-Status}\t${Architecture}\t${Version}' -- "$selector") ||
            fail "Could not check the recovery status of $name."
        if [ "$status" != "$expected_status$tab$architecture$tab$version" ]; then
            fail "The package state for $name changed during review."
        fi
        for field in Replaces Conflicts Breaks; do
            relation=$(/usr/bin/dpkg-deb --field "$archive" "$field") ||
                fail "Could not check the package relationships for $name."
            [ -n "$relation" ] || continue
            present=$(/usr/bin/dpkg-query --show --showformat='${db:Status-Status}\t${Package}\t${Architecture}\t${Provides}\n') ||
                fail "Could not check the installed package relationships for $name."
            printf '%s\n' "$present" | /usr/bin/awk -F '\t' -v packages="$relation" -v name="$name" -v architecture="$architecture" '
function target(value) {
    sub(/^[[:space:]]+/, "", value)
    sub(/[^a-z0-9+.-].*$/, "", value)
    return value
}
BEGIN {
    count = split(packages, relations, /[,|]/)
    for (i = 1; i <= count; ++i)
        related[target(relations[i])] = 1
}
$1 != "not-installed" && $1 != "config-files" && !($2 == name && $3 == architecture) {
    if ($2 in related)
        exit 1
    if ($4 != "") {
        count = split($4, provides, ",")
        for (i = 1; i <= count; ++i)
            if (target(provides[i]) in related)
                exit 1
    }
}
' || fail "Replaying $name could affect another installed package."
        done
    fi
done <<EOF
$archives
EOF
if [ "$expected_status" = installed ]; then
    umask 077
    set -C
    : > "$directory/reinstall-approved" || fail 'Could not record the approved reinstall.'
elif [ -n "$update_environment" ]; then
    umask 077
    set -C
    : > "$directory/environment-archives-approved" || fail 'Could not record the approved environment upgrade archives.'
elif [ -n "$rollback" ]; then
    umask 077
    set -C
    : > "$directory/rollback-archives-approved" || fail 'Could not record the approved Ubuntu rollback.'
fi
"#;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};

    use anyhow::{Context, Result};
    use sha2::{Digest, Sha256};

    use super::*;

    fn run_guard(directory: &std::path::Path, plan: &str, protocol: &str) -> Result<bool> {
        Ok(guard_error(directory, plan, protocol)?.is_none())
    }

    fn guard_error(
        directory: &std::path::Path,
        plan: &str,
        protocol: &str,
    ) -> Result<Option<String>> {
        for marker in [
            "environment-archives-approved",
            "rollback-archives-approved",
        ] {
            let approval = directory.join(marker);
            if approval.exists() {
                fs::remove_file(approval)?;
            }
        }
        let script = directory.join("companion-guard");
        // Production uses Ubuntu dpkg-deb. The host Rust suite has no dependency
        // on Debian tools, so fixtures supply the archive and dpkg database fields.
        let stubs = r#"
read_fixture_archive() {
    case "$1" in
        --show) /usr/bin/cat -- "$3" ;;
        --field)
            field="$FIXTURE_DIRECTORY/dpkg-field.$3"
            if [ -f "$field" ]; then
                /usr/bin/cat -- "$field"
            fi
            ;;
        *) return 1 ;;
    esac
}
read_fixture_packages() {
    case "$#" in
        2) /usr/bin/cat -- "$FIXTURE_DIRECTORY/dpkg-package-list" ;;
        4) /usr/bin/cat -- "$FIXTURE_DIRECTORY/dpkg-status.$4" ;;
        *) return 1 ;;
    esac
}
"#;
        fs::write(
            &script,
            GUARD
                .replace("/usr/bin/dpkg-deb", "read_fixture_archive")
                .replace("/usr/bin/dpkg-query", "read_fixture_packages")
                .replacen("archives=$(", &format!("{stubs}\narchives=$("), 1),
        )?;
        fs::write(directory.join("approved-companions"), plan)?;
        let mut child = Command::new("/bin/sh")
            .arg(script)
            .env_remove("APT_HOOK_INFO_FD")
            .env("FIXTURE_DIRECTORY", directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut input = child
            .stdin
            .take()
            .context("Open APT companion guard input")?;
        let _ = input.write_all(protocol.as_bytes());
        drop(input);
        let result = child.wait_with_output()?;
        if result.status.success() {
            return Ok(None);
        }
        let error = String::from_utf8(result.stderr)?;
        assert_eq!(result.status.code(), Some(42), "{error}");
        Ok(Some(error))
    }

    #[test]
    fn requires_exact_companion_archives_before_dpkg() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let first = scope.path().join("companion all.deb");
        let second = scope.path().join("companion-amd64.deb");
        let identity_all = "shared-data\tall\t1:2.0~rc1-1";
        let identity_native = "shared-native\tamd64\t3.0-1";
        fs::write(&first, identity_all)?;
        fs::write(&second, identity_native)?;
        let hash_all = format!("{:x}", Sha256::digest(identity_all));
        let hash_native = format!("{:x}", Sha256::digest(identity_native));
        let plan = format!("{identity_all}\t{hash_all}\n{identity_native}\t{hash_native}\n");
        let header = "VERSION 3\nAPT::Get::Purge=false\nQuiet=1\n\n";
        let install_all = format!(
            "shared-data - - none < 1:2.0~rc1-1 all none {}\n",
            first.display()
        );
        let install_native = format!(
            "shared-native 2.0-1 amd64 same < 3.0-1 amd64 same {}\n",
            second.display()
        );
        let configure = "shared-data - - none < 1:2.0~rc1-1 all none **CONFIGURE**\n";
        let unrelated = "guest-lib - - none < 3.0-1 amd64 none /var/cache/apt/archives/guest-lib.deb\n\
                         guest-legacy 2.0-1 all none > - - none **REMOVE**\n";
        let protocol = format!("{header}{unrelated}{install_all}{install_native}{configure}");
        assert!(run_guard(scope.path(), &plan, &protocol)?);

        for invalid in [
            protocol.replace("VERSION 3", "VERSION 2"),
            protocol.replace("Quiet=1\n\n", "Quiet=1\n"),
            protocol.replace("< 1:2.0~rc1-1 all", "< 2.0-1 all"),
            protocol.replace("< 1:2.0~rc1-1 all", "< 1:2.0~rc1-1 amd64"),
            format!("{protocol}{install_all}"),
            format!("{header}{install_native}{configure}"),
            format!("{protocol}shared-data 1:2.0~rc1-1 all none > - - none **REMOVE**\n"),
        ] {
            assert!(!run_guard(scope.path(), &plan, &invalid)?, "{invalid}");
        }
        assert!(!run_guard(
            scope.path(),
            &format!("{plan}{plan}"),
            &protocol
        )?);

        fs::write(&first, identity_all.replace("all", "arm64"))?;
        assert!(!run_guard(scope.path(), &plan, &protocol)?);
        let wrong_identity_hash = format!("{:x}", Sha256::digest(fs::read(&first)?));
        let wrong_identity = plan.replace(&hash_all, &wrong_identity_hash);
        assert!(!run_guard(scope.path(), &wrong_identity, &protocol)?);
        Ok(())
    }

    #[test]
    fn rollback_requires_exact_versions_and_bytes_before_dpkg() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let arch_all = directory.join("application-data.deb");
        let identity = "application-data\tall\t1:2.0~rc1-1";
        fs::write(&arch_all, identity)?;
        let hash = format!("{:x}", Sha256::digest(identity));
        let archives = format!("{identity}\t{hash}\n");
        let policy = "application-data\tall\t1:2.0-1\t1:2.0~rc1-1\n";
        fs::write(directory.join("apt-rollback"), policy)?;
        let header = "VERSION 3\nAPT::Get::allow-downgrades=true\n\n";
        let rollback = format!(
            "application-data 1:2.0-1 all none > 1:2.0~rc1-1 all none {}\n",
            arch_all.display()
        );
        let configure = "application-data 1:2.0-1 all none > 1:2.0~rc1-1 all none **CONFIGURE**\n";
        let normal = "\
            desktop-runtime 1.0 amd64 none < 2.0 amd64 none /var/cache/apt/runtime.deb\n\
            obsolete-runtime 1.0 amd64 none > - - none **REMOVE**\n";
        let valid = format!("{header}{rollback}{configure}{normal}{configure}");
        let marker = directory.join("rollback-archives-approved");
        assert!(run_guard(directory, &archives, &valid)?);
        assert!(marker.is_file());

        for invalid in [
            valid.replace("1:2.0-1 all none >", "1:2.0-2 all none >"),
            valid.replace("1:2.0-1 all none >", "1:2.0-1 amd64 none >"),
            valid.replace("> 1:2.0~rc1-1 all", "> 1:2.0~rc1-1 amd64"),
            valid.replace("> 1:2.0~rc1-1 all", "< 1:2.0~rc1-1 all"),
            format!("{header}{configure}{normal}"),
            format!("{valid}{rollback}"),
            format!("{valid}extra-lib 2.0 amd64 none > 1.0 amd64 none /var/cache/apt/extra.deb\n"),
            format!("{valid}application-data 1:2.0-1 all none > - - none **REMOVE**\n"),
        ] {
            assert!(!run_guard(directory, &archives, &invalid)?, "{invalid}");
            assert!(!marker.exists());
        }
        assert!(!run_guard(
            directory,
            &archives.replace(&hash, &"0".repeat(64)),
            &valid
        )?);
        assert!(!marker.exists());
        fs::write(directory.join("apt-rollback"), format!("{policy}{policy}"))?;
        assert!(!run_guard(directory, &archives, &valid)?);
        assert!(!marker.exists());
        Ok(())
    }

    #[test]
    fn rollback_guard_requires_separate_approval_for_each_multiarch_sibling() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let mut archives = String::new();
        let mut protocol = String::from("VERSION 3\nAPT::Get::allow-downgrades=true\n\n");
        for architecture in ["amd64", "i386"] {
            let archive = directory.join(format!("shared-lib-{architecture}.deb"));
            let identity = format!("shared-lib\t{architecture}\t1.0-1");
            fs::write(&archive, &identity)?;
            archives.push_str(&format!("{identity}\t{:x}\n", Sha256::digest(&identity)));
            protocol.push_str(&format!(
                "shared-lib 2.0-1 {architecture} same > 1.0-1 {architecture} same {}\n",
                archive.display()
            ));
        }
        let policy = directory.join("apt-rollback");
        let native = "shared-lib\tamd64\t2.0-1\t1.0-1\n";
        let foreign = "shared-lib\ti386\t2.0-1\t1.0-1\n";
        fs::write(&policy, native)?;
        assert!(!run_guard(directory, &archives, &protocol)?);
        fs::write(&policy, format!("{native}{foreign}"))?;
        assert!(run_guard(directory, &archives, &protocol)?);
        assert!(!run_guard(
            directory,
            &archives,
            &protocol.lines().take(4).collect::<Vec<_>>().join("\n")
        )?);
        Ok(())
    }

    #[test]
    fn apt_app_update_keeps_the_exact_target_and_permits_multiarch_siblings() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let archive = directory.join("target.deb");
        let identity = "shared-app\tamd64\t2.0-1";
        fs::write(&archive, identity)?;
        let hash = format!("{:x}", Sha256::digest(identity));
        let plan = format!("{identity}\t{hash}\n");
        let header = "VERSION 3\nAPT::Get::Purge=false\n\n";
        let target = format!(
            "shared-app 1.0-1 amd64 same < 2.0-1 amd64 same {}\n",
            archive.display()
        );
        let sibling = "shared-app 1.0-1 i386 same < 2.0-1 i386 same /var/cache/apt/archives/sibling.deb\n\
            shared-app 1.0-1 i386 same < 2.0-1 i386 same **CONFIGURE**\n";
        let remove_sibling = "shared-app 1.0-1 i386 same > - - none **REMOVE**\n";
        let remove_target = "shared-app 1.0-1 amd64 same > - - none **REMOVE**\n";
        let together = format!("{header}{sibling}{target}");
        assert!(!run_guard(directory, &plan, &together)?);

        fs::write(
            directory.join("apt-update-environment"),
            "amd64\nshared-app\n",
        )?;
        assert!(run_guard(directory, &plan, &together)?);
        assert!(run_guard(
            directory,
            &plan,
            &format!("{header}{remove_sibling}{target}")
        )?);
        for invalid in [
            format!("{header}{sibling}"),
            format!("{header}{remove_target}{target}"),
            together.replace("< 2.0-1 amd64", "< 3.0-1 amd64"),
            together.replace("< 2.0-1 i386", "< 3.0-1 i386"),
            together.replace("2.0-1 amd64 same", "2.0-1 amd64 none"),
            together.replace("2.0-1 i386 same", "2.0-1 i386 none"),
            format!("{together}{target}"),
        ] {
            assert!(!run_guard(directory, &plan, &invalid)?, "{invalid}");
        }
        fs::write(&archive, "shared-app\ti386\t2.0-1")?;
        assert!(!run_guard(directory, &plan, &together)?);
        fs::write(&archive, identity)?;
        fs::write(directory.join("reinstall-only"), "")?;
        assert!(!run_guard(directory, &plan, &together)?);
        Ok(())
    }

    #[test]
    fn apt_environment_upgrade_requires_every_managed_archive() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let policy = directory.join("apt-update-environment");
        let approval = directory.join("environment-archives-approved");
        let managed = "amd64\nfirst-app\nsecond-app\nunchanged-app\n";
        fs::write(&policy, managed)?;
        let first = directory.join("first.deb");
        let foreign = directory.join("first-i386.deb");
        let second = directory.join("second.deb");
        let first_identity = "first-app\tamd64\t2.0-1";
        let foreign_identity = "first-app\ti386\t2.0-1";
        let second_identity = "second-app\tall\t4.0-1";
        fs::write(&first, first_identity)?;
        fs::write(&foreign, foreign_identity)?;
        fs::write(&second, second_identity)?;
        let first_hash = format!("{:x}", Sha256::digest(first_identity));
        let foreign_hash = format!("{:x}", Sha256::digest(foreign_identity));
        let second_hash = format!("{:x}", Sha256::digest(second_identity));
        let plan = format!("{first_identity}\t{first_hash}\n{second_identity}\t{second_hash}\n");
        let header = "VERSION 3\n\n";
        let first_install = format!(
            "first-app 1.0-1 amd64 same < 2.0-1 amd64 same {}\n",
            first.display()
        );
        let sibling = format!(
            "first-app 1.0-1 i386 same < 2.0-1 i386 same {}\n",
            foreign.display()
        );
        let second_install = format!(
            "second-app 3.0-1 amd64 none < 4.0-1 all none {}\n",
            second.display()
        );
        let ordinary = "guest-lib 5.0-1 amd64 none < 6.0-1 amd64 none /var/cache/apt/archives/guest-lib.deb\n\
                        unchanged-app 1.0-1 all none = 1.0-1 all none **CONFIGURE**\n";
        let protocol = format!("{header}{ordinary}{sibling}{first_install}{second_install}");
        assert!(run_guard(directory, &plan, &protocol)?);
        assert!(approval.is_file());

        let remove_old_slot = "second-app 3.0-1 amd64 none > - - none **REMOVE**\n";
        assert!(run_guard(
            directory,
            &plan,
            &format!("{protocol}{remove_old_slot}")
        )?);
        let remove_retained_slot = "first-app 1.0-1 amd64 same > - - none **REMOVE**\n";
        let changed_managed = "unchanged-app 1.0-1 all none < 2.0-1 all none /tmp/unapproved.deb\n";
        for invalid in [
            protocol.replace(&second_install, ""),
            protocol.replace("< 4.0-1 all none", "< 4.0-1 amd64 none"),
            protocol.replace("< 2.0-1 i386 same", "< 3.0-1 i386 same"),
            protocol.replace("< 2.0-1 amd64 same", "< 2.0-1 amd64 none"),
            format!("{protocol}{sibling}"),
            format!("{protocol}{second_install}"),
            format!("{protocol}{remove_retained_slot}"),
            format!("{protocol}{changed_managed}"),
        ] {
            assert!(!run_guard(directory, &plan, &invalid)?, "{invalid}");
            assert!(!approval.exists());
        }

        let wrong_hash = plan.replace(&second_hash, &"0".repeat(64));
        assert!(!run_guard(directory, &wrong_hash, &protocol)?);
        assert!(!approval.exists());
        fs::write(&policy, format!("{managed}first-app:i386\n"))?;
        assert!(!run_guard(directory, &plan, &protocol)?);
        let both_architectures = format!("{plan}{foreign_identity}\t{foreign_hash}\n");
        assert!(run_guard(directory, &both_architectures, &protocol)?);
        let disagreeing_versions = both_architectures.replace("i386\t2.0-1", "i386\t3.0-1");
        assert!(!run_guard(directory, &disagreeing_versions, &protocol)?);
        Ok(())
    }

    #[test]
    fn apt_environment_upgrade_protects_managed_slots_with_no_selected_archives() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let policy = directory.join("apt-update-environment");
        let approval = directory.join("environment-archives-approved");
        fs::write(&policy, "amd64\nnative-app\nforeign-app:i386\n")?;
        let protocol = "VERSION 3\n\n\
            unrelated-lib 1.0-1 amd64 none < 2.0-1 amd64 none /tmp/unrelated.deb\n\
            foreign-app 3.0-1 i386 same = 3.0-1 i386 same **CONFIGURE**\n";
        assert!(run_guard(directory, "", protocol)?);
        assert!(!approval.exists());
        for action in [
            "native-app 1.0-1 all none < 2.0-1 amd64 none /tmp/unapproved.deb\n",
            "native-app 1.0-1 all none < 2.0-1 i386 none /tmp/unapproved.deb\n",
            "foreign-app 3.0-1 i386 same < 4.0-1 i386 same /tmp/unapproved.deb\n",
            "foreign-app 3.0-1 i386 none < 4.0-1 all none /tmp/unapproved.deb\n",
        ] {
            assert!(!run_guard(directory, "", &format!("{protocol}{action}"))?);
        }
        fs::write(&policy, "arm64\nforeign-app:i386\n")?;
        assert!(!run_guard(directory, "", protocol)?);
        fs::write(&policy, "arm64\narm-app\nforeign-app:armhf\n")?;
        assert!(run_guard(directory, "", protocol)?);
        let arm_app = "arm-app 2.0-1 all none < 3.0-1 arm64 none /tmp/unapproved.deb\n";
        assert!(!run_guard(directory, "", &format!("{protocol}{arm_app}"))?);
        let armhf_app = "foreign-app 2.0-1 armhf same < 3.0-1 armhf same /tmp/unapproved.deb\n";
        assert!(!run_guard(
            directory,
            "",
            &format!("{protocol}{armhf_app}")
        )?);
        fs::write(directory.join("reinstall-only"), "")?;
        assert!(!run_guard(directory, "", protocol)?);
        Ok(())
    }

    #[test]
    fn exact_armhf_archive_allows_only_its_arm64_sibling() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let archive = directory.join("runtime-armhf.deb");
        let identity = "shared-runtime\tarmhf\t2.0-1";
        fs::write(&archive, identity)?;
        let hash = format!("{:x}", Sha256::digest(identity));
        let plan = format!("{identity}\t{hash}\n");
        let target = format!(
            "shared-runtime 1.0-1 armhf same < 2.0-1 armhf same {}\n",
            archive.display()
        );
        let sibling = "shared-runtime 1.0-1 arm64 same < 2.0-1 arm64 same /tmp/runtime-arm64.deb\n";
        let protocol = format!("VERSION 3\n\n{target}{sibling}");
        let crossed = protocol.replace("arm64 same", "i386 same");
        let marker = directory.join("apt-update-environment");
        fs::write(&marker, "arm64\nshared-runtime:armhf\n")?;
        assert!(run_guard(directory, &plan, &protocol)?);
        assert!(!run_guard(directory, &plan, &crossed)?);
        fs::write(&marker, "arm64\nshared-runtime:armhf\nshared-runtime\n")?;
        assert!(!run_guard(directory, &plan, &protocol)?);
        Ok(())
    }

    #[test]
    fn recovery_requires_only_exact_archives_for_half_installed_packages() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let archive = directory.join("recovery app.deb");
        let identity = "recovery-app\tall\t1:2.0-1";
        let hash = format!("{:x}", Sha256::digest(identity));
        let plan = format!("{identity}\t{hash}\n");
        let protocol = format!(
            "VERSION 3\nAPT::Get::Purge=false\n\n\
             recovery-app 1:2.0-1 all none = 1:2.0-1 all none {}\n\
             recovery-app 1:2.0-1 all none = 1:2.0-1 all none **CONFIGURE**\n",
            archive.display()
        );
        let state = directory.join("dpkg-status.recovery-app");
        fs::write(directory.join("repair-only"), "")?;
        fs::write(&archive, identity)?;
        fs::write(&state, "half-installed\tall\t1:2.0-1")?;
        assert!(run_guard(directory, &plan, &protocol)?);

        let wrong_hash = plan.replace(&hash, &"0".repeat(64));
        let error =
            guard_error(directory, &wrong_hash, &protocol)?.context("Accepted wrong SHA-256")?;
        assert!(
            error.contains("did not match the authenticated publisher content"),
            "{error}"
        );

        for (action, expected_error) in [
            (
                "other-package 4.0-1 amd64 none = 4.0-1 amd64 none /tmp/other.deb\n",
                "unexpected archive",
            ),
            (
                "other-package 4.0-1 amd64 none > - - none **REMOVE**\n",
                "removing a package",
            ),
            (
                "other-package 4.0-1 amd64 none < 5.0-1 amd64 none **CONFIGURE**\n",
                "changing a package version",
            ),
        ] {
            let error = guard_error(directory, &plan, &format!("{protocol}{action}"))?
                .context("Accepted an unexpected APT action")?;
            assert!(error.contains(expected_error), "{error}");
        }
        let changed_version = protocol.replace("= 1:2.0-1 all", "< 1:2.0-2 all");
        assert!(!run_guard(directory, &plan, &changed_version)?);

        for changed_state in [
            "installed\tall\t1:2.0-1",
            "half-installed\tall\t1:2.0-2",
            "half-installed\tamd64\t1:2.0-1",
        ] {
            fs::write(&state, changed_state)?;
            let error =
                guard_error(directory, &plan, &protocol)?.context("Accepted dpkg state drift")?;
            assert!(error.contains("changed during review"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn reinstall_approves_one_configured_identity_and_marks_success() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let archive = directory.join("reinstall.deb");
        let identity = "reinstall-app\tall\t1.0-1";
        let hash = format!("{:x}", Sha256::digest(identity));
        let plan = format!("{identity}\t{hash}\n");
        let protocol = format!(
            "VERSION 3\n\n\
             reinstall-app 1.0-1 all none = 1.0-1 all none {}\n\
             reinstall-app 1.0-1 all none = 1.0-1 all none **CONFIGURE**\n",
            archive.display()
        );
        let state = directory.join("dpkg-status.reinstall-app");
        let approved = directory.join("reinstall-approved");
        fs::write(directory.join("reinstall-only"), "")?;
        fs::write(archive, identity)?;

        fs::write(&state, "half-installed\tall\t1.0-1")?;
        assert!(!run_guard(directory, &plan, &protocol)?);
        assert!(!approved.exists());
        fs::write(&state, "installed\tall\t1.0-1")?;

        let extra_action =
            format!("{protocol}other-package 2.0-1 all none = 2.0-1 all none **CONFIGURE**\n");
        assert!(!run_guard(directory, &plan, &extra_action)?);
        assert!(!run_guard(
            directory,
            &plan.replace(&hash, &"0".repeat(64)),
            &protocol
        )?);
        assert!(!approved.exists());

        assert!(run_guard(directory, &plan, &protocol)?);
        assert!(approved.is_file());
        Ok(())
    }

    #[test]
    fn recovery_checks_replacements_against_present_packages_and_providers() -> Result<()> {
        let scope = tempfile::tempdir()?;
        let directory = scope.path();
        let archive = directory.join("recovery-native.deb");
        let identity = "recovery-native\tamd64\t2.0-1";
        let hash = format!("{:x}", Sha256::digest(identity));
        let plan = format!("{identity}\t{hash}\n");
        let protocol = format!(
            "VERSION 3\nAPT::Get::Purge=false\n\n\
             recovery-native 2.0-1 amd64 none = 2.0-1 amd64 none {}\n",
            archive.display()
        );
        fs::write(directory.join("repair-only"), "")?;
        fs::write(archive, identity)?;
        fs::write(
            directory.join("dpkg-status.recovery-native:amd64"),
            "half-installed\tamd64\t2.0-1",
        )?;
        fs::write(
            directory.join("dpkg-field.Replaces"),
            "recovery-native, old-support:any (<< 2.0-1), virtual-support",
        )?;
        let inventory = directory.join("dpkg-package-list");
        let safe_inventory = "half-installed\trecovery-native\tamd64\t\n\
                              config-files\told-support\ti386\t\n\
                              installed\tunrelated\tall\tunrelated-virtual\n";
        fs::write(&inventory, safe_inventory)?;
        assert!(run_guard(directory, &plan, &protocol)?);
        for present in [
            "installed\told-support\ti386\t\n",
            "unpacked\tother-provider\tall\tother-virtual, virtual-support (= 1.0)\n",
        ] {
            fs::write(&inventory, format!("{safe_inventory}{present}"))?;
            let error = guard_error(directory, &plan, &protocol)?
                .context("Accepted a replacement affecting a present package")?;
            assert!(
                error.contains("could affect another installed package"),
                "{error}"
            );
        }
        Ok(())
    }
}
