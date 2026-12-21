//! Inspection of `image.tar`, an OCI image layout archive, before any tool reads it.
//!
//! `skopeo` unpacks the archive with the deployer's rights and registry credentials, so the
//! archive is walked here first. Only plain entries at the exact paths of an OCI image layout
//! pass, every blob must be named by its own SHA-256, and `index.json` must name exactly one
//! manifest whose blob is in the archive. Nothing is extracted.

use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::manifests::is_image_digest;

const BLOCK: usize = 512;
/// A layout holds the layout marker, the index and one blob per manifest, config and layer.
pub const MAX_ENTRIES: usize = 4096;
const MAX_INDEX_BYTES: u64 = 1024 * 1024;
const MAX_LAYOUT_BYTES: u64 = 4096;
/// PAX and GNU long-name records only carry a path for the next entry.
const MAX_EXTENSION_BYTES: u64 = 64 * 1024;
/// Docker 25 and later write these next to the OCI layout; `oci-archive:` ignores them.
const DOCKER_EXTRAS: &[&str] = &["manifest.json", "repositories"];

pub const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciSummary {
    /// `sha256:<hex>` of the one manifest or image index that `index.json` names. With
    /// `skopeo copy --preserve-digests` this is the digest the registry stores.
    pub manifest_digest: String,
    pub media_type: String,
    pub entries: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImageIndex {
    schema_version: u32,
    #[serde(default)]
    manifests: Vec<Descriptor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
    size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutMarker {
    image_layout_version: String,
}

enum Role {
    Layout,
    Index,
    Blob(String),
    Extra,
}

fn reject(message: impl Into<String>) -> String {
    message.into()
}

fn shown(raw: &str) -> String {
    let short: String = raw.chars().take(80).collect();
    format!("{short:?}")
}

/// Field text up to the first NUL.
fn field(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

/// Octal number padded with spaces or NULs. Base-256 sizes are refused: no entry of an
/// accepted archive needs one.
fn octal(bytes: &[u8], what: &str) -> Result<u64, String> {
    if bytes.first().is_some_and(|b| b & 0x80 != 0) {
        return Err(reject(format!("tar {what} uses base-256 encoding")));
    }
    let text = std::str::from_utf8(field(bytes))
        .map_err(|_| reject(format!("tar {what} is not octal")))?
        .trim_matches(' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| reject(format!("tar {what} is not octal")))
}

fn read_block<R: Read>(reader: &mut R, block: &mut [u8; BLOCK]) -> Result<(), String> {
    reader.read_exact(block).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            reject("image.tar is truncated")
        } else {
            reject(format!("read image.tar: {e}"))
        }
    })
}

fn padding(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

/// Reads `size` bytes plus block padding, feeding them to `sink`.
fn read_data<R: Read>(
    reader: &mut R,
    size: u64,
    mut sink: impl FnMut(&[u8]),
) -> Result<(), String> {
    let mut left = size;
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
        reader.read_exact(&mut buf[..want]).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                reject("image.tar is truncated")
            } else {
                reject(format!("read image.tar: {e}"))
            }
        })?;
        sink(&buf[..want]);
        left -= want as u64;
    }
    let pad = padding(size) as usize;
    if pad > 0 {
        reader
            .read_exact(&mut buf[..pad])
            .map_err(|_| reject("image.tar is truncated"))?;
    }
    Ok(())
}

fn read_small<R: Read>(
    reader: &mut R,
    size: u64,
    limit: u64,
    what: &str,
) -> Result<Vec<u8>, String> {
    if size > limit {
        return Err(reject(format!("{what} is larger than {limit} bytes")));
    }
    let mut out = Vec::with_capacity(size as usize);
    read_data(reader, size, |chunk| out.extend_from_slice(chunk))?;
    Ok(out)
}

/// PAX records (`<len> <key>=<value>\n`). Returns the path and size overrides.
fn parse_pax(data: &[u8]) -> Result<(Option<String>, Option<u64>), String> {
    let mut path = None;
    let mut size = None;
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| reject("malformed PAX record"))?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > space + 1 && *n <= rest.len())
            .ok_or_else(|| reject("malformed PAX record length"))?;
        let record = &rest[space + 1..len];
        let record = record
            .strip_suffix(b"\n")
            .ok_or_else(|| reject("malformed PAX record"))?;
        let eq = record
            .iter()
            .position(|b| *b == b'=')
            .ok_or_else(|| reject("malformed PAX record"))?;
        let key = std::str::from_utf8(&record[..eq]).map_err(|_| reject("PAX key is not UTF-8"))?;
        let value =
            std::str::from_utf8(&record[eq + 1..]).map_err(|_| reject("PAX value is not UTF-8"))?;
        match key {
            "path" => path = Some(value.to_string()),
            "size" => {
                size = Some(
                    value
                        .parse()
                        .map_err(|_| reject("PAX size is not a number"))?,
                )
            }
            "linkpath" => return Err(reject("archive has a link")),
            k if k.starts_with("GNU.sparse") => return Err(reject("archive has a sparse file")),
            _ => {}
        }
        rest = &rest[len..];
    }
    Ok((path, size))
}

/// Normalises `./x` to `x` and refuses absolute paths, `..`, `.` and empty components.
fn clean_path(raw: &str, is_dir: bool) -> Result<String, String> {
    let mut path = raw;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    if is_dir {
        path = path.trim_end_matches('/');
    }
    if path.is_empty() || path == "." {
        return if is_dir {
            Ok(String::new())
        } else {
            Err(reject("archive has a file without a name"))
        };
    }
    if path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(reject(format!(
            "archive entry {} has an unsafe path",
            shown(raw)
        )));
    }
    Ok(path.to_string())
}

fn is_hex64(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn role_of(path: &str) -> Result<Role, String> {
    match path {
        "oci-layout" => Ok(Role::Layout),
        "index.json" => Ok(Role::Index),
        p if DOCKER_EXTRAS.contains(&p) => Ok(Role::Extra),
        p => match p.strip_prefix("blobs/sha256/") {
            Some(hex) if is_hex64(hex) => Ok(Role::Blob(hex.to_string())),
            _ => Err(reject(format!(
                "archive entry {} is not part of an OCI image layout",
                shown(p)
            ))),
        },
    }
}

/// Walks the archive at `path`. Entry sizes are bounded by the file, which the artifact
/// source has already capped; only small metadata files are held in memory.
pub fn inspect_file(path: &Path) -> Result<OciSummary, String> {
    let file = std::fs::File::open(path).map_err(|e| reject(format!("open image.tar: {e}")))?;
    let len = file
        .metadata()
        .map_err(|e| reject(format!("stat image.tar: {e}")))?
        .len();
    inspect(BufReader::with_capacity(256 * 1024, file), len)
}

pub fn inspect<R: Read>(mut reader: R, max_entry_bytes: u64) -> Result<OciSummary, String> {
    let mut block = [0u8; BLOCK];
    let mut entries = 0usize;
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    let mut blobs: BTreeMap<String, u64> = BTreeMap::new();
    let mut index: Option<Vec<u8>> = None;
    let mut layout: Option<Vec<u8>> = None;
    let mut pending_path: Option<String> = None;
    let mut pending_size: Option<u64> = None;

    loop {
        read_block(&mut reader, &mut block)?;
        if block.iter().all(|b| *b == 0) {
            if pending_path.is_some() || pending_size.is_some() {
                return Err(reject("archive ends after an extended header"));
            }
            break;
        }
        entries += 1;
        if entries > MAX_ENTRIES {
            return Err(reject(format!(
                "archive has more than {MAX_ENTRIES} entries"
            )));
        }

        let stored = octal(&block[148..156], "checksum")?;
        let mut sum: u64 = block.iter().map(|b| u64::from(*b)).sum();
        sum -= block[148..156].iter().map(|b| u64::from(*b)).sum::<u64>();
        sum += 8 * u64::from(b' ');
        if stored != sum {
            return Err(reject("tar header checksum does not match"));
        }
        let posix = &block[257..263] == b"ustar\0";
        let gnu = &block[257..265] == b"ustar  \0";
        if !(posix || gnu) {
            return Err(reject("archive is not a ustar, PAX or GNU tar"));
        }
        let header_size = octal(&block[124..136], "size")?;
        let typeflag = block[156];

        match typeflag {
            b'x' => {
                let data = read_small(&mut reader, header_size, MAX_EXTENSION_BYTES, "PAX header")?;
                let (path, size) = parse_pax(&data)?;
                if path.is_some() {
                    pending_path = path;
                }
                if size.is_some() {
                    pending_size = size;
                }
                continue;
            }
            b'g' => {
                // Global PAX headers carry defaults such as mtime; none of them is honoured.
                read_small(
                    &mut reader,
                    header_size,
                    MAX_EXTENSION_BYTES,
                    "global PAX header",
                )?;
                continue;
            }
            b'L' if gnu => {
                let data = read_small(
                    &mut reader,
                    header_size,
                    MAX_EXTENSION_BYTES,
                    "GNU long name",
                )?;
                pending_path = Some(
                    String::from_utf8(field(&data).to_vec())
                        .map_err(|_| reject("GNU long name is not UTF-8"))?,
                );
                continue;
            }
            b'0' | 0 | b'5' => {}
            b'1' | b'2' | b'K' => return Err(reject("archive has a link")),
            other => {
                return Err(reject(format!(
                    "archive has an entry of type {:?}; only files and directories are accepted",
                    char::from(other)
                )))
            }
        }

        let raw_name = match pending_path.take() {
            Some(p) => p,
            None => {
                let name = String::from_utf8(field(&block[0..100]).to_vec())
                    .map_err(|_| reject("tar entry name is not UTF-8"))?;
                let prefix = if posix {
                    String::from_utf8(field(&block[345..500]).to_vec())
                        .map_err(|_| reject("tar entry prefix is not UTF-8"))?
                } else {
                    String::new()
                };
                if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                }
            }
        };
        let size = pending_size.take().unwrap_or(header_size);
        if size > max_entry_bytes {
            return Err(reject(format!(
                "archive entry {} is larger than the archive",
                shown(&raw_name)
            )));
        }
        let is_dir = typeflag == b'5';
        let path = clean_path(&raw_name, is_dir)?;
        if seen.insert(path.clone(), ()).is_some() {
            return Err(reject(format!("archive has {} twice", shown(&path))));
        }

        if is_dir {
            if size != 0 {
                return Err(reject("archive has a directory with data"));
            }
            if !matches!(path.as_str(), "" | "blobs" | "blobs/sha256") {
                return Err(reject(format!(
                    "archive directory {} is not part of an OCI image layout",
                    shown(&path)
                )));
            }
            continue;
        }

        match role_of(&path)? {
            Role::Layout => {
                layout = Some(read_small(
                    &mut reader,
                    size,
                    MAX_LAYOUT_BYTES,
                    "oci-layout",
                )?)
            }
            Role::Index => {
                index = Some(read_small(
                    &mut reader,
                    size,
                    MAX_INDEX_BYTES,
                    "index.json",
                )?)
            }
            Role::Extra => {
                read_small(&mut reader, size, MAX_INDEX_BYTES, &path)?;
            }
            Role::Blob(hex) => {
                let mut hasher = Sha256::new();
                read_data(&mut reader, size, |chunk| hasher.update(chunk))?;
                let actual = hex::encode(hasher.finalize());
                if actual != hex {
                    return Err(reject(format!(
                        "blob {} does not match its content (sha256:{actual})",
                        shown(&hex)
                    )));
                }
                blobs.insert(format!("sha256:{hex}"), size);
            }
        }
    }

    let layout = layout.ok_or_else(|| reject("archive has no oci-layout"))?;
    let marker: LayoutMarker = serde_json::from_slice(&layout)
        .map_err(|e| reject(format!("oci-layout is not valid: {e}")))?;
    if marker.image_layout_version != "1.0.0" {
        return Err(reject(format!(
            "oci-layout version {} is not 1.0.0",
            shown(&marker.image_layout_version)
        )));
    }
    let index = index.ok_or_else(|| reject("archive has no index.json"))?;
    let index: ImageIndex = serde_json::from_slice(&index)
        .map_err(|e| reject(format!("index.json is not valid: {e}")))?;
    if index.schema_version != 2 {
        return Err(reject("index.json schemaVersion is not 2"));
    }
    let [manifest] = index.manifests.as_slice() else {
        return Err(reject(format!(
            "index.json names {} manifests; exactly one is accepted",
            index.manifests.len()
        )));
    };
    if !is_image_digest(&manifest.digest) {
        return Err(reject(format!(
            "index.json manifest digest {} is not sha256",
            shown(&manifest.digest)
        )));
    }
    if ![OCI_MANIFEST, OCI_INDEX, DOCKER_MANIFEST, DOCKER_LIST]
        .contains(&manifest.media_type.as_str())
    {
        return Err(reject(format!(
            "index.json manifest has media type {}",
            shown(&manifest.media_type)
        )));
    }
    match blobs.get(&manifest.digest) {
        Some(size) if *size == manifest.size => {}
        Some(_) => return Err(reject("index.json manifest size does not match its blob")),
        None => {
            return Err(reject(
                "the manifest index.json names is not in the archive",
            ))
        }
    }
    Ok(OciSummary {
        manifest_digest: manifest.digest.clone(),
        media_type: manifest.media_type.clone(),
        entries,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn header(name: &str, size: usize, typeflag: u8) -> [u8; BLOCK] {
        let mut h = [0u8; BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[108..115].copy_from_slice(b"0000000");
        h[116..123].copy_from_slice(b"0000000");
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[136..147].copy_from_slice(b"00000000000");
        h[156] = typeflag;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// A tar of `(name, typeflag, data)` entries with the two-block end marker.
    pub(crate) fn tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, typeflag, data) in entries {
            out.extend_from_slice(&header(name, data.len(), *typeflag));
            out.extend_from_slice(data);
            out.resize(out.len() + padding(data.len() as u64) as usize, 0);
        }
        out.resize(out.len() + 2 * BLOCK, 0);
        out
    }

    pub(crate) fn sha(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    pub(crate) struct Layout {
        pub config: Vec<u8>,
        pub layer: Vec<u8>,
        pub manifest: Vec<u8>,
        pub index: Vec<u8>,
    }

    pub(crate) fn layout(tag: &str) -> Layout {
        let config = format!(
            r#"{{"architecture":"amd64","os":"linux","config":{{"Labels":{{"tag":"{tag}"}}}},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
        )
        .into_bytes();
        let layer = format!("layer for {tag}").into_bytes();
        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"{OCI_MANIFEST}","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:{}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"sha256:{}","size":{}}}]}}"#,
            sha(&config),
            config.len(),
            sha(&layer),
            layer.len()
        )
        .into_bytes();
        let index = format!(
            r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"{OCI_MANIFEST}","digest":"sha256:{}","size":{}}}]}}"#,
            sha(&manifest),
            manifest.len()
        )
        .into_bytes();
        Layout {
            config,
            layer,
            manifest,
            index,
        }
    }

    impl Layout {
        pub(crate) fn digest(&self) -> String {
            format!("sha256:{}", sha(&self.manifest))
        }

        pub(crate) fn tar(&self) -> Vec<u8> {
            self.tar_with(&[])
        }

        /// The layout plus `extra` entries appended after it.
        pub(crate) fn tar_with(&self, extra: &[(&str, u8, &[u8])]) -> Vec<u8> {
            let names = [
                format!("blobs/sha256/{}", sha(&self.config)),
                format!("blobs/sha256/{}", sha(&self.layer)),
                format!("blobs/sha256/{}", sha(&self.manifest)),
            ];
            let mut entries: Vec<(&str, u8, &[u8])> = vec![
                ("oci-layout", b'0', br#"{"imageLayoutVersion":"1.0.0"}"#),
                ("index.json", b'0', &self.index),
                ("blobs/", b'5', b""),
                ("blobs/sha256/", b'5', b""),
                (&names[0], b'0', &self.config),
                (&names[1], b'0', &self.layer),
                (&names[2], b'0', &self.manifest),
            ];
            entries.extend_from_slice(extra);
            tar(&entries)
        }
    }

    /// A valid single-image archive and its manifest digest.
    pub(crate) fn sample_image(tag: &str) -> (Vec<u8>, String) {
        let l = layout(tag);
        (l.tar(), l.digest())
    }

    fn check(bytes: &[u8]) -> Result<OciSummary, String> {
        inspect(bytes, bytes.len() as u64)
    }

    #[test]
    fn a_plain_layout_passes_and_names_its_manifest() {
        let l = layout("one");
        let summary = check(&l.tar()).unwrap();
        assert_eq!(summary.manifest_digest, l.digest());
        assert_eq!(summary.media_type, OCI_MANIFEST);
        assert_eq!(summary.entries, 7);
        // `./` prefixes, as `tar -C dir .` writes them, are the same paths.
        let dotted = tar(&[
            ("./", b'5', b""),
            ("./oci-layout", b'0', br#"{"imageLayoutVersion":"1.0.0"}"#),
            ("./index.json", b'0', &l.index),
            (
                &format!("./blobs/sha256/{}", sha(&l.manifest)),
                b'0',
                &l.manifest,
            ),
        ]);
        assert_eq!(check(&dotted).unwrap().manifest_digest, l.digest());
    }

    #[test]
    fn unsafe_or_foreign_entries_are_refused() {
        let l = layout("one");
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("link", l.tar_with(&[("blobs/sha256/evil", b'2', b"")])),
            ("link", l.tar_with(&[("hard", b'1', b"")])),
            ("unsafe path", l.tar_with(&[("../escape", b'0', b"x")])),
            ("unsafe path", l.tar_with(&[("/etc/passwd", b'0', b"x")])),
            (
                "unsafe path",
                l.tar_with(&[("blobs/../index.json", b'0', b"x")]),
            ),
            (
                "not part of an OCI image layout",
                l.tar_with(&[("run.sh", b'0', b"x")]),
            ),
            (
                "not part of an OCI image layout",
                l.tar_with(&[("blobs/sha512/ab", b'0', b"x")]),
            ),
            ("type", l.tar_with(&[("dev", b'3', b"")])),
            ("twice", l.tar_with(&[("index.json", b'0', &l.index)])),
            (
                "does not match its content",
                l.tar_with(&[(&format!("blobs/sha256/{}", "0".repeat(64)), b'0', b"x")]),
            ),
        ];
        for (needle, bytes) in cases {
            match check(&bytes) {
                Err(m) => assert!(m.contains(needle), "{m} / {needle}"),
                Ok(s) => panic!("{needle}: accepted {s:?}"),
            }
        }
    }

    #[test]
    fn index_must_name_exactly_one_present_manifest() {
        let l = layout("one");
        let other = layout("two");
        let two = format!(
            r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"{OCI_MANIFEST}","digest":"sha256:{}","size":{}}},{{"mediaType":"{OCI_MANIFEST}","digest":"sha256:{}","size":{}}}]}}"#,
            sha(&l.manifest),
            l.manifest.len(),
            sha(&other.manifest),
            other.manifest.len()
        );
        let missing = String::from_utf8(other.index.clone()).unwrap();
        let wrong_size = String::from_utf8(l.index.clone())
            .unwrap()
            .replace(&format!("\"size\":{}", l.manifest.len()), "\"size\":1");
        for (index, needle) in [
            (two.as_str(), "names 2 manifests"),
            (r#"{"schemaVersion":2,"manifests":[]}"#, "names 0 manifests"),
            (missing.as_str(), "not in the archive"),
            (wrong_size.as_str(), "size does not match"),
        ] {
            let bytes = Layout {
                index: index.as_bytes().to_vec(),
                ..layout("one")
            }
            .tar();
            match check(&bytes) {
                Err(m) => assert!(m.contains(needle), "{m} / {needle}"),
                Ok(s) => panic!("{needle}: accepted {s:?}"),
            }
        }
    }

    #[test]
    fn malformed_archives_are_refused() {
        let l = layout("one");
        let good = l.tar();
        let mut bad_sum = good.clone();
        bad_sum[0] = b'X';
        assert!(check(&bad_sum).unwrap_err().contains("checksum"));
        assert!(check(&good[..good.len() - 2 * BLOCK - 1])
            .unwrap_err()
            .contains("truncated"));
        assert!(check(b"pretend this is an OCI archive").is_err());
        let no_index = tar(&[("oci-layout", b'0', br#"{"imageLayoutVersion":"1.0.0"}"#)]);
        assert!(check(&no_index).unwrap_err().contains("no index.json"));
        // Too many entries is refused before the archive is read to the end.
        let many: Vec<(String, u8, Vec<u8>)> = (0..=MAX_ENTRIES)
            .map(|i| {
                let data = i.to_string().into_bytes();
                (format!("blobs/sha256/{}", sha(&data)), b'0', data)
            })
            .collect();
        let refs: Vec<(&str, u8, &[u8])> = many
            .iter()
            .map(|(n, t, d)| (n.as_str(), *t, d.as_slice()))
            .collect();
        let err = check(&tar(&refs)).unwrap_err();
        assert!(err.contains("more than"), "{err}");
    }

    #[test]
    fn pax_paths_are_held_to_the_same_rules() {
        let l = layout("one");
        let record = |key: &str, value: &str| {
            let body = format!(" {key}={value}\n");
            let len = (1..6)
                .map(|digits| body.len() + digits)
                .find(|len| len.to_string().len() + body.len() == *len)
                .unwrap();
            format!("{len}{body}").into_bytes()
        };
        let escape = record("path", "../../etc/cron.d/x");
        let bytes = l.tar_with(&[("PaxHeader", b'x', &escape), ("harmless", b'0', b"x")]);
        assert!(check(&bytes).unwrap_err().contains("unsafe path"));
        let link = record("linkpath", "/etc/shadow");
        let bytes = l.tar_with(&[("PaxHeader", b'x', &link), ("harmless", b'0', b"x")]);
        assert!(check(&bytes).unwrap_err().contains("link"));
    }
}
