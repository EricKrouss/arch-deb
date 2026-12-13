use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::process::{ChildStdout, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::crontab_guest::{GUEST_CLIENT, GUEST_SERVER};
use super::{
    Architecture, DESKTOP_HOME, DESKTOP_USER, DISPLAY_DIRECTORY, DISPLAY_SUPERVISOR,
    DisplayEndpoint, Guest, GuestDisplayProcess, podman, private_guest_directory, run,
};

const START_BROKER: &str = r#"
native=$1
user=$2
home=$3
socket=$4
server=$5

status_code=0
status=$(/usr/bin/dpkg-query -W -f='${db:Status-Status} ${Architecture}' cron 2>/dev/null) || status_code=$?
case "$status_code:${status%% *}" in
    '1:'|0:not-installed|0:config-files)
        printf '%s\n' absent
        exit 0
        ;;
esac
[ "$status_code" -eq 0 ] && [ "$status" = "installed $native" ] || exit 1

# These are existing guest system paths. The socket and application-owned
# shim directory are arguments for the unprivileged processes only.
for directory in /usr /usr/bin /var /var/spool /var/spool/cron; do
    [ -d "$directory" ] && [ ! -L "$directory" ] &&
        [ "$(/usr/bin/stat -c '%u:%g:%a' -- "$directory")" = '0:0:755' ] || exit 1
done

stock_binary() {
    package=$1
    binary=$2
    mode=$3
    [ -f "$binary" ] && [ ! -L "$binary" ] &&
        [ "$(/usr/bin/stat -c '%u:%g:%a:%h' -- "$binary")" = "$mode:1" ] || return 1
    owner=$(/usr/bin/dpkg-query --search "$binary") || return 1
    case "$owner" in
        "$package: $binary"|"$package:$native: $binary") ;;
        *) return 1 ;;
    esac
    diverted=$(/usr/bin/dpkg-divert --listpackage "$binary") || return 1
    [ -z "$diverted" ] || return 1
    # Detect a local replacement while checking only the program we execute.
    sums=$(/usr/bin/dpkg-query --control-show "$package" md5sums) || return 1
    digest=$(printf '%s\n' "$sums" | /usr/bin/awk -v name="${binary#/}" '$2 == name { print $1 }')
    case "$digest" in ''|*[!0-9a-f]*) return 1 ;; esac
    [ "${#digest}" -eq 32 ] || return 1
    printf '%s  %s\n' "$digest" "$binary" | /usr/bin/md5sum --check --status
}

uid=$(/usr/bin/id -u -- "$user")
gid=$(/usr/bin/id -g -- "$user")
record=$(/usr/bin/getent group crontab)
case "$record" in crontab:*:*:*) ;; *) exit 1 ;; esac
group=${record#*:*:}
group=${group%%:*}
case "$uid:$gid:$group" in :*|*::*|*:|*[!0-9:]*) exit 1 ;; esac
[ "$uid" -ge 1000 ] && [ "$uid" -lt 65534 ] &&
    [ "$gid" -ge 1000 ] && [ "$gid" -lt 65534 ] &&
    [ "$group" -gt 0 ] && [ "$group" -lt 65534 ] &&
    [ "$group" -ne "$gid" ] || exit 1
groups=$(/usr/bin/id -G -- "$user")
case " $groups " in *" $group "*) exit 1 ;; esac

spool=/var/spool/cron/crontabs
[ -d "$spool" ] && [ ! -L "$spool" ] &&
    [ "$(/usr/bin/stat -c '%u:%g:%a' -- "$spool")" = "0:$group:1730" ] || exit 1
stock_binary cron /usr/bin/crontab "0:$group:2755"
stock_binary util-linux /usr/bin/setpriv 0:0:755

exec /usr/bin/env -i PATH=/usr/bin:/bin LC_ALL=C "HOME=$home" \
    /usr/bin/setpriv --no-new-privs --reuid "$uid" --rgid "$gid" --egid "$group" \
    --clear-groups --inh-caps=-all --ambient-caps=-all --bounding-set=-all \
    /usr/bin/python3 -I -S -c "$server" "$socket"
"#;

const RESET_ENDPOINT: &str = r#"
import os
import socket
import stat
import sys

flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
directory = os.open(sys.argv[1], flags)
try:
    info = os.fstat(directory)
    if info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
        raise ValueError("Invalid private crontab directory.")
    os.fchdir(directory)
finally:
    os.close(directory)

name = "crontab-control"
try:
    previous = os.lstat(name)
except FileNotFoundError:
    pass
else:
    if previous.st_uid != os.getuid() or not stat.S_ISSOCK(previous.st_mode):
        raise ValueError("Invalid previous crontab endpoint.")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
        probe.settimeout(0.5)
        try:
            probe.connect(name)
        except FileNotFoundError:
            pass
        except ConnectionRefusedError:
            current = os.lstat(name)
            if (previous.st_dev, previous.st_ino) != (current.st_dev, current.st_ino):
                raise ValueError("The previous crontab endpoint changed.")
            os.unlink(name)
        else:
            raise ValueError("The previous Ubuntu crontab service is still running.")

try:
    binary = os.open("crontab-bin", flags)
except FileNotFoundError:
    pass
else:
    try:
        info = os.fstat(binary)
        if info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError("Invalid previous crontab command directory.")
        for name in ("crontab", "crontab-client.py"):
            try:
                os.unlink(name, dir_fd=binary)
            except FileNotFoundError:
                pass
    finally:
        os.close(binary)
    os.rmdir("crontab-bin")
"#;

const INSTALL_SHIM: &str = r#"
umask 077
bin=$1
/usr/bin/mkdir -m 0700 -- "$bin"
printf '%s\n' "$2" > "$bin/crontab-client.py"
/usr/bin/cat > "$bin/crontab" <<'ARCH_DEB_CRONTAB_SHIM'
#!/bin/sh
bin=${0%/*}
exec /usr/bin/python3 -I -S "$bin/crontab-client.py" "${bin%/*}/crontab-control" "$@"
ARCH_DEB_CRONTAB_SHIM
/usr/bin/chmod 0700 -- "$bin/crontab"
"#;

pub(super) fn path_prefix(endpoint: &DisplayEndpoint) -> String {
    format!("{}/crontab-bin", endpoint.directory)
}

pub(super) fn start(
    guest: &Guest,
    endpoint: &DisplayEndpoint,
) -> Result<Option<GuestDisplayProcess>> {
    ensure!(
        private_guest_directory(&endpoint.directory, DISPLAY_DIRECTORY),
        "Invalid private Ubuntu display directory for crontab."
    );
    run(
        guest.user_command(false).args([
            &guest.id,
            "/usr/bin/python3",
            "-I",
            "-S",
            "-c",
            RESET_ENDPOINT,
            &endpoint.directory,
        ]),
        "Prepare the private Ubuntu crontab endpoint",
    )?;
    let native = Architecture::native()?;
    let socket = format!("{}/crontab-control", endpoint.directory);
    let child = podman()
        .args([
            "exec",
            "--interactive",
            &guest.id,
            "/usr/bin/env",
            "-i",
            "PATH=/usr/bin:/bin",
            "LC_ALL=C",
            "/bin/sh",
            "-c",
            DISPLAY_SUPERVISOR,
            "arch-deb-crontab-supervisor",
            "/bin/sh",
            "-ec",
            START_BROKER,
            "arch-deb-crontab-broker",
            native.as_str(),
            DESKTOP_USER,
            DESKTOP_HOME,
            &socket,
            GUEST_SERVER,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Start Ubuntu’s private crontab service")?;
    let mut process = GuestDisplayProcess { child };
    let mut output = process
        .child
        .stdout
        .take()
        .context("Read Ubuntu’s private crontab service status")?;
    if !await_ready(&mut output)? {
        return Ok(None);
    }
    run(
        guest.user_command(false).args([
            &guest.id,
            "/bin/sh",
            "-ec",
            INSTALL_SHIM,
            "arch-deb-crontab-shim",
            &path_prefix(endpoint),
            GUEST_CLIENT,
        ]),
        "Prepare the crontab command for the private Ubuntu terminal",
    )?;
    Ok(Some(process))
}

fn await_ready(output: &mut ChildStdout) -> Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut frame = [0u8; 8];
    let mut used = 0;
    while used < frame.len() && Instant::now() < deadline {
        let mut descriptor = libc::pollfd {
            fd: output.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, 100) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("Read Ubuntu’s private crontab service status");
        }
        if ready == 0 {
            continue;
        }
        let count = output.read(&mut frame[used..])?;
        if count == 0 {
            break;
        }
        used += count;
        if frame[..used].contains(&b'\n') {
            return match &frame[..used] {
                b"ready\n" => Ok(true),
                b"absent\n" => Ok(false),
                _ => bail!("Invalid status from Ubuntu’s private crontab service."),
            };
        }
    }
    bail!("Ubuntu’s private crontab service could not verify the stock helper or start.")
}
