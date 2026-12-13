"""Build packages for the disposable Ubuntu configuration tests."""

import argparse
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory


CONTROL = """Package: archdeb-interactive-prompt
Version: {version}.0-1
Architecture: all
Maintainer: Arch DEB QA <fixture@archdeb.invalid>
Description: Disposable installer prompt regression fixture
Depends: debconf, x11-utils, xdotool, xclip
"""

TEMPLATES = """Template: archdeb-interactive-prompt/token
Type: string
Default: default-unused
Description: Which text should the fixture store?
 Enter a test phrase for the package installation.
"""

POSTINST = r"""#!/bin/sh
set -e
. /usr/share/debconf/confmodule
if [ "$1" = configure ]; then
    install -d -m 0755 /var/lib/archdeb-interactive
    if [ @VERSION@ = 1 ]; then
        db_title "Arch DEB interactive QA"
        db_fset archdeb-interactive-prompt/token seen false
        db_input high archdeb-interactive-prompt/token || [ "$?" -eq 30 ]
        printf '%s\n' "${DEBIAN_FRONTEND:-unset}" > /var/lib/archdeb-interactive/frontend
        touch /var/lib/archdeb-interactive/question-ready
        db_go
        db_get archdeb-interactive-prompt/token
        printf '%s\n' "$RET" > /var/lib/archdeb-interactive/answer
    fi
    printf '%s\n' @VERSION@ > /var/lib/archdeb-interactive/configured
fi
db_stop
"""

POSTRM = r"""#!/bin/sh
set -e
if [ "$1" = purge ]; then
    if [ -f /usr/share/debconf/confmodule ]; then
        . /usr/share/debconf/confmodule
        db_purge
        db_stop
    fi
    rm -f /var/lib/archdeb-interactive/answer \
          /var/lib/archdeb-interactive/configured \
          /var/lib/archdeb-interactive/frontend \
          /var/lib/archdeb-interactive/question-ready
    rmdir /var/lib/archdeb-interactive 2>/dev/null || true
fi
"""


def write(path: Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(mode)


def build_fixture(output: Path) -> None:
    packages = output / "packages"
    packages.mkdir(parents=True)
    with TemporaryDirectory(prefix="archdeb-debconf-fixture-") as work:
        for version in (1, 2):
            tree = Path(work) / f"v{version}"
            write(tree / "DEBIAN/control", CONTROL.format(version=version))
            write(tree / "DEBIAN/templates", TEMPLATES)
            write(tree / "DEBIAN/postinst", POSTINST.replace("@VERSION@", str(version)), 0o755)
            write(tree / "DEBIAN/postrm", POSTRM, 0o755)
            write(tree / "DEBIAN/conffiles", "/etc/archdeb-interactive.conf\n")
            write(tree / "etc/archdeb-interactive.conf", f"publisher-version={version}\n")
            archive = packages / f"archdeb-interactive-prompt_{version}.0-1_all.deb"
            subprocess.run(
                ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
                check=True,
                env={**os.environ, "SOURCE_DATE_EPOCH": "1735689600"},
            )


def build_cold_recovery(output: Path) -> None:
    packages = output / "packages"
    packages.mkdir(parents=True)
    with TemporaryDirectory(prefix="archdeb-cold-recovery-") as work:
        tree = Path(work)
        write(tree / "DEBIAN/control", """Package: archdeb-cold-recovery
Version: 1.0-1
Architecture: all
Maintainer: Arch DEB QA <fixture@archdeb.invalid>
Description: Disposable first-install recovery fixture
""")
        write(tree / "DEBIAN/conffiles", "/etc/archdeb-cold-recovery.conf\n")
        write(tree / "etc/archdeb-cold-recovery.conf", "value=publisher\n")
        write(tree / "DEBIAN/postinst", r"""#!/bin/sh
set -eu
if [ "$1" = configure ]; then
    evidence=/var/lib/archdeb-cold-recovery
    install -d -m 0755 "$evidence"
    printf '%s\n' "${DEBIAN_FRONTEND:-unset}" >> "$evidence/attempts"
    test -f "$evidence/ready" || exit 18
    printf '%s\n' configured > "$evidence/result"
fi
""", 0o755)
        archive = packages / "archdeb-cold-recovery_1.0-1_all.deb"
        subprocess.run(
            ["dpkg-deb", "--root-owner-group", "-Zgzip", "--build", tree, archive],
            check=True,
            env={**os.environ, "SOURCE_DATE_EPOCH": "1735689600"},
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--cold-recovery", action="store_true")
    args = parser.parse_args()
    build = build_cold_recovery if args.cold_recovery else build_fixture
    build(args.output.resolve())
