use crate::fetch::RegistryClient;
use crate::reference::Specifier;
use crate::storage::StorageMutable;
use anyhow::Context as _;

pub fn switch(storage: &StorageMutable, container: &str, digest: &str) -> anyhow::Result<()> {
    storage.ensure_container_installed(container)?;

    let mut reference = storage
        .read_container_reference(container)
        .with_context(|| format!("failed to read reference for container `{}`", container))?;
    reference.specifier = Specifier::Digest(digest.to_owned());

    RegistryClient::new()
        .fetch_image(storage, &reference, false)
        .with_context(|| {
            format!(
                "failed to fetch manifest {} for container `{}`",
                digest, container
            )
        })?;
    storage
        .write_container_manifest_digest(container, digest)
        .with_context(|| {
            format!(
                "failed to publish switched manifest for container `{}`",
                container
            )
        })?;

    eprintln!("switched {} to {}", container, digest);

    Ok(())
}
