use crate::container::ContainerName;
use crate::digest::Digest;
use crate::fetch::RegistryClient;
use crate::reference::Specifier;
use crate::storage::StorageMutable;
use anyhow::Context as _;

pub fn switch(
    storage: &StorageMutable,
    container: &ContainerName,
    digest: &Digest,
) -> anyhow::Result<()> {
    storage.ensure_container_installed(container)?;

    let mut reference = storage
        .read_container_reference(container)
        .with_context(|| format!("failed to read reference for container `{}`", container))?;
    reference.specifier = Specifier::Digest(digest.clone());

    let fetched_manifest = RegistryClient::new()
        .fetch_image(storage, &reference, false)
        .with_context(|| {
            format!(
                "failed to fetch manifest {} for container `{}`",
                reference.specifier.as_string(),
                container
            )
        })?;
    storage
        .write_container_manifest_digest(container, &fetched_manifest.digest)
        .with_context(|| {
            format!(
                "failed to publish switched manifest for container `{}`",
                container
            )
        })?;

    eprintln!("switched {} to {}", container, fetched_manifest.digest);

    Ok(())
}
