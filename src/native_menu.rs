use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use gtk::glib::{KeyFile, KeyFileFlags};

use crate::{local_deb, vscode, vscode_profile};

pub(crate) const HANDLER: &str = "org.archdeb.NativeUninstall.desktop";
pub(crate) const URI_PREFIX: &str = "arch-deb-native-uninstall://package/";
const APPLICATIONS: &str = "usr/share/applications/";
const CODE_ENTRY: &str = "com.microsoft.VSCode.desktop";
const MAIN_GROUP: &str = "Desktop Entry";
const ACTION_PREFIX: &str = "ArchDebUninstall";
const MAX_ENTRY: u64 = 128 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Owner {
    Local(String),
    Code,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    pub(crate) owner: Owner,
    entry: String,
}

impl Target {
    pub(crate) fn from_uri(uri: &str) -> Result<Self> {
        let path = uri
            .strip_prefix(URI_PREFIX)
            .context("Invalid native app uninstall link.")?;
        let (kind, entry) = path
            .rsplit_once('/')
            .context("Missing desktop entry in uninstall link.")?;
        let (pairs, remainder) = entry.as_bytes().as_chunks::<2>();
        ensure!(
            (1..=255).contains(&pairs.len()) && remainder.is_empty(),
            "Invalid native app desktop entry."
        );
        let entry = pairs
            .iter()
            .map(|pair| {
                let digit = |byte| match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    _ => None,
                };
                Some(digit(pair[0])? * 16 + digit(pair[1])?)
            })
            .collect::<Option<Vec<_>>>()
            .context("Invalid native app desktop entry.")?;
        let entry = String::from_utf8(entry)?;
        let owner = if kind == "code" && entry == CODE_ENTRY {
            Owner::Code
        } else if let Some(name) = kind
            .strip_prefix("local/")
            .filter(|name| local_deb::valid_name(name))
        {
            Owner::Local(name.to_owned())
        } else {
            anyhow::bail!("Invalid native app package in uninstall link.");
        };
        ensure!(valid_entry(&entry), "Invalid native app desktop entry.");
        Ok(Self { owner, entry })
    }

    pub(crate) fn uri(&self) -> String {
        use std::fmt::Write as _;
        let mut uri = match &self.owner {
            Owner::Local(name) => format!("{URI_PREFIX}local/{name}/"),
            Owner::Code => format!("{URI_PREFIX}code/"),
        };
        for byte in self.entry.bytes() {
            write!(uri, "{byte:02x}").expect("write to string");
        }
        uri
    }

    fn exec(&self) -> String {
        format!("/usr/bin/gtk4-launch {HANDLER} {}", self.uri())
    }

    fn require_launcher(&self, pacman: &vscode::Pacman) -> Result<()> {
        let path = format!("{APPLICATIONS}{}", self.entry);
        let owner = match &self.owner {
            Owner::Code => vscode_profile::PACKAGE.to_owned(),
            Owner::Local(name) => local_deb::native_package_name(name),
        };
        ensure!(
            pacman.file_provider(&path)?.as_deref() == Some(&owner),
            "The installed native app no longer owns this shortcut."
        );
        if let Owner::Local(name) = &self.owner {
            ensure!(
                pacman
                    .file_provider(&local_deb::native_record_path(name))?
                    .as_deref()
                    == Some(&owner),
                "The installed native app no longer owns its Arch DEB record."
            );
        }
        let root = pacman.root.as_deref().unwrap_or(Path::new("/"));
        let launcher = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(path))?;
        let metadata = launcher.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_ENTRY,
            "Invalid installed native app shortcut."
        );
        let mut contents = String::new();
        launcher.take(MAX_ENTRY + 1).read_to_string(&mut contents)?;
        ensure!(
            contents.len() as u64 <= MAX_ENTRY,
            "Invalid installed native app shortcut."
        );
        let keys = KeyFile::new();
        keys.load_from_data(&contents, KeyFileFlags::NONE)?;
        let command = self.exec();
        ensure!(
            keys.string_list(MAIN_GROUP, "Actions")
                .is_ok_and(|actions| {
                    actions.iter().any(|action| {
                        action.starts_with(ACTION_PREFIX)
                            && keys
                                .string(&action_group(action), "Exec")
                                .is_ok_and(|exec| exec == command)
                    })
                }),
            "The installed native app no longer offers this uninstall action."
        );
        Ok(())
    }
}

fn valid_entry(entry: &str) -> bool {
    entry.len() <= 255
        && entry.strip_suffix(".desktop").is_some_and(|stem| {
            !matches!(stem, "" | "." | "..")
                && stem
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._+-@ ()$".contains(&byte))
        })
}

pub(crate) struct Removal {
    pub(crate) target: Target,
    pub(crate) title: String,
    revision: String,
}

impl Removal {
    pub(crate) fn review(target: Target) -> Result<Self> {
        let pacman = vscode::Pacman::desktop(None)?;
        target.require_launcher(&pacman)?;
        let (title, revision) = match &target.owner {
            Owner::Local(name) => local_deb::menu_installation(&pacman, name)?,
            Owner::Code => (
                "Visual Studio Code".to_owned(),
                pacman
                    .installed()?
                    .context("Visual Studio Code is no longer installed.")?,
            ),
        };
        Ok(Self {
            target,
            title,
            revision,
        })
    }

    pub(crate) fn require_current(&self, pacman: &vscode::Pacman, revision: &str) -> Result<()> {
        ensure!(
            self.revision == revision,
            "The installed native app changed. Open its uninstall action again."
        );
        self.target.require_launcher(pacman)
    }
}

fn action_group(action: &str) -> String {
    format!("Desktop Action {action}")
}

pub(crate) fn add_uninstall(data: &[u8], path: &str, owner: Owner) -> Option<Vec<u8>> {
    let entry = path
        .strip_prefix(APPLICATIONS)
        .filter(|entry| valid_entry(entry))?;
    if owner == Owner::Code && entry != CODE_ENTRY {
        return None;
    }
    let keys = KeyFile::new();
    keys.load_from_data(
        std::str::from_utf8(data).ok()?,
        KeyFileFlags::KEEP_COMMENTS | KeyFileFlags::KEEP_TRANSLATIONS,
    )
    .ok()?;
    if keys.string(MAIN_GROUP, "Type").ok()?.as_str() != "Application"
        || keys.boolean(MAIN_GROUP, "Hidden").unwrap_or(false)
        || keys.boolean(MAIN_GROUP, "NoDisplay").unwrap_or(false)
    {
        return None;
    }
    let (actions, mut action_list) = if keys.has_key(MAIN_GROUP, "Actions").ok()? {
        (
            keys.string_list(MAIN_GROUP, "Actions").ok()?,
            keys.value(MAIN_GROUP, "Actions").ok()?.to_string(),
        )
    } else {
        (Default::default(), String::new())
    };
    let action = std::iter::once(ACTION_PREFIX.to_owned())
        .chain((2..=100).map(|suffix| format!("{ACTION_PREFIX}{suffix}")))
        .find(|action| {
            !keys.has_group(&action_group(action))
                && !actions.iter().any(|existing| existing == action)
        })?;
    if !action_list.is_empty() && !action_list.ends_with(';') {
        action_list.push(';');
    }
    action_list.push_str(&action);
    action_list.push(';');
    keys.set_value(MAIN_GROUP, "Actions", &action_list);
    let group = action_group(&action);
    keys.set_string(&group, "Name", "Uninstall");
    let target = Target {
        owner,
        entry: entry.to_owned(),
    };
    keys.set_string(&group, "Exec", &target.exec());
    Some(keys.to_data().as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enriches_visible_launchers_without_losing_vendor_actions_or_translations() -> Result<()> {
        let entry = "[Desktop Entry]\nType=Application\nName=Example\nName[fr]=Exemple\nExec=/usr/bin/example %U\nActions=NewWindow;ArchDebUninstall;\n\n[Desktop Action NewWindow]\nName=New window\nExec=/usr/bin/example --new-window\n\n[Desktop Action ArchDebUninstall]\nName=Vendor command\nExec=/usr/bin/example --settings\n";
        let path = "usr/share/applications/example+test.desktop";
        let replacement =
            add_uninstall(entry.as_bytes(), path, Owner::Local("example".into())).unwrap();
        let keys = KeyFile::new();
        keys.load_from_data(
            std::str::from_utf8(&replacement)?,
            KeyFileFlags::KEEP_TRANSLATIONS,
        )?;
        assert_eq!(
            keys.string(MAIN_GROUP, "Actions")?,
            "NewWindow;ArchDebUninstall;ArchDebUninstall2;"
        );
        assert_eq!(keys.string(MAIN_GROUP, "Name[fr]")?, "Exemple");
        assert_eq!(
            keys.string("Desktop Action ArchDebUninstall", "Exec")?,
            "/usr/bin/example --settings"
        );
        let exec = keys.string("Desktop Action ArchDebUninstall2", "Exec")?;
        let uri = exec.split_ascii_whitespace().last().unwrap();
        let target = Target::from_uri(uri)?;
        assert_eq!(target.owner, Owner::Local("example".into()));
        assert_eq!(target.entry, "example+test.desktop");
        for hidden in ["NoDisplay", "Hidden"] {
            let content = entry.replace(
                "Type=Application",
                &format!("Type=Application\n{hidden}=true"),
            );
            assert!(add_uninstall(content.as_bytes(), path, target.owner.clone()).is_none());
        }
        assert!(add_uninstall(entry.as_bytes(), path, Owner::Code).is_none());
        Ok(())
    }

    #[test]
    fn rejects_remote_or_ambiguous_targets() {
        for uri in [
            "file:///etc/passwd",
            "arch-deb-native-uninstall://package/local/-options/61",
            "arch-deb-native-uninstall://package/local/example/2f746d702f6578616d706c652e6465736b746f70",
            "arch-deb-native-uninstall://package/code/6578616d706c652e6465736b746f70",
            "arch-deb-native-uninstall://package/local/example/6578616d706c652e6465736b746f70?another",
        ] {
            assert!(Target::from_uri(uri).is_err(), "accepted {uri}");
        }
    }
}
