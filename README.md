# Arch DEB

Install and manage Debian application packages on Arch Linux from a GTK desktop installer. Double-click a `.deb` to review it, then launch, update, or uninstall the app from **Arch DEB Installer**. Arch DEB uses pacman for compatible packages and a shared Ubuntu userspace for packages that need Debian dependencies or setup scripts. Both paths run on the Arch Linux kernel without a VM or the AUR.

## Install Arch DEB

### Install with pacman

On up-to-date x86-64 Arch Linux, download the `.pkg.tar.zst` and `SHA256SUMS` from the [latest GitHub release](https://github.com/EricKrouss/arch-deb/releases/latest). From the download directory, verify and install the package:

```sh
sha256sum -c SHA256SUMS
sudo pacman -U ./arch-deb-0.1.0-1-x86_64.pkg.tar.zst
```

Substitute the filename from the release you downloaded. The package adds **Arch DEB Installer** to the applications menu, registers a `.deb` handler for **Open With**, and installs the Dolphin right-click action. Run `arch-deb desktop-register --default` as your regular desktop user to make it the double-click handler or migrate launchers from a previous source install. To update the installer, install the newer release package with `pacman -U`. To remove it, run `sudo pacman -R arch-deb`. Uninstall any managed apps you also want to remove through Arch DEB first.

The GitHub release includes a SHA-256 checksum. Installation uses your pacman policy for unsigned local packages. Pacman resolves installer dependencies from your configured Arch repositories. [Pacman configuration](https://man.archlinux.org/man/pacman.conf.5)

### Build from source

Build from source on an up-to-date x86-64 Arch Linux or ARM64 Arch Linux ARM system. The desktop build requires GTK 4.14 or later. Install the tools below from your configured Arch repositories. If you already manage Rust with rustup, use your existing stable toolchain and omit the `rust` package.

```sh
sudo pacman -S --needed base-devel git rust gtk4 xz zstd curl gnupg polkit xdg-utils desktop-file-utils
git clone https://github.com/EricKrouss/arch-deb.git
cd arch-deb
cargo build --release --locked --features desktop
./target/release/arch-deb desktop-register --default
```

For a source install, run the registration command as your regular desktop user. It copies the executable to `~/.local/share/arch-deb/bin/` (or the equivalent under `$XDG_DATA_HOME`), creates the application-menu entry, and adds **Install with Arch DEB Installer** to the Dolphin context menu for local `.deb` files. `--default` makes it the double-click handler. Omit that flag to leave your current file association in place. Rerun registration after rebuilding to update the installed copy.

Keep your desktop’s polkit authentication agent running so package transactions can prompt for approval. The first compatibility install offers to install rootless Podman from Arch Extra if needed. Rootless Podman requires subordinate UID and GID ranges for your desktop account. [Rootless Podman requirements](https://docs.podman.io/en/latest/markdown/podman.1.html#rootless-mode)

## Install, launch, update, and uninstall apps

1. Open the publisher’s `.deb`. Check the package name, version, architecture, publisher status, and **Install destination**, then select **Install**.
2. Use **Launch** in the installer or open the managed entry in your desktop’s applications menu. For a compatible app that needs your Arch home, keychain, or desktop services, select **Launch options → Use Arch desktop and keychain…**, then reopen the app.
3. Select the installed app and use **Update** for native imports or **Update app…** for Ubuntu imports. **Check for updates…** in the installer header checks managed apps together. You can also open a newer `.deb` directly.
4. Choose **Uninstall** in the installer or use the managed app’s **Uninstall** desktop-entry action where your launcher exposes it. The package manager handles removal. Your home-directory documents and settings are separate from package files.

### Which installation path does my app use?

| Destination | How it works | Typical use |
| --- | --- | --- |
| **Arch Linux · pacman** | Arch DEB checks the payload and dependency mapping and builds a local package for pacman. | Compatible generic packages and reviewed vendor profiles. |
| **Ubuntu LTS · Container** | APT resolves dependencies and dpkg runs Debian setup inside a rootless environment shared by apps for that Ubuntu release. | Packages that depend on Ubuntu libraries, Debian maintainer scripts, or other APT packages. |

The compatibility releases are **22.04, 24.04, and 26.04 LTS**. Arch DEB can infer a release from a package version and reuse an installed environment. A fresh install without a release hint defaults to **24.04 LTS**. Use **Install options → Compatibility options…** to pick another release. Open several `.deb` files together when they need to be resolved in the same APT transaction.

The native path uses your pacman signature policy for the generated local archive. Publisher verification checks the original package. Consult the [desktop guide](docs/desktop-guide.md#ubuntu-compatibility-preview) for services, backups, configuration recovery, and the different desktop launch modes.

## Signed publisher updates

The installer first displays local package information and looks up a trusted update feed in the background. For a known publisher, it verifies the signed index and checks the downloaded file’s package name, version, architecture, size, and SHA-256. It saves a verified feed with the app and requests approval before applying a newer package.

| App | Supported publisher update route |
| --- | --- |
| **Visual Studio Code Stable** | Microsoft’s signed APT feed. The reviewed x86-64 profile uses pacman. The official ARM64 `.deb` uses the Ubuntu path. For supported builds launched through Arch DEB, VS Code’s **Help → Check for Updates** retains its built-in check, and **Download Available Update** opens Arch DEB’s update review. |
| **Google Chrome Stable, Brave Stable, Spotify** | Reviewed native x86-64 profiles with each vendor’s signed APT feed. |
| **ChatGPT** | OpenAI’s signed Debian feed for matching imports. Arch DEB can also check an existing native installation from OpenAI’s Arch repository. |
| **Firefox, Thunderbird** | Mozilla’s signed APT feed. For supported Ubuntu Snap transition packages, Arch DEB offers Mozilla’s `.deb`. |
| **Ardia** | The publisher’s signed stable Linux release manifest for the `amd64` Ubuntu import. |
| **Other packages** | An existing trusted feed, or a signed HTTPS APT feed you approve. A compatible repository definition bundled with a package can prefill its details. |

When adding an unfamiliar feed, verify the publisher’s full signing-key fingerprint independently. Use **Manage update feed…** for a native import or **App update options** for an Ubuntu import. If there is no signed feed for the app, a newer publisher `.deb` can still be installed manually. Ubuntu **Update Ubuntu** maintains dependencies from the compatibility environment’s configured repositories.

## Desktop integration and limits

- **Files, keychain, and desktop services.** Use **Arch desktop and keychain** for trusted graphical apps that need your live Arch profile paths, session bus, and desktop wallet. The app uses Ubuntu compatibility libraries where needed and shares your Arch user’s desktop access. The app controls which integrations it supports. For example, Ardia 0.2.50 discovers Evolution Data Server calendars, while KDE calendar apps such as Merkuro use Akonadi. [Ardia’s Linux calendar discovery](https://github.com/ardia-browser/ardia/blob/69e5280a565172ace3c379915d3a7f0256e136fb/engine/ardiacore-linux/src/ardia/linux/ac_linux_calendar_eds.cc#L404-L417) · [KDE Merkuro calendar backend](https://github.com/KDE/merkuro#does-merkuro-use-akonadi)
- **Taskbar and application menu.** Pin a managed application from its desktop entry or running window where your desktop supports it. Wayland window matching depends on the app’s reported ID. A private display viewer has a single taskbar entry for its session.
- **Package compatibility.** The Ubuntu path covers many packages that need Debian’s package tools, user services, or libraries. Packages that require a different kernel, host kernel modules, or unsupported hardware and desktop APIs are outside its scope. Native conversion is more restrictive. The installer explains when it needs to switch an app to Ubuntu.
- **CPU architecture.** Build and install for the host CPU. The installer handles matching `amd64` or `arm64` packages and eligible `all` packages. Supported 32-bit packages on the Ubuntu path depend on the host kernel and CPU’s compatibility support. Cross-CPU emulation is outside the project’s scope.

## Data and backups

Arch DEB stores its records under `$XDG_STATE_HOME/arch-deb` and download cache under `$XDG_CACHE_HOME/arch-deb`, normally `~/.local/state/arch-deb` and `~/.cache/arch-deb`. Podman manages the Ubuntu filesystems in its rootless storage. To move an environment, use **Ubuntu backups → Export backup…** and then **Restore Ubuntu backup…** on a compatible Arch system. If an app uses the Arch desktop launch mode, back up any profiles and documents it keeps in your Arch home separately. [Backups and cleanup](docs/desktop-guide.md#repair-backups-and-cleanup)

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| A `.deb` still opens in PeaZip or another archive manager | Run `desktop-register --default` again as your desktop user. `xdg-mime query default application/vnd.debian.binary-package` should print `org.archdeb.Installer.desktop`. You can also use **Open With** or Dolphin’s install action. |
| Ubuntu installation reports a user namespace or UID/GID mapping error | Run the installer as your regular user in your Arch desktop session. Check the rootless Podman setup and your account’s mappings in `/etc/subuid` and `/etc/subgid`. [Podman rootless mode](https://docs.podman.io/en/latest/markdown/podman.1.html#rootless-mode) |
| APT reports “Temporary failure resolving” Ubuntu mirrors | Check host DNS with `getent hosts archive.ubuntu.com security.ubuntu.com`. If the host resolves both, compare the resolver from the affected Ubuntu environment and include the displayed APT error when reporting the issue. |
| A package setup was interrupted | Reopen Arch DEB and use **Resume configuration** for the affected Ubuntu release. If a required package archive is unavailable, follow the recovery dialog to supply the approved archive. [Configuration and recovery](docs/desktop-guide.md#rollback-and-package-configuration) |
| An update feed cannot verify the package | Check the exact version, CPU architecture, repository channel, and publisher fingerprint. A feed may have removed an older file or rotated its signing key. Review a corrected feed before retrying. [Publisher feeds and app updates](docs/desktop-guide.md#publisher-feeds-and-app-updates) |

## Command line

The desktop build also includes these commands. Build without `--features desktop` for a CLI-only binary.

```sh
./target/release/arch-deb --help
./target/release/arch-deb inspect ./example.deb
./target/release/arch-deb pack ./example.deb 1 ./packages
./target/release/arch-deb vscode status
```

`inspect` shows Debian control metadata. `pack` is a standalone converter for eligible dependency-free `amd64` packages. The desktop installer handles broader dependency mapping and Ubuntu routing. See the [VS Code CLI guide](docs/desktop-guide.md#command-line-vs-code) for installation, version selection, updates, and removal.

## Development and tests

```sh
cargo test --locked
cargo test --locked --features desktop
```

The [testing guide](docs/testing.md) documents opt-in Podman and graphical tests, including signed update fixtures, rollback, package configuration, and desktop activation. The [desktop guide](docs/desktop-guide.md) covers the installer’s full set of workflows.

To rebuild the Arch package on x86-64, run `makepkg -D packaging/arch --check` as a regular user from the source checkout with its build and runtime dependencies installed. This uses the same `PKGBUILD` as the GitHub package. [makepkg manual](https://man.archlinux.org/man/makepkg.8)
