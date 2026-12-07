//! Backblaze B2, where mapblobs and chkblobs are kept for good.
//!
//! Callers use the [`Backblaze`] trait, which deals only in hashes and the
//! typed blobs of the `bwblob` crate: buckets, object names, authorization,
//! upload URLs and retries are all handled here. Get one from [`from_env`]:
//!
//! - `BACKBLAZE_LOCAL_DIR=<dir>`: a local directory stands in for B2, for
//!   development and tests. Processes that share the directory share the store.
//! - `BACKBLAZE_KEY_ID` and `BACKBLAZE_APPLICATION_KEY`: real B2.
//!
//! Exactly one of the two must be configured; setting both is an error.
//!
//! There is no "disabled" mode: every process has somewhere real to put blobs.
//!
//! Both stores run the same verification. Every blob is addressed by the
//! sha256 of its contents, and nothing is stored, or handed back, unless it
//! hashes to that address. Hashing a whole file, and chkblob decoding, runs on
//! blocking threads; a streamed download is hashed chunk by chunk as it passes.
//!
//! `api` is the thin layer over B2's HTTP calls underneath all this.

mod api;
mod objects;
mod session;
#[cfg(test)]
mod test;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use bwblob::{Chkblob, ChkblobHash, EncodedChkblob, MapblobHash};
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt};
use sha2::Digest;
use tracing::info;

use crate::api::B2Error;
use crate::objects::{Body, Bucket, LocalObjects, Objects, RemoteObjects};

/// A blob's bytes, streamed.
pub type ByteStream = std::pin::Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("not found")]
    NotFound,
    /// A stored object whose name is not a hash.
    #[error("stored object name is not a blob hash: {0:?}")]
    InvalidHash(String),
    /// The bytes do not match their hash, or a chkblob does not decode.
    #[error("corrupt blob: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<B2Error> for BlobError {
    fn from(e: B2Error) -> Self {
        match e {
            B2Error::NotFound(_) => BlobError::NotFound,
            e => BlobError::Other(e.into()),
        }
    }
}

impl From<io::Error> for BlobError {
    fn from(e: io::Error) -> Self {
        BlobError::Other(e.into())
    }
}

impl From<bwblob::BlobError> for BlobError {
    fn from(e: bwblob::BlobError) -> Self {
        match e {
            bwblob::BlobError::Corrupt(why) => BlobError::Corrupt(why),
            bwblob::BlobError::Io(e) => e.into(),
        }
    }
}

impl From<tokio::task::JoinError> for BlobError {
    fn from(e: tokio::task::JoinError) -> Self {
        BlobError::Other(e.into())
    }
}

/// Run CPU-bound or blocking work off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, BlobError> + Send + 'static,
) -> Result<T, BlobError> {
    tokio::task::spawn_blocking(f).await?
}

// async_trait marks each method #[must_use] on top of the boxed future.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Backblaze: Send + Sync {
    /// Stream a mapblob. If the bytes turn out not to hash to `hash`, the
    /// stream's last item is an error, and everything before it must be
    /// treated as bad too.
    async fn get_mapblob(&self, hash: MapblobHash) -> Result<ByteStream, BlobError>;

    /// Store the map file at `file` as mapblob `hash`. Read from disk, never
    /// held in memory. Fails with [`BlobError::Corrupt`] if it does not hash
    /// to `hash`. Storing a blob that is already there does nothing.
    async fn put_mapblob(&self, hash: MapblobHash, file: &Path) -> Result<(), BlobError>;

    /// A chk, decoded and checked against `hash`.
    async fn get_chkblob(&self, hash: ChkblobHash) -> Result<Chkblob, BlobError>;

    /// Store an encoded chkblob under the hash of its chk. It is decoded and
    /// checked first, so a chkblob that does not decode to its hash fails with
    /// [`BlobError::Corrupt`]. Encoding is the caller's job (see
    /// [`Chkblob::encode`]), so that the same bytes can go to other stores
    /// without compressing twice. Storing a blob that is already there does
    /// nothing.
    async fn put_chkblob(&self, chkblob: &EncodedChkblob) -> Result<(), BlobError>;

    /// The hash of every stored chkblob, in order. Remote B2 needs the
    /// `listFiles` capability for this.
    fn chkblob_hashes(&self) -> BoxStream<'_, Result<ChkblobHash, BlobError>>;

    /// What this store is, for logs: "Backblaze B2", "local directory ...".
    fn describe(&self) -> String;

    /// Download mapblob `hash` to `dest`, which appears only once the whole
    /// blob has arrived and checked out.
    async fn get_mapblob_to_file(&self, hash: MapblobHash, dest: &Path) -> Result<(), BlobError>;
}

/// The store named by the environment; see the crate docs.
pub fn from_env(client: reqwest::Client) -> anyhow::Result<Arc<dyn Backblaze>> {
    let var = |name| std::env::var(name).ok();
    let store = match choose_store(
        var("BACKBLAZE_LOCAL_DIR"),
        var("BACKBLAZE_KEY_ID"),
        var("BACKBLAZE_APPLICATION_KEY"),
    )? {
        StoreConfig::Local(dir) => local(dir)?,
        StoreConfig::Remote {
            key_id,
            application_key,
        } => remote(client, key_id, application_key),
    };
    info!(store = %store.describe(), "Backblaze store ready");
    Ok(store)
}

#[derive(Debug, PartialEq, Eq)]
enum StoreConfig {
    Local(String),
    Remote {
        key_id: String,
        application_key: String,
    },
}

/// A local directory alongside B2 credentials is refused rather than
/// resolved: whichever one won, a misconfigured production process would
/// quietly keep blobs somewhere other than intended.
fn choose_store(
    local_dir: Option<String>,
    key_id: Option<String>,
    application_key: Option<String>,
) -> anyhow::Result<StoreConfig> {
    match (local_dir, key_id, application_key) {
        (Some(dir), None, None) => Ok(StoreConfig::Local(dir)),
        (None, Some(key_id), Some(application_key)) => Ok(StoreConfig::Remote {
            key_id,
            application_key,
        }),
        (Some(_), _, _) => anyhow::bail!(
            "BACKBLAZE_LOCAL_DIR cannot be set together with BACKBLAZE_KEY_ID or \
             BACKBLAZE_APPLICATION_KEY: unset one or the other"
        ),
        (None, _, _) => anyhow::bail!(
            "set both BACKBLAZE_KEY_ID and BACKBLAZE_APPLICATION_KEY, \
             or BACKBLAZE_LOCAL_DIR to keep blobs in a local directory instead"
        ),
    }
}

/// The real Backblaze B2.
fn remote(client: reqwest::Client, key_id: String, application_key: String) -> Arc<dyn Backblaze> {
    Arc::new(Store(RemoteObjects::new(client, key_id, application_key)))
}

/// A local directory standing in for B2. Created if missing.
fn local(dir: impl Into<PathBuf>) -> io::Result<Arc<dyn Backblaze>> {
    Ok(Arc::new(Store(LocalObjects::new(dir)?)))
}

/// The one implementation of [`Backblaze`], over either storage layer, so
/// every hash check and encoding rule is shared by the real and local stores.
struct Store<O>(O);

#[async_trait]
impl<O: Objects + 'static> Backblaze for Store<O> {
    async fn get_mapblob(&self, hash: MapblobHash) -> Result<ByteStream, BlobError> {
        let stream = self.0.get(Bucket::Mapblob, &hash.to_string()).await?;
        Ok(verify_mapblob(hash, stream))
    }

    async fn get_mapblob_to_file(&self, hash: MapblobHash, dest: &Path) -> Result<(), BlobError> {
        let mut stream = verified(hash, self.0.get(Bucket::Mapblob, &hash.to_string()).await?);
        let partial = PathBuf::from(format!(
            "{}.{}.partial",
            dest.display(),
            uuid::Uuid::new_v4().as_simple()
        ));
        let result = async {
            let mut file = tokio::fs::File::create(&partial).await?;
            while let Some(chunk) = stream.next().await {
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk?).await?;
            }
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            tokio::fs::rename(&partial, dest).await?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&partial).await;
        }
        result
    }

    async fn put_mapblob(&self, hash: MapblobHash, file: &Path) -> Result<(), BlobError> {
        let name = hash.to_string();
        if self.0.exists(Bucket::Mapblob, &name).await? {
            return Ok(());
        }
        let owned = file.to_path_buf();
        let (len, sha1, actual) = blocking(move || hash_file(&owned)).await?;
        if actual != hash {
            return Err(BlobError::Corrupt(format!(
                "{} hashes to {actual}, expected {hash}",
                file.display()
            )));
        }
        self.0
            .put(Bucket::Mapblob, &name, Body::File(file), len, &sha1)
            .await
    }

    async fn get_chkblob(&self, hash: ChkblobHash) -> Result<Chkblob, BlobError> {
        let mut stream = self.0.get(Bucket::Chkblob, &hash.to_string()).await?;
        let mut encoded = Vec::new();
        while let Some(chunk) = stream.next().await {
            encoded.extend_from_slice(&chunk?);
            // Compressed, it can only be smaller than the largest chk.
            if encoded.len() > bwblob::MAX_CHK_SIZE {
                return Err(BlobError::Corrupt(format!(
                    "chkblob {hash} is over {} bytes",
                    bwblob::MAX_CHK_SIZE
                )));
            }
        }
        let encoded = EncodedChkblob::from_stored(encoded, hash);
        blocking(move || Ok(encoded.decode()?)).await
    }

    async fn put_chkblob(&self, chkblob: &EncodedChkblob) -> Result<(), BlobError> {
        let name = chkblob.hash().to_string();
        if self.0.exists(Bucket::Chkblob, &name).await? {
            return Ok(());
        }
        let bytes = Bytes::copy_from_slice(chkblob.as_bytes());
        let sha1 = {
            let chkblob = chkblob.clone();
            blocking(move || {
                chkblob.decode()?;
                Ok(format!("{:x}", sha1::Sha1::digest(chkblob.as_bytes())))
            })
            .await?
        };
        let len = bytes.len() as u64;
        self.0
            .put(Bucket::Chkblob, &name, Body::Bytes(bytes), len, &sha1)
            .await
    }

    fn chkblob_hashes(&self) -> BoxStream<'_, Result<ChkblobHash, BlobError>> {
        Box::pin(async_stream::try_stream! {
            let mut start = None;
            loop {
                let page = self.0.list(Bucket::Chkblob, start.as_deref()).await?;
                for name in page.names {
                    yield name.parse().map_err(|_| BlobError::InvalidHash(name))?;
                }
                match page.next {
                    Some(next) => start = Some(next),
                    None => break,
                }
            }
        })
    }

    fn describe(&self) -> String {
        self.0.describe()
    }
}

/// Pass `stream` through, and end it with [`BlobError::Corrupt`] if the bytes
/// do not hash to `hash`.
fn verified(
    hash: MapblobHash,
    mut stream: ByteStream,
) -> BoxStream<'static, Result<Bytes, BlobError>> {
    Box::pin(async_stream::try_stream! {
        let mut hasher = sha2::Sha256::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            hasher.update(&chunk);
            yield chunk;
        }
        let actual = MapblobHash::from_bytes(hasher.finalize().into());
        if actual != hash {
            Err(BlobError::Corrupt(format!("blob hashes to {actual}, expected {hash}")))?;
        }
    })
}

/// Pass a mapblob `stream` from anywhere through, and end it with an
/// `InvalidData` error if the bytes do not hash to `hash`.
pub fn verify_mapblob(hash: MapblobHash, stream: ByteStream) -> ByteStream {
    Box::pin(verified(hash, stream).map(|chunk| {
        chunk.map_err(|e| match e {
            BlobError::Corrupt(why) => io::Error::new(io::ErrorKind::InvalidData, why),
            e => io::Error::other(e),
        })
    }))
}

/// Size, sha1 and sha256 of a file, read once in chunks. Blocking.
fn hash_file(path: &Path) -> Result<(u64, String, MapblobHash), BlobError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut sha1 = sha1::Sha1::new();
    let mut sha256 = sha2::Sha256::new();
    let mut len = 0u64;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha1.update(&buf[..n]);
        sha256.update(&buf[..n]);
        len += n as u64;
    }
    Ok((
        len,
        format!("{:x}", sha1.finalize()),
        MapblobHash::from_bytes(sha256.finalize().into()),
    ))
}

#[cfg(test)]
mod choose_store_tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn exactly_one_store_must_be_configured() {
        assert_eq!(
            choose_store(s("/blobs"), None, None).unwrap(),
            StoreConfig::Local("/blobs".into())
        );
        assert_eq!(
            choose_store(None, s("id"), s("key")).unwrap(),
            StoreConfig::Remote {
                key_id: "id".into(),
                application_key: "key".into()
            }
        );
        for (dir, id, key) in [
            (s("/blobs"), s("id"), s("key")),
            (s("/blobs"), s("id"), None),
            (s("/blobs"), None, s("key")),
            (None, s("id"), None),
            (None, None, s("key")),
            (None, None, None),
        ] {
            assert!(
                choose_store(dir.clone(), id.clone(), key.clone()).is_err(),
                "{dir:?} {id:?} {key:?}"
            );
        }
    }
}

#[cfg(test)]
mod store_tests {
    //! The [`Backblaze`] contract, run against the local store (the shared
    //! `Store` code is the same for remote B2).

    use super::*;

    fn map_hash(bytes: &[u8]) -> MapblobHash {
        MapblobHash::from_bytes(sha2::Sha256::digest(bytes).into())
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "backblaze-test-{}",
            uuid::Uuid::new_v4().as_simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn collect(mut stream: ByteStream) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(chunk) = stream.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(out)
    }

    fn encoded(chk: &[u8]) -> EncodedChkblob {
        Chkblob::new(chk.to_vec()).encode().unwrap()
    }

    #[tokio::test]
    async fn mapblob_round_trips_through_a_file() {
        let dir = temp_dir();
        let store = local(dir.join("store")).unwrap();
        let map = b"not really an mpq".repeat(1000);
        let hash = map_hash(&map);
        let src = dir.join("upload.scx");
        std::fs::write(&src, &map).unwrap();

        store.put_mapblob(hash, &src).await.unwrap();
        // Again: already there, so a no-op rather than an error.
        store.put_mapblob(hash, &src).await.unwrap();

        assert_eq!(
            collect(store.get_mapblob(hash).await.unwrap())
                .await
                .unwrap(),
            map
        );

        let dest = dir.join("download.scx");
        store.get_mapblob_to_file(hash, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), map);
    }

    #[tokio::test]
    async fn mapblob_put_refuses_a_file_that_is_not_its_hash() {
        let dir = temp_dir();
        let store = local(dir.join("store")).unwrap();
        let src = dir.join("upload.scx");
        std::fs::write(&src, b"these bytes").unwrap();
        let wrong = map_hash(b"other bytes");

        let err = store.put_mapblob(wrong, &src).await.unwrap_err();
        assert!(matches!(err, BlobError::Corrupt(_)), "{err}");
        assert!(matches!(
            store.get_mapblob(wrong).await,
            Err(BlobError::NotFound)
        ));
    }

    #[tokio::test]
    async fn mapblob_get_flags_bytes_that_changed_in_storage() {
        let dir = temp_dir();
        let store = local(dir.join("store")).unwrap();
        let map = b"original".to_vec();
        let hash = map_hash(&map);
        let src = dir.join("upload.scx");
        std::fs::write(&src, &map).unwrap();
        store.put_mapblob(hash, &src).await.unwrap();

        // Rot the stored object behind the store's back.
        std::fs::write(
            dir.join("store")
                .join(Bucket::Mapblob.name())
                .join(hash.to_string()),
            b"rotted!!",
        )
        .unwrap();

        let err = collect(store.get_mapblob(hash).await.unwrap())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let dest = dir.join("download.scx");
        let err = store.get_mapblob_to_file(hash, &dest).await.unwrap_err();
        assert!(matches!(err, BlobError::Corrupt(_)), "{err}");
        assert!(!dest.exists(), "a bad download must not appear at dest");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "no partial file left behind (just store/ and upload.scx)"
        );
    }

    #[tokio::test]
    async fn chkblob_round_trips_and_is_stored_in_the_postgres_encoding() {
        let dir = temp_dir();
        let store = local(dir.join("store")).unwrap();
        let chk = Chkblob::new(b"VER \x02\x00\x00\x00\xcd\x00".repeat(500));
        let encoded = chk.encode().unwrap();

        store.put_chkblob(&encoded).await.unwrap();
        store.put_chkblob(&encoded).await.unwrap();

        assert_eq!(store.get_chkblob(chk.hash()).await.unwrap(), chk);
        let on_disk = std::fs::read(
            dir.join("store")
                .join(Bucket::Chkblob.name())
                .join(chk.hash().to_string()),
        )
        .unwrap();
        assert_eq!(on_disk, encoded.as_bytes());
    }

    #[tokio::test]
    async fn chkblob_put_refuses_a_chk_that_is_not_its_hash() {
        let store = local(temp_dir()).unwrap();
        let wrong = encoded(b"other").hash();
        let mislabelled = EncodedChkblob::from_stored(encoded(b"chk").into_bytes(), wrong);
        let err = store.put_chkblob(&mislabelled).await.unwrap_err();
        assert!(matches!(err, BlobError::Corrupt(_)), "{err}");
        assert!(matches!(
            store.get_chkblob(wrong).await,
            Err(BlobError::NotFound)
        ));
    }

    #[tokio::test]
    async fn chkblob_hashes_lists_every_one_across_pages() {
        let store = local(temp_dir()).unwrap();
        // More than one local page (1000).
        let mut expected = Vec::new();
        for i in 0..1203u32 {
            let chk = encoded(&i.to_le_bytes());
            store.put_chkblob(&chk).await.unwrap();
            expected.push(chk.hash());
        }
        expected.sort();

        let listed: Vec<ChkblobHash> = store.chkblob_hashes().map(Result::unwrap).collect().await;
        assert_eq!(listed, expected);
    }

    #[tokio::test]
    async fn listing_reports_a_stored_name_that_is_not_a_hash() {
        let dir = temp_dir();
        let store = local(&dir).unwrap();
        std::fs::write(dir.join(Bucket::Chkblob.name()).join("stray.txt"), b"x").unwrap();
        let listed: Vec<_> = store.chkblob_hashes().collect().await;
        assert!(
            matches!(&listed[..], [Err(BlobError::InvalidHash(name))] if name == "stray.txt"),
            "{listed:?}"
        );
    }

    #[tokio::test]
    async fn local_stores_sharing_a_directory_share_blobs() {
        let dir = temp_dir();
        let writer = local(&dir).unwrap();
        let reader = local(&dir).unwrap();
        let chk = Chkblob::new(b"shared".to_vec());
        writer.put_chkblob(&chk.encode().unwrap()).await.unwrap();
        assert_eq!(reader.get_chkblob(chk.hash()).await.unwrap(), chk);
    }
}

#[cfg(test)]
mod live_tests {
    //! Against real B2, and read-only, so a read-only key is enough:
    //! `BACKBLAZE_KEY_ID=... BACKBLAZE_APPLICATION_KEY=... cargo test -p backblaze -- --ignored live_`

    use super::*;

    fn objects() -> RemoteObjects {
        RemoteObjects::new(
            reqwest::Client::new(),
            std::env::var("BACKBLAZE_KEY_ID").unwrap(),
            std::env::var("BACKBLAZE_APPLICATION_KEY").unwrap(),
        )
    }

    /// The first page is asked for with no start name; what it lists exists by
    /// name, decodes to its hash, and a name that was never stored does not.
    #[tokio::test]
    #[ignore]
    async fn live_listing_existence_and_reads_agree() {
        let store = Store(objects());
        let first: Vec<ChkblobHash> = store
            .chkblob_hashes()
            .take(3)
            .map(Result::unwrap)
            .collect()
            .await;
        assert_eq!(first.len(), 3, "the chkblob bucket has chkblobs");
        assert!(first.windows(2).all(|w| w[0] < w[1]), "{first:?}");

        let objects = objects();
        for hash in &first {
            assert!(objects
                .exists(Bucket::Chkblob, &hash.to_string())
                .await
                .unwrap());
            assert_eq!(store.get_chkblob(*hash).await.unwrap().hash(), *hash);
        }
        assert!(!objects
            .exists(Bucket::Chkblob, &"0".repeat(64))
            .await
            .unwrap());
        assert!(matches!(
            store.get_chkblob(ChkblobHash::from_bytes([0; 32])).await,
            Err(BlobError::NotFound)
        ));
    }
}
