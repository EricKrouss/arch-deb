# Arch DEB desktop guide

Start with the [installation instructions](../README.md#install-arch-deb). This guide covers managed apps, Ubuntu environments, desktop integration, and recovery.

## Desktop installer

Build the desktop edition on x86-64 Arch or ARM64 Arch Linux ARM with Rust, GTK 4.14 or later, and the system xz and zstd libraries. Install `xdg-utils` for file associations and `desktop-file-utils` for the **Open With** cache. The installer uses polkit and your desktop’s authentication agent for graphical administrator approval. Register it for your account once.

```sh
cargo build --release --locked --features desktop
./target/release/arch-deb desktop-register --default
```

This build includes native pacman installation and rootless Ubuntu containers. Both paths work without a virtual machine or hardware virtualization. The containers use the Arch host’s Linux kernel and require Podman. They can run Ubuntu’s systemd when you enable system services. Packages that need to boot an Ubuntu kernel or load its kernel modules are outside the container’s compatibility scope.

Double-click a `.deb`, or right-click it in Dolphin and choose **Install with Arch DEB Installer**. Review the app’s name, version, architecture, publisher, and **Install destination**, then choose **Install**. Arch DEB selects pacman for compatible packages or a shared Ubuntu compatibility environment when needed. Local maintainers are shown as unverified. The desktop can prompt for administrator approval when a task needs it.

Open **Arch DEB Installer** from the applications menu, select an installed app, and choose **Update**. ChatGPT installed from the official OpenAI Arch repository checks the signed native packages. ChatGPT imported from a `.deb` checks OpenAI’s signed Debian repository. Other imports can be linked to a signed APT feed by entering its HTTPS repository and signing-key URLs, suite, component, and publisher fingerprint in the update dialog. Get the fingerprint from the publisher’s documentation.

When you open a `.deb`, Arch DEB looks for an existing trusted source or a built-in publisher profile. The local preview appears first. The background lookup verifies the publisher’s signed index and matches the exact file’s name, version, architecture, size, and SHA-256. A matching feed is saved when that package is installed. The installed app’s **Publisher** field shows verification when the saved feed matches the installed archive’s recorded checksum, including after reopening the installer. The built-in profiles cover ChatGPT, VS Code Stable, Brave Stable, Google Chrome, Spotify, Mozilla Firefox Stable, and Mozilla Thunderbird. Feed verification and Arch installation compatibility are checked independently. For other publishers, the update dialog still accepts a signed source you trust.

The check reads and verifies repository metadata and reuses cached package indexes. Arch DEB downloads the exact approved app package only after confirmation. If the feed removed the installed version from its index, the confirmation explains when applying a newer signed release links the installation to that feed.

Ardia’s stable `amd64` `.deb` uses **Update app…** in its Ubuntu compatibility environment. Arch DEB checks the publisher’s signed Linux release manifest and verifies the `.deb` filename, size, and SHA-256 before letting APT apply it. The check follows stable releases. Ubuntu’s repositories continue to supply the app’s dependencies. [Ardia Linux update signing](https://github.com/ardia-browser/ardia/blob/v0.2.50/docs/linux-ci.md)

For a native app installed from a `.deb`, choose **Update options → Manage update feed…** to add a feed or replace the current settings. Enter the full signing key fingerprint from the publisher. Arch DEB verifies the proposed feed before saving it and asks separately before applying an update.

You can also open a newer publisher `.deb` directly or choose **Uninstall** for a managed native import. Package preview reads control metadata immediately. Arch DEB validates and converts the full archive for pacman. These actions preserve user files. Debian setup scripts run through the Ubuntu route below.

Right-click a managed app in the applications menu and choose **Uninstall** to review its removal. The installer uses pacman for its native imports and APT for apps managed in Ubuntu. Shortcuts installed by an Ubuntu suite name the owning package in their menu. Existing native imports receive the action the next time Arch DEB installs or updates their package.

If the full file check finds a Debian-specific layout, Arch DEB shows the compatibility destination for the same archive. Choose **Install** again to approve that destination. This also covers data-only packages.

On ARM64 Arch, the desktop installer can convert compatible generic `arm64` and architecture-independent `.deb` packages for pacman. It checks executable architectures and uses reviewed Arch Linux ARM dependency mappings. Signed update feeds can offer `arm64` and architecture-independent packages. For packages that need additional Ubuntu dependencies or setup scripts, the **Install destination** shows the compatibility release.

For Google Chrome Stable, Brave Stable, and Spotify, open the publisher's `amd64` `.deb`. Once installed, choose **Launch**, **Update**, or **Uninstall** in Arch DEB Installer. The apps also appear in your application menu. Pacman installs their dependencies from the configured Arch repositories. The browser profiles use the Chromium user-namespace sandbox, and Spotify uses the matching multimedia libraries from Arch Extra. The signed-feed profiles for additional Chrome channels identify packages, while the Chrome compatibility profile covers Stable.

If pacman reports that `google-chrome`, `brave-bin`, or `spotify` owns the corresponding launcher, the installer can remove that existing package after a separate confirmation. The reviewed `.deb` stays selected, and personal profiles and settings stay on disk.

For the native Microsoft VS Code Stable build on x86-64 Arch, the selected file must match Microsoft's signed index. **Help → Check for Updates** retains Microsoft's built-in check. When it offers **Download Available Update**, that action opens Arch DEB Installer, verifies the current signed package candidate, and asks before updating through pacman. You can also start the check in Arch DEB Installer. On an older Arch DEB installation without this integration, use the installer's **Update** action once to install the revised native package.

To roll back a native VS Code installation managed by Arch DEB, open an older Microsoft `.deb` that still appears in the signed index. Select **Install Older Version…** and review the installed and selected versions before approving the pacman transaction. You can check for the current version from VS Code’s **Help** menu or from Arch DEB Installer afterward.

If pacman already has a `code` or `visual-studio-code-bin` installation, the installer identifies it and offers a separately confirmed **Remove existing installation** action. You can then install the reviewed Microsoft package from the same window. Your user settings and projects are kept.

On ARM64 Arch, open Microsoft's official ARM64 VS Code `.deb` and select **Install**. The installer checks the package against Microsoft's signed ARM64 index and installs it in the selected Ubuntu release. The installed editor offers **Launch**, **Update app…**, and **Uninstall** in Arch DEB Installer. If the standard VS Code setup leaves an empty Ubuntu signing keyring after installation or an update, Arch DEB restores Microsoft's pinned public key. It also checks for that condition before refreshing APT. [Microsoft's Linux setup documentation](https://code.visualstudio.com/docs/setup/linux)

For verified Microsoft VS Code installations in Ubuntu on x86-64 and ARM64, open the editor through Arch DEB. **Help → Check for Updates** runs Code’s normal check. When available, **Download Available Update** opens Arch DEB’s signed update review for that Ubuntu release. Both launch modes adapt recognized Code builds and keep the dpkg package files intact. **Update app…** is available from the installer for any linked Code build.

Run the registration command without `--default` to add the launcher and context menu while retaining your current double-click preference. Existing archive viewers remain available through **Open With**.

### Ubuntu compatibility preview

Choose **Install** when the **Install destination** shows an Ubuntu compatibility release. Apps and dependencies share one rootless environment per release. Use **Install options → Compatibility options…** to choose Ubuntu 22.04, 24.04, or 26.04 LTS manually, review a publisher’s bundled key, or change package setup options. Select multiple files together to let APT resolve them in one transaction. Reopening a `.deb` for an app managed in one Ubuntu release offers to install it in that same release, including packages that can also run directly on Arch. If the app is managed in several Ubuntu releases, choose which release to change. An existing pacman installation takes priority when both paths are available. On first use, Arch DEB asks for administrator approval to install Podman from Arch Extra if needed, then verifies Canonical’s signed Ubuntu Base checksum and creates the Ubuntu container for the host architecture. Rootless Podman needs subordinate UID and GID ranges for the desktop user. [Ubuntu image verification](https://documentation.ubuntu.com/security/software-integrity/image-verification/) · [Podman rootless setup](https://docs.podman.io/en/latest/markdown/podman.1.html#rootless-mode)

Ubuntu ships Firefox and, starting with 24.04 LTS, Thunderbird `.deb` packages that start Snap installations. Open one of these files on its own and choose **Get Firefox from Mozilla…** or **Get Thunderbird from Mozilla…**. Arch DEB checks Mozilla’s signed APT feed for a `.deb` that matches your CPU and shows the package for review. After installation the app appears in the Arch applications menu, and **Update app…** checks its Mozilla feed. Ubuntu updates keep the Mozilla app installed. If pacman already manages the app, Arch DEB identifies the existing installation. [Ubuntu’s Firefox package](https://packages.ubuntu.com/noble/firefox) · [Ubuntu’s Thunderbird package](https://packages.ubuntu.com/resolute/thunderbird) · [Mozilla’s Thunderbird installation instructions](https://support.mozilla.org/en-US/kb/installing-thunderbird-linux)

For a new installation, Arch DEB selects the Ubuntu release when every package version names the same recognized release. For example, `3.2.2-1ubuntu0.26.04.1` suggests Ubuntu 26.04 LTS. If the package gives no release, Arch DEB can reuse a ready environment, preferring 24.04 LTS. It uses 24.04 LTS when creating the first environment without a release hint. If packages for a new installation name different releases, choose the target before installing. [Ubuntu package version conventions](https://ubuntu.com/project/docs/how-ubuntu-is-made/concepts/version-strings/)

### First-time setup

Before downloading Ubuntu for a new environment, Arch DEB checks whether Podman can use your account’s subordinate user and group IDs. If the check reports a user namespace or mapping helper error, reopen the installer from your regular Arch desktop session and retry.

Arch DEB stages package downloads, Ubuntu base images, and backup work in its per-user state and cache directories. These use `$XDG_STATE_HOME` and `$XDG_CACHE_HOME`, defaulting to `~/.local/state` and `~/.cache`. Installed Ubuntu apps share the same dependency store for their release. The finished backup goes to the location you choose.

Arch DEB initializes a stock empty Ubuntu hosts file with the environment’s own loopback names so package setup and services can resolve their hostname locally. Custom hosts files are preserved.

To install local files in an existing Ubuntu environment without downloading packages, select **Advanced options → Install without downloads**. APT uses the selected files, installed dependencies, and cached packages that match the saved repository indexes. If a required file is missing or its checksum differs, supply the needed `.deb` files with the app or retry with downloads enabled. Package scripts still run inside the Ubuntu environment.

Ubuntu imports appear separately in the installed-app selector. The **Ubuntu LTS · Container** entry for each installed release gives you **Update Ubuntu** and **Files…**, even after you uninstall every imported app in that release. **Update Ubuntu** refreshes the guest’s configured signed APT sources and applies available upgrades within the selected Ubuntu release. APT can install a new dependency or propose replacing an obsolete package. **Uninstall** uses APT to resolve the selected package’s removal while preserving its registered configuration files. Debian scripts run inside the container, and package operations use the Ubuntu package database. [Ubuntu package-management documentation](https://ubuntu.com/server/docs/how-to/software/package-management/)

Ubuntu enables the matching 32-bit architecture when a selected `.deb` targets it or declares a dependency or recommendation for it. The architecture is i386 on x86-64 and armhf on ARM64 systems whose CPU and Arch kernel support AArch32 userspace. Arch DEB configures signed Ubuntu Ports indexes for armhf when the installed Ubuntu release’s sources need them. If a publisher calls for 32-bit libraries indirectly, choose **Advanced options → Enable 32-bit Ubuntu packages** during installation. Later installs and updates in the selected release can use both architectures. [Ubuntu’s supported architectures](https://ubuntu.com/project/docs/how-ubuntu-is-made/concepts/supported-architectures/) · [Linux AArch32 support](https://docs.kernel.org/arch/arm64/asymmetric-32bit.html)

### Services and local ports

For a package that installs a systemd service, select **Run Ubuntu system services** during install review, or choose **Enable services…** from an existing container’s entry. Arch DEB prepares a copy of the environment with systemd and D-Bus, verifies that it starts, and keeps the previous container in Podman. This option requires cgroup v2. Enabled services can keep running after you close the installer. Use **Stop services…** and **Start services** from the same entry. Operations that need the Ubuntu environment, such as an install or app launch, can also start it. [Podman systemd mode](https://docs.podman.io/en/latest/markdown/podman-create.1.html#systemdtrue--false--always)

For packages that ship systemd user services, select the installed app and choose **User services…** while its Ubuntu environment is running. **Start…** runs the selected unit as the Ubuntu app user and enables automatic startup where the unit supports it. **Stop…** stops the unit and disables automatic startup. Arch DEB sets up the Ubuntu user manager on first use and leaves the Arch user manager separate.

To connect to an Ubuntu service from Arch, select its running environment and choose **Local access…**. Enter the Ubuntu service’s TCP port. Leave the Arch port blank to choose an available port, then use the displayed `127.0.0.1` address on Arch. The Ubuntu service must accept connections on `127.0.0.1` inside its own environment. Arch DEB can install the relay package from Ubuntu’s signed repositories on first use. Forwarded ports accept connections from applications on the Arch machine and close when you stop forwarding, stop the Ubuntu services, or close the installer.

### Repair, backups, and cleanup

If Podman loses temporary files for an existing Ubuntu container, its environment entry may show **Restart repair needed**. Choose **Repair Ubuntu…** to recheck the original and, if it still needs repair, create and verify a local copy with the installed packages, settings, and files. The installer switches to the recovered container after it checks the package database and keeps the original in Podman. [Podman container snapshots](https://docs.podman.io/en/stable/markdown/podman-commit.1.html)

To move a shared Ubuntu environment, select its release and choose **Ubuntu backups → Export backup…** in the header. The private backup file includes the installed apps and shared dependencies, their data inside Ubuntu, saved publisher approvals, and available recovery archives. Close the release’s private app window and finish any pending package configuration before exporting. The file is unencrypted, so store it with the same care as the app data it contains.

On the destination Arch system, choose **Ubuntu backups → Restore Ubuntu backup…**, then review the release and CPU architecture. Restore requires a backup you trust, a matching CPU architecture, and an unused Ubuntu release on that system. Arch DEB checks the files and verifies the Ubuntu package database in an offline rootless container before publishing the restored environment. The original packages continue to use a single set of Ubuntu dependencies. If the backup includes Ubuntu system services, use **Start services** when you’re ready to run them.

If APT needs to remove additional packages during an install, update, or uninstall, the installer shows the full removal list with names, architectures, and installed versions. Cancel to keep the packages or approve the listed removals. Before running dpkg, APT checks that the proposed removals still match what you approved. Uninstalling a single package takes one confirmation, and routine uninstall keeps unrelated automatic dependencies installed. [APT package hook](https://manpages.ubuntu.com/manpages/noble/man5/apt.conf.5.html)

Choose **Remove unused packages…** from an Ubuntu container’s entry to review the dependencies APT no longer needs in that release. The installer asks for approval even when only one package can be removed. Cleanup preserves dpkg configuration files and leaves dependencies that are still needed installed. [APT manual](https://manpages.debian.org/bookworm/apt/apt-get.8.en.html)

To delete system configuration left by an uninstalled package, select its Ubuntu container, then choose **Package cleanup options → Remove saved package configuration…**. Select the packages you want to clean up and confirm the list. Ubuntu’s dpkg removes their saved configuration and runs the packages’ purge scripts, which may also remove system data those packages created. Each selected package must still be uninstalled when cleanup starts. [Ubuntu dpkg manual](https://manpages.ubuntu.com/manpages/noble/man1/dpkg.1.html)

### Publisher feeds and app updates

For known publishers, Arch DEB checks the imported file against the publisher’s authenticated package index. An exact match links the package to that publisher’s feed in its Ubuntu release.

When a single Ubuntu `.deb` includes one usable HTTPS APT source and its public signing key, the install review shows the repository and OpenPGP fingerprint. Choose **Use the bundled key for updates** if you trust the package’s supplied key. You can also select an installed app and choose **Add update feed…**, then **Use bundled key**. Arch DEB verifies the signed index and requires it to list the exact `.deb` before saving the feed. Check the fingerprint against the publisher’s documentation if you need independent confirmation of the key. [APT source format and signing keys](https://manpages.debian.org/bookworm/apt/sources.list.5.en.html)

For other publishers, a usable `.sources` or `.list` entry inside the package can fill in the repository, suite, and component in **Add update feed…**. Enter the signing key URL and full fingerprint from the publisher’s documentation, then choose **Verify and add feed**.

If a publisher changes its repository or rotates its signing key, select the installed Ubuntu app and choose **App update options → Change update feed…**. Enter the replacement details and full fingerprint from the publisher’s documentation. Arch DEB keeps the current binding until it verifies the replacement. You review any offered update separately.

**Update app…** checks for a newer version before downloading any package. In a container, an app without a linked publisher feed uses the selected Ubuntu release’s configured signed APT sources. The installer shows the proposed version and asks before applying it together with any dependencies APT needs. **Update Ubuntu** updates the whole environment. To add a publisher feed, choose **Add update feed…** in the menu beside **Update app…**.

Choose **Check for updates…** in the installer header to see which managed Arch and Ubuntu apps have updates available. For apps using the same Debian repository, suite, component, and signing configuration, the check shares one freshly verified repository snapshot within Arch or within the same Ubuntu release. Apps using Ubuntu’s configured APT sources share one metadata refresh per release. **Review update** opens the selected app’s update confirmation. Package downloads and installation start after approval.

When **Update app…** or **Update Ubuntu** uses the container’s configured APT sources, Arch DEB saves the exact archive for every managed package upgraded in that transaction. **Resume configuration** keeps the archives if setup is interrupted, and **Reinstall this version…** can use them after the repository stops offering those versions. APT still resolves dependencies and any proposed removals for the update. [APT archive authentication](https://manpages.ubuntu.com/manpages/noble/man8/apt-secure.8.html)

### Rollback and package configuration

To roll back an app in Ubuntu, open its older `.deb` and choose **Install**. Review the downgrade prompt before approving the change. Select a matching `.deb` for each package that needs to be downgraded together. APT continues to resolve the plan, and Arch DEB separately asks about any additional removals.

Choose **Reinstall this version…** from the menu beside **Update app…** to restore the selected Ubuntu container package from its original `.deb`. The action uses a saved archive or looks for matching bytes in the approved signed publisher feed. It checks the archive’s saved checksum, reinstalls the selected version, and keeps edited dpkg configuration files by default. It stops if APT proposes changing other packages or the archive declares a replacement or conflict that could affect another installed package. Select **Show package configuration** to answer package prompts when the graphical configuration tools are already set up.

To change an installed Ubuntu package’s setup answers, select it and choose **App update options → Reconfigure package…**. Ubuntu runs the package’s installed setup scripts in the private configuration window. Packages with Debconf questions let you revisit your answers. Setup scripts can restart services in that Ubuntu release. If Ubuntu still has unfinished package work after an interruption, choose **Resume configuration** before trying again. [Debconf’s dpkg-reconfigure manual](https://manpages.debian.org/bookworm/debconf/dpkg-reconfigure.8.en.html)

For an app with a linked publisher feed, **Update app…** checks that feed’s signed index. Ubuntu’s APT installs the verified bytes and resolves dependencies. The feed stays linked when a signed update switches between an architecture-independent `.deb` and a package for the machine’s CPU. The update review shows the change of architecture. Installed 32-bit packages continue to check their own architecture. A package installed before archive checksums were recorded can save a feed and receive signed updates. Its installed bytes can be verified after installing a signed update.

In a rootless Ubuntu container, select **Use the publisher’s signed repository for dependencies** during a single-file install or signed app update if the app needs packages from that feed. For a multi-file install, open **Publisher repositories for dependencies** and approve each publisher feed you want available to the batch. The installer can reuse a catalog entry or a previously approved feed for the selected release. For a new publisher, enter its repository and signing details from its documentation. The installer verifies each approved `.deb` against its own signed index and passes all reviewed files to one APT transaction. When 32-bit support is enabled, APT can use signed publisher dependencies for both architectures. The installer excludes conflicting names claimed by different feeds and protects packages and virtual names already supplied by the configured Ubuntu repositories.

If setup is interrupted, **Resume configuration** keeps the approved dependency archives and their publisher verification along with the app’s archive. Publisher dependencies remain automatic in APT, so they can be upgraded with the app and reviewed for cleanup after uninstall.

Choose **Show package configuration** during an Ubuntu install or update to answer Debconf questions and dpkg configuration-file prompts in the private Ubuntu window. The standard path keeps edited configuration files and applies default answers. Closing that window interrupts the transaction. In a container with system services enabled, its other service units keep running. **Resume configuration** repairs the affected release with those same defaults and can run before the private window has been set up. When a local package needs reinstalling, the rootless container installer uses its saved archive. If that copy is missing, it can fetch the exact version from the approved signed publisher feed when the download matches the original checksum. You can also use **Choose original .deb files…** in the recovery dialog. Each file must match a half-installed package’s name, version, and architecture and any saved checksum. To answer prompts while resuming, select **Show package configuration** after the graphical tools have been installed.

If the installer exits during interactive setup in a container with system services enabled, reopen it and choose **Resume configuration**. The installer stops any surviving process from the previous setup before continuing package recovery. Other services in the same container can keep running.

When Resume finishes configuring an interrupted install or upgrade, it keeps the reviewed `.deb` for **Reinstall this version…** if the transaction record establishes which archive Ubuntu unpacked. A matching publisher verification is preserved with that archive. This also works when the original downloaded file has been removed.

If configuration fails again after Ubuntu has unpacked an original `.deb` selected in the recovery dialog, **Resume configuration** keeps that unpack record across restarts. After configuration succeeds, **Reinstall this version…** uses the same cached archive.

### Launch on the Arch desktop

For an Ubuntu-managed graphical app that needs to work with your Arch browser profiles or keychain, choose **Launch options → Use Arch desktop and keychain…** and confirm once. After that, **Launch** and the applications-menu shortcut use your Arch account’s live home directory, XDG profile paths, desktop D-Bus, and wallet. The app can access the same data and services as other software running under your Arch account. Enable this for software you trust, including the packages in its shared Ubuntu compatibility environment. Arch DEB uses Bubblewrap from Arch Extra to map the shared Ubuntu binaries and libraries into the process. APT and package setup continue to run in the compatibility environment.

Close existing app windows before switching to the Arch desktop. The app will read its standard Arch profile paths on the next launch. Use **Launch options → Use Ubuntu session…** to switch its default back. The app’s own importer determines which browsers and data it can read. Compatibility apps that require a terminal use the Ubuntu session. Microsoft’s verified Ubuntu build of VS Code also supports Arch desktop mode. Its **Download Available Update** action opens the signed update review through the Arch desktop’s OpenURI portal.

When the Arch desktop portal is available, external web, email, and registered app links opened through `xdg-open` or GIO use your Arch desktop’s handlers. Choose your default browser and mail app in Arch’s desktop settings.

In Arch desktop mode, choose **Open file…** to open an original document from your Arch home or another shared location. Apps that can open several documents offer **Open files…**. Apps that open folders offer **Open folder…**, either as the main action or under **Open options**. **Open With** in the file manager uses the same original paths. To manage copies already stored inside Ubuntu, select the Ubuntu release in Arch DEB Installer and choose **Files…**.

When a separate Ardia installation is present, enabling Arch desktop mode for the managed Ardia build gives it its own persistent profile under `$XDG_CONFIG_HOME/arch-deb/ardia` (normally `~/.config/arch-deb/ardia`). Its importer reads the usual Arch browser profile locations and uses the same desktop keychain.

### Launch with an Ubuntu session

With the Ubuntu session selected on an Arch Wayland desktop, **Launch** opens Wayland-capable compatibility apps as individual Arch windows. Apps use the Arch kernel and compositor. App settings stay with the shared Ubuntu environment for that release. The display connection supports normal window input and copy and paste while an app has focus. Use **Open With** or **Files…** to pass documents to an app.

For X11-only apps, choose **Launch options → Launch in private X11 window**. That mode is also the default on an Arch X11 desktop. **Launch in private Wayland window** starts the isolated Weston session. The private modes can install TigerVNC Viewer from Arch Extra and their session tools from Ubuntu’s signed repositories on first use.

Ubuntu apps that use the Linux Secret Service can save sign-ins in the release’s GNOME Keyring. Choose a password when the private window asks you to create the keyring. Its files stay with the Ubuntu app user and are included in an Ubuntu backup. Closing the private window stops the keyring, so apps may ask you to unlock it when you open a new window.

On Arch, open **Launch options → Remember keyring unlock…** and enter the Ubuntu keyring password once. Arch DEB saves one unlock entry for the environment in KDE’s KWallet or the Arch desktop’s Secret Service. It tries that entry when starting a new Ubuntu app window. **Forget keyring unlock…** removes the saved unlock and preserves your Ubuntu app logins. An Ubuntu backup carries the guest keyring, and you use its original password to unlock it on a new machine.

On Ubuntu 26.04 with a supported AMD GPU, choose **Launch options → Launch with hardware graphics…** to use accelerated OpenGL in the private X11 window. This path uses rootless Podman with crun and installs its Mesa tools from Ubuntu’s signed repositories. It passes one AMD render handle to the X11 display and creates a temporary device alias inside Ubuntu. Closing the window removes the alias. An app can keep an already-open render handle until it closes that handle. [TigerVNC hardware acceleration](https://github.com/TigerVNC/tigervnc/releases/tag/v1.14.0)

### Desktop shortcuts and file associations

Ubuntu desktop entries can start an app over D-Bus in the private session. The same launch path handles documents and enabled app links, including desktop entries that use D-Bus for all three actions.

Apps that use standard desktop notifications can display short messages through Arch’s desktop notification service. The popup identifies the Ubuntu release. If the Arch notification service supports actions, opening a notification or clicking one of its buttons sends the action to the Ubuntu app that posted it. Closing the private Ubuntu window clears its active popups. [Desktop Notifications Specification](https://specifications.freedesktop.org/notification/latest-single/)

Ordinary application shortcuts, menu actions, and **Open With** use the active display mode for the same Ubuntu release. Close its app windows before choosing another display mode or changing sharing options.

Apps from managed Ubuntu packages that provide a visible desktop entry also appear in the Arch applications menu. Each entry uses the app’s name, its launcher icon when available, and its Ubuntu release. Menu categories and localized descriptions and search terms come from the app’s launcher. Arch DEB publishes PNG copies of packaged PNG and SVG icons. Actions declared by the app, such as Files’ **New Window**, run inside the same Ubuntu environment. The first use can install desktop action support from Ubuntu’s signed repositories. Arch DEB refreshes its entries after installs, upgrades, and removals, and refreshes entries for existing apps when you register the installer. [Desktop Entry Specification](https://specifications.freedesktop.org/desktop-entry/latest/recognized-keys.html)

In KDE Plasma, right-click a running compatibility app and choose **Pin to Task Manager**. Individual Wayland windows use the managed launcher for their Ubuntu release when the app supplies a matching window ID. In Arch desktop mode, the installer also passes the managed launcher to the desktop. A private X11 or Wayland viewer still appears as a single window for its session.

For a suite such as LibreOffice, Arch DEB can also show launchers owned by its installed required packages. Choose **Launch** on the suite to select an app, or open the app directly from the Arch applications menu. The suite remains the entry to update or uninstall. Apps installed and managed individually keep their own entries.

Apps with terminal desktop entries use a compatibility terminal in the active display mode. For command-line tools without a desktop entry, select the Ubuntu environment and choose **Open Ubuntu Terminal…**. The shell runs as the regular Ubuntu app user inside that release. On first use, Arch DEB installs the terminal from the signed Ubuntu repositories.

If you install Ubuntu’s `cron` package, `crontab` in **Open Ubuntu Terminal…** manages the regular Ubuntu app user’s schedule. Enable **Run Ubuntu system services** to run scheduled jobs. They run inside that release while its services are running, even after you close the terminal.

For a local document, right-click it in your file manager and choose an Ubuntu app under **Open With**. Arch DEB offers the file types the app advertises and passes several files together when its launcher accepts them. In an Ubuntu session, the app opens copies in its Ubuntu environment’s `~/Host files` folder. To bring your edits back to Arch from that folder, choose **Save to Arch…** in the installer. [Desktop Entry file arguments](https://specifications.freedesktop.org/desktop-entry/latest/exec-variables.html)

### Audio, clipboard, and document sharing

Ubuntu apps using PulseAudio or the ALSA default output can play sound through the active Arch PipeWire or PulseAudio session. The first launch with audio available installs playback dependencies from the signed Ubuntu repositories. Audio ends when you close the private app window.

Choose **Launch options → Launch with microphone…** to share the default Arch audio input with apps in that private Ubuntu window. Confirm the request to make the input available through the guest’s PulseAudio and ALSA defaults. Closing the window ends the grant. Close an existing window before switching between a regular launch and a microphone-enabled launch for the same Ubuntu release.

Choose **Launch options → Launch with clipboard sharing…** to sync plain text copied on Arch or in a private Ubuntu X11 window. To share text you already copied, copy it again after launch. Select **Share microphone too** if the window needs both permissions. Clipboard sync stops when you close the private window. Close an existing window for the same Ubuntu release before changing its sharing permissions. [TigerVNC clipboard options](https://tigervnc.org/doc/vncviewer.html)

Choose **Files…** on an installed Ubuntu package and use **Import…** to copy a document to `~/Host files` inside that Ubuntu environment. Select the imported file and choose **Open in App**, use the adjacent menu for a private window, or open the document from the app’s file picker. The app session prepares this folder on first launch, so apps can save new documents there too. Use **Save to Arch…** in the installer to choose a destination for a saved file. The document folder belongs to the selected Ubuntu release and is shared by its apps.

Use **Import options → Import Folder…** to copy a project directory with its files, executable scripts, and internal relative links. Select the folder and choose **Open in App**. **Save to Arch…** asks where to put a new copy of the folder. If that name already exists, Arch DEB uses another name so you can keep both copies. Apps that advertise folder support also appear under **Open With** for folders.

### Printing and app links

For an app’s own **Print** command, choose **Print on Arch** (listed as **Arch-DEB** in some apps). The Arch print dialog opens for you to choose a printer or print to a file. The queue accepts PDF jobs up to 128 MiB and is available while the private Ubuntu window is open. Ubuntu environments with a configured CUPS server use their existing printing setup. [GTK print dialog](https://docs.gtk.org/gtk4/method.PrintDialog.print_file.html)

You can also select a PDF in **Files…** and choose **Print PDF…** to open the Arch print dialog for that copy. The installer removes the temporary copy when the dialog finishes.

Choose **App links…** on an installed Ubuntu container app to enable the custom link types it declares. This lets a desktop link, such as an app-specific sign-in callback, open in the app’s private Ubuntu window. Arch’s desktop chooses among its registered handlers. You can disable each link type in the same dialog. Arch DEB removes the association on uninstall or when an update removes the app’s handler. [Desktop Entry specification](https://specifications.freedesktop.org/desktop-entry/latest/exec-variables.html)

For a mail client such as Thunderbird, choose **App links… → Enable email links** to offer the app as a handler for `mailto:` links on Arch. Once the mail client is configured, opening an email link with that handler brings up a draft in the Ubuntu app. [The `mailto` URI standard](https://www.rfc-editor.org/rfc/rfc6068)

When an Ubuntu app asks the desktop to open an HTTP or HTTPS link, Ubuntu uses its configured handler if one is available. Otherwise, Arch DEB asks whether to open the address in your default Arch browser. Review the address and choose **Open in Browser**. This also works for apps that use the standard desktop OpenURI portal. If the app asks you to pick a browser, choose **Open in Arch Browser** in the Ubuntu window first. Pending requests expire when you close the private Ubuntu window. [Desktop URL handling](https://portland.freedesktop.org/doc/xdg-open.html) · [OpenURI portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.OpenURI.html)

Apps using **Arch desktop and keychain** open standard links with Arch's default browser, mail client, or registered app when the desktop provides OpenURI. Set these link defaults in Arch's desktop settings before launching the app. Inside the running compatibility app, preference files with those defaults are presented read-only so its standard link opener can reach the Arch handlers.

## Command-line VS Code

The native VS Code commands below target x86-64 Arch. Build with Rust, a C toolchain, and the system xz and zstd libraries. The installer uses Arch's `curl`, `gnupg`, and `pacman` packages. Run it as your normal user with `sudo` available for the pacman transaction. Start from a normally updated Arch system so pacman can resolve compatible dependencies.

```sh
cargo build --release --locked
./target/release/arch-deb vscode install
./target/release/arch-deb vscode status
./target/release/arch-deb vscode update
./target/release/arch-deb vscode remove
```

Launch the editor with `code` or the Visual Studio Code application-menu entry. Pacman handles package files, conflicts, and removal. The removal command preserves the user's settings, extensions, and files. An existing package that provides `code` may trigger pacman's normal conflict prompt.

Use `vscode update` to fetch a newer Microsoft release. It preserves pacman's configured local package-signature policy. The generated local archive is unsigned, so installation requires a policy that accepts unsigned local packages. The app dependencies come from your configured Arch repositories. Microsoft feed verification, dependency mapping, and package preparation happen before the privileged transaction.

The profile checks the Microsoft signing fingerprint, signed index hashes, package identity, known dependency constraints, and reviewed Debian control files. It installs the Code launcher and desktop files through pacman and skips Debian maintainer scripts. Changes to the signed package layout or Debian setup requirements can require a profile update.

For disposable test roots, pass `vscode --root DIRECTORY` with that root's own `etc/pacman.conf`. The initial install accepts `--version VERSION` for a specific compatible release still present in Microsoft's signed index. Set `TMPDIR` to a directory with room for the download, the expanded payload, and the generated archive when necessary.

[Microsoft's VS Code Linux setup](https://code.visualstudio.com/docs/setup/linux) · [Microsoft's repository signing keys](https://learn.microsoft.com/en-us/linux/packages#how-to-use-the-gpg-repository-signing-key)
