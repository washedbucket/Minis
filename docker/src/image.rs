//! Images: layers (tar archives, as Docker and OCI images ship them) unpacked one over another into a root folder,
//! kept in a store by name. Unpacking refuses absolute paths, `..`, and writing through a symbolic link, so a
//! hostile layer cannot touch anything outside the root. OCI whiteouts (`.wh.name`, `.wh..wh..opq`) delete what
//! lower layers put there.

use extras::sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

/// Where images live: `$MINIS_HOME` or `~/.local/share/minis`.
pub fn store() -> PathBuf {
    std::env::var_os("MINIS_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into())).join(".local/share/minis")
    })
}

/// The store name for an image reference such as `nginx:1.27` or `ghcr.io/org/app@sha256:..`: the characters a
/// file name cannot hold become `-`, so a pulled image and a manifest that names it agree.
pub fn store_name(reference: &str) -> String {
    let name: String = reference
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    name.trim_start_matches(['.', '-']).to_string()
}

pub fn image_root(name: &str) -> io::Result<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\', '\0']) || name.starts_with('.') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{name:?} is not an image name")));
    }
    Ok(store().join("images").join(name).join("root"))
}

/// The path inside the root a tar entry names; `None` for paths that would leave it.
fn inside(root: &Path, name: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for part in Path::new(name.trim_start_matches("./")).components() {
        match part {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (out != root).then_some(out)
}

/// True when some folder between `root` and `path` is a symbolic link (writing there could leave the root).
fn through_link(root: &Path, path: &Path) -> bool {
    let mut at = root.to_path_buf();
    let Ok(rest) = path.strip_prefix(root) else { return true };
    let parts: Vec<_> = rest.components().collect();
    for part in &parts[..parts.len().saturating_sub(1)] {
        at.push(part);
        if fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

fn octal(field: &[u8]) -> u64 {
    field.iter().filter(|b| (b'0'..=b'7').contains(b)).fold(0, |n, b| n * 8 + (b - b'0') as u64)
}

fn text(field: &[u8]) -> String {
    String::from_utf8_lossy(&field[..field.iter().position(|b| *b == 0).unwrap_or(field.len())]).into_owned()
}

/// Unpacks one layer (an uncompressed tar) over `root`. Returns how many entries were written.
pub fn unpack(layer: &mut impl Read, root: &Path) -> io::Result<usize> {
    fs::create_dir_all(root)?;
    let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, m);
    let mut count = 0;
    let mut long_name: Option<String> = None;
    let mut long_link: Option<String> = None;
    loop {
        let mut header = [0u8; 512];
        if layer.read_exact(&mut header).is_err() || header.iter().all(|b| *b == 0) {
            return Ok(count);
        }
        let sum: u64 =
            header.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { *b as u64 }).sum();
        if sum != octal(&header[148..156]) {
            return Err(bad("a tar header's checksum does not match".into()));
        }
        let size = octal(&header[124..136]);
        let mut data = vec![0u8; size as usize];
        layer.read_exact(&mut data)?;
        let pad = (512 - size % 512) % 512;
        io::copy(&mut layer.take(pad), &mut io::sink())?;
        let kind = header[156];
        let mut name = text(&header[..100]);
        if &header[257..262] == b"ustar" && header[345] != 0 {
            name = format!("{}/{}", text(&header[345..500]), name);
        }
        let mut link = text(&header[157..257]);
        match kind {
            b'L' => {
                long_name = Some(text(&data));
                continue;
            }
            b'K' => {
                long_link = Some(text(&data));
                continue;
            }
            b'x' => {
                // PAX records: "length key=value\n".
                for record in String::from_utf8_lossy(&data).lines() {
                    if let Some((_, kv)) = record.split_once(' ') {
                        match kv.split_once('=') {
                            Some(("path", v)) => long_name = Some(v.to_string()),
                            Some(("linkpath", v)) => long_link = Some(v.to_string()),
                            _ => {}
                        }
                    }
                }
                continue;
            }
            b'g' => continue,
            _ => {}
        }
        if let Some(n) = long_name.take() {
            name = n;
        }
        if let Some(l) = long_link.take() {
            link = l;
        }
        let Some(path) = inside(root, &name) else { continue };
        if through_link(root, &path) {
            return Err(bad(format!("{name} would be written through a symbolic link")));
        }
        let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if file_name == ".wh..wh..opq" {
            if let Some(dir) = path.parent() {
                for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                    let p = entry.path();
                    let _ = if p.is_dir() && !p.is_symlink() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
                }
            }
            continue;
        }
        if let Some(hidden) = file_name.strip_prefix(".wh.") {
            let gone = path.with_file_name(hidden);
            let _ =
                if gone.is_dir() && !gone.is_symlink() { fs::remove_dir_all(&gone) } else { fs::remove_file(&gone) };
            continue;
        }
        #[cfg(unix)]
        let mode = octal(&header[100..108]) as u32 & 0o7777 & !0o6000;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // A later layer may replace a file with another kind of entry.
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir() || kind != b'5') {
            let _ = fs::remove_file(&path);
        }
        match kind {
            b'5' => fs::create_dir_all(&path)?,
            b'2' => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(&link, &path)?;
            }
            b'1' => {
                // A hard link must point inside the root too.
                let target = inside(root, &link).ok_or_else(|| bad(format!("{name} links outside the image")))?;
                if through_link(root, &target) {
                    return Err(bad(format!("{name} links through a symbolic link")));
                }
                fs::hard_link(&target, &path)?;
            }
            b'0' | 0 | b'7' => fs::write(&path, &data)?,
            // Devices, fifos: not created; a container gets its own /dev.
            _ => continue,
        }
        #[cfg(unix)]
        if kind != b'2' {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
        count += 1;
    }
}

/// Imports an image from layer files (bottom first) into the store; returns its root and a digest of the layers.
pub fn import(name: &str, layers: &[PathBuf]) -> io::Result<(PathBuf, String)> {
    let root = image_root(name)?;
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    let mut digest = Sha256::new();
    for layer in layers {
        let bytes = fs::read(layer)?;
        digest.update(&bytes);
        // Registries ship layers gzip-compressed; a plain tar is read as it is.
        if bytes.starts_with(&[0x1f, 0x8b]) {
            unpack(&mut extras::flate::read::GzDecoder::new(bytes.as_slice()), &root)?;
        } else {
            unpack(&mut bytes.as_slice(), &root)?;
        }
    }
    let digest: String = digest.finalize().iter().map(|b| format!("{b:02x}")).collect();
    fs::write(root.with_file_name("digest"), &digest)?;
    Ok((root, digest))
}

/// What an image says about running it: the environment, the command, the working folder, the user and the ports
/// and volumes it declares. Pulled images bring it from the registry; built images get it from the Dockerfile.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ImageConfig {
    /// `NAME=value`, as Docker lists them.
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub workdir: String,
    pub user: String,
    pub exposed: Vec<u16>,
    pub volumes: Vec<String>,
}

impl ImageConfig {
    /// The `config` object of an OCI or Docker image configuration.
    pub fn from_oci(config: &serde_json::Value) -> ImageConfig {
        let strings = |key: &str| -> Vec<String> {
            config[key].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_string).collect()
        };
        let keys = |key: &str| -> Vec<String> {
            config[key].as_object().into_iter().flat_map(|o| o.keys().cloned()).collect()
        };
        ImageConfig {
            env: strings("Env"),
            entrypoint: strings("Entrypoint"),
            cmd: strings("Cmd"),
            workdir: config["WorkingDir"].as_str().unwrap_or("").to_string(),
            user: config["User"].as_str().unwrap_or("").to_string(),
            exposed: keys("ExposedPorts").iter().filter_map(|k| k.split('/').next()?.parse().ok()).collect(),
            volumes: keys("Volumes"),
        }
    }
}

fn config_path(name: &str) -> io::Result<PathBuf> {
    Ok(image_root(name)?.with_file_name("config.json"))
}

/// The configuration kept with the image `name`; empty when there is none.
pub fn load_config(name: &str) -> ImageConfig {
    config_path(name)
        .ok()
        .and_then(|p| fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_config(name: &str, config: &ImageConfig) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
    fs::write(config_path(name)?, json)
}

/// `spec` with what the image says filled in where the container says nothing: the entrypoint and command, the
/// working folder, and the image's environment under the container's own.
pub fn with_config(spec: &crate::spec::Container) -> crate::spec::Container {
    let mut out = spec.clone();
    if Path::new(&spec.image).is_absolute() {
        return out;
    }
    let config = load_config(&spec.image);
    if out.command.is_empty() {
        out.command = config.entrypoint.iter().chain(config.cmd.iter()).cloned().collect();
    }
    if out.workdir.is_empty() {
        out.workdir = config.workdir.clone();
    }
    let mut env: std::collections::BTreeMap<String, String> =
        config.env.iter().filter_map(|e| e.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    env.extend(out.env);
    out.env = env;
    out
}
