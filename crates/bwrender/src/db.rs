use anyhow::{Context, Result};
use bb8_postgres::tokio_postgres::NoTls;
use bb8_postgres::{bb8::Pool, PostgresConnectionManager};
use bwblob::{ChkblobHash, MapblobHash};
use tracing::error;

use crate::config::Config;

pub type DbPool = Pool<PostgresConnectionManager<NoTls>>;

/// Map data needed for rendering
#[derive(Debug, Clone)]
pub struct UnrenderedMap {
    pub map_id: i64,
    pub chkblob_hash: ChkblobHash,
    pub mapblob_hash: MapblobHash,
}

/// Setup the database connection pool
pub async fn setup_pool(config: &Config) -> Result<DbPool> {
    let manager = PostgresConnectionManager::new_from_stringlike(config.connection_string(), NoTls)
        .context("Failed to create connection manager")?;

    let pool = Pool::builder()
        .max_size(config.db_connections)
        .min_idle(Some(1))
        .max_lifetime(Some(std::time::Duration::from_mins(1)))
        .idle_timeout(Some(std::time::Duration::from_secs(30)))
        .test_on_check_out(true)
        .build(manager)
        .await
        .context("Failed to create connection pool")?;

    Ok(pool)
}

/// Get maps that haven't been rendered yet, most recently uploaded first.
pub async fn get_unrendered_maps(pool: &DbPool) -> Result<Vec<UnrenderedMap>> {
    let conn = pool.get().await.context("Failed to get connection")?;

    let rows = conn
        .query(
            r"
            SELECT DISTINCT m.id, m.chkblob, m.mapblob2
            FROM map m
            WHERE m.chkblob IS NOT NULL
              AND m.mapblob2 IS NOT NULL
              AND m.blackholed = false
              AND m.rendered = false
            ORDER BY m.id DESC
            ",
            &[],
        )
        .await
        .context("Failed to query unrendered maps")?;

    let maps = rows
        .into_iter()
        .filter_map(|row| {
            let map_id: i64 = row.get("id");
            let parsed = (|| {
                anyhow::Ok(UnrenderedMap {
                    map_id,
                    chkblob_hash: row.get::<_, &str>("chkblob").parse()?,
                    mapblob_hash: row.get::<_, &str>("mapblob2").parse()?,
                })
            })();
            parsed
                .inspect_err(|e| error!(map_id, error = %e, "Skipping map with an invalid hash"))
                .ok()
        })
        .collect();

    Ok(maps)
}

/// Mark a map as rendered
pub async fn mark_rendered(pool: &DbPool, chkblob_hash: ChkblobHash) -> Result<()> {
    let conn = pool.get().await.context("Failed to get connection")?;

    conn.execute(
        "UPDATE map SET rendered = true WHERE chkblob = $1",
        &[&chkblob_hash.to_string()],
    )
    .await
    .context("Failed to mark map as rendered")?;

    Ok(())
}
