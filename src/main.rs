#[cfg(feature = "desktop")]
mod ardia_release;
#[cfg(feature = "desktop")]
mod browser_profiles;
mod deb;
#[cfg(feature = "desktop")]
mod desktop;
#[cfg(feature = "desktop")]
mod desktop_install;
#[cfg(feature = "desktop")]
mod local_deb;
#[cfg(feature = "desktop")]
mod local_payload;
#[cfg(feature = "desktop")]
mod native_chatgpt;
#[cfg(feature = "desktop")]
mod native_menu;
mod pack;
mod payload;
#[cfg(feature = "desktop")]
mod publisher_catalog;
#[cfg(feature = "desktop")]
mod publisher_feed;
#[cfg(feature = "desktop")]
mod publisher_updates;
#[cfg(feature = "desktop")]
mod spotify_profile;
#[cfg(feature = "desktop")]
mod ubuntu;
#[cfg(feature = "desktop")]
mod ubuntu_apt_plan;
#[cfg(feature = "desktop")]
mod ubuntu_audio;
#[cfg(feature = "desktop")]
mod ubuntu_browser;
#[cfg(feature = "desktop")]
mod ubuntu_companion_guard;
#[cfg(feature = "desktop")]
mod ubuntu_display;
#[cfg(feature = "desktop")]
mod ubuntu_files;
#[cfg(feature = "desktop")]
mod ubuntu_folders;
#[cfg(feature = "desktop")]
mod ubuntu_host_wayland;
#[cfg(feature = "desktop")]
mod ubuntu_image;
#[cfg(feature = "desktop")]
mod ubuntu_launcher_icon;
#[cfg(feature = "desktop")]
mod ubuntu_mailto;
#[cfg(feature = "desktop")]
mod ubuntu_menu;
#[cfg(feature = "desktop")]
mod ubuntu_menu_metadata;
#[cfg(feature = "desktop")]
mod ubuntu_ports;
#[cfg(feature = "desktop")]
mod ubuntu_print_relay;
#[cfg(feature = "desktop")]
mod ubuntu_publisher;
#[cfg(feature = "desktop")]
mod ubuntu_release;
#[cfg(feature = "desktop")]
mod ubuntu_repository_hints;
#[cfg(feature = "desktop")]
mod ubuntu_wayland;
#[cfg(feature = "desktop")]
mod ubuntu_wayland_context;
#[cfg(feature = "desktop")]
mod update_overview;
#[cfg(feature = "desktop")]
mod vendor_profile;
mod vscode;
mod vscode_feed;
mod vscode_payload;
mod vscode_profile;

use std::env;
use std::path::Path;

use anyhow::{Context, Result, bail};

const USAGE: &str = "Usage:
  arch-deb inspect FILE.deb
  arch-deb pack FILE.deb REVISION OUTPUT_DIRECTORY
  arch-deb vscode [--root DIRECTORY] install [--version VERSION]
  arch-deb vscode [--root DIRECTORY] update
  arch-deb vscode [--root DIRECTORY] status
  arch-deb vscode [--root DIRECTORY] remove
  arch-deb desktop [--root DIRECTORY] [FILE.deb ...]
  arch-deb desktop [--root DIRECTORY] --check-updates
  arch-deb desktop --launch-ubuntu BACKEND RELEASE PACKAGE ARCH ENTRY SESSION [FILE ...]
  arch-deb desktop --launch-ubuntu-action container RELEASE PACKAGE ARCH ENTRY SESSION ACTION
  arch-deb desktop --uninstall-ubuntu container RELEASE PACKAGE ARCH ENTRY auto
  arch-deb desktop --open-ubuntu-link container RELEASE PACKAGE ARCH ENTRY SESSION URI
  arch-deb desktop-register [--default]

pack prepares a local pacman archive for a dependency-free amd64 package.
Use a higher positive REVISION when preparing an update.
Desktop commands require a build with --features desktop.";

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [help] if help == "--help" || help == "-h" => println!("{USAGE}"),
        [inspect, path] if inspect == "inspect" => {
            let package = deb::read(Path::new(path))?;
            println!("Package: {:?}", package.name);
            println!("Version: {:?}", package.version);
            println!("Architecture: {:?}", package.architecture);
            for key in pack::RELATION_FIELDS {
                if let Some(value) = package.fields.get(*key) {
                    println!("{key}: {value:?}");
                }
            }
            println!(
                "Additional control files: {:?}",
                package.maintainer_files.keys().collect::<Vec<_>>()
            );
        }
        [vscode, rest @ ..] if vscode == "vscode" => vscode::run(rest)?,
        #[cfg(feature = "desktop")]
        [helper, id, directory, release] if helper == "--ubuntu-host-wayland-helper" => {
            ubuntu_host_wayland::run_helper(
                id.to_str()
                    .context("Invalid Ubuntu container identifier.")?,
                directory
                    .to_str()
                    .context("Invalid Ubuntu Wayland directory.")?,
                release
                    .to_str()
                    .context("Invalid Ubuntu Wayland release.")?
                    .parse()?,
            )?;
        }
        #[cfg(feature = "desktop")]
        [desktop, rest @ ..] if desktop == "desktop" => {
            use std::path::PathBuf;

            let (root, files) = match rest {
                [flag, root, files @ ..] if flag == "--root" => (Some(PathBuf::from(root)), files),
                files => (None, files),
            };
            match files {
                [] => desktop::run_files(root, Vec::new())?,
                [flag, arguments @ ..] if flag == "--launch-ubuntu" => {
                    anyhow::ensure!(
                        root.is_none(),
                        "Ubuntu launchers use the desktop environment."
                    );
                    let (target, files) = ubuntu_menu::Target::from_args(arguments)?;
                    desktop::run_ubuntu_launcher(target, files)?;
                }
                [flag, arguments @ ..] if flag == "--launch-ubuntu-action" => {
                    anyhow::ensure!(
                        root.is_none(),
                        "Ubuntu menu actions use the desktop environment."
                    );
                    let (target, action) = ubuntu_menu::Target::action_from_args(arguments)?;
                    desktop::run_ubuntu_action(target, action)?;
                }
                [flag, arguments @ ..] if flag == "--uninstall-ubuntu" => {
                    anyhow::ensure!(
                        root.is_none(),
                        "Ubuntu menu actions use the desktop environment."
                    );
                    let target = ubuntu_menu::Target::uninstall_from_args(arguments)?;
                    desktop::run_ubuntu_uninstall(target)?;
                }
                [flag, uri] if flag == "--uninstall-native" => {
                    anyhow::ensure!(
                        root.is_none(),
                        "Native app shortcuts use the desktop environment."
                    );
                    let target = native_menu::Target::from_uri(
                        uri.to_str().context("Invalid native app uninstall link.")?,
                    )?;
                    desktop::run_native_uninstall(target)?;
                }
                [flag, arguments @ ..] if flag == "--open-ubuntu-link" => {
                    anyhow::ensure!(
                        root.is_none(),
                        "Ubuntu app links use the desktop environment."
                    );
                    let (target, link) = ubuntu_menu::Target::link_from_args(arguments)?;
                    desktop::run_ubuntu_link(target, link)?;
                }
                [flag] if flag == "--check-updates" => desktop::run_update(root)?,
                [flag, uri] if flag == "--update-link" => {
                    if uri == vscode::UPDATE_URI {
                        desktop::run_update(root)?;
                    } else {
                        let release = uri.to_str().and_then(ubuntu::vscode_arch_update_release);
                        anyhow::ensure!(
                            root.is_none(),
                            "Ubuntu updates use the desktop environment."
                        );
                        desktop::run_ubuntu_code_update(
                            release.context("Invalid Visual Studio Code update link.")?,
                        )?;
                    }
                }
                files if root.is_none() || files.len() == 1 => {
                    desktop::run_files(root, files.iter().map(PathBuf::from).collect())?;
                }
                _ => bail!("--root accepts a single native .deb file"),
            }
        }
        #[cfg(feature = "desktop")]
        [stage, directory] if stage == "desktop-stage-package" => {
            desktop_install::stage_package_entries(Path::new(directory))?;
        }
        #[cfg(feature = "desktop")]
        [register, rest @ ..] if register == "desktop-register" => {
            let make_default = match rest {
                [] => false,
                [flag] if flag == "--default" => true,
                _ => bail!("usage: arch-deb desktop-register [--default]"),
            };
            let launcher = desktop_install::register(make_default)?;
            println!("Registered Arch DEB Installer at {}", launcher.display());
        }
        #[cfg(not(feature = "desktop"))]
        [command, ..] if command == "desktop" || command == "desktop-register" => {
            bail!("build arch-deb with --features desktop to use desktop commands");
        }
        [pack, path, revision, output] if pack == "pack" => {
            let revision = revision
                .to_str()
                .and_then(|value| value.parse::<std::num::NonZeroU32>().ok())
                .context("REVISION must be a positive 32-bit integer")?;
            let output = pack::pack(deb::read(Path::new(path))?, revision, Path::new(output))?;
            println!("{}", output.display());
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}
