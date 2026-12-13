use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use gtk::gio::{self, prelude::AppInfoExt};
use tempfile::NamedTempFile;

const DESKTOP_ID: &str = "org.archdeb.Installer.desktop";
const UPDATE_ID: &str = "org.archdeb.Update.desktop";
const UPDATE_MIME: &str = "x-scheme-handler/arch-deb-update";
const DEB_MIME: &str = "application/vnd.debian.binary-package";
const DEB_ALIASES: &[&str] = &["application/x-deb", "application/x-debian-package"];
const XDG_MIME: &str = "/usr/bin/xdg-mime";
const DESKTOP_DATABASE: &str = "/usr/bin/update-desktop-database";

pub(crate) fn register(make_default: bool) -> Result<PathBuf> {
    let data = user_directory("XDG_DATA_HOME", ".local/share")?;
    let applications = data.join("applications");
    let launcher = applications.join(DESKTOP_ID);
    let service_menu = data.join("kio/servicemenus/org.archdeb.InstallDeb.desktop");
    let executable = data.join("arch-deb/bin/arch-deb");
    let desktop_executable = exec_argument(&executable)?;
    let command = format!("{desktop_executable} desktop %f");
    let mime_types = format!("{DEB_MIME};{};", DEB_ALIASES.join(";"));

    let mut this =
        File::open(env::current_exe()?).context("open the Arch DEB Installer executable")?;
    publish(&executable, 0o755, |file| {
        io::copy(&mut this, file).map(|_| ())
    })?;

    let launcher_entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Arch DEB Installer\n\
         Comment=Install and manage compatible Debian application packages\n\
         Exec={desktop_executable} desktop %F\n\
         Icon=system-software-install\n\
         Terminal=false\n\
         Categories=Settings;PackageManager;\n\
         MimeType={mime_types}\n"
    );
    let context_entry = format!(
        "[Desktop Entry]\n\
         Type=Service\n\
         Name=Arch DEB Installer\n\
         MimeType={mime_types}\n\
         Actions=installDeb;\n\
         X-KDE-Priority=TopLevel\n\
         X-KDE-RequiredNumberOfUrls=1\n\
         X-KDE-Protocol=file\n\n\
         [Desktop Action installDeb]\n\
         Name=Install with Arch DEB Installer\n\
         Icon=system-software-install\n\
         Exec={command}\n"
    );
    publish(&launcher, 0o644, |file| {
        file.write_all(launcher_entry.as_bytes())
    })?;
    let uninstall_entry = format!(
        "[Desktop Entry]\nType=Application\nName=Uninstall with Arch DEB Installer\nNoDisplay=true\n\
         Exec={desktop_executable} desktop --uninstall-native %u\nTerminal=false\n"
    );
    publish(
        &applications.join(crate::native_menu::HANDLER),
        0o644,
        |file| file.write_all(uninstall_entry.as_bytes()),
    )?;
    let update_entry = format!(
        "[Desktop Entry]\nType=Application\nName=Arch DEB Update\nNoDisplay=true\n\
         Exec={desktop_executable} desktop --update-link %u\nTerminal=false\nMimeType={UPDATE_MIME};\n"
    );
    publish(&applications.join(UPDATE_ID), 0o644, |file| {
        file.write_all(update_entry.as_bytes())
    })?;
    // Dolphin requires user-local service menus to be executable.
    publish(&service_menu, 0o755, |file| {
        file.write_all(context_entry.as_bytes())
    })?;

    refresh_mime_cache(&applications)?;
    if make_default {
        set_default(&data)?;
    }
    let config = user_directory("XDG_CONFIG_HOME", ".config")?;
    fs::create_dir_all(&config)?;
    checked(
        Command::new(XDG_MIME)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CONFIG_HOME", &config)
            .args(["default", UPDATE_ID, UPDATE_MIME]),
    )
    .context("register the Visual Studio Code update link")?;
    if let Err(error) =
        crate::ubuntu::installed().and_then(|packages| crate::ubuntu_menu::sync(&packages))
    {
        eprintln!("Could not refresh Ubuntu application shortcuts. {error:#}");
    }
    Ok(launcher)
}

pub(crate) fn refresh_mime_cache(applications: &Path) -> Result<()> {
    if Path::new(DESKTOP_DATABASE).is_file() {
        checked(Command::new(DESKTOP_DATABASE).arg(applications))
            .context("Refresh the desktop application's MIME cache")?;
    }
    Ok(())
}

pub(crate) fn user_directory(variable: &str, default: &str) -> Result<PathBuf> {
    let absolute_env = |key| {
        env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute_env(variable)
        .or_else(|| absolute_env("HOME").map(|home| home.join(default)))
        .with_context(|| format!("set HOME or an absolute {variable} to register the desktop app"))
}

pub(crate) fn exec_argument(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .context("the desktop executable path must be UTF-8")?;
    ensure!(
        !path.contains('=') && !path.chars().any(char::is_control),
        "the desktop executable path contains a character unsupported by the desktop entry format"
    );
    if path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/_.-+".contains(&b))
    {
        return Ok(path.to_owned());
    }

    let mut argument = String::from("\"");
    for character in path.chars() {
        if matches!(character, '"' | '`' | '$' | '\\') {
            // Apply desktop-entry string escaping as well as Exec quoting.
            argument.push_str("\\\\");
        }
        if character == '\\' {
            argument.push_str("\\\\");
        } else {
            if character == '%' {
                argument.push('%');
            }
            argument.push(character);
        }
    }
    argument.push('"');
    Ok(argument)
}

pub(crate) fn publish(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<()> {
    let directory = path
        .parent()
        .context("desktop installation path has no parent")?;
    fs::create_dir_all(directory).with_context(|| format!("create {}", directory.display()))?;
    let mut file = NamedTempFile::new_in(directory)?;
    write(file.as_file_mut()).with_context(|| format!("write {}", path.display()))?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("publish {}", path.display()))?;
    Ok(())
}

fn set_default(data: &Path) -> Result<()> {
    let config = user_directory("XDG_CONFIG_HOME", ".config")?;
    fs::create_dir_all(&config).with_context(|| format!("create {}", config.display()))?;
    let mime_command = || {
        let mut command = Command::new(XDG_MIME);
        command
            .env("XDG_DATA_HOME", data)
            .env("XDG_CONFIG_HOME", &config);
        command
    };

    let old_default = checked(mime_command().args(["query", "default", DEB_MIME]))
        .context("read the current Debian package handler")?;
    let old_default = old_default.trim();
    if !old_default.is_empty()
        && old_default != DESKTOP_ID
        && let Some(app) = gio::DesktopAppInfo::new(old_default)
    {
        app.add_supports_type(DEB_MIME)
            .with_context(|| format!("keep {old_default} available in Open With"))?;
    }

    checked(
        mime_command()
            .args(["default", DESKTOP_ID, DEB_MIME])
            .args(DEB_ALIASES),
    )
    .context("set Arch DEB Installer as the Debian package handler")?;
    let selected = checked(mime_command().args(["query", "default", DEB_MIME]))
        .context("verify the Debian package handler")?;
    let gio_default = gio::AppInfo::default_for_type(DEB_MIME, false).and_then(|app| app.id());
    ensure!(
        selected.trim() == DESKTOP_ID || gio_default.as_deref() == Some(DESKTOP_ID),
        "the desktop still selects {:?} for Debian packages",
        selected.trim()
    );
    Ok(())
}

fn checked(command: &mut Command) -> Result<String> {
    let output = command
        .output()
        .with_context(|| format!("run {:?}", command.get_program()))?;
    ensure!(
        output.status.success(),
        "{:?} exited with {}: {}",
        command.get_program(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
