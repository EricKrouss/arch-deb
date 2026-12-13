use std::collections::BTreeMap;
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};

use super::open_uri::PORTAL_OPEN_URI;
use super::{
    Architecture, Guest, Package, Release, State, private_guest_directory, ubuntu_publisher,
};
use crate::publisher_feed;
use crate::ubuntu_browser::CODE_UPDATE_URI;
use crate::vscode_payload::{LINUX_DOWNLOAD, linux_download_redirect};

const SOURCE: &str = "/etc/apt/sources.list.d/vscode.sources";
const KEYRING: &str = "/usr/share/keyrings/microsoft.gpg";
const RUNTIME_PREFIX: &str = "/var/lib/arch-deb-code.";
const ARCH_DESKTOP_PREFIX: &str = "/var/lib/arch-deb-code-arch.";
const ARCH_UPDATE_URI: &str = "arch-deb-update://ubuntu-code/";
pub(super) const MAIN_BUNDLE: &str = "/usr/share/code/resources/app/out/mainImpl.js";
const LAUNCHERS: &[&str] = &[
    "com.microsoft.VSCode.desktop",
    "com.microsoft.VSCode.UrlHandler.desktop",
    "code.desktop",
    "code-url-handler.desktop",
];

pub(super) fn verified_installation(state: &State, package: &Package) -> Result<Option<String>> {
    if package.name != "code" || package.architecture != Architecture::native()?.as_str() {
        return Ok(None);
    }
    let source = publisher_feed::builtin("code").context("Find Microsoft’s pinned Code feed")?;
    ubuntu_publisher::verified_source_digest(state.directory(), package, &source)
}

pub(crate) fn arch_update_uri(release: Release) -> String {
    format!("{ARCH_UPDATE_URI}{}", release.as_str())
}

pub(crate) fn arch_update_release(uri: &str) -> Option<Release> {
    uri.strip_prefix(ARCH_UPDATE_URI)?.parse().ok()
}

fn arch_download_redirect(release: Release) -> String {
    let arguments = serde_json::json!(["-I", "-c", PORTAL_OPEN_URI, arch_update_uri(release)]);
    format!(
        "async doDownloadUpdate(e){{try{{const {{execFile:t}}=await import(\"node:child_process\");await new Promise((r,s)=>t(\"/usr/bin/python3\",{arguments},(n)=>n?s(n):r()));}}catch(t){{console.error(t);return;}}this.setState("
    )
}

#[cfg(test)]
mod arch_desktop_tests {
    use super::*;

    #[test]
    fn arch_code_update_accepts_only_exact_supported_release_links() {
        for release in [Release::Jammy, Release::Noble, Release::Resolute] {
            assert_eq!(
                arch_update_release(&arch_update_uri(release)),
                Some(release)
            );
        }
        for invalid in [
            CODE_UPDATE_URI,
            crate::vscode::UPDATE_URI,
            "arch-deb-update://ubuntu-code/24.04?version=1",
            "arch-deb-update://ubuntu-code/24.04/",
            "arch-deb-update://ubuntu-code/noble",
            "arch-deb-update://ubuntu-code/20.04",
        ] {
            assert!(arch_update_release(invalid).is_none(), "accepted {invalid}");
        }
    }
}

// Private Ubuntu sessions launch a hard-linked copy of the stock payload.
// Arch desktop sessions bind just the adapted bundle over the stock path.
const PREPARE_RUNTIME: &str = r#"
version=$1 architecture=$2 pattern=$3 redirect=$4 prefix=$5 mode=$6
shift 6
package=code:$architecture
bundle=/usr/share/code/resources/app/out/mainImpl.js
stock_identity() {
    [ "$(/usr/bin/dpkg-query --show --showformat '${db:Status-Status} ${Version} ${Architecture}' -- "$package")" = "installed $version $architecture" ]
}
stock_identity || exit 0
checksums=$(/usr/bin/dpkg-query --control-show "$package" md5sums) || exit 0
stock_file() {
    path=$1
    [ -f "$path" ] && [ ! -L "$path" ] &&
        [ "$(/usr/bin/realpath -e -- "$path")" = "$path" ] &&
        [ "$(/usr/bin/stat -c '%u:%g' -- "$path")" = 0:0 ] || return 1
    expected=$(printf '%s\n' "$checksums" |
        /usr/bin/awk -v path="${path#/}" '$2 == path { if (found++) exit 1; print $1 } END { if (!found) exit 1 }') || return 1
    actual=$(/usr/bin/md5sum -- "$path") || return 1
    [ "${actual%% *}" = "$expected" ]
}
stock_file "$bundle" && stock_file /usr/share/code/code || exit 0
[ "$(/usr/bin/stat -c %s -- "$bundle")" -le 33554432 ] || exit 0
runtime=$(/usr/bin/mktemp -d "${prefix}XXXXXXXX")
trap '/usr/bin/rm -rf -- "$runtime"' EXIT
: >"$runtime/.arch-deb-code-runtime"
/usr/bin/perl -e '
    my ($file, $needle, $replacement) = @ARGV;
    open my $input, "<:raw", $file or die $!;
    local $/;
    my $data = <$input>;
    my $at = index($data, $needle);
    exit 2 if $at < 0 || index($data, $needle, $at + length($needle)) >= 0;
    substr($data, $at, length($needle), $replacement);
    print $data or die $!;
' "$bundle" "$pattern" "$redirect" >"$runtime/mainImpl.js" || exit 0
/usr/bin/chmod 0644 -- "$runtime/mainImpl.js"
if [ "$mode" = bundle ]; then
    stock_identity && stock_file "$bundle" || exit 0
    /usr/bin/chmod 0755 -- "$runtime"
    printf '%s\n' "$runtime"
    trap - EXIT
    exit 0
fi
/usr/bin/cp -al -- /usr/share/code "$runtime/code"
/usr/bin/mv -fT -- "$runtime/mainImpl.js" "$runtime/code/${bundle#/usr/share/code/}"

/usr/bin/mkdir -- "$runtime/applications"
entries=
for file do
    source=/usr/share/applications/$file
    stock_file "$source" || continue
    /usr/bin/awk -v executable="$runtime/code/code" '
        /^DBusActivatable=true$/ { invalid = 1 }
        /^Exec=\/usr\/share\/code\/code([[:blank:]]|$)/ {
            sub(/^Exec=\/usr\/share\/code\/code/, "Exec=" executable)
            updated = 1
        }
        { print }
        END { if (invalid || !updated) exit 1 }
    ' "$source" >"$runtime/applications/$file" || {
        /usr/bin/rm -f -- "$runtime/applications/$file"
        continue
    }
    entries="$entries $file"
done
[ -n "$entries" ] && stock_identity && stock_file "$bundle" || exit 0
/usr/bin/chmod 0755 -- "$runtime"
printf '%s%s\n' "$runtime" "$entries"
trap - EXIT
"#;

// The display lock prevents old and new installer sessions from sharing a
// workspace. Reclaim any marked views left by an interrupted installer once
// its replacement display has started.
const REAP_RUNTIMES: &str = r#"
for directory in "$1"????????; do
    token=${directory#"$1"}
    case "$token" in *[!A-Za-z0-9]*) continue ;; esac
    [ -d "$directory" ] && [ ! -L "$directory" ] &&
        [ "$(/usr/bin/stat -c '%u:%g' -- "$directory")" = 0:0 ] &&
        [ -f "$directory/.arch-deb-code-runtime" ] &&
        [ ! -L "$directory/.arch-deb-code-runtime" ] || continue
    /usr/bin/rm -rf --one-file-system -- "$directory"
done
"#;

fn reap_runtimes(guest: &Guest) {
    let _ = guest.exec(&[
        "/bin/sh",
        "-c",
        REAP_RUNTIMES,
        "arch-deb-reap-code-runtimes",
        RUNTIME_PREFIX,
    ]);
}

struct Runtime {
    directory: String,
    launchers: Vec<String>,
}

#[derive(Default)]
pub(super) struct RuntimeViews {
    prepared: Mutex<BTreeMap<String, Option<Runtime>>>,
}

impl RuntimeViews {
    pub(super) fn launcher(
        &self,
        guest: &Guest,
        state: &State,
        package: &Package,
        entry: &str,
    ) -> Result<Option<String>> {
        let Some(file) = entry
            .strip_prefix(super::DESKTOP_ENTRY_DIRECTORY)
            .filter(|file| LAUNCHERS.contains(file))
        else {
            return Ok(None);
        };
        let Some(digest) = verified_installation(state, package)? else {
            return Ok(None);
        };
        let mut prepared = self
            .prepared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if prepared.is_empty() {
            reap_runtimes(guest);
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = prepared.entry(digest.clone()) {
            slot.insert(prepare_runtime(guest, package)?);
        }
        Ok(prepared[&digest].as_ref().and_then(|runtime| {
            runtime
                .launchers
                .iter()
                .any(|candidate| candidate == file)
                .then(|| format!("{}/applications/{file}", runtime.directory))
        }))
    }

    pub(super) fn clean(&self, guest: &Guest) {
        let mut prepared = self
            .prepared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for runtime in std::mem::take(&mut *prepared).into_values().flatten() {
            let _ = guest.exec(&[
                "/usr/bin/rm",
                "-rf",
                "--one-file-system",
                "--",
                &runtime.directory,
            ]);
        }
    }
}

fn prepare_runtime(guest: &Guest, package: &Package) -> Result<Option<Runtime>> {
    let redirect = linux_download_redirect(CODE_UPDATE_URI);
    let mut command = vec![
        "/bin/sh",
        "-ec",
        PREPARE_RUNTIME,
        "arch-deb-code-runtime",
        &package.version,
        &package.architecture,
        LINUX_DOWNLOAD,
        &redirect,
        RUNTIME_PREFIX,
        "launcher",
    ];
    command.extend(LAUNCHERS);
    let output = guest.exec(&command)?;
    let mut fields = output.split_ascii_whitespace();
    let Some(directory) = fields.next() else {
        return Ok(None);
    };
    ensure!(
        private_guest_directory(directory, RUNTIME_PREFIX),
        "Invalid Ubuntu Code launcher directory."
    );
    let launchers = fields.map(str::to_owned).collect::<Vec<_>>();
    ensure!(
        !launchers.is_empty()
            && launchers
                .iter()
                .all(|file| LAUNCHERS.contains(&file.as_str())),
        "Invalid Ubuntu Code launcher entries."
    );
    Ok(Some(Runtime {
        directory: directory.to_owned(),
        launchers,
    }))
}

pub(super) struct ArchDesktopBundle<'a> {
    guest: &'a Guest,
    directory: String,
}

impl ArchDesktopBundle<'_> {
    pub(super) fn path(&self) -> String {
        format!("{}/mainImpl.js", self.directory)
    }
}

impl Drop for ArchDesktopBundle<'_> {
    fn drop(&mut self) {
        let _ = self.guest.exec(&[
            "/usr/bin/rm",
            "-rf",
            "--one-file-system",
            "--",
            &self.directory,
        ]);
    }
}

pub(super) fn prepare_arch_desktop_bundle<'a>(
    guest: &'a Guest,
    state: &State,
    package: &Package,
    entry: &str,
) -> Result<Option<ArchDesktopBundle<'a>>> {
    if !entry
        .strip_prefix(super::DESKTOP_ENTRY_DIRECTORY)
        .is_some_and(|file| LAUNCHERS.contains(&file))
        || verified_installation(state, package)?.is_none()
    {
        return Ok(None);
    }
    let _ = guest.exec(&[
        "/bin/sh",
        "-c",
        REAP_RUNTIMES,
        "arch-deb-reap-code-arch-bundles",
        ARCH_DESKTOP_PREFIX,
    ]);
    let redirect = arch_download_redirect(package.release);
    let output = guest.exec(&[
        "/bin/sh",
        "-ec",
        PREPARE_RUNTIME,
        "arch-deb-code-arch-bundle",
        &package.version,
        &package.architecture,
        LINUX_DOWNLOAD,
        &redirect,
        ARCH_DESKTOP_PREFIX,
        "bundle",
    ])?;
    let directory = output.trim();
    if directory.is_empty() {
        return Ok(None);
    }
    ensure!(
        private_guest_directory(directory, ARCH_DESKTOP_PREFIX),
        "Invalid Ubuntu Code bundle directory."
    );
    Ok(Some(ArchDesktopBundle {
        guest,
        directory: directory.to_owned(),
    }))
}

// The Code maintainer script writes this source before invoking an undeclared
// gpg command. A minimal Ubuntu environment can be left with an empty keyring.
// Preserve the existing source, including any edits, and repair only the stock
// source with an empty keyring. Check again immediately before publishing.
const REPAIR: &str = r#"
source=$1
keyring=$2
is_broken() {
    [ -f "$source" ] && [ ! -L "$source" ] &&
        [ "$(/usr/bin/stat -c '%u:%g:%a' -- "$source")" = '0:0:644' ] &&
        [ -f "$keyring" ] && [ ! -L "$keyring" ] &&
        [ "$(/usr/bin/stat -c '%u:%g:%a:%s' -- "$keyring")" = '0:0:644:0' ] || return 1
    package=$(/usr/bin/dpkg-query --show --showformat '${db:Status-Status} ${Architecture}' -- code 2>/dev/null) || return 1
    case "${package%% *}" in
        installed|unpacked|half-configured|triggers-awaited|triggers-pending) ;;
        *) return 1 ;;
    esac
    architecture=${package#* }
    case "$architecture" in
        amd64|arm64|armhf) ;;
        *) return 1 ;;
    esac
    /usr/bin/cmp -s -- "$source" - <<EOF
### THIS FILE IS AUTOMATICALLY CONFIGURED ###
# You may comment out this entry, but any other modifications may be lost.
Types: deb
URIs: https://packages.microsoft.com/repos/code
Suites: stable
Components: main
Architectures: $architecture
Signed-By: $keyring
EOF
}

if ! is_broken; then exit 0; fi
if [ "$#" -eq 2 ]; then
    printf 'empty\n'
    exit 0
fi
replacement=$(/usr/bin/mktemp "${keyring%/*}/.arch-deb-microsoft.XXXXXXXX")
trap '/usr/bin/rm -f -- "$replacement"' EXIT
/usr/bin/install -m 0644 -- "$3" "$replacement"
if is_broken; then
    /usr/bin/mv -fT -- "$replacement" "$keyring"
fi
"#;

pub(super) fn repair_empty_keyring(guest: &Guest) -> Result<()> {
    let command = [
        "/bin/sh",
        "-ec",
        REPAIR,
        "arch-deb-vscode-keyring",
        SOURCE,
        KEYRING,
    ];
    if guest.exec(&command)?.trim() != "empty" {
        return Ok(());
    }
    let source = publisher_feed::builtin("code").context("Find Microsoft’s pinned Code feed")?;
    let work = publisher_feed::key_workspace()?;
    let keyring = publisher_feed::pinned_keyring(work.path(), &source)
        .context("Verify Microsoft’s Ubuntu APT key")?;
    let staging = guest.package_staging_directory()?;
    let destination = format!("{staging}/microsoft.gpg");
    let repair = (|| {
        guest.copy_into(
            &keyring,
            &destination,
            "Copy Microsoft’s pinned Ubuntu APT key",
        )?;
        let mut command = command.to_vec();
        command.push(&destination);
        guest.exec(&command)?;
        Ok(())
    })();
    let cleanup = guest.exec(&["/usr/bin/rm", "-rf", "--", &staging]);
    repair.and(cleanup.map(drop))
}

pub(super) fn repair_after_transaction(guest: &Guest, message: &mut String) {
    if let Err(error) = repair_empty_keyring(guest) {
        message.push_str(&format!(
            "\nMicrosoft’s Ubuntu APT key could not be restored. The installer will retry when refreshing Ubuntu’s package repositories. {error:#}"
        ));
    }
}
