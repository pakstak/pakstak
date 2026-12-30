use crate::digest::Digest;
use crate::storage::{LayerLockResult, StorageMutable};
use anyhow::Context as _;
use std::collections::HashSet;

pub fn prune(storage: &StorageMutable) -> anyhow::Result<()> {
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

fn read_used_manifests(storage: &StorageMutable) -> anyhow::Result<HashSet<Digest>> {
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
    storage: &StorageMutable,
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
    storage: &StorageMutable,
    used_manifests: &HashSet<Digest>,
) -> anyhow::Result<usize> {
    storage
        .read_manifest_digests()?
        .try_fold(0, |removed, manifest_digest| {
            let manifest_digest =
                manifest_digest.context("failed to read cached manifest digest")?;
            if used_manifests.contains(&manifest_digest) {
                return Ok(removed);
            }

            storage
                .remove_manifest(&manifest_digest)
                .with_context(|| format!("failed to prune manifest {}", manifest_digest))?;
            Ok(removed + 1)
        })
}

fn prune_layers(storage: &StorageMutable, used_layers: &HashSet<Digest>) -> anyhow::Result<usize> {
    storage
        .read_layer_digests()?
        .try_fold(0, |removed, layer_digest| {
            let layer_digest = layer_digest.context("failed to read cached layer digest")?;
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

fn cleanup_layer_locks(storage: &StorageMutable) -> anyhow::Result<()> {
    for layer_digest in storage.read_layer_lock_digests()? {
        let layer_digest = layer_digest.context("failed to read layer lock digest")?;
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
    use crate::storage::tests::storage_mutable_in;
    use std::fs::{self, OpenOptions};
    use std::os::unix::io::AsRawFd;
    use std::path::PathBuf;
    use std::process::Command;
    use temp_dir::TempDir;

    const STORAGE_ENV: &str = "PAKSTAK_PRUNE_LOCK_TEST_STORAGE";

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
        let storage = storage_mutable_in(&temp_dir).unwrap();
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

        let lock = libc::flock {
            l_type: libc::F_RDLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        let lock_files: Vec<_> = locked_layer_digests
            .iter()
            .map(|digest| {
                let lock_file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(layer_locks_path.join(digest.to_string()))
                    .unwrap();
                assert_eq!(
                    unsafe { libc::fcntl(lock_file.as_raw_fd(), libc::F_SETLK, &lock) },
                    0
                );
                lock_file
            })
            .collect();

        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("prune::tests::prune_locked_layers_child")
            .arg("--ignored")
            .env(STORAGE_ENV, temp_dir.path())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "child test failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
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

    #[test]
    #[ignore = "helper test run by prune_ignores_locked_layers"]
    fn prune_locked_layers_child() {
        let Some(storage_parent) = std::env::var_os(STORAGE_ENV) else {
            return;
        };
        let storage = storage_mutable_in(PathBuf::from(storage_parent)).unwrap();

        prune(&storage).unwrap();
    }
}
