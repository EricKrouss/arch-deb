use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;

use crate::ubuntu_folders;

const DIRECTORY: &str = "/home/archdeb-app/Host files";
const TEMP_PREFIX: &str = ".archdeb-incoming.";
const NAME_BYTES: usize = 255;
const LIST_BYTES: u64 = 1024 * 1024;
const ERROR_BYTES: u64 = 4096;
pub(crate) const PRINT_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const PDF_HEADER_BYTES: u64 = 8;

// All document operations run as the guest desktop user. The current
// directory stays on the selected guest file system for the whole command.
const PREPARE: &str = r#"
set -eu
umask 077
if test -L "$1"; then
    printf '%s\n' 'The Ubuntu document folder is a symbolic link.' >&2
    exit 1
fi
/usr/bin/mkdir -p -- "$1"
cd -P -- "$1"
test "$(pwd -P)" = "$1"
"#;

const LIST: &str = r#"
exec /usr/bin/find . -mindepth 1 -maxdepth 1 \( -type f -o -type d \) ! -name '.archdeb-incoming.*' -printf '%f\0%y\0%s\0'
"#;

const IMPORT: &str = r#"
temp=$(/usr/bin/mktemp -- '.archdeb-incoming.XXXXXXXX')
trap '/usr/bin/rm -f -- "$temp"' EXIT
/usr/bin/cat > "$temp"
test "$(/usr/bin/stat --printf=%s -- "$temp")" = "$3"
name=$2
if ! /usr/bin/ln -T -- "$temp" "./$name" 2>/dev/null; then
    if test ! -e "./$name" && test ! -L "./$name"; then
        printf '%s\n' 'Could not create the file in Ubuntu.' >&2
        exit 1
    fi
    name="$4 (${temp##*.})$5"
    /usr/bin/ln -T -- "$temp" "./$name"
fi
printf '%s' "$name"
"#;

const REGULAR_FILE: &str = r#"
if test ! -f "./$2" || test -L "./$2"; then
    printf '%s\n' 'This document is no longer available in Ubuntu.' >&2
    exit 1
fi
"#;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Document {
    pub(crate) name: String,
    pub(crate) kind: DocumentKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DocumentKind {
    File(u64),
    Folder,
}

impl Document {
    pub(crate) fn can_print(&self) -> bool {
        pdf_name(&self.name)
            && matches!(self.kind, DocumentKind::File(size) if (PDF_HEADER_BYTES..=PRINT_BYTES).contains(&size))
    }

    pub(crate) fn is_folder(&self) -> bool {
        self.kind == DocumentKind::Folder
    }
}

pub(crate) fn guest_path(name: &str) -> Result<String> {
    ensure!(valid_name(name), "Expected an Ubuntu document name.");
    Ok(format!("{DIRECTORY}/{name}"))
}

pub(crate) fn prepare_with(command: &impl Fn(&[&str]) -> Result<Command>) -> Result<()> {
    capture(
        guest_command(command, "", &[])?,
        "Prepare Ubuntu’s Host files folder",
        0,
    )
    .map(drop)
}

pub(crate) fn list_with(command: &impl Fn(&[&str]) -> Result<Command>) -> Result<Vec<Document>> {
    let output = capture(
        guest_command(command, LIST, &[])?,
        "List files in Ubuntu",
        LIST_BYTES,
    )?;
    if output.is_empty() {
        return Ok(Vec::new());
    }
    let fields = output
        .strip_suffix(&[0])
        .context("Ubuntu returned an incomplete document list")?
        .split(|byte| *byte == 0)
        .collect::<Vec<_>>();
    let (entries, remainder) = fields.as_chunks::<3>();
    ensure!(remainder.is_empty(), "Invalid Ubuntu document list.");
    let mut documents = Vec::new();
    for entry in entries {
        let Ok(name) = std::str::from_utf8(entry[0]) else {
            continue;
        };
        if valid_name(name) {
            let kind = match entry[1] {
                b"f" => DocumentKind::File(std::str::from_utf8(entry[2])?.parse()?),
                b"d" => DocumentKind::Folder,
                _ => bail!("Ubuntu returned an invalid file type."),
            };
            documents.push(Document {
                name: name.to_owned(),
                kind,
            });
        }
    }
    documents.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(documents)
}

pub(crate) fn import_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    host: &Path,
) -> Result<Document> {
    transfer_import(command, open_import(host)?)
}

pub(crate) fn import_folder_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    host: &Path,
    staging: &Path,
) -> Result<Document> {
    let make_command = |body: &str, arguments: &[&str]| guest_command(command, body, arguments);
    let name = ubuntu_folders::import_with(&make_command, host, staging)?;
    Ok(Document {
        name,
        kind: DocumentKind::Folder,
    })
}

pub(crate) fn export_folder_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    name: &str,
    destination_parent: &Path,
) -> Result<PathBuf> {
    let make_command = |body: &str, arguments: &[&str]| guest_command(command, body, arguments);
    ubuntu_folders::export_with(&make_command, name, destination_parent)
}

pub(crate) fn import_many_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    files: &[PathBuf],
    folders: &[bool],
    staging: &Path,
) -> Result<Vec<Document>> {
    ensure!(
        !files.is_empty(),
        "Choose at least one file or folder to open in Ubuntu."
    );
    ensure!(
        files.len() == folders.len(),
        "The selection changed before copying."
    );
    let sources = files
        .iter()
        .zip(folders)
        .enumerate()
        .map(|(index, (path, &folder))| {
            let check = || {
                ensure!(
                    fs::symlink_metadata(path)?.is_dir() == folder,
                    "The file type changed before copying. Select it again."
                );
                if folder {
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .filter(|name| valid_name(name))
                        .context("Choose a folder with a valid name for Ubuntu")?;
                    Ok(HostSource::Folder(path, name))
                } else {
                    open_import(path).map(HostSource::File)
                }
            };
            check().with_context(|| format!("Check selection {} on Arch.", index + 1))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut documents = Vec::with_capacity(sources.len());
    for source in sources {
        let (name, transfer) = match source {
            HostSource::File(source) => (source.name, transfer_import(command, source)),
            HostSource::Folder(path, name) => (name, import_folder_with(command, path, staging)),
        };
        let transfer =
            transfer.with_context(|| format!("Copy {name} to Ubuntu’s Host files folder."));
        match transfer {
            Ok(document) => documents.push(document),
            Err(error) if documents.is_empty() => return Err(error),
            Err(error) => {
                return Err(error.context(format!(
                    "Ubuntu’s Host files folder contains {} of the selected copies.",
                    documents.len()
                )));
            }
        }
    }
    Ok(documents)
}

enum HostSource<'a> {
    File(OpenImport<'a>),
    Folder(&'a Path, &'a str),
}

struct OpenImport<'a> {
    name: &'a str,
    source: File,
    bytes: u64,
}

fn open_import(host: &Path) -> Result<OpenImport<'_>> {
    let name = host
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_name(name))
        .context("Choose a file with a valid name for Ubuntu")?;
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(host)
        .context("Open the selected file on Arch")?;
    let metadata = source.metadata()?;
    ensure!(metadata.is_file(), "Choose a regular file on Arch.");
    Ok(OpenImport {
        name,
        source,
        bytes: metadata.len(),
    })
}

fn transfer_import(
    command: &impl Fn(&[&str]) -> Result<Command>,
    OpenImport {
        name,
        source,
        bytes,
    }: OpenImport<'_>,
) -> Result<Document> {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| extension.len() <= NAME_BYTES / 2)
        .map_or_else(String::new, |extension| format!(".{extension}"));
    let stem = name.strip_suffix(&extension).unwrap_or(name);
    // Leave 11 bytes for the space, parentheses and eight-character nonce.
    let stem = &stem[..stem.floor_char_boundary(NAME_BYTES - extension.len() - 11)];
    let mut upload = guest_command(
        command,
        IMPORT,
        &[name, &bytes.to_string(), stem, &extension],
    )?;
    upload.stdin(Stdio::from(source));
    let receipt = capture(upload, "Copy the file into Ubuntu", NAME_BYTES as u64)?;
    let name = String::from_utf8(receipt).context("Ubuntu returned an invalid document name")?;
    ensure!(
        valid_name(&name),
        "Ubuntu returned an invalid document name."
    );
    Ok(Document {
        name,
        kind: DocumentKind::File(bytes),
    })
}

pub(crate) fn check_with(command: &impl Fn(&[&str]) -> Result<Command>, name: &str) -> Result<()> {
    document_size(command, name).map(|_| ())
}

pub(crate) fn check_folder_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    name: &str,
) -> Result<()> {
    ensure!(valid_name(name), "Expected an Ubuntu folder name.");
    let body = r#"test -d "./$2" && test ! -L "./$2""#;
    capture(
        guest_command(command, body, &[name])?,
        "Check the Ubuntu folder",
        0,
    )
    .map(|_| ())
}

pub(crate) fn export_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    name: &str,
    destination: &Path,
) -> Result<()> {
    let expected = document_size(command, name)?;
    let original = destination_metadata(destination)?;
    let folder = destination
        .parent()
        .context("Choose where to save the file on Arch")?;
    let mut staged = NamedTempFile::new_in(folder).context("Prepare the file on Arch")?;
    copy_document(command, name, expected, staged.as_file_mut())?;
    if let Some(original) = original {
        let unchanged = destination_metadata(destination)?
            .is_some_and(|current| same_file(&original, &current));
        ensure!(
            unchanged,
            "The destination changed while the document was being copied. Choose where to save it again."
        );
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(original.mode() & 0o777))?;
        staged.as_file().sync_all()?;
        staged
            .persist(destination)
            .context("Replace the selected file on Arch")?;
    } else {
        staged.as_file().sync_all()?;
        staged
            .persist_noclobber(destination)
            .context("Save a new file on Arch")?;
    }
    Ok(())
}

pub(crate) fn print_copy_with(
    command: &impl Fn(&[&str]) -> Result<Command>,
    name: &str,
    storage: &Path,
) -> Result<NamedTempFile> {
    ensure!(
        pdf_name(name),
        "Choose a PDF from Ubuntu’s Host files folder."
    );
    let expected = document_size(command, name)?;
    ensure!(
        (PDF_HEADER_BYTES..=PRINT_BYTES).contains(&expected),
        "Choose a nonempty PDF up to 128 MiB to print."
    );
    let mut staged = tempfile::Builder::new()
        .prefix("arch-deb-print-")
        .suffix(".pdf")
        .tempfile_in(storage)
        .context("Prepare a private PDF copy on Arch")?;
    copy_document(command, name, expected, staged.as_file_mut())?;
    let mut header = [0; PDF_HEADER_BYTES as usize];
    staged.as_file().read_exact_at(&mut header, 0)?;
    ensure!(
        valid_pdf_header(&header),
        "The selected file does not contain a PDF header."
    );
    Ok(staged)
}

pub(crate) fn valid_pdf_header(header: &[u8]) -> bool {
    matches!(
        header,
        [b'%', b'P', b'D', b'F', b'-', b'1' | b'2', b'.', b'0'..=b'9']
    )
}

fn pdf_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

fn copy_document(
    command: &impl Fn(&[&str]) -> Result<Command>,
    name: &str,
    expected: u64,
    staged: &mut File,
) -> Result<()> {
    let body = format!(
        "{REGULAR_FILE}\nexec /usr/bin/dd if=\"./$2\" iflag=nofollow,nonblock bs=64K status=none"
    );
    let download = guest_command(command, &body, &[name])?;
    collect(download, "Copy the Ubuntu document to Arch", |stdout| {
        let bytes = io::copy(&mut stdout.take(expected.saturating_add(1)), staged)?;
        ensure!(
            bytes == expected,
            "The Ubuntu document changed while it was being copied. Try again."
        );
        Ok(())
    })
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_BYTES
        && !matches!(name, "." | "..")
        && !name.starts_with(TEMP_PREFIX)
        && !name
            .chars()
            .any(|character| character == '/' || character.is_control())
}

fn document_size(command: &impl Fn(&[&str]) -> Result<Command>, name: &str) -> Result<u64> {
    ensure!(valid_name(name), "Expected an Ubuntu document name.");
    let body = format!("{REGULAR_FILE}\nexec /usr/bin/stat --printf=%s -- \"./$2\"");
    let output = capture(
        guest_command(command, &body, &[name])?,
        "Check the Ubuntu document",
        32,
    )?;
    std::str::from_utf8(&output)?
        .parse()
        .context("Read the Ubuntu document size")
}

fn guest_command(
    command: &impl Fn(&[&str]) -> Result<Command>,
    body: &str,
    arguments: &[&str],
) -> Result<Command> {
    let script = format!("{PREPARE}\n{body}");
    let mut args = vec!["/bin/sh", "-c", &script, "arch-deb-documents", DIRECTORY];
    args.extend_from_slice(arguments);
    let mut child = command(&args)?;
    child.stdin(Stdio::null());
    Ok(child)
}

pub(crate) fn capture(command: Command, context: &str, limit: u64) -> Result<Vec<u8>> {
    collect(command, context, |stdout| {
        let mut bytes = Vec::new();
        stdout.take(limit + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= limit,
            "Ubuntu returned too much document metadata."
        );
        Ok(bytes)
    })
}

pub(crate) fn collect<T>(
    mut command: Command,
    context: &str,
    decode: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| context.to_owned())?;
    let mut stdout = child
        .stdout
        .take()
        .context("Read the Ubuntu file transfer")?;
    let mut stderr = child
        .stderr
        .take()
        .context("Read Ubuntu file transfer errors")?;
    thread::scope(|scope| {
        let errors = scope.spawn(move || -> io::Result<_> {
            let mut bytes = Vec::new();
            stderr.by_ref().take(ERROR_BYTES).read_to_end(&mut bytes)?;
            io::copy(&mut stderr, &mut io::sink())?;
            Ok(bytes)
        });
        let output = decode(&mut stdout);
        drop(stdout);
        if output.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().with_context(|| context.to_owned())?;
        let errors = errors
            .join()
            .map_err(|_| anyhow::anyhow!("Ubuntu file error reader stopped"))??;
        if !status.success() && (output.is_ok() || !errors.is_empty()) {
            let message = String::from_utf8_lossy(&errors);
            if message.trim().is_empty() {
                bail!("{context} failed ({status}).");
            }
            bail!("{context} failed: {}", message.trim());
        }
        output.with_context(|| context.to_owned())
    })
}

fn destination_metadata(destination: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "Choose a regular destination file on Arch."
            );
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Check the selected destination on Arch"),
    }
}

fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.len() == right.len()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
        && left.ctime() == right.ctime()
        && left.ctime_nsec() == right.ctime_nsec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn guest_in(directory: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(args[0]);
        command.args(&args[1..4]).arg(directory).args(&args[5..]);
        command
    }

    #[test]
    fn prepares_a_private_output_folder_before_any_transfer() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let guest = scratch.path().join("Host files");
        let command = |args: &[&str]| Ok(guest_in(&guest, args));
        prepare_with(&command)?;
        assert_eq!(fs::metadata(&guest)?.permissions().mode() & 0o777, 0o700);
        let output = guest.join("scan.pdf");
        fs::write(&output, b"saved in Ubuntu")?;
        prepare_with(&command)?;
        assert_eq!(fs::read(&output)?, b"saved in Ubuntu");

        let moved = scratch.path().join("different folder");
        fs::rename(&guest, &moved)?;
        symlink(&moved, &guest)?;
        assert!(prepare_with(&command).is_err());
        assert_eq!(fs::read(moved.join("scan.pdf"))?, b"saved in Ubuntu");
        Ok(())
    }

    #[test]
    fn transfers_binary_files_without_replacing_an_imported_document() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let guest = scratch.path().join("Guest files");
        let host = scratch.path().join("Résumé '24.txt");
        let bytes = (0..255).collect::<Vec<u8>>().repeat(2048);
        fs::write(&host, &bytes)?;
        let command = |args: &[&str]| Ok(guest_in(&guest, args));
        assert!(list_with(&command)?.is_empty());
        let first = import_with(&command, &host)?;
        let second = import_with(&command, &host)?;
        assert_eq!(first.name, "Résumé '24.txt");
        assert_ne!(first.name, second.name);
        assert!(second.name.ends_with(".txt"));
        assert_eq!(first.kind, DocumentKind::File(bytes.len() as u64));
        check_with(&command, &first.name)?;
        let listed = list_with(&command)?;
        assert_eq!(listed.len(), 2);
        assert!(listed.contains(&first) && listed.contains(&second));
        fs::write(&host, "old contents")?;
        fs::set_permissions(&host, fs::Permissions::from_mode(0o640))?;
        export_with(&command, &second.name, &host)?;
        assert_eq!(fs::read(&host)?, bytes);
        assert_eq!(host.metadata()?.permissions().mode() & 0o777, 0o640);
        Ok(())
    }

    #[test]
    fn batch_import_checks_every_source_before_copying() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let folder = scratch.path();
        let guest = folder.join("Guest files");
        let first = folder.join("first.txt");
        let second = folder.join("second.txt");
        fs::write(&first, b"first")?;
        symlink(&first, &second)?;
        let command = |args: &[&str]| Ok(guest_in(&guest, args));
        assert!(import_many_with(&command, &[first.clone(), second], &[false; 2], folder).is_err());
        assert!(!guest.exists());

        let documents = import_many_with(&command, &vec![first; 33], &[false; 33], folder)?;
        assert_eq!(documents.len(), 33);
        assert_eq!(documents[0].name, "first.txt");
        assert_ne!(documents[1].name, documents[0].name);
        for document in documents {
            assert_eq!(fs::read(guest.join(document.name))?, b"first");
        }
        Ok(())
    }

    #[test]
    fn batch_import_reports_copies_already_saved_if_a_later_transfer_fails() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let folder = scratch.path();
        let guest = folder.join("Guest files");
        let first = folder.join("first.txt");
        let second = folder.join("second.txt");
        fs::write(&first, b"first")?;
        fs::write(&second, b"second")?;
        let command = |args: &[&str]| {
            if args.get(5) == Some(&"second.txt") {
                bail!("simulated transfer failure");
            }
            Ok(guest_in(&guest, args))
        };

        let error = import_many_with(&command, &[first, second], &[false; 2], folder).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("contains 1 of the selected copies")
        );
        assert!(format!("{error:#}").contains("simulated transfer failure"));
        assert_eq!(fs::read(guest.join("first.txt"))?, b"first");
        assert!(!guest.join("second.txt").exists());
        Ok(())
    }

    #[test]
    fn keeps_existing_arch_file_when_export_fails() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let guest = scratch.path().join("Guest files");
        let destination = scratch.path().join("output.txt");
        fs::create_dir(&guest)?;
        fs::write(guest.join("document.txt"), "full longer document")?;
        fs::write(&destination, "keep this")?;
        let interrupted = |args: &[&str]| {
            if args[2].contains("exec /usr/bin/dd") {
                let mut shortened = Command::new("/usr/bin/printf");
                shortened.arg("short");
                Ok(shortened)
            } else {
                Ok(guest_in(&guest, args))
            }
        };
        assert!(export_with(&interrupted, "document.txt", &destination).is_err());
        assert_eq!(fs::read(&destination)?, b"keep this");
        Ok(())
    }

    #[test]
    fn stages_only_a_bounded_regular_pdf_in_a_private_temporary_file() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let guest = scratch.path().join("Guest files");
        fs::create_dir(&guest)?;
        let selected = "Résumé '24.PDF";
        let original = guest.join(selected);
        let bytes = b"%PDF-1.7\nPDF fixture for the print copy\n";
        fs::write(&original, bytes)?;
        fs::write(guest.join("spoofed.pdf"), b"not a pdf")?;
        symlink(&original, guest.join("link.pdf"))?;
        File::create(guest.join("oversized.pdf"))?.set_len(PRINT_BYTES + 1)?;
        let command = |args: &[&str]| Ok(guest_in(&guest, args));

        let documents = list_with(&command)?;
        assert!(
            documents
                .iter()
                .any(|file| file.name == selected && file.can_print())
        );
        assert!(
            documents
                .iter()
                .any(|file| file.name == "oversized.pdf" && !file.can_print())
        );
        let snapshot = print_copy_with(&command, selected, scratch.path())?;
        let snapshot_path = snapshot.path().to_owned();
        assert_eq!(fs::read(&snapshot_path)?, bytes);
        assert_eq!(snapshot.as_file().metadata()?.mode() & 0o777, 0o600);
        drop(snapshot);
        assert!(!snapshot_path.exists());
        assert_eq!(fs::read(&original)?, bytes);
        for invalid in ["spoofed.pdf", "link.pdf", "oversized.pdf", "../outside.pdf"] {
            assert!(
                print_copy_with(&command, invalid, scratch.path()).is_err(),
                "accepted {invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn document_transfers_reject_path_traversal_and_symbolic_links() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let guest = scratch.path().join("Guest files");
        let outside = scratch.path().join("outside.txt");
        fs::create_dir(&guest)?;
        fs::write(&outside, b"outside")?;
        fs::write(guest.join("regular.txt"), b"allowed")?;
        symlink(&outside, guest.join("guest-link.txt"))?;
        symlink(&outside, scratch.path().join("host-link.txt"))?;
        let command = |args: &[&str]| Ok(guest_in(&guest, args));
        assert_eq!(list_with(&command)?.len(), 1);
        assert!(guest_path("../outside.txt").is_err());
        assert!(check_with(&command, "guest-link.txt").is_err());
        assert!(import_with(&command, &scratch.path().join("host-link.txt")).is_err());
        assert!(
            export_with(
                &command,
                "regular.txt",
                &scratch.path().join("host-link.txt")
            )
            .is_err()
        );
        assert_eq!(fs::read(&outside)?, b"outside");
        Ok(())
    }
}
