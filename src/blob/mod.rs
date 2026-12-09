//! Blobs are Files stored on disks that are then hard-linked into their final location, this allows
//! for fast and quick IO and tree creation/deploying.

pub mod error;

use futures_util::StreamExt;
use snafu::ResultExt;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
use tokio::{
    fs::{self, File},
    io::AsyncWriteExt,
    task,
};
use treeup_core::downloader::BlobDownloader;

use crate::{
    blob::error::Error,
    utils::{atomic::atomic_rename, permissions::Permissions},
};
use error::{DownloaderSnafu, HashDecodeSnafu, IoSnafu, Result};

/// A reference to a Blob, containing all information that may be required for deploying.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Hash, PartialEq, Eq)]
pub struct BlobRef {
    hash: String,
    pub size: u64,

    #[serde(flatten)]
    #[serde(default)]
    permissions: Permissions,
}

impl BlobRef {
    /// Get the path on-disk of this Blob
    pub async fn local_path_with_parent(&self, blobs_path: &Path) -> io::Result<PathBuf> {
        let parent_path = blobs_path.join(&self.hash[..2]);
        fs::create_dir_all(&parent_path).await?;
        Ok(parent_path.join(&self.hash[2..]))
    }

    /// Get the path on-disk of this Blob
    ///
    /// Does not try to automatically create the parent directory.
    #[must_use]
    pub fn local_path(&self, blobs_path: &Path) -> PathBuf {
        let parent_path = blobs_path.join(&self.hash[..2]);
        parent_path.join(&self.hash[2..])
    }

    pub async fn exists(&self, blobs_path: &Path) -> io::Result<bool> {
        let path = self.local_path(blobs_path);

        fs::try_exists(&path).await
    }

    /// Download the referenced Blob onto disk
    pub async fn download(
        &self,
        blobs_path: &Path,
        downloader: Arc<impl BlobDownloader>,
    ) -> Result<()> {
        let path = self
            .local_path_with_parent(blobs_path)
            .await
            .context(IoSnafu)?;
        let hash_raw = hex::decode(&self.hash).context(HashDecodeSnafu {
            hash: self.hash.clone(),
        })?;

        // If exists with the expected size, don't redownload.
        if fs::try_exists(&path).await? {
            let meta = fs::metadata(&path).await?;
            if meta.len() == self.size {
                return Ok(());
            }
            let _ = fs::remove_file(&path).await;
        }

        let tmp_path = path.with_extension(format!(
            "tmp.{}.{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let mut tmp_file = File::create(&tmp_path).await?;

        let mut stream = Box::pin(
            downloader
                .fetch_blob(&hash_raw)
                .await
                .context(DownloaderSnafu)?,
        );

        let mut hasher = blake3::Hasher::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context(DownloaderSnafu)?;
            hasher.write_all(&chunk)?;
            tmp_file.write_all(&chunk).await?;
        }

        drop(tmp_file);

        let calc_hash = hasher.finalize();
        if hash_raw != calc_hash.as_slice() {
            fs::remove_file(tmp_path).await?;
            return Err(Error::HashError {
                expected: self.hash.clone(),
                received: calc_hash.to_hex().to_string(),
            });
        }

        // If it was deleted by another thread, ignore.
        if fs::try_exists(&tmp_path).await? {
            atomic_rename(tmp_path, path).await?;
        }
        Ok(())
    }

    /// Tries to clone a Blob from `old_repo` to `new_repo`.
    /// Not to be confused with `clone`.
    ///
    /// Returns whether it was found locally and used.
    pub async fn try_clone(
        &self,
        old_blobs_path: &Path,
        new_blobs_path: &Path,
    ) -> io::Result<bool> {
        if !self.exists(old_blobs_path).await? {
            return Ok(false);
        }

        let old_path = self.local_path(old_blobs_path);
        let new_path = self.local_path_with_parent(new_blobs_path).await?;

        match fs::hard_link(&old_path, &new_path).await {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(_) => {
                // Fallback to copying. Installers are commonly on removable media, and not on the same
                // partition.
                let tmp_path = new_path.with_extension(format!(
                    "tmp.{}.{}",
                    std::process::id(),
                    TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                if let Err(e) = fs::copy(&old_path, &tmp_path).await {
                    let _ = fs::remove_file(&tmp_path).await;
                    return Err(e);
                }
                if fs::try_exists(&new_path).await? {
                    let meta = fs::metadata(&new_path).await?;
                    if meta.len() == self.size {
                        let _ = fs::remove_file(&tmp_path).await;
                    } else {
                        // Existing blob is corrupt
                        let _ = fs::remove_file(&new_path).await;
                        if let Err(e) = atomic_rename(tmp_path.clone(), new_path.clone()).await {
                            let _ = fs::remove_file(&tmp_path).await;
                            return Err(e);
                        }
                    }
                } else {
                    if let Err(e) = atomic_rename(tmp_path.clone(), new_path.clone()).await {
                        let _ = fs::remove_file(&tmp_path).await;
                        return Err(e);
                    }
                    if fs::try_exists(&tmp_path).await? {
                        let _ = fs::remove_file(&tmp_path).await;
                    }
                }
            }
        }

        Ok(true)
    }

    pub async fn create<P: AsRef<Path>>(blobs_path: &Path, path: P) -> io::Result<Self> {
        let hash_path = path.as_ref().to_owned();
        let hash = task::spawn_blocking(|| {
            let mut hasher = blake3::Hasher::new();
            hasher.update_mmap_rayon(hash_path)?;
            Ok::<String, io::Error>(hasher.finalize().to_string())
        });

        let permissions = Permissions::get(&path).await?;
        let hash = hash.await.map_err(io::Error::other)??;

        let blob = BlobRef {
            hash: hash.clone(),
            size: fs::metadata(&path).await?.len(),

            permissions,
        };
        let blob_path = blob.local_path_with_parent(blobs_path).await?;

        match fs::hard_link(&path, &blob_path).await {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
            Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
                let tmp_path = blob_path.with_extension(format!(
                    "tmp.{}.{}",
                    std::process::id(),
                    TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
                ));
                if let Err(e) = fs::copy(&path, &tmp_path).await {
                    let _ = fs::remove_file(&tmp_path).await;
                    return Err(e);
                }
                if fs::try_exists(&blob_path).await? {
                    let meta = fs::metadata(&blob_path).await?;
                    if meta.len() == blob.size {
                        let _ = fs::remove_file(&tmp_path).await;
                    } else {
                        // Existing blob is corrupt
                        let _ = fs::remove_file(&blob_path).await;
                        if let Err(e) = atomic_rename(tmp_path.clone(), blob_path.clone()).await {
                            let _ = fs::remove_file(&tmp_path).await;
                            return Err(e);
                        }
                    }
                } else {
                    if let Err(e) = atomic_rename(tmp_path.clone(), blob_path.clone()).await {
                        let _ = fs::remove_file(&tmp_path).await;
                        return Err(e);
                    }
                    if fs::try_exists(&tmp_path).await? {
                        let _ = fs::remove_file(&tmp_path).await;
                    }
                }
            }
            e => e?,
        }

        Ok(blob)
    }

    pub async fn deploy(&self, blobs_path: &Path, deploy_path: &Path) -> io::Result<()> {
        let path = self.local_path(blobs_path);
        fs::hard_link(path, deploy_path).await?;

        Permissions::deploy(
            deploy_path,
            self.permissions.mode,
            self.permissions.uid,
            self.permissions.gid,
        )
        .await?;

        Ok(())
    }
}
