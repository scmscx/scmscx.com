//! Map blob downloads: `/api/maps/{mapblob_hash}`.
//!
//! Served from GSFS when one is configured, falling back to Backblaze (real B2,
//! or the local stand-in in development).

use std::sync::Arc;

use anyhow::Result;
use axum::body::Body;
use axum::extract::{Extension, Path};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use backblaze::{Backblaze, BlobError};
use bwblob::MapblobHash;
use bwcommon::MyError;
use common::gsfs::gsfs_get_mapblob;
use common::register_counter;
use futures::StreamExt;
use tracing::error;

use crate::access;
use crate::webutil::{MaybeUser, Pool, PoolExt};

pub async fn get_map(
    Extension(pool): Extension<Pool>,
    Extension(backblaze): Extension<Arc<dyn Backblaze>>,
    Extension(reqwest_client): Extension<reqwest::Client>,
    headers: HeaderMap,
    Path((mapblob_hash,)): Path<(String,)>,
    user: MaybeUser,
) -> Result<Response, MyError> {
    // The download is the whole point of blackholing: without this gate the map
    // file stays fetchable by hash to anyone who saved the URL, which is exactly
    // what a re-uploader has.
    if access::mapblob_is_hidden(&pool, &mapblob_hash, user.session()).await? {
        return Ok((StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response());
    }

    {
        let mapblob_hash = mapblob_hash.clone();
        if let Some(useragent) = headers.get("user-agent") {
            if let Ok(useragent) = useragent.to_str() {
                if !useragent.contains("norecord") {
                    let time_since_epoch = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?
                        .as_secs() as i64;

                    let con = pool.acquire().await?;
                    let rows = con.execute(
                            "update map set downloads = downloads + 1, last_downloaded = $1 where mapblob2 = $2", &[&time_since_epoch, &mapblob_hash]).await?;
                    (|| {
                        anyhow::ensure!(rows == 1);
                        anyhow::Ok(())
                    })()?;
                }
            }
        }
    }

    // No blob can be stored under a name that is not a hash.
    let Ok(hash) = mapblob_hash.parse::<MapblobHash>() else {
        return Ok((StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response());
    };

    if let Ok(endpoint) = std::env::var("GSFSFE_ENDPOINT") {
        match gsfs_get_mapblob(&reqwest_client, &endpoint, hash).await {
            Ok(stream) => {
                let stream = Box::pin(stream.map(|chunk| chunk.map_err(std::io::Error::other)));
                return Ok(blob_response(
                    "gsfs",
                    backblaze::verify_mapblob(hash, stream),
                ));
            }
            Err(error) => {
                error!("Failed to download from gsfs: {}", error);
            }
        }
    }

    // The store retries transient failures itself, so one call settles it.
    match backblaze.get_mapblob(hash).await {
        Ok(stream) => Ok(blob_response("backblaze", stream)),
        Err(e) => {
            count_download("failed");
            if matches!(e, BlobError::NotFound) {
                error!("mapblob {mapblob_hash} is not in {}", backblaze.describe());
                Ok((StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response())
            } else {
                error!("Failed to download {mapblob_hash} from backblaze: {e:#}");
                Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        }
    }
}

fn count_download(source: &'static str) {
    register_counter!(
        "scmscx",
        map_download,
        "Map blob download attempts, by source that served the blob",
        source = source
    )
    .inc();
}

/// Stream a hash-checked mapblob from `source` to the client. A mismatch ends
/// the stream with an error, which aborts the response rather than completing
/// it.
fn blob_response(source: &'static str, mut stream: backblaze::ByteStream) -> Response {
    count_download(source);
    let bytes_total = register_counter!(
        "scmscx",
        map_download_bytes,
        "Total bytes streamed to clients for map downloads, by source",
        source = source
    );
    IntoResponse::into_response((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            // Each download bumps a counter, so it must reach the origin every
            // time: never let a cache serve this.
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(async_stream::stream! {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                bytes_total.inc_by(chunk.len() as u64);
                yield Result::<_, std::io::Error>::Ok(chunk);
            }
        }),
    ))
}
