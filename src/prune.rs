use crate::digest::Digest;
use crate::storage::{LayerLockResult, StorageRemove};
use anyhow::Context as _;
use std::collections::HashSet;

pub fn prune(storage: &StorageRemove) -> anyhow::Result<()> {
    let used_manifests = read_used_manifests(storage)?;
    let used_layers = read_used_layers(storage, &used_manifests)?;

    let removed_manifests = prune_manifests(storage, &used_manifests)?;
    let removed_layers = prune_layers(storage, &used_layers)?;
    cleanup_layer_locks(storage)?;

    eprintln!(
        "pruned {} manifests and {} layers",
        removed_manifests, removed_layers
    );

    Ok(())
}

fn read_used_manifests(storage: &StorageRemove) -> anyhow::Result<HashSet<Digest>> {
    storage
        .read_containers()?
        .map(|container| {
            let container = container.context("failed to read installed container name")?;
            storage
                .read_container_manifest_digest(&container)
                .with_context(|| {
                    format!(
                        "failed to read manifest digest for container `{}`",
                        container
                    )
                })
        })
        .collect()
}

fn read_used_layers(
    storage: &StorageRemove,
    used_manifests: &HashSet<Digest>,
) -> anyhow::Result<HashSet<Digest>> {
    let mut used_layers = HashSet::new();
    for manifest_digest in used_manifests {
        let manifest = storage
            .read_manifest(manifest_digest)
            .with_context(|| format!("failed to read used manifest {}", manifest_digest))?;
        used_layers.extend(manifest.layers.into_iter().map(|layer| layer.digest));
    }
    Ok(used_layers)
}

fn prune_manifests(
    storage: &StorageRemove,
    used_manifests: &HashSet<Digest>,
) -> anyhow::Result<usize> {
    let manifest_digests = storage
        .read_manifest_digests()?
        .map(|digest| digest.context("failed to read cached manifest digest"))
        .collect::<anyhow::Result<Vec<_>>>()?;

    manifest_digests
        .into_iter()
        .try_fold(0, |removed, manifest_digest| {
            if used_manifests.contains(&manifest_digest) {
                return Ok(removed);
            }

            storage
                .remove_manifest(&manifest_digest)
                .with_context(|| format!("failed to prune manifest {}", manifest_digest))?;
            Ok(removed + 1)
        })
}

fn prune_layers(storage: &StorageRemove, used_layers: &HashSet<Digest>) -> anyhow::Result<usize> {
    let layer_digests = storage
        .read_layer_digests()?
        .map(|digest| digest.context("failed to read cached layer digest"))
        .collect::<anyhow::Result<Vec<_>>>()?;

    layer_digests
        .into_iter()
        .try_fold(0, |removed, layer_digest| {
            if used_layers.contains(&layer_digest) {
                return Ok(removed);
            }

            match storage.lock_layer_for_prune(&layer_digest) {
                LayerLockResult::Acquired(layer_lock) => {
                    if let Err(error) = storage
                        .remove_layer(&layer_digest)
                        .with_context(|| format!("failed to prune layer {}", layer_digest))
                        .and_then(|_| layer_lock.remove_file())
                    {
                        eprintln!("failed to prune layer {}: {:#}", layer_digest, error);
                        return Ok(removed);
                    }
                    Ok(removed + 1)
                }
                LayerLockResult::Failed => {
                    eprintln!("failed to prune layer {}: layer is locked", layer_digest);
                    Ok(removed)
                }
                LayerLockResult::Error(error) => {
                    eprintln!("failed to prune layer {}: {:#}", layer_digest, error);
                    Ok(removed)
                }
            }
        })
}

fn cleanup_layer_locks(storage: &StorageRemove) -> anyhow::Result<()> {
    let lock_digests = storage
        .read_layer_lock_digests()?
        .map(|digest| digest.context("failed to read layer lock digest"))
        .collect::<anyhow::Result<Vec<_>>>()?;

    for layer_digest in lock_digests {
        if storage.get_layer_path(&layer_digest).is_some() {
            continue;
        }

        match storage.lock_layer_for_prune(&layer_digest) {
            LayerLockResult::Acquired(layer_lock) => {
                if let Err(error) = layer_lock
                    .remove_file()
                    .with_context(|| format!("failed to remove stale layer lock {}", layer_digest))
                {
                    eprintln!(
                        "failed to remove stale layer lock {}: {:#}",
                        layer_digest, error
                    );
                }
            }
            LayerLockResult::Failed => {}
            LayerLockResult::Error(error) => {
                eprintln!(
                    "failed to remove stale layer lock {}: {:#}",
                    layer_digest, error
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::tests::test_digest;
    use crate::storage::tests::{storage_in, storage_remove_in};
    use std::fs;
    use temp_dir::TempDir;

    #[test]
    fn prune_preserves_layers_for_active_container_manifest() {
        let active_manifest = test_digest("active-manifest");
        let unused_manifest = test_digest("unused-manifest");
        let active_layers = [
            test_digest("active-layer-one"),
            test_digest("active-layer-two"),
        ];
        let unused_layers = [
            test_digest("unused-layer-one"),
            test_digest("unused-layer-two"),
        ];

        let temp_dir = TempDir::new().unwrap();
        let storage = storage_remove_in(&temp_dir).unwrap();
        let storage_path = temp_dir.path().join("storage");
        let container_path = storage_path.join("containers").join("active-container");
        let manifests_path = storage_path.join("manifests");
        let layers_path = storage_path.join("layers");

        fs::create_dir_all(&container_path).unwrap();
        fs::write(
            container_path.join("manifest_digest"),
            active_manifest.to_string(),
        )
        .unwrap();
        fs::create_dir_all(&manifests_path).unwrap();
        fs::write(
            manifests_path.join(format!("{}.json", active_manifest)),
            format!(
                "{{\"schemaVersion\":2,\"layers\":[{}]}}",
                active_layers
                    .iter()
                    .map(|digest| format!(
                        "{{\"digest\":\"{}\",\"mediaType\":\"application/vnd.oci.image.layer.v1.tar\",\"size\":0}}",
                        digest
                    ))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        )
        .unwrap();
        fs::write(
            manifests_path.join(format!("{}.json", unused_manifest)),
            b"{\"schemaVersion\":2,\"layers\":[]}",
        )
        .unwrap();
        for digest in active_layers.iter().chain(unused_layers.iter()) {
            fs::create_dir_all(layers_path.join(digest.to_string())).unwrap();
        }

        prune(&storage).unwrap();

        assert!(
            manifests_path
                .join(format!("{}.json", active_manifest))
                .is_file()
        );
        assert!(
            !manifests_path
                .join(format!("{}.json", unused_manifest))
                .exists()
        );
        for digest in &active_layers {
            assert!(
                layers_path.join(digest.to_string()).is_dir(),
                "prune removed layer {} referenced by the active container manifest",
                digest
            );
        }
        for digest in &unused_layers {
            assert!(
                !layers_path.join(digest.to_string()).exists(),
                "prune retained unused layer {}",
                digest
            );
        }
    }

    #[test]
    fn prune_ignores_locked_layers() {
        let locked_layer_digests = [
            test_digest("locked-layer-one"),
            test_digest("locked-layer-two"),
        ];
        let free_layer_digests = [test_digest("free-layer-one"), test_digest("free-layer-two")];

        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        let layers_path = storage_path.join("layers");
        let layer_locks_path = storage_path.join("locks").join("layers");
        fs::create_dir_all(&layer_locks_path).unwrap();

        for digest in locked_layer_digests.iter().chain(free_layer_digests.iter()) {
            fs::create_dir_all(layers_path.join(digest.to_string())).unwrap();
        }

        // Hold shared layer locks like a running sandbox does, via the same
        // acquisition path `run` uses. The files keep the locks alive after
        // the Read-mode storage is dropped, so `prune` can run in-process.
        let storage = storage_in(&temp_dir).unwrap();
        let lock_files: Vec<_> = locked_layer_digests
            .iter()
            .map(|digest| storage.lock_layer_shared(digest).unwrap())
            .collect();
        drop(storage);

        let storage = storage_remove_in(&temp_dir).unwrap();
        prune(&storage).unwrap();

        assert_eq!(lock_files.len(), locked_layer_digests.len());
        for digest in &locked_layer_digests {
            assert!(
                layers_path.join(digest.to_string()).is_dir(),
                "prune removed locked layer {}",
                digest
            );
            assert!(
                layer_locks_path.join(digest.to_string()).is_file(),
                "prune removed active lock file for {}",
                digest
            );
        }
        for digest in &free_layer_digests {
            assert!(
                !layers_path.join(digest.to_string()).exists(),
                "prune retained unlocked layer {}",
                digest
            );
            assert!(
                !layer_locks_path.join(digest.to_string()).exists(),
                "prune retained lock file for unlocked layer {}",
                digest
            );
        }
    }
}
