//! Database migrations, run by `hrmonitor migrate`.
//!
//! `sqlx::migrate!` resolves `./migrations` relative to this crate's
//! `Cargo.toml`, so the SQL files stay where they are.

/// Connect (with retries, so a DB that is still starting is fine) and apply
/// every pending migration. Panics on failure: the caller is a one-shot
/// process whose non-zero exit is what Compose's
/// `service_completed_successfully` gate looks at.
pub async fn run() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");

    let pool = {
        let max_retries = 10u32;
        let mut delay = std::time::Duration::from_secs(1);
        let max_delay = std::time::Duration::from_secs(30);
        let mut result = None;

        for attempt in 1..=max_retries {
            match sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect(&database_url)
                .await
            {
                Ok(pool) => {
                    if attempt > 1 {
                        println!("Connected to database on attempt {attempt}");
                    }
                    result = Some(pool);
                    break;
                }
                Err(e) => {
                    if attempt == max_retries {
                        panic!("Failed to connect to database after {max_retries} attempts: {e}");
                    }
                    println!(
                        "Database connection attempt {attempt}/{max_retries} failed: {e}. \
                         Retrying in {}s...",
                        delay.as_secs()
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(max_delay);
                }
            }
        }

        result.unwrap()
    };

    let migrator = sqlx::migrate!("./migrations");
    let max_attempts = 3u32;
    for attempt in 1..=max_attempts {
        let mut conn = pool
            .acquire()
            .await
            .expect("Failed to acquire a database connection");
        let result = migrator.run(&mut *conn).await;
        if result.is_err() {
            // The migrator takes a session-level advisory lock and does not
            // release it when a migration fails. Closing the connection (not
            // returning it to the pool) ends the session and frees the lock,
            // so the next attempt does not wait on ourselves.
            let _ = conn.close().await;
        }
        match result {
            Ok(()) => break,
            Err(e) if attempt < max_attempts && is_retryable(&migrator, &e) => {
                // On a fresh database TimescaleDB's background workers start
                // the policies an earlier migration just added (the
                // heart_rate_1m refresh runs right away). A job that has
                // locked the aggregate and then reads heart_rate_records can
                // deadlock with a later migration that ALTERs both. Postgres
                // aborts one side; when it is ours, the migration's
                // transaction was rolled back and nothing of it was recorded,
                // so running the migrator again picks up from there.
                println!(
                    "Migration attempt {attempt}/{max_attempts} failed: {e}. Retrying in 1s..."
                );
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(e) => panic!("Failed to run migrations: {e:?}"),
        }
    }

    println!("Migrations applied successfully");
}

/// A deadlock or serialization failure inside a migration that runs in a
/// transaction. `-- no-transaction` migrations are never retried: a failure
/// there can leave half of the file applied.
fn is_retryable(migrator: &sqlx::migrate::Migrator, err: &sqlx::migrate::MigrateError) -> bool {
    let sqlx::migrate::MigrateError::ExecuteMigration(sqlx::Error::Database(db), version) = err
    else {
        return false;
    };
    let transactional = migrator.iter().any(|m| m.version == *version && !m.no_tx);
    transactional && matches!(db.code().as_deref(), Some("40P01" | "40001"))
}
