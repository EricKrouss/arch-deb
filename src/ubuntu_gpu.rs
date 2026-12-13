use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct RenderNode(u16);

const RENDER_FD: libc::c_int = 3;
const DRM_MAJOR: u32 = 226;
pub(crate) const PACKAGES: &[&str] = &["libgl1-mesa-dri", "mesa-utils"];

impl RenderNode {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        let minor = name.strip_prefix("renderD")?.parse::<u16>().ok()?;
        (minor >= 128 && name == format!("renderD{minor}")).then_some(Self(minor))
    }

    pub(crate) fn name(self) -> String {
        format!("renderD{}", self.0)
    }

    pub(crate) fn path(self) -> String {
        format!("/dev/dri/{}", self.name())
    }

    pub(crate) fn device_number(self) -> String {
        format!("{DRM_MAJOR:x}:{:x}", self.0)
    }

    pub(crate) fn open(self) -> Result<File> {
        let path = self.path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("Open the AMD render device {path}"))?;
        self.validate(&file.metadata()?)?;
        Ok(file)
    }

    fn validate(self, info: &Metadata) -> Result<()> {
        ensure!(
            info.file_type().is_char_device()
                && libc::major(info.rdev()) == DRM_MAJOR
                && libc::minor(info.rdev()) == u32::from(self.0),
            "The selected graphics device is no longer the reviewed DRM render node."
        );
        let driver = fs::read_link(format!("/sys/dev/char/226:{}/device/driver", self.0))?;
        ensure!(
            driver.file_name().is_some_and(|name| name == "amdgpu"),
            "The selected graphics device is no longer driven by AMDGPU."
        );
        Ok(())
    }

    fn user_can_open(self) -> Option<()> {
        let path = self.path();
        self.validate(&fs::symlink_metadata(&path).ok()?).ok()?;
        let path = CString::new(path).ok()?;
        // SAFETY: path is a null-terminated C string, kept alive for the call.
        let allowed = unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::W_OK) };
        (allowed == 0).then_some(())
    }
}

pub(crate) fn preserve_render_fd(command: &mut Command, file: File) {
    command.arg("--preserve-fds=1");
    // SAFETY: The callback owns the open device. It only adjusts descriptors
    // using async-signal-safe operations before the child execs Podman.
    unsafe {
        command.pre_exec(move || {
            let descriptor = file.as_raw_fd();
            let result = if descriptor == RENDER_FD {
                libc::fcntl(RENDER_FD, libc::F_SETFD, 0)
            } else {
                libc::dup2(descriptor, RENDER_FD)
            };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub(crate) const WAIT_FOR_ALIAS_AND_LAUNCH: &str = r#"
set -eu
directory=$1
node=$2
shift 2
umask 077
exec >"$directory/xvnc.log" 2>&1
test -c /proc/self/fd/3
printf '%s\n' "$$" > "$directory/render.pid"
attempt=0
while [ ! -f "$directory/render.ready" ]; do
    attempt=$((attempt + 1))
    [ "$attempt" -lt 100 ]
    /usr/bin/sleep .1
done
test -c "$node"
exec "$@" -rendernode "$node"
"#;

// libdrm identifies a render handle by its canonical device name. The alias
// lives in the container's own /dev and refers to the display process's fd.
pub(crate) const CREATE_ALIAS: &str = r#"
set -eu
node=$1
target=$2
marker_dir=/run/archdeb-graphics
marker="$marker_dir/${node##*/}"
test ! -L /dev/dri
test ! -L "$marker_dir"
/usr/bin/install -d -m 0755 /dev/dri
/usr/bin/install -d -m 0700 "$marker_dir"
test ! -L "$marker"
if [ -f "$marker" ]; then
    previous=$(/usr/bin/head -c 64 -- "$marker")
    if [ -L "$node" ] && [ "$(/usr/bin/readlink -- "$node")" = "$previous" ]; then
        pid=${previous#/proc/}
        pid=${pid%/fd/3}
        case "$pid" in ''|*[!0-9]*) exit 1 ;; esac
        test "$previous" = "/proc/$pid/fd/3"
        test ! -d "/proc/$pid"
        /usr/bin/rm -- "$node"
    fi
    /usr/bin/rm -- "$marker"
fi
if [ -e "$node" ] || [ -L "$node" ]; then
    printf 'The Ubuntu environment already provides %s.\n' "$node" >&2
    exit 1
fi
(umask 077; printf '%s\n' "$target" > "$marker")
/usr/bin/ln -sT -- "$target" "$node"
"#;

pub(crate) const REMOVE_ALIAS: &str = r#"
set -eu
node=$1
target=$2
marker_dir=/run/archdeb-graphics
marker="$marker_dir/${node##*/}"
test ! -L /dev/dri
test ! -L "$marker_dir"
if [ -f "$marker" ] && [ ! -L "$marker" ] &&
    [ "$(/usr/bin/head -c 64 -- "$marker")" = "$target" ]; then
    if [ -L "$node" ] && [ "$(/usr/bin/readlink -- "$node")" = "$target" ]; then
        /usr/bin/rm -- "$node"
    fi
    /usr/bin/rm -- "$marker"
fi
"#;

pub(crate) fn available_render_node() -> Option<RenderNode> {
    fs::read_dir(Path::new("/dev/dri"))
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            RenderNode::parse(entry.file_name().to_str()?)
        })
        .filter(|node| node.user_can_open().is_some())
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_canonical_drm_render_node_names() {
        assert_eq!(
            RenderNode::parse("renderD129").unwrap().path(),
            "/dev/dri/renderD129"
        );
        for name in [
            "card0",
            "renderD42",
            "renderD0129",
            "renderD129/..",
            "/dev/dri/renderD129",
        ] {
            assert!(RenderNode::parse(name).is_none());
        }
    }
}
