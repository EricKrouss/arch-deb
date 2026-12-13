// The private guest bus owns the freedesktop interface and action keys.
// The relay exchanges bounded notification text and action indices.
pub(crate) const GUEST_SERVER: &str = r#"
import collections
import dataclasses
import json
import os
import signal
import sys
import time
import unicodedata

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

NAME = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"
BUS = "org.freedesktop.DBus"
INTERFACE = """
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities">
      <arg type="as" direction="out"/>
    </method>
    <method name="GetServerInformation">
      <arg type="s" direction="out"/>
      <arg type="s" direction="out"/>
      <arg type="s" direction="out"/>
      <arg type="s" direction="out"/>
    </method>
    <method name="Notify">
      <arg type="s" direction="in"/>
      <arg type="u" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="s" direction="in"/>
      <arg type="as" direction="in"/>
      <arg type="a{sv}" direction="in"/>
      <arg type="i" direction="in"/>
      <arg type="u" direction="out"/>
    </method>
    <method name="CloseNotification">
      <arg type="u" direction="in"/>
    </method>
    <signal name="NotificationClosed">
      <arg type="u"/>
      <arg type="u"/>
    </signal>
    <signal name="ActionInvoked">
      <arg type="u"/>
      <arg type="s"/>
    </signal>
  </interface>
</node>
"""

MAX_ACTIVE = 32
MAX_PER_SENDER = 4
MAX_NOTIFY_BACKLOG = 32
MAX_CALL_BYTES = 1024 * 1024
MAX_COMMAND_BYTES = 256
MAX_COMMAND_READ = 4096
MAX_ACTIONS = 4
MAX_ACTION_PAIRS = 32
MAX_ACTION_KEY_BYTES = 256
MAX_LIFETIME_MS = 5000
MAX_ID = (1 << 32) - 1
MAX_REVISION = (1 << 64) - 1


@dataclasses.dataclass
class Notification:
    owner: str
    deadline: float
    revision: int
    keys: list[str]
    invoked: bool = False


class Notifications:
    def __init__(self, bus, loop, actions):
        self.bus = bus
        self.loop = loop
        self.actions = actions
        self.active = {}
        self.next_id = 1
        self.next_revision = 1
        self.frames = collections.deque()
        self.offset = 0
        self.output_open = True
        self.output_fd = sys.stdout.fileno()
        self.input_fd = sys.stdin.fileno()
        self.command = bytearray()
        self.discard_command = False
        os.set_blocking(self.output_fd, False)
        os.set_blocking(self.input_fd, False)

    def flush(self):
        while self.frames:
            try:
                written = os.write(self.output_fd, self.frames[0][self.offset:])
            except BlockingIOError:
                return
            except OSError:
                self.output_open = False
                self.loop.quit()
                return
            self.offset += written
            if self.offset == len(self.frames[0]):
                self.frames.popleft()
                self.offset = 0

    def emit(self, frame):
        if self.output_open:
            self.frames.append((json.dumps(frame, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8"))
            self.flush()

    def signal(self, owner, signal_name, arguments):
        try:
            self.bus.emit_signal(owner, PATH, NAME, signal_name, arguments)
        except GLib.Error:
            # Short-lived clients such as notify-send may have disconnected.
            pass

    def close(self, identifier, reason, withdraw=True):
        notification = self.active.pop(identifier)
        if withdraw:
            self.emit({"op": "close", "id": identifier, "revision": notification.revision})
        self.signal(notification.owner, "NotificationClosed", GLib.Variant("(uu)", (identifier, reason)))

    def handle_command(self, raw):
        try:
            command = json.loads(raw.decode("utf-8"))
        except (ValueError, RecursionError):
            return
        if not isinstance(command, dict):
            return
        identifier, revision = command.get("id"), command.get("revision")
        if type(identifier) is not int or type(revision) is not int:
            return
        current = self.active.get(identifier)
        if current is None or current.revision != revision or current.deadline <= time.monotonic():
            return
        operation = command.get("op")
        if operation == "action" and self.actions and not current.invoked:
            index = command.get("index")
            if type(index) is int and 0 <= index < len(current.keys):
                current.invoked = True
                self.signal(current.owner, "ActionInvoked", GLib.Variant("(us)", (identifier, current.keys[index])))
        elif operation == "closed":
            reason = command.get("reason")
            if type(reason) is int and 1 <= reason <= 4:
                self.close(identifier, reason, withdraw=False)

    def read_commands(self):
        try:
            data = os.read(self.input_fd, MAX_COMMAND_READ)
        except BlockingIOError:
            return True
        except OSError:
            return False
        if not data:
            return False
        pieces = data.split(b"\n")
        for index, piece in enumerate(pieces):
            complete = index < len(pieces) - 1
            if self.discard_command or len(self.command) + len(piece) > MAX_COMMAND_BYTES:
                self.command.clear()
                self.discard_command = not complete
                continue
            self.command.extend(piece)
            if complete:
                self.handle_command(self.command)
                self.command.clear()
        return True

    def tick(self):
        if not self.read_commands():
            self.loop.quit()
            return False
        now = time.monotonic()
        for identifier, notification in list(self.active.items()):
            if notification.deadline <= now:
                self.close(identifier, 1)
        self.flush()
        return self.output_open

    def call(self, _bus, sender, _path, _interface, method, arguments, invocation):
        def error(kind, message):
            invocation.return_dbus_error(f"{BUS}.Error.{kind}", message)

        if method == "GetCapabilities":
            capabilities = ["body", "actions"] if self.actions else ["body"]
            invocation.return_value(GLib.Variant("(as)", (capabilities,)))
            return
        if method == "GetServerInformation":
            invocation.return_value(GLib.Variant("(ssss)", ("Arch DEB", "Arch DEB", "1", "1.2")))
            return
        if method == "CloseNotification":
            identifier = arguments.get_child_value(0).get_uint32()
            current = self.active.get(identifier)
            if current is None:
                error("Failed", "The notification has expired or was already closed.")
            elif current.owner != sender:
                error("AccessDenied", "The notification belongs to another sender.")
            else:
                self.close(identifier, 3)
                invocation.return_value(GLib.Variant("()", ()))
            return
        if method != "Notify":
            error("UnknownMethod", "Unknown notification method.")
            return
        # Reserve queue space for one close per active notification. Even when
        # the host stops reading, timers and D-Bus requests keep running.
        if (len(self.frames) >= MAX_NOTIFY_BACKLOG or self.next_revision > MAX_REVISION
                or arguments.get_size() > MAX_CALL_BYTES
                or not sender or len(sender) > 255):
            error("LimitsExceeded", "The private notification limit was reached.")
            return
        identifier = arguments.get_child_value(1).get_uint32()
        current = self.active.get(identifier)
        if current and current.owner != sender:
            error("AccessDenied", "The notification belongs to another sender.")
            return
        if current is None:
            if (len(self.active) >= MAX_ACTIVE
                    or sum(item.owner == sender for item in self.active.values()) >= MAX_PER_SENDER):
                error("LimitsExceeded", "The private notification limit was reached.")
                return
            while self.next_id in self.active:
                self.next_id = self.next_id % MAX_ID + 1
            identifier = self.next_id
            self.next_id = identifier % MAX_ID + 1

        summary = plain_text(arguments.get_child_value(3).get_string(), 120, False)
        body = plain_text(arguments.get_child_value(4).get_string(), 500, True)
        requested = arguments.get_child_value(7).get_int32()
        lifetime = min(requested, MAX_LIFETIME_MS) if requested > 0 else MAX_LIFETIME_MS
        keys, actions = notification_actions(arguments.get_child_value(5)) if self.actions else ([], [])
        revision = self.next_revision
        self.next_revision += 1
        self.active[identifier] = Notification(sender, time.monotonic() + lifetime / 1000, revision, keys)
        self.emit({"op": "notify", "id": identifier, "revision": revision,
                   "summary": summary or "Ubuntu application", "body": body, "actions": actions})
        invocation.return_value(GLib.Variant("(u)", (identifier,)))


def plain_text(text, limit, multiline):
    return "".join(
        ("\n" if multiline and character == "\n" else " ") if character in "\n\r\t" else character
        for character in text[:limit]
        if character in "\n\r\t" or not unicodedata.category(character).startswith("C")
    ).strip()


def notification_actions(values):
    keys, actions = [], []
    pairs = min(values.n_children() // 2, MAX_ACTION_PAIRS)
    for pair in range(pairs):
        key = values.get_child_value(2 * pair).get_string()
        if not key or len(key) > MAX_ACTION_KEY_BYTES or len(key.encode("utf-8")) > MAX_ACTION_KEY_BYTES or key in keys:
            continue
        label = plain_text(values.get_child_value(2 * pair + 1).get_string(), 60, False)
        default = key == "default"
        if not label and not default:
            continue
        keys.append(key)
        actions.append({"default": default, "label": label or "Open"})
        if len(actions) == MAX_ACTIONS:
            break
    return keys, actions


if len(sys.argv) != 2 or sys.argv[1] not in ("actions", "text"):
    sys.exit("Expected the Ubuntu notification mode.")
if not os.environ.get("DBUS_SESSION_BUS_ADDRESS", "").startswith("unix:path="):
    sys.exit("The private Ubuntu session bus is unavailable.")
loop = GLib.MainLoop()
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
server = Notifications(bus, loop, sys.argv[1] == "actions")
interface = Gio.DBusNodeInfo.new_for_xml(INTERFACE)
registration = bus.register_object(PATH, interface.interfaces[0], server.call, None, None)
if not registration:
    sys.exit("Could not register Ubuntu desktop notifications.")
claimed = bus.call_sync(BUS, "/org/freedesktop/DBus", BUS, "RequestName",
                        GLib.Variant("(su)", (NAME, 4)), GLib.VariantType.new("(u)"),
                        Gio.DBusCallFlags.NONE, 2000, None)
if claimed.unpack() != (1,):
    sys.exit("The Ubuntu session already has a desktop notification service.")
signal.signal(signal.SIGTERM, lambda *_: loop.quit())
GLib.timeout_add(50, server.tick)
server.emit({"op": "ready"})
if server.output_open:
    loop.run()
"#;
