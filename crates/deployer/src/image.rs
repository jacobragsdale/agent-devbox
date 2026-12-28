//! An app's image: the template's shared runtime image with one more layer on top. Only the
//! app's own files are new, so a release is a few hundred kilobytes to store and to pull.
//!
//! Nothing here runs anything: it reads and writes the files of an OCI image layout.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const LAYER_TYPE: &str = "application/vnd.oci.image.layer.v1.tar";
/// Manifests and configs are a few kilobytes.
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The path of a blob in a layout, from a digest that came out of a manifest.
fn blob(digest: &Value) -> Result<String> {
    let digest = digest.as_str().context("a digest is missing")?;
    let hex = digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .with_context(|| format!("{digest:?} is not a SHA-256 digest"))?;
    Ok(format!("blobs/sha256/{hex}"))
}

fn read_json(path: &Path) -> Result<Value> {
    let size = path
        .metadata()
        .with_context(|| format!("read {}", path.display()))?
        .len();
    if size > MAX_JSON_BYTES {
        bail!("{} is too large", path.display());
    }
    serde_json::from_slice(&std::fs::read(path)?)
        .with_context(|| format!("read {}", path.display()))
}

/// True for `a/b.txt`: no root, no `..`, no `.`, no backslash, no control character.
pub fn is_plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 240
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !path.contains("//")
        && !path.ends_with('/')
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        && !path.split('/').any(|part| part == ".")
}

fn header(size: u64, mode: u32, kind: tar::EntryType, mtime: u64) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_size(size);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(mtime);
    header.set_entry_type(kind);
    header
}

/// A layer with `files`, owned by root and writable by nobody else. `mtime` must differ
/// between releases: a browser is told that a page is unchanged by its time and size.
pub fn layer(files: &BTreeMap<String, Vec<u8>>, mtime: u64) -> Result<Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut folders = std::collections::BTreeSet::new();
    for path in files.keys() {
        if !is_plain_path(path) {
            bail!("{path:?} cannot be a path in an image");
        }
        for (at, _) in path.match_indices('/') {
            folders.insert(&path[..=at]);
        }
    }
    for folder in folders {
        let mut header = header(0, 0o755, tar::EntryType::Directory, mtime);
        tar.append_data(&mut header, folder, std::io::empty())?;
    }
    for (path, bytes) in files {
        let mut header = header(bytes.len() as u64, 0o644, tar::EntryType::Regular, mtime);
        tar.append_data(&mut header, path, bytes.as_slice())?;
    }
    Ok(tar.into_inner()?)
}

/// Writes the image in the OCI layout `base`, with `layer` added, as an OCI archive to `out`.
pub fn add_layer(
    base: &Path,
    layer: &[u8],
    labels: &BTreeMap<String, String>,
    created: &str,
    out: &Path,
) -> Result<()> {
    let index = read_json(&base.join("index.json"))?;
    let manifests = index["manifests"].as_array().map_or(&[][..], Vec::as_slice);
    let [entry] = manifests else {
        bail!(
            "the runtime image must be one image, not {}",
            manifests.len()
        );
    };
    let mut manifest = read_json(&base.join(blob(&entry["digest"])?))?;
    let mut config = read_json(&base.join(blob(&manifest["config"]["digest"])?))?;

    let layer_digest = sha256(layer);
    let diff_ids = config["rootfs"]["diff_ids"]
        .as_array_mut()
        .context("the runtime image has no layers")?;
    // An uncompressed layer has one digest for both.
    diff_ids.push(json!(format!("sha256:{layer_digest}")));
    if let Some(history) = config["history"].as_array_mut() {
        history.push(json!({"created": created, "created_by": "agent-devbox-deployer: app"}));
    }
    config["created"] = json!(created);
    for (key, value) in labels {
        config["config"]["Labels"][key] = json!(value);
    }
    let config = serde_json::to_vec(&config)?;

    let base_layers = manifest["layers"]
        .as_array_mut()
        .context("the runtime image has no layers")?;
    let mut copied = Vec::new();
    for l in base_layers.iter() {
        copied.push(blob(&l["digest"])?);
    }
    base_layers.push(json!({
        "mediaType": LAYER_TYPE, "digest": format!("sha256:{layer_digest}"), "size": layer.len(),
    }));
    manifest["mediaType"] = json!(MANIFEST_TYPE);
    manifest["config"]["digest"] = json!(format!("sha256:{}", sha256(&config)));
    manifest["config"]["size"] = json!(config.len());
    let manifest = serde_json::to_vec(&manifest)?;
    let index = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": MANIFEST_TYPE,
            "digest": format!("sha256:{}", sha256(&manifest)),
            "size": manifest.len(),
        }],
    }))?;

    let mut tar = tar::Builder::new(std::io::BufWriter::new(File::create(out)?));
    // skopeo gives a folder that is not listed to root, which only root may do.
    for path in ["blobs/", "blobs/sha256/"] {
        let mut header = header(0, 0o755, tar::EntryType::Directory, 0);
        tar.append_data(&mut header, path, std::io::empty())?;
    }
    let mut add = |path: &str, bytes: &[u8]| {
        let mut header = header(bytes.len() as u64, 0o644, tar::EntryType::Regular, 0);
        tar.append_data(&mut header, path, bytes)
    };
    add("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    add("index.json", &index)?;
    for bytes in [&manifest[..], &config, layer] {
        add(&format!("blobs/sha256/{}", sha256(bytes)), bytes)?;
    }
    copied.sort();
    copied.dedup();
    for path in copied {
        let file = File::open(base.join(&path)).with_context(|| format!("open {path}"))?;
        let mut header = header(file.metadata()?.len(), 0o644, tar::EntryType::Regular, 0);
        tar.append_data(&mut header, &path, file)?;
    }
    tar.into_inner()?.flush()?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read;

    /// An image of one layer, as `skopeo copy docker://... oci:<dir>` leaves it.
    pub(crate) fn write_base(dir: &Path) -> Result<()> {
        let blobs = dir.join("blobs/sha256");
        std::fs::create_dir_all(&blobs)?;
        let put = |bytes: &[u8]| -> Result<String> {
            let digest = sha256(bytes);
            std::fs::write(blobs.join(&digest), bytes)?;
            Ok(format!("sha256:{digest}"))
        };
        let layer = put(b"base layer")?;
        let config = json!({
            "architecture": "amd64", "os": "linux",
            "config": {"User": "10001:10001", "Cmd": ["serve"], "Labels": {"kept": "yes"}},
            "rootfs": {"type": "layers", "diff_ids": ["sha256:base"]},
            "history": [{"created_by": "base"}],
        });
        let config = serde_json::to_vec(&config)?;
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": put(&config)?, "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer, "size": 10}],
        }))?;
        let index = json!({"schemaVersion": 2, "manifests": [{"digest": put(&manifest)?, "size": manifest.len()}]});
        std::fs::write(dir.join("index.json"), serde_json::to_vec(&index)?)?;
        Ok(())
    }

    /// Every file of an archive.
    pub(crate) fn unpack(raw: &[u8]) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in tar::Archive::new(raw).entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_str().unwrap().to_string();
            // Each folder is listed, and before what is in it.
            if let Some((folder, _)) = path.trim_end_matches('/').rsplit_once('/') {
                assert!(files.contains_key(&format!("{folder}/")), "{path}");
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            assert_eq!(entry.header().uid().unwrap(), 0);
            assert_eq!(entry.header().mode().unwrap() & 0o022, 0, "{path}");
            files.insert(path, bytes);
        }
        files
    }

    #[test]
    fn an_app_is_one_layer_on_the_shared_image() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        write_base(&base).unwrap();
        let files = BTreeMap::from([("app/backend/app/main.py".to_string(), b"app".to_vec())]);
        let layer = layer(&files, 1_800_000_000).unwrap();
        assert_eq!(
            unpack(&layer).keys().collect::<Vec<_>>(),
            [
                "app/",
                "app/backend/",
                "app/backend/app/",
                "app/backend/app/main.py"
            ]
        );
        let out = dir.path().join("image.tar");
        let labels = BTreeMap::from([("io.agent-devbox.app-id".to_string(), "a1".to_string())]);
        add_layer(&base, &layer, &labels, "2026-01-01T00:00:00Z", &out).unwrap();

        let image = unpack(&std::fs::read(&out).unwrap());
        let json = |path: &str| serde_json::from_slice::<Value>(&image[path]).unwrap();
        for (path, bytes) in &image {
            let name = path.strip_prefix("blobs/sha256/");
            if let Some(name) = name.filter(|n| !n.is_empty()) {
                assert_eq!(name, sha256(bytes));
            }
        }
        let manifest = json(&blob(&json("index.json")["manifests"][0]["digest"]).unwrap());
        let layers = manifest["layers"].as_array().unwrap();
        assert_eq!(layers.len(), 2);
        assert_eq!(image[&blob(&layers[0]["digest"]).unwrap()], b"base layer");
        assert_eq!(image[&blob(&layers[1]["digest"]).unwrap()], layer);
        let config = json(&blob(&manifest["config"]["digest"]).unwrap());
        assert_eq!(config["rootfs"]["diff_ids"][1], layers[1]["digest"]);
        assert_eq!(config["config"]["User"], "10001:10001");
        assert_eq!(config["config"]["Labels"]["kept"], "yes");
        assert_eq!(config["config"]["Labels"]["io.agent-devbox.app-id"], "a1");
    }

    #[test]
    fn a_path_cannot_leave_the_app() {
        for bad in [
            "../x",
            "/etc/passwd",
            "a/../b",
            "a//b",
            "a/",
            "",
            "a\\b",
            "./a",
            "a/./b",
            "a\nb",
        ] {
            assert!(!is_plain_path(bad), "{bad:?}");
            assert!(layer(&BTreeMap::from([(bad.to_string(), vec![])]), 1).is_err());
        }
        assert!(is_plain_path("assets/index-1a2b.js"));
    }
}
