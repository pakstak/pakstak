// Storage locking: two flock files under locks/, always acquired in fixed
// order: storage-read, then storage-write.
//
// | Mode   | storage-read | storage-write | Holder        |
// |--------|--------------|---------------|---------------|
// | Read   | shared       | -             | Storage       |
// | Add    | shared       | exclusive     | StorageAdd    |
// | Remove | exclusive    | exclusive     | StorageRemove |
//
// Two modes conflict when they lock the same file and at least one holds it
// exclusively:
//
// |        | Read       | Add        | Remove    |
// |--------|------------|------------|-----------|
// | Read   | compatible | compatible | conflicts |
// | Add    | compatible | conflicts  | conflicts |
// | Remove | conflicts  | conflicts  | conflicts |
//
// Why the matrix above is safe:
//
// - Mutations stage in temporary/ and publish or remove with one rename(2),
//   so readers never see partial state.
// - Adding commands publish layers -> manifest -> container digest.
// - The digest file is the commit point, written last.
// - A reader following a digest always finds its data: old digest means old
//   data still exists (Add never deletes), new digest means new data is
//   already published.
// - This is what makes Read+Add concurrency safe.
// - Remove stays exclusive with everything because deletion is not atomic
//   for a reader holding a resolved path.
// - Add and Remove exclude each other and themselves because staged paths in
//   temporary/ use bare file names and mutators wipe temporary/ on startup.
//
// Layer locks, one flock file per layer digest under locks/layers/:
//
// - `run` takes a shared flock on the file before exec.
// - `run` clears CLOEXEC and hands the fd to `bwrap` as --sync-fd.
// - flock belongs to the open file description, so it survives exec and fork.
// - `bwrap` keeps the fd open in its init process until sandbox exit; that
//   process is PID 1 of the sandbox PID namespace (--unshare-all, run.rs).
// - The lock is held continuously from before exec to sandbox death.
// - `prune` probes with an exclusive flock via
//   StorageRemove::lock_layer_for_prune and skips locked layers.
// - Storage-wide locks are close-on-exec and release at exec, so `prune` can
//   run while sandboxes are alive.

use crate::container::ContainerName;
use crate::digest::{self, Digest, DigestVerifier};
use crate::fetch::LayerFormat;
use crate::manifest::ImageManifest;
use crate::reference::Reference;
use anyhow::Context as _;
use flate2::read::GzDecoder;
use std::env;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::io::AsRawFd as _;
use std::path::{Component, Path, PathBuf};
use tar::Archive;

fn storage_path_from_env() -> anyhow::Result<PathBuf> {
    if let Some(storage_path) = env::var_os("PAKSTAK_STORAGE_PATH").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(storage_path));
    }

    if let Some(data_home) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(data_home).join("pakstak"));
    }

    let home_dir = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set or empty"))?;

    Ok(home_dir.join(".local").join("share").join("pakstak"))
}

#[derive(Debug)]
pub struct Storage {
    storage_path: PathBuf,
    temporary_path: PathBuf,
    _lock: StorageLock,
}

impl Storage {
    pub fn new() -> anyhow::Result<Self> {
        Self::new_with_lock(LockMode::Read)
    }

    fn new_with_lock(lock_mode: LockMode) -> anyhow::Result<Self> {
        let storage_path = storage_path_from_env()?;
        let temporary_path = storage_path.join("temporary");

        let _lock = acquire_lock(&storage_path, lock_mode)?;

        Ok(Self {
            temporary_path,
            storage_path,
            _lock,
        })
    }

    // Clears stale staged files. Callers must hold Add or Remove, which are
    // exclusive with all other mutators, so no other process has files staged
    // in temporary/.
    fn reset_temporary_path(&self) -> anyhow::Result<()> {
        if self.temporary_path.exists() {
            remove_dir_all_writable(&self.temporary_path).with_context(|| {
                format!(
                    "failed to remove temporary directory {}",
                    self.temporary_path.display()
                )
            })?;
        }
        fs::create_dir_all(&self.temporary_path).with_context(|| {
            format!(
                "failed to create temporary directory {}",
                self.temporary_path.display()
            )
        })?;

        Ok(())
    }

    pub fn read_container_manifest_digest(
        &self,
        container: &ContainerName,
    ) -> anyhow::Result<Digest> {
        let manifest_digest_path = self.container_path(container).join("manifest_digest");
        let manifest_digest = fs::read_to_string(&manifest_digest_path).with_context(|| {
            format!(
                "failed to read container manifest digest {}",
                manifest_digest_path.display()
            )
        })?;
        let manifest_digest = manifest_digest.trim();
        Digest::parse(manifest_digest).with_context(|| {
            format!(
                "invalid manifest digest in {}",
                manifest_digest_path.display()
            )
        })
    }

    pub fn read_manifest(&self, digest: &Digest) -> anyhow::Result<ImageManifest> {
        let manifest_path = self.manifest_path(digest);
        let manifest_bytes = self.read_manifest_bytes(digest)?;
        serde_json::from_slice(&manifest_bytes)
            .with_context(|| format!("failed to parse manifest {}", manifest_path.display()))
    }

    pub fn read_manifest_bytes(&self, digest: &Digest) -> anyhow::Result<Vec<u8>> {
        let manifest_path = self.manifest_path(digest);
        fs::read(&manifest_path)
            .with_context(|| format!("failed to read manifest {}", manifest_path.display()))
    }

    pub fn read_manifest_digests(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Digest>> + '_> {
        let manifests_path = self.manifests_path();
        Ok(read_dir_entries(manifests_path, "manifests")?
            .filter_map(|entry| match entry {
                Ok(entry) if entry.path().is_file() => Some(Ok(entry)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .map(|entry| {
                let entry = entry?;
                let path = entry.path();
                let file_name = entry.file_name().into_string().map_err(|name| {
                    anyhow::anyhow!("manifest file name {:?} is not valid UTF-8", name)
                })?;
                let digest = file_name.strip_suffix(".json").with_context(|| {
                    format!("manifest file {} does not end with .json", path.display())
                })?;
                Digest::parse(digest)
                    .with_context(|| format!("invalid manifest file name {}", path.display()))
            }))
    }

    pub fn read_layer_digests(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Digest>> + '_> {
        let layers_path = self.layers_path();
        Ok(read_dir_entries(layers_path, "layers")?
            .filter_map(|entry| match entry {
                Ok(entry) if entry.path().is_dir() => Some(Ok(entry)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .map(|entry| {
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|name| anyhow::anyhow!("layer name {:?} is not valid UTF-8", name))?;
                Digest::parse(&name)
                    .with_context(|| format!("invalid layer directory {}", entry.path().display()))
            }))
    }

    pub fn read_container_reference(&self, container: &ContainerName) -> anyhow::Result<Reference> {
        let reference_path = self.container_path(container).join("reference.json");
        let reference = fs::read(&reference_path)
            .with_context(|| format!("failed to read reference {}", reference_path.display()))?;
        serde_json::from_slice(&reference)
            .with_context(|| format!("failed to parse reference {}", reference_path.display()))
    }

    pub fn read_containers(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<ContainerName>> + '_> {
        let containers_path = self.containers_path();
        Ok(read_dir_entries(containers_path, "containers")?
            .filter_map(|entry| match entry {
                Ok(entry) if entry.path().is_dir() => Some(Ok(entry)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .map(|entry| {
                let entry = entry?;
                let name = entry.file_name().into_string().map_err(|name| {
                    anyhow::anyhow!("container name {:?} is not valid UTF-8", name)
                })?;
                ContainerName::parse(&name).with_context(|| {
                    format!("invalid container directory {}", entry.path().display())
                })
            }))
    }

    pub fn get_layer_path(&self, digest: &Digest) -> Option<PathBuf> {
        let layer_path = self.layer_path(digest);
        layer_path.is_dir().then_some(layer_path)
    }

    // Creates the layer lock file if missing and takes a shared flock on it.
    // `run` clears CLOEXEC on the returned fd and passes it to `bwrap` as
    // --sync-fd, so the lock survives exec and is held until the sandbox exits.
    pub fn lock_layer_shared(&self, digest: &Digest) -> anyhow::Result<File> {
        let lock_path = self.layer_lock_path(digest);
        let file = open_lock_file(&lock_path)?;
        if let Err(error) = flock(&file, libc::LOCK_SH | libc::LOCK_NB) {
            let error = match error.kind() {
                io::ErrorKind::WouldBlock => anyhow::anyhow!("layer {} is locked", digest),
                _ => anyhow::Error::new(error),
            };
            return Err(error.context(format!(
                "failed to acquire layer lock {}",
                lock_path.display()
            )));
        }
        Ok(file)
    }

    pub fn is_container_taken(&self, container: &ContainerName) -> bool {
        self.container_path(container).is_dir()
    }

    pub fn ensure_container_installed(&self, container: &ContainerName) -> anyhow::Result<()> {
        if !self.container_path(container).is_dir() {
            anyhow::bail!("container {} not installed", container);
        }

        Ok(())
    }

    pub fn is_manifest_saved(&self, digest: &Digest, verify: bool) -> anyhow::Result<bool> {
        let manifest_path = self.manifest_path(digest);

        if !manifest_path.is_file() {
            return Ok(false);
        }

        if !verify {
            return Ok(true);
        }

        let manifest_bytes = fs::read(&manifest_path)
            .with_context(|| format!("failed to read manifest {}", manifest_path.display()))?;

        Ok(digest::verify_bytes(&manifest_bytes, digest)
            .inspect_err(|_| {
                eprintln!("manifest {} failed digest verification", digest);
            })
            .is_ok())
    }

    fn containers_path(&self) -> PathBuf {
        self.storage_path.join("containers")
    }

    fn container_path(&self, container: &ContainerName) -> PathBuf {
        self.containers_path().join(container.as_str())
    }

    fn manifests_path(&self) -> PathBuf {
        self.storage_path.join("manifests")
    }

    fn manifest_path(&self, digest: &Digest) -> PathBuf {
        self.manifests_path().join(format!("{}.json", digest))
    }

    fn layers_path(&self) -> PathBuf {
        self.storage_path.join("layers")
    }

    fn layer_path(&self, digest: &Digest) -> PathBuf {
        self.layers_path().join(digest.to_string())
    }

    fn locks_path(&self) -> PathBuf {
        self.storage_path.join("locks")
    }

    fn layer_locks_path(&self) -> PathBuf {
        self.locks_path().join("layers")
    }

    fn layer_lock_path(&self, digest: &Digest) -> PathBuf {
        self.layer_locks_path().join(digest.to_string())
    }

    fn temporary_path_for(&self, output_path: &Path) -> anyhow::Result<PathBuf> {
        Ok(self
            .temporary_path
            .join(output_path.file_name().with_context(|| {
                format!(
                    "output path {} does not have a file name",
                    output_path.display()
                )
            })?))
    }
}

// Add lock mode: reading plus publishing new manifests, layers, and
// containers. Compatible with Storage readers; exclusive with other Add and
// Remove holders. See the locking comment at the top of this file.
#[derive(Debug)]
pub struct StorageAdd {
    storage: Storage,
}

impl StorageAdd {
    pub fn new() -> anyhow::Result<Self> {
        let storage = Storage::new_with_lock(LockMode::Add)?;
        storage.reset_temporary_path()?;

        Ok(Self { storage })
    }

    pub fn read_container_manifest_digest(
        &self,
        container: &ContainerName,
    ) -> anyhow::Result<Digest> {
        self.storage.read_container_manifest_digest(container)
    }

    pub fn read_container_reference(&self, container: &ContainerName) -> anyhow::Result<Reference> {
        self.storage.read_container_reference(container)
    }

    pub fn read_containers(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<ContainerName>> + '_> {
        self.storage.read_containers()
    }

    pub fn read_manifest_bytes(&self, digest: &Digest) -> anyhow::Result<Vec<u8>> {
        self.storage.read_manifest_bytes(digest)
    }

    pub fn read_manifest_digests(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Digest>> + '_> {
        self.storage.read_manifest_digests()
    }

    pub fn get_layer_path(&self, digest: &Digest) -> Option<PathBuf> {
        self.storage.get_layer_path(digest)
    }

    pub fn is_container_taken(&self, container: &ContainerName) -> bool {
        self.storage.is_container_taken(container)
    }

    pub fn ensure_container_installed(&self, container: &ContainerName) -> anyhow::Result<()> {
        self.storage.ensure_container_installed(container)
    }

    pub fn is_manifest_saved(&self, digest: &Digest, verify: bool) -> anyhow::Result<bool> {
        self.storage.is_manifest_saved(digest, verify)
    }

    pub fn write_manifest(&self, digest: &Digest, contents: &[u8]) -> anyhow::Result<()> {
        let path = self.storage.manifest_path(digest);
        self.atomic_write(&path, contents)
            .with_context(|| format!("failed to write manifest to {}", path.display()))
    }

    pub fn write_container_manifest_digest(
        &self,
        container: &ContainerName,
        digest: &Digest,
    ) -> anyhow::Result<()> {
        let path = self
            .storage
            .container_path(container)
            .join("manifest_digest");
        let contents = digest.to_string();
        self.atomic_write(&path, contents.as_bytes())
            .with_context(|| format!("failed to write manifest digest to {}", path.display()))
    }

    pub fn write_container(
        &self,
        container: &ContainerName,
        manifest_digest: &Digest,
        reference: &Reference,
    ) -> anyhow::Result<()> {
        let container_path = self.storage.container_path(container);
        let temporary_container_path = self.storage.temporary_path_for(&container_path)?;
        fs::create_dir_all(&temporary_container_path).with_context(|| {
            format!(
                "failed to create temporary container directory {}",
                temporary_container_path.display()
            )
        })?;

        fs::write(
            temporary_container_path.join("manifest_digest"),
            manifest_digest.to_string(),
        )
        .with_context(|| {
            format!(
                "failed to write temporary container manifest digest file in {}",
                temporary_container_path.display()
            )
        })?;

        let reference = serde_json::to_vec_pretty(reference)
            .context("failed to serialize container reference")?;
        fs::write(temporary_container_path.join("reference.json"), reference).with_context(
            || {
                format!(
                    "failed to write temporary container reference file in {}",
                    temporary_container_path.display()
                )
            },
        )?;

        self.publish_directory(&temporary_container_path, &container_path)
    }

    pub fn write_layer(
        &self,
        digest: &Digest,
        format: LayerFormat,
        reader: impl Read,
    ) -> anyhow::Result<()> {
        let output_path = self.storage.layer_path(digest);
        let temporary_output_path = self.storage.temporary_path_for(&output_path)?;
        fs::create_dir_all(&temporary_output_path).with_context(|| {
            format!(
                "failed to create temporary layer output directory {}",
                temporary_output_path.display()
            )
        })?;

        if let Err(err) = extract_layer(reader, digest, format, &temporary_output_path) {
            let _ = remove_dir_all_writable(&temporary_output_path);
            return Err(err);
        }

        self.publish_directory(&temporary_output_path, &output_path)
            .with_context(|| {
                format!(
                    "failed to publish layer {} to {}",
                    digest,
                    output_path.display()
                )
            })
    }

    fn atomic_write(&self, path: &Path, contents: &[u8]) -> anyhow::Result<()> {
        ensure_parent_dir(path)?;

        fs::create_dir_all(&self.storage.temporary_path).with_context(|| {
            format!(
                "failed to create temporary directory {}",
                self.storage.temporary_path.display()
            )
        })?;

        let temporary_path = self.storage.temporary_path_for(path)?;
        fs::write(&temporary_path, contents).with_context(|| {
            format!(
                "failed to write temporary file {}",
                temporary_path.display()
            )
        })?;
        fs::rename(&temporary_path, path).with_context(|| {
            format!(
                "failed to rename temporary file {} to {}",
                temporary_path.display(),
                path.display()
            )
        })
    }

    fn publish_directory(&self, temporary_path: &Path, output_path: &Path) -> anyhow::Result<()> {
        ensure_parent_dir(output_path)?;

        fs::rename(temporary_path, output_path).with_context(|| {
            format!(
                "failed to rename temporary directory {} to {}",
                temporary_path.display(),
                output_path.display()
            )
        })
    }
}

// Remove lock mode: reading plus removing containers, manifests, and layers.
// Conflicts with every other mode. See the locking comment at the top of this
// file.
#[derive(Debug)]
pub struct StorageRemove {
    storage: Storage,
}

impl StorageRemove {
    pub fn new() -> anyhow::Result<Self> {
        let storage = Storage::new_with_lock(LockMode::Remove)?;
        storage.reset_temporary_path()?;

        Ok(Self { storage })
    }

    pub fn read_container_manifest_digest(
        &self,
        container: &ContainerName,
    ) -> anyhow::Result<Digest> {
        self.storage.read_container_manifest_digest(container)
    }

    pub fn read_containers(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<ContainerName>> + '_> {
        self.storage.read_containers()
    }

    pub fn read_manifest(&self, digest: &Digest) -> anyhow::Result<ImageManifest> {
        self.storage.read_manifest(digest)
    }

    pub fn read_manifest_digests(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Digest>> + '_> {
        self.storage.read_manifest_digests()
    }

    pub fn read_layer_digests(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Digest>> + '_> {
        self.storage.read_layer_digests()
    }

    pub fn get_layer_path(&self, digest: &Digest) -> Option<PathBuf> {
        self.storage.get_layer_path(digest)
    }

    pub fn lock_layer_for_prune(&self, digest: &Digest) -> LayerLockResult {
        let lock_path = self.storage.layer_lock_path(digest);
        let file = match open_lock_file(&lock_path) {
            Ok(file) => file,
            Err(error) => return LayerLockResult::Error(error),
        };

        if let Err(error) = flock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            return match error.kind() {
                io::ErrorKind::WouldBlock => LayerLockResult::Failed,
                _ => LayerLockResult::Error(anyhow::Error::new(error).context(format!(
                    "failed to acquire layer lock {}",
                    lock_path.display()
                ))),
            };
        }

        LayerLockResult::Acquired(LayerLock {
            _file: file,
            path: lock_path,
        })
    }

    pub fn read_layer_lock_digests(
        &self,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<Digest>> + '_> {
        let layer_locks_path = self.storage.layer_locks_path();
        Ok(read_dir_entries(layer_locks_path, "layer locks")?
            .filter_map(|entry| match entry {
                Ok(entry) if entry.path().is_file() => Some(Ok(entry)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .map(|entry| {
                let entry = entry?;
                let name = entry.file_name().into_string().map_err(|name| {
                    anyhow::anyhow!("layer lock name {:?} is not valid UTF-8", name)
                })?;
                Digest::parse(&name)
                    .with_context(|| format!("invalid layer lock file {}", entry.path().display()))
            }))
    }

    pub fn remove_container(&self, container: &ContainerName) -> anyhow::Result<()> {
        self.storage.ensure_container_installed(container)?;
        let container_path = self.storage.container_path(container);

        self.remove_directory(&container_path, "container")
    }

    pub fn remove_manifest(&self, digest: &Digest) -> anyhow::Result<()> {
        let manifest_path = self.storage.manifest_path(digest);
        self.remove_file(&manifest_path, "manifest")
            .with_context(|| format!("failed to remove manifest {}", digest))
    }

    pub fn remove_layer(&self, digest: &Digest) -> anyhow::Result<()> {
        let layer_path = self.storage.layer_path(digest);
        self.remove_directory(&layer_path, "layer")
            .with_context(|| format!("failed to remove layer {}", digest))
    }

    fn remove_file(&self, path: &Path, kind: &str) -> anyhow::Result<()> {
        let temporary_path = self.storage.temporary_path_for(path)?;
        if temporary_path.exists() {
            fs::remove_file(&temporary_path).with_context(|| {
                format!(
                    "failed to clear temporary {} file {}",
                    kind,
                    temporary_path.display()
                )
            })?;
        }

        fs::rename(path, &temporary_path).with_context(|| {
            format!(
                "failed to move {} file {} to temporary path {}",
                kind,
                path.display(),
                temporary_path.display()
            )
        })?;
        fs::remove_file(&temporary_path).with_context(|| {
            format!(
                "failed to remove temporary {} file {}",
                kind,
                temporary_path.display()
            )
        })
    }

    fn remove_directory(&self, path: &Path, kind: &str) -> anyhow::Result<()> {
        let temporary_path = self.storage.temporary_path_for(path)?;
        if temporary_path.exists() {
            remove_dir_all_writable(&temporary_path).with_context(|| {
                format!(
                    "failed to clear temporary {} directory {}",
                    kind,
                    temporary_path.display()
                )
            })?;
        }

        fs::rename(path, &temporary_path).with_context(|| {
            format!(
                "failed to move {} directory {} to temporary path {}",
                kind,
                path.display(),
                temporary_path.display()
            )
        })?;
        remove_dir_all_writable(&temporary_path).with_context(|| {
            format!(
                "failed to remove temporary {} directory {}",
                kind,
                temporary_path.display()
            )
        })
    }
}

fn read_dir_entries(
    path: PathBuf,
    kind: &'static str,
) -> anyhow::Result<impl Iterator<Item = anyhow::Result<fs::DirEntry>>> {
    let entries = match fs::read_dir(&path) {
        Ok(entries) => Some(entries),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read {} directory {}", kind, path.display()));
        }
    };

    Ok(entries.into_iter().flatten().map(move |entry| {
        entry.with_context(|| {
            format!(
                "failed to read {} directory entry under {}",
                kind,
                path.display()
            )
        })
    }))
}

fn ensure_parent_dir(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create output directory {}", parent.display()))?;
    }
    Ok(())
}

fn open_lock_file(path: &Path) -> anyhow::Result<File> {
    ensure_parent_dir(path)?;
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("failed to open lock file {}", path.display()))
}

// Calls flock(2) directly because std's File locking may change mechanism.
// The lock survives exec/fork and is released when the File is dropped.
// With LOCK_NB, contention returns ErrorKind::WouldBlock.
fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(e) if e == libc::EWOULDBLOCK || e == libc::EAGAIN => {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            _ => return Err(error),
        }
    }
}

fn remove_dir_all_writable(path: &Path) -> anyhow::Result<()> {
    make_tree_writable(path)
        .with_context(|| format!("failed to make directory tree writable {}", path.display()))?;
    fs::remove_dir_all(path)
        .with_context(|| format!("failed to recursively remove directory {}", path.display()))
}

fn make_tree_writable(path: &Path) -> anyhow::Result<()> {
    let mut pending = vec![path.to_path_buf()];

    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("failed to read metadata for {}", path.display()))?;

        make_path_writable(&path, &metadata)?;

        if !metadata.is_dir() {
            continue;
        }

        for entry in fs::read_dir(&path)
            .with_context(|| format!("failed to read directory {}", path.display()))?
        {
            let entry = entry.with_context(|| {
                format!("failed to read directory entry under {}", path.display())
            })?;
            pending.push(entry.path());
        }
    }

    Ok(())
}

fn make_path_writable(path: &Path, metadata: &Metadata) -> anyhow::Result<()> {
    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();
    let mode = permissions.mode();
    let writable_mode = if metadata.is_dir() {
        mode | 0o700
    } else {
        mode | 0o600
    };

    if writable_mode != mode {
        permissions.set_mode(writable_mode);
        fs::set_permissions(path, permissions)
            .with_context(|| format!("failed to make path writable {}", path.display()))?;
    }

    Ok(())
}

#[derive(Debug)]
pub struct LayerLock {
    _file: File,
    path: PathBuf,
}

impl LayerLock {
    pub fn remove_file(self) -> anyhow::Result<()> {
        fs::remove_file(&self.path)
            .with_context(|| format!("failed to remove layer lock file {}", self.path.display()))
    }
}

pub enum LayerLockResult {
    Acquired(LayerLock),
    Failed,
    Error(anyhow::Error),
}

#[derive(Debug)]
struct StorageLock {
    _read_file: File,
    _write_file: Option<File>,
}

#[derive(Debug, Clone, Copy)]
enum LockMode {
    Read,
    Add,
    Remove,
}

fn acquire_lock(storage_path: &Path, mode: LockMode) -> anyhow::Result<StorageLock> {
    fs::create_dir_all(storage_path).with_context(|| {
        format!(
            "failed to create storage directory {}",
            storage_path.display()
        )
    })?;

    // See the locking comment at the top of this file for the conflict matrix.
    // Files are always acquired in the fixed order storage-read, then
    // storage-write.
    let locks_path = storage_path.join("locks");
    let read_lock_path = locks_path.join("storage-read");
    let write_lock_path = locks_path.join("storage-write");

    let read_file = open_lock_file(&read_lock_path)?;
    match mode {
        LockMode::Read | LockMode::Add => flock(&read_file, libc::LOCK_SH | libc::LOCK_NB),
        LockMode::Remove => flock(&read_file, libc::LOCK_EX | libc::LOCK_NB),
    }
    .with_context(|| format!("failed to acquire lock {}", read_lock_path.display()))?;

    let write_file = if matches!(mode, LockMode::Add | LockMode::Remove) {
        let write_file = open_lock_file(&write_lock_path)?;
        flock(&write_file, libc::LOCK_EX | libc::LOCK_NB)
            .with_context(|| format!("failed to acquire lock {}", write_lock_path.display()))?;
        Some(write_file)
    } else {
        None
    };

    Ok(StorageLock {
        _read_file: read_file,
        _write_file: write_file,
    })
}

fn extract_layer(
    reader: impl Read,
    expected_digest: &Digest,
    format: LayerFormat,
    output_dir: &Path,
) -> anyhow::Result<()> {
    let mut verifier = DigestVerifier::new(reader, expected_digest);

    {
        let mut peekable = BufReader::new(&mut verifier);

        match format {
            LayerFormat::Tar => {
                Archive::new(&mut peekable)
                    .unpack(output_dir)
                    .with_context(|| {
                        format!("failed to unpack tar layer into {}", output_dir.display())
                    })?;
            }
            LayerFormat::Gzip => {
                let decoder = GzDecoder::new(&mut peekable);
                Archive::new(decoder).unpack(output_dir).with_context(|| {
                    format!("failed to unpack gzip layer into {}", output_dir.display())
                })?;
            }
            LayerFormat::Zstd => {
                let decoder = zstd::stream::read::Decoder::new(&mut peekable)
                    .context("failed to initialize zstd layer decoder")?;
                Archive::new(decoder).unpack(output_dir).with_context(|| {
                    format!("failed to unpack zstd layer into {}", output_dir.display())
                })?;
            }
        }

        convert_oci_whiteouts_to_overlayfs(output_dir).with_context(|| {
            format!(
                "failed to convert OCI whiteouts in extracted layer {}",
                output_dir.display()
            )
        })?;

        io::copy(&mut peekable, &mut io::sink())
            .context("failed to finish reading layer bytes for digest verification")?;
    }

    verifier
        .verify()
        .with_context(|| format!("failed to verify layer digest {}", expected_digest))?;

    Ok(())
}

fn convert_oci_whiteouts_to_overlayfs(output_dir: &Path) -> anyhow::Result<()> {
    let mut pending = vec![output_dir.to_path_buf()];

    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory)
            .with_context(|| {
                format!(
                    "failed to read extracted layer directory {}",
                    directory.display()
                )
            })?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| {
                format!(
                    "failed to read extracted layer entries under {}",
                    directory.display()
                )
            })?;
        let is_opaque = entries
            .iter()
            .any(|entry| entry.file_name() == OsStr::new(".wh..wh..opq"));

        // OCI opaque markers hide all lower siblings in this directory.
        if is_opaque {
            set_overlay_xattr(&directory, "user.overlay.opaque", b"y")?;
        }

        for entry in entries {
            let path = entry.path();
            let file_name = entry.file_name();

            if file_name == OsStr::new(".wh..wh..opq") {
                remove_oci_whiteout_marker(&path)?;
                continue;
            }

            if let Some(target_name) = oci_whiteout_target_name(&file_name) {
                if is_opaque {
                    // Per-file whiteouts are redundant inside an opaque directory.
                    remove_oci_whiteout_marker(&path)?;
                } else {
                    convert_oci_whiteout_marker(&path, &directory.join(Path::new(target_name)))?;
                }
                continue;
            }

            let metadata = fs::symlink_metadata(&path).with_context(|| {
                format!("failed to inspect extracted layer path {}", path.display())
            })?;
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }

    Ok(())
}

fn convert_oci_whiteout_marker(marker_path: &Path, target_path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(target_path) {
        // Recreated directories must be opaque, otherwise overlayfs would merge lower entries.
        Ok(metadata) if metadata.is_dir() => {
            set_overlay_xattr(target_path, "user.overlay.opaque", b"y")?;
        }
        // Recreated files/symlinks already hide the lower target by existing at the same path.
        Ok(_) => {}
        // Missing targets need an explicit overlayfs whiteout to hide lower-layer content.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            File::create_new(target_path).with_context(|| {
                format!(
                    "failed to create overlayfs whiteout target {}",
                    target_path.display()
                )
            })?;
            set_overlay_xattr(target_path, "user.overlay.whiteout", b"y")?;
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to inspect OCI whiteout target {}",
                    target_path.display()
                )
            });
        }
    }

    remove_oci_whiteout_marker(marker_path)
}

fn remove_oci_whiteout_marker(marker_path: &Path) -> anyhow::Result<()> {
    let metadata = fs::symlink_metadata(marker_path).with_context(|| {
        format!(
            "failed to read metadata for OCI whiteout marker {}",
            marker_path.display()
        )
    })?;
    make_path_writable(marker_path, &metadata)?;

    fs::remove_file(marker_path).with_context(|| {
        format!(
            "failed to remove OCI whiteout marker {}",
            marker_path.display()
        )
    })
}

fn oci_whiteout_target_name(file_name: &OsStr) -> Option<&OsStr> {
    let bytes = file_name.as_bytes();
    bytes
        .strip_prefix(b".wh.")
        .map(OsStr::from_bytes)
        // "." and ".." would escape the directory via Path::join.
        .filter(|target| {
            let mut components = Path::new(*target).components();
            matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
        })
}

fn set_overlay_xattr(path: &Path, name: &str, value: &[u8]) -> anyhow::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes()).with_context(|| {
        format!(
            "failed to prepare path {} for overlay xattr {}",
            path.display(),
            name
        )
    })?;
    let name = CString::new(name).context("failed to prepare overlay xattr name")?;

    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };

    if result == -1 {
        return Err(io::Error::last_os_error())
            .context("failed to set overlay xattr; filesystem may not support user xattrs");
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::digest::tests::test_digest;
    use std::sync::Mutex;
    use std::{fs::Permissions, os::unix::fs::symlink};
    use temp_dir::TempDir;

    // Lock for storage initialization, used to set the env var and initialize
    // Storage with it. The guard is dropped after that. This prevents parallel
    // tests from racing to set the env var and initialize the storage.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn storage_in(storage_parent: impl AsRef<Path>) -> anyhow::Result<Storage> {
        let storage_path = storage_parent.as_ref().join("storage");

        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            env::set_var("PAKSTAK_STORAGE_PATH", &storage_path);
        }
        Storage::new()
    }

    pub(crate) fn storage_add_in(storage_parent: impl AsRef<Path>) -> anyhow::Result<StorageAdd> {
        let storage_path = storage_parent.as_ref().join("storage");

        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            env::set_var("PAKSTAK_STORAGE_PATH", &storage_path);
        }
        StorageAdd::new()
    }

    pub(crate) fn storage_remove_in(
        storage_parent: impl AsRef<Path>,
    ) -> anyhow::Result<StorageRemove> {
        let storage_path = storage_parent.as_ref().join("storage");

        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            env::set_var("PAKSTAK_STORAGE_PATH", &storage_path);
        }
        StorageRemove::new()
    }

    #[test]
    fn remove_dir_all_writable_removes_non_writable_tree() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("root");
        let child_dir = root.join("child");
        let child_file = child_dir.join("file");

        fs::create_dir_all(&child_dir).unwrap();
        fs::write(&child_file, b"content").unwrap();
        make_readonly(&child_file);
        make_readonly(&child_dir);
        make_readonly(&root);

        remove_dir_all_writable(&root).unwrap();

        assert!(!root.exists());
    }

    #[test]
    fn remove_dir_all_writable_does_not_follow_symlinks() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("root");
        let outside = temp_dir.path().join("outside");
        let outside_file = outside.join("file");
        let link = root.join("link");

        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(&outside_file, b"content").unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o500)).unwrap();
        symlink(&outside, &link).unwrap();

        remove_dir_all_writable(&root).unwrap();

        assert!(!root.exists());
        assert!(outside.is_dir());
        assert!(outside_file.is_file());
        assert_eq!(
            fs::symlink_metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o500
        );

        fs::set_permissions(&outside, Permissions::from_mode(0o700)).unwrap();
    }

    fn make_readonly(path: &Path) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn converts_missing_oci_whiteout_to_overlayfs_whiteout() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::write(root.join(".wh.deleted"), b"").unwrap();

        convert_oci_whiteouts_to_overlayfs(root).unwrap();

        assert!(!root.join(".wh.deleted").exists());
        assert_eq!(fs::read(root.join("deleted")).unwrap(), b"");
        assert_eq!(
            get_xattr(&root.join("deleted"), "user.overlay.whiteout"),
            Some(b"y".to_vec())
        );
    }

    #[test]
    fn removes_oci_whiteout_when_same_layer_file_replaces_target() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::write(root.join(".wh.file"), b"").unwrap();
        fs::write(root.join("file"), b"replacement").unwrap();

        convert_oci_whiteouts_to_overlayfs(root).unwrap();

        assert!(!root.join(".wh.file").exists());
        assert_eq!(fs::read(root.join("file")).unwrap(), b"replacement");
        assert_eq!(get_xattr(&root.join("file"), "user.overlay.whiteout"), None);
    }

    #[test]
    fn marks_same_layer_directory_target_opaque() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let directory = root.join("directory");
        fs::create_dir_all(&directory).unwrap();
        fs::write(root.join(".wh.directory"), b"").unwrap();
        fs::write(directory.join("new"), b"content").unwrap();

        convert_oci_whiteouts_to_overlayfs(root).unwrap();

        assert!(!root.join(".wh.directory").exists());
        assert_eq!(fs::read(directory.join("new")).unwrap(), b"content");
        assert_eq!(
            get_xattr(&directory, "user.overlay.opaque"),
            Some(b"y".to_vec())
        );
    }

    #[test]
    fn converts_oci_opaque_marker_to_overlayfs_opaque_directory() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let directory = root.join("etc");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(".wh..wh..opq"), b"").unwrap();
        fs::write(directory.join("hosts"), b"127.0.0.1 localhost").unwrap();

        convert_oci_whiteouts_to_overlayfs(root).unwrap();

        assert!(!directory.join(".wh..wh..opq").exists());
        assert_eq!(
            get_xattr(&directory, "user.overlay.opaque"),
            Some(b"y".to_vec())
        );
        assert_eq!(
            fs::read(directory.join("hosts")).unwrap(),
            b"127.0.0.1 localhost"
        );
    }

    #[test]
    fn removes_redundant_whiteout_inside_opaque_directory() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let directory = root.join("etc");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(".wh..wh..opq"), b"").unwrap();
        fs::write(directory.join(".wh.hosts"), b"").unwrap();

        convert_oci_whiteouts_to_overlayfs(root).unwrap();

        assert!(!directory.join(".wh..wh..opq").exists());
        assert!(!directory.join(".wh.hosts").exists());
        assert!(!directory.join("hosts").exists());
        assert_eq!(
            get_xattr(&directory, "user.overlay.opaque"),
            Some(b"y".to_vec())
        );
    }

    fn get_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
        let display_path = path.display().to_string();
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let xattr_name = CString::new(name).unwrap();
        let mut value = vec![0; 128];
        let result = unsafe {
            libc::getxattr(
                path.as_ptr(),
                xattr_name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };

        if result == -1 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
                return None;
            }
            panic!(
                "failed to get xattr {} from {}: {}",
                name, display_path, error
            );
        }

        value.truncate(result as usize);
        Some(value)
    }

    #[test]
    fn storage_creates_lock_files() {
        let temp_dir = TempDir::new().unwrap();
        let _storage = storage_in(&temp_dir).unwrap();

        assert!(
            temp_dir
                .path()
                .join("storage")
                .join("locks")
                .join("storage-read")
                .is_file()
        );

        let temp_dir = TempDir::new().unwrap();
        let _storage_add = storage_add_in(&temp_dir).unwrap();

        assert!(
            temp_dir
                .path()
                .join("storage")
                .join("locks")
                .join("storage-read")
                .is_file()
        );
        assert!(
            temp_dir
                .path()
                .join("storage")
                .join("locks")
                .join("storage-write")
                .is_file()
        );
    }

    #[test]
    fn storage_read_lock_file_is_not_truncated_when_opened() {
        let temp_dir = TempDir::new().unwrap();
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("storage-read");
        ensure_parent_dir(&lock_path).unwrap();
        fs::write(&lock_path, b"existing lock contents").unwrap();

        let _storage = storage_in(&temp_dir).unwrap();

        assert_eq!(fs::read(&lock_path).unwrap(), b"existing lock contents");
    }

    #[test]
    fn storage_write_lock_file_is_not_truncated_when_opened() {
        let temp_dir = TempDir::new().unwrap();
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("storage-write");
        ensure_parent_dir(&lock_path).unwrap();
        fs::write(&lock_path, b"existing lock contents").unwrap();

        let _storage_add = storage_add_in(&temp_dir).unwrap();

        assert_eq!(fs::read(&lock_path).unwrap(), b"existing lock contents");
    }

    #[test]
    fn read_lock_is_shared_and_leaves_write_lock_free() {
        let temp_dir = TempDir::new().unwrap();
        let _storage = storage_in(&temp_dir).unwrap();
        let locks_path = temp_dir.path().join("storage").join("locks");

        let read_lock = open_lock_file(&locks_path.join("storage-read")).unwrap();
        flock(&read_lock, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        flock(&read_lock, libc::LOCK_EX | libc::LOCK_NB).unwrap_err();

        let write_lock = open_lock_file(&locks_path.join("storage-write")).unwrap();
        flock(&write_lock, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    }

    #[test]
    fn read_locks_are_compatible_with_each_other() {
        let temp_dir = TempDir::new().unwrap();
        let _first = storage_in(&temp_dir).unwrap();
        let _second = storage_in(&temp_dir).unwrap();
    }

    #[test]
    fn add_lock_is_compatible_with_read_lock() {
        let temp_dir = TempDir::new().unwrap();
        let _storage = storage_in(&temp_dir).unwrap();
        let _storage_add = storage_add_in(&temp_dir).unwrap();

        let temp_dir = TempDir::new().unwrap();
        let _storage_add = storage_add_in(&temp_dir).unwrap();
        let _storage = storage_in(&temp_dir).unwrap();
    }

    #[test]
    fn add_lock_holds_read_lock_shared_and_write_lock_exclusive() {
        let temp_dir = TempDir::new().unwrap();
        let _storage_add = storage_add_in(&temp_dir).unwrap();
        let locks_path = temp_dir.path().join("storage").join("locks");

        let read_lock = open_lock_file(&locks_path.join("storage-read")).unwrap();
        flock(&read_lock, libc::LOCK_SH | libc::LOCK_NB).unwrap();
        flock(&read_lock, libc::LOCK_EX | libc::LOCK_NB).unwrap_err();

        let write_lock = open_lock_file(&locks_path.join("storage-write")).unwrap();
        flock(&write_lock, libc::LOCK_SH | libc::LOCK_NB).unwrap_err();
        flock(&write_lock, libc::LOCK_EX | libc::LOCK_NB).unwrap_err();
    }

    #[test]
    fn add_lock_conflicts_with_add_and_remove() {
        let temp_dir = TempDir::new().unwrap();
        let _storage_add = storage_add_in(&temp_dir).unwrap();

        storage_add_in(&temp_dir).unwrap_err();
        storage_remove_in(&temp_dir).unwrap_err();
    }

    #[test]
    fn remove_lock_conflicts_with_every_mode() {
        let temp_dir = TempDir::new().unwrap();
        let _storage_remove = storage_remove_in(&temp_dir).unwrap();

        storage_in(&temp_dir).unwrap_err();
        storage_add_in(&temp_dir).unwrap_err();
        storage_remove_in(&temp_dir).unwrap_err();

        let locks_path = temp_dir.path().join("storage").join("locks");
        let read_lock = open_lock_file(&locks_path.join("storage-read")).unwrap();
        flock(&read_lock, libc::LOCK_SH | libc::LOCK_NB).unwrap_err();
        flock(&read_lock, libc::LOCK_EX | libc::LOCK_NB).unwrap_err();

        let write_lock = open_lock_file(&locks_path.join("storage-write")).unwrap();
        flock(&write_lock, libc::LOCK_SH | libc::LOCK_NB).unwrap_err();
        flock(&write_lock, libc::LOCK_EX | libc::LOCK_NB).unwrap_err();
    }

    #[test]
    fn lock_layer_shared_does_not_truncate_existing_lock() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir).unwrap();
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("layers")
            .join(test_digest("layer").to_string());
        ensure_parent_dir(&lock_path).unwrap();
        fs::write(&lock_path, b"existing layer lock contents").unwrap();

        storage.lock_layer_shared(&test_digest("layer")).unwrap();

        assert_eq!(
            fs::read(&lock_path).unwrap(),
            b"existing layer lock contents"
        );
    }

    #[test]
    fn lock_layer_shared_is_shared_and_blocks_exclusive() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir).unwrap();
        let digest = test_digest("layer");
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("layers")
            .join(digest.to_string());

        let held = storage.lock_layer_shared(&digest).unwrap();

        // a shared lock on a separately opened fd is compatible
        let other = open_lock_file(&lock_path).unwrap();
        flock(&other, libc::LOCK_SH | libc::LOCK_NB).unwrap();

        // an exclusive probe on a separate fd conflicts, even in the same
        // process: flock locks belong to open file descriptions, not processes
        let probe = open_lock_file(&lock_path).unwrap();
        assert_eq!(
            flock(&probe, libc::LOCK_EX | libc::LOCK_NB)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );

        drop(other);
        drop(probe);
        drop(held);

        // after release, an exclusive probe succeeds
        let probe = open_lock_file(&lock_path).unwrap();
        flock(&probe, libc::LOCK_EX | libc::LOCK_NB).unwrap();
    }

    #[test]
    fn lock_layer_shared_fails_on_existing_exclusive_lock() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir).unwrap();
        let digest = test_digest("layer");
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("layers")
            .join(digest.to_string());
        let lock_file = open_lock_file(&lock_path).unwrap();
        flock(&lock_file, libc::LOCK_EX | libc::LOCK_NB).unwrap();

        let error = storage.lock_layer_shared(&digest).unwrap_err();
        let message = format!("{:#}", error);
        assert!(
            message.contains(&format!("layer {} is locked", digest)),
            "unexpected error: {}",
            message
        );
    }

    #[test]
    fn lock_layer_for_prune_does_not_truncate_existing_lock() {
        let temp_dir = TempDir::new().unwrap();
        let storage_remove = storage_remove_in(&temp_dir).unwrap();
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("layers")
            .join(test_digest("layer").to_string());
        ensure_parent_dir(&lock_path).unwrap();
        fs::write(&lock_path, b"existing layer lock contents").unwrap();

        match storage_remove.lock_layer_for_prune(&test_digest("layer")) {
            LayerLockResult::Acquired(_lock) => {}
            LayerLockResult::Failed => panic!("failed to acquire an unlocked layer lock"),
            LayerLockResult::Error(error) => {
                panic!("unexpected error locking layer: {:#}", error)
            }
        }

        assert_eq!(
            fs::read(&lock_path).unwrap(),
            b"existing layer lock contents"
        );
    }

    #[test]
    fn layer_lock_for_prune_fails_on_existing_shared_lock() {
        let temp_dir = TempDir::new().unwrap();
        let storage_remove = storage_remove_in(&temp_dir).unwrap();
        let digest = test_digest("layer");
        let lock_path = temp_dir
            .path()
            .join("storage")
            .join("locks")
            .join("layers")
            .join(digest.to_string());
        ensure_parent_dir(&lock_path).unwrap();
        let lock_file = open_lock_file(&lock_path).unwrap();
        flock(&lock_file, libc::LOCK_SH | libc::LOCK_NB).unwrap();

        // a separately opened fd conflicts even within the same process,
        // because flock locks belong to open file descriptions, not processes
        match storage_remove.lock_layer_for_prune(&digest) {
            LayerLockResult::Failed => {}
            LayerLockResult::Acquired(_) => panic!("prune unexpectedly acquired a locked layer"),
            LayerLockResult::Error(error) => {
                panic!("unexpected error locking layer: {:#}", error)
            }
        }
    }

    #[test]
    fn read_manifest_bytes_reports_missing_file_io_error() {
        let temp_dir = TempDir::new().unwrap();
        let storage = storage_in(&temp_dir).unwrap();

        let error = storage
            .read_manifest_bytes(&test_digest("missing"))
            .unwrap_err();
        let io_error = error
            .chain()
            .find_map(|error| error.downcast_ref::<io::Error>())
            .expect("error chain should include the underlying io::Error");

        assert_eq!(io_error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn oci_whiteout_target_name_rejects_dot_components() {
        assert_eq!(
            oci_whiteout_target_name(OsStr::new(".wh.file")),
            Some(OsStr::new("file"))
        );
        assert_eq!(oci_whiteout_target_name(OsStr::new(".wh.")), None);
        assert_eq!(oci_whiteout_target_name(OsStr::new(".wh..")), None);
        assert_eq!(oci_whiteout_target_name(OsStr::new(".wh...")), None);
        assert_eq!(oci_whiteout_target_name(OsStr::new(".wh.a/b")), None);
    }
}
