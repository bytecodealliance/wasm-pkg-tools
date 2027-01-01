//! A `Cache` implementation for a filesystem

use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::Context;
use digest_io::IoWrapper;
use etcetera::BaseStrategy;
use futures_util::{StreamExt, TryStreamExt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::io::{ReaderStream, StreamReader};
use wasm_pkg_common::{
    Error,
    digest::ContentDigest,
    package::{PackageRef, Version},
};

use crate::{ContentStream, Release};

use super::Cache;

const LAYOUT_DIR: &str = "v2";

#[derive(Clone)]
pub struct FileCache {
    root: PathBuf,
}

impl std::fmt::Display for FileCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.root.display())
    }
}

impl FileCache {
    /// Creates a new file cache that stores data in the given directory.
    pub async fn new(root: impl AsRef<Path>) -> anyhow::Result<Self> {
        tokio::fs::create_dir_all(&root)
            .await
            .context("Unable to create cache directory")?;
        Ok(Self {
            root: root.as_ref().to_path_buf(),
        })
    }

    /// Returns a cache setup to use the global default cache path if it can be determined,
    /// otherwise this will error
    pub async fn global_cache() -> anyhow::Result<Self> {
        Self::new(Self::global_cache_path().context("couldn't find global cache path")?).await
    }

    /// Returns the global default cache path if it can be determined, otherwise returns None
    pub fn global_cache_path() -> Option<PathBuf> {
        etcetera::choose_base_strategy()
            .ok()
            .map(|strat| strat.cache_dir().join("wasm-pkg"))
    }

    /// Returns the path of the blob with the given digest.
    fn data_path(&self, digest: &ContentDigest) -> PathBuf {
        match digest {
            ContentDigest::Sha256 { hex } => self
                .root
                .join(LAYOUT_DIR)
                .join("blobs")
                .join("sha256")
                .join(hex),
        }
    }

    /// Returns the path of the cached release metadata.
    fn release_path(&self, package: &PackageRef, version: &Version) -> PathBuf {
        self.root
            .join(LAYOUT_DIR)
            .join("releases")
            .join(package.namespace().as_ref())
            .join(package.name().as_ref())
            .join(format!("{version}.json"))
    }
}

#[derive(serde::Serialize)]
struct ReleaseInfoBorrowed<'a> {
    version: &'a Version,
    content_digest: &'a ContentDigest,
}

impl<'a> From<&'a Release> for ReleaseInfoBorrowed<'a> {
    fn from(release: &'a Release) -> Self {
        Self {
            version: &release.version,
            content_digest: &release.content_digest,
        }
    }
}

#[derive(serde::Deserialize)]
struct ReleaseInfoOwned {
    version: Version,
    content_digest: ContentDigest,
}

impl From<ReleaseInfoOwned> for Release {
    fn from(info: ReleaseInfoOwned) -> Self {
        Self {
            version: info.version,
            content_digest: info.content_digest,
        }
    }
}

/// Opens the file at `path` and hashes its contents, returning `None` if it
/// does not exist. The returned handle is rewound to the start, so the
/// content served from it is exactly the content that was hashed.
async fn open_and_digest(path: &Path) -> std::io::Result<Option<(std::fs::File, ContentDigest)>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut hasher = IoWrapper(Sha256::new());
        std::io::copy(&mut file, &mut hasher)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(Some((file, hasher.0.into())))
    })
    .await
    .map_err(std::io::Error::other)?
}

impl Cache for FileCache {
    async fn put_data(&self, digest: ContentDigest, data: ContentStream) -> Result<(), Error> {
        let path = self.data_path(&digest);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| Error::CacheError(e.into()))?;
        }
        // Write to a temporary file and move it into place only once the
        // content is complete and matches its digest, so an interrupted or
        // corrupt download never appears under the digest's name.
        let root = self.root.clone();
        let (file, temp_path) =
            tokio::task::spawn_blocking(move || tempfile::NamedTempFile::new_in(root))
                .await
                .map_err(std::io::Error::other)
                .and_then(|res| res)
                .map_err(|e| {
                    Error::CacheError(anyhow::anyhow!("Unable to create file for cache {e}"))
                })?
                .into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let mut buf = StreamReader::new(
            digest
                .validating_stream(data)
                .map_err(std::io::Error::other)
                .boxed(),
        );
        tokio::io::copy(&mut buf, &mut file)
            .await
            .map_err(|e| match e.downcast::<Error>() {
                Ok(e) => e,
                Err(e) => Error::CacheError(e.into()),
            })?;
        file.flush()
            .await
            .map_err(|e| Error::CacheError(e.into()))?;
        drop(file);
        tokio::task::spawn_blocking(move || temp_path.persist(&path).map_err(|e| e.error))
            .await
            .map_err(std::io::Error::other)
            .and_then(|res| res)
            .map_err(|e| Error::CacheError(anyhow::anyhow!("Unable to move data into cache: {e}")))
    }

    async fn get_data(&self, digest: &ContentDigest) -> Result<Option<ContentStream>, Error> {
        let path = self.data_path(digest);
        // Entries written by older versions may be truncated, so verify the
        // content before trusting it and treat a mismatch as a cache miss.
        // The corrupt entry is left in place rather than removed: another
        // process may have just replaced it with good content, and the next
        // `put_data` atomically overwrites it anyway.
        let file = match open_and_digest(&path)
            .await
            .map_err(|e| Error::CacheError(e.into()))?
        {
            None => return Ok(None),
            Some((file, got)) if &got == digest => tokio::fs::File::from_std(file),
            Some((_, got)) => {
                tracing::warn!(path = %path.display(), expected = %digest, %got, "ignoring corrupt cache entry");
                return Ok(None);
            }
        };

        Ok(Some(
            ReaderStream::new(file).map_err(Error::IoError).boxed(),
        ))
    }

    async fn put_release(&self, package: &PackageRef, release: &Release) -> Result<(), Error> {
        let path = self.release_path(package, &release.version);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| Error::CacheError(e.into()))?;
        }
        tokio::fs::write(
            path,
            serde_json::to_string(&ReleaseInfoBorrowed::from(release)).map_err(|e| {
                Error::CacheError(anyhow::anyhow!("Error serializing data to disk: {e}"))
            })?,
        )
        .await
        .map(|_| ())
        .map_err(|e| Error::CacheError(anyhow::anyhow!("Error writing to disk: {e}")))
    }

    async fn get_release(
        &self,
        package: &PackageRef,
        version: &Version,
    ) -> Result<Option<Release>, Error> {
        let path = self.release_path(package, version);
        let exists = tokio::fs::try_exists(&path).await.map_err(|e| {
            Error::CacheError(anyhow::anyhow!("Error checking if file exists: {e}"))
        })?;
        if !exists {
            return Ok(None);
        }
        let data = tokio::fs::read(path)
            .await
            .map_err(|e| Error::CacheError(anyhow::anyhow!("Error reading from disk: {e}")))?;
        let release: ReleaseInfoOwned = serde_json::from_slice(&data).map_err(|e| {
            Error::CacheError(anyhow::anyhow!("Error deserializing data from disk: {e}"))
        })?;
        Ok(Some(release.into()))
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use futures_util::stream;

    use super::*;

    fn digest_of(data: &[u8]) -> ContentDigest {
        Sha256::new_with_prefix(data).into()
    }

    fn stream_of(chunks: Vec<Result<Bytes, Error>>) -> ContentStream {
        stream::iter(chunks).boxed()
    }

    async fn cached(cache: &FileCache, digest: &ContentDigest) -> Option<BytesMut> {
        let data = cache.get_data(digest).await.unwrap()?;
        Some(data.try_collect().await.unwrap())
    }

    async fn entries(cache: &FileCache) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut dirs = vec![cache.root.clone()];
        while let Some(dir) = dirs.pop() {
            let mut entries = tokio::fs::read_dir(dir).await.unwrap();
            while let Some(entry) = entries.next_entry().await.unwrap() {
                let path = entry.path();
                if entry.file_type().await.unwrap().is_dir() {
                    dirs.push(path);
                } else {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        paths
    }

    #[tokio::test]
    async fn round_trips_data() {
        let temp = tempfile::tempdir().unwrap();
        let cache = FileCache::new(temp.path()).await.unwrap();
        let digest = digest_of(b"complete");

        cache
            .put_data(
                digest.clone(),
                stream_of(vec![Ok(Bytes::from_static(b"complete"))]),
            )
            .await
            .unwrap();

        assert_eq!(cached(&cache, &digest).await.unwrap(), &b"complete"[..]);
        assert_eq!(entries(&cache).await, [cache.data_path(&digest)]);
    }

    #[tokio::test]
    async fn interrupted_download_is_not_cached() {
        let temp = tempfile::tempdir().unwrap();
        let cache = FileCache::new(temp.path()).await.unwrap();
        let digest = digest_of(b"complete");

        let result = cache
            .put_data(
                digest.clone(),
                stream_of(vec![
                    Ok(Bytes::from_static(b"compl")),
                    Err(Error::IoError(std::io::Error::other("connection reset"))),
                ]),
            )
            .await;

        assert!(result.is_err());
        assert!(cached(&cache, &digest).await.is_none());
        assert!(entries(&cache).await.is_empty());
    }

    #[tokio::test]
    async fn content_not_matching_its_digest_is_not_cached() {
        let temp = tempfile::tempdir().unwrap();
        let cache = FileCache::new(temp.path()).await.unwrap();
        let digest = digest_of(b"complete");

        let result = cache
            .put_data(
                digest.clone(),
                stream_of(vec![Ok(Bytes::from_static(b"compl"))]),
            )
            .await;

        assert!(matches!(result, Err(Error::InvalidContent(_))));
        assert!(cached(&cache, &digest).await.is_none());
        assert!(entries(&cache).await.is_empty());
    }

    #[tokio::test]
    async fn corrupt_entry_is_a_miss_and_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let cache = FileCache::new(temp.path()).await.unwrap();
        let digest = digest_of(b"complete");
        // A truncated blob left behind by an interrupted write.
        let path = cache.data_path(&digest);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(path, b"compl").await.unwrap();

        assert!(cached(&cache, &digest).await.is_none());

        cache
            .put_data(
                digest.clone(),
                stream_of(vec![Ok(Bytes::from_static(b"complete"))]),
            )
            .await
            .unwrap();
        assert_eq!(cached(&cache, &digest).await.unwrap(), &b"complete"[..]);
        assert_eq!(entries(&cache).await, [cache.data_path(&digest)]);
    }

    #[tokio::test]
    async fn cache_paths_are_filesystem_safe_and_releases_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let cache = FileCache::new(temp.path()).await.unwrap();
        let package: PackageRef = "wasi:http".parse().unwrap();
        let version: Version = "0.2.0".parse().unwrap();
        let release = Release {
            version: version.clone(),
            content_digest: digest_of(b"complete"),
        };

        cache.put_release(&package, &release).await.unwrap();

        let release_path = cache.release_path(&package, &version);
        let blob_path = cache.data_path(&release.content_digest);
        for path in [&release_path, &blob_path] {
            assert!(
                path.components()
                    .all(|c| !c.as_os_str().to_string_lossy().contains(':'))
            );
        }
        assert_eq!(entries(&cache).await, [release_path]);

        let got = cache
            .get_release(&package, &version)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.version, version);
        assert_eq!(got.content_digest, release.content_digest);
    }
}
