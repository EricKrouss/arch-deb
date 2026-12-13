"""Build and serve a disposable signed third-party publisher feed."""

import argparse
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime, parsedate_to_datetime
import http.server
from pathlib import Path
import shutil
import ssl
import subprocess
from tempfile import TemporaryDirectory

from ubuntu_fixture import build_feed, package, script, write


PACKAGE = "archdeb-custom-publisher"
LEGACY = "archdeb-custom-publisher-legacy"
COMPANION = "archdeb-publisher-companion"
RUNTIME = "archdeb-publisher-runtime"
SHADOW = "archdeb-publisher-shadow"
HOST = "127.0.0.1"
PORT = 18443
SNAPSHOTS = ("feed-v1", "feed-v2", "feed-tampered")
INTERRUPT_UPGRADE = "/tmp/archdeb-interrupt-signed-upgrade"


def build_archive(
    work, output, version, message, hint_port=None, *, conflicts=None, interrupt_configure=False
):
    output.mkdir()
    relationships = "Depends: libc6\n"
    if conflicts:
        relationships += f"Conflicts: {conflicts}\nReplaces: {conflicts}\n"
    tree, archive = package(work, output, PACKAGE, version, relationships)
    payload = f"/usr/share/{PACKAGE}/installed-payload"
    write(tree / payload.lstrip("/"), f"{message}\n")
    postinst = f"test -s {payload}"
    if interrupt_configure:
        postinst += (
            f'\nif [ "$1" = configure ] && [ -e {INTERRUPT_UPGRADE} ]; then\n'
            "    echo 'Interrupted signed upgrade fixture configuration.' >&2\n"
            "    exit 42\n"
            "fi"
        )
    script(tree, "postinst", postinst)
    if hint_port is not None:
        write(tree / "etc/apt/sources.list.d/archdeb-fixture.sources", (
            f"Types: deb\nURIs: https://{HOST}:{hint_port}\nSuites: stable\n"
            "Components: main\nSigned-By: /usr/share/keyrings/archdeb-fixture.gpg\n"
        ))
    subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
    return archive


def certificate(work, output, *, ca_name="Arch DEB test CA"):
    ca = output / "ca.pem"
    server_key = output / "server-key.pem"
    signing_key = work / "ca-key.pem"
    request = work / "server.csr"
    extensions = work / "tls.ext"
    write(extensions, f"subjectAltName = IP:{HOST}\nextendedKeyUsage = serverAuth\n")
    openssl = ["openssl"]
    subprocess.run(openssl + [
        "req", "-x509", "-newkey", "rsa:2048", "-noenc", "-days", "1",
        "-subj", f"/CN={ca_name}", "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-keyout", signing_key,
        "-out", ca,
    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    subprocess.run(openssl + [
        "req", "-newkey", "rsa:2048", "-noenc", "-subj", f"/CN={HOST}",
        "-keyout", server_key, "-out", request,
    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    subprocess.run(openssl + [
        "x509", "-req", "-in", request, "-CA", ca, "-CAkey", signing_key,
        "-days", "1", "-extfile", extensions, "-out", output / "server-cert.pem",
    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def build(output, port, *, interrupt_upgrade=False):
    output.mkdir()
    with TemporaryDirectory(prefix="arch-deb-publisher-fixture-") as scratch:
        work = Path(scratch)
        archives = [
            build_archive(work / "old", output / "packages", "1.0-1", "signed original"),
            build_archive(
                work / "new", output / "upgrade", "2.0-1", "signed upgrade",
                conflicts=LEGACY, interrupt_configure=interrupt_upgrade,
            ),
        ]
        legacy, legacy_archive = package(work, output / "packages", LEGACY, "1.0-1", "")
        write(legacy / f"usr/share/{LEGACY}/installed-payload", "legacy helper\n")
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", legacy, legacy_archive], check=True)
        build_archive(work / "changed", output / "tampered", "1.0-1", "changed bytes")
        build_archive(work / "hint", output / "hint", "1.0-1", "unapproved source hint", port)
        build_feed(work, output, archives)
        publish_key(work, output)
        certificate(work, output)


def publish_key(work, output):
    exported_key = output / "publisher-key.gpg"
    feed_key = output / "feed-v2" / exported_key.name
    shutil.move(exported_key, feed_key)
    fields = subprocess.check_output([
        "gpg", "--batch", "--no-autostart", "--homedir", work / "signer",
        "--with-colons", "--show-keys", feed_key,
    ], text=True)
    fingerprint = next(line.split(":")[9] for line in fields.splitlines() if line.startswith("fpr:"))
    write(output / "publisher-fingerprint", f"{fingerprint}\n")
    return fingerprint


def build_dependency_archives(
    work, output, version, *, names=(PACKAGE, COMPANION, RUNTIME), label="publisher",
    recommendation=SHADOW, interrupt_companion=False,
):
    output.mkdir()
    archives = []
    app, companion, runtime = names
    for name, role, dependency in (
        (app, "app", f"{companion} (>= {version})"),
        (companion, "companion", f"{runtime} (>= {version})"),
        (runtime, "runtime", "bash (>= 5.0)"),
    ):
        relationships = f"Depends: {dependency}\n"
        if interrupt_companion and name == app:
            relationships = f"Depends: {dependency}, x11-utils\n"
        if name == runtime:
            relationships += f"Recommends: {recommendation}\n"
        tree, archive = package(work, output, name, version, relationships)
        payload = f"/usr/share/{name}/installed-payload"
        write(tree / payload.lstrip("/"), f"{label} {role} {version}\n")
        checks = [f"test -s {payload}"]
        if name == app:
            checks.append(f"test -s /usr/share/{companion}/installed-payload")
            graphical = ""
            if interrupt_companion:
                graphical = (
                    "if [ \"${1-}\" = --gui ]; then\n"
                    "    exec /usr/bin/xmessage -title 'Arch DEB signed companion fixture' -center 'Publisher app and dependencies started.'\n"
                    "fi\n"
                )
                write(tree / f"usr/share/applications/{app}.desktop", (
                    "[Desktop Entry]\nType=Application\nName=Arch DEB Signed Companion Fixture\n"
                    f"Exec=/usr/bin/{app} --gui\n"
                ))
            write(tree / f"usr/bin/{app}", (
                "#!/bin/sh\nset -eu\n"
                f"{graphical}"
                f"exec /usr/bin/cat {payload} /usr/share/{companion}/installed-payload "
                f"/usr/share/{runtime}/installed-payload\n"
            ), 0o755)
        if name == companion:
            checks.append(f"test -s /usr/share/{runtime}/installed-payload")
            if interrupt_companion:
                checks.append("test ! -e /var/lib/archdeb-companion-recovery/fail-configure || exit 42")
        script(tree, "postinst", "\n".join(checks))
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
        archives.append(archive)
    return archives


def build_dependencies(output, port, *, interrupt_companion=False):
    output.mkdir()
    with TemporaryDirectory(prefix="arch-deb-publisher-dependencies-") as scratch:
        work = Path(scratch)
        initial = build_dependency_archives(
            work, output / "packages", "1.0-1", interrupt_companion=interrupt_companion,
        )
        upgrade = build_dependency_archives(
            work, output / "upgrade", "2.0-1", interrupt_companion=interrupt_companion,
        )
        if interrupt_companion:
            seed = output / "seed"
            seed.mkdir()
            tree, archive = package(work, seed, "archdeb-companion-recovery-seed", "1.0-1", "")
            write(tree / "usr/share/archdeb-companion-recovery/seed", "disposable environment seed\n")
            subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
        distro_collision = work / "distro-collision"
        distro_collision.mkdir()
        tree, collision = package(work, distro_collision, "bash", "9999.1-1", "", architecture="amd64")
        write(tree / "usr/share/archdeb-publisher-fixture/bash-collision", "publisher supplied bash\n")
        script(tree, "preinst", (
            "printf '%s\\n' 'The signed test publisher bash must never be selected.' >&2\n"
            "exit 1"
        ))
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, collision], check=True)
        tree, shadow = package(work, distro_collision, SHADOW, "1.0-1", "Provides: bash\nReplaces: bash\n")
        write(tree / "usr/share/archdeb-publisher-fixture/bash-shadow", "publisher claims to replace bash\n")
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, shadow], check=True)

        build_feed(work, output, [*initial, collision, shadow])
        fingerprint = publish_key(work, output)
        initial_feed = output / "feed-v1"
        updated_feed = output / "feed-v2"
        updated_feed.rename(initial_feed)
        updated_work = work / "updated"
        updated_work.mkdir()
        build_feed(updated_work, updated_work, [*initial, *upgrade, collision, shadow])
        shutil.move(updated_work / "feed-v2", updated_feed)
        shutil.copyfile(initial_feed / "publisher-key.gpg", updated_feed / "publisher-key.gpg")
        distribution = updated_feed / "dists/stable"
        release = distribution / "Release"
        original = (initial_feed / "dists/stable/Release").read_text()
        initial_date = next(line for line in original.splitlines() if line.startswith("Date: "))
        updated = release.read_text()
        updated_date = next(line for line in updated.splitlines() if line.startswith("Date: "))
        first = parsedate_to_datetime(initial_date.removeprefix("Date: "))
        if parsedate_to_datetime(updated_date.removeprefix("Date: ")) <= first:
            date = format_datetime(first + timedelta(seconds=1), usegmt=True)
            write(release, updated.replace(updated_date, f"Date: {date}", 1))
        signer = work / "signer"
        try:
            subprocess.run([
                "gpg", "--batch", "--yes", "--homedir", signer, "--local-user", fingerprint,
                "--output", distribution / "InRelease", "--clearsign", release,
            ], check=True)
        finally:
            subprocess.run(["gpgconf", "--homedir", signer, "--kill", "gpg-agent"], check=False)

        tampered = output / "feed-tampered"
        shutil.copytree(updated_feed, tampered)
        with (tampered / f"pool/{COMPANION}_2.0-1_all.deb").open("r+b") as archive:
            if archive.read(8) != b"!<arch>\n":
                raise ValueError("Expected a Debian ar archive")
            # Change the first member's ar timestamp without changing its size or payload.
            archive.seek(16, 1)
            timestamp_digit = archive.read(1)
            if not timestamp_digit.isdigit():
                raise ValueError("Expected an ar timestamp")
            archive.seek(-1, 1)
            archive.write(b"2" if timestamp_digit == b"1" else b"1")
        write(output / "publisher-url", f"https://{HOST}:{port}\n")
        certificate(work, output)


def build_batch_dependencies(output, first_port, second_port, architecture):
    output.mkdir()
    version = "1.0-1"
    alpha = "archdeb-batch-alpha"
    shared = "archdeb-batch-shared"
    with TemporaryDirectory(prefix="arch-deb-batch-publisher-") as scratch:
        work = Path(scratch)
        for label, port in (("alpha", first_port), ("beta", second_port)):
            directory = output / label
            directory.mkdir()
            publisher = work / label
            publisher.mkdir()
            app = f"archdeb-batch-{label}"
            archives = build_dependency_archives(
                publisher, directory / "packages", version,
                names=(app, f"{app}-companion", f"{app}-runtime"),
                label=label, recommendation=shared,
            )
            extra = publisher / "extra-packages"
            extra.mkdir()
            tree, archive = package(publisher, extra, shared, version, "")
            write(tree / f"usr/share/{shared}/publisher", f"{label} shared payload\n")
            subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
            archives.append(archive)
            if label == "beta":
                tree, archive = package(publisher, extra, alpha, version, "")
                write(tree / f"usr/share/{alpha}/installed-payload", "different alpha bytes signed by beta\n")
                subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
                archives.append(archive)
            build_feed(publisher, directory, archives, architecture=architecture)
            publish_key(publisher, directory)
            write(directory / "publisher-url", f"https://{HOST}:{port}\n")
            certificate(publisher, directory, ca_name=f"Arch DEB batch {label} test CA")

        local = output / "local"
        local.mkdir()
        name = "archdeb-batch-local"
        tree, archive = package(work, local, name, version, "")
        write(tree / f"usr/bin/{name}", "#!/bin/sh\nprintf '%s\\n' 'ordinary local file 1.0-1'\n", 0o755)
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)


def build_multiarch_dependencies(output, port, native_architecture):
    output.mkdir()
    app = "archdeb-multiarch-publisher"
    bridge = f"{app}-bridge"
    runtime = f"{app}-runtime"
    foreign_architecture = {"amd64": "i386", "arm64": "armhf"}[native_architecture]
    with TemporaryDirectory(prefix="arch-deb-multiarch-publisher-") as scratch:
        work = Path(scratch)

        def archives(directory, version):
            directory.mkdir()
            result = []
            for name, architecture, relationships in (
                (app, "all", f"Depends: {bridge} (= {version}), libc6:{foreign_architecture}\n"),
                (bridge, native_architecture, f"Depends: {runtime}:{foreign_architecture} (= {version})\n"),
                (runtime, foreign_architecture, f"Multi-Arch: same\nDepends: zlib1g:{foreign_architecture}\n"),
            ):
                tree, archive = package(work, directory, name, version, relationships, architecture=architecture)
                payload = f"/usr/share/{name}/version"
                write(tree / payload.lstrip("/"), f"{name} {architecture} {version}\n")
                if name == app:
                    write(tree / f"usr/bin/{app}", (
                        "#!/bin/sh\n"
                        f"exec /usr/bin/cat {payload} /usr/share/{bridge}/version "
                        f"/usr/share/{runtime}/version\n"
                    ), 0o755)
                if name == bridge:
                    script(tree, "postinst", f"test -s /usr/share/{runtime}/version")
                subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
                result.append(archive)
            return result

        v1 = archives(output / "packages", "1.0-1")
        v2 = archives(output / "upgrade", "2.0-1")
        extra = work / "extra"
        extra.mkdir()
        tree, collision = package(
            work, extra, "zlib1g", "9999.1-1", "Multi-Arch: same\n", architecture=foreign_architecture,
        )
        script(tree, "preinst", f"echo 'The publisher must not supply Ubuntu zlib1g:{foreign_architecture}.' >&2\nexit 1")
        subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, collision], check=True)

        published = datetime.now(timezone.utc) - timedelta(seconds=1)
        signer = work / "signer"
        for index, (snapshot, candidates) in enumerate((("feed-v1", v1), ("feed-v2", [*v1, *v2]))):
            native = work / f"native-{index}"
            foreign = work / f"foreign-{index}"
            native.mkdir()
            foreign.mkdir()
            suffix = f"_{foreign_architecture}.deb"
            native_archives = [path for path in candidates if not path.name.endswith(suffix)]
            foreign_archives = [path for path in candidates if path.name.endswith(suffix)]
            date = published + timedelta(seconds=index)
            build_feed(work, native, native_archives, architecture=native_architecture,
                       signer_home=signer if index else None, published=date)
            build_feed(work, foreign, [*foreign_archives, collision], architecture=foreign_architecture,
                       signer_home=signer, published=date)

            feed = native / "feed-v2"
            distribution = feed / "dists/stable"
            foreign_feed = foreign / "feed-v2"
            foreign_distribution = foreign_feed / "dists/stable"
            foreign_index = f"main/binary-{foreign_architecture}"
            shutil.move(foreign_distribution / foreign_index, distribution / foreign_index)
            for archive in (foreign_feed / "pool").iterdir():
                shutil.move(archive, feed / "pool" / archive.name)
            release = distribution / "Release"
            foreign_hashes = (foreign_distribution / "Release").read_text().split("SHA256:\n", 1)[1]
            write(release, release.read_text().replace(
                f"Architectures: {native_architecture}\n",
                f"Architectures: {native_architecture} {foreign_architecture}\n",
            ) + foreign_hashes)
            subprocess.run([
                "gpg", "--batch", "--yes", "--homedir", signer,
                "--output", distribution / "InRelease", "--clearsign", release,
            ], check=True)
            fingerprint = publish_key(work, native)
            shutil.move(feed, output / snapshot)
        subprocess.run(["gpgconf", "--homedir", signer, "--kill", "gpg-agent"], check=False)
        write(output / "publisher-fingerprint", f"{fingerprint}\n")
        write(output / "publisher-url", f"https://{HOST}:{port}\n")
        certificate(work, output)


def build_architecture_transition(output, port, native_architecture):
    output.mkdir()
    name = "archdeb-publisher-architecture"
    config = f"etc/{name}.conf"
    versions = (("1.0-1", "all"), ("2.0-1", native_architecture), ("3.0-1", "all"))
    with TemporaryDirectory(prefix="arch-deb-publisher-architecture-") as scratch:
        work = Path(scratch)
        packages = output / "packages"
        packages.mkdir()
        signer = work / "signer"
        date = datetime.now(timezone.utc) - timedelta(seconds=len(versions))
        archives = []
        for index, (version, architecture) in enumerate(versions):
            tree, archive = package(work, packages, name, version, "", architecture=architecture)
            write(tree / "DEBIAN/conffiles", f"/{config}\n")
            write(tree / config, f"publisher_default={version}\n")
            write(tree / f"usr/bin/{name}", (
                "#!/bin/sh\nset -eu\n"
                f"printf '%s\\n' '{version} {architecture}'\n"
                f"exec /usr/bin/cat /{config}\n"
            ), 0o755)
            write(tree / f"usr/share/applications/{name}.desktop", (
                "[Desktop Entry]\nType=Application\nName=Arch DEB Publisher Architecture Fixture\n"
                f"Exec=/usr/bin/{name}\n"
            ))
            subprocess.run(["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive], check=True)
            archives.append(archive)
            snapshot = work / f"snapshot-{index + 1}"
            snapshot.mkdir()
            build_feed(work, snapshot, archives, architecture=native_architecture,
                       signer_home=signer if index else None, published=date + timedelta(seconds=index))
            fingerprint = publish_key(work, snapshot)
            shutil.move(snapshot / "feed-v2", output / f"snapshot-v{index + 1}")
        (output / "feed-v2").symlink_to("snapshot-v1", target_is_directory=True)
        write(output / "publisher-fingerprint", f"{fingerprint}\n")
        write(output / "publisher-url", f"https://{HOST}:{port}\n")
        certificate(work, output)


def serve(directory, port, snapshot="feed-v2"):
    feed = directory / snapshot
    if not feed.is_dir():
        raise FileNotFoundError(feed)
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(directory / "server-cert.pem", directory / "server-key.pem")

    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=feed, **kwargs)

    with http.server.ThreadingHTTPServer((HOST, port), Handler) as server:
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        print(f"Listening on https://{HOST}:{port}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=[
        "build", "build-dependencies", "build-batch-dependencies", "build-multiarch-dependencies",
        "build-architecture-transition", "serve",
    ])
    parser.add_argument("directory", type=Path)
    parser.add_argument("--port", type=int, default=PORT)
    parser.add_argument("--second-port", type=int, help="second publisher port for build-batch-dependencies")
    parser.add_argument("--architecture", choices=("amd64", "arm64"), help="native APT index architecture for batch and architecture fixtures (default: amd64)")
    parser.add_argument("--snapshot", choices=SNAPSHOTS, default="feed-v2")
    parser.add_argument(
        "--interrupt-upgrade", action="store_true",
        help="let the signed v2 fixture stop in postinst when the scratch sentinel exists",
    )
    parser.add_argument(
        "--interrupt-companion", action="store_true",
        help="let the signed dependency stop in postinst when the scratch sentinel exists",
    )
    args = parser.parse_args()
    if args.architecture is not None and args.action not in (
        "build-batch-dependencies", "build-multiarch-dependencies", "build-architecture-transition",
    ):
        parser.error("--architecture requires a batch or architecture fixture")
    if args.interrupt_upgrade and args.action != "build":
        parser.error("--interrupt-upgrade requires build")
    if args.interrupt_companion and args.action != "build-dependencies":
        parser.error("--interrupt-companion requires build-dependencies")
    if args.action == "build":
        build(args.directory.resolve(), args.port, interrupt_upgrade=args.interrupt_upgrade)
    elif args.action == "build-dependencies":
        build_dependencies(args.directory.resolve(), args.port, interrupt_companion=args.interrupt_companion)
    elif args.action == "build-batch-dependencies":
        second_port = args.port + 1 if args.second_port is None else args.second_port
        if not (0 < args.port <= 65535 and 0 < second_port <= 65535 and args.port != second_port):
            parser.error("batch publishers require two different valid ports")
        build_batch_dependencies(args.directory.resolve(), args.port, second_port, args.architecture or "amd64")
    elif args.action == "build-multiarch-dependencies":
        build_multiarch_dependencies(args.directory.resolve(), args.port, args.architecture or "amd64")
    elif args.action == "build-architecture-transition":
        build_architecture_transition(args.directory.resolve(), args.port, args.architecture or "amd64")
    else:
        serve(args.directory.resolve(), args.port, args.snapshot)
