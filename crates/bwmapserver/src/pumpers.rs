use anyhow::Result;
use std::sync::Arc;

use backblaze::Backblaze;
use common::{register_counter, register_gauge, register_histogram};
use tracing::{error, info, warn};

/// Best-effort count of files in a pumper's pending directory, for the
/// `scmscx_pumper_pending_files` gauge.
async fn count_pending(dir: &str) -> i64 {
    let mut count = 0i64;
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(_)) = entries.next_entry().await {
            count += 1;
        }
    }
    count
}

pub async fn start_gsfs_pumper(client: reqwest::Client) -> Result<()> {
    info!("starting gsfs pumper");

    tokio::fs::create_dir_all("./pending/gsfs").await?;

    let Ok(endpoint) = std::env::var("GSFSFE_ENDPOINT") else {
        warn!(
            "GSFSFE_ENDPOINT not set, gsfs pumper DISABLED, maps will NOT be uploaded to gsfs!!!"
        );
        return Ok(());
    };

    tokio::task::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            register_gauge!(
                "scmscx",
                pumper_pending_files,
                "Files currently waiting in a pumper's pending directory",
                pumper = "gsfs"
            )
            .set(count_pending("./pending/gsfs").await);

            let mut entries = match tokio::fs::read_dir("./pending/gsfs").await {
                Ok(v) => v,
                Err(e) => {
                    error!("could not readdir ./pending/gsfs: {e:?}");
                    continue;
                }
            };

            while let Ok(Some(entry)) = entries.next_entry().await {
                // Files are named by their sha256 (the mapblob_hash).
                let Ok(mapblob_hash) = entry.file_name().into_string() else {
                    error!("could not stringify filename: {:?}", entry.file_name());
                    continue;
                };

                info!("attempting to upload mapblob to gsfs: {mapblob_hash}");

                let Ok(hash) = mapblob_hash.parse() else {
                    error!("pending gsfs file is not named by a mapblob hash: {mapblob_hash:?}");
                    continue;
                };
                match common::gsfs::gsfs_put_mapblob_file(&client, &endpoint, hash, entry.path())
                    .await
                {
                    Ok(()) => {
                        register_counter!(
                            "scmscx",
                            pumper_uploads,
                            "Background pumper upload attempts, by pumper and result",
                            pumper = "gsfs",
                            result = "success"
                        )
                        .inc();
                    }
                    Err(e) => {
                        register_counter!(
                            "scmscx",
                            pumper_uploads,
                            "Background pumper upload attempts, by pumper and result",
                            pumper = "gsfs",
                            result = "error"
                        )
                        .inc();
                        error!("failed to upload mapblob to gsfs: {e}");
                        continue;
                    }
                }

                // Only remove the file once it has been uploaded successfully.
                match tokio::fs::remove_file(entry.path()).await {
                    Ok(()) => {}
                    Err(e) => {
                        error!("failed to remove file: {e}");
                        continue;
                    }
                }

                info!("Successfully uploaded mapblob to gsfs: {mapblob_hash}");
            }
        }
    });

    Ok(())
}

/// Ship staged mapblobs from `./pending/backblaze` to Backblaze. Each file is
/// named `{sha1}-{sha256}` and is deleted once stored; a failure leaves it for
/// the next pass. Authorization, upload URLs and B2's retry rules are the
/// store's business.
pub async fn start_backblaze_pumper(backblaze: Arc<dyn Backblaze>) -> Result<()> {
    info!(store = %backblaze.describe(), "starting backblaze pumper");

    tokio::fs::create_dir_all("./pending/backblaze").await?;

    tokio::task::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;

            register_gauge!(
                "scmscx",
                pumper_pending_files,
                "Files currently waiting in a pumper's pending directory",
                pumper = "backblaze"
            )
            .set(count_pending("./pending/backblaze").await);

            let mut entries = match tokio::fs::read_dir("./pending/backblaze").await {
                Ok(v) => v,
                Err(e) => {
                    error!("could not readdir: {e:?}");
                    continue;
                }
            };

            while let Ok(Some(entry)) = entries.next_entry().await {
                let Ok(filename) = entry.file_name().into_string() else {
                    error!("could not stringify filename: {:?}", entry.file_name());
                    continue;
                };
                let Some((_sha1, sha256)) = filename.split_once('-') else {
                    error!("pending backblaze file is not named {{sha1}}-{{sha256}}: {filename:?}");
                    continue;
                };

                info!("attempting to upload file: {filename}");
                let len = entry.metadata().await.map_or(0, |m| m.len());

                let Ok(hash) = sha256.parse() else {
                    error!("pending backblaze file is not named {{sha1}}-{{sha256}}: {filename:?}");
                    continue;
                };
                if let Err(e) = backblaze.put_mapblob(hash, &entry.path()).await {
                    register_counter!(
                        "scmscx",
                        pumper_uploads,
                        "Background pumper upload attempts, by pumper and result",
                        pumper = "backblaze",
                        result = "error"
                    )
                    .inc();
                    error!("failed to upload {filename} to backblaze: {e:#}");
                    // The store has already retried; give it a rest before the
                    // next pass.
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    break;
                }

                register_counter!(
                    "scmscx",
                    pumper_uploads,
                    "Background pumper upload attempts, by pumper and result",
                    pumper = "backblaze",
                    result = "success"
                )
                .inc();
                register_histogram!(
                    "scmscx",
                    pumper_upload_bytes,
                    "Payload sizes uploaded by a pumper, in bytes",
                    common::telemetry::size_buckets(),
                    pumper = "backblaze"
                )
                .observe(len as f64);

                // Only proceed the file to the next stage if it was uploaded successfully.
                if let Err(e) = tokio::fs::remove_file(entry.path()).await {
                    error!("failed to remove file: {e}");
                    continue;
                }

                info!(
                    "Successfully uploaded file to backblaze: {}",
                    entry.path().display()
                );
            }
        }
    });

    Ok(())
}
