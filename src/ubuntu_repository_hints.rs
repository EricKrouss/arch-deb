use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use tar::Archive;

use crate::publisher_feed::{MAX_BUNDLED_KEY_BYTES, safe_segment, validate_https};
use crate::ubuntu_release::Architecture;
use crate::vscode_feed::parse_fields;

const MAX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MEMBERS: usize = 32_768;
const MAX_SOURCES: usize = 32;
const MAX_SOURCE_BYTES: u64 = MAX_BUNDLED_KEY_BYTES as u64 + 16 * 1024;
const MAX_KEYRINGS: usize = 32;
const MAX_LONG_PATH: u64 = 512;
const SOURCE_DIRECTORY: &str = "etc/apt/sources.list.d/";
const KEYRING_DIRECTORIES: [&str; 2] = ["usr/share/keyrings/", "etc/apt/keyrings/"];
const ARMOR_BEGIN: &str = "-----BEGIN PGP PUBLIC KEY BLOCK-----";
const ARMOR_END: &str = "-----END PGP PUBLIC KEY BLOCK-----";

/// Unverified fields and optional key bytes to prefill a repository dialog.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RepositoryHint {
    pub(crate) repository: String,
    pub(crate) suite: String,
    pub(crate) component: String,
    pub(crate) key_url: Option<String>,
    pub(crate) fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bundled_key: Option<Vec<u8>>,
}

#[derive(Eq, PartialEq)]
enum BundledKey {
    File(String),
    Inline(Vec<u8>),
}

struct Definition {
    hint: RepositoryHint,
    key: Option<BundledKey>,
}

pub(crate) fn from_archive(file: File, native: Architecture) -> Result<Option<RepositoryHint>> {
    let package = crate::deb::read_file(file)?;
    let architecture = if package.architecture == "all" {
        native.as_str()
    } else {
        &package.architecture
    };
    scan_payload(package.data, architecture)
}

fn scan_payload(payload: impl Read, architecture: &str) -> Result<Option<RepositoryHint>> {
    let mut archive = Archive::new(payload.take(MAX_SCAN_BYTES));
    let mut files = BTreeSet::new();
    let mut keyrings = BTreeMap::new();
    let mut keys_unambiguous = true;
    let mut long_path = None;
    let mut definition = None;

    // Raw entries keep the memory used for GNU extension records under our control.
    // A capped or partly understood scan may yield a manual hint. Bundled keys need
    // a complete scan, since a later member could replace a candidate or its path.
    for (index, entry) in archive.entries()?.raw(true).enumerate() {
        if index == MAX_MEMBERS {
            keys_unambiguous = false;
            break;
        }
        let mut entry = entry?;
        if entry.raw_file_position().saturating_add(entry.size()) > MAX_SCAN_BYTES {
            keys_unambiguous = false;
            break;
        }
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() {
            if long_path.is_some() || entry.size() > MAX_LONG_PATH {
                keys_unambiguous = false;
                break;
            }
            let mut path = read_member(&mut entry)?;
            if path.pop() != Some(0) || path.contains(&0) {
                keys_unambiguous = false;
                break;
            }
            long_path = Some(path);
            continue;
        }
        if kind.is_gnu_longlink() {
            keys_unambiguous = false;
            continue;
        }
        if kind.is_pax_local_extensions() || kind.is_pax_global_extensions() {
            // Raw paths and sizes after PAX overrides might differ from what dpkg sees.
            keys_unambiguous = false;
            break;
        }

        let path = long_path
            .take()
            .unwrap_or_else(|| entry.path_bytes().into_owned());
        let path = path.as_slice();
        match canonical_path(path, kind.is_dir()) {
            Some(path) if keys_unambiguous => {
                if !kind.is_dir() && key_or_source_parent(path) {
                    keys_unambiguous = false;
                } else if let Some(name) = keyring_path(path) {
                    if let Some(previous) = keyrings.get_mut(name) {
                        *previous = None;
                    } else if keyrings.len() == MAX_KEYRINGS {
                        keys_unambiguous = false;
                    } else {
                        let key = if kind.is_file()
                            && (1..=MAX_BUNDLED_KEY_BYTES as u64).contains(&entry.size())
                        {
                            read_member(&mut entry)
                                .map(|bytes| valid_keyring(name, &bytes).then_some(bytes))?
                        } else {
                            None
                        };
                        keyrings.insert(name.to_owned(), key);
                    }
                }
            }
            None => keys_unambiguous = false,
            Some(_) => {}
        }
        let Some(name) = source_filename(path) else {
            continue;
        };
        if files.len() >= MAX_SOURCES || !files.insert(name.to_owned()) {
            return Ok(None);
        }
        if !kind.is_file() || entry.size() > MAX_SOURCE_BYTES {
            keys_unambiguous = false;
            continue;
        }
        let deb822 = name.ends_with(".sources");
        let bytes = read_member(&mut entry)?;
        let Ok(contents) = std::str::from_utf8(&bytes) else {
            keys_unambiguous = false;
            continue;
        };
        if contents
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
        {
            keys_unambiguous = false;
            continue;
        }
        let unique = if deb822 {
            merge_deb822(contents, architecture, &mut definition)
        } else {
            merge_one_line(contents, architecture, &mut definition)
        };
        if !unique {
            return Ok(None);
        }
    }
    let Some(Definition { mut hint, key }) = definition else {
        return Ok(None);
    };
    if key.is_some()
        && keys_unambiguous
        && long_path.is_none()
        && crate::deb::check_tar_end(archive.into_inner(), "repository hint").is_ok()
    {
        hint.bundled_key = match key {
            Some(BundledKey::File(path)) => keyrings.remove(&path).flatten(),
            Some(BundledKey::Inline(bytes)) => Some(bytes),
            None => None,
        };
    }
    Ok(Some(hint))
}

fn read_member(entry: &mut tar::Entry<'_, impl Read>) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == entry.size(),
        "truncated APT repository hint member"
    );
    Ok(bytes)
}

fn canonical_path(path: &[u8], directory: bool) -> Option<&[u8]> {
    if directory && matches!(path, b"." | b"./") {
        return Some(b"");
    }
    let path = path.strip_prefix(b"./").unwrap_or(path);
    let path = if directory {
        path.strip_suffix(b"/").unwrap_or(path)
    } else {
        path
    };
    (!path
        .split(|&byte| byte == b'/')
        .any(|part| matches!(part, b"" | b"." | b"..")))
    .then_some(path)
}

fn key_or_source_parent(path: &[u8]) -> bool {
    matches!(
        path,
        b"usr"
            | b"usr/share"
            | b"usr/share/keyrings"
            | b"etc"
            | b"etc/apt"
            | b"etc/apt/keyrings"
            | b"etc/apt/sources.list.d"
    )
}

fn keyring_path(path: &[u8]) -> Option<&str> {
    let path = std::str::from_utf8(path).ok()?;
    let name = KEYRING_DIRECTORIES
        .iter()
        .find_map(|directory| path.strip_prefix(directory))?;
    // Packages generally ship one direct child. Nested directories use manual
    // linking, since the bounded scan does not resolve their ownership chain.
    ((name.ends_with(".gpg") || name.ends_with(".asc"))
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte)))
    .then_some(path)
}

fn source_filename(path: &[u8]) -> Option<&str> {
    let path = std::str::from_utf8(path).ok()?;
    let name = path
        .strip_prefix("./")
        .unwrap_or(path)
        .strip_prefix(SOURCE_DIRECTORY)?;
    ((name.ends_with(".sources") || name.ends_with(".list"))
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"-_.".contains(&ch)))
    .then_some(name)
}

fn source_fields(stanza: &str) -> Result<BTreeMap<String, String>> {
    parse_fields(stanza).or_else(|_| {
        // Conflicting Signed-By fields may still give a manual repository hint.
        let mut signing = false;
        let mut manual = String::new();
        for line in stanza.lines() {
            if !line.starts_with([' ', '\t']) {
                signing = line
                    .split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case("signed-by"));
            }
            if !signing {
                manual.push_str(line);
                manual.push('\n');
            }
        }
        parse_fields(&manual)
    })
}

fn merge_deb822(text: &str, architecture: &str, hint: &mut Option<Definition>) -> bool {
    let mut stanza = String::new();
    for line in text.lines().chain([""]) {
        if !line.trim().is_empty() {
            if !line.starts_with('#') {
                stanza.push_str(line);
                stanza.push('\n');
            }
            continue;
        }
        if let Ok(fields) = source_fields(&stanza) {
            let get = |key: &str| fields.get(key).map(String::as_str).unwrap_or("");
            let includes = |field: &str| {
                get(field)
                    .split_ascii_whitespace()
                    .any(|value| value == architecture)
            };
            let active = !get("enabled").eq_ignore_ascii_case("no")
                && !get("trusted").eq_ignore_ascii_case("yes")
                && !get("allow-insecure").eq_ignore_ascii_case("yes")
                && get("types")
                    .split_ascii_whitespace()
                    .any(|value| value == "deb")
                && (get("architectures").is_empty()
                    || includes("architectures")
                    || includes("architectures-add"))
                && !includes("architectures-remove");
            let signed_by = if fields.contains_key("signed-by-add")
                || fields.contains_key("signed-by-remove")
            {
                ""
            } else {
                get("signed-by")
            };
            if active
                && !merge_definition(
                    hint,
                    get("uris").split_ascii_whitespace(),
                    get("suites").split_ascii_whitespace(),
                    get("components").split_ascii_whitespace(),
                    signed_by,
                )
            {
                return false;
            }
        }
        stanza.clear();
    }
    true
}

fn merge_one_line(text: &str, architecture: &str, hint: &mut Option<Definition>) -> bool {
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some(fields) = line
            .strip_prefix("deb")
            .filter(|rest| rest.starts_with(char::is_whitespace))
        else {
            continue;
        };
        let (options, fields) = if let Some(start) = fields.trim_start().strip_prefix('[') {
            let Some((options, fields)) = start.split_once(']') else {
                continue;
            };
            (options, fields)
        } else {
            ("", fields)
        };
        let configured_options = options;
        let options = configured_options
            .split_ascii_whitespace()
            .filter_map(|token| token.split_once('='));
        let option = |name: &str| {
            options
                .clone()
                .find_map(|(key, value)| (key == name).then_some(value))
                .unwrap_or("")
        };
        let includes = |key: &str| option(key).split(',').any(|value| value == architecture);
        if option("trusted").eq_ignore_ascii_case("yes")
            || option("allow-insecure").eq_ignore_ascii_case("yes")
            || (!option("arch").is_empty() && !includes("arch") && !includes("arch+"))
            || includes("arch-")
        {
            continue;
        }
        let mut fields = fields.split_ascii_whitespace();
        let (Some(repository), Some(suite)) = (fields.next(), fields.next()) else {
            continue;
        };
        let mut signatures = configured_options.split_ascii_whitespace().filter(|token| {
            matches!(
                token.split('=').next(),
                Some("signed-by" | "signed-by+" | "signed-by-")
            )
        });
        let signed_by = signatures
            .next()
            .and_then(|token| token.strip_prefix("signed-by="))
            .filter(|_| signatures.next().is_none())
            .unwrap_or("");
        if !merge_definition(hint, [repository], [suite], fields, signed_by) {
            return false;
        }
    }
    true
}

fn merge_definition<'a>(
    hint: &mut Option<Definition>,
    repositories: impl IntoIterator<Item = &'a str>,
    suites: impl IntoIterator<Item = &'a str>,
    components: impl IntoIterator<Item = &'a str>,
    signed_by: &str,
) -> bool {
    let repositories: BTreeSet<_> = repositories
        .into_iter()
        .map(|url| url.trim_end_matches('/'))
        .filter(|url| url.len() <= 2048 && validate_https(url).is_ok())
        .collect();
    let segments = |segment: &&str| segment.len() <= 128 && safe_segment(segment);
    let suites: BTreeSet<_> = suites.into_iter().filter(segments).collect();
    let components: BTreeSet<_> = components.into_iter().filter(segments).collect();
    let (Some(repository), Some(suite), Some(component)) =
        (repositories.first(), suites.first(), components.first())
    else {
        return true;
    };
    if repositories.len() > 1 || suites.len() > 1 || components.len() > 1 {
        return false;
    }
    let (fingerprint, key) = signing_hint(signed_by).unwrap_or_default();
    match hint {
        Some(previous) => {
            if previous.hint.repository != *repository
                || previous.hint.suite != *suite
                || previous.hint.component != *component
            {
                return false;
            }
            if previous.hint.fingerprint != fingerprint || previous.key != key {
                previous.key = None;
            }
            if previous.hint.fingerprint != fingerprint {
                previous.hint.fingerprint = None;
            }
        }
        None => {
            *hint = Some(Definition {
                hint: RepositoryHint {
                    repository: (*repository).to_owned(),
                    suite: (*suite).to_owned(),
                    component: (*component).to_owned(),
                    key_url: None,
                    fingerprint,
                    bundled_key: None,
                },
                key,
            });
        }
    }
    true
}

fn signing_hint(signed_by: &str) -> Option<(Option<String>, Option<BundledKey>)> {
    let signed_by = signed_by.trim();
    if signed_by.starts_with(ARMOR_BEGIN) {
        let key = decode_armor(signed_by, "\n.\n")?;
        return Some((None, Some(BundledKey::Inline(key))));
    }
    let mut fingerprint = None;
    let mut key = None;
    for value in signed_by
        .split(|ch: char| ch.is_ascii_whitespace() || ch == ',')
        .filter(|value| !value.is_empty())
    {
        if let Some(path) = value
            .strip_prefix('/')
            .and_then(|path| keyring_path(path.as_bytes()))
        {
            if key.is_some() {
                return None;
            }
            key = Some(BundledKey::File(path.to_owned()));
        } else if fingerprint.is_none()
            && matches!(value.len(), 40 | 64)
            && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            fingerprint = Some(value.to_ascii_uppercase());
        } else {
            return None;
        }
    }
    Some((fingerprint, key))
}

fn valid_keyring(name: &str, bytes: &[u8]) -> bool {
    if name.ends_with(".asc") {
        return std::str::from_utf8(bytes)
            .is_ok_and(|text| decode_armor(&text.trim().replace("\r\n", "\n"), "\n\n").is_some());
    }
    // A portable binary OpenPGP keyring starts with a Public-Key packet.
    matches!(bytes.first(), Some(0x98..=0x9b | 0xc6))
}

fn decode_armor(text: &str, separator: &str) -> Option<Vec<u8>> {
    let (headers, packets) = text.split_once(separator)?;
    let (packets, end) = packets.rsplit_once('\n')?;
    let mut header_lines = headers.lines();
    if header_lines.next()? != ARMOR_BEGIN || end != ARMOR_END {
        return None;
    }
    if !header_lines.all(|line| {
        line.split_once(':').is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    }) {
        return None;
    }
    let is_base64 = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/');
    let mut lines = packets.lines();
    if let Some(checksum) = lines
        .clone()
        .next_back()
        .filter(|line| line.starts_with('='))
    {
        lines.next_back();
        if checksum.len() != 5 || !checksum[1..].bytes().all(is_base64) {
            return None;
        }
    }
    if lines.clone().next().is_none()
        || !lines.all(|line| {
            let data = line.trim_end_matches('=');
            !data.is_empty() && line.len() - data.len() <= 2 && data.bytes().all(is_base64)
        })
    {
        return None;
    }
    let armor = format!("{headers}\n\n{packets}\n{end}\n").into_bytes();
    (armor.len() <= MAX_BUNDLED_KEY_BYTES).then_some(armor)
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, Write};

    use tar::{Builder, EntryType, Header};

    use super::*;

    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef01234567";
    const SOURCE: &str = "Types: deb deb-src\nURIs: https://updates.example.test/apt/\nSuites: stable\nComponents: main\n";
    const BINARY_KEY: &[u8] = b"\xc6\x07fixture";

    fn append(builder: &mut Builder<Vec<u8>>, path: &str, data: &[u8]) -> Result<()> {
        let mut header = Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, path, data)?;
        Ok(())
    }

    fn ar_member(file: &mut File, name: &str, data: &[u8]) -> Result<()> {
        writeln!(
            file,
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`",
            0,
            0,
            0,
            100644,
            data.len()
        )?;
        file.write_all(data)?;
        if data.len() % 2 == 1 {
            file.write_all(b"\n")?;
        }
        Ok(())
    }

    #[test]
    fn reads_both_apt_formats_from_the_exact_archive() -> Result<()> {
        let mut control = Builder::new(Vec::new());
        append(
            &mut control,
            "./control",
            b"Package: fixture-app\nVersion: 1.0\nArchitecture: amd64\n",
        )?;
        let mut payload = Builder::new(Vec::new());
        append(
            &mut payload,
            &format!("./{SOURCE_DIRECTORY}{}.sources", "long-name-".repeat(10)),
            format!("# publisher configuration\n{SOURCE}Architectures: amd64\nSigned-By: /usr/share/keyrings/publisher.gpg {FINGERPRINT}\n").as_bytes(),
        )?;
        append(
            &mut payload,
            &format!("{SOURCE_DIRECTORY}fixture.list"),
            format!("deb [arch=amd64,arm64 signed-by=/usr/share/keyrings/publisher.gpg,{FINGERPRINT}] https://updates.example.test/apt stable main # repository\n").as_bytes(),
        )?;
        append(
            &mut payload,
            "./usr/share/keyrings/publisher.gpg",
            BINARY_KEY,
        )?;

        let mut deb = tempfile::tempfile()?;
        deb.write_all(b"!<arch>\n")?;
        ar_member(&mut deb, "debian-binary", b"2.0\n")?;
        ar_member(&mut deb, "control.tar", &control.into_inner()?)?;
        ar_member(&mut deb, "data.tar", &payload.into_inner()?)?;
        deb.rewind()?;

        assert_eq!(
            from_archive(deb, Architecture::Amd64)?,
            Some(RepositoryHint {
                repository: "https://updates.example.test/apt".into(),
                suite: "stable".into(),
                component: "main".into(),
                key_url: None,
                fingerprint: Some(FINGERPRINT.to_ascii_uppercase()),
                bundled_key: Some(BINARY_KEY.to_vec()),
            })
        );
        Ok(())
    }

    #[test]
    fn reads_referenced_keys_in_either_archive_order() -> Result<()> {
        for (source_file, key_path, source_text, key_first) in [
            (
                "fixture.list",
                "usr/share/keyrings/fixture.gpg",
                format!(
                    "deb [signed-by=/usr/share/keyrings/fixture.gpg,{FINGERPRINT}] https://updates.example.test/apt stable main\n"
                ),
                true,
            ),
            (
                "fixture.sources",
                "etc/apt/keyrings/fixture.gpg",
                format!("{SOURCE}Signed-By: /etc/apt/keyrings/fixture.gpg {FINGERPRINT}\n"),
                false,
            ),
        ] {
            let mut payload = Builder::new(Vec::new());
            let source_path = format!("{SOURCE_DIRECTORY}{source_file}");
            let entries = [
                (source_path.as_str(), source_text.as_bytes()),
                (key_path, BINARY_KEY),
            ];
            for index in if key_first { [1, 0] } else { [0, 1] } {
                let (path, bytes) = entries[index];
                append(&mut payload, path, bytes)?;
            }
            let hint = scan_payload(payload.into_inner()?.as_slice(), "amd64")?.unwrap();
            assert_eq!(hint.bundled_key.as_deref(), Some(BINARY_KEY));
            assert_eq!(hint.fingerprint, Some(FINGERPRINT.to_ascii_uppercase()));
            assert_eq!(hint.key_url, None);
        }
        Ok(())
    }

    #[test]
    fn only_one_inline_armored_key_block_is_extracted() -> Result<()> {
        let inline = format!(" {ARMOR_BEGIN}\n .\n mAQBAg==\n =dfFY\n {ARMOR_END}\n");
        let expected = format!("{ARMOR_BEGIN}\n\nmAQBAg==\n=dfFY\n{ARMOR_END}\n");
        for (value, key) in [
            (inline.clone(), Some(expected.as_bytes())),
            (format!("{inline}{inline}"), None),
            (inline.replace(" .\n", " text\n"), None),
            (inline.replace("PUBLIC", "PRIVATE"), None),
        ] {
            let mut payload = Builder::new(Vec::new());
            append(
                &mut payload,
                &format!("{SOURCE_DIRECTORY}fixture.sources"),
                format!("{SOURCE}Signed-By:\n{value}").as_bytes(),
            )?;
            let hint = scan_payload(payload.into_inner()?.as_slice(), "amd64")?.unwrap();
            assert_eq!(hint.bundled_key.as_deref(), key);
            assert_eq!(hint.fingerprint, None);
        }
        Ok(())
    }

    #[test]
    fn conflicting_signing_options_keep_a_manual_hint() -> Result<()> {
        let first = "/usr/share/keyrings/fixture.gpg";
        let second = "/etc/apt/keyrings/other.gpg";
        for value in [
            format!(" {first} {second} {FINGERPRINT}\n"),
            format!(" {first} {FINGERPRINT} {FINGERPRINT}\n"),
            format!(" {first} {FINGERPRINT}!\n"),
            format!(" {first}\nSigned-By: {second}\n"),
        ] {
            let mut payload = Builder::new(Vec::new());
            append(
                &mut payload,
                &format!("{SOURCE_DIRECTORY}fixture.sources"),
                format!("{SOURCE}Signed-By:{value}").as_bytes(),
            )?;
            append(&mut payload, &first[1..], BINARY_KEY)?;
            let hint = scan_payload(payload.into_inner()?.as_slice(), "amd64")?.unwrap();
            assert_eq!(hint.bundled_key, None);
            assert_eq!(hint.fingerprint, None);
        }
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_out_of_bounds_keyring_members() -> Result<()> {
        let key = "usr/share/keyrings/fixture.gpg";
        let path = format!("{SOURCE_DIRECTORY}fixture.sources");
        let source = format!("{SOURCE}Signed-By: /{key}\n");
        let mut linked = Builder::new(Vec::new());
        append(&mut linked, &path, source.as_bytes())?;
        let mut link = Header::new_gnu();
        link.set_mode(0o777);
        link.set_entry_type(EntryType::Symlink);
        link.set_size(0);
        linked.append_link(&mut link, key, "other.gpg")?;
        append(&mut linked, "usr/share/keyrings/other.gpg", BINARY_KEY)?;

        let mut parent_link = Builder::new(Vec::new());
        append(&mut parent_link, &path, source.as_bytes())?;
        append(&mut parent_link, key, BINARY_KEY)?;
        parent_link.append_link(&mut link, "usr/share/keyrings", "/tmp/keyrings")?;

        let mut duplicate = Builder::new(Vec::new());
        append(&mut duplicate, &path, source.as_bytes())?;
        append(&mut duplicate, key, BINARY_KEY)?;
        append(&mut duplicate, &format!("./{key}"), b"\xc6\x06second")?;

        let mut oversized = Builder::new(Vec::new());
        let bytes = vec![0xc6; MAX_BUNDLED_KEY_BYTES + 1];
        append(&mut oversized, &path, source.as_bytes())?;
        append(&mut oversized, key, &bytes)?;

        let mut pax = Builder::new(Vec::new());
        append(&mut pax, &path, source.as_bytes())?;
        append(&mut pax, key, BINARY_KEY)?;
        pax.append_pax_extensions([("path", key.as_bytes())])?;
        append(&mut pax, "other-member", BINARY_KEY)?;

        let mut incomplete = Builder::new(Vec::new());
        append(&mut incomplete, &path, source.as_bytes())?;
        append(&mut incomplete, key, BINARY_KEY)?;
        let mut incomplete = incomplete.into_inner()?;
        incomplete.truncate(incomplete.len() - 512);

        for archive in [
            linked.into_inner()?,
            parent_link.into_inner()?,
            duplicate.into_inner()?,
            oversized.into_inner()?,
            pax.into_inner()?,
            incomplete,
        ] {
            let hint = scan_payload(archive.as_slice(), "amd64")?.unwrap();
            assert_eq!(hint.bundled_key, None);
        }
        Ok(())
    }

    #[test]
    fn skips_disabled_ineligible_and_unsigned_sources() {
        let mut hint = None;
        assert!(merge_deb822(
            &format!(
                "{SOURCE}Enabled: no\n\n{SOURCE}Architectures: arm64\n\n{SOURCE}Trusted: yes\n"
            ),
            "amd64",
            &mut hint
        ));
        assert!(merge_one_line(
            "deb-src https://updates.example.test/apt stable main\n\
             deb [arch=amd64,arm64 arch-=amd64] https://updates.example.test/apt stable main\n\
             deb [allow-insecure=yes] https://updates.example.test/apt stable main\n\
             deb http://updates.example.test/apt stable main\n\
             deb https://user@updates.example.test/apt stable main\n\
             deb https://updates.example.test/../apt stable main\n",
            "amd64",
            &mut hint,
        ));
        assert!(hint.is_none());
    }

    #[test]
    fn competing_configuration_is_not_suggested() -> Result<()> {
        let mut hint = None;
        assert!(!merge_deb822(
            &SOURCE.replace("Components: main", "Components: main contrib"),
            "amd64",
            &mut hint
        ));
        let mut payload = Builder::new(Vec::new());
        append(
            &mut payload,
            &format!("{SOURCE_DIRECTORY}one.sources"),
            SOURCE.as_bytes(),
        )?;
        append(
            &mut payload,
            &format!("{SOURCE_DIRECTORY}two.sources"),
            SOURCE
                .replace("Suites: stable", "Suites: testing")
                .as_bytes(),
        )?;
        assert_eq!(
            scan_payload(payload.into_inner()?.as_slice(), "amd64")?,
            None
        );
        Ok(())
    }

    #[test]
    fn never_follows_links_or_reads_beyond_the_payload_prefix() -> Result<()> {
        let mut payload = Builder::new(Vec::new());
        let mut link = Header::new_gnu();
        link.set_mode(0o777);
        link.set_entry_type(EntryType::Symlink);
        link.set_size(0);
        payload.append_link(
            &mut link,
            format!("{SOURCE_DIRECTORY}linked.sources"),
            "../../../payload.txt",
        )?;
        append(&mut payload, "payload.txt", SOURCE.as_bytes())?;
        append(
            &mut payload,
            &format!("{SOURCE_DIRECTORY}nested/other.sources"),
            SOURCE.as_bytes(),
        )?;
        assert_eq!(
            scan_payload(payload.into_inner()?.as_slice(), "amd64")?,
            None
        );

        let mut payload = Builder::new(Vec::new());
        append(
            &mut payload,
            &format!("{SOURCE_DIRECTORY}first.sources"),
            SOURCE.as_bytes(),
        )?;
        let mut large_file = Header::new_gnu();
        large_file.set_path("large-file")?;
        large_file.set_size(MAX_SCAN_BYTES + 1);
        large_file.set_cksum();
        let mut bytes = payload.into_inner()?;
        bytes.truncate(bytes.len() - 1024); // Replace the tar end marker with the next header.
        bytes.extend_from_slice(large_file.as_bytes());
        assert!(scan_payload(bytes.as_slice(), "amd64")?.is_some());
        Ok(())
    }
}
