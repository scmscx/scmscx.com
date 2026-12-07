//! The storage layer under [`crate::Backblaze`]: named objects in buckets.
//!
//! Private to this crate. Callers see mapblobs and chkblobs; only this layer
//! knows there are buckets, that a bucket has both a name and an id, and how
//! the bytes get there. Hash checks and the chkblob encoding live one level up,
//! in `Store` (lib.rs), so the real B2 and the local stand-in run exactly the
//! same verification code.

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use sha1::{Digest, Sha1};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::api::{
    b2_download_file_by_name, b2_file_exists_by_name, b2_list_file_names, b2_upload_file,
};
use crate::session::Session;
use crate::{BlobError, ByteStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bucket {
    Mapblob,
    Chkblob,
}

impl Bucket {
    /// B2's bucket name, used for downloads; also the local directory name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Bucket::Mapblob => "seventyseven-mapblob",
            Bucket::Chkblob => "seventyseven-chkblob",
        }
    }

    /// B2's bucket id, used for uploads and listing.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Bucket::Mapblob => "784baffe8e56dc107ee50d1c",
            Bucket::Chkblob => "18eb0f8e7e262cd0ae250d1c",
        }
    }
}

/// What to upload. Uploads may be retried on a fresh upload URL, so the body
/// must be producible more than once: a file is reopened, bytes are cloned
/// (cheaply; `Bytes` is reference-counted).
pub(crate) enum Body<'a> {
    File(&'a Path),
    Bytes(Bytes),
}

impl Body<'_> {
    fn stream(&self) -> ByteStream {
        match self {
            Body::File(path) => {
                let path = path.to_path_buf();
                Box::pin(async_stream::try_stream! {
                    let mut chunks = ReaderStream::new(tokio::fs::File::open(&path).await?);
                    while let Some(chunk) = chunks.next().await {
                        yield chunk?;
                    }
                })
            }
            Body::Bytes(bytes) => Box::pin(futures::stream::iter([Ok(bytes.clone())])),
        }
    }
}

/// One page of names, and where the next one starts.
pub(crate) struct Page {
    pub names: Vec<String>,
    pub next: Option<String>,
}

// async_trait marks each method #[must_use] on top of the boxed future.
#[allow(clippy::double_must_use)]
#[async_trait]
pub(crate) trait Objects: Send + Sync {
    async fn get(&self, bucket: Bucket, name: &str) -> Result<ByteStream, BlobError>;
    async fn exists(&self, bucket: Bucket, name: &str) -> Result<bool, BlobError>;
    /// `len` and `sha1` describe `body` exactly. A mismatch must store nothing.
    async fn put(
        &self,
        bucket: Bucket,
        name: &str,
        body: Body<'_>,
        len: u64,
        sha1: &str,
    ) -> Result<(), BlobError>;
    /// Names in order, starting at `start` (inclusive).
    async fn list(&self, bucket: Bucket, start: Option<&str>) -> Result<Page, BlobError>;
    fn describe(&self) -> String;
}

// ---------------------------------------------------------------------------
// Backblaze B2
// ---------------------------------------------------------------------------

pub(crate) struct RemoteObjects {
    session: Session,
}

impl RemoteObjects {
    pub(crate) fn new(client: reqwest::Client, key_id: String, application_key: String) -> Self {
        Self {
            session: Session::new(client, key_id, application_key),
        }
    }
}

#[async_trait]
impl Objects for RemoteObjects {
    async fn get(&self, bucket: Bucket, name: &str) -> Result<ByteStream, BlobError> {
        let client = self.session.client();
        let stream = self
            .session
            .call(|account| async move {
                b2_download_file_by_name(client, &account, bucket.name(), name).await
            })
            .await?;
        Ok(Box::pin(
            stream.map(|chunk| chunk.map_err(io::Error::other)),
        ))
    }

    async fn exists(&self, bucket: Bucket, name: &str) -> Result<bool, BlobError> {
        let client = self.session.client();
        Ok(self
            .session
            .call(|account| async move {
                b2_file_exists_by_name(client, &account, bucket.name(), name).await
            })
            .await?)
    }

    async fn put(
        &self,
        bucket: Bucket,
        name: &str,
        body: Body<'_>,
        len: u64,
        sha1: &str,
    ) -> Result<(), BlobError> {
        let client = self.session.client();
        let body = &body;
        self.session
            .upload(bucket.id(), |url| async move {
                b2_upload_file(
                    client,
                    &url,
                    name,
                    len as usize,
                    sha1.to_string(),
                    body.stream(),
                )
                .await
            })
            .await?;
        Ok(())
    }

    async fn list(&self, bucket: Bucket, start: Option<&str>) -> Result<Page, BlobError> {
        let client = self.session.client();
        let page = self
            .session
            .call(|account| async move {
                b2_list_file_names(client, &account, bucket.id(), start, 10_000).await
            })
            .await?;
        Ok(Page {
            names: page.files.into_iter().map(|f| f.fileName).collect(),
            next: page.nextFileName,
        })
    }

    fn describe(&self) -> String {
        "Backblaze B2".to_string()
    }
}

// ---------------------------------------------------------------------------
// A local directory standing in for B2
// ---------------------------------------------------------------------------

/// B2 stand-in for local development and tests: `<root>/<bucket name>/<name>`.
///
/// Mimics B2 where callers could tell the difference: a missing object is
/// `NotFound`; an upload whose sha1 does not match stores nothing; a write is
/// all-or-nothing (temp file, then rename), so another process reading the
/// same directory never sees half an object; listing is in name order with an
/// inclusive start. Several processes may share one root.
pub(crate) struct LocalObjects {
    root: PathBuf,
}

/// Names per page from [`LocalObjects::list`]. Smaller than B2's 10,000 so that
/// paging gets exercised locally.
const LOCAL_PAGE_SIZE: usize = 1000;

impl LocalObjects {
    pub(crate) fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(root.join(".tmp"))?;
        for bucket in [Bucket::Mapblob, Bucket::Chkblob] {
            std::fs::create_dir_all(root.join(bucket.name()))?;
        }
        Ok(Self { root })
    }

    fn path(&self, bucket: Bucket, name: &str) -> PathBuf {
        self.root.join(bucket.name()).join(name)
    }
}

#[async_trait]
impl Objects for LocalObjects {
    async fn get(&self, bucket: Bucket, name: &str) -> Result<ByteStream, BlobError> {
        match tokio::fs::File::open(self.path(bucket, name)).await {
            Ok(file) => Ok(Box::pin(ReaderStream::new(file))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(BlobError::NotFound),
            Err(e) => Err(e.into()),
        }
    }

    async fn exists(&self, bucket: Bucket, name: &str) -> Result<bool, BlobError> {
        Ok(tokio::fs::try_exists(self.path(bucket, name)).await?)
    }

    async fn put(
        &self,
        bucket: Bucket,
        name: &str,
        body: Body<'_>,
        len: u64,
        sha1: &str,
    ) -> Result<(), BlobError> {
        let temp = self
            .root
            .join(".tmp")
            .join(uuid::Uuid::new_v4().as_simple().to_string());
        let result = async {
            let mut file = tokio::fs::File::create(&temp).await?;
            let mut hasher = Sha1::new();
            let mut written = 0u64;
            let mut stream = body.stream();
            while let Some(chunk) = stream.next().await {
                let chunk: Bytes = chunk?;
                hasher.update(&chunk);
                written += chunk.len() as u64;
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            let actual = format!("{:x}", hasher.finalize());
            if written != len || actual != sha1 {
                return Err(BlobError::Corrupt(format!(
                    "upload of {name} was {written} bytes with sha1 {actual}, declared {len} bytes with sha1 {sha1}"
                )));
            }
            tokio::fs::rename(&temp, self.path(bucket, name)).await?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&temp).await;
        }
        result
    }

    async fn list(&self, bucket: Bucket, start: Option<&str>) -> Result<Page, BlobError> {
        let mut entries = tokio::fs::read_dir(self.root.join(bucket.name())).await?;
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Ok(name) = entry.file_name().into_string() {
                if start.is_none_or(|s| name.as_str() >= s) {
                    names.push(name);
                }
            }
        }
        names.sort();
        let next = names.get(LOCAL_PAGE_SIZE).cloned();
        names.truncate(LOCAL_PAGE_SIZE);
        Ok(Page { names, next })
    }

    fn describe(&self) -> String {
        format!("local directory {}", self.root.display())
    }
}
