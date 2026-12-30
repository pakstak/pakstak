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
                os_matches(env::consts::OS, &platform.os)
                    && arch_matches(env::consts::ARCH, &platform.architecture)
            }
            None => false,
        }
    }
}

// Entry names accepted per host platform: OCI image-spec defers platform names to
// Go's GOOS/GOARCH lists (image-spec/config.md); host names are Rust's env::consts::OS/ARCH.
fn os_matches(host_os: &str, entry_os: &str) -> bool {
    let options: &[&str] = match host_os {
        "macos" => &["macos", "darwin"],
        _ => &[host_os],
    };
    options.contains(&entry_os)
}

fn arch_matches(host_arch: &str, entry_arch: &str) -> bool {
    let options: &[&str] = match host_arch {
        "x86_64" => &["x86_64", "amd64", "x86-64"],
        "x86" => &["x86", "386", "i386", "i686"],
        "aarch64" => &["aarch64", "arm64"],
        "loongarch64" => &["loongarch64", "loong64"],
        "powerpc64" if cfg!(target_endian = "little") => &["powerpc64", "ppc64le"],
        "powerpc64" => &["powerpc64", "ppc64"],
        "mips" if cfg!(target_endian = "little") => &["mips", "mipsle"],
        "mips64" if cfg!(target_endian = "little") => &["mips64", "mips64le"],
        _ => &[host_arch],
    };
    options.contains(&entry_arch)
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
