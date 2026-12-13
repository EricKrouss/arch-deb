use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::deb::{self, Deb};
use crate::pack::{self, NativePackage};
use crate::vscode_feed::VerifiedRelease;
use crate::vscode_payload;

pub(crate) const PACKAGE: &str = "arch-deb-vscode";
const DESKTOP_REVISION: &str = ".2";

pub(crate) fn upstream_version(native: &str) -> &str {
    native
        .strip_suffix(DESKTOP_REVISION)
        .or_else(|| native.strip_suffix(".1"))
        .unwrap_or(native)
}

pub(crate) fn native_version(upstream: &str) -> String {
    if cfg!(feature = "desktop") {
        format!("{upstream}{DESKTOP_REVISION}")
    } else {
        upstream.to_owned()
    }
}

// Runtime and desktop integration providers from Arch's official repositories.
const ARCH_DEPENDS: &[&str] = &[
    "alsa-lib",
    "at-spi2-core",
    "ca-certificates",
    "cairo",
    "curl",
    "dbus",
    "desktop-file-utils",
    "expat",
    "gcc-libs",
    "glib2",
    "glibc",
    "gnupg",
    "gtk3",
    "libcups",
    "libnotify",
    "libsecret",
    "libx11",
    "libxcb",
    "libxcomposite",
    "libxdamage",
    "libxext",
    "libxfixes",
    "libxkbcommon",
    "libxkbfile",
    "libxrandr",
    "libxss",
    "lsof",
    "mesa",
    "nspr",
    "nss",
    "pango",
    "shared-mime-info",
    "systemd-libs",
    "xdg-utils",
];

// The current Arch runtime was qualified for these upstream requirements.
// Hold any unfamiliar dependency constraint for review.
const DEBIAN_DEPENDS: &[&str] = &[
    "ca-certificates",
    "libasound2 (>= 1.0.17)",
    "libatk-bridge2.0-0 (>= 2.5.3)",
    "libatk1.0-0 (>= 2.11.90)",
    "libatspi2.0-0 (>= 2.9.90)",
    "libc6 (>= 2.15)",
    "libc6 (>= 2.16)",
    "libc6 (>= 2.17)",
    "libc6 (>= 2.2.5)",
    "libc6 (>= 2.25)",
    "libc6 (>= 2.28)",
    "libc6 (>= 2.4)",
    "libcairo2 (>= 1.6.0)",
    "libcups2 (>= 1.6.0)",
    "libcurl3-gnutls | libcurl3-nss | libcurl4 | libcurl3",
    "libdbus-1-3 (>= 1.9.14)",
    "libexpat1 (>= 2.1~beta3)",
    "libgbm1 (>= 17.1.0~rc2)",
    "libglib2.0-0 (>= 2.12.0)",
    "libglib2.0-0 (>= 2.39.4)",
    "libgtk-3-0 (>= 3.9.10)",
    "libgtk-3-0 (>= 3.9.10) | libgtk-4-1",
    "libnspr4 (>= 2:4.9-2~)",
    "libnss3 (>= 2:3.30)",
    "libnss3 (>= 3.26)",
    "libpango-1.0-0 (>= 1.14.0)",
    "libudev1 (>= 183)",
    "libx11-6",
    "libx11-6 (>= 2:1.4.99.1)",
    "libxcb1 (>= 1.9.2)",
    "libxcomposite1 (>= 1:0.4.4-1)",
    "libxdamage1 (>= 1:1.1)",
    "libxext6",
    "libxfixes3",
    "libxkbcommon0 (>= 0.5.0)",
    "libxkbfile1 (>= 1:1.1.0)",
    "libxrandr2",
    "xdg-utils (>= 1.0.2)",
];

// Reviewed in Microsoft's signed 1.148.0 and 1.149.0 packages. Arch uses
// package-owned paths and native desktop hooks for the supported effects.
const CONTROL_FILES: &[(&str, &str)] = &[
    (
        "postinst",
        "804ddfdde38f329e3c5faef142a7763c629a53810077edf7bdc9111b92af570a",
    ),
    (
        "postrm",
        "2c433cec8b5866a578d42a353abbae80033adcffd005a2d7df6860e6511bdb62",
    ),
    (
        "prerm",
        "37a284b0457991f3300554e0837b4e9fee7fbd96710436ffe9c86ddbeb226a13",
    ),
    (
        "templates",
        "87d3cc31b4397449388016d9b9f098ae74a961d5d2ff1f63a9fc0565bc847abb",
    ),
];

pub(crate) fn pack(path: &Path, release: &VerifiedRelease, work: &Path) -> Result<PathBuf> {
    let deb = deb::read(path)?;
    validate_control(&deb, &release.version)?;
    let mut metadata = format!(
        "license = LicenseRef-Microsoft-Visual-Studio-Code\n\
         provides = code\nprovides = vscode\n\
         conflict = code\nconflict = visual-studio-code-bin\n\
         optdepend = bubblewrap: Agent process sandbox\n\
         optdepend = socat: Agent process sandbox\n\
         optdepend = vulkan-icd-loader: Vulkan support\n\
         xdata = deb-origin=microsoft-vscode-stable\n\
         xdata = deb-sha256={}\n",
        release.sha256
    );
    for dependency in ARCH_DEPENDS {
        writeln!(metadata, "depend = {dependency}")?;
    }
    let version = native_version(&release.version);
    pack::write_package(
        NativePackage {
            architecture: pack::NativeArchitecture::X86_64,
            name: PACKAGE,
            version: &version,
            deb_version: &release.version,
            description: "Microsoft Visual Studio Code (stable)",
            url: "https://code.visualstudio.com/",
            extra: &metadata,
        },
        work,
        |archive, mtree| vscode_payload::copy_payload(deb.data, archive, mtree),
    )
}

pub(crate) fn validate_control(deb: &Deb, expected_version: &str) -> Result<()> {
    ensure!(
        deb.name == "code" && deb.architecture == "amd64" && deb.version == expected_version,
        "Debian package identity disagrees with Microsoft's authenticated index"
    );

    for (name, hash) in &deb.maintainer_files {
        ensure!(
            CONTROL_FILES.contains(&(name.as_str(), hash.as_str())),
            "VS Code control file {name:?} needs compatibility review (SHA-256 {hash})"
        );
    }

    for field in ["essential", "protected", "multi-arch"] {
        ensure!(
            deb.fields.get(field).is_none_or(|value| value == "no"),
            "unsupported VS Code control field {field}"
        );
    }
    let depends = deb
        .fields
        .get("depends")
        .context("VS Code has no Depends field")?;
    for relation in depends.split(',').map(str::trim) {
        ensure!(
            DEBIAN_DEPENDS.contains(&relation),
            "VS Code dependency {relation:?} needs compatibility review"
        );
    }
    for field in ["conflicts", "provides", "replaces"] {
        ensure!(
            deb.fields
                .get(field)
                .is_none_or(|value| value == "visual-studio-code"),
            "VS Code {field} needs compatibility review"
        );
    }
    for field in ["pre-depends", "breaks", "enhances", "suggests"] {
        ensure!(
            deb.fields.get(field).is_none_or(String::is_empty),
            "VS Code {field} needs compatibility review"
        );
    }
    if let Some(recommends) = deb.fields.get("recommends") {
        for relation in recommends.split(',').map(str::trim) {
            ensure!(
                ["libvulkan1", "bubblewrap", "socat"].contains(&relation),
                "VS Code recommended dependency {relation:?} needs compatibility review"
            );
        }
    }
    Ok(())
}
