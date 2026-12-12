use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// Default size of api-backend's own pool. Override with
/// `API_DB_MAX_CONNECTIONS`. In `hrmonitor all` every role keeps its own pool,
/// so a burst on one role cannot starve the others.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 5;

pub async fn init_pool(database_url: &str) -> sqlx::Result<PgPool> {
    let max_connections =
        common::env::positive_u32_or("API_DB_MAX_CONNECTIONS", DEFAULT_MAX_CONNECTIONS);
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect(database_url)
        .await?;

    tracing::info!(max_connections, "Database connected");
    Ok(pool)
}
