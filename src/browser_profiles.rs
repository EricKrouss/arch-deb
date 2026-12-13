use crate::vendor_profile::{Profile, VendorLayout};

pub(crate) fn profile(name: &str) -> Option<&'static Profile> {
    match name {
        "google-chrome-stable" => Some(&CHROME),
        "brave-browser" => Some(&BRAVE),
        _ => None,
    }
}

// The reviewed scripts configure APT, Debian alternatives, Ubuntu AppArmor,
// desktop caches, and an opt-in enterprise key service. The Arch packages own
// their launcher links and use native desktop cache hooks and user namespaces.
const CHROME: Profile = Profile {
    title: "Google Chrome",
    existing_package: "google-chrome",
    controls: &[
        (
            "postinst",
            "0c845d0870abe07ccb8fefc68c0fc576abf9c88c47c3164222658ab274dcaa20",
        ),
        (
            "postrm",
            "71f00158eb5ede95296f9096dcaaa69ab28dcad3396a932cd7b34afd4b53dd95",
        ),
        (
            "prerm",
            "cb6cfdf8edb5876b192590649aa59b41092c5b9c311178c3cf69cf64657cf778",
        ),
    ],
    pre_depends: Some("dpkg (>= 1.14.0)"),
    provides: Some("www-browser"),
    debian_dependencies: &[],
    native_dependencies: &[
        "desktop-file-utils",
        "hicolor-icon-theme",
        "shared-mime-info",
    ],
    layout: VendorLayout {
        program_root: "opt/google/chrome",
        commands: &["usr/bin/google-chrome"],
        command_links: &[("usr/bin/google-chrome", "opt/google/chrome/google-chrome")],
        asset_names: &["google-chrome", "com.google.Chrome"],
        asset_copies: &[(
            "opt/google/chrome/product_logo_128.png",
            "usr/share/icons/hicolor/128x128/apps/google-chrome.png",
        )],
        files: &[],
        omitted: &[
            "etc/cron.daily/google-chrome",
            "opt/google/chrome/apparmor.d",
            "opt/google/chrome/apparmor.d/google-chrome-stable",
            "opt/google/chrome/chrome-management-service",
            "opt/google/chrome/cron",
            "opt/google/chrome/cron/google-chrome",
            "opt/google/chrome/default-app-block",
            "usr/share/gnome-control-center/default-apps/google-chrome.xml",
            "usr/share/man/man1/google-chrome.1.gz",
        ],
        unprivileged_helper: Some("opt/google/chrome/chrome-sandbox"),
        required_files: &[
            "opt/google/chrome/chrome",
            "opt/google/chrome/chrome_crashpad_handler",
            "opt/google/chrome/chrome-sandbox",
            "opt/google/chrome/google-chrome",
            "usr/bin/google-chrome-stable",
            "usr/share/applications/google-chrome.desktop",
        ],
        desktop_entry: "usr/share/applications/google-chrome.desktop",
    },
};

const BRAVE: Profile = Profile {
    title: "Brave",
    existing_package: "brave-bin",
    controls: &[
        (
            "postinst",
            "1f75263321f142714b61f0f56ebe73b2f46d411c393e1ac9da831c36e32a33bb",
        ),
        (
            "postrm",
            "acce4c8a77b5e920b8049dffe94dd02578842c7f44ad96cdc9554c0ecfe212a4",
        ),
        (
            "prerm",
            "f82eabbd3e42435fbeb30642adf875f139377434e1b4d768225a54c1886b97ff",
        ),
    ],
    pre_depends: Some("dpkg (>= 1.14.0)"),
    provides: Some("www-browser"),
    debian_dependencies: &["brave-keyring"],
    native_dependencies: &[
        "desktop-file-utils",
        "hicolor-icon-theme",
        "shared-mime-info",
    ],
    layout: VendorLayout {
        program_root: "opt/brave.com/brave",
        commands: &["usr/bin/brave-browser-stable"],
        command_links: &[("usr/bin/brave-browser", "opt/brave.com/brave/brave-browser")],
        asset_names: &["com.brave.Browser"],
        asset_copies: &[(
            "opt/brave.com/brave/product_logo_128.png",
            "usr/share/icons/hicolor/128x128/apps/brave-browser.png",
        )],
        files: &["usr/share/man/man1/brave-browser-stable.1.gz"],
        omitted: &[
            "etc/cron.daily/brave-browser",
            "opt/brave.com/brave/apparmor.d",
            "opt/brave.com/brave/apparmor.d/brave-browser-stable",
            "opt/brave.com/brave/chrome-management-service",
            "opt/brave.com/brave/cron",
            "opt/brave.com/brave/cron/brave-browser",
            "opt/brave.com/brave/default-app-block",
            "usr/share/doc/brave-browser-stable",
            "usr/share/gnome-control-center/default-apps/brave-browser.xml",
            "usr/share/man/man1/brave-browser.1.gz",
        ],
        unprivileged_helper: Some("opt/brave.com/brave/chrome-sandbox"),
        required_files: &[
            "opt/brave.com/brave/brave",
            "opt/brave.com/brave/brave-browser",
            "opt/brave.com/brave/chrome_crashpad_handler",
            "opt/brave.com/brave/chrome-sandbox",
            "usr/bin/brave-browser-stable",
            "usr/share/applications/brave-browser.desktop",
        ],
        desktop_entry: "usr/share/applications/brave-browser.desktop",
    },
};
