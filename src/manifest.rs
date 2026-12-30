use crate::digest::Digest;
use serde::Deserialize;
use std::env;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageManifest {
    pub schema_version: u32,
    pub layers: Vec<Descriptor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageIndex {
    pub manifests: Vec<Descriptor>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub digest: Digest,
    pub media_type: String,
    pub size: u64,
    pub platform: Option<Platform>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Platform {
    pub architecture: String,
    pub os: String,
}

pub struct FetchedManifest {
    pub manifest: ImageManifest,
    pub bytes: Vec<u8>,
    pub digest: Digest,
}

impl Descriptor {
    pub fn matches_current_platform(&self) -> bool {
        match &self.platform {
            Some(platform) => {
                platform.os == env::consts::OS && platform.architecture == normalized_arch()
            }
            None => false,
        }
    }
}

fn normalized_arch() -> &'static str {
    match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_with_valid_layer_digest_parses() {
        let digest = crate::digest::tests::test_digest("layer");
        let json = format!(
            "{{\"schemaVersion\":2,\"layers\":[{{\"digest\":\"{}\",\"mediaType\":\"application/vnd.oci.image.layer.v1.tar\",\"size\":0}}]}}",
            digest
        );
        let manifest: ImageManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(manifest.layers[0].digest, digest);
    }
}
