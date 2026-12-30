use crate::container::ContainerName;
use crate::fetch::RegistryClient;
use crate::reference::Reference;
use crate::storage::StorageMutable;
use anyhow::Context as _;

pub fn install(
    storage: &StorageMutable,
    container: &ContainerName,
    reference: &Reference,
) -> anyhow::Result<()> {
    if storage.is_container_taken(container) {
        anyhow::bail!("container `{}` already exists", container);
    }

    let fetched_manifest = RegistryClient::new().fetch_image(storage, reference, false)?;

    storage
        .write_container(container, &fetched_manifest.digest, reference)
        .with_context(|| format!("failed to publish container `{}`", container))?;

    eprintln!(
        "installed {} as {} with manifest {}",
        reference, container, fetched_manifest.digest
    );

    Ok(())
}
