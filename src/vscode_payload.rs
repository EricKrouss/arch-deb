use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Read, Write};

use anyhow::{Context, Result, ensure};
use object::read::elf::{FileHeader, ProgramHeader};
use object::{LittleEndian, elf};
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, EntryType, Header};

use crate::deb::check_tar_end;
use crate::pack::NativeArchitecture;

const APP: &str = "usr/share/code";
const COMMAND: &str = "usr/bin/code";
const COMMAND_TARGET: &str = "../share/code/bin/code";
const WRAPPER: &str = "usr/share/code/bin/code";
const EXECUTABLE: &str = "usr/share/code/code";
const SANDBOX: &str = "usr/share/code/chrome-sandbox";
const DESKTOP: &str = "usr/share/applications/com.microsoft.VSCode.desktop";
const URL_HANDLER: &str = "usr/share/applications/com.microsoft.VSCode.UrlHandler.desktop";
const ICON: &str = "usr/share/pixmaps/vscode.png";
const REQUIRED_FILES: &[&str] = &[
    EXECUTABLE,
    SANDBOX,
    WRAPPER,
    DESKTOP,
    URL_HANDLER,
    ICON,
    "usr/share/code/resources/app/out/cli.js",
    "usr/share/code/resources/app/product.json",
];
const INTEGRATION_FILES: &[&str] = &[
    DESKTOP,
    URL_HANDLER,
    ICON,
    "usr/share/appdata/com.microsoft.VSCode.appdata.xml",
    "usr/share/bash-completion/completions/code",
    "usr/share/metainfo/com.microsoft.VSCode.appdata.xml",
    "usr/share/metainfo/com.microsoft.VSCode.metainfo.xml",
    "usr/share/mime/packages/code-workspace.xml",
    "usr/share/zsh/vendor-completions/_code",
];
const MAX_ARCHIVE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 32_768;
const MAX_PATH_BYTES: usize = 512;
const MAX_REVIEWED_BYTES: u64 = 64 * 1024;
#[cfg(feature = "desktop")]
const MAIN_BUNDLE: &str = "usr/share/code/resources/app/out/mainImpl.js";
#[cfg(feature = "desktop")]
pub(crate) const LINUX_DOWNLOAD: &str = "async doDownloadUpdate(e){this.productService.downloadUrl&&this.productService.downloadUrl.length>0?this.nativeHostMainService.openExternal(void 0,this.productService.downloadUrl):e.update.url&&this.nativeHostMainService.openExternal(void 0,e.update.url),this.setState(";

pub(crate) fn copy_payload(
    input: impl Read,
    output: &mut Builder<impl Write>,
    mtree: &mut String,
) -> Result<u64> {
    let mut archive = Archive::new(input.take(MAX_ARCHIVE_BYTES + 1));
    let mut source_paths = HashSet::new();
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut links = HashMap::new();
    let mut pending_long_path = None;
    let mut file_bytes = 0;

    // GNU long names are supported without letting PAX records change modes, links, or xattrs.
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry.context("reading the VS Code payload tar")?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() {
            ensure!(
                pending_long_path.is_none()
                    && entry.path_bytes().as_ref() == b"././@LongLink"
                    && (2..=MAX_PATH_BYTES as u64 + 1).contains(&entry.size()),
                "invalid GNU long name in VS Code payload"
            );
            let mut name = Vec::new();
            entry.read_to_end(&mut name)?;
            ensure!(name.pop() == Some(0), "unterminated GNU long name");
            pending_long_path = Some(name);
            continue;
        }
        ensure!(
            kind.is_file() || kind.is_dir() || kind.is_symlink(),
            "unsupported VS Code payload entry type {kind:?} at {:?}",
            String::from_utf8_lossy(&entry.path_bytes())
        );
        let dir = kind.is_dir();
        let header_name = entry.path_bytes();
        let long_name = pending_long_path.take();
        let path = validated_path(long_name.as_deref().unwrap_or(&header_name), dir)?.to_owned();
        let path = path.as_str();
        ensure!(
            source_paths.len() < MAX_ENTRIES,
            "too many VS Code payload paths"
        );
        ensure!(
            source_paths.insert(path.to_owned()),
            "duplicate VS Code path {path:?}"
        );

        let mode = entry.header().mode()?;
        let size = entry.size();
        if dir {
            ensure!(
                mode & !0o777 == 0 && size == 0,
                "invalid VS Code directory {path:?}"
            );
            ensure!(allowed_dir(path), "unexpected VS Code directory {path:?}");
            append_directories(path, &files, &links, &mut directories, output, mtree)?;
            continue;
        }

        ensure!(
            !directories.contains(path),
            "VS Code path {path:?} is also a directory"
        );
        if let Some((parent, _)) = path.rsplit_once('/') {
            append_directories(parent, &files, &links, &mut directories, output, mtree)?;
        }
        if kind.is_symlink() {
            ensure!(
                mode & !0o777 == 0 && size == 0,
                "invalid link entry {path:?}"
            );
            let target = entry
                .link_name_bytes()
                .context("missing VS Code symlink target")?;
            let target =
                std::str::from_utf8(&target).context("non-UTF-8 VS Code symlink target")?;
            let (target, resolved) = validate_link(path, target)?;
            append_link(output, mtree, path, target)?;
            links.insert(path.to_owned(), resolved);
            continue;
        }

        ensure!(
            allowed_file(path),
            "unexpected VS Code payload file {path:?}"
        );
        ensure!(size <= MAX_FILE_BYTES, "VS Code file {path:?} is too large");
        file_bytes += size;
        ensure!(
            file_bytes <= MAX_ARCHIVE_BYTES,
            "VS Code payload exceeds its size limit"
        );
        let mode = output_mode(&entry, path, mode)?;
        #[cfg(feature = "desktop")]
        if path == MAIN_BUNDLE && size <= 32 * 1024 * 1024 {
            let mut bundle = String::new();
            entry.read_to_string(&mut bundle)?;
            ensure!(bundle.len() as u64 == size, "truncated VS Code main bundle");
            let bundle = redirect_native_download(bundle);
            file_bytes = file_bytes - size + bundle.len() as u64;
            append_file(
                output,
                mtree,
                path,
                bundle.len() as u64,
                mode,
                bundle.as_bytes(),
            )?;
            files.insert(path.to_owned());
            continue;
        }
        let prefix = read_reviewed_prefix(&mut entry, path, mode)?;
        #[cfg(feature = "desktop")]
        if path == DESKTOP
            && let Some(contents) =
                crate::native_menu::add_uninstall(&prefix, path, crate::native_menu::Owner::Code)
        {
            let installed_size = contents.len() as u64;
            file_bytes = file_bytes - size + installed_size;
            ensure!(
                file_bytes <= MAX_ARCHIVE_BYTES,
                "VS Code payload exceeds its size limit"
            );
            append_file(
                output,
                mtree,
                path,
                installed_size,
                mode,
                contents.as_slice(),
            )?;
            files.insert(path.to_owned());
            continue;
        }
        append_file(
            output,
            mtree,
            path,
            size,
            mode,
            prefix.as_slice().chain(&mut entry),
        )?;
        files.insert(path.to_owned());
    }
    ensure!(
        pending_long_path.is_none(),
        "detached GNU long name in VS Code payload"
    );
    check_tar_end(archive.into_inner(), "VS Code payload")?;

    for path in REQUIRED_FILES {
        ensure!(files.contains(*path), "VS Code payload is missing {path:?}");
    }
    for (path, target) in &links {
        ensure!(
            files.contains(target) || directories.contains(target),
            "VS Code link {path:?} points to an unknown or indirect target {target:?}"
        );
    }
    if !links.contains_key(COMMAND) {
        // Microsoft's Debian postinst creates this command. Pacman must own it instead.
        append_link(output, mtree, COMMAND, COMMAND_TARGET)?;
    }
    Ok(file_bytes)
}

#[cfg(feature = "desktop")]
fn redirect_native_download(bundle: String) -> String {
    // Keep VS Code's own update check, menu state, and other download links.
    // An unrecognized vendor bundle retains its upstream behavior.
    let mut matched = bundle.match_indices(LINUX_DOWNLOAD);
    if matched.next().is_none() || matched.next().is_some() {
        return bundle;
    }
    bundle.replacen(
        LINUX_DOWNLOAD,
        &linux_download_redirect(crate::vscode::UPDATE_URI),
        1,
    )
}

#[cfg(feature = "desktop")]
pub(crate) fn linux_download_redirect(uri: &str) -> String {
    format!(
        "async doDownloadUpdate(e){{this.nativeHostMainService.openExternal(void 0,{uri:?}),this.setState("
    )
}

fn allowed_file(path: &str) -> bool {
    private_dir(path) && path != APP && path != "usr/share/doc/code"
        || INTEGRATION_FILES.contains(&path)
}

fn allowed_dir(path: &str) -> bool {
    path.is_empty()
        || private_dir(path)
        || INTEGRATION_FILES
            .iter()
            .chain([COMMAND, "usr/share/doc/code"].iter())
            .any(|allowed| descendant(allowed, path))
}

fn private_dir(path: &str) -> bool {
    path == APP
        || descendant(path, APP)
        || path == "usr/share/doc/code"
        || descendant(path, "usr/share/doc/code")
}

fn descendant(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn valid_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-@ ()".contains(&b))
}

pub(crate) fn validated_path(raw: &[u8], directory: bool) -> Result<&str> {
    ensure!(
        raw.len() <= MAX_PATH_BYTES,
        "VS Code payload path is too long"
    );
    let raw = std::str::from_utf8(raw).context("non-UTF-8 VS Code payload path")?;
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
        path.split('/').all(valid_segment),
        "unsafe VS Code payload path {raw:?}"
    );
    Ok(path)
}

fn validate_link<'a>(path: &str, target: &'a str) -> Result<(&'a str, String)> {
    if path == COMMAND {
        ensure!(
            matches!(target, COMMAND_TARGET | "/usr/share/code/bin/code"),
            "unexpected VS Code command link target {target:?}"
        );
        return Ok((COMMAND_TARGET, WRAPPER.to_owned()));
    }
    ensure!(
        descendant(path, APP) && target.len() <= MAX_PATH_BYTES,
        "unexpected VS Code symlink {path:?}"
    );
    let (parent, _) = path
        .rsplit_once('/')
        .context("missing VS Code link parent")?;
    let mut components: Vec<_> = parent.split('/').collect();
    for part in target.split('/') {
        if part == ".." {
            ensure!(
                components.len() > 3,
                "VS Code link {path:?} leaves the application"
            );
            components.pop();
        } else {
            ensure!(
                valid_segment(part),
                "unsafe VS Code link {path:?} to {target:?}"
            );
            components.push(part);
        }
    }
    Ok((target, components.join("/")))
}

fn append_directories(
    path: &str,
    files: &HashSet<String>,
    links: &HashMap<String, String>,
    directories: &mut HashSet<String>,
    output: &mut Builder<impl Write>,
    mtree: &mut String,
) -> Result<()> {
    for end in path
        .match_indices('/')
        .map(|(end, _)| end)
        .chain([path.len()])
    {
        let parent = &path[..end];
        if !private_dir(parent) || directories.contains(parent) {
            continue;
        }
        ensure!(
            !files.contains(parent) && !links.contains_key(parent),
            "VS Code path {parent:?} also acts as a directory"
        );
        ensure!(
            directories.len() < MAX_ENTRIES,
            "too many VS Code app directories"
        );
        output.append_data(
            &mut header(EntryType::Directory, 0o755, 0),
            format!("{parent}/"),
            io::empty(),
        )?;
        directories.insert(parent.to_owned());
        writeln!(
            mtree,
            "./{} type=dir uid=0 gid=0 mode=755",
            mtree_path(parent)
        )?;
    }
    Ok(())
}

fn output_mode<R: Read>(entry: &tar::Entry<'_, R>, path: &str, mode: u32) -> Result<u32> {
    if path == SANDBOX && mode == 0o4755 {
        // Preserve the vendor's Chromium SUID fallback at this exact authenticated path.
        ensure!(
            entry.header().uid()? == 0 && entry.header().gid()? == 0,
            "VS Code setuid sandbox is not root-owned"
        );
        return Ok(mode);
    }
    ensure!(
        mode & !0o777 == 0,
        "unexpected special permissions on VS Code file {path:?}"
    );
    Ok(if descendant(path, APP) && mode & 0o111 != 0 {
        0o755
    } else {
        0o644
    })
}

fn read_reviewed_prefix<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &str,
    mode: u32,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if matches!(path, EXECUTABLE | SANDBOX) {
        ensure!(
            mode & 0o111 != 0,
            "VS Code executable {path:?} has no execute bits"
        );
        let file_size = entry.size();
        entry.take(MAX_REVIEWED_BYTES).read_to_end(&mut bytes)?;
        native_elf(&bytes, file_size, NativeArchitecture::X86_64)
            .with_context(|| format!("validating {path:?}"))?;
    } else if matches!(path, WRAPPER | DESKTOP | URL_HANDLER) {
        ensure!(
            entry.size() <= MAX_REVIEWED_BYTES,
            "oversized VS Code integration file {path:?}"
        );
        entry.read_to_end(&mut bytes)?;
        let contents = std::str::from_utf8(&bytes)?;
        if path == WRAPPER {
            ensure!(
                mode & 0o111 != 0
                    && matches!(
                        contents.lines().next(),
                        Some("#!/usr/bin/env sh" | "#!/bin/sh")
                    )
                    && contents.contains("ELECTRON_RUN_AS_NODE=1")
                    && contents.contains("resources/app/out/cli.js"),
                "unrecognized VS Code command wrapper"
            );
        } else {
            desktop_commands(path, contents)?;
        }
    } else if REQUIRED_FILES.contains(&path) {
        ensure!(entry.size() > 0, "empty VS Code file {path:?}");
    }
    Ok(bytes)
}

pub(crate) fn native_elf(
    bytes: &[u8],
    file_size: u64,
    architecture: NativeArchitecture,
) -> Result<()> {
    let (machine, interpreter): (_, &[u8]) = match architecture {
        NativeArchitecture::X86_64 => (elf::EM_X86_64, b"/lib64/ld-linux-x86-64.so.2\0"),
        #[cfg(feature = "desktop")]
        NativeArchitecture::Aarch64 => (elf::EM_AARCH64, b"/lib/ld-linux-aarch64.so.1\0"),
    };
    type Elf = elf::FileHeader64<LittleEndian>;
    let header = Elf::parse(bytes).context("expected a 64-bit little-endian ELF")?;
    let endian = header.endian()?;
    ensure!(
        header.e_machine(endian) == machine
            && matches!(header.e_type(endian), elf::ET_DYN | elf::ET_EXEC),
        "expected a Linux ELF executable for {}",
        architecture.pacman_name()
    );
    let segments = header.program_headers(endian, bytes)?;
    let entry = header.e_entry(endian);
    if let Some(segment) = segments
        .iter()
        .find(|segment| segment.p_type(endian) == elf::PT_INTERP)
    {
        ensure!(
            segment.data(endian, bytes).ok() == Some(interpreter),
            "unexpected ELF interpreter"
        );
    }
    let mut has_entry_segment = false;
    for segment in segments
        .iter()
        .filter(|segment| segment.p_type(endian) == elf::PT_LOAD)
    {
        let (offset, size) = segment.file_range(endian);
        let address = segment.p_vaddr(endian);
        ensure!(
            size <= segment.p_memsz(endian)
                && offset.checked_add(size).is_some_and(|end| end <= file_size)
                && address.checked_add(segment.p_memsz(endian)).is_some(),
            "invalid ELF load segment"
        );
        if segment.p_flags(endian).0 & elf::PF_X.0 != 0
            && (address..address + size).contains(&entry)
        {
            has_entry_segment = true;
        }
    }
    ensure!(has_entry_segment, "ELF has no executable entry segment");
    Ok(())
}

fn desktop_commands(path: &str, contents: &str) -> Result<()> {
    let expected: &[&str] = if path == DESKTOP {
        &[
            "/usr/share/code/code %F",
            "/usr/share/code/code --new-window %F",
        ]
    } else {
        &["/usr/share/code/code --open-url %U"]
    };
    let entries = contents
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()));
    ensure!(
        entries
            .clone()
            .filter_map(|(key, value)| (key == "Exec").then_some(value))
            .eq(expected.iter().copied()),
        "unexpected VS Code launcher commands in {path:?}"
    );
    ensure!(
        !entries
            .clone()
            .any(|(key, value)| key == "DBusActivatable" && value != "false"),
        "unexpected D-Bus activation in VS Code launcher {path:?}"
    );
    Ok(())
}

pub(crate) fn header(kind: EntryType, mode: u32, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mode(mode);
    header.set_mtime(0);
    header.set_size(size);
    header
}

pub(crate) fn append_file(
    output: &mut Builder<impl Write>,
    mtree: &mut String,
    path: &str,
    size: u64,
    mode: u32,
    data: impl Read,
) -> Result<()> {
    let mut data = DigestReader {
        reader: data,
        digest: Sha256::new(),
        bytes: 0,
    };
    output
        .append_data(&mut header(EntryType::Regular, mode, size), path, &mut data)
        .with_context(|| format!("packing VS Code file {path:?}"))?;
    ensure!(data.bytes == size, "truncated VS Code file {path:?}");
    writeln!(
        mtree,
        "./{} type=file uid=0 gid=0 mode={mode:o} time=0.0 size={size} sha256digest={:x}",
        mtree_path(path),
        data.digest.finalize()
    )?;
    Ok(())
}

pub(crate) fn append_link(
    output: &mut Builder<impl Write>,
    mtree: &mut String,
    path: &str,
    target: &str,
) -> Result<()> {
    output.append_link(&mut header(EntryType::Symlink, 0o777, 0), path, target)?;
    writeln!(
        mtree,
        "./{} type=link uid=0 gid=0 mode=777 time=0.0 link={}",
        mtree_path(path),
        mtree_path(target)
    )?;
    Ok(())
}

fn mtree_path(path: &str) -> String {
    path.replace(' ', "\\040")
}

struct DigestReader<R> {
    reader: R,
    digest: Sha256,
    bytes: u64,
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buf)?;
        self.bytes += read as u64;
        self.digest.update(&buf[..read]);
        Ok(read)
    }
}
