use crate::container::ContainerName;
use crate::manifest::Descriptor;
use crate::storage::Storage;
use anyhow::{Context as _, bail};
use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub fn run(
    storage: &Storage,
    containers: Vec<ContainerName>,
    command: Vec<String>,
) -> anyhow::Result<()> {
    let (mut bwrap, _layer_locks) = build_bwrap_command(storage, containers, command)?;

    Err(bwrap.exec()).context("failed to replace process with bwrap")
}

fn build_bwrap_command(
    storage: &Storage,
    containers: Vec<ContainerName>,
    command: Vec<String>,
) -> anyhow::Result<(Command, Vec<File>)> {
    if containers.is_empty() {
        bail!("at least one container required");
    }

    if command.is_empty() {
        bail!("command cannot be empty");
    }

    let layers = read_stacked_layers(storage, &containers)?;

    let mut bwrap = Command::new("bwrap");

    // Unsharing PID namespace is required for the layer locks:
    // bwrap's reaper holds those fds as PID 1 of
    // the sandbox PID namespace, so killing it makes the kernel kill every
    // sandbox process, and orphaned sandbox processes reparent to it, keeping
    // its wait alive until the namespace is empty (daemonized payloads
    // included). With a shared PID namespace the reaper would be an ordinary
    // process: killing it would release the locks while a reparented payload
    // keeps running.
    //
    // Other namespaces unshared as a safe default.
    bwrap.arg("--clearenv").arg("--unshare-all");

    let get_layer_path = |layer: &Descriptor| {
        storage
            .get_layer_path(&layer.digest)
            .with_context(|| format!("layer {} is missing; install the image first", layer.digest))
    };

    // Shared flock per layer lock file, handed to `bwrap` as --sync-fd so the
    // lock survives exec and lasts until sandbox exit (full rationale in the
    // storage.rs top comment). CLOEXEC must be cleared for that, and the
    // files must be kept alive until exec.
    let mut layer_locks = Vec::new();
    for layer in &layers {
        let file = storage.lock_layer_shared(&layer.digest)?;
        let fd = file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags == -1 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!("failed to get flags on layer lock for {}", layer.digest)
            });
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error()).with_context(|| {
                format!("failed to clear CLOEXEC on layer lock for {}", layer.digest)
            });
        }
        bwrap.arg("--sync-fd").arg(fd.to_string());
        layer_locks.push(file);
    }

    match layers.len() {
        0 => bail!("selected containers have no layers"),
        1 => {
            bwrap
                .arg("--ro-bind")
                .arg(get_layer_path(&layers[0])?)
                .arg("/");
        }
        _ => {
            for layer in &layers {
                bwrap.arg("--overlay-src").arg(get_layer_path(layer)?);
            }
            bwrap.arg("--ro-overlay").arg("/");
        }
    }

    bwrap
        .arg("--proc")
        .arg("/proc")
        .arg("--dev")
        .arg("/dev")
        .arg("--tmpfs")
        .arg("/tmp");

    bwrap.args(command);

    Ok((bwrap, layer_locks))
}

fn read_stacked_layers(
    storage: &Storage,
    containers: &[ContainerName],
) -> anyhow::Result<Vec<Descriptor>> {
    let mut layers = Vec::new();

    for container in containers {
        storage.ensure_container_installed(container)?;

        let manifest_digest = storage.read_container_manifest_digest(container)?;
        let manifest = storage.read_manifest(&manifest_digest)?;

        // We cannot stack the same layer twice - overlayfs layers must not overlap
        for new_layer in manifest.layers {
            if layers
                .iter()
                .all(|old_layer: &Descriptor| new_layer.digest != old_layer.digest)
            {
                layers.push(new_layer)
            }
        }
    }

    Ok(layers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::ContainerName;
    use crate::digest::Digest;
    use crate::digest::tests::test_digest;
    use crate::storage::tests::storage_in;
    use std::ffi::OsString;
    use std::fs;
    use temp_dir::TempDir;

    #[test]
    fn bwrap_passes_layer_lock_fds_as_sync_fd() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        let storage = storage_in(&temp_dir).unwrap();

        let manifest_digest = test_digest("manifest");
        let layer_one = test_digest("one");
        let layer_two = test_digest("two");
        write_container(
            &storage_path,
            &ContainerName::parse("test").unwrap(),
            &manifest_digest,
            &[layer_one.clone(), layer_two.clone()],
        );

        let (bwrap, layer_locks) = build_bwrap_command(
            &storage,
            vec![ContainerName::parse("test").unwrap()],
            vec!["/bin/sh".to_string()],
        )
        .unwrap();
        assert_eq!(layer_locks.len(), 2);

        let args: Vec<OsString> = bwrap.get_args().map(OsString::from).collect();
        let first = args
            .iter()
            .position(|arg| arg == "--sync-fd")
            .expect("bwrap args should pass layer lock fds as --sync-fd");
        let expected: Vec<OsString> = layer_locks
            .iter()
            .flat_map(|file| {
                [
                    OsString::from("--sync-fd"),
                    OsString::from(file.as_raw_fd().to_string()),
                ]
            })
            .collect();
        assert_eq!(&args[first..first + expected.len()], &expected[..]);

        // CLOEXEC must be cleared or the fds (and their locks) would close at exec
        for file in &layer_locks {
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, 0);
        }
    }

    #[test]
    fn bwrap_stacks_containers_in_cli_order() {
        let temp_dir = TempDir::new().unwrap();
        let storage_path = temp_dir.path().join("storage");
        let storage = storage_in(&temp_dir).unwrap();

        let base_manifest = test_digest("base");
        let base_layer = test_digest("base-layer");
        let runtime_manifest = test_digest("runtime");
        let runtime_layer_one = test_digest("runtime-layer-one");
        let runtime_layer_two = test_digest("runtime-layer-two");
        let app_manifest = test_digest("app");
        let app_layer = test_digest("app-layer");

        write_container(
            &storage_path,
            &ContainerName::parse("base").unwrap(),
            &base_manifest,
            &[base_layer.clone()],
        );
        write_container(
            &storage_path,
            &ContainerName::parse("runtime").unwrap(),
            &runtime_manifest,
            &[runtime_layer_one.clone(), runtime_layer_two.clone()],
        );
        write_container(
            &storage_path,
            &ContainerName::parse("app").unwrap(),
            &app_manifest,
            &[app_layer.clone()],
        );

        let (bwrap, _layer_locks) = build_bwrap_command(
            &storage,
            vec![
                ContainerName::parse("base").unwrap(),
                ContainerName::parse("runtime").unwrap(),
                ContainerName::parse("app").unwrap(),
            ],
            vec!["/bin/sh".to_string()],
        )
        .unwrap();
        let args: Vec<OsString> = bwrap.get_args().map(OsString::from).collect();
        let overlay_sources: Vec<OsString> = args
            .windows(2)
            .filter(|window| window[0] == "--overlay-src")
            .map(|window| window[1].clone())
            .collect();

        let expected_overlay_sources: Vec<OsString> =
            [base_layer, runtime_layer_one, runtime_layer_two, app_layer]
                .into_iter()
                .map(|digest| storage_path.join("layers").join(digest.to_string()).into())
                .collect();

        assert_eq!(overlay_sources, expected_overlay_sources);
    }

    fn write_container(
        storage_path: &std::path::Path,
        container: &ContainerName,
        manifest_digest: &Digest,
        layer_digests: &[Digest],
    ) {
        fs::create_dir_all(storage_path.join("containers").join(container.as_str())).unwrap();
        fs::write(
            storage_path
                .join("containers")
                .join(container.as_str())
                .join("manifest_digest"),
            manifest_digest.to_string(),
        )
        .unwrap();
        fs::create_dir_all(storage_path.join("manifests")).unwrap();

        let layers = layer_digests
            .iter()
            .map(|digest| {
                format!(
                    "{{\"digest\":\"{}\",\"mediaType\":\"application/vnd.oci.image.layer.v1.tar+gzip\",\"size\":0}}",
                    digest
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        fs::write(
            storage_path
                .join("manifests")
                .join(format!("{}.json", manifest_digest)),
            format!("{{\"schemaVersion\":2,\"layers\":[{}]}}", layers),
        )
        .unwrap();

        for layer_digest in layer_digests {
            fs::create_dir_all(storage_path.join("layers").join(layer_digest.to_string())).unwrap();
        }
    }
}
