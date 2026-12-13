use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::desktop_install::publish;

const DIRECTORY: &str = "arch-deb/ubuntu-launcher-icons";
pub(crate) const MAX_ICON_BYTES: usize = 256 * 1024;
const MAX_DIMENSION: u32 = 512;
const DECODER_MEMORY: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct LauncherIcon {
    digest: String,
    // Cached service inventories carry the reference, not another copy of the PNG.
    #[serde(skip)]
    png: Arc<[u8]>,
}

impl LauncherIcon {
    pub(crate) fn from_png(input: &[u8]) -> Result<Self> {
        ensure!(
            input.len() <= MAX_ICON_BYTES,
            "Ubuntu’s launcher icon is too large."
        );
        let mut decoder = png::Decoder::new(Cursor::new(input));
        decoder.set_limits(png::Limits {
            bytes: DECODER_MEMORY,
        });
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder
            .read_info()
            .context("Read the Ubuntu launcher PNG")?;
        let size = reader.info().size();
        ensure!(
            size.0 <= MAX_DIMENSION && size.1 <= MAX_DIMENSION,
            "Ubuntu’s launcher icon is too large."
        );
        let mut pixels = vec![
            0;
            reader
                .output_buffer_size()
                .context("Invalid Ubuntu launcher PNG size")?
        ];
        let frame = reader.next_frame(&mut pixels)?;

        // Encode only the decoded pixels so the desktop never opens the guest's original file.
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, frame.width, frame.height);
        encoder.set_color(frame.color_type);
        encoder.set_depth(frame.bit_depth);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&pixels[..frame.buffer_size()])?;
        writer.finish()?;
        ensure!(
            png.len() <= MAX_ICON_BYTES,
            "The exported launcher icon is too large."
        );
        Ok(Self {
            digest: format!("{:x}", Sha256::digest(&png)),
            png: png.into(),
        })
    }

    pub(crate) fn from_svg(input: &[u8]) -> Result<Self> {
        ensure!(
            input.len() <= MAX_ICON_BYTES,
            "Ubuntu’s launcher icon is too large."
        );
        // Reading stdin leaves librsvg without a base file for external references.
        let mut renderer = Command::new("/usr/bin/timeout")
            .args([
                "--kill-after=1s",
                "4s",
                "/usr/bin/prlimit",
                "--as=536870912",
                "--cpu=2:3",
                "--",
                "/usr/bin/rsvg-convert",
                "--format=png",
                "--width=192",
                "--height=192",
                "--keep-aspect-ratio",
            ])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Start the Arch launcher icon renderer")?;
        let mut source = renderer.stdin.take().context("Send the Ubuntu SVG")?;
        let pixels = renderer
            .stdout
            .take()
            .context("Read the rendered Ubuntu SVG")?;
        let png = std::thread::scope(|scope| -> Result<Vec<u8>> {
            let send = scope.spawn(move || source.write_all(input));
            let mut png = Vec::new();
            let received = pixels.take(MAX_ICON_BYTES as u64 + 1).read_to_end(&mut png);
            let status = renderer.wait()?;
            ensure!(
                status.success(),
                "Arch could not rasterize the Ubuntu launcher SVG."
            );
            send.join()
                .map_err(|_| anyhow::anyhow!("The launcher icon writer stopped"))??;
            received?;
            Ok(png)
        })?;
        Self::from_png(&png)
    }

    pub(crate) fn publish(&self, data: &Path) -> Result<Option<PathBuf>> {
        if !valid_digest(&self.digest) {
            return Ok(None);
        }
        let directory = data.join(DIRECTORY);
        if !self.png.is_empty() {
            match fs::create_dir(&directory) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
                Err(error) => {
                    return Err(error).context("Create the Ubuntu launcher icons directory");
                }
            }
        }
        if !is_directory(&directory)? {
            return Ok(None);
        }
        let path = directory.join(format!("{}.png", self.digest));
        if let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            && let Ok(metadata) = file.metadata()
            && metadata.is_file()
            && metadata.len() <= MAX_ICON_BYTES as u64
        {
            let mut bytes = Vec::new();
            file.take(MAX_ICON_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if self.digest == format!("{:x}", Sha256::digest(bytes)) {
                return Ok(Some(path));
            }
        }
        if self.png.is_empty() {
            return Ok(None);
        }
        publish(&path, 0o644, |file| file.write_all(&self.png))?;
        Ok(Some(path))
    }
}

fn is_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn prune(data: &Path, active: &BTreeSet<PathBuf>) -> Result<()> {
    let directory = data.join(DIRECTORY);
    if !is_directory(&directory)? {
        return Ok(());
    }
    for file in fs::read_dir(&directory)? {
        let file = file?;
        if file
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".png"))
            .is_some_and(valid_digest)
            && file.file_type()?.is_file()
            && !active.contains(&file.path())
        {
            fs::remove_file(file.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(width: u32) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.add_text_chunk("Title".into(), "Guest PNG metadata".into())?;
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&[10, 20, 30, 255].repeat(width as usize))?;
        writer.finish()?;
        Ok(bytes)
    }

    #[test]
    fn exports_only_bounded_decoded_png_pixels() -> Result<()> {
        let raw = sample(1)?;
        let icon = LauncherIcon::from_png(&raw)?;
        assert_ne!(icon.png.as_ref(), raw);
        let mut reader = png::Decoder::new(Cursor::new(&icon.png)).read_info()?;
        let mut pixels = [0; 4];
        reader.next_frame(&mut pixels)?;
        assert_eq!(pixels, [10, 20, 30, 255]);
        assert!(reader.info().uncompressed_latin1_text.is_empty());
        assert!(LauncherIcon::from_png(&sample(MAX_DIMENSION + 1)?).is_err());
        assert!(LauncherIcon::from_png(b"<svg/>").is_err());
        assert!(LauncherIcon::from_png(&raw[..raw.len() / 2]).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the Arch desktop’s rsvg-convert, timeout, and prlimit tools"]
    fn rasterizes_svg_without_resolving_a_local_image() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let reference = workspace.path().join("referenced.png");
        fs::write(&reference, sample(1)?)?;
        let escaped_uri = gtk::gio::File::for_path(reference);
        use gtk::gio::prelude::FileExt;
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="4" height="2">
             <rect width="2" height="2" fill="red"/>
             <image x="2" width="2" height="2" xlink:href="{}"/>
             </svg>"#,
            escaped_uri.uri(),
        );
        let icon = LauncherIcon::from_svg(svg.as_bytes())?;
        let mut reader = png::Decoder::new(Cursor::new(&icon.png)).read_info()?;
        assert_eq!(reader.info().size(), (192, 96));
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let output = reader.next_frame(&mut pixels)?;
        assert_eq!(output.color_type, png::ColorType::Rgba);
        assert_eq!(&pixels[..4], [255, 0, 0, 255]);
        assert_eq!(&pixels[4 * 150..4 * 151], [0, 0, 0, 0]);
        assert!(LauncherIcon::from_svg(b"invalid SVG").is_err());
        Ok(())
    }
}
