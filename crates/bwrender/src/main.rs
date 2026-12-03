mod config;
mod db;
mod encode;
mod render;

use anyhow::{Context, Result};
use backblaze::api::{
    b2_authorize_account, b2_download_file_by_name, b2_get_upload_url, b2_upload_file,
    B2AuthorizeAccount, B2Error,
};
use common::{register_counter, register_gauge, register_histogram};
use futures_util::StreamExt;
use render::RenderResult;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};
use tracing_log::LogTracer;
use tracing_subscriber::{fmt::format::FmtSpan, layer::SubscriberExt, EnvFilter, Layer};

use crate::config::Config;
use crate::db::{DbPool, UnrenderedMap};
use crate::render::RenderContext;

struct B2Auth {
    auth: Option<B2AuthorizeAccount>,
}

impl B2Auth {
    fn new() -> Self {
        Self { auth: None }
    }

    fn invalidate(&mut self) {
        self.auth = None;
    }
}

/// Set of map ids currently somewhere in the pipeline, used by the DB fetcher to
/// avoid re-dispatching a map it has already handed off. Guarded by a std Mutex
/// (not tokio's) so `InFlightGuard::drop` can release synchronously.
type InFlightSet = Arc<std::sync::Mutex<std::collections::HashSet<i64>>>;

/// RAII token that rides along with a job through every pipeline stage. When the
/// job leaves the pipeline for any reason — completed, failed, or dropped on a
/// closed channel — this drops and releases the map id, so a map that lost the
/// upload/GSFS race is retried on the very next poll rather than after a timeout.
struct InFlightGuard {
    map_id: i64,
    set: InFlightSet,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.map_id);
        }
    }
}

/// Tracks how many bytes of raw, unencoded pixel data the pipeline currently
/// owns: everything sitting on the encode queue plus everything an encode worker
/// is mid-encode on.
///
/// This, and not the job *count*, is what decides whether the renderer fits in
/// memory. The encode queue is bounded by number of jobs, but a raw map image is
/// `width * height * 3` bytes — a 256x256 map renders to 16384x16384 RGB, 768MiB
/// — so a queue of ten large maps is several GiB of RGB with the job count still
/// nominally "10".
#[derive(Default)]
struct RawBytesTracker {
    current: std::sync::atomic::AtomicI64,
    /// Monotonic high-water mark. Sampled gauges miss bursts that start and end
    /// between two scrapes, which is exactly the shape of the traffic here.
    peak: std::sync::atomic::AtomicI64,
}

impl RawBytesTracker {
    /// Charge `bytes` to the tracker, returning a guard that refunds them on drop.
    fn charge(self: &Arc<Self>, bytes: usize) -> RawBytesGuard {
        use std::sync::atomic::Ordering::Relaxed;
        let bytes = bytes as i64;
        let current = self.current.fetch_add(bytes, Relaxed) + bytes;
        self.peak.fetch_max(current, Relaxed);
        RawBytesGuard {
            bytes,
            tracker: self.clone(),
        }
    }

    fn snapshot(&self) -> (i64, i64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.current.load(Relaxed), self.peak.load(Relaxed))
    }
}

/// RAII refund for [`RawBytesTracker::charge`]. Rides on the `EncodeJob` alongside
/// the pixels it accounts for, so the bytes are released whether the job is
/// encoded, fails, or is dropped on a closed channel.
struct RawBytesGuard {
    bytes: i64,
    tracker: Arc<RawBytesTracker>,
}

impl Drop for RawBytesGuard {
    fn drop(&mut self) {
        self.tracker
            .current
            .fetch_sub(self.bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Permit for one of the `max_maps_in_flight` end-to-end pipeline slots. Acquired
/// by the download worker before it fetches anything and carried on the job all
/// the way to the end of upload, so a slot covers a map's entire lifetime rather
/// than its time in any one stage.
///
/// This — not the per-stage worker counts — is what bounds memory. Each stage
/// hands its output to the next stage's channel and immediately starts the next
/// map, so limiting renders to one at a time still lets the renderer run ahead
/// and leave a queue full of 768MiB raw images behind it.
type PipelineSlot = tokio::sync::OwnedSemaphorePermit;

/// Item on the download queue: the map to fetch plus its in-flight guard.
struct DownloadJob {
    map: UnrenderedMap,
    guard: InFlightGuard,
}

/// Timing data accumulated as a job moves through the pipeline.
struct PipelineTimings {
    download_ms: u128,
    download_source: &'static str,
    render_ms: u128,
    resize_ms: u128,
    encode_ms: u128,
    map_size: u64,
}

/// Job passed from download workers to the render thread.
struct RenderJob {
    temp_path: String,
    map_id: i64,
    chkblob_hash: String,
    mapblob_hash: String,
    download_ms: u128,
    download_source: &'static str,
    map_size: u64,
    guard: InFlightGuard,
    // Held only to keep this map's pipeline slot occupied. Never read, hence the
    // allow.
    #[allow(dead_code)]
    slot: PipelineSlot,
}

/// Job passed from the render thread to encode workers.
struct EncodeJob {
    render_result: RenderResult,
    map_id: i64,
    chkblob_hash: String,
    mapblob_hash: String,
    download_ms: u128,
    download_source: &'static str,
    render_ms: u128,
    map_size: u64,
    guard: InFlightGuard,
    // Accounts for `render_result`'s raw pixel buffers; dropped by the encode
    // worker once they are encoded. Never read, hence the allow.
    #[allow(dead_code)]
    raw_bytes: RawBytesGuard,
    // Held only to keep this map's pipeline slot occupied. Never read, hence the
    // allow.
    #[allow(dead_code)]
    slot: PipelineSlot,
}

/// Job passed from encode workers to upload workers.
struct UploadJob {
    webp_data: Vec<u8>,
    minimap_png: Vec<u8>,
    map_id: i64,
    chkblob_hash: String,
    mapblob_hash: String,
    timings: PipelineTimings,
    // Held only for its Drop side effect: releases the map id once this job is
    // fully processed. Never read, hence the allow.
    #[allow(dead_code)]
    guard: InFlightGuard,
    // Released when this job is dropped at the end of upload, freeing the slot
    // for the next map. Never read, hence the allow.
    #[allow(dead_code)]
    slot: PipelineSlot,
}

/// Snapshot of all queue lengths for logging.
struct QueueLengths {
    download: usize,
    render: usize,
    encode: usize,
    upload: usize,
}

/// Shared references to all queue receivers/senders for snapshotting queue lengths.
struct QueueRefs {
    download_rx: async_channel::Receiver<DownloadJob>,
    render_rx: async_channel::Receiver<RenderJob>,
    encode_rx: async_channel::Receiver<EncodeJob>,
    upload_rx: async_channel::Receiver<UploadJob>,
}

impl QueueRefs {
    fn snapshot(&self) -> QueueLengths {
        QueueLengths {
            download: self.download_rx.len(),
            render: self.render_rx.len(),
            encode: self.encode_rx.len(),
            upload: self.upload_rx.len(),
        }
    }
}

fn main() -> Result<()> {
    // Build the runtime explicitly (rather than `#[tokio::main]`) so the tokio
    // poll-time histogram can be enabled — see `common::telemetry::build_runtime`.
    common::telemetry::build_runtime()?.block_on(run())
}

async fn run() -> Result<()> {
    // Initialize logging
    LogTracer::init().expect("Failed to set logger");
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_span_events(FmtSpan::CLOSE)
                .with_file(true)
                .with_target(false)
                .with_line_number(true)
                .with_filter(EnvFilter::from_default_env()),
        ),
    )?;

    // Telemetry: install the panic hook, bring up the Prometheus scrape server
    // (PROMETHEUS_ENDPOINT, required), and start the runtime/process reporter.
    common::telemetry::init(env!("CARGO_PKG_VERSION")).await;

    info!("Starting bwrender service");

    info!(
        display = %std::env::var("DISPLAY").unwrap_or_else(|_| "NOT SET".to_string()),
        libgl_always_software = %std::env::var("LIBGL_ALWAYS_SOFTWARE").unwrap_or_else(|_| "NOT SET".to_string()),
        xdg_runtime_dir = %std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "NOT SET".to_string()),
        "Environment variables"
    );

    let config = Arc::new(Config::from_env()?);

    let render_channel_bound = config.max_concurrent_downloads * 2;
    let encode_channel_bound = config.max_concurrent_encodes * 2;
    let upload_channel_bound = config.max_concurrent_uploads * 2;

    info!(
        sc_data_path = %config.sc_data_path,
        render_skin = ?config.render_skin,
        poll_interval_secs = config.render_poll_interval_secs,
        webp_quality = config.render_webp_quality,
        webp_method = config.render_webp_method,
        resize_filter = ?config.render_resize_filter,
        max_concurrent_downloads = config.max_concurrent_downloads,
        max_concurrent_renders = config.max_concurrent_renders,
        max_concurrent_encodes = config.max_concurrent_encodes,
        max_concurrent_uploads = config.max_concurrent_uploads,
        max_maps_in_flight = config.max_maps_in_flight,
        render_channel_bound = render_channel_bound,
        encode_channel_bound = encode_channel_bound,
        upload_channel_bound = upload_channel_bound,
        "Configuration loaded"
    );

    // Setup database pool
    let pool = db::setup_pool(&config).await?;
    info!("Database pool initialized");

    let http_client = reqwest::Client::new();
    let b2_auth = Arc::new(Mutex::new(B2Auth::new()));

    // Create temp directory
    tokio::fs::create_dir_all(&config.temp_dir).await?;
    info!(temp_dir = %config.temp_dir, "Temp directory ready");

    // Stage 1: DB fetcher -> download_tx (unbounded)
    let (download_tx, download_rx) = async_channel::unbounded::<DownloadJob>();

    // Stage 2: download workers -> render_tx
    let (render_tx, render_rx) = async_channel::bounded::<RenderJob>(render_channel_bound);

    // Stage 3: render thread -> encode_tx
    let (encode_tx, encode_rx) = async_channel::bounded::<EncodeJob>(encode_channel_bound);

    // Stage 4: encode workers -> upload_tx
    let (upload_tx, upload_rx) = async_channel::bounded::<UploadJob>(upload_channel_bound);

    // Raw-pixel accounting for the render -> encode section of the pipeline.
    let raw_bytes = Arc::new(RawBytesTracker::default());

    // End-to-end admission control: a map takes a slot before it is downloaded
    // and holds it until its upload finishes, so the whole pipeline never has
    // more than `max_maps_in_flight` maps (and their raw pixel buffers) alive.
    let pipeline_slots = Arc::new(tokio::sync::Semaphore::new(config.max_maps_in_flight));

    // Queue refs for snapshotting lengths from upload workers
    let queue_refs = Arc::new(QueueRefs {
        download_rx: download_rx.clone(),
        render_rx: render_rx.clone(),
        encode_rx: encode_rx.clone(),
        upload_rx: upload_rx.clone(),
    });

    // Telemetry: publish inter-stage queue depths continuously so backpressure is
    // visible even when no map is completing.
    {
        let queue_refs = queue_refs.clone();
        let raw_bytes = raw_bytes.clone();
        let pipeline_slots = pipeline_slots.clone();
        let max_maps_in_flight = config.max_maps_in_flight;
        tokio::spawn(async move {
            loop {
                let q = queue_refs.snapshot();
                for (queue, depth) in [
                    ("download", q.download),
                    ("render", q.render),
                    ("encode", q.encode),
                    ("upload", q.upload),
                ] {
                    register_gauge!(
                        "scmscx",
                        render_queue_depth,
                        "Number of jobs waiting in a render pipeline queue, by queue",
                        queue = queue
                    )
                    .set(depth as i64);
                }

                // Queue *depth* understates memory pressure badly, because one
                // job can be anywhere from a few MiB to 768MiB of raw pixels.
                let (current, peak) = raw_bytes.snapshot();
                register_gauge!(
                    "scmscx",
                    render_raw_bytes_in_flight,
                    "Bytes of raw unencoded pixel data currently held by the render pipeline"
                )
                .set(current);
                register_gauge!(
                    "scmscx",
                    render_raw_bytes_in_flight_peak,
                    "High-water mark of raw unencoded pixel data held by the render pipeline, in bytes"
                )
                .set(peak);

                register_gauge!(
                    "scmscx",
                    render_maps_in_flight,
                    "Maps currently occupying an end-to-end pipeline slot"
                )
                .set((max_maps_in_flight - pipeline_slots.available_permits()) as i64);
                register_gauge!(
                    "scmscx",
                    render_maps_in_flight_limit,
                    "Configured end-to-end pipeline slot limit (RENDER_MAX_MAPS_IN_FLIGHT)"
                )
                .set(max_maps_in_flight as i64);

                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
    }

    // Spawn download workers
    info!(
        num_workers = config.max_concurrent_downloads,
        "Spawning download workers"
    );
    for worker_id in 0..config.max_concurrent_downloads {
        let rx = download_rx.clone();
        let tx = render_tx.clone();
        let config = config.clone();
        let client = http_client.clone();
        let b2_auth = b2_auth.clone();
        let pipeline_slots = pipeline_slots.clone();
        tokio::spawn(async move {
            download_worker(
                worker_id,
                rx,
                tx,
                &config,
                &client,
                &b2_auth,
                &pipeline_slots,
            )
            .await;
        });
    }
    drop(download_rx);
    drop(render_tx);

    // Spawn render workers (each with its own OpenGL context on a dedicated thread)
    info!(
        num_workers = config.max_concurrent_renders,
        sc_data_path = %config.sc_data_path,
        "Spawning render workers and loading StarCraft data"
    );
    for worker_id in 0..config.max_concurrent_renders {
        let render_ctx = RenderContext::new(&config.sc_data_path, config.render_skin)?;
        info!(worker_id = worker_id, "Render context initialized");
        let rx = render_rx.clone();
        let tx = encode_tx.clone();
        let config = config.clone();
        let raw_bytes = raw_bytes.clone();
        tokio::spawn(async move {
            render_worker(worker_id, rx, tx, &config, &render_ctx, &raw_bytes).await;
        });
    }
    drop(render_rx);
    drop(encode_tx);

    // Spawn encode workers
    info!(
        num_workers = config.max_concurrent_encodes,
        "Spawning encode workers"
    );
    for worker_id in 0..config.max_concurrent_encodes {
        let rx = encode_rx.clone();
        let tx = upload_tx.clone();
        let config = config.clone();
        tokio::spawn(async move {
            encode_worker(worker_id, rx, tx, &config).await;
        });
    }
    drop(encode_rx);
    drop(upload_tx);

    // Spawn upload workers
    info!(
        num_workers = config.max_concurrent_uploads,
        "Spawning upload workers"
    );
    for worker_id in 0..config.max_concurrent_uploads {
        let rx = upload_rx.clone();
        let pool = pool.clone();
        let client = http_client.clone();
        let config = config.clone();
        let queue_refs = queue_refs.clone();
        tokio::spawn(async move {
            upload_worker(worker_id, rx, &config, &pool, &client, &queue_refs).await;
        });
    }
    drop(upload_rx);

    // DB fetcher loop: refill download queue when empty.
    //
    // A map isn't marked rendered until the very last pipeline stage, so while it
    // is being downloaded/rendered/encoded/uploaded it still shows up as
    // unrendered. The download queue drains in milliseconds, so without tracking
    // dispatched maps we would re-queue (and re-render) the same map on every
    // poll until it finished. Each dispatched map carries an InFlightGuard that
    // removes its id from `in_flight` the instant its pipeline attempt ends
    // (success or failure), so a map still rendering is never re-dispatched while
    // a map that lost the upload/GSFS race is retried on the next poll.
    let in_flight: InFlightSet = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

    info!("Starting DB fetcher loop");
    loop {
        // Wait until the download queue is drained before refilling
        if !download_tx.is_empty() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            continue;
        }

        let maps = match db::get_unrendered_maps(&pool).await {
            Ok(maps) => {
                register_counter!(
                    "scmscx",
                    render_db_fetch,
                    "Database polls for unrendered maps, by result",
                    result = "ok"
                )
                .inc();
                maps
            }
            Err(e) => {
                register_counter!(
                    "scmscx",
                    render_db_fetch,
                    "Database polls for unrendered maps, by result",
                    result = "error"
                )
                .inc();
                error!(error = ?e, "Failed to fetch unrendered maps from DB");
                tokio::time::sleep(std::time::Duration::from_secs(
                    config.render_poll_interval_secs,
                ))
                .await;
                continue;
            }
        };

        // Skip maps already dispatched and still working through the pipeline.
        let maps: Vec<_> = {
            let in_flight = in_flight.lock().unwrap();
            maps.into_iter()
                .filter(|map| !in_flight.contains(&map.map_id))
                .collect()
        };

        if maps.is_empty() {
            info!(
                poll_interval_secs = config.render_poll_interval_secs,
                "No maps to render, sleeping"
            );
            tokio::time::sleep(std::time::Duration::from_secs(
                config.render_poll_interval_secs,
            ))
            .await;

            continue;
        }

        info!(
            count = maps.len(),
            "Found unrendered maps, filling download queue"
        );

        for map in maps {
            in_flight.lock().unwrap().insert(map.map_id);
            let guard = InFlightGuard {
                map_id: map.map_id,
                set: in_flight.clone(),
            };
            download_tx
                .send(DownloadJob { map, guard })
                .await
                .map_err(|_| anyhow::anyhow!("Download channel closed"))?;
        }
    }
}

/// Download worker: fetches map files from GSFS/B2, stores their chkblob in B2
/// and GSFS, and sends them to the render queue.
async fn download_worker(
    worker_id: usize,
    rx: async_channel::Receiver<DownloadJob>,
    tx: async_channel::Sender<RenderJob>,
    config: &Config,
    client: &reqwest::Client,
    b2_auth: &Mutex<B2Auth>,
    pipeline_slots: &Arc<tokio::sync::Semaphore>,
) {
    info!(worker_id = worker_id, "Download worker started");

    while let Ok(DownloadJob { map, guard }) = rx.recv().await {
        // Take a pipeline slot before spending any bandwidth or disk on this
        // map. The permit rides the job to the end of upload; the semaphore is
        // never closed, so this only fails if the process is shutting down.
        let Ok(slot) = pipeline_slots.clone().acquire_owned().await else {
            error!("Pipeline slot semaphore closed");
            break;
        };

        let start = std::time::Instant::now();

        let temp_path = format!(
            "{}/{}.scx",
            config.temp_dir,
            uuid::Uuid::new_v4().as_simple()
        );

        let gsfs_result = common::gsfs::gsfs_download_mapblob_to_file(
            client,
            &config.gsfsfe_endpoint,
            &map.mapblob_hash,
            &temp_path,
        )
        .await;

        let download_source = if let Err(e) = gsfs_result {
            if config.backblaze_disabled {
                register_counter!(
                    "scmscx",
                    render_stage,
                    "Render pipeline stage outcomes, by stage and result",
                    stage = "download",
                    result = "error"
                )
                .inc();
                error!(
                    worker_id = worker_id,
                    chkblob_hash = %map.chkblob_hash,
                    mapblob_hash = %map.mapblob_hash,
                    error = %e,
                    "GSFS download failed and Backblaze is disabled; cannot fetch map"
                );
                continue;
            }

            info!(
                worker_id = worker_id,
                chkblob_hash = %map.chkblob_hash,
                mapblob_hash = %map.mapblob_hash,
                error = %e,
                "GSFS download failed, falling back to Backblaze B2"
            );

            if let Err(e) =
                download_from_b2_and_upload_to_gsfs(config, client, b2_auth, &map, &temp_path).await
            {
                register_counter!(
                    "scmscx",
                    render_stage,
                    "Render pipeline stage outcomes, by stage and result",
                    stage = "download",
                    result = "error"
                )
                .inc();
                error!(
                    worker_id = worker_id,
                    chkblob_hash = %map.chkblob_hash,
                    mapblob_hash = %map.mapblob_hash,
                    error = %e,
                    "Failed to download map from B2"
                );
                continue;
            }
            "b2"
        } else {
            "gsfs"
        };

        // Extract the CHK and store it: B2 first (the system of record), then
        // GSFS (the cache). A map is only marked rendered after this succeeds,
        // so `rendered = true` implies its chkblob is in B2. A failure drops the
        // job and the map is retried on the next poll, like any other stage.
        if let Err(e) = store_chkblob(config, client, b2_auth, &map, &temp_path).await {
            register_counter!(
                "scmscx",
                render_stage,
                "Render pipeline stage outcomes, by stage and result",
                stage = "chkblob",
                result = "error"
            )
            .inc();
            error!(
                worker_id = worker_id,
                chkblob_hash = %map.chkblob_hash,
                mapblob_hash = %map.mapblob_hash,
                error = format!("{e:#}"),
                "Failed to store chkblob"
            );
            if let Err(e) = tokio::fs::remove_file(&temp_path).await {
                warn!(path = %temp_path, error = %e, "Failed to remove temp file");
            }
            continue;
        }
        register_counter!(
            "scmscx",
            render_stage,
            "Render pipeline stage outcomes, by stage and result",
            stage = "chkblob",
            result = "success"
        )
        .inc();

        let download_ms = start.elapsed().as_millis();
        let map_size = tokio::fs::metadata(&temp_path).await.map_or(0, |m| m.len());

        register_counter!(
            "scmscx",
            render_stage,
            "Render pipeline stage outcomes, by stage and result",
            stage = "download",
            result = "success"
        )
        .inc();
        register_histogram!(
            "scmscx",
            render_stage_duration_seconds,
            "Time spent in a render pipeline stage, in seconds, by stage",
            common::telemetry::latency_buckets(),
            stage = "download"
        )
        .observe(download_ms as f64 / 1000.0);
        register_counter!(
            "scmscx",
            render_download_source,
            "Source that served each downloaded map blob",
            source = download_source
        )
        .inc();
        register_histogram!(
            "scmscx",
            render_payload_bytes,
            "Render pipeline payload sizes in bytes, by kind",
            common::telemetry::size_buckets(),
            kind = "map"
        )
        .observe(map_size as f64);

        if tx
            .send(RenderJob {
                temp_path,
                map_id: map.map_id,
                chkblob_hash: map.chkblob_hash.clone(),
                mapblob_hash: map.mapblob_hash.clone(),
                download_ms,
                download_source,
                map_size,
                guard,
                slot,
            })
            .await
            .is_err()
        {
            error!(worker_id = worker_id, chkblob_hash = %map.chkblob_hash, "Render channel closed");
            break;
        }
    }

    info!(worker_id = worker_id, "Download worker shutting down");
}

/// Render worker: renders maps via OpenGL and sends raw images to encode queue.
/// Each worker has its own dedicated render thread with an independent OpenGL context.
async fn render_worker(
    worker_id: usize,
    rx: async_channel::Receiver<RenderJob>,
    tx: async_channel::Sender<EncodeJob>,
    config: &Config,
    render_ctx: &RenderContext,
    raw_bytes: &Arc<RawBytesTracker>,
) {
    info!(worker_id = worker_id, "Render worker started");

    while let Ok(job) = rx.recv().await {
        let start = std::time::Instant::now();

        let render_result = render_ctx
            .render_map(&job.temp_path, config.render_anim_ticks)
            .await;
        let render_ms = start.elapsed().as_millis();

        // Clean up temp file
        if let Err(e) = tokio::fs::remove_file(&job.temp_path).await {
            warn!(
                chkblob_hash = %job.chkblob_hash,
                path = %job.temp_path,
                error = %e,
                "Failed to remove temp file"
            );
        }

        let render_result = match render_result {
            Ok(result) => {
                register_counter!(
                    "scmscx",
                    render_stage,
                    "Render pipeline stage outcomes, by stage and result",
                    stage = "render",
                    result = "success"
                )
                .inc();
                register_histogram!(
                    "scmscx",
                    render_stage_duration_seconds,
                    "Time spent in a render pipeline stage, in seconds, by stage",
                    common::telemetry::latency_buckets(),
                    stage = "render"
                )
                .observe(render_ms as f64 / 1000.0);
                result
            }
            Err(e) => {
                register_counter!(
                    "scmscx",
                    render_stage,
                    "Render pipeline stage outcomes, by stage and result",
                    stage = "render",
                    result = "error"
                )
                .inc();
                error!(
                    chkblob_hash = %job.chkblob_hash,
                    mapblob_hash = %job.mapblob_hash,
                    error = %e,
                    "Failed to render map"
                );
                continue;
            }
        };

        // Account for the raw pixels before handing them to the encode queue, and
        // record how big this render was: encoding is far slower than rendering,
        // so these buffers are what accumulates when the pipeline falls behind.
        let raw_size = render_result.map_image.rgb_data.len();
        register_histogram!(
            "scmscx",
            render_raw_image_bytes,
            "Size of a rendered raw (unencoded) map image, in bytes",
            common::telemetry::size_buckets(),
        )
        .observe(raw_size as f64);
        let raw_bytes_guard =
            raw_bytes.charge(raw_size + render_result.minimap_image.rgb_data.len());

        if tx
            .send(EncodeJob {
                render_result,
                map_id: job.map_id,
                chkblob_hash: job.chkblob_hash.clone(),
                mapblob_hash: job.mapblob_hash.clone(),
                download_ms: job.download_ms,
                download_source: job.download_source,
                render_ms,
                map_size: job.map_size,
                guard: job.guard,
                raw_bytes: raw_bytes_guard,
                slot: job.slot,
            })
            .await
            .is_err()
        {
            error!(chkblob_hash = %job.chkblob_hash, "Encode channel closed");
            break;
        }
    }

    info!(worker_id = worker_id, "Render worker shutting down");
}

/// Encode worker: encodes raw images to WebP and sends to upload queue.
async fn encode_worker(
    worker_id: usize,
    rx: async_channel::Receiver<EncodeJob>,
    tx: async_channel::Sender<UploadJob>,
    config: &Config,
) {
    info!(worker_id = worker_id, "Encode worker started");

    while let Ok(job) = rx.recv().await {
        let chkblob_hash = job.chkblob_hash;
        let mapblob_hash = job.mapblob_hash;

        let webp_quality = config.render_webp_quality;
        let webp_method = config.render_webp_method;
        let resize_filter = config.render_resize_filter;
        let render_result = job.render_result;
        // Moved into the closure so the raw-bytes accounting is refunded exactly
        // when the buffers it covers are dropped, not when the job was received.
        let raw_bytes_guard = job.raw_bytes;

        let encode_result = tokio::task::spawn_blocking(move || {
            let RenderResult {
                map_image,
                minimap_image,
            } = render_result;

            // Downscaling and encoding are timed apart because they cost wildly
            // different amounts and answer to different knobs: resizing dominates
            // for oversized maps and is set by RENDER_RESIZE_FILTER, while WebP is
            // roughly fixed per output pixel and is set by RENDER_WEBP_METHOD.
            //
            // The raw pixels are moved (not lent) into the downscale: the map
            // image can be 768 MiB, and this frees it as soon as the smaller
            // image exists rather than holding both through the encode.
            let resize_start = std::time::Instant::now();
            let (pixels, width, height) = encode::downscale_to_cap(
                map_image.rgb_data,
                map_image.width,
                map_image.height,
                resize_filter,
            );
            let resize_ms = resize_start.elapsed().as_millis();

            let encode_start = std::time::Instant::now();
            let webp_data =
                encode::encode_rgb_to_webp(&pixels, width, height, webp_quality, webp_method)?;
            drop(pixels);
            let minimap_png = encode::encode_rgb_to_png(
                &minimap_image.rgb_data,
                minimap_image.width,
                minimap_image.height,
            )?;
            let encode_ms = encode_start.elapsed().as_millis();

            drop(raw_bytes_guard);
            anyhow::Ok((webp_data, minimap_png, resize_ms, encode_ms))
        })
        .await;

        let (webp_data, minimap_png, resize_ms, encode_ms) = match encode_result {
            Ok(Ok(data)) => data,
            Ok(Err(e)) => {
                register_counter!(
                    "scmscx",
                    render_stage,
                    "Render pipeline stage outcomes, by stage and result",
                    stage = "encode",
                    result = "error"
                )
                .inc();
                error!(worker_id = worker_id, chkblob_hash = %chkblob_hash, error = %e, "Encoding failed");
                continue;
            }
            Err(e) => {
                register_counter!(
                    "scmscx",
                    render_stage,
                    "Render pipeline stage outcomes, by stage and result",
                    stage = "encode",
                    result = "error"
                )
                .inc();
                error!(worker_id = worker_id, chkblob_hash = %chkblob_hash, error = %e, "Encoding task panicked");
                continue;
            }
        };

        register_counter!(
            "scmscx",
            render_stage,
            "Render pipeline stage outcomes, by stage and result",
            stage = "encode",
            result = "success"
        )
        .inc();
        register_histogram!(
            "scmscx",
            render_stage_duration_seconds,
            "Time spent in a render pipeline stage, in seconds, by stage",
            common::telemetry::latency_buckets(),
            stage = "resize"
        )
        .observe(resize_ms as f64 / 1000.0);
        register_histogram!(
            "scmscx",
            render_stage_duration_seconds,
            "Time spent in a render pipeline stage, in seconds, by stage",
            common::telemetry::latency_buckets(),
            stage = "encode"
        )
        .observe(encode_ms as f64 / 1000.0);
        register_histogram!(
            "scmscx",
            render_payload_bytes,
            "Render pipeline payload sizes in bytes, by kind",
            common::telemetry::size_buckets(),
            kind = "webp"
        )
        .observe(webp_data.len() as f64);

        if tx
            .send(UploadJob {
                webp_data,
                minimap_png,
                map_id: job.map_id,
                chkblob_hash: chkblob_hash.clone(),
                mapblob_hash: mapblob_hash.clone(),
                timings: PipelineTimings {
                    download_ms: job.download_ms,
                    download_source: job.download_source,
                    render_ms: job.render_ms,
                    resize_ms,
                    encode_ms,
                    map_size: job.map_size,
                },
                guard: job.guard,
                slot: job.slot,
            })
            .await
            .is_err()
        {
            error!(worker_id = worker_id, chkblob_hash = %chkblob_hash, "Upload channel closed");
            break;
        }
    }

    info!(worker_id = worker_id, "Encode worker shutting down");
}

/// Upload worker: uploads WebP images to GSFS, marks DB, logs final pipeline summary.
async fn upload_worker(
    worker_id: usize,
    rx: async_channel::Receiver<UploadJob>,
    config: &Config,
    pool: &DbPool,
    client: &reqwest::Client,
    queue_refs: &QueueRefs,
) {
    info!(worker_id = worker_id, "Upload worker started");

    while let Ok(job) = rx.recv().await {
        let start = std::time::Instant::now();
        let webp_size = job.webp_data.len() as u64;

        if let Err(e) = common::gsfs::gsfs_put_map_image(
            client,
            &config.gsfsfe_endpoint,
            &job.chkblob_hash,
            job.webp_data,
        )
        .await
        {
            register_counter!(
                "scmscx",
                render_stage,
                "Render pipeline stage outcomes, by stage and result",
                stage = "upload",
                result = "error"
            )
            .inc();
            error!(
                worker_id = worker_id,
                chkblob_hash = %job.chkblob_hash,
                error = %e,
                "Failed to upload rendered image to GSFS"
            );
            continue;
        }

        if let Err(e) = common::gsfs::gsfs_put_minimap(
            client,
            &config.gsfsfe_endpoint,
            &job.chkblob_hash,
            job.minimap_png,
        )
        .await
        {
            register_counter!(
                "scmscx",
                render_stage,
                "Render pipeline stage outcomes, by stage and result",
                stage = "upload",
                result = "error"
            )
            .inc();
            error!(
                worker_id = worker_id,
                chkblob_hash = %job.chkblob_hash,
                error = %e,
                "Failed to upload minimap image to GSFS"
            );
            continue;
        }

        let upload_ms = start.elapsed().as_millis();

        if let Err(e) = db::mark_rendered(pool, &job.chkblob_hash).await {
            register_counter!(
                "scmscx",
                render_stage,
                "Render pipeline stage outcomes, by stage and result",
                stage = "upload",
                result = "error"
            )
            .inc();
            error!(
                worker_id = worker_id,
                chkblob_hash = %job.chkblob_hash,
                error = %e,
                "Failed to mark map as rendered in database"
            );
            continue;
        }

        register_counter!(
            "scmscx",
            render_stage,
            "Render pipeline stage outcomes, by stage and result",
            stage = "upload",
            result = "success"
        )
        .inc();
        register_histogram!(
            "scmscx",
            render_stage_duration_seconds,
            "Time spent in a render pipeline stage, in seconds, by stage",
            common::telemetry::latency_buckets(),
            stage = "upload"
        )
        .observe(upload_ms as f64 / 1000.0);
        register_counter!(
            "scmscx",
            render_maps_completed,
            "Maps fully rendered, uploaded and marked rendered in the database"
        )
        .inc();

        let queues = queue_refs.snapshot();

        warn!(
            url = %format_args!("https://scmscx.com/map/{}", job.map_id),
            chkblob_hash = %job.chkblob_hash,
            mapblob_hash = %job.mapblob_hash,
            map_size = job.timings.map_size,
            webp_size = webp_size,
            download_src = job.timings.download_source,
            download_ms = job.timings.download_ms,
            render_ms = job.timings.render_ms,
            resize_ms = job.timings.resize_ms,
            encode_ms = job.timings.encode_ms,
            upload_ms = upload_ms,
            q_download = queues.download,
            q_render = queues.render,
            q_encode = queues.encode,
            q_upload = queues.upload,
            "Pipeline complete"
        );
    }

    info!(worker_id = worker_id, "Upload worker shutting down");
}

const MAPBLOB_BUCKET_NAME: &str = "seventyseven-mapblob";

/// `seventyseven-chkblob`, by *id*: `b2_get_upload_url` takes the id, not the
/// name. Extracted chkblobs live here keyed by their sha256. B2 is the system of
/// record for chkblobs; GSFS is a read-through cache in front of it.
const CHKBLOB_BUCKET_ID: &str = "18eb0f8e7e262cd0ae250d1c";

async fn get_or_refresh_b2_auth(
    config: &Config,
    client: &reqwest::Client,
    b2_auth: &Mutex<B2Auth>,
) -> Result<B2AuthorizeAccount> {
    let mut lock = b2_auth.lock().await;
    if let Some(ref auth) = lock.auth {
        return Ok(auth.clone());
    }
    debug!("Authenticating with Backblaze B2");
    let (Some(key_id), Some(application_key)) = (
        config.backblaze_key_id.as_deref(),
        config.backblaze_application_key.as_deref(),
    ) else {
        anyhow::bail!(
            "Backblaze B2 unavailable: BACKBLAZE_KEY_ID / BACKBLAZE_APPLICATION_KEY not set"
        );
    };
    let auth = b2_authorize_account(client, key_id, application_key).await?;
    lock.auth = Some(auth.clone());
    Ok(auth)
}

/// Extract the chk from the downloaded map, check it hashes to the key the
/// database has for it, and put it to B2 and then GSFS.
///
/// The bytes stored are zstd level 15, byte-identical in encoding to the
/// Postgres `chkblob.data` column (`ver = 1`), so a reader can swap one source
/// for the other without knowing which it hit. The uncompressed length stays in
/// Postgres (`chkblob.length`), as it does today.
async fn store_chkblob(
    config: &Config,
    client: &reqwest::Client,
    b2_auth: &Mutex<B2Auth>,
    map: &UnrenderedMap,
    temp_path: &str,
) -> Result<()> {
    let path = temp_path.to_owned();
    let expected_hash = map.chkblob_hash.clone();
    let compressed = tokio::task::spawn_blocking(move || {
        let chk = bwmpq::get_chk_from_mpq_filename(&path)?;
        encode_chkblob(&chk, &expected_hash)
    })
    .await??;

    register_histogram!(
        "scmscx",
        render_payload_bytes,
        "Render pipeline payload sizes in bytes, by kind",
        common::telemetry::size_buckets(),
        kind = "chkblob"
    )
    .observe(compressed.len() as f64);

    if !config.backblaze_disabled {
        upload_chkblob_to_b2(
            config,
            client,
            b2_auth,
            &map.chkblob_hash,
            compressed.clone(),
        )
        .await?;
    }

    // GSFS is a cache: B2 already has the bytes, so a miss here is not fatal.
    if let Err(e) = common::gsfs::gsfs_put_chkblob(
        client,
        &config.gsfsfe_endpoint,
        &map.chkblob_hash,
        compressed,
    )
    .await
    {
        warn!(
            chkblob_hash = %map.chkblob_hash,
            error = %e,
            "Failed to upload chkblob to GSFS"
        );
    }

    Ok(())
}

/// Verify `chk` against the hash it is stored under, compress it the way
/// `bwcommon::denorm` does for Postgres, then decode the result and verify it
/// again before handing it back.
///
/// The verification matters because the hash is the storage key: uploading
/// bytes that hash differently would put a wrong object at a content address,
/// in the store that is about to become the only copy. Checking the decoded
/// output, not just the input, proves the exact bytes being uploaded can be
/// read back the way readers will read them (decompressed to the `length`
/// Postgres records) and still hash to their key.
fn encode_chkblob(chk: &[u8], expected_sha256: &str) -> Result<Vec<u8>> {
    let actual = sha256_hex(chk);
    anyhow::ensure!(
        actual == expected_sha256,
        "extracted chk hashes to {actual}, but the map's chkblob is {expected_sha256}"
    );
    let compressed = zstd::bulk::compress(chk, 15)?;
    verify_chkblob(&compressed, chk.len(), expected_sha256)?;
    Ok(compressed)
}

/// Decode a stored chkblob as a reader would and check it hashes to its key.
fn verify_chkblob(compressed: &[u8], length: usize, expected_sha256: &str) -> Result<()> {
    let decoded =
        zstd::bulk::decompress(compressed, length).context("compressed chkblob does not decode")?;
    anyhow::ensure!(
        decoded.len() == length,
        "compressed chkblob decodes to {} bytes, expected {length}",
        decoded.len()
    );
    let actual = sha256_hex(&decoded);
    anyhow::ensure!(
        actual == expected_sha256,
        "compressed chkblob decodes to bytes hashing to {actual}, expected {expected_sha256}"
    );
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

async fn upload_chkblob_to_b2(
    config: &Config,
    client: &reqwest::Client,
    b2_auth: &Mutex<B2Auth>,
    chkblob_hash: &str,
    data: Vec<u8>,
) -> Result<()> {
    let sha1 = {
        use sha1::Digest;
        format!("{:x}", sha1::Sha1::digest(&data))
    };

    // One retry with fresh credentials: B2 tokens expire after 24h, and this
    // process lives longer than that.
    let mut reauthed = false;
    loop {
        let api_info = get_or_refresh_b2_auth(config, client, b2_auth).await?;
        let result = async {
            // An upload URL must not be shared by concurrent uploads, so take a
            // fresh one each time; b2_get_upload_url is a free (class A) call.
            let upload_url = b2_get_upload_url(client, &api_info, CHKBLOB_BUCKET_ID).await?;
            let body = futures_util::stream::iter([Ok::<_, std::io::Error>(data.clone())]);
            b2_upload_file(
                client,
                &upload_url,
                chkblob_hash,
                data.len(),
                sha1.clone(),
                body,
            )
            .await
        }
        .await;

        match result {
            Ok(()) => return Ok(()),
            Err(B2Error::BadAuthToken(_) | B2Error::ExpiredAuthToken(_)) if !reauthed => {
                warn!(chkblob_hash = %chkblob_hash, "B2 auth token expired, re-authenticating");
                b2_auth.lock().await.invalidate();
                reauthed = true;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn download_from_b2_and_upload_to_gsfs(
    config: &Config,
    client: &reqwest::Client,
    b2_auth: &Mutex<B2Auth>,
    map: &UnrenderedMap,
    dest_path: &str,
) -> Result<()> {
    let api_info = get_or_refresh_b2_auth(config, client, b2_auth).await?;

    debug!(
        chkblob_hash = %map.chkblob_hash,
        mapblob_hash = %map.mapblob_hash,
        bucket = MAPBLOB_BUCKET_NAME,
        "Downloading mapblob from Backblaze B2"
    );

    let download_result =
        b2_download_file_by_name(client, &api_info, MAPBLOB_BUCKET_NAME, &map.mapblob_hash).await;

    let mut stream = match download_result {
        Ok(stream) => stream,
        Err(B2Error::BadAuthToken(_) | B2Error::ExpiredAuthToken(_)) => {
            warn!(
                chkblob_hash = %map.chkblob_hash,
                mapblob_hash = %map.mapblob_hash,
                "B2 auth token expired, re-authenticating"
            );
            b2_auth.lock().await.invalidate();
            let api_info = get_or_refresh_b2_auth(config, client, b2_auth).await?;
            b2_download_file_by_name(client, &api_info, MAPBLOB_BUCKET_NAME, &map.mapblob_hash)
                .await?
        }
        Err(e) => return Err(e.into()),
    };

    let mut file = tokio::fs::File::create(dest_path).await?;
    let mut total_bytes: usize = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        total_bytes += chunk.len();
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
    }

    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);

    debug!(
        chkblob_hash = %map.chkblob_hash,
        mapblob_hash = %map.mapblob_hash,
        size = total_bytes,
        "Downloaded from B2, uploading to GSFS"
    );

    // Stream the mapblob straight from disk rather than buffering it (maps can
    // be hundreds of MB).
    if let Err(e) = common::gsfs::gsfs_put_mapblob_file(
        client,
        &config.gsfsfe_endpoint,
        &map.mapblob_hash,
        dest_path.to_string(),
    )
    .await
    {
        warn!(
            mapblob_hash = %map.mapblob_hash,
            error = %e,
            "Failed to upload to GSFS after B2 download, continuing with render"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_chkblob_matches_the_postgres_encoding() {
        let chk = b"VER \x02\x00\x00\x00\xcd\x00".repeat(100);
        let hash = sha256_hex(&chk);

        let encoded = encode_chkblob(&chk, &hash).unwrap();

        // Same bytes bwcommon::denorm writes to chkblob.data, and they round-trip
        // with the length Postgres keeps alongside them.
        assert_eq!(encoded, zstd::bulk::compress(&chk, 15).unwrap());
        assert_eq!(zstd::bulk::decompress(&encoded, chk.len()).unwrap(), chk);
    }

    #[test]
    fn verify_chkblob_rejects_a_blob_that_decodes_to_other_bytes() {
        let chk = b"the real chk".to_vec();
        let other = b"not the chk!".to_vec();
        assert_eq!(chk.len(), other.len());
        let err = verify_chkblob(
            &zstd::bulk::compress(&other, 15).unwrap(),
            chk.len(),
            &sha256_hex(&chk),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(&sha256_hex(&chk)), "{err}");
    }

    #[test]
    fn verify_chkblob_rejects_a_wrong_length_or_garbage() {
        let chk = b"some chk bytes".repeat(10);
        let hash = sha256_hex(&chk);
        let compressed = zstd::bulk::compress(&chk, 15).unwrap();

        verify_chkblob(&compressed, chk.len(), &hash).unwrap();
        // Decodes short of the recorded length.
        assert!(verify_chkblob(&compressed, chk.len() + 1, &hash).is_err());
        // Capacity too small to hold the output.
        assert!(verify_chkblob(&compressed, chk.len() - 1, &hash).is_err());
        // Not a zstd frame at all.
        assert!(verify_chkblob(&chk, chk.len(), &hash).is_err());
    }

    #[test]
    fn encode_chkblob_refuses_a_hash_mismatch() {
        let err = encode_chkblob(b"some chk", &"0".repeat(64))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&"0".repeat(64)),
            "error should name the expected hash: {err}"
        );
    }

    #[test]
    fn raw_bytes_tracker_refunds_on_drop_and_keeps_a_peak() {
        let tracker = Arc::new(RawBytesTracker::default());
        assert_eq!(tracker.snapshot(), (0, 0));

        let first = tracker.charge(100);
        assert_eq!(tracker.snapshot(), (100, 100));

        let second = tracker.charge(50);
        assert_eq!(tracker.snapshot(), (150, 150));

        drop(first);
        // Peak is a high-water mark, so it must survive the refund — that is the
        // whole point: a burst can start and finish between two scrapes.
        assert_eq!(tracker.snapshot(), (50, 150));

        drop(second);
        assert_eq!(tracker.snapshot(), (0, 150));
    }

    /// Integration test that renders a map through the full encode pipeline.
    ///
    /// Requires external files:
    /// - SC_DATA_PATH: Path to StarCraft installation with CASC data
    /// - TEST_MAP_URL: URL to download a .scx or .scm map file
    ///
    /// Optional:
    /// - OUTPUT_PATH: Path to save the rendered WebP (for visual inspection)
    ///
    /// Run with:
    /// ```bash
    /// xvfb-run -a -s "-screen 0 4096x4096x24" bash -c \
    ///   'SC_DATA_PATH=/starcraft TEST_MAP_URL=https://scmscx.com/api/maps/HASH \
    ///     cargo test -p bwrender test_render_pipeline -- --ignored --nocapture'
    /// ```
    const ALL_SKINS: &[(chkdraft_bindings::RenderSkin, &str)] = &[
        // (chkdraft_bindings::RenderSkin::Classic, "classic"),
        // (chkdraft_bindings::RenderSkin::RemasteredSd, "remastered_sd"),
        (
            chkdraft_bindings::RenderSkin::RemasteredHd2,
            "remastered_hd2",
        ),
        // (chkdraft_bindings::RenderSkin::RemasteredHd, "remastered_hd"),
        // (chkdraft_bindings::RenderSkin::CarbotHd2, "carbot_hd2"),
        // (chkdraft_bindings::RenderSkin::CarbotHd, "carbot_hd"),
    ];

    #[tokio::test]
    #[ignore]
    async fn test_render_pipeline() {
        use chkdraft_bindings::{GfxUtil, RenderOptions};

        let sc_data_path =
            std::env::var("SC_DATA_PATH").expect("SC_DATA_PATH environment variable must be set");
        let map_url =
            std::env::var("TEST_MAP_URL").expect("TEST_MAP_URL environment variable must be set");
        let output_dir =
            std::env::var("OUTPUT_DIR").unwrap_or_else(|_| "/tmp/test_render".to_string());

        std::fs::create_dir_all(&output_dir).expect("Failed to create output dir");

        // Download the map to a temp file
        println!("Downloading map from: {map_url}");
        let map_data = reqwest::get(&map_url)
            .await
            .expect("Failed to fetch map")
            .bytes()
            .await
            .expect("Failed to read map bytes");
        println!("Downloaded {} bytes", map_data.len());

        let temp_dir = std::env::temp_dir();
        let map_path = temp_dir.join("test_map.scx");
        std::fs::write(&map_path, &map_data).expect("Failed to write temp map file");

        // Create one GfxUtil/Renderer and reuse across skins.
        // Creating multiple GL contexts in the same process causes issues with
        // Mesa's software renderer (stale texture IDs across glfwTerminate/glfwInit cycles).
        let mut gfx = GfxUtil::new().expect("Failed to create GfxUtil");
        gfx.load_sc_data(&sc_data_path)
            .expect("Failed to load StarCraft data");

        let renderer = gfx
            .create_renderer(chkdraft_bindings::RenderSkin::Classic)
            .expect("Failed to create renderer");

        for &(skin, skin_name) in ALL_SKINS {
            println!("\n=== Rendering with skin: {skin_name} ===");

            renderer.set_skin(skin);

            let mut map = gfx
                .load_map(map_path.to_str().unwrap())
                .expect("Failed to load map");
            println!(
                "Map loaded: {}x{} tiles",
                map.tile_width(),
                map.tile_height()
            );

            map.simulate_anim(52);

            // Render map image
            let options = RenderOptions::default();
            let raw_image = renderer
                .get_raw_image(&map, &options)
                .expect("Failed to render map");
            println!(
                "Raw map image: {}x{} ({} bytes)",
                raw_image.width,
                raw_image.height,
                raw_image.rgb_data.len()
            );

            // Encode and write
            let (pixels, width, height) = encode::downscale_to_cap(
                raw_image.rgb_data,
                raw_image.width,
                raw_image.height,
                image::imageops::FilterType::Lanczos3,
            );
            let webp_data = encode::encode_rgb_to_webp(&pixels, width, height, 70.0, 4)
                .expect("Failed to encode WebP");

            let decoder = webp::Decoder::new(&webp_data);
            let decoded = decoder.decode().expect("Failed to decode WebP");
            println!(
                "WebP: {} bytes, {}x{} pixels (lossy q90)",
                webp_data.len(),
                decoded.width(),
                decoded.height()
            );

            let webp_path = format!("{output_dir}/{skin_name}.webp");
            std::fs::write(&webp_path, &webp_data).expect("Failed to write WebP file");
            println!("Map saved to: {webp_path}");
        }

        // Render minimap once (skin-independent)
        let map = gfx
            .load_map(map_path.to_str().unwrap())
            .expect("Failed to load map");
        let minimap = renderer
            .get_raw_minimap(&map)
            .expect("Failed to render minimap");
        println!(
            "\nRaw minimap: {}x{} ({} bytes)",
            minimap.width,
            minimap.height,
            minimap.rgb_data.len()
        );

        let minimap_png =
            encode::encode_rgb_to_png(&minimap.rgb_data, minimap.width, minimap.height)
                .expect("Failed to encode minimap PNG");
        println!("Minimap PNG: {} bytes", minimap_png.len());

        let minimap_path = format!("{output_dir}/minimap.png");
        std::fs::write(&minimap_path, &minimap_png).expect("Failed to write minimap PNG");
        println!("Minimap saved to: {minimap_path}");

        // Clean up
        let _ = std::fs::remove_file(&map_path);

        println!("\nAll skins rendered successfully!");
    }
}
