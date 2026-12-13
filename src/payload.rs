use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};
use object::read::elf::{FileHeader, ProgramHeader};
use object::{LittleEndian, elf};
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, EntryType, Header};

use crate::deb::check_tar_end;

const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 16_384;
const MAX_PATH_BYTES: usize = 255;

pub(crate) fn copy_payload(
    input: impl Read,
    app: &str,
    output: &mut Builder<impl Write>,
    mtree: &mut String,
) -> Result<u64> {
    ensure!(safe_component(app), "invalid application name {app:?}");
    let app_root = format!("opt/{app}");
    let app_prefix = format!("{app_root}/");
    let command = format!("usr/bin/{app}");
    let mut archive = Archive::new(input.take(MAX_ARCHIVE_BYTES + 1));
    let mut source_paths = HashSet::new();
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut file_bytes = 0;
    let mut has_executable = false;

    // Raw entries expose extension records instead of letting them override a header.
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry.context("reading the Debian payload tar")?;
        ensure!(source_paths.len() < MAX_ENTRIES, "too many payload entries");
        let kind = entry.header().entry_type();
        ensure!(
            kind.is_dir() || kind.is_file(),
            "unsupported payload entry type {kind:?} at {:?}",
            String::from_utf8_lossy(&entry.path_bytes())
        );
        let path = safe_path(&entry.path_bytes(), kind.is_dir())?.to_owned();
        ensure!(
            source_paths.insert(path.clone()),
            "duplicate payload path {path:?}"
        );
        let mode = entry.header().mode()?;
        ensure!(mode & !0o777 == 0, "special permissions on {path:?}");

        if kind.is_dir() {
            ensure!(entry.size() == 0, "directory {path:?} contains data");
            if matches!(path.as_str(), "" | "opt" | "usr" | "usr/bin") {
                continue;
            }
            ensure!(
                path == app_root || path.starts_with(&app_prefix),
                "directory {path:?} is outside the application directory"
            );
            append_directories(&path, &files, &mut directories, output, mtree)?;
            continue;
        }

        ensure!(
            path.starts_with(&app_prefix) || path == command,
            "file {path:?} is outside the application directory and command path"
        );
        ensure!(
            !directories.contains(&path),
            "file {path:?} is also a directory"
        );
        let executable = mode & 0o111 != 0;
        ensure!(
            path != command || executable,
            "command {path:?} is not executable"
        );

        let size = entry.size();
        ensure!(
            size <= MAX_FILE_BYTES,
            "file {path:?} exceeds the payload file size limit"
        );
        file_bytes += size;
        ensure!(
            file_bytes <= MAX_ARCHIVE_BYTES,
            "payload exceeds the total file size limit"
        );
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size as usize)?;
        entry
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading {path:?}"))?;
        ensure!(bytes.len() as u64 == size, "truncated file {path:?}");

        if executable {
            check_static_elf(&bytes).with_context(|| format!("checking {path:?}"))?;
            has_executable = true;
        }
        if path.starts_with(&app_prefix) {
            let (parent, _) = path
                .rsplit_once('/')
                .context("missing application file parent")?;
            append_directories(parent, &files, &mut directories, output, mtree)?;
        }
        files.insert(path.clone());
        let mode = if executable { 0o755 } else { 0o644 };
        append_entry(output, &path, EntryType::Regular, mode, &bytes)?;
        writeln!(
            mtree,
            "./{path} type=file uid=0 gid=0 mode={mode:o} time=0.0 size={size} sha256digest={:x}",
            Sha256::digest(&bytes)
        )?;
    }

    ensure!(has_executable, "payload contains no supported executable");
    check_tar_end(archive.into_inner(), "payload")?;
    Ok(file_bytes)
}

fn safe_component(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
}

fn safe_path(raw: &[u8], directory: bool) -> Result<&str> {
    ensure!(raw.len() <= MAX_PATH_BYTES, "payload path is too long");
    let raw = std::str::from_utf8(raw).context("payload path is not UTF-8")?;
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
        path.split('/').all(safe_component),
        "unsafe payload path {raw:?}"
    );
    Ok(path)
}

fn append_directories(
    path: &str,
    files: &HashSet<String>,
    directories: &mut HashSet<String>,
    output: &mut Builder<impl Write>,
    mtree: &mut String,
) -> Result<()> {
    // The shared opt directory belongs to the Arch filesystem package.
    for end in path
        .match_indices('/')
        .map(|(index, _)| index)
        .chain([path.len()])
        .skip(1)
    {
        let directory = &path[..end];
        ensure!(
            !files.contains(directory),
            "directory {directory:?} is also a file"
        );
        if !directories.contains(directory) {
            ensure!(
                directories.len() < MAX_ENTRIES,
                "too many application directories"
            );
            directories.insert(directory.to_owned());
            append_entry(
                output,
                &format!("{directory}/"),
                EntryType::Directory,
                0o755,
                &[],
            )?;
            writeln!(mtree, "./{directory} type=dir uid=0 gid=0 mode=755")?;
        }
    }
    Ok(())
}

fn append_entry(
    output: &mut Builder<impl Write>,
    path: &str,
    kind: EntryType,
    mode: u32,
    bytes: &[u8],
) -> Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mode(mode);
    header.set_mtime(0);
    header.set_size(bytes.len() as u64);
    output
        .append_data(&mut header, path, bytes)
        .with_context(|| format!("packaging {path:?}"))
}

fn check_static_elf(bytes: &[u8]) -> Result<()> {
    type ElfHeader = elf::FileHeader64<LittleEndian>;
    let header = ElfHeader::parse(bytes).context("reading the 64-bit ELF header")?;
    let endian = header
        .endian()
        .context("expected a little-endian ELF executable")?;
    ensure!(
        matches!(
            header.e_ident().os_abi,
            elf::ELFOSABI_NONE | elf::ELFOSABI_LINUX
        ),
        "expected a Linux ELF ABI"
    );
    ensure!(
        header.e_type(endian) == elf::ET_EXEC && header.e_machine(endian) == elf::EM_X86_64,
        "expected a native static ET_EXEC binary"
    );
    ensure!(
        header.e_version(endian) == u32::from(elf::EV_CURRENT.0)
            && usize::from(header.e_ehsize(endian)) == std::mem::size_of::<ElfHeader>(),
        "invalid ELF header"
    );
    ensure!(
        (1..=1024).contains(&header.e_phnum(endian)),
        "invalid ELF program header count"
    );
    ensure!(
        header.e_phoff(endian) >= u64::from(header.e_ehsize(endian)),
        "ELF program headers overlap the ELF header"
    );
    let segments = header.program_headers(endian, bytes)?;
    let entry = header.e_entry(endian);
    let mut has_entry_segment = false;

    for segment in segments {
        let kind = segment.p_type(endian);
        ensure!(
            !matches!(kind, elf::PT_DYNAMIC | elf::PT_INTERP),
            "ELF has a dynamic or interpreter segment"
        );
        if kind == elf::PT_LOAD {
            let address = segment.p_vaddr(endian);
            let file_size = segment.p_filesz(endian);
            let memory_size = segment.p_memsz(endian);
            ensure!(
                file_size <= memory_size
                    && segment.data(endian, bytes).is_ok()
                    && address.checked_add(memory_size).is_some(),
                "invalid ELF load segment"
            );
            if segment.p_flags(endian).0 & elf::PF_X.0 != 0
                && (address..address + file_size).contains(&entry)
            {
                has_entry_segment = true;
            }
        }
    }

    ensure!(
        has_entry_segment,
        "ELF entry point is outside executable file-backed memory"
    );
    Ok(())
}
