use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use tar::{Archive, Builder, EntryType, Header};

use crate::ubuntu_files::{capture, collect, valid_name};

const MAX_ENTRIES: usize = 200_000;
const MAX_PATH: usize = 4096;
const MAX_DEPTH: usize = 128;
const MAX_METADATA: usize = 32 * 1024 * 1024;
const MAX_CONTENT: u64 = 16 * 1024 * 1024 * 1024;
const MAX_LINKS: usize = 40;
const MAX_NAME: usize = 255;
const MAX_EXPORT_ATTEMPTS: usize = 128;
const TAR_BLOCK: usize = 512;
const GNU_RECORD: usize = 20 * TAR_BLOCK;

const IMPORT: &str = r#"
temp=$(/usr/bin/mktemp -d -- '.archdeb-incoming.XXXXXXXX')
trap '/usr/bin/rm -rf -- "$temp"' EXIT
/usr/bin/tar --extract --file=- --directory="$temp" --no-same-owner --same-permissions --delay-directory-restore
name=$2
/usr/bin/mv -nT -- "$temp" "./$name"
if test -d "$temp"; then
    name="$3 (${temp##*.})"
    /usr/bin/mv -nT -- "$temp" "./$name"
    if test -d "$temp"; then
        printf '%s\n' 'Could not choose an unused folder name in Ubuntu.' >&2
        exit 1
    fi
fi
trap - EXIT
printf '%s' "$name"
"#;

const EXPORT: &str = r#"
if test ! -d "./$2" || test -L "./$2"; then
    printf '%s\n' 'This folder is no longer available in Ubuntu.' >&2
    exit 1
fi
cd -P -- "./$2"
test "$(pwd -P)" = "$1/$2"
exec /bin/bash -eo pipefail <<'ARCHDEB_EXPORT'
device=$(/usr/bin/stat -c %d -- .)
/usr/bin/find . -xdev -printf "%D %y\n" |
    /usr/bin/awk -v device="$device" '
        "D" $1 != "D" device { mount = 1 }
        $2 != "d" && $2 != "f" && $2 != "l" { special = 1 }
        END {
            if (mount) print "The folder contains a mounted filesystem." > "/dev/stderr"
            if (special) print "The folder contains a socket or another special file." > "/dev/stderr"
            exit mount || special
        }
    '
exec 3>&1
/usr/bin/tar --create --format=gnu --hard-dereference --one-file-system \
    --warning=xdev --warning=file-ignored --file=- -- . 2>&1 >&3 |
    /usr/bin/awk 'NR <= 4 { print substr($0, 1, 500) > "/dev/stderr" } END { exit NR != 0 }'
ARCHDEB_EXPORT
"#;

pub(crate) fn import_with(
    make_command: &impl Fn(&str, &[&str]) -> Result<Command>,
    host: &Path,
    staging: &Path,
) -> Result<String> {
    let name = host
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| valid_name(name))
        .context("Choose an Arch folder with a valid name.")?;
    let directory = open_directory(host).context("Open the selected Arch folder")?;
    let mut archive = Builder::new(tempfile::tempfile_in(staging)?);
    let mut tree = Tree::default();
    append_directory(&mut archive, &mut tree, &directory, Path::new(""))?;
    tree.validate_links()?;
    let mut snapshot = archive.into_inner()?;
    snapshot.rewind()?;

    let stem = &name[..name.floor_char_boundary(MAX_NAME - 11)];
    let mut command = make_command(IMPORT, &[name, stem])?;
    command.stdin(Stdio::from(snapshot));
    let output = capture(command, "Copy the folder to Ubuntu", MAX_NAME as u64)?;
    let copied = std::str::from_utf8(&output)?;
    let suffix = copied
        .strip_prefix(stem)
        .and_then(|text| text.strip_prefix(" ("))
        .and_then(|text| text.strip_suffix(')'));
    ensure!(
        copied == name
            || suffix.is_some_and(|suffix| {
                suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }),
        "Ubuntu returned an unexpected folder name."
    );
    Ok(copied.to_owned())
}

pub(crate) fn export_with(
    make_command: &impl Fn(&str, &[&str]) -> Result<Command>,
    name: &str,
    host_parent: &Path,
) -> Result<PathBuf> {
    ensure!(valid_name(name), "Expected an Ubuntu folder name.");
    let parent = open_directory(host_parent).context("Open the selected Arch destination")?;
    let temporary = tempfile::Builder::new()
        .prefix(".archdeb-incoming.")
        .tempdir_in(fd_path(&parent))?;
    collect(
        make_command(EXPORT, &[name])?,
        "Copy the folder to Arch",
        |source| extract_tree(source, temporary.path()),
    )?;
    let temporary_name = CString::new(
        temporary
            .path()
            .file_name()
            .context("Missing staging directory")?
            .as_bytes(),
    )?;
    for attempt in 1..=MAX_EXPORT_ATTEMPTS {
        let candidate = if attempt == 1 {
            name.to_owned()
        } else {
            let suffix = format!(" ({attempt})");
            let stem = &name[..name.floor_char_boundary(MAX_NAME - suffix.len())];
            format!("{stem}{suffix}")
        };
        match publish_directory(&parent, &temporary_name, &CString::new(candidate.as_str())?) {
            Ok(()) => return Ok(host_parent.join(candidate)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("Publish the copied Arch folder"),
        }
    }
    bail!("Could not choose an unused folder name in this Arch directory.");
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path.components().collect::<PathBuf>())
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn open_child(parent: &File, name: &OsStr) -> Result<File> {
    let name = CString::new(name.as_bytes())?;
    // All fields of open_how are unsigned integers, and new fields use zero defaults.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_MAGICLINKS;
    // The parent and arguments stay alive for the syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            &how,
            size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error())
            .context("Open a folder entry without following links or crossing a mount");
    }
    // A successful syscall returns a new descriptor owned by this File.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

fn read_link(file: &File) -> Result<PathBuf> {
    let mut bytes = [0; MAX_PATH + 1];
    // An empty relative name reads the link pinned by the O_PATH descriptor.
    let size = unsafe {
        libc::readlinkat(
            file.as_raw_fd(),
            c"".as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if size < 0 {
        return Err(io::Error::last_os_error()).context("Read the symbolic link");
    }
    ensure!(
        size as usize <= MAX_PATH,
        "A folder symbolic link is too long."
    );
    Ok(PathBuf::from(OsStr::from_bytes(&bytes[..size as usize])))
}

fn publish_directory(parent: &File, source: &CString, destination: &CString) -> io::Result<()> {
    // Both names are NUL-terminated basenames relative to the same open directory.
    let result = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            source.as_ptr(),
            parent.as_raw_fd(),
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[derive(Debug)]
enum Node {
    Directory,
    Regular,
    Link(PathBuf),
}

#[derive(Default)]
struct Tree {
    nodes: BTreeMap<PathBuf, Node>,
    metadata: usize,
    content: u64,
}

impl Tree {
    fn add(&mut self, path: &Path, node: Node, size: u64) -> Result<()> {
        let bytes = path.as_os_str().as_bytes();
        ensure!(
            bytes.len() <= MAX_PATH && path.components().count() <= MAX_DEPTH,
            "A path inside the folder is too long."
        );
        let link_bytes = match &node {
            Node::Link(target) => target.as_os_str().as_bytes().len(),
            _ => 0,
        };
        self.metadata += bytes.len() + link_bytes;
        ensure!(
            self.nodes.len() < MAX_ENTRIES && self.metadata <= MAX_METADATA,
            "The folder contains too many entries or long names."
        );
        self.content = self
            .content
            .checked_add(size)
            .context("The folder is too large.")?;
        ensure!(
            self.content <= MAX_CONTENT,
            "The folder exceeds the 16 GiB transfer limit."
        );
        let parent = path.parent().context("Invalid folder entry path.")?;
        ensure!(
            parent.as_os_str().is_empty()
                || matches!(self.nodes.get(parent), Some(Node::Directory)),
            "A folder entry is missing its parent directory."
        );
        ensure!(
            self.nodes.insert(path.to_owned(), node).is_none(),
            "The folder contains a duplicate path."
        );
        Ok(())
    }

    fn validate_links(&self) -> Result<()> {
        for (path, node) in &self.nodes {
            if let Node::Link(target) = node {
                self.resolve_link(path, target)
                    .with_context(|| format!("Cannot copy symbolic link {}.", path.display()))?;
            }
        }
        Ok(())
    }

    fn resolve_link(&self, path: &Path, target: &Path) -> Result<()> {
        let mut current = path
            .parent()
            .context("Invalid folder symbolic link.")?
            .to_owned();
        let mut remaining = VecDeque::new();
        prepend_target(&mut remaining, target)?;
        let mut traversed = 1;
        while let Some(part) = remaining.pop_front() {
            match part {
                b"" | b"." => {}
                b".." => ensure!(current.pop(), "The link points outside the copied folder."),
                name => {
                    current.push(OsStr::from_bytes(name));
                    match self.nodes.get(&current) {
                        Some(Node::Directory) => {}
                        Some(Node::Regular) => {
                            ensure!(remaining.is_empty(), "The link uses a file as a directory.");
                        }
                        Some(Node::Link(other)) => {
                            ensure!(
                                traversed < MAX_LINKS,
                                "The link chain is too long or circular."
                            );
                            traversed += 1;
                            current.pop();
                            prepend_target(&mut remaining, other)?;
                        }
                        // A generated target may be missing. Continue checking lexical traversal
                        // and any known links after later parent components.
                        None => {}
                    }
                }
            }
        }
        Ok(())
    }
}

fn prepend_target<'a>(remaining: &mut VecDeque<&'a [u8]>, target: &'a Path) -> Result<()> {
    let bytes = target.as_os_str().as_bytes();
    ensure!(
        !bytes.is_empty() && !bytes.starts_with(b"/") && bytes.len() <= MAX_PATH,
        "Expected a bounded relative link within the copied folder."
    );
    // Preserve dots and a trailing slash: a regular file followed by / or /. cannot resolve.
    for part in bytes.rsplit(|byte| *byte == b'/') {
        remaining.push_front(part);
    }
    ensure!(
        remaining.len() <= MAX_PATH,
        "The expanded link target is too long."
    );
    Ok(())
}

fn make_header(kind: EntryType, mode: u32, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(size);
    header
}

fn append_directory(
    archive: &mut Builder<File>,
    tree: &mut Tree,
    directory: &File,
    relative: &Path,
) -> Result<()> {
    for entry in fs::read_dir(fd_path(directory))? {
        let name = entry?.file_name();
        let path = relative.join(&name);
        let child = open_child(directory, &name)?;
        let metadata = child.metadata()?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            tree.add(&path, Node::Directory, 0)?;
            archive.append_data(
                &mut make_header(EntryType::Directory, 0o700, 0),
                &path,
                io::empty(),
            )?;
            append_directory(archive, tree, &child, &path)?;
        } else if kind.is_file() {
            tree.add(&path, Node::Regular, metadata.len())?;
            let source = File::open(fd_path(&child))?;
            let mut data = (&source).take(metadata.len());
            archive.append_data(
                &mut make_header(
                    EntryType::Regular,
                    file_mode(metadata.mode()),
                    metadata.len(),
                ),
                &path,
                &mut data,
            )?;
            let after = source.metadata()?;
            ensure!(
                data.limit() == 0
                    && after.len() == metadata.len()
                    && after.mtime() == metadata.mtime()
                    && after.mtime_nsec() == metadata.mtime_nsec()
                    && after.ctime() == metadata.ctime()
                    && after.ctime_nsec() == metadata.ctime_nsec(),
                "A file changed while copying the folder: {}.",
                path.display()
            );
        } else if kind.is_symlink() {
            let target = read_link(&child)?;
            append_link(archive, &path, &target)?;
            tree.add(&path, Node::Link(target), 0)?;
        } else {
            bail!("The folder contains a special file: {}.", path.display());
        }
    }
    Ok(())
}

fn append_link(archive: &mut Builder<File>, path: &Path, target: &Path) -> Result<()> {
    let target = target.as_os_str().as_bytes();
    let mut header = make_header(EntryType::Symlink, 0o777, 0);
    if target.len() > header.as_old().linkname.len() {
        archive.append_data(
            &mut make_header(EntryType::GNULongLink, 0o600, (target.len() + 1) as u64),
            "././@LongLink",
            target.chain(io::repeat(0).take(1)),
        )?;
    } else {
        header.set_link_name_literal(target)?;
    }
    archive.append_data(&mut header, path, io::empty())?;
    Ok(())
}

fn archive_path(bytes: &[u8]) -> Result<&Path> {
    if matches!(bytes, b"." | b"./") {
        return Ok(Path::new(""));
    }
    let bytes = bytes.strip_prefix(b"./").unwrap_or(bytes);
    let bytes = bytes.strip_suffix(b"/").unwrap_or(bytes);
    ensure!(
        !bytes.is_empty()
            && bytes.len() <= MAX_PATH
            && !bytes.contains(&0)
            && bytes
                .split(|byte| *byte == b'/')
                .all(|part| { !matches!(part, b"" | b"." | b"..") && part.len() <= MAX_NAME }),
        "Ubuntu returned an unsafe folder path."
    );
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

fn long_field(entry: &mut impl Read, size: u64) -> Result<Vec<u8>> {
    ensure!(
        (2..=(MAX_PATH + 2) as u64).contains(&size),
        "Ubuntu returned an oversized or empty GNU tar field."
    );
    let mut field = vec![0; size as usize];
    entry.read_exact(&mut field)?;
    ensure!(
        field.pop() == Some(0) && !field.contains(&0),
        "Ubuntu returned a malformed GNU tar field."
    );
    Ok(field)
}

fn file_mode(mode: u32) -> u32 {
    0o600 | (mode & 0o111)
}

fn extract_tree(source: &mut dyn Read, destination: &Path) -> Result<()> {
    let mut archive = Archive::new(source);
    let mut tree = Tree::default();
    let mut root = false;
    let mut long_path = None;
    let mut long_link = None;
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        let pending = match kind {
            EntryType::GNULongName => Some(&mut long_path),
            EntryType::GNULongLink => Some(&mut long_link),
            _ => None,
        };
        if let Some(pending) = pending {
            ensure!(
                pending.is_none(),
                "Duplicate GNU tar extension in the Ubuntu folder."
            );
            *pending = Some(long_field(&mut entry, size)?);
            continue;
        }

        let extension = long_path.take();
        let header_path = entry.header().path_bytes();
        let path = archive_path(extension.as_deref().unwrap_or(&header_path))?.to_owned();
        let target = long_link.take();
        if path.as_os_str().is_empty() {
            ensure!(
                !root && kind == EntryType::Directory && size == 0 && target.is_none(),
                "Ubuntu returned an invalid folder archive root."
            );
            root = true;
            continue;
        }
        ensure!(root, "The Ubuntu folder archive has no root.");
        let output = destination.join(&path);
        match (kind, target) {
            (EntryType::Directory, None) if size == 0 => {
                tree.add(&path, Node::Directory, 0)?;
                fs::create_dir(&output)?;
                fs::set_permissions(&output, fs::Permissions::from_mode(0o700))?;
            }
            (EntryType::Regular, None) => {
                tree.add(&path, Node::Regular, size)?;
                let mode = file_mode(entry.header().mode()?);
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&output)?;
                ensure!(
                    io::copy(&mut entry, &mut file)? == size,
                    "Ubuntu returned a truncated file."
                );
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            (EntryType::Symlink, target) if size == 0 => {
                let short = entry.header().link_name_bytes();
                let bytes = target
                    .as_deref()
                    .or(short.as_deref())
                    .context("Missing folder symbolic link target.")?;
                ensure!(
                    !bytes.is_empty() && bytes.len() <= MAX_PATH && !bytes.contains(&0),
                    "Ubuntu returned an invalid folder symbolic link."
                );
                let target = PathBuf::from(OsStr::from_bytes(bytes));
                tree.add(&path, Node::Link(target), 0)?;
            }
            _ => bail!("The Ubuntu folder contains an unsupported archive entry."),
        }
    }
    ensure!(
        root && long_path.is_none() && long_link.is_none(),
        "Ubuntu returned an incomplete folder archive."
    );
    // The raw iterator consumes the first zero block. Require the second and only GNU tar padding.
    let mut padding = Vec::new();
    archive
        .into_inner()
        .take((GNU_RECORD + 1) as u64)
        .read_to_end(&mut padding)?;
    ensure!(
        (TAR_BLOCK..GNU_RECORD).contains(&padding.len())
            && padding.len().is_multiple_of(TAR_BLOCK)
            && padding.iter().all(|byte| *byte == 0),
        "Ubuntu returned invalid folder archive padding."
    );
    tree.validate_links()?;
    for (path, node) in tree.nodes {
        if let Node::Link(target) = node {
            symlink(target, destination.join(path))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guest_command(directory: &Path, script: &str, args: &[&str]) -> Result<Command> {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("set -eu\numask 077\ncd -P -- \"$1\"\n{script}"))
            .arg("arch-deb-folder-test")
            .arg(directory)
            .args(args);
        Ok(command)
    }

    #[test]
    fn project_copy_preserves_nested_data_links_and_existing_folders() -> Result<()> {
        let arch = tempfile::tempdir()?;
        let ubuntu = tempfile::tempdir()?;
        let guest = |script: &str, args: &[&str]| guest_command(ubuntu.path(), script, args);
        let name = "café project";
        let project = arch.path().join(name);
        let long_file = "nested-file-".repeat(12);
        let long_link = "project-link-".repeat(12);
        let target = format!("../{long_file}");
        fs::create_dir_all(project.join("source/deep"))?;
        fs::create_dir(project.join("empty"))?;
        fs::write(project.join("source").join(&long_file), b"original")?;
        fs::write(project.join("source/run"), b"#!/bin/sh\n")?;
        fs::set_permissions(
            project.join("source/run"),
            fs::Permissions::from_mode(0o755),
        )?;
        symlink(&target, project.join("source/deep").join(&long_link))?;
        symlink("source/deep", project.join("contents"))?;
        symlink("contents/../../empty", project.join("routed"))?;
        symlink("generated/.hidden/output", project.join("pending"))?;

        assert_eq!(import_with(&guest, &project, arch.path())?, name);
        let second_guest = import_with(&guest, &project, arch.path())?;
        assert_ne!(second_guest, name);
        assert!(ubuntu.path().join(&second_guest).join("empty").is_dir());
        let current = ubuntu.path().join(name);
        assert_eq!(
            fs::read_link(current.join("contents").join(&long_link))?,
            Path::new(&target)
        );
        fs::write(current.join("source").join(&long_file), b"edited in Ubuntu")?;

        symlink(
            "unrelated-missing-folder",
            arch.path().join(format!("{name} (2)")),
        )?;
        let export = export_with(&guest, name, arch.path())?;
        assert_eq!(export, arch.path().join(format!("{name} (3)")));
        assert_eq!(
            fs::read(export.join("contents").join(&long_link))?,
            b"edited in Ubuntu"
        );
        assert_eq!(
            fs::read(project.join("contents").join(&long_link))?,
            b"original"
        );
        assert_eq!(
            fs::read_link(export.join("contents").join(&long_link))?,
            Path::new(&target)
        );
        assert_eq!(
            fs::read_link(arch.path().join(format!("{name} (2)")))?,
            Path::new("unrelated-missing-folder")
        );
        assert!(export.join("routed").is_dir());
        assert_eq!(
            fs::read_link(export.join("pending"))?,
            Path::new("generated/.hidden/output")
        );
        assert_eq!(fs::read_dir(export.join("empty"))?.count(), 0);
        assert_eq!(
            fs::metadata(export.join("source/run"))?
                .permissions()
                .mode()
                & 0o777,
            0o711
        );
        Ok(())
    }

    #[test]
    fn rejects_links_that_escape_after_resolution_and_special_files() -> Result<()> {
        let arch = tempfile::tempdir()?;
        let ubuntu = tempfile::tempdir()?;
        let guest = |script: &str, args: &[&str]| guest_command(ubuntu.path(), script, args);
        let project = arch.path().join("project");
        fs::create_dir(&project)?;
        symlink(".", project.join("root"))?;
        symlink("root/../other", project.join("unsafe"))?;
        let error = import_with(&guest, &project, arch.path()).unwrap_err();
        assert!(format!("{error:#}").contains("outside the copied folder"));
        assert!(fs::read_dir(ubuntu.path())?.next().is_none());

        let linked = arch.path().join("link");
        symlink(&project, &linked)?;
        let with_slash = PathBuf::from(format!("{}/", linked.display()));
        assert!(import_with(&guest, &with_slash, arch.path()).is_err());

        let project = ubuntu.path().join("project");
        fs::create_dir(&project)?;
        fs::write(project.join("file"), b"content")?;
        symlink("file/.", project.join("unsafe"))?;
        let error = export_with(&guest, "project", arch.path()).unwrap_err();
        assert!(format!("{error:#}").contains("uses a file as a directory"));
        assert!(!arch.path().join("project (2)").exists());
        fs::remove_file(project.join("unsafe"))?;
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(project.join("fifo"))
                .status()?
                .success()
        );
        let error = export_with(&guest, "project", arch.path()).unwrap_err();
        assert!(format!("{error:#}").contains("special file"));
        assert!(!arch.path().join("project (2)").exists());
        Ok(())
    }

    #[test]
    fn raw_archive_rejects_unsafe_entries_and_nonzero_tail() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert!(archive_path(b"./a/../outside").is_err());
        assert!(archive_path(b"/host/secret").is_err());

        let minimal = || -> Result<Builder<Vec<u8>>> {
            let mut archive = Builder::new(Vec::new());
            archive.append_data(
                &mut make_header(EntryType::Directory, 0o700, 0),
                ".",
                io::empty(),
            )?;
            Ok(archive)
        };

        let mut archive = minimal()?;
        archive.append_data(
            &mut make_header(EntryType::Fifo, 0o600, 0),
            "fifo",
            io::empty(),
        )?;
        let bytes = archive.into_inner()?;
        assert!(extract_tree(&mut bytes.as_slice(), temp.path()).is_err());

        let mut bytes = minimal()?.into_inner()?;
        bytes.extend_from_slice(b"extra");
        assert!(extract_tree(&mut bytes.as_slice(), temp.path()).is_err());
        let bytes = minimal()?.into_inner()?;
        extract_tree(&mut bytes.as_slice(), temp.path())?;
        Ok(())
    }
}
