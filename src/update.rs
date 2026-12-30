use crate::container::ContainerName;
use crate::fetch::RegistryClient;
use crate::storage::StorageMutable;
use anyhow::Context as _;
use std::collections::HashSet;

pub fn update(storage: &StorageMutable, containers: Vec<ContainerName>) -> anyhow::Result<()> {
    let mut containers: HashSet<_> = containers.into_iter().collect();

    if containers.is_empty() {
        for container in storage.read_containers()? {
            containers.insert(container.context("failed to read installed container name")?);
        }
    }

    let mut client = RegistryClient::new();

    for container in containers {
        storage.ensure_container_installed(&container)?;

        let reference = storage.read_container_reference(&container)?;
        let fetched_manifest = client
            .fetch_image(storage, &reference, false)
            .with_context(|| {
                format!(
                    "failed to update container `{}` from {}",
                    container, reference
                )
            })?;

        let current_manifest = storage.read_container_manifest_digest(&container)?;
        if current_manifest == fetched_manifest.digest {
            eprintln!(
                "{} is already up to date at {}",
                container, fetched_manifest.digest
            );
            continue;
        }

        storage
            .write_container_manifest_digest(&container, &fetched_manifest.digest)
            .with_context(|| {
                format!(
                    "failed to publish updated manifest for container `{}`",
                    container
                )
            })?;
        eprintln!(
            "updated {} from {} to {}",
            container, current_manifest, fetched_manifest.digest
        );
    }

    Ok(())
}
