use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use bzip2::read::MultiBzDecoder;
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};
use xz2::read::XzDecoder;
use xz2::stream::{CONCATENATED, Stream};

const MAX_CONTROL_MEMBER: u64 = 16 * 1024 * 1024;
const MAX_CONTROL_TAR: u64 = 32 * 1024 * 1024;
const MAX_CONTROL_FILE: u64 = 1024 * 1024;
const XZ_CONTROL_MEMORY_LIMIT: u64 = 128 * 1024 * 1024;
// Chrome and Brave use a 256 MiB LZMA2 dictionary for their data member.
const XZ_DATA_MEMORY_LIMIT: u64 = 272 * 1024 * 1024;

pub(crate) struct Deb {
    pub name: String,
    pub version: String,
    pub architecture: String,
    pub fields: BTreeMap<String, String>,
    pub maintainer_files: BTreeMap<String, String>,
    pub data: Box<dyn Read>,
}

struct Member {
    name: String,
    start: u64,
    size: u64,
}

pub(crate) fn read(path: &Path) -> Result<Deb> {
    ensure!(
        path.is_file(),
        "expected a regular .deb file at {}",
        path.display()
    );
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    read_file(file).with_context(|| format!("read Debian package {}", path.display()))
}

pub(crate) fn read_file(file: File) -> Result<Deb> {
    parse_file(file, true)
}

#[cfg(feature = "desktop")]
pub(crate) fn inspect_file(file: File) -> Result<Deb> {
    parse_file(file, false)
}

fn parse_file(mut file: File, read_payload: bool) -> Result<Deb> {
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular .deb file");
    file.rewind()?;

    let mut magic = [0; 8];
    file.read_exact(&mut magic).context("read the ar magic")?;
    ensure!(&magic == b"!<arch>\n", "invalid .deb ar magic");

    let archive_size = metadata.len();
    let version_member = read_member(&mut file, archive_size).context("locate debian-binary")?;
    ensure!(
        version_member.name == "debian-binary",
        "first ar member must be debian-binary"
    );
    let after_version = file.stream_position()?;
    read_format_version(&mut file, &version_member)?;
    file.seek(SeekFrom::Start(after_version))?;
    let control = required_member(&mut file, archive_size, "control")?;
    let data = required_member(&mut file, archive_size, "data")?;

    ensure!(
        control.size <= MAX_CONTROL_MEMBER,
        "control archive exceeds 16 MiB"
    );
    file.seek(SeekFrom::Start(control.start))?;
    let reader = decompress((&mut file).take(control.size), &control.name, "control.tar")?;
    let (fields, maintainer_files) = read_control(reader).context("read Debian control archive")?;

    let name = required_field(&fields, "package")?;
    ensure!(
        name.len() >= 2
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"+.-".contains(&c)),
        "invalid Debian Package name"
    );
    let version = required_field(&fields, "version")?;
    validate_version(&version)?;
    let architecture = required_field(&fields, "architecture")?;
    ensure!(
        architecture.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        }),
        "invalid Debian Architecture"
    );

    // The deb format permits additional ar members after data.tar.
    let data = if read_payload {
        file.seek(SeekFrom::Start(data.start))?;
        decompress(file.take(data.size), &data.name, "data.tar")?
    } else {
        Box::new(io::empty())
    };
    Ok(Deb {
        name,
        version,
        architecture,
        fields,
        maintainer_files,
        data,
    })
}

fn read_member(file: &mut File, archive_size: u64) -> Result<Member> {
    let mut header = [0; 60];
    file.read_exact(&mut header)
        .context("read ar member header")?;
    ensure!(
        &header[58..] == b"`\n",
        "invalid ar member header terminator"
    );

    let name = std::str::from_utf8(&header[..16])?.trim_end_matches(' ');
    let name = name.strip_suffix('/').unwrap_or(name);
    ensure!(
        !name.is_empty() && name.bytes().all(|c| c.is_ascii_graphic() && c != b'/'),
        "unsupported ar member name"
    );
    let size = std::str::from_utf8(&header[48..58])?.trim_matches(' ');
    ensure!(
        !size.is_empty() && size.bytes().all(|c| c.is_ascii_digit()),
        "invalid ar member size"
    );
    let size = size.parse::<u64>()?;
    let start = file.stream_position()?;
    let padding = size % 2;
    let next = start
        .checked_add(size + padding)
        .context("ar member length overflow")?;
    ensure!(next <= archive_size, "truncated ar member {name}");

    file.seek(SeekFrom::Start(next - padding))?;
    if padding != 0 {
        let mut byte = [0];
        file.read_exact(&mut byte)?;
        ensure!(byte[0] == b'\n', "invalid ar padding after {name}");
    }
    Ok(Member {
        name: name.to_owned(),
        start,
        size,
    })
}

fn required_member(file: &mut File, archive_size: u64, kind: &str) -> Result<Member> {
    let stem = format!("{kind}.tar");
    loop {
        let member = read_member(file, archive_size).with_context(|| format!("locate {stem}"))?;
        if member.name == stem
            || member
                .name
                .strip_prefix(&stem)
                .is_some_and(|suffix| suffix.starts_with('.'))
        {
            return Ok(member);
        }
        ensure!(
            member.name.starts_with('_'),
            "expected {stem}, found {}",
            member.name
        );
    }
}

fn read_format_version(file: &mut File, member: &Member) -> Result<()> {
    ensure!(
        member.size <= 1024,
        "debian-binary version member is too large"
    );
    file.seek(SeekFrom::Start(member.start))?;
    let mut bytes = vec![0; member.size as usize];
    file.read_exact(&mut bytes)?;
    let text = std::str::from_utf8(&bytes).context("invalid debian-binary text")?;
    let (version, _) = text
        .split_once('\n')
        .context("missing debian-binary version line")?;
    ensure!(
        version
            .strip_prefix("2.")
            .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|c| c.is_ascii_digit())),
        "unsupported .deb format version {version:?}"
    );
    Ok(())
}

fn decompress<'a>(reader: impl Read + 'a, name: &str, stem: &str) -> Result<Box<dyn Read + 'a>> {
    let reader: Box<dyn Read> = match name.strip_prefix(stem) {
        Some("") => Box::new(reader),
        Some(".gz") => Box::new(MultiGzDecoder::new(reader)),
        Some(".xz") => {
            let memory_limit = if stem == "data.tar" {
                XZ_DATA_MEMORY_LIMIT
            } else {
                XZ_CONTROL_MEMORY_LIMIT
            };
            let stream = Stream::new_stream_decoder(memory_limit, CONCATENATED)?;
            Box::new(XzDecoder::new_stream(reader, stream))
        }
        Some(".zst") => Box::new(zstd::Decoder::new(reader)?),
        Some(".bz2") if stem == "data.tar" => Box::new(MultiBzDecoder::new(reader)),
        Some(".lzma") if stem == "data.tar" => {
            let stream = Stream::new_lzma_decoder(XZ_DATA_MEMORY_LIMIT)?;
            Box::new(XzDecoder::new_stream(reader, stream))
        }
        _ => bail!("unsupported .deb compression for {name}"),
    };
    Ok(reader)
}

mod zstd {
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::io::{self, BufRead, BufReader, Read};
    use std::ptr::NonNull;

    // ZSTD_d_windowLogMax caps the streaming history buffer at 128 MiB.
    const WINDOW_LOG_MAX: c_int = 100;
    const WINDOW_LOG_128_MIB: c_int = 27;

    #[repr(C)]
    struct Input {
        src: *const c_void,
        size: usize,
        pos: usize,
    }

    #[repr(C)]
    struct Output {
        dst: *mut c_void,
        size: usize,
        pos: usize,
    }

    #[link(name = "zstd")]
    unsafe extern "C" {
        fn ZSTD_createDStream() -> *mut c_void;
        fn ZSTD_freeDStream(stream: *mut c_void) -> usize;
        fn ZSTD_initDStream(stream: *mut c_void) -> usize;
        fn ZSTD_DCtx_setParameter(stream: *mut c_void, param: c_int, value: c_int) -> usize;
        fn ZSTD_decompressStream(
            stream: *mut c_void,
            output: *mut Output,
            input: *mut Input,
        ) -> usize;
        fn ZSTD_isError(result: usize) -> c_uint;
        fn ZSTD_getErrorName(result: usize) -> *const c_char;
    }

    pub(super) struct Decoder<R> {
        reader: BufReader<R>,
        stream: NonNull<c_void>,
        frame_finished: bool,
        failed: bool,
    }

    impl<R: Read> Decoder<R> {
        pub(super) fn new(reader: R) -> io::Result<Self> {
            // The returned stream is uniquely owned by this decoder.
            let stream = NonNull::new(unsafe { ZSTD_createDStream() })
                .ok_or_else(|| io::Error::other("could not allocate a zstd decoder"))?;
            let decoder = Self {
                reader: BufReader::new(reader),
                stream,
                frame_finished: false,
                failed: false,
            };
            // Both calls operate on the live decoder stream before it is used for input.
            check(unsafe { ZSTD_initDStream(stream.as_ptr()) })?;
            check(unsafe {
                ZSTD_DCtx_setParameter(stream.as_ptr(), WINDOW_LOG_MAX, WINDOW_LOG_128_MIB)
            })?;
            Ok(decoder)
        }
    }

    impl<R: Read> Read for Decoder<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if buffer.is_empty() {
                return Ok(0);
            }
            if self.failed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "zstd decoder previously failed",
                ));
            }

            loop {
                let bytes = self.reader.fill_buf()?;
                if bytes.is_empty() && self.frame_finished {
                    return Ok(0);
                }
                let at_eof = bytes.is_empty();
                let mut input = Input {
                    src: bytes.as_ptr().cast(),
                    size: bytes.len(),
                    pos: 0,
                };
                let mut output = Output {
                    dst: buffer.as_mut_ptr().cast(),
                    size: buffer.len(),
                    pos: 0,
                };
                // Both buffers remain valid for the call, and libzstd bounds access by size.
                let result =
                    unsafe { ZSTD_decompressStream(self.stream.as_ptr(), &mut output, &mut input) };
                if let Err(error) = check(result) {
                    self.failed = true;
                    return Err(error);
                }

                self.reader.consume(input.pos);
                self.frame_finished = result == 0;
                if output.pos > 0 {
                    return Ok(output.pos);
                }
                if at_eof && !self.frame_finished {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated zstd frame",
                    ));
                }
            }
        }
    }

    impl<R> Drop for Decoder<R> {
        fn drop(&mut self) {
            // This decoder owns the stream, including after a decoding error.
            unsafe { ZSTD_freeDStream(self.stream.as_ptr()) };
        }
    }

    fn check(result: usize) -> io::Result<()> {
        // libzstd reports errors through its unsigned return code and static error text.
        if unsafe { ZSTD_isError(result) } == 0 {
            return Ok(());
        }
        let description = unsafe { CStr::from_ptr(ZSTD_getErrorName(result)) };
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("zstd decoding failed: {}", description.to_string_lossy()),
        ))
    }
}

type ControlFields = BTreeMap<String, String>;

fn read_control(reader: impl Read) -> Result<(ControlFields, BTreeMap<String, String>)> {
    let mut archive = tar::Archive::new(reader.take(MAX_CONTROL_TAR + 1));
    let mut control = None;
    let mut maintainer_files = BTreeMap::new();
    let mut names = BTreeSet::new();
    let mut root_seen = false;

    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let path = entry.path_bytes();
        let path = std::str::from_utf8(&path).context("control path is not UTF-8")?;
        let name = path.strip_prefix("./").unwrap_or(path);
        if matches!(path, "." | "./") && entry.header().entry_type().is_dir() {
            ensure!(!root_seen, "duplicate control archive root directory");
            ensure!(
                entry.size() == 0,
                "control archive root directory contains data"
            );
            root_seen = true;
            continue;
        }
        ensure!(
            !name.is_empty()
                && name.len() <= 255
                && !matches!(name, "." | "..")
                && name.bytes().all(|c| c.is_ascii_graphic() && c != b'/'),
            "unsupported control archive path {path:?}"
        );
        ensure!(
            entry.header().entry_type().is_file(),
            "control member {name} is not a regular file"
        );
        ensure!(
            names.insert(name.to_owned()),
            "duplicate control member {name}"
        );
        if name == "control" {
            ensure!(
                entry.size() <= MAX_CONTROL_FILE,
                "control file exceeds 1 MiB"
            );
            let mut text = String::new();
            entry
                .read_to_string(&mut text)
                .context("read UTF-8 control file")?;
            control = Some(parse_control(&text)?);
        } else if name != "md5sums" {
            let name = name.to_owned();
            ensure!(
                entry.size() <= MAX_CONTROL_FILE,
                "control member {name} exceeds 1 MiB"
            );
            let mut hash = Sha256::new();
            let size = entry.size();
            ensure!(
                io::copy(&mut entry, &mut hash)? == size,
                "truncated control member {name}"
            );
            maintainer_files.insert(name, format!("{:x}", hash.finalize()));
        }
    }

    check_tar_end(archive.into_inner(), "control")?;
    let fields = control.context("control archive has no control file")?;
    Ok((fields, maintainer_files))
}

pub(crate) fn check_tar_end(mut reader: io::Take<impl Read>, kind: &str) -> Result<()> {
    // The tar reader has consumed the first zero block. Require the second
    // block and drain any remaining padding through the compressor's EOF.
    let mut padding = 0;
    let mut buffer = [0; 8192];
    loop {
        let size = reader.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        ensure!(
            buffer[..size].iter().all(|byte| *byte == 0),
            "nonzero data after the {kind} tar"
        );
        padding += size;
    }
    ensure!(
        reader.limit() > 0,
        "{kind} tar exceeds the decompressed size limit"
    );
    ensure!(
        padding >= 512 && padding % 512 == 0,
        "invalid {kind} tar end marker"
    );
    Ok(())
}

fn parse_control(text: &str) -> Result<BTreeMap<String, String>> {
    let mut fields = BTreeMap::<String, String>::new();
    let mut current_field = None::<String>;
    let mut stanza_ended = false;

    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        ensure!(
            !line.chars().any(|c| c.is_control() && c != '\t'),
            "control character on control line {number}"
        );
        if line.trim_matches([' ', '\t']).is_empty() {
            stanza_ended = !fields.is_empty();
            continue;
        }
        ensure!(
            !stanza_ended,
            "binary control file contains more than one stanza"
        );
        if line.starts_with([' ', '\t']) {
            let value = current_field
                .as_ref()
                .and_then(|key| fields.get_mut(key))
                .with_context(|| format!("control line {number} has no field to continue"))?;
            value.push('\n');
            value.push_str(line);
            continue;
        }

        let (name, value) = line
            .split_once(':')
            .with_context(|| format!("missing field separator on control line {number}"))?;
        ensure!(
            !name.is_empty()
                && !name.starts_with(['#', '-'])
                && name.bytes().all(|c| c.is_ascii_graphic()),
            "invalid field name on control line {number}"
        );
        let name = name.to_ascii_lowercase();
        ensure!(
            !fields.contains_key(&name),
            "duplicate control field {name}"
        );
        fields.insert(name.clone(), value.trim_matches([' ', '\t']).to_owned());
        current_field = Some(name);
    }
    Ok(fields)
}

fn required_field(fields: &BTreeMap<String, String>, name: &str) -> Result<String> {
    let value = fields
        .get(name)
        .with_context(|| format!("missing required control field {name}"))?;
    ensure!(
        !value.is_empty() && !value.contains('\n'),
        "control field {name} must be a nonempty single line"
    );
    Ok(value.clone())
}

pub(crate) fn validate_version(version: &str) -> Result<()> {
    let version_body = if let Some((epoch, body)) = version.split_once(':') {
        ensure!(
            !epoch.is_empty() && epoch.bytes().all(|c| c.is_ascii_digit()),
            "invalid Debian Version epoch"
        );
        body
    } else {
        version
    };
    let upstream = if let Some((upstream, revision)) = version_body.rsplit_once('-') {
        ensure!(
            !revision.is_empty()
                && revision
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".+~".contains(&c)),
            "invalid Debian Version revision"
        );
        upstream
    } else {
        version_body
    };
    ensure!(
        upstream.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && upstream
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".+-:~".contains(&c)),
        "invalid Debian upstream Version"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use bzip2::{Compression, write::BzEncoder};
    use xz2::{stream::LzmaOptions, write::XzEncoder};

    use super::*;

    #[test]
    fn accepts_bzip2_and_lzma_for_data_members_only() -> Result<()> {
        let original = b"Debian payload\n";
        let mut bzip2 = BzEncoder::new(Vec::new(), Compression::default());
        bzip2.write_all(original)?;
        let mut lzma = XzEncoder::new_stream(
            Vec::new(),
            Stream::new_lzma_encoder(&LzmaOptions::new_preset(1)?)?,
        );
        lzma.write_all(original)?;

        for (extension, compressed) in [("bz2", bzip2.finish()?), ("lzma", lzma.finish()?)] {
            let mut payload = Vec::new();
            decompress(
                compressed.as_slice(),
                &format!("data.tar.{extension}"),
                "data.tar",
            )?
            .read_to_end(&mut payload)?;
            assert_eq!(payload, original);
            assert!(
                decompress(
                    compressed.as_slice(),
                    &format!("control.tar.{extension}"),
                    "control.tar",
                )
                .is_err()
            );
        }
        Ok(())
    }
}
