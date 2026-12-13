use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::io::{self, Read, Write};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, EntryType};

use crate::deb::check_tar_end;
use crate::pack::NativeArchitecture;
use crate::vendor_profile::{self, VendorLayout};
use crate::vscode_payload::{append_file, append_link, header, native_elf};

const MAX_ARCHIVE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 32_768;
const MAX_PATH_BYTES: usize = 512;
const MAX_PREFIX_BYTES: u64 = 64 * 1024;
const MAX_ASSET_BYTES: u64 = 1024 * 1024;
const CHATGPT_APPARMOR: &str = "etc/apparmor.d/chatgpt";
const CHATGPT_APPARMOR_SHA256: &str =
    "05be1a8336a80236f4b56798ea7a75accb55f51438afa1e7cb5e94bfa326b1b7";

#[derive(Debug)]
pub(crate) struct NativePayloadIncompatible(String);

impl fmt::Display for NativePayloadIncompatible {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(&self.0)
    }
}

impl std::error::Error for NativePayloadIncompatible {}

pub(crate) fn copy_payload(
    input: impl Read,
    name: &str,
    architecture: NativeArchitecture,
    output: &mut Builder<impl Write>,
    mtree: &mut String,
) -> Result<u64> {
    let layout = Layout::new(name)?;
    let mut archive = Archive::new(input.take(MAX_ARCHIVE_BYTES + 1));
    let mut seen = HashSet::new();
    let mut entries = HashMap::new();
    let mut long_path = None;
    let mut long_link = None;
    let mut commands = Vec::new();
    let mut assets = Vec::new();
    let mut file_bytes = 0;
    let mut contains_program = false;
    let mut incompatible = None;

    for entry in archive.entries()?.raw(true) {
        let mut entry = entry.context("read Debian application payload")?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_gnu_longlink() {
            let slot = if kind.is_gnu_longname() {
                &mut long_path
            } else {
                &mut long_link
            };
            ensure!(
                slot.is_none()
                    && entry.path_bytes().as_ref() == b"././@LongLink"
                    && (2..=(MAX_PATH_BYTES as u64 + 1)).contains(&entry.size()),
                "invalid GNU long path in Debian application"
            );
            let mut value = Vec::new();
            entry.read_to_end(&mut value)?;
            ensure!(
                value.pop() == Some(0),
                "GNU long path is missing its terminator"
            );
            *slot = Some(value);
            continue;
        }
        ensure!(
            kind.is_file() || kind.is_dir() || kind.is_symlink(),
            "unsupported Debian application entry type {kind:?}"
        );
        let raw_path = entry.path_bytes();
        let pending_path = long_path.take();
        let path =
            archive_path(pending_path.as_deref().unwrap_or(&raw_path), kind.is_dir())?.to_owned();
        ensure!(
            seen.len() < MAX_ENTRIES,
            "Debian application has too many paths"
        );
        ensure!(
            seen.insert(path.clone()),
            "duplicate Debian application path {path:?}"
        );
        let path = path.as_str();
        let pending_link = long_link.take();
        ensure!(
            pending_link.is_none() || kind.is_symlink(),
            "GNU link target on a non-link entry"
        );

        let mode = entry.header().mode()?;
        let size = entry.size();
        ensure!(
            mode & !0o777 == 0
                || (kind.is_file() && mode == 0o4755 && layout.unprivileged_helper(path)),
            "special permissions on {path:?} are unsupported"
        );

        if layout.vendor.is_some_and(|vendor| {
            vendor.omitted.contains(&path)
                || (kind.is_dir()
                    && !layout.legal_directory(path)
                    && vendor.omitted.iter().any(|entry| descendant(entry, path)))
        }) {
            continue;
        }

        if kind.is_dir() {
            ensure!(size == 0, "directory {path:?} contains unexpected data");
            if !layout.legal_directory(path) {
                incompatible.get_or_insert_with(|| {
                    NativePayloadIncompatible(format!(
                        "Directory {path:?} needs Ubuntu’s package layout."
                    ))
                });
                continue;
            }
            record_directories(path, &layout, &mut entries, output, mtree)?;
            continue;
        }

        if layout.debian_file(path) {
            ensure!(kind.is_file(), "unexpected Debian-only entry {path:?}");
            if path == CHATGPT_APPARMOR {
                verify_chatgpt_apparmor(&mut entry, size)?;
            }
            continue;
        }

        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let link_target = if kind.is_symlink() {
            ensure!(
                size == 0,
                "application symlink {path:?} contains unexpected data"
            );
            let raw_target = entry
                .link_name_bytes()
                .context("missing application link target")?;
            let target = std::str::from_utf8(pending_link.as_deref().unwrap_or(&raw_target))
                .context("application symlink target is not UTF-8")?;
            Some(resolve_target(parent, target)?)
        } else {
            None
        };
        if !layout.legal_file(path) {
            incompatible.get_or_insert_with(|| {
                NativePayloadIncompatible(format!("File {path:?} needs Ubuntu’s package layout."))
            });
            continue;
        }
        ensure!(
            !entries.contains_key(path),
            "application path {path:?} is also a directory"
        );
        record_directories(parent, &layout, &mut entries, output, mtree)?;

        if let Some(target) = link_target {
            ensure!(
                layout.runnable_path(path) || layout.private_file(path),
                "unsupported application symlink {path:?}"
            );
            if !layout.private_file(&target) {
                incompatible.get_or_insert_with(|| {
                    NativePayloadIncompatible(format!(
                        "Link {path:?} refers to a file outside the application."
                    ))
                });
                continue;
            }
            let relative = relative_path(parent, &target);
            append_link(output, mtree, path, &relative)?;
            entries.insert(path.to_owned(), Item::Link(target));
            continue;
        }

        ensure!(
            size <= MAX_FILE_BYTES,
            "application file {path:?} is too large"
        );
        file_bytes += size;
        ensure!(
            file_bytes <= MAX_ARCHIVE_BYTES,
            "Debian application is too large"
        );
        let executable = layout.runnable_path(path) && mode & 0o111 != 0;
        contains_program |= executable;
        let mut prefix = Vec::new();
        let mut launchable = false;
        let mut installed_size = size;
        if let Some(destination) = layout.asset_copy(path) {
            ensure!(
                size <= MAX_ASSET_BYTES,
                "oversized application asset {path:?}"
            );
            entry.read_to_end(&mut prefix)?;
            assets.push((destination, prefix.clone()));
        } else if layout.desktop_file(path) {
            ensure!(size <= MAX_PREFIX_BYTES, "oversized desktop file {path:?}");
            entry.read_to_end(&mut prefix)?;
            match desktop_commands(&prefix, &layout) {
                Ok(launchers) => {
                    commands.extend(launchers);
                    if let Some(contents) = crate::native_menu::add_uninstall(
                        &prefix,
                        path,
                        crate::native_menu::Owner::Local(name.to_owned()),
                    ) {
                        prefix = contents;
                        installed_size = prefix.len() as u64;
                    }
                }
                Err(error) => {
                    incompatible.get_or_insert(error.downcast::<NativePayloadIncompatible>()?);
                }
            }
        } else if executable {
            (&mut entry)
                .take(MAX_PREFIX_BYTES)
                .read_to_end(&mut prefix)?;
            launchable =
                valid_interpreter(&prefix) || native_elf(&prefix, size, architecture).is_ok();
        }
        let mode = if executable { 0o755 } else { 0o644 };
        file_bytes = file_bytes - size + installed_size;
        ensure!(
            file_bytes <= MAX_ARCHIVE_BYTES,
            "Debian application is too large"
        );
        append_file(
            output,
            mtree,
            path,
            installed_size,
            mode,
            prefix.as_slice().chain(&mut entry),
        )?;
        entries.insert(path.to_owned(), Item::File { launchable });
    }
    ensure!(
        long_path.is_none() && long_link.is_none(),
        "dangling GNU long path"
    );
    check_tar_end(archive.into_inner(), "application payload")?;
    if let Some(error) = incompatible {
        return Err(error.into());
    }

    if let Some(vendor) = layout.vendor {
        ensure!(
            assets.len() == vendor.asset_copies.len(),
            "publisher desktop assets are missing"
        );
        for (path, mut data) in assets {
            ensure!(
                !seen.contains(path) && layout.legal_file(path),
                "conflicting application asset {path:?}"
            );
            let (parent, _) = path.rsplit_once('/').context("missing asset parent")?;
            record_directories(parent, &layout, &mut entries, output, mtree)?;
            if layout.desktop_file(path) {
                commands.extend(desktop_commands(&data, &layout)?);
                if let Some(contents) = crate::native_menu::add_uninstall(
                    &data,
                    path,
                    crate::native_menu::Owner::Local(name.to_owned()),
                ) {
                    data = contents;
                }
            }
            append_file(
                output,
                mtree,
                path,
                data.len() as u64,
                0o644,
                data.as_slice(),
            )?;
            file_bytes += data.len() as u64;
            entries.insert(path.to_owned(), Item::File { launchable: false });
        }
        for &(path, target) in vendor.command_links {
            ensure!(
                !seen.contains(path) && layout.is_command(path) && layout.runnable_path(target),
                "conflicting publisher command {path:?}"
            );
            record_directories("usr/bin", &layout, &mut entries, output, mtree)?;
            append_link(output, mtree, path, &relative_path("usr/bin", target))?;
            entries.insert(path.to_owned(), Item::Link(target.to_owned()));
            commands.push(path.to_owned());
        }
        for &path in vendor.required_files.iter().chain([&vendor.desktop_entry]) {
            ensure!(
                matches!(entries.get(path), Some(Item::File { .. }))
                    || (layout.is_command(path)
                        && matches!(entries.get(path), Some(Item::Link(_)))),
                "publisher package is missing {path:?}"
            );
        }
    }

    for (path, item) in &entries {
        if matches!(item, Item::Link(_)) {
            follow_links(&entries, path)?;
        }
    }
    commands.extend(
        entries
            .keys()
            .filter(|path| layout.is_command(path))
            .cloned(),
    );
    for command in commands {
        ensure!(
            matches!(
                follow_links(&entries, &command)?,
                Item::File { launchable: true }
            ),
            "application launcher {command:?} does not point to a native program or supported script"
        );
    }
    ensure!(
        contains_program,
        NativePayloadIncompatible(
            "The package contains no executable for a direct Arch import.".into()
        )
    );
    ensure!(
        entries
            .values()
            .any(|item| matches!(item, Item::File { launchable: true })),
        "Debian application contains no supported executable"
    );
    Ok(file_bytes)
}

enum Item {
    Directory,
    File { launchable: bool },
    Link(String),
}

fn follow_links<'a>(entries: &'a HashMap<String, Item>, path: &str) -> Result<&'a Item> {
    let mut path = path;
    for _ in 0..64 {
        match entries.get(path) {
            Some(Item::Link(target)) => path = target,
            Some(item) => return Ok(item),
            None => bail!("application link or launcher target {path:?} is missing"),
        }
    }
    bail!("application links contain a cycle or an excessive chain");
}

struct Layout<'a> {
    name: &'a str,
    command: String,
    programs: Vec<String>,
    private: Vec<String>,
    vendor: Option<&'static VendorLayout>,
}

impl<'a> Layout<'a> {
    fn new(name: &'a str) -> Result<Self> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".+-".contains(&b))
                && !matches!(name, "." | ".."),
            "invalid application name"
        );
        let vendor = vendor_profile::get(name).map(|profile| &profile.layout);
        let programs: Vec<String> = match vendor {
            Some(vendor) => vec![vendor.program_root.to_owned()],
            None => ["opt", "usr/lib", "usr/libexec", "usr/share"]
                .map(|parent| format!("{parent}/{name}"))
                .into(),
        };
        let mut private = programs.clone();
        private.push(format!("usr/share/doc/{name}"));
        private.push(format!("usr/share/licenses/{name}"));
        Ok(Self {
            name,
            command: format!("usr/bin/{name}"),
            programs,
            private,
            vendor,
        })
    }

    fn scoped(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(self.name)
            || name
                .rsplit_once('.')
                .is_some_and(|(_, last)| last.eq_ignore_ascii_case(self.name))
            || self
                .vendor
                .is_some_and(|vendor| vendor.asset_names.contains(&name))
    }

    fn private_directory(&self, path: &str) -> bool {
        self.private
            .iter()
            .any(|root| path == root || descendant(path, root))
    }

    fn private_file(&self, path: &str) -> bool {
        self.private.iter().any(|root| descendant(path, root))
    }

    fn runnable_path(&self, path: &str) -> bool {
        self.is_command(path) || self.programs.iter().any(|root| descendant(path, root))
    }

    fn is_command(&self, path: &str) -> bool {
        path == self.command
            || self
                .vendor
                .is_some_and(|vendor| vendor.commands.contains(&path))
    }

    fn unprivileged_helper(&self, path: &str) -> bool {
        self.vendor.and_then(|vendor| vendor.unprivileged_helper) == Some(path)
    }

    fn asset_copy(&self, path: &str) -> Option<&'static str> {
        self.vendor?
            .asset_copies
            .iter()
            .find_map(|&(input, output)| (input == path).then_some(output))
    }

    fn desktop_file(&self, path: &str) -> bool {
        path.strip_prefix("usr/share/applications/")
            .and_then(|name| name.strip_suffix(".desktop"))
            .is_some_and(|name| !name.contains('/') && self.scoped(name))
    }

    fn legal_file(&self, path: &str) -> bool {
        if self.private_file(path)
            || self.is_command(path)
            || self.desktop_file(path)
            || self
                .vendor
                .is_some_and(|vendor| vendor.files.contains(&path))
        {
            return true;
        }
        let Some((parent, filename)) = path.rsplit_once('/') else {
            return false;
        };
        if matches!(
            parent,
            "usr/share/metainfo" | "usr/share/appdata" | "usr/share/swcatalog/xml"
        ) {
            return [".metainfo.xml", ".appdata.xml", ".xml"]
                .iter()
                .any(|suffix| {
                    filename
                        .strip_suffix(suffix)
                        .is_some_and(|stem| self.scoped(stem))
                });
        }
        if parent == "usr/share/pixmaps" || is_icon_directory(parent) {
            return [".png", ".svg", ".svgz", ".xpm"].iter().any(|suffix| {
                filename
                    .strip_suffix(suffix)
                    .is_some_and(|stem| self.scoped(stem))
            });
        }
        if parent == "usr/share/man/man1" {
            return [".1", ".1.gz", ".1.xz"]
                .iter()
                .any(|suffix| filename.strip_suffix(suffix) == Some(self.name));
        }
        false
    }

    fn legal_directory(&self, path: &str) -> bool {
        self.private_directory(path)
            || self.private.iter().any(|root| descendant(root, path))
            || self
                .vendor
                .is_some_and(|vendor| vendor.files.iter().any(|entry| descendant(entry, path)))
            || matches!(
                path,
                "" | "usr/bin"
                    | "usr/share/applications"
                    | "usr/share/metainfo"
                    | "usr/share/appdata"
                    | "usr/share/swcatalog"
                    | "usr/share/swcatalog/xml"
                    | "usr/share/pixmaps"
                    | "usr/share/icons"
                    | "usr/share/icons/hicolor"
                    | "usr/share/lintian"
                    | "usr/share/lintian/overrides"
                    | "usr/share/man"
                    | "usr/share/man/man1"
            )
            || icon_size_directory(path)
            || is_icon_directory(path)
            || (self.name == "chatgpt" && matches!(path, "etc" | "etc/apparmor.d"))
    }

    fn debian_file(&self, path: &str) -> bool {
        path.strip_prefix("usr/share/lintian/overrides/") == Some(self.name)
            || (self.name == "chatgpt" && path == CHATGPT_APPARMOR)
    }
}

fn descendant(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

fn icon_size_directory(path: &str) -> bool {
    let Some(size) = path.strip_prefix("usr/share/icons/hicolor/") else {
        return false;
    };
    size == "scalable"
        || size == "symbolic"
        || size.split_once('x').is_some_and(|(x, y)| {
            !x.is_empty()
                && !y.is_empty()
                && x.bytes().all(|b| b.is_ascii_digit())
                && y.bytes().all(|b| b.is_ascii_digit())
        })
}

fn is_icon_directory(path: &str) -> bool {
    path.strip_suffix("/apps").is_some_and(icon_size_directory)
}

fn component(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-@ ()$".contains(&b))
}

fn archive_path(path: &[u8], directory: bool) -> Result<&str> {
    ensure!(
        path.len() <= MAX_PATH_BYTES,
        "Debian application path is too long"
    );
    let raw = std::str::from_utf8(path).context("Debian application path is not UTF-8")?;
    if directory && matches!(raw, "." | "./") {
        return Ok("");
    }
    let path = raw.strip_prefix("./").unwrap_or(raw);
    let path = if directory {
        path.strip_suffix('/').unwrap_or(path)
    } else {
        path
    };
    ensure!(
        path.split('/').all(component),
        "unsafe application path {raw:?}"
    );
    Ok(path)
}

fn resolve_target(parent: &str, target: &str) -> Result<String> {
    ensure!(
        target.len() <= MAX_PATH_BYTES,
        "application link target is too long"
    );
    let (mut parts, target): (Vec<_>, _) = if let Some(absolute) = target.strip_prefix('/') {
        (Vec::new(), absolute)
    } else {
        (
            parent.split('/').filter(|part| !part.is_empty()).collect(),
            target,
        )
    };
    for item in target.split('/') {
        match item {
            "." => {}
            ".." => ensure!(
                parts.pop().is_some(),
                "application link leaves the installation root"
            ),
            _ => {
                ensure!(
                    component(item),
                    "invalid application link target {target:?}"
                );
                parts.push(item);
            }
        }
    }
    Ok(parts.join("/"))
}

fn relative_path(parent: &str, target: &str) -> String {
    let common = parent
        .split('/')
        .zip(target.split('/'))
        .take_while(|(a, b)| a == b)
        .count();
    let depth = parent.split('/').count() - common;
    std::iter::repeat_n("..", depth)
        .chain(target.split('/').skip(common))
        .collect::<Vec<_>>()
        .join("/")
}

fn record_directories(
    path: &str,
    layout: &Layout<'_>,
    entries: &mut HashMap<String, Item>,
    output: &mut Builder<impl Write>,
    mtree: &mut String,
) -> Result<()> {
    if path.is_empty() {
        return Ok(());
    }
    for end in path
        .match_indices('/')
        .map(|(end, _)| end)
        .chain([path.len()])
    {
        let directory = &path[..end];
        match entries.get(directory) {
            Some(Item::Directory) => continue,
            Some(_) => bail!("file or link {directory:?} is used as a directory"),
            None => {}
        }
        ensure!(
            entries.len() < MAX_ENTRIES,
            "Debian application has too many directories"
        );
        entries.insert(directory.to_owned(), Item::Directory);
        if layout.private_directory(directory) {
            output.append_data(
                &mut header(EntryType::Directory, 0o755, 0),
                format!("{directory}/"),
                io::empty(),
            )?;
            writeln!(
                mtree,
                "./{} type=dir uid=0 gid=0 mode=755",
                directory.replace(' ', "\\040")
            )?;
        }
    }
    Ok(())
}

fn desktop_commands(data: &[u8], layout: &Layout<'_>) -> Result<Vec<String>> {
    let text = std::str::from_utf8(data).context("application desktop file is not UTF-8")?;
    ensure!(!text.contains('\0'), "NUL byte in application desktop file");
    let mut commands = Vec::new();
    for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
        let value = value.trim();
        match key.trim() {
            "Exec" | "TryExec" => {
                let command = value
                    .split_ascii_whitespace()
                    .next()
                    .context("empty application launcher")?;
                let relative = format!("usr/bin/{command}");
                let path = if layout.is_command(&relative) {
                    relative.as_str()
                } else if let Some(path) = command.strip_prefix('/') {
                    path
                } else {
                    ensure!(
                        component(command),
                        "invalid command in desktop launcher {command:?}"
                    );
                    bail!(NativePayloadIncompatible(
                        "The desktop launcher depends on a separate command.".into()
                    ));
                };
                ensure!(
                    path.split('/').all(component),
                    "invalid path in desktop launcher {command:?}"
                );
                ensure!(
                    layout.runnable_path(path),
                    NativePayloadIncompatible(format!(
                        "Launcher {command:?} is outside the application."
                    ))
                );
                commands.push(path.to_owned());
            }
            "DBusActivatable" if value == "true" => {
                bail!(NativePayloadIncompatible(
                    "The desktop launcher needs Ubuntu’s D-Bus activation.".into()
                ));
            }
            "DBusActivatable" | "X-KDE-SubstituteUID" => {
                ensure!(
                    value == "false",
                    "unsupported activation or privileges in application launcher"
                );
            }
            "Type" => ensure!(
                value == "Application",
                "desktop entry is not an application"
            ),
            _ => {}
        }
    }
    ensure!(
        !commands.is_empty(),
        "desktop file has no application command"
    );
    Ok(commands)
}

fn valid_interpreter(bytes: &[u8]) -> bool {
    let Some(shebang) = bytes.strip_prefix(b"#!") else {
        return false;
    };
    let line = shebang.split(|b| *b == b'\n').next().unwrap_or_default();
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    let mut command = line.split_ascii_whitespace();
    match command.next() {
        Some(
            "/bin/sh" | "/usr/bin/sh" | "/bin/bash" | "/usr/bin/bash" | "/usr/bin/python3"
            | "/usr/bin/node" | "/usr/bin/perl",
        ) => true,
        Some("/usr/bin/env") => matches!(
            command.next(),
            Some("sh" | "bash" | "python3" | "node" | "perl")
        ),
        _ => false,
    }
}

fn verify_chatgpt_apparmor(input: impl Read, size: u64) -> Result<()> {
    // The reviewed Ubuntu profile only opts this executable back into user namespaces.
    // Keep Arch's normal sandbox policy and leave distro-specific policy to its administrator.
    ensure!(size == 154, "unreviewed ChatGPT AppArmor profile");
    let mut bytes = Vec::new();
    input.take(size).read_to_end(&mut bytes)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == CHATGPT_APPARMOR_SHA256,
        "unreviewed ChatGPT AppArmor profile"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::fs::File;

    #[test]
    fn packs_an_arm64_linux_executable_with_arch_arm_metadata() -> Result<()> {
        // One executable segment containing a Linux AArch64 exit(0) sequence.
        const LOAD_ADDRESS: u64 = 0x400000;
        const HEADER_SIZE: usize = 64;
        const PROGRAM_HEADER_SIZE: usize = 56;
        const ENTRY_OFFSET: usize = HEADER_SIZE + PROGRAM_HEADER_SIZE;
        let instructions = [0xd2800000u32, 0xd2800ba8, 0xd4000001];
        let mut elf = vec![0; ENTRY_OFFSET];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16..18].copy_from_slice(&object::elf::ET_EXEC.0.to_le_bytes());
        elf[18..20].copy_from_slice(&object::elf::EM_AARCH64.0.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&(LOAD_ADDRESS + ENTRY_OFFSET as u64).to_le_bytes());
        elf[32..40].copy_from_slice(&(HEADER_SIZE as u64).to_le_bytes());
        elf[52..54].copy_from_slice(&(HEADER_SIZE as u16).to_le_bytes());
        elf[54..56].copy_from_slice(&(PROGRAM_HEADER_SIZE as u16).to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());
        let file_size = (ENTRY_OFFSET + size_of_val(&instructions)) as u64;
        let load = &mut elf[HEADER_SIZE..];
        load[..4].copy_from_slice(&object::elf::PT_LOAD.0.to_le_bytes());
        load[4..8].copy_from_slice(&(object::elf::PF_R.0 | object::elf::PF_X.0).to_le_bytes());
        load[16..24].copy_from_slice(&LOAD_ADDRESS.to_le_bytes());
        load[24..32].copy_from_slice(&LOAD_ADDRESS.to_le_bytes());
        load[32..40].copy_from_slice(&file_size.to_le_bytes());
        load[40..48].copy_from_slice(&file_size.to_le_bytes());
        load[48..56].copy_from_slice(&4096u64.to_le_bytes());
        for instruction in instructions {
            elf.extend(instruction.to_le_bytes());
        }

        let arm = NativeArchitecture::Aarch64;
        assert!(native_elf(&elf, file_size, NativeArchitecture::X86_64).is_err());
        let mut input = Builder::new(Vec::new());
        append_file(
            &mut input,
            &mut String::new(),
            "usr/bin/test-app",
            file_size,
            0o755,
            elf.as_slice(),
        )?;
        let input = input.into_inner()?;
        let work = tempfile::tempdir()?;
        let package = crate::pack::write_package(
            crate::pack::NativePackage {
                architecture: arm,
                name: "arch-deb-local-test-app",
                version: "1-1",
                deb_version: "1.0-1",
                description: "ARM64 fixture",
                url: "",
                extra: "",
            },
            work.path(),
            |archive, mtree| copy_payload(input.as_slice(), "test-app", arm, archive, mtree),
        )?;
        assert_eq!(
            package.file_name().and_then(|name| name.to_str()),
            Some("arch-deb-local-test-app-1-1-aarch64.pkg.tar.gz")
        );
        let mut archive = Archive::new(GzDecoder::new(File::open(package)?));
        let mut checked = 0;
        for entry in archive.entries()? {
            let mut entry = entry?;
            match entry.path_bytes().as_ref() {
                b".PKGINFO" | b".BUILDINFO" => {
                    let metadata_field = if entry.path_bytes().as_ref() == b".PKGINFO" {
                        "arch = aarch64"
                    } else {
                        "pkgarch = aarch64"
                    };
                    let mut metadata = String::new();
                    entry.read_to_string(&mut metadata)?;
                    assert!(metadata.lines().any(|line| line == metadata_field));
                    checked += 1;
                }
                b"usr/bin/test-app" => {
                    let mut contents = Vec::new();
                    entry.read_to_end(&mut contents)?;
                    assert_eq!(contents, elf);
                    checked += 1;
                }
                _ => {}
            }
        }
        assert_eq!(checked, 3);
        Ok(())
    }

    #[test]
    fn browser_archive_installs_launchers_and_keeps_the_sandbox_helper_unprivileged() -> Result<()>
    {
        let mut input = Builder::new(Vec::new());
        let contents = b"#!/bin/sh\nexit 0\n";
        for file in [
            "chrome",
            "chrome_crashpad_handler",
            "chrome-sandbox",
            "google-chrome",
        ] {
            let mode = if file == "chrome-sandbox" {
                0o4755
            } else {
                0o755
            };
            append_file(
                &mut input,
                &mut String::new(),
                &format!("opt/google/chrome/{file}"),
                contents.len() as u64,
                mode,
                contents.as_slice(),
            )?;
        }
        append_link(
            &mut input,
            &mut String::new(),
            "usr/bin/google-chrome-stable",
            "/opt/google/chrome/google-chrome",
        )?;
        append_link(
            &mut input,
            &mut String::new(),
            "etc/cron.daily/google-chrome",
            "/opt/google/chrome/cron/google-chrome",
        )?;
        for (path, contents) in [
            ("opt/google/chrome/product_logo_128.png", b"icon".as_slice()),
            (
                "usr/share/applications/google-chrome.desktop",
                b"[Desktop Entry]\nType=Application\nExec=/usr/bin/google-chrome-stable %U\n"
                    .as_slice(),
            ),
        ] {
            append_file(
                &mut input,
                &mut String::new(),
                path,
                contents.len() as u64,
                0o644,
                contents,
            )?;
        }
        let mut mtree = String::new();
        copy_payload(
            input.into_inner()?.as_slice(),
            "google-chrome-stable",
            NativeArchitecture::X86_64,
            &mut Builder::new(Vec::new()),
            &mut mtree,
        )?;
        assert!(
            mtree.contains("./opt/google/chrome/chrome-sandbox type=file uid=0 gid=0 mode=755 ")
        );
        assert!(mtree.contains("./usr/bin/google-chrome type=link"));
        assert!(
            mtree.contains("./usr/share/icons/hicolor/128x128/apps/google-chrome.png type=file")
        );
        assert!(!mtree.contains("etc/cron.daily"));
        Ok(())
    }

    #[test]
    fn a_browser_profile_still_rejects_setuid_on_the_main_program() -> Result<()> {
        let mut input = Builder::new(Vec::new());
        append_file(
            &mut input,
            &mut String::new(),
            "opt/google/chrome/chrome",
            1,
            0o4755,
            &[0][..],
        )?;
        let result = copy_payload(
            input.into_inner()?.as_slice(),
            "google-chrome-stable",
            NativeArchitecture::X86_64,
            &mut Builder::new(Vec::new()),
            &mut String::new(),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("special permissions")
        );
        Ok(())
    }

    #[test]
    fn a_data_only_package_is_distinct_from_an_invalid_native_program() -> Result<()> {
        for (path, mode, compatible_with_ubuntu) in [
            ("usr/share/test-app/defaults.ini", 0o644, true),
            ("usr/bin/test-app-other-command", 0o755, true),
            ("usr/bin/test-app", 0o755, false),
        ] {
            let mut input = Builder::new(Vec::new());
            let data = b"test-package-data";
            append_file(
                &mut input,
                &mut String::new(),
                path,
                data.len() as u64,
                mode,
                data.as_slice(),
            )?;
            let error = copy_payload(
                input.into_inner()?.as_slice(),
                "test-app",
                NativeArchitecture::X86_64,
                &mut Builder::new(Vec::new()),
                &mut String::new(),
            )
            .unwrap_err();
            assert_eq!(
                error.is::<NativePayloadIncompatible>(),
                compatible_with_ubuntu
            );
        }
        Ok(())
    }

    #[test]
    fn unsafe_archive_path_takes_priority_over_a_layout_miss() -> Result<()> {
        let mut input = Builder::new(Vec::new());
        append_file(
            &mut input,
            &mut String::new(),
            "etc/test-app.conf",
            0,
            0o644,
            io::empty(),
        )?;
        let path = b"../outside";
        let mut invalid = header(EntryType::Regular, 0o644, 0);
        invalid.as_mut_bytes()[..path.len()].copy_from_slice(path);
        invalid.set_cksum();
        input.append(&invalid, io::empty())?;
        let error = copy_payload(
            input.into_inner()?.as_slice(),
            "test-app",
            NativeArchitecture::X86_64,
            &mut Builder::new(Vec::new()),
            &mut String::new(),
        )
        .unwrap_err();
        assert!(!error.is::<NativePayloadIncompatible>());
        assert!(error.to_string().contains("unsafe application path"));
        Ok(())
    }
}
