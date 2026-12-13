use std::collections::BTreeSet;

use crate::ubuntu_launcher_icon::{LauncherIcon, MAX_ICON_BYTES};

use super::{Guest, checked_output, podman};

const ICON_SIZES: &[u16] = &[256, 192, 128, 96, 64, 48, 32, 24, 22, 16];
const MAX_PATH_BYTES: usize = 512;
const MAX_MANIFEST_ARGUMENT: usize = 64 * 1024;

// Read only a regular public file from a root-owned system path. The desktop
// user cannot change a checked path. Packaged leaf symlinks such as Firefox's
// hicolor icons can point to another icon of the same format in the manifest.
const READ_ICON: &str = r#"
limit=$1
owned=$2
shift 2

safe_mode() {
    case "$1" in
        0:*) mode=${1#0:} ;;
        *) return 1 ;;
    esac
    case "$mode" in
        ''|*[!0-7]*) return 1 ;;
    esac
    [ "$((0$mode & 022))" -eq 0 ]
}

safe_parents() {
    parent=${1%/*}
    while :; do
        parent=${parent:-/}
        [ -d "$parent" ] && [ ! -L "$parent" ] || return 1
        safe_mode "$(/usr/bin/stat -c '%u:%a' -- "$parent")" || return 1
        [ "$parent" = / ] && return 0
        parent=${parent%/*}
    done
}

for file; do
    [ -f "$file" ] || continue
    safe_parents "$file" || continue
    resolved=$(/usr/bin/realpath -e -- "$file") || continue
    if [ "$resolved" != "$file" ]; then
        [ -L "$file" ] && [ "$(/usr/bin/stat -c '%u' -- "$file")" = 0 ] || continue
        case "$owned" in
            *"
$resolved
"*) ;;
            *) continue ;;
        esac
        safe_parents "$resolved" || continue
    fi
    [ -f "$resolved" ] && [ ! -L "$resolved" ] && [ -r "$resolved" ] || continue
    case "${file##*.}:${resolved##*.}" in
        png:png) format=P ;;
        svg:svg) format=S ;;
        *) continue ;;
    esac
    metadata=$(/usr/bin/stat -c '%u:%a:%s' -- "$resolved") || continue
    safe_mode "${metadata%:*}" || continue
    size=${metadata##*:}
    [ "$size" -gt 0 ] && [ "$size" -le "$limit" ] || continue
    printf '%s' "$format"
    exec /usr/bin/head -c "$((limit + 1))" -- "$resolved"
done
"#;

pub(super) fn packaged_icon_path(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && (path.ends_with(".png") || path.ends_with(".svg"))
        && !path.chars().any(char::is_control)
        && ["/opt/", "/usr/lib/", "/usr/share/"]
            .iter()
            .any(|root| path.starts_with(root))
        && path[1..]
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

fn candidates(reference: &str, owned_icons: &BTreeSet<String>) -> Vec<String> {
    if reference.starts_with('/') {
        return (packaged_icon_path(reference) && owned_icons.contains(reference))
            .then(|| reference.to_owned())
            .into_iter()
            .collect();
    }
    let name = reference
        .strip_suffix(".png")
        .or_else(|| reference.strip_suffix(".svg"))
        .unwrap_or(reference);
    if matches!(name, "" | "." | "..")
        || name.len() > 200
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
    {
        return Vec::new();
    }
    ICON_SIZES
        .iter()
        .map(|size| format!("/usr/share/icons/hicolor/{size}x{size}/apps/{name}.png"))
        .chain([
            format!("/usr/share/pixmaps/{name}.png"),
            format!("/usr/share/icons/hicolor/scalable/apps/{name}.svg"),
            format!("/usr/share/icons/hicolor/symbolic/apps/{name}.svg"),
            format!("/usr/share/pixmaps/{name}.svg"),
        ])
        .collect()
}

pub(super) fn read(
    guest: &Guest,
    reference: &str,
    owned_icons: &BTreeSet<String>,
) -> Option<LauncherIcon> {
    let candidates = candidates(reference, owned_icons);
    if candidates.is_empty() {
        return None;
    }
    let mut owned = String::from("\n");
    for path in owned_icons {
        if owned.len() + path.len() + 1 > MAX_MANIFEST_ARGUMENT {
            break;
        }
        owned.push_str(path);
        owned.push('\n');
    }
    let icon = read_candidates(guest, &candidates, &owned)?;
    if let Some(icon) = decode(&icon) {
        return Some(icon);
    }
    if icon.first() != Some(&b'P') {
        return None;
    }
    // A named PNG may be present but unusable. The vector from the same theme
    // can still provide the app icon.
    let first_svg = candidates.partition_point(|path| path.ends_with(".png"));
    decode(&read_candidates(guest, &candidates[first_svg..], &owned)?)
}

fn read_candidates(guest: &Guest, candidates: &[String], owned: &str) -> Option<Vec<u8>> {
    if candidates.is_empty() {
        return None;
    }
    let mut command = podman();
    command
        .args([
            "exec",
            "--user",
            "65534:65534",
            &guest.id,
            "/usr/bin/timeout",
            "--kill-after=1s",
            "4s",
            "/bin/sh",
            "-ec",
            READ_ICON,
            "arch-deb-launcher-icon",
            &MAX_ICON_BYTES.to_string(),
            owned,
        ])
        .args(candidates);
    let output = checked_output(&mut command, "Read the Ubuntu launcher icon").ok()?;
    (!output.truncated && (2..=MAX_ICON_BYTES + 1).contains(&output.bytes.len()))
        .then_some(output.bytes)
}

fn decode(icon: &[u8]) -> Option<LauncherIcon> {
    match icon.split_first()? {
        (b'P', data) => LauncherIcon::from_png(data).ok(),
        (b'S', data) => LauncherIcon::from_svg(data).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_absolute_icons_to_the_package_manifest() {
        let png = "/opt/My App/data/application.png".to_owned();
        let svg = "/usr/share/application/assets/icon.svg".to_owned();
        let owned = BTreeSet::from([
            png.clone(),
            svg.clone(),
            "/usr/lib/app/../../outside.png".into(),
            "/etc/hidden.png".into(),
        ]);
        assert_eq!(candidates(&png, &owned), [png]);
        assert_eq!(candidates(&svg, &owned), [svg]);
        for path in [
            "/usr/lib/app/unowned.png",
            "/usr/lib/app/../../outside.png",
            "/etc/hidden.png",
            "/opt//icon.png",
            "/opt/./icon.png",
            "/opt/application.svg",
            "/opt/application.svgz",
        ] {
            assert!(candidates(path, &owned).is_empty(), "{path}");
        }
    }

    #[test]
    fn makes_only_hicolor_and_pixmaps_requests_for_named_icons() {
        let owned = BTreeSet::new();
        let paths = candidates("org.example.App.png", &owned);
        assert_eq!(
            paths.first().unwrap(),
            "/usr/share/icons/hicolor/256x256/apps/org.example.App.png"
        );
        let first_svg = paths.partition_point(|path| path.ends_with(".png"));
        assert_eq!(
            paths[first_svg - 1],
            "/usr/share/pixmaps/org.example.App.png"
        );
        assert_eq!(
            paths[first_svg..],
            [
                "/usr/share/icons/hicolor/scalable/apps/org.example.App.svg",
                "/usr/share/icons/hicolor/symbolic/apps/org.example.App.svg",
                "/usr/share/pixmaps/org.example.App.svg",
            ]
        );
        assert_eq!(candidates("org.example.App.svg", &owned), paths);
        for name in [
            "./relative.png",
            "..",
            "a/b",
            "a\nb",
            "https://vendor/icon.png",
        ] {
            assert!(candidates(name, &owned).is_empty(), "{name:?}");
        }
    }
}
