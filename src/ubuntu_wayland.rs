pub(crate) const PACKAGE: &str = "weston";
pub(crate) const SOCKET: &str = "archdeb-wayland";

// The compositor and its X11 output both stay inside Ubuntu. Pixman keeps
// the nested display independent of host GPU devices and EGL drivers.
pub(crate) const GUEST_SERVER: &str = r#"
set -eu
umask 077
export XDG_RUNTIME_DIR="$1"
unset WAYLAND_DISPLAY WAYLAND_SOCKET
help=$(/usr/bin/weston --help 2>&1 || true)
case "$help" in
    *--renderer*) renderer=--renderer=pixman ;;
    *) renderer=--use-pixman ;;
esac
exec /usr/bin/weston --backend=x11-backend.so --shell="${2:-kiosk-shell.so}" \
    --socket=archdeb-wayland --no-config --fullscreen --idle-time=0 \
    --log="$XDG_RUNTIME_DIR/weston.log" "$renderer"
"#;
