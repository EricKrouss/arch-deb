// Only the guest broker has the crontab group. The editor and file reads run
// in the ordinary app process. The socket protocol carries bytes and fixed
// operations, with a separate conditional replacement for interactive edits.
macro_rules! program {
    ($body:literal) => {
        concat!(
            r#"
import grp
import os
import pwd
import socket
import stat
import struct
import sys
import time

APP = "archdeb-app"
ENDPOINT = "crontab-control"
LIMIT = 256 * 1024
ERROR_LIMIT = 8 * 1024
DIGEST_SIZE = 32
EMPTY = b"no crontab for archdeb-app\n"
REQUEST = struct.Struct("!cI")
REPLY = struct.Struct("!BII")
CREDENTIALS = struct.Struct("=iII")

def credentials(connection):
    value = connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, CREDENTIALS.size)
    _, uid, gid = CREDENTIALS.unpack(value)
    return uid, gid

def bounded_time(connection, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError()
    connection.settimeout(remaining)

def read_exact(connection, length, deadline):
    result = bytearray()
    while len(result) < length:
        bounded_time(connection, deadline)
        data = connection.recv(length - len(result))
        if not data:
            raise ValueError("Incomplete crontab request.")
        result.extend(data)
    return bytes(result)

def socket_path(path):
    parent, name = os.path.split(path)
    if not os.path.isabs(parent) or name != ENDPOINT:
        raise ValueError("Invalid private crontab endpoint.")
    return parent, name
"#,
            $body
        )
    };
}

pub(crate) const GUEST_SERVER: &str = program!(
    r#"
import ctypes
import hashlib
import resource
import signal
import subprocess
import tempfile

STOCK = "/usr/bin/crontab"
ACTIONS = {b"L": "-l", b"R": "-r", b"W": "-"}
CAPABILITIES = ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb")

def checked_identity():
    if ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0) != 0:  # PR_SET_DUMPABLE
        raise OSError(ctypes.get_errno(), "Protect the crontab broker from tracing")
    app = pwd.getpwnam(APP)
    cron = grp.getgrnam("crontab").gr_gid
    with open("/proc/self/status", encoding="ascii") as handle:
        status = dict(line.rstrip("\n").split(":\t", 1) for line in handle if ":\t" in line)
    if (app.pw_uid == 0 or cron == 0 or cron == app.pw_gid
        or os.getresuid() != (app.pw_uid,) * 3
        or os.getresgid() != (app.pw_gid, cron, cron)
        or os.getgroups()
        or status.get("NoNewPrivs") != "1"
        or any(int(status[name], 16) for name in CAPABILITIES)):
        raise ValueError("The crontab broker was not started with its restricted identity.")
    return app.pw_uid

def stock(option, data=b""):
    env = {"PATH": "/usr/bin:/bin", "LANG": "C", "LC_ALL": "C",
           "HOME": "/home/archdeb-app", "LOGNAME": APP, "USER": APP}
    # Regular anonymous files make RLIMIT_FSIZE bound both output streams.
    with tempfile.TemporaryFile(dir="/tmp") as output, tempfile.TemporaryFile(dir="/tmp") as error:
        try:
            result = subprocess.run([STOCK, option], input=data, cwd="/",
                                    env=env, stdout=output, stderr=error, timeout=4)
        except subprocess.TimeoutExpired:
            return 1, b"", b"Ubuntu crontab took too long.\n"
        output.seek(0)
        error.seek(0)
        out = output.read(LIMIT + 1)
        err = error.read(ERROR_LIMIT + 1)
        if len(out) > LIMIT or len(err) > ERROR_LIMIT:
            return 1, b"", b"The Ubuntu crontab exceeds the transfer limit.\n"
        if result.returncode < 0:
            return 1, b"", b"The Ubuntu crontab command stopped unexpectedly.\n"
        return result.returncode, out, err

def perform(action, data):
    if action == b"P":
        return 0, b"", b""
    if action != b"C":
        return stock(ACTIONS[action], data)
    status, previous, error = stock("-l")
    if status == 0:
        snapshot = b"1" + previous
    elif status == 1 and not previous and error == EMPTY:
        snapshot = b"0"
    else:
        return status, previous, error
    if hashlib.sha256(snapshot).digest() != data[:DIGEST_SIZE]:
        return 1, b"", b"The Ubuntu crontab changed while it was open. Edit it again.\n"
    return stock("-", data[DIGEST_SIZE:])

def dispatch(connection, expected_uid):
    if credentials(connection)[0] != expected_uid:
        return
    deadline = time.monotonic() + 4
    action, size = REQUEST.unpack(read_exact(connection, REQUEST.size, deadline))
    if not (
        (action in (b"L", b"R", b"P") and size == 0)
        or (action == b"W" and size <= LIMIT)
        or (action == b"C" and DIGEST_SIZE <= size <= LIMIT + DIGEST_SIZE)
    ):
        raise ValueError("Invalid crontab request.")
    data = read_exact(connection, size, deadline)
    bounded_time(connection, deadline)
    if connection.recv(1):
        raise ValueError("Unexpected data after the crontab request.")
    status, out, err = perform(action, data)
    connection.settimeout(4)
    connection.sendall(REPLY.pack(status, len(out), len(err)) + out + err)

def stop(_signal, _frame):
    raise SystemExit(0)

def serve(path):
    expected_uid = checked_identity()
    parent, name = socket_path(path)
    directory = os.open(parent, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        info = os.fstat(directory)
        if info.st_uid != expected_uid or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError("The Ubuntu crontab directory is not private.")
        os.fchdir(directory)
    finally:
        os.close(directory)

    # Protect against oversized existing files and stock diagnostics, including
    # writes to temporary files by the backend.
    output_limit = LIMIT + ERROR_LIMIT
    resource.setrlimit(resource.RLIMIT_FSIZE, (output_limit, output_limit))
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        os.umask(0o177)  # A filesystem socket is created 0600 atomically.
        listener.bind(name)
        bound = os.lstat(name)
        try:
            if (bound.st_uid != expected_uid or not stat.S_ISSOCK(bound.st_mode)
                or stat.S_IMODE(bound.st_mode) != 0o600):
                raise ValueError("The Ubuntu crontab socket is not private.")
            os.umask(0o077)
            listener.listen(8)
            print("ready", flush=True)
            while True:
                connection, _ = listener.accept()
                with connection:
                    try:
                        dispatch(connection, expected_uid)
                    except (OSError, ValueError):
                        pass
        finally:
            try:
                current = os.lstat(name)
                if (current.st_dev, current.st_ino) == (bound.st_dev, bound.st_ino):
                    os.unlink(name)
            except FileNotFoundError:
                pass

if len(sys.argv) != 2:
    sys.exit("Expected the private Ubuntu crontab endpoint.")
try:
    serve(sys.argv[1])
except (OSError, ValueError, KeyError) as error:
    sys.exit(str(error))
"#
);

pub(crate) const GUEST_CLIENT: &str = program!(
    r#"
import hashlib
import shlex
import subprocess
import tempfile

def exchange(path, action, data=b""):
    socket_path(path)
    app = pwd.getpwnam(APP)
    cron = grp.getgrnam("crontab").gr_gid
    if os.getresuid() != (app.pw_uid,) * 3 or os.getresgid() != (app.pw_gid,) * 3:
        raise ValueError("Use crontab from the ordinary Ubuntu app account.")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(4)
        connection.connect(path)
        if credentials(connection) != (app.pw_uid, cron):
            raise ValueError("Could not authenticate the Ubuntu crontab broker.")
        connection.sendall(REQUEST.pack(action, len(data)) + data)
        connection.shutdown(socket.SHUT_WR)
        deadline = time.monotonic() + 14
        status, out_size, error_size = REPLY.unpack(read_exact(connection, REPLY.size, deadline))
        if out_size > LIMIT or error_size > ERROR_LIMIT:
            raise ValueError("Invalid response from the Ubuntu crontab broker.")
        out = read_exact(connection, out_size, deadline)
        err = read_exact(connection, error_size, deadline)
        return status, out, err

def bounded_read(handle):
    data = handle.read(LIMIT + 1)
    if len(data) > LIMIT:
        raise ValueError("The crontab exceeds the 256 KiB transfer limit.")
    return data

def read_file(name, nofollow=False):
    flags = os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC
    if nofollow:
        flags |= os.O_NOFOLLOW
    fd = os.open(name, flags)
    with os.fdopen(fd, "rb") as handle:
        if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
            raise ValueError("Choose a regular crontab file.")
        return bounded_read(handle)

def edit(path):
    status, previous, error = exchange(path, b"L")
    if status == 0:
        snapshot = b"1" + previous
    elif status == 1 and not previous and error == EMPTY:
        snapshot = b"0"
    else:
        return status, previous, error
    with tempfile.TemporaryDirectory(prefix="archdeb-crontab-") as directory:
        file = os.path.join(directory, "crontab")
        fd = os.open(file, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC, 0o600)
        with os.fdopen(fd, "wb") as handle:
            handle.write(previous)
        editor = shlex.split(os.environ.get("VISUAL") or os.environ.get("EDITOR") or "/usr/bin/sensible-editor")
        if not editor:
            raise ValueError("Set a valid editor in VISUAL or EDITOR.")
        if subprocess.run([*editor, file]).returncode != 0:
            return 1, b"", b"The Ubuntu crontab editor did not finish successfully.\n"
        after = read_file(file, nofollow=True)
    if after == previous:
        return 0, b"", b""
    return exchange(path, b"C", hashlib.sha256(snapshot).digest() + after)

def command(path, args):
    if args == ["--arch-deb-ping"]:
        return exchange(path, b"P")
    if args == ["-l"]:
        return exchange(path, b"L")
    if args == ["-r"]:
        return exchange(path, b"R")
    if args == ["-e"]:
        return edit(path)
    if not args or args == ["-"]:
        return exchange(path, b"W", bounded_read(sys.stdin.buffer))
    if len(args) == 1 and not args[0].startswith("-"):
        return exchange(path, b"W", read_file(args[0]))
    raise ValueError("Usage: crontab [-l | -r | -e | - | FILE]")

try:
    status, out, err = command(sys.argv[1], sys.argv[2:])
    sys.stdout.buffer.write(out)
    sys.stderr.buffer.write(err)
    sys.exit(status)
except (OSError, ValueError, KeyError, IndexError) as error:
    sys.exit(str(error))
"#
);
