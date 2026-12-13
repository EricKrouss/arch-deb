"""Build disposable Ubuntu .deb fixtures and a signed lifecycle feed."""

import argparse
import gzip
import hashlib
import os
import shutil
import subprocess
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime
from pathlib import Path
from tempfile import TemporaryDirectory


def write(path, content, mode=0o644):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    path.chmod(mode)


def package(work, output, name, version, relationships, *, architecture="all"):
    tree = work / f"{name}-{version}"
    write(tree / "DEBIAN/control", (
        f"Package: {name}\nVersion: {version}\nArchitecture: {architecture}\n"
        "Maintainer: Arch DEB QA <fixture@archdeb.invalid>\n"
        "Description: Disposable Ubuntu package fixture\n"
        f"{relationships}"
    ))
    return tree, output / f"{name}_{version}_{architecture}.deb"


def script(tree, name, body):
    write(tree / "DEBIAN" / name, f"#!/bin/sh\nset -eu\n{body}\n", 0o755)


def build_fixture(work, output):
    packages = output / "packages"
    packages.mkdir()
    helper = package(work, packages, "archdeb-parity-helper", "1.0-1",
                     "Provides: archdeb-parity-virtual (= 1.0)\n")
    write(helper[0] / "DEBIAN/triggers", "interest-noawait archdeb-parity-refresh\n")
    script(helper[0], "postinst", """mkdir -p /var/lib/archdeb-parity
printf 'helper %s\\n' "$*" >> /var/lib/archdeb-parity/trace
if [ "$1" = configure ]; then
    touch /var/lib/archdeb-parity/helper-configured
fi""")
    apps = []
    for version in ("1.0-1", "2.0-1"):
        app = package(work, packages, "archdeb-parity-app", version, (
            "Pre-Depends: archdeb-parity-helper (>= 1.0)\n"
            "Depends: archdeb-parity-virtual (>= 1.0) | archdeb-parity-absent\n"
            "Recommends: x11-utils\n"
        ))
        tree = app[0]
        write(tree / "DEBIAN/conffiles", "/etc/archdeb-parity.conf\n")
        write(tree / "etc/archdeb-parity.conf", f"publisher_default={version}\n")
        script(tree, "preinst", """test -e /var/lib/archdeb-parity/helper-configured
printf 'app preinst %s\\n' "$*" >> /var/lib/archdeb-parity/trace""")
        script(tree, "postinst", """printf 'app postinst %s\\n' "$*" >> /var/lib/archdeb-parity/trace
if [ "$1" = configure ]; then
    dpkg-trigger --no-await archdeb-parity-refresh
fi""")
        script(tree, "prerm", "printf 'app prerm %s\\n' \"$*\" >> /var/lib/archdeb-parity/trace")
        script(tree, "postrm", "printf 'app postrm %s\\n' \"$*\" >> /var/lib/archdeb-parity/trace")
        write(tree / "usr/bin/archdeb-parity-app", (
            "#!/bin/sh\n"
            "if [ \"${1-}\" = --gui ]; then\n"
            "    exec /usr/bin/xmessage -title 'Arch DEB graphical fixture' -center 'Ubuntu guest graphical session'\n"
            "fi\n"
            f"printf '%s\\n' \"Arch DEB Ubuntu parity {version}: "
            "$(cat /etc/archdeb-parity.conf)\"\n"
        ), 0o755)
        write(tree / "usr/share/applications/org.archdeb.Parity.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB QA\n"
            "Exec=/usr/bin/archdeb-parity-app --gui\n"
        ))
        apps.append(app)
    for tree, artifact in [helper, *apps]:
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, artifact], check=True)
    build_feed(work, output, [helper[1], apps[-1][1]])


def build_feed(work, output, artifacts, *, architecture="amd64", signer_home=None, published=None):
    feed = output / "feed-v2"
    packages = []
    for artifact in artifacts:
        relative = Path("pool") / artifact.name
        data = artifact.read_bytes()
        (feed / relative).parent.mkdir(parents=True, exist_ok=True)
        (feed / relative).write_bytes(data)
        fields = subprocess.check_output(["dpkg-deb", "--field", artifact], text=True)
        packages.append(f"{fields}Filename: {relative}\nSize: {len(data)}\nSHA256: {hashlib.sha256(data).hexdigest()}\n")
    distribution = feed / "dists/stable"
    index = Path(f"main/binary-{architecture}/Packages")
    (distribution / index).parent.mkdir(parents=True)
    data = ("\n".join(packages) + "\n").encode()
    entries = [(index, data), (index.with_suffix(".gz"), gzip.compress(data, mtime=0))]
    for relative, contents in entries:
        (distribution / relative).write_bytes(contents)
    now = published if published is not None else datetime.now(timezone.utc)
    release = distribution / "Release"
    write(release, (
        "Origin: Arch DEB QA\nLabel: Arch DEB QA\nSuite: stable\nCodename: stable\n"
        f"Architectures: {architecture}\nComponents: main\n"
        f"Date: {format_datetime(now, usegmt=True)}\n"
        f"Valid-Until: {format_datetime(now + timedelta(hours=8), usegmt=True)}\n"
        "SHA256:\n"
        + "".join(f" {hashlib.sha256(contents).hexdigest()} {len(contents)} {relative}\n"
                  for relative, contents in entries)
    ))
    signer = work / "signer" if signer_home is None else signer_home
    gpg = ["gpg", "--homedir", signer, "--batch"]
    identity = "Arch DEB QA <fixture@archdeb.invalid>"
    try:
        if signer_home is None:
            signer.mkdir(mode=0o700)
            subprocess.run(gpg + ["--pinentry-mode", "loopback", "--passphrase", "",
                                  "--quick-generate-key", identity, "ed25519", "sign", "1d"], check=True)
        with (output / "publisher-key.gpg").open("wb") as key:
            subprocess.run(gpg + ["--export", identity], stdout=key, check=True)
        subprocess.run(gpg + ["--local-user", identity, "--output", distribution / "InRelease",
                              "--clearsign", release], check=True)
    finally:
        subprocess.run(["gpgconf", "--homedir", signer, "--kill", "gpg-agent"], check=False)


def build_wayland(output):
    app = "archdeb-wayland-probe"
    packages = output / "packages"
    packages.mkdir(parents=True)
    with TemporaryDirectory(prefix="arch-deb-wayland-fixture-") as scratch:
        tree, archive = package(
            Path(scratch), packages, app, "1.0-1", "Depends: zenity, wayland-utils, x11-utils\n"
        )
        write(tree / "usr/share/applications/org.archdeb.WaylandProbe.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB Wayland fixture\n"
            f"Exec=/usr/bin/{app} %f\n"
        ))
        write(tree / f"usr/bin/{app}", """#!/bin/sh
set -eu
test "$(/usr/bin/id -un)" = archdeb-app
test "$XDG_SESSION_TYPE" = wayland
test "$WAYLAND_DISPLAY" = archdeb-wayland
test -z "${DISPLAY:-}"
test -z "${XAUTHORITY:-}"
test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
documents="$HOME/Host files"
umask 077
/usr/bin/mkdir -p -- "$documents"
test "$#" -le 1
if [ "$#" -eq 1 ]; then
    /usr/bin/cat -- "$1" > "$documents/wayland-document.txt"
fi
/usr/bin/wayland-info > "$documents/wayland-protocols.txt"
answer=$(GDK_BACKEND=wayland /usr/bin/zenity --entry --title='Arch DEB Wayland fixture' --text='Enter the test text.')
printf '%s\\n' "$answer" > "$documents/wayland-answer.txt"
""", 0o755)
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
        )


def build_transitions(output, *, archive_recovery_architecture=None):
    packages = output / "packages"
    upgrade = output / "upgrade"
    packages.mkdir()
    upgrade.mkdir()
    app = "archdeb-transition-app"
    data = "archdeb-transition-data"
    old_engine = "archdeb-transition-engine-old"
    new_engine = "archdeb-transition-engine-new"
    app_config = "etc/archdeb-transition-app.conf"
    engine_config = "etc/archdeb-transition-engine-old.conf"
    unaffected_config = "etc/archdeb-transition-unaffected.conf"
    engine_payload = "usr/lib/archdeb-transition/engine.txt"
    shared_payload = "usr/share/archdeb-transition/shared.txt"

    with TemporaryDirectory(prefix="arch-deb-transition-fixture-") as scratch:
        work = Path(scratch)
        app_v1 = package(work, packages, app, "1.0-1", f"Depends: {old_engine} (= 1.0-1)\n")
        write(app_v1[0] / "DEBIAN/conffiles", f"/{app_config}\n")
        write(app_v1[0] / app_config, "version=1\n")
        write(app_v1[0] / shared_payload, "shared=1\n")

        old = package(work, packages, old_engine, "1.0-1", "")
        write(old[0] / "DEBIAN/conffiles", f"/{engine_config}\n")
        write(old[0] / engine_config, "legacy-engine=yes\n")
        write(old[0] / engine_payload, "engine=old\n")
        legacy = package(
            work, packages, "archdeb-transition-legacy", "1.0-1",
            f"Depends: {old_engine} (= 1.0-1)\n",
        )
        write(legacy[0] / "usr/share/archdeb-transition/legacy.txt", "legacy=1\n")
        unaffected = package(work, packages, "archdeb-transition-unaffected", "1.0-1", "")
        write(unaffected[0] / "DEBIAN/conffiles", f"/{unaffected_config}\n")
        write(unaffected[0] / unaffected_config, "unaffected=1\n")
        write(unaffected[0] / "usr/share/archdeb-transition/unaffected.txt", "unaffected=1\n")

        app_v2 = package(
            work, upgrade, app, "2.0-1",
            f"Depends: {data} (= 2.0-1), {new_engine} (= 2.0-1)\n",
        )
        write(app_v2[0] / "DEBIAN/conffiles", f"/{app_config}\n")
        write(app_v2[0] / app_config, "version=2\n")
        split_data = package(
            work, upgrade, data, "2.0-1",
            f"Breaks: {app} (<< 2.0-1)\nReplaces: {app} (<< 2.0-1)\n",
        )
        write(split_data[0] / shared_payload, "shared=2\n")
        new = package(
            work, upgrade, new_engine, "2.0-1",
            f"Conflicts: {old_engine}\nReplaces: {old_engine}\n",
        )
        write(new[0] / engine_payload, "engine=new\n")

        artifacts = [app_v1, old, legacy, unaffected, app_v2, split_data, new]
        if archive_recovery_architecture:
            second = "archdeb-transition-second-app"
            system = "archdeb-transition-system"
            second_config = f"etc/{second}.conf"
            for version, destination, first_tree in (
                ("1.0-1", packages, app_v1[0]),
                ("2.0-1", upgrade, app_v2[0]),
            ):
                write(first_tree / f"usr/share/{app}/payload", f"{app} {version}\n")
                second_app = package(
                    work, destination, second, version, f"Depends: {app} (= {version})\n",
                    architecture=archive_recovery_architecture,
                )
                write(second_app[0] / "DEBIAN/conffiles", f"/{second_config}\n")
                write(second_app[0] / second_config, f"publisher_default={version}\n")
                write(second_app[0] / f"usr/share/{second}/payload", f"{second} {version}\n")
                if version == "2.0-1":
                    script(second_app[0], "postinst", """if [ "$1" = configure ] && [ -e /tmp/archdeb-environment-archive-interrupt ]; then
    echo 'Interrupted signed Ubuntu environment fixture configuration.' >&2
    exit 44
fi""")
                system_package = package(work, destination, system, version, "")
                write(system_package[0] / f"usr/share/{system}/payload", f"{system} {version}\n")
                artifacts.extend((second_app, system_package))

        for tree, archive in artifacts:
            subprocess.run(
                ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
                check=True,
            )


def build_environment_upgrade(output, architecture, *, archive_recovery=False):
    build_transitions(output, archive_recovery_architecture=architecture if archive_recovery else None)
    with TemporaryDirectory(prefix="arch-deb-environment-upgrade-fixture-") as scratch:
        work = Path(scratch)
        build_feed(work, work, sorted((output / "upgrade").glob("*.deb")), architecture=architecture)
        tree, archive = package(work, output / "packages", "archdeb-transition-source", "1.0-1", "")
        repository = tree / "usr/share/archdeb-transition/repository"
        repository.parent.mkdir(parents=True)
        shutil.move(work / "feed-v2", repository)
        keyring = tree / "usr/share/keyrings/archdeb-transition.gpg"
        keyring.parent.mkdir(parents=True)
        shutil.move(work / "publisher-key.gpg", keyring)
        write(tree / "etc/apt/sources.list.d/archdeb-transition.sources", (
            "Types: deb\n"
            "URIs: file:/usr/share/archdeb-transition/repository\n"
            "Suites: stable\n"
            "Components: main\n"
            "Signed-By: /usr/share/keyrings/archdeb-transition.gpg\n"
        ))
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
        )


def build_apt_app_update(output, architecture, *, interrupt_update=False):
    packages = output / "packages"
    packages.mkdir()
    updates = output / "upgrade"
    updates.mkdir()
    app = "archdeb-ubuntu-app-update"
    data = "archdeb-ubuntu-app-data"
    unrelated = "archdeb-ubuntu-app-unrelated"
    repository = f"/usr/share/{app}/archive"
    keyring = f"/usr/share/keyrings/{app}.gpg"
    with TemporaryDirectory(prefix="arch-deb-apt-app-fixture-") as scratch:
        work = Path(scratch)
        archives = {}
        for name, version, destination, relationships in (
            (app, "1.0-1", packages, ""),
            (data, "1.0-1", packages, ""),
            (unrelated, "1.0-1", packages, ""),
            (data, "2.0-1", updates, ""),
            (unrelated, "2.0-1", updates, ""),
            (app, "2.0-1", updates, f"Depends: {data} (= 2.0-1)\n"),
            (app, "3.0-1", updates, f"Depends: {data} (= 2.0-1)\n"),
        ):
            package_architecture = architecture if name in (app, data) else "all"
            tree, archive = package(
                work, destination, name, version, relationships, architecture=package_architecture,
            )
            write(tree / f"usr/share/{name}/payload", f"{name} {version}\n")
            if interrupt_update and name == app:
                config = f"etc/{app}.conf"
                write(tree / "DEBIAN/conffiles", f"/{config}\n")
                write(tree / config, f"publisher_default={version}\n")
            if name == app and relationships:
                postinst = f"test -s /usr/share/{data}/payload"
                if interrupt_update and version == "3.0-1":
                    postinst += """
if [ "$1" = configure ] && [ -e /tmp/archdeb-apt-app-update-interrupt ]; then
    echo 'Interrupted signed per-app APT fixture configuration.' >&2
    exit 43
fi"""
                script(tree, "postinst", postinst)
            subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
            archives[name, version] = archive

        tree, source = package(work, packages, "archdeb-ubuntu-app-source", "1.0-1", "")
        archive_root = tree / repository.lstrip("/")
        archive_root.mkdir(parents=True)
        initial = work / "initial-index"
        initial.mkdir()
        updated = work / "updated-index"
        updated.mkdir()
        published = datetime.now(timezone.utc).replace(microsecond=0) - timedelta(seconds=10)
        for position, (version, name, directory) in enumerate((
            ("2.0-1", "v2", initial), ("3.0-1", "v3", updated),
        )):
            date = published + timedelta(seconds=5 * position)
            build_feed(
                directory, directory,
                [archives[app, version], archives[data, "2.0-1"], archives[unrelated, "2.0-1"]],
                architecture=architecture, signer_home=initial / "signer" if position else None,
                published=date,
            )
            snapshot = archive_root / name
            shutil.move(directory / "feed-v2", snapshot)
            # APT's file transport reuses cached lists when the file timestamps match.
            for path in snapshot.rglob("*"):
                if path.is_file():
                    os.utime(path, (date.timestamp(), date.timestamp()))

        (archive_root / "current").symlink_to("v2", target_is_directory=True)
        trusted_key = tree / keyring.lstrip("/")
        trusted_key.parent.mkdir(parents=True)
        shutil.copyfile(initial / "publisher-key.gpg", trusted_key)
        write(tree / f"etc/apt/sources.list.d/{app}.sources", (
            "Types: deb\n"
            f"URIs: file:{repository}/current\n"
            "Suites: stable\n"
            "Components: main\n"
            f"Signed-By: {keyring}\n"
        ))
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, source], check=True)


def build_application_menu(output, *, open_with=False):
    app = "archdeb-menu-probe"
    if open_with:
        for name in ("first", "second"):
            write(output / "inputs" / name / "draft's café notes.txt", f"{name} Open With document\n")
    with TemporaryDirectory(prefix="arch-deb-application-menu-fixture-") as scratch:
        work = Path(scratch)
        for directory, version, alternate in (
            ("packages", "1.0-1", "Secondary"),
            ("upgrade", "2.0-1", "Replacement"),
        ):
            destination = output / directory
            destination.mkdir()
            tree, archive = package(work, destination, app, version, "Depends: x11-utils\n")
            entries = [
                (f"{app}.desktop", "Primary", "primary", ""),
                (f"org.archdeb.Menu{alternate}.desktop", alternate, alternate.lower(), ""),
                ("org.archdeb.MenuHidden.desktop", "Hidden", "primary", "Hidden=true\n"),
                ("org.archdeb.MenuNoDisplay.desktop", "NoDisplay", "primary", "NoDisplay=true\n"),
                ("org.archdeb.MenuTerminal.desktop", "Terminal", "primary", "Terminal=true\n"),
            ]
            if open_with:
                entries.append(("org.archdeb.MenuLaunchOnly.desktop", "Launch Only", "primary", ""))
            for entry, name, choice, flags in entries:
                placeholder = ""
                actions = ""
                if open_with and not flags:
                    flags = "MimeType=text/plain;application/x-deb;x-scheme-handler/https;\n"
                    if name != "Launch Only":
                        placeholder = " %f" if name == "Primary" else " %F"
                if not open_with and name == "Primary":
                    action_id = "new-window" if directory == "packages" else "new-replacement-window"
                    actions = (
                        f"Actions={action_id};\n\n[Desktop Action {action_id}]\n"
                        f"Name=New {alternate} Window\n"
                        f"Exec=/usr/bin/{app} action-{alternate.lower()}\n"
                    )
                write(tree / f"usr/share/applications/{entry}", (
                    "[Desktop Entry]\nType=Application\n"
                    f"Name=Arch DEB Menu {name}\nExec=/usr/bin/{app} {choice}{placeholder}\n{flags}{actions}"
                ))
            write(tree / f"usr/bin/{app}", """#!/bin/sh
set -eu
test "$(/usr/bin/id -un)" = archdeb-app
choice=$1
shift
case "$choice" in primary|secondary|replacement|action-secondary|action-replacement) ;; *) exit 1 ;; esac
umask 077
documents="$HOME/Host files"
/usr/bin/mkdir -p -- "$documents"
printf '%s\\n' "$choice" > "$documents/menu-choice.txt"
if test "$#" -gt 0; then
    {
        printf '%s\\n' "$#"
        for file do
            case "$file" in "$documents/"*) ;; *) exit 1 ;; esac
            test -f "$file"
            hash=$(/usr/bin/sha256sum < "$file")
            printf '%s\\t%s\\n' "${file##*/}" "${hash%% *}"
        done
    } > "$documents/open-with-receipt.txt"
    printf 'edited in Ubuntu\\n' >> "$1"
fi
exec /usr/bin/xmessage -title "Arch DEB menu $choice" -center "Launched $choice from the application menu."
""", 0o755)
            subprocess.run(
                ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
                check=True,
            )


def build_app_links(output):
    app = "archdeb-app-links"
    packages = output / "packages"
    packages.mkdir()
    with TemporaryDirectory(prefix="arch-deb-app-links-fixture-") as scratch:
        tree, archive = package(Path(scratch), packages, app, "1.0-1", "Depends: x11-utils\n")
        applications = tree / "usr/share/applications"
        write(applications / f"{app}.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB Link Fixture\n"
            f"Exec=/usr/bin/{app} main\n"
        ))
        write(applications / "org.archdeb.FixtureLink.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB Fixture Link Handler\n"
            f"Exec=/usr/bin/{app} handle %U\nNoDisplay=true\n"
            "MimeType=x-scheme-handler/archdeb-fixture-link;x-scheme-handler/archdeb-fixture-other;"
            "x-scheme-handler/https;\n"
        ))
        write(tree / f"usr/bin/{app}", """#!/bin/sh
set -eu
test "$(/usr/bin/id -un)" = archdeb-app
case "${1-}" in
    main)
        test "$#" -eq 1
        exec /usr/bin/xmessage -title 'Arch DEB app-link main' -center 'Fixture app'
        ;;
    handle)
        test "$#" -eq 2
        umask 077
        documents="$HOME/Host files"
        /usr/bin/mkdir -p -- "$documents"
        printf '%s\\n' "$2" >> "$documents/app-links.log"
        exec /usr/bin/xmessage -title 'Arch DEB app-link received' -center 'Received one link'
        ;;
    *) exit 1 ;;
esac
""", 0o755)
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True,
        )


def build_desktop_activation(output):
    packages = output / "packages"
    packages.mkdir()
    with TemporaryDirectory(prefix="arch-deb-activation-") as scratch:
        tree, archive = package(
            Path(scratch), packages, "archdeb-desktop-activation", "1.0-1", "Depends: python3-gi\n",
        )
        applications = tree / "usr/share/applications"
        services = tree / "usr/share/dbus-1/services"
        for app, settings in (
            ("DesktopActivation", "MimeType=text/plain;\n"),
            ("ActivationLink", "NoDisplay=true\nMimeType=x-scheme-handler/archdeb-fixture;\n"),
            ("MissingActivation", "Exec=/usr/lib/archdeb-desktop-activation/direct fallback\n"),
        ):
            app_id = f"org.archdeb.{app}"
            write(applications / f"{app_id}.desktop", (
                f"[Desktop Entry]\nType=Application\nName={app}\nDBusActivatable=true\n{settings}"
            ))
            if app != "MissingActivation":
                write(services / f"{app_id}.service", (
                    f"[D-BUS Service]\nName={app_id}\n"
                    f"Exec=/usr/bin/python3 -I /usr/lib/archdeb-desktop-activation/service.py {app_id}\n"
                ))
        write(applications / "org.archdeb.DirectActivation.desktop", (
            "[Desktop Entry]\nType=Application\nName=Direct launcher\nMimeType=text/plain;\n"
            'Exec=/usr/lib/archdeb-desktop-activation/direct "two words" %% %k %F\n'
        ))
        write(tree / "usr/lib/archdeb-desktop-activation/direct", """#!/usr/bin/python3
import json
import sys
from pathlib import Path

Path.home().joinpath("direct-activation.json").write_text(json.dumps(sys.argv[1:]) + "\\n")
""", 0o755)
        write(tree / "usr/lib/archdeb-desktop-activation/service.py", """import json
import os
import sys
from pathlib import Path

import gi
gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

app_id = sys.argv[1]
node = Gio.DBusNodeInfo.new_for_xml('''<node><interface name="org.freedesktop.Application">
  <method name="Activate"><arg type="a{sv}" direction="in"/></method>
  <method name="Open"><arg type="as" direction="in"/><arg type="a{sv}" direction="in"/></method>
</interface></node>''')

def called(_bus, _sender, _path, _interface, method, parameters, invocation):
    uris = parameters.unpack()[0] if method == "Open" else []
    paths = [Gio.File.new_for_uri(uri).get_path() for uri in uris if uri.startswith("file:")]
    record = {"app": app_id, "method": method, "uris": uris, "paths": paths,
              "data": [Path(path).read_text() for path in paths],
              "session": os.environ["XDG_SESSION_TYPE"], "uid": os.getuid()}
    with Path.home().joinpath("desktop-activation.jsonl").open("a") as receipt:
        receipt.write(json.dumps(record) + "\\n")
    invocation.return_value(GLib.Variant("()", ()))

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
bus.register_object("/" + app_id.replace(".", "/"), node.interfaces[0], called, None, None)
reply = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                      "RequestName", GLib.Variant("(su)", (app_id, 0)), None,
                      Gio.DBusCallFlags.NONE, 10000, None)
assert reply.unpack() == (1,), reply
GLib.MainLoop().run()
""")
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)


def build_terminal_app(output):
    app = "archdeb-terminal-fixture"
    packages = output / "packages"
    packages.mkdir()
    with TemporaryDirectory(prefix="arch-deb-terminal-fixture-") as scratch:
        tree, archive = package(Path(scratch), packages, app, "1.0-1", "")
        workdir = f"/usr/share/{app}/Working directory"
        write(tree / workdir.lstrip("/") / "fixture.txt", "Declared working directory\n")
        write(tree / f"usr/share/applications/{app}.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB Terminal Fixture\nTerminal=true\n"
            f"Path={workdir}\n"
            f"Exec=/usr/bin/{app} \"two words\" \"apostrophe's value\" \"semi;colon\" 100%%\n"
        ))
        write(tree / f"usr/bin/{app}", """#!/bin/sh
set -eu
test "$(/usr/bin/id -un)" = archdeb-app
test -t 0
test -t 1
test "$#" -eq 4
test -f fixture.txt
umask 077
documents="$HOME/Host files"
/usr/bin/mkdir -p -- "$documents"
{
    /usr/bin/id -un
    /usr/bin/pwd
    /usr/bin/tty
    printf '%s\\n' "$@"
} > "$documents/terminal-argv.txt"
printf '%s\\n' 'Enter a line for the Arch DEB terminal fixture:'
IFS= read -r response
printf '%s\\n' "$response" > "$documents/terminal-input.txt"
""", 0o755)
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True,
        )


def build_reinstall(output):
    app = "archdeb-reinstall-app"
    config = "etc/archdeb-reinstall.conf"
    packages = output / "packages"
    upgrade = output / "upgrade"
    packages.mkdir()
    upgrade.mkdir()
    with TemporaryDirectory(prefix="arch-deb-reinstall-fixture-") as scratch:
        work = Path(scratch)
        for destination, version in ((packages, "1.0-1"), (upgrade, "2.0-1")):
            tree, archive = package(work, destination, app, version, "Depends: x11-utils\n")
            write(tree / "DEBIAN/conffiles", f"/{config}\n")
            write(tree / config, f"setting=publisher-{version}\n")
            script(tree, "postinst", """if [ "$1" = configure ]; then
    evidence=/var/lib/archdeb-reinstall
    mkdir -p "$evidence"
    printf '%s\\n' "$*" >> "$evidence/configure"
    test ! -e "$evidence/fail-configure"
fi""")
            write(tree / f"usr/bin/{app}", (
                "#!/bin/sh\n"
                "if [ \"${1-}\" = --gui ]; then\n"
                "    exec /usr/bin/xmessage -title 'Arch DEB reinstall fixture' -center 'The repaired app opened.'\n"
                "fi\n"
                f"printf '%s\\n' 'restored payload {version}'\n"
            ), 0o755)
            write(tree / f"usr/share/applications/{app}.desktop", (
                "[Desktop Entry]\nType=Application\nName=Arch DEB Reinstall Fixture\n"
                f"Exec=/usr/bin/{app} --gui\n"
            ))
            subprocess.run(
                ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
                check=True,
            )
        tree, archive = package(work, packages, "archdeb-reinstall-neighbor", "1.0-1", "")
        write(tree / "usr/share/archdeb-reinstall-neighbor/payload", "unchanged neighbor\n")
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
        )


def build_saved_configuration(output):
    packages = output / "packages"
    upgrade = output / "upgrade"
    packages.mkdir()
    upgrade.mkdir()
    removed = "archdeb-config-removed"
    with TemporaryDirectory(prefix="arch-deb-saved-configuration-fixture-") as scratch:
        work = Path(scratch)
        for destination, name, version in (
            (packages, removed, "1.0-1"),
            (packages, "archdeb-config-neighbor", "1.0-1"),
            (packages, "archdeb-config-installed", "1.0-1"),
            (upgrade, removed, "2.0-1"),
        ):
            tree, archive = package(work, destination, name, version, "")
            write(tree / "DEBIAN/conffiles", f"/etc/{name}.conf\n")
            write(tree / f"etc/{name}.conf", f"setting=publisher-{version}\n")
            write(tree / f"usr/share/{name}/payload", f"installed payload {version}\n")
            script(tree, "postinst", f"""if [ "$1" = configure ]; then
    mkdir -p /var/lib/{name} /var/lib/archdeb-config-qa
    printf '%s\\n' '{version} generated data' > /var/lib/{name}/system-data
fi""")
            script(tree, "postrm", f"""case "$1" in
    remove) printf '%s\\n' 'remove {name}' >> /var/lib/archdeb-config-qa/trace ;;
    purge)
        test ! -e /var/lib/{name}/fail-purge
        rm -f /var/lib/{name}/system-data
        printf '%s\\n' 'purge {name}' >> /var/lib/archdeb-config-qa/trace
        ;;
esac""")
            subprocess.run(
                ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
                check=True,
            )


def build_repeated_recovery(output):
    name = "archdeb-repeated-recovery"
    packages = output / "packages"
    packages.mkdir()
    with TemporaryDirectory(prefix="arch-deb-repeated-recovery-") as scratch:
        tree, archive = package(Path(scratch), packages, name, "1.0-1", "Depends: x11-utils\n")
        write(tree / "DEBIAN/conffiles", f"/etc/{name}.conf\n")
        write(tree / f"etc/{name}.conf", "setting=publisher\n")
        script(tree, "preinst", f"test ! -e /var/lib/{name}/fail-preinst || exit 17")
        script(tree, "postinst", f"""if [ "$1" = configure ]; then
    evidence=/var/lib/{name}
    mkdir -p "$evidence"
    printf '%s\\n' "$*" >> "$evidence/configure"
    test ! -e "$evidence/fail-configure" || exit 18
fi""")
        script(tree, "postrm", f"""if [ "$1" = remove ]; then
    test ! -e /var/lib/{name}/fail-remove || exit 23
fi""")
        write(tree / f"usr/bin/{name}", (
            "#!/bin/sh\n"
            "if [ \"${1-}\" = --gui ]; then\n"
            "    exec /usr/bin/xmessage -title 'Arch DEB repeated recovery fixture' -center 'The recovered app opened.'\n"
            "fi\n"
            "printf '%s\\n' 'restored repeated recovery payload 1.0-1'\n"
        ), 0o755)
        write(tree / f"usr/share/applications/{name}.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB Repeated Recovery Fixture\n"
            f"Exec=/usr/bin/{name} --gui\n"
        ))
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
        )


def build_multiarch_dependency(output, architecture):
    packages = output / "packages"
    packages.mkdir()
    name = "archdeb-multiarch-dependency"
    foreign, interpreter, library_directory = {
        "amd64": ("i386", "/lib/ld-linux.so.2", "i386-linux-gnu"),
        "arm64": ("armhf", "/lib/ld-linux-armhf.so.3", "arm-linux-gnueabihf"),
    }[architecture]
    with TemporaryDirectory(prefix="arch-deb-multiarch-fixture-") as scratch:
        tree, archive = package(
            Path(scratch), packages, name, "1.0-1", f"Depends: zlib1g:{foreign}\n",
            architecture=architecture,
        )
        write(
            tree / f"usr/bin/{name}",
            "#!/bin/sh\n"
            f"exec {interpreter} --list /usr/lib/{library_directory}/libz.so.1\n",
            0o755,
        )
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
        )


def build_armhf_app(output):
    packages = output / "packages"
    packages.mkdir()
    name = "archdeb-armhf-probe"
    with TemporaryDirectory(prefix="arch-deb-armhf-app-") as scratch:
        work = Path(scratch)
        tree, archive = package(work, packages, name, "1.0-1", "Depends: zlib1g\n", architecture="armhf")
        executable = tree / f"usr/lib/{name}/elf32-probe"
        executable.parent.mkdir(parents=True)
        source = work / "probe.S"
        write(source, """    .syntax unified
    .arm
    .eabi_attribute 28, 1
    .text
    .global _start
    .type _start, %function
_start:
    mov r0, #1
    adr r1, message
    adr r2, message_end
    sub r2, r2, r1
    mov r7, #4
    svc #0
    mov r0, #0
    mov r7, #1
    svc #0
message:
    .ascii "Executed a 32-bit ARM Linux program\\n"
message_end:
""")
        subprocess.run([
            "clang", "--target=arm-linux-gnueabihf", "-march=armv7-a", "-marm",
            "-mfloat-abi=hard", "-fuse-ld=lld", "-static", "-nostdlib", "-Wl,--entry=_start",
            source, "-o", executable,
        ], check=True)
        write(tree / f"usr/bin/{name}", """#!/bin/sh
set -eu
/usr/lib/archdeb-armhf-probe/elf32-probe
/lib/ld-linux-armhf.so.3 --list /usr/lib/arm-linux-gnueabihf/libz.so.1
if test -t 0; then
    test "$(/usr/bin/id -un)" = archdeb-app
    umask 077
    documents="$HOME/Host files"
    /usr/bin/mkdir -p -- "$documents"
    printf '%s\\n' 'Enter a line for the armhf fixture:'
    IFS= read -r response
    printf '%s\\n' "$response" > "$documents/armhf-terminal-input.txt"
fi
""", 0o755)
        write(tree / f"usr/share/applications/{name}.desktop", (
            "[Desktop Entry]\nType=Application\nName=Arch DEB armhf Fixture\n"
            f"Exec=/usr/bin/{name}\nTerminal=true\n"
        ))
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--architecture", choices=["amd64", "arm64"], help="native architecture for upgrade and mixed-architecture fixtures (default: amd64)")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--wayland", action="store_true", help="build the graphical Wayland fixture")
    modes.add_argument("--transitions", action="store_true", help="build the package replacement fixture")
    modes.add_argument("--environment-upgrade", action="store_true", help="build a signed APT upgrade fixture")
    modes.add_argument("--environment-archive-recovery", action="store_true", help="build a signed environment upgrade with an interruptible second app")
    modes.add_argument("--apt-app-update", action="store_true", help="build a signed per-application APT update fixture")
    modes.add_argument("--application-menu", action="store_true", help="build the application-menu fixture")
    modes.add_argument("--open-with", action="store_true", help="build the file-manager Open With fixture")
    modes.add_argument("--app-links", action="store_true", help="build the custom application URL handler fixture")
    modes.add_argument("--desktop-activation", action="store_true", help="build the D-Bus desktop activation fixture")
    modes.add_argument("--terminal-app", action="store_true", help="build the interactive terminal application fixture")
    modes.add_argument("--reinstall", action="store_true", help="build the installed package reinstall fixture")
    modes.add_argument("--saved-configuration", action="store_true", help="build the removed package configuration fixture")
    modes.add_argument("--repeated-recovery", action="store_true", help="build the repeated package recovery fixture")
    modes.add_argument("--multiarch-dependency", action="store_true", help="build a native package that requires a 32-bit Ubuntu library")
    modes.add_argument("--armhf-app", action="store_true", help="build a 32-bit ARM terminal app with an actual hard-float ELF probe")
    parser.add_argument("--interrupt-update", action="store_true", help="allow the signed per-app v3 update to stop during configuration")
    args = parser.parse_args()
    if args.architecture and not (
        args.environment_upgrade or args.environment_archive_recovery
        or args.apt_app_update or args.multiarch_dependency
    ):
        parser.error("--architecture requires an upgrade fixture or --multiarch-dependency")
    if args.interrupt_update and not args.apt_app_update:
        parser.error("--interrupt-update requires --apt-app-update")
    destination = args.directory.resolve()
    destination.mkdir()
    if args.wayland:
        build_wayland(destination)
    elif args.transitions:
        build_transitions(destination)
    elif args.environment_upgrade:
        build_environment_upgrade(destination, args.architecture or "amd64")
    elif args.environment_archive_recovery:
        build_environment_upgrade(destination, args.architecture or "amd64", archive_recovery=True)
    elif args.apt_app_update:
        build_apt_app_update(
            destination, args.architecture or "amd64", interrupt_update=args.interrupt_update,
        )
    elif args.application_menu:
        build_application_menu(destination)
    elif args.open_with:
        build_application_menu(destination, open_with=True)
    elif args.app_links:
        build_app_links(destination)
    elif args.desktop_activation:
        build_desktop_activation(destination)
    elif args.terminal_app:
        build_terminal_app(destination)
    elif args.reinstall:
        build_reinstall(destination)
    elif args.saved_configuration:
        build_saved_configuration(destination)
    elif args.repeated_recovery:
        build_repeated_recovery(destination)
    elif args.multiarch_dependency:
        build_multiarch_dependency(destination, args.architecture or "amd64")
    elif args.armhf_app:
        build_armhf_app(destination)
    else:
        with TemporaryDirectory(prefix="arch-deb-fixture-") as scratch:
            build_fixture(Path(scratch), destination)
