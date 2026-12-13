use anyhow::{Context, Result, ensure};

use super::Guest;
use crate::publisher_catalog::MozillaApp;

pub(super) fn require_no_transition(simulation: &str, protected: &[MozillaApp]) -> Result<()> {
    let replacement = simulation.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("Inst") {
            return None;
        }
        let package = fields.next()?.split(':').next()?;
        let app = protected
            .iter()
            .copied()
            .find(|app| app.package() == package)?;
        fields
            .filter_map(|value| value.strip_prefix('('))
            .any(|value| value.starts_with(app.transition_version_prefix()))
            .then_some(app)
    });
    if let Some(app) = replacement {
        let title = app.title();
        anyhow::bail!(
            "Ubuntu’s APT policy would replace Mozilla {title} with its Snap transition. Review the {title} preferences in this compatibility environment."
        );
    }
    Ok(())
}

// The guest's base image may have no Python. Use only its shell and coreutils.
// The environment lock serializes callers and the checked directories prevent
// unprivileged guest processes from changing the path between checks.
const UPDATE_PREFERENCE: &str = r#"
case "$1" in ensure|remove) ;; *) exit 1 ;; esac
case "$2" in firefox|thunderbird) ;; *) exit 1 ;; esac
for directory in / /etc /etc/apt /etc/apt/preferences.d; do
    if [ ! -d "$directory" ] || [ -L "$directory" ]; then
        printf '%s\n' 'The Ubuntu APT preferences path is not a system directory.' >&2
        exit 1
    fi
    metadata=$(/usr/bin/stat -c '%u:%g:%a' -- "$directory")
    mode=${metadata#0:0:}
    case "$mode" in
        ''|*[!0-7]*)
            printf '%s\n' 'The Ubuntu APT preferences path is not owned by root.' >&2
            exit 1
            ;;
    esac
    if [ "$((0$mode & 022))" -ne 0 ]; then
        printf '%s\n' 'The Ubuntu APT preferences path is writable by other users.' >&2
        exit 1
    fi
done
cd /etc/apt/preferences.d
target=arch-deb-$2.pref
contents=$3

matches_preference() {
    [ ! -L "$target" ] && [ -f "$target" ] &&
        [ "$(/usr/bin/stat -c '%u:%g:%a:%s' -- "$target")" = "0:0:644:${#contents}" ] &&
        printf '%s' "$contents" | /usr/bin/cmp -s -- "$target" -
}

if [ "$1" = remove ]; then
    if matches_preference; then
        /usr/bin/rm -- "$target"
    fi
    exit 0
fi

if matches_preference; then
    exit 0
fi
if [ -e "$target" ] || [ -L "$target" ]; then
    printf 'An existing Ubuntu APT preference uses %s.\n' "$target" >&2
    exit 1
fi
temporary=$(/usr/bin/mktemp -- ".arch-deb-$2.XXXXXXXX")
trap '/usr/bin/rm -f -- "$temporary"' EXIT
printf '%s' "$contents" > "$temporary"
/usr/bin/chmod 0644 -- "$temporary"
/usr/bin/ln -T -- "$temporary" "$target"
printf '%s' created
"#;

fn preference(app: MozillaApp) -> String {
    format!(
        "Package: {}\nPin: version {}*\nPin-Priority: -1\n",
        app.package(),
        app.transition_version_prefix(),
    )
}

fn update_pin(guest: &Guest, app: MozillaApp, operation: &str) -> Result<String> {
    guest.exec(&[
        "/bin/sh",
        "-ec",
        UPDATE_PREFERENCE,
        "arch-deb-mozilla-preference",
        operation,
        app.package(),
        &preference(app),
    ])
}

pub(super) fn ensure_pin(guest: &Guest, app: MozillaApp) -> Result<bool> {
    let output = update_pin(guest, app, "ensure").with_context(|| {
        format!(
            "Protect Mozilla {} from Ubuntu’s Snap transition package.",
            app.title()
        )
    })?;
    match output.trim() {
        "" => Ok(false),
        "created" => Ok(true),
        _ => anyhow::bail!("Ubuntu returned an invalid APT preference result."),
    }
}

pub(super) fn remove_pin(guest: &Guest, app: MozillaApp) -> Result<()> {
    let output = update_pin(guest, app, "remove")
        .with_context(|| format!("Remove Arch DEB’s Mozilla {} APT preference.", app.title()))?;
    ensure!(
        output.trim().is_empty(),
        "Ubuntu returned an invalid APT preference result."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_apt_policy_overrides_only_for_protected_mozilla_apps() {
        let firefox =
            "Inst firefox:arm64 [161.0.1~build1] (1:1snap1-0ubuntu8 Ubuntu:26.04/resolute [arm64])";
        let thunderbird =
            "Inst thunderbird [155.0~build1] (2:1snap1-0ubuntu3 Ubuntu:24.04/noble [amd64])";
        assert!(require_no_transition(firefox, &[MozillaApp::Firefox]).is_err());
        assert!(require_no_transition(firefox, &[MozillaApp::Thunderbird]).is_ok());
        assert!(require_no_transition(thunderbird, &[MozillaApp::Firefox]).is_ok());
        let error = require_no_transition(thunderbird, &MozillaApp::ALL).unwrap_err();
        assert!(error.to_string().contains("Thunderbird"));
        assert!(
            require_no_transition(
                "Inst firefox [1:1snap1-0ubuntu5] (161.0.1~build1 local-deb [amd64])\n\
             Inst thunderbird [2:1snap1-0ubuntu3] (155.0~build1 local-deb [amd64])\n\
             Inst firefox-esr (1:1snap1-0ubuntu5 Example [amd64])",
                &MozillaApp::ALL,
            )
            .is_ok()
        );
    }

    #[test]
    fn mozilla_pins_are_separate_and_preserve_existing_firefox_contents() {
        assert_eq!(
            preference(MozillaApp::Firefox),
            "Package: firefox\nPin: version 1:1snap1-0ubuntu*\nPin-Priority: -1\n"
        );
        assert_eq!(
            preference(MozillaApp::Thunderbird),
            "Package: thunderbird\nPin: version 2:1snap1-0ubuntu*\nPin-Priority: -1\n"
        );
    }
}
