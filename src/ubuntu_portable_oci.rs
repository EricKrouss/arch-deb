use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Architecture, valid_id};

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const BLOB_PREFIX: &str = "blobs/sha256/";
const JSON_LIMIT: u64 = 8 * 1024 * 1024;
const ENTRY_LIMIT: usize = 8192;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Index {
    schema_version: u32,
    manifests: Vec<Descriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u32,
    config: Descriptor,
    layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default)]
    urls: Vec<String>,
    data: Option<String>,
}

#[derive(Deserialize)]
struct Layout {
    #[serde(rename = "imageLayoutVersion")]
    version: String,
}

#[derive(Deserialize)]
struct ImageConfig {
    architecture: String,
    os: String,
}

struct Member {
    offset: u64,
    size: u64,
}

fn read_json<T: serde::de::DeserializeOwned>(
    archive: &mut File,
    member: &Member,
    digest: Option<&str>,
) -> Result<T> {
    ensure!(
        (1..=JSON_LIMIT).contains(&member.size),
        "Invalid size for Ubuntu backup image metadata."
    );
    archive.seek(SeekFrom::Start(member.offset))?;
    let mut data = vec![0; member.size as usize];
    archive.read_exact(&mut data)?;
    if let Some(digest) = digest {
        ensure!(
            format!("sha256:{:x}", Sha256::digest(&data)) == digest,
            "Ubuntu backup image metadata does not match its checksum."
        );
    }
    serde_json::from_slice(&data).context("Read Ubuntu backup image metadata")
}

fn blob<'a>(entries: &'a BTreeMap<String, Member>, descriptor: &Descriptor) -> Result<&'a Member> {
    let digest = descriptor
        .digest
        .strip_prefix("sha256:")
        .filter(|digest| valid_id(digest))
        .context("The Ubuntu backup image has an invalid blob checksum.")?;
    ensure!(
        descriptor.urls.is_empty() && descriptor.data.is_none(),
        "Ubuntu backup image blobs must be contained in the backup."
    );
    let member = entries
        .get(&format!("{BLOB_PREFIX}{digest}"))
        .context("The Ubuntu backup image is missing a blob.")?;
    ensure!(
        descriptor.size == member.size,
        "An Ubuntu backup image blob has an unexpected size."
    );
    Ok(member)
}

// A backup may import exactly one unnamed image. In particular its OCI index
// cannot instruct Podman to replace an unrelated local image tag.
pub(super) fn image_id(path: &Path, architecture: Architecture) -> Result<String> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut entries = BTreeMap::new();
    {
        let mut archive = tar::Archive::new(&mut file);
        for (count, entry) in archive.entries_with_seek()?.raw(true).enumerate() {
            ensure!(
                count < ENTRY_LIMIT,
                "Too many entries in the Ubuntu backup image."
            );
            let entry = entry.context("Read the Ubuntu backup image archive")?;
            let name = std::str::from_utf8(&entry.path_bytes())?.to_owned();
            let name = name.strip_prefix("./").unwrap_or(&name);
            let kind = entry.header().entry_type();
            if matches!(name, "blobs" | "blobs/" | "blobs/sha256" | "blobs/sha256/")
                && kind.is_dir()
            {
                continue;
            }
            ensure!(
                kind == tar::EntryType::Regular
                    && (matches!(name, "index.json" | "oci-layout")
                        || name.strip_prefix(BLOB_PREFIX).is_some_and(valid_id)),
                "Unexpected file in the Ubuntu backup image."
            );
            let member = Member {
                offset: entry.raw_file_position(),
                size: entry.size(),
            };
            ensure!(
                member
                    .offset
                    .checked_add(member.size)
                    .is_some_and(|end| end <= length)
                    && entries.insert(name.to_owned(), member).is_none(),
                "Invalid or repeated file in the Ubuntu backup image."
            );
        }
    }
    let Some(layout) = entries.get("oci-layout") else {
        bail!("The Ubuntu backup is missing its OCI image layout.");
    };
    let layout: Layout = read_json(&mut file, layout, None)?;
    ensure!(
        layout.version == "1.0.0",
        "Unsupported Ubuntu backup image layout."
    );
    let index: Index = read_json(
        &mut file,
        entries
            .get("index.json")
            .context("The Ubuntu backup image is missing its index.")?,
        None,
    )?;
    let [manifest] = index.manifests.as_slice() else {
        bail!("An Ubuntu backup must contain exactly one image.");
    };
    ensure!(
        index.schema_version == 2
            && manifest.media_type == MANIFEST
            && manifest.annotations.is_empty(),
        "The Ubuntu backup must contain a single unnamed OCI image."
    );
    let manifest: Manifest =
        read_json(&mut file, blob(&entries, manifest)?, Some(&manifest.digest))?;
    ensure!(
        manifest.schema_version == 2 && manifest.config.media_type == CONFIG,
        "The Ubuntu backup has an unsupported image manifest."
    );
    let config: ImageConfig = read_json(
        &mut file,
        blob(&entries, &manifest.config)?,
        Some(&manifest.config.digest),
    )?;
    ensure!(
        config.os == "linux" && config.architecture == architecture.as_str(),
        "The Ubuntu backup image targets a different system architecture."
    );
    for layer in &manifest.layers {
        blob(&entries, layer)?;
    }
    Ok(manifest.config.digest)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn make_image(path: &Path, tagged: bool, extra: bool) -> Result<String> {
        let config = br#"{"architecture":"amd64","os":"linux"}"#;
        let config_checksum = format!("{:x}", Sha256::digest(config));
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "config": {
                "mediaType": CONFIG,
                "digest": format!("sha256:{config_checksum}"),
                "size": config.len(),
            },
            "layers": [],
        }))?;
        let manifest_checksum = format!("{:x}", Sha256::digest(&manifest));
        let mut descriptor = json!({
            "mediaType": MANIFEST,
            "digest": format!("sha256:{manifest_checksum}"),
            "size": manifest.len(),
        });
        if tagged {
            descriptor["annotations"] =
                json!({"org.opencontainers.image.ref.name": "example:latest"});
        }
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [descriptor]}))?;
        let mut archive = tar::Builder::new(File::create(path)?);
        let mut append = |name: &str, data: &[u8]| -> Result<()> {
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(data.len() as u64);
            archive.append_data(&mut header, name, data)?;
            Ok(())
        };
        append("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
        append("index.json", &index)?;
        append(&format!("{BLOB_PREFIX}{config_checksum}"), config)?;
        append(&format!("{BLOB_PREFIX}{manifest_checksum}"), &manifest)?;
        if extra {
            append("manifest.json", b"[]")?;
        }
        archive.finish()?;
        Ok(format!("sha256:{config_checksum}"))
    }

    #[test]
    fn accepts_one_untagged_image_for_the_reviewed_architecture() -> Result<()> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("image.oci");
        let expected = make_image(&path, false, false)?;
        assert_eq!(image_id(&path, Architecture::Amd64)?, expected);
        assert!(image_id(&path, Architecture::Arm64).is_err());
        Ok(())
    }

    #[test]
    fn rejects_local_registry_tags_and_non_oci_entries() -> Result<()> {
        let work = tempfile::tempdir()?;
        let path = work.path().join("image.oci");
        make_image(&path, true, false)?;
        assert!(image_id(&path, Architecture::Amd64).is_err());
        make_image(&path, false, true)?;
        assert!(image_id(&path, Architecture::Amd64).is_err());
        Ok(())
    }
}
