//! Pulling images from a registry (Docker Hub, the GitHub Container Registry or any server that speaks the OCI
//! distribution API) with the Cascade network stack: the manifest for this machine's architecture, the image
//! configuration, then each layer, whose SHA-256 is checked against the digest the manifest names before it is
//! unpacked into the store.

use crate::image::{self, ImageConfig};
use extras::sha2::{Digest, Sha256};
use netwrd::client::{Client, Options, Response};
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

const MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_HUB: &str = "registry-1.docker.io";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    /// A tag, or a digest such as `sha256:...`.
    pub tag: String,
}

/// Splits `nginx`, `rust:1-bookworm`, `ghcr.io/org/app:v1` or `app@sha256:...` into registry, repository and tag.
pub fn parse_reference(text: &str) -> Result<Reference, String> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return Err(format!("{text:?} is not an image reference"));
    }
    let (name, tag) = match text.split_once('@') {
        Some((n, d)) => (n, d.to_string()),
        None => {
            let last = text.rfind('/').map_or(0, |i| i + 1);
            match text[last..].rfind(':') {
                Some(i) => (&text[..last + i], text[last + i + 1..].to_string()),
                None => (text, "latest".to_string()),
            }
        }
    };
    let (registry, repository) = match name.split_once('/') {
        Some((first, rest)) if first.contains('.') || first.contains(':') || first == "localhost" => {
            (first.to_string(), rest.to_string())
        }
        _ => (DOCKER_HUB.to_string(), name.to_string()),
    };
    let registry =
        if matches!(registry.as_str(), "docker.io" | "index.docker.io") { DOCKER_HUB.to_string() } else { registry };
    let repository =
        if registry == DOCKER_HUB && !repository.contains('/') { format!("library/{repository}") } else { repository };
    if repository.is_empty() || tag.is_empty() {
        return Err(format!("{text:?} is not an image reference"));
    }
    Ok(Reference { registry, repository, tag })
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "arm" => "arm",
        "riscv64" => "riscv64",
        "s390x" => "s390x",
        "powerpc64" => "ppc64le",
        _ => "amd64",
    }
}

struct Registry {
    client: Client,
    reference: Reference,
    token: Option<String>,
}

fn client_for(host: &str) -> Client {
    let local = host.starts_with("localhost") || host.starts_with("127.") || host.starts_with("[::1]");
    let policy = netwrd::Policy { mode: netwrd::Mode::Allow, block_trackers: false, ..Default::default() };
    let destination = if local { netwrd::Destination::Loopback } else { netwrd::Destination::Public };
    Client::new(
        policy,
        destination,
        Options { read_timeout: Duration::from_secs(300), redirects: 0, ..Default::default() },
    )
}

fn quoted(challenge: &str, key: &str) -> Option<String> {
    let at = challenge.find(&format!("{key}=\""))? + key.len() + 2;
    let end = challenge[at..].find('"')?;
    Some(challenge[at..at + end].to_string())
}

impl Registry {
    fn base(&self) -> String {
        let scheme = if self.reference.registry.starts_with("localhost") || self.reference.registry.starts_with("127.")
        {
            "http"
        } else {
            "https"
        };
        format!("{scheme}://{}/v2/{}", self.reference.registry, self.reference.repository)
    }

    async fn authenticate(&self, challenge: &str) -> Result<String, String> {
        let realm = quoted(challenge, "realm").ok_or("the registry asked for a login it did not describe")?;
        let mut url = format!("{realm}?");
        if let Some(service) = quoted(challenge, "service") {
            url.push_str(&format!("service={service}&"));
        }
        let scope =
            quoted(challenge, "scope").unwrap_or_else(|| format!("repository:{}:pull", self.reference.repository));
        url.push_str(&format!("scope={scope}"));
        let response = self.client.get(&url).send().await.map_err(|e| e.to_string())?;
        let body =
            response.success().await.map_err(|e| e.to_string())?.json(1 << 20).await.map_err(|e| e.to_string())?;
        body["token"]
            .as_str()
            .or_else(|| body["access_token"].as_str())
            .map(str::to_string)
            .ok_or_else(|| "the registry sent no token".into())
    }

    /// A GET that answers a login challenge once and follows redirects by hand: a blob moves to a storage host,
    /// which must not receive the registry's token.
    async fn get(&mut self, url: &str, accept: &str) -> Result<Response, String> {
        let mut target = url.to_string();
        for hop in 0..6 {
            let mut request = self.client.get(&target).header("accept", accept);
            if hop == 0
                && let Some(token) = &self.token
            {
                request = request.bearer(token);
            }
            let response = request.send().await.map_err(|e| format!("{target}: {e}"))?;
            if response.status == 401 && hop == 0 && self.token.is_none() {
                let challenge = response.headers.get("www-authenticate").unwrap_or("").to_string();
                response.discard().await;
                self.token = Some(self.authenticate(&challenge).await?);
                return Box::pin(self.get(url, accept)).await;
            }
            if (300..400).contains(&response.status) {
                let location = response.headers.get("location").ok_or("a redirect without a location")?.to_string();
                response.discard().await;
                target = if location.starts_with("http") {
                    location
                } else {
                    let scheme_end = target.find("://").map_or(0, |i| i + 3);
                    let host_end = target[scheme_end..].find('/').map_or(target.len(), |i| scheme_end + i);
                    format!("{}{location}", &target[..host_end])
                };
                continue;
            }
            return response.success().await.map_err(|e| format!("{target}: {e}"));
        }
        Err(format!("too many redirects for {url}"))
    }

    async fn json(&mut self, path: &str, accept: &str) -> Result<Value, String> {
        let url = format!("{}/{path}", self.base());
        self.get(&url, accept).await?.json(8 << 20).await.map_err(|e| e.to_string())
    }

    async fn blob(&mut self, digest: &str, to: &std::path::Path) -> Result<(), String> {
        let url = format!("{}/blobs/{digest}", self.base());
        let mut response = self.get(&url, "*/*").await?;
        let mut file = std::fs::File::create(to).map_err(|e| e.to_string())?;
        let mut hash = Sha256::new();
        while let Some(chunk) = response.body.chunk().await.map_err(|e| e.to_string())? {
            hash.update(&chunk);
            file.write_all(&chunk).map_err(|e| e.to_string())?;
        }
        let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let want = digest.strip_prefix("sha256:").ok_or_else(|| format!("{digest} is not a sha256 digest"))?;
        if got != want {
            return Err(format!("the layer {digest} arrived as sha256:{got}"));
        }
        Ok(())
    }
}

/// What a pull brought: the image's root folder, how many layers and how many bytes came down.
pub struct Pulled {
    pub root: PathBuf,
    pub layers: usize,
    pub bytes: u64,
}

async fn pull_async(reference: &str) -> Result<Pulled, String> {
    let parsed = parse_reference(reference)?;
    let mut registry = Registry { client: client_for(&parsed.registry), reference: parsed.clone(), token: None };
    let mut manifest = registry.json(&format!("manifests/{}", parsed.tag), MANIFESTS).await?;
    if let Some(list) = manifest["manifests"].as_array() {
        let wanted = list
            .iter()
            .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == arch())
            .and_then(|m| m["digest"].as_str())
            .ok_or_else(|| format!("{reference} has no build for linux/{}", arch()))?
            .to_string();
        manifest = registry.json(&format!("manifests/{wanted}"), MANIFESTS).await?;
    }
    let config_digest = manifest["config"]["digest"].as_str().ok_or("the manifest names no configuration")?.to_string();
    let config = registry.json(&format!("blobs/{config_digest}"), "application/json").await?;
    let layers: Vec<String> = manifest["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["digest"].as_str())
        .map(str::to_string)
        .collect();
    if layers.is_empty() {
        return Err(format!("{reference} has no layers"));
    }
    let tmp = image::store().join("tmp").join(format!("pull-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut bytes = 0;
    for (i, digest) in layers.iter().enumerate() {
        let path = tmp.join(format!("layer-{i}"));
        registry.blob(digest, &path).await?;
        bytes += std::fs::metadata(&path).map_or(0, |m| m.len());
        files.push(path);
    }
    let name = image::store_name(reference);
    let result = image::import(&name, &files).map_err(|e| e.to_string());
    let _ = std::fs::remove_dir_all(&tmp);
    let (root, _) = result?;
    image::save_config(&name, &ImageConfig::from_oci(&config["config"])).map_err(|e| e.to_string())?;
    Ok(Pulled { root, layers: files.len(), bytes })
}

/// Pulls `reference` into the store under `image::store_name(reference)` and says what came down. Blocks.
pub fn pull(reference: &str) -> Result<Pulled, String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(pull_async(reference))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_split_into_registry_repository_and_tag() {
        let r = parse_reference("rust:1-bookworm").unwrap();
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str(), r.tag.as_str()),
            (DOCKER_HUB, "library/rust", "1-bookworm")
        );
        let r = parse_reference("ghcr.io/org/app:v1").unwrap();
        assert_eq!((r.registry.as_str(), r.repository.as_str(), r.tag.as_str()), ("ghcr.io", "org/app", "v1"));
        let r = parse_reference("localhost:5000/app").unwrap();
        assert_eq!((r.registry.as_str(), r.repository.as_str(), r.tag.as_str()), ("localhost:5000", "app", "latest"));
        let r = parse_reference("user/app@sha256:abc").unwrap();
        assert_eq!((r.repository.as_str(), r.tag.as_str()), ("user/app", "sha256:abc"));
        assert!(parse_reference("").is_err());
    }

    #[test]
    fn a_login_challenge_is_read() {
        let c = "Bearer realm=\"https://auth.docker.io/token\",service=\"registry.docker.io\",scope=\"repository:library/rust:pull\"";
        assert_eq!(quoted(c, "realm").as_deref(), Some("https://auth.docker.io/token"));
        assert_eq!(quoted(c, "service").as_deref(), Some("registry.docker.io"));
        assert_eq!(quoted(c, "scope").as_deref(), Some("repository:library/rust:pull"));
    }
}
