use crate::vendor_profile::{Profile, VendorLayout};

pub(crate) fn profile(name: &str) -> Option<&'static Profile> {
    (name == "spotify-client").then_some(&SPOTIFY)
}

// Spotify's Debian scripts register the desktop entry and icons, then manage
// an APT source and its key. The Arch archive owns the desktop assets directly
// and the installer verifies the publisher's feed independently.
static SPOTIFY: Profile = Profile {
    title: "Spotify",
    existing_package: "spotify",
    controls: &[
        (
            "postinst",
            "9f5b7621832fc63d3b73672524c064de97e2e0e4786b49c5e3d64ce40ed04f5e",
        ),
        (
            "prerm",
            "c5b8a9078c4a68c1d4b000b11bcf302626daef4cb377fb29785d647331d6a592",
        ),
    ],
    pre_depends: None,
    provides: None,
    debian_dependencies: &[],
    native_dependencies: &[
        "ayatana-ido",
        "dbus",
        "desktop-file-utils",
        "expat",
        // Spotify accepts libavcodec.so.58 and libavformat.so.58. These
        // libraries are provided together by Arch Extra's ffmpeg4.4.
        "ffmpeg4.4",
        "hicolor-icon-theme",
        "libayatana-indicator",
        "libcups",
        "libgcc",
        "libnotify",
        "libx11",
        "libxcb",
        "libxcomposite",
        "libxdamage",
        "libxext",
        "libxfixes",
        "libxkbcommon",
        "libxrandr",
        "systemd-libs",
    ],
    layout: VendorLayout {
        program_root: "usr/share/spotify",
        commands: &["usr/bin/spotify"],
        command_links: &[],
        asset_names: &["spotify"],
        files: &[],
        omitted: &["usr/share/spotify/apt-keys/spotify-2025-11-21-5384CE82BA52C83A.gpg"],
        unprivileged_helper: None,
        required_files: &[
            "usr/bin/spotify",
            "usr/share/spotify/spotify",
            "usr/share/spotify/libcef.so",
        ],
        desktop_entry: "usr/share/applications/spotify.desktop",
        asset_copies: &[
            (
                "usr/share/spotify/spotify.desktop",
                "usr/share/applications/spotify.desktop",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-16.png",
                "usr/share/icons/hicolor/16x16/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-22.png",
                "usr/share/icons/hicolor/22x22/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-24.png",
                "usr/share/icons/hicolor/24x24/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-32.png",
                "usr/share/icons/hicolor/32x32/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-48.png",
                "usr/share/icons/hicolor/48x48/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-64.png",
                "usr/share/icons/hicolor/64x64/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-128.png",
                "usr/share/icons/hicolor/128x128/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-256.png",
                "usr/share/icons/hicolor/256x256/apps/spotify-client.png",
            ),
            (
                "usr/share/spotify/icons/spotify-linux-512.png",
                "usr/share/icons/hicolor/512x512/apps/spotify-client.png",
            ),
        ],
    },
};
