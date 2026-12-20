//! `heart_rate_zones` round-trip through the queries `PATCH /api/users/me`
//! and `GET /api/users/me` use: absent leaves it alone, `null` resets, a value
//! sets both columns.
//!
//! Needs `DATABASE_URL` pointing at a migrated database (skipped locally,
//! required in CI); inserts and removes its own user.

use api_backend::handlers::users::{SELECT_USER_BY_ID, UPDATE_USER_SQL};
use api_backend::models::{HeartRateZones, SelfUser, UserRow};

async fn pool() -> Option<sqlx::PgPool> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        assert!(
            std::env::var("CI").is_err(),
            "DATABASE_URL must be set in CI"
        );
        eprintln!("DATABASE_URL not set; skipping");
        return None;
    };
    Some(sqlx::PgPool::connect(&url).await.unwrap())
}

async fn update(
    db: &sqlx::PgPool,
    id: &str,
    name: Option<&str>,
    zones: Option<Option<&HeartRateZones>>,
) {
    let set = zones.is_some();
    let z = zones.flatten();
    sqlx::query(UPDATE_USER_SQL)
        .bind(name)
        .bind(None::<String>)
        .bind(None::<String>)
        .bind(1_700_000_000_i64)
        .bind(id)
        .bind(set)
        .bind(z.map(|z| z.labels.clone()))
        .bind(z.map(|z| z.thresholds.clone()))
        .execute(db)
        .await
        .unwrap();
}

async fn zones(db: &sqlx::PgPool, id: &str) -> Option<HeartRateZones> {
    let row: UserRow = sqlx::query_as(SELECT_USER_BY_ID)
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap();
    SelfUser::from(row).heart_rate_zones
}

#[tokio::test]
async fn zones_set_keep_and_reset() {
    let Some(db) = pool().await else { return };
    let id = format!("zones-test-{}", uuid::Uuid::new_v4());
    sqlx::query("INSERT INTO users (id, display_name) VALUES ($1, 'z')")
        .bind(&id)
        .execute(&db)
        .await
        .unwrap();

    assert_eq!(zones(&db, &id).await, None);

    let custom = HeartRateZones {
        labels: vec!["休憩".into(), "ふつう".into(), "運動".into(), "全力".into()],
        thresholds: vec![70, 100, 140],
    };
    update(&db, &id, None, Some(Some(&custom))).await;
    assert_eq!(zones(&db, &id).await, Some(custom.clone()));

    // Another field only: zones untouched.
    update(&db, &id, Some("renamed"), None).await;
    assert_eq!(zones(&db, &id).await, Some(custom));

    update(&db, &id, None, Some(None)).await;
    assert_eq!(zones(&db, &id).await, None);

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(&id)
        .execute(&db)
        .await
        .unwrap();
}
