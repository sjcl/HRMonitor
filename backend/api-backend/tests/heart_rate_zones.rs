//! `heart_rate_zones` round-trip through the queries `PATCH /api/users/me`
//! and `GET /api/users/me` use: absent leaves it alone, `null` resets, a value
//! sets both columns. Also: the DB keeps the two columns in step, and group
//! members only see the zones of members whose heart rate they may view.
//!
//! Needs `DATABASE_URL` pointing at a migrated database (skipped locally,
//! required in CI); inserts and removes its own user.

use api_backend::handlers::groups::ACTIVE_MEMBERS_SQL;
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

#[tokio::test]
async fn check_rejects_half_set_zones() {
    let Some(db) = pool().await else { return };
    let id = format!("zones-check-{}", uuid::Uuid::new_v4());
    sqlx::query("INSERT INTO users (id, display_name) VALUES ($1, 'z')")
        .bind(&id)
        .execute(&db)
        .await
        .unwrap();

    for (labels, thresholds) in [
        (Some(vec!["a", "b", "c", "d"]), None),
        (None, Some(vec![80, 110, 150])),
        (Some(vec!["a", "b", "c"]), Some(vec![80, 110, 150])),
    ] {
        let err = sqlx::query(
            "UPDATE users SET hr_zone_labels = $2, hr_zone_thresholds = $3 WHERE id = $1",
        )
        .bind(&id)
        .bind(labels)
        .bind(thresholds)
        .execute(&db)
        .await
        .expect_err("half-set zones must violate users_hr_zones_shape");
        assert_eq!(
            err.as_database_error().and_then(|e| e.constraint()),
            Some("users_hr_zones_shape")
        );
    }

    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(&id)
        .execute(&db)
        .await
        .unwrap();
}

#[tokio::test]
async fn group_members_only_expose_viewable_zones() {
    let Some(db) = pool().await else { return };
    let tag = uuid::Uuid::new_v4();
    let group: String = sqlx::query_scalar("INSERT INTO groups (name) VALUES ('z') RETURNING id")
        .fetch_one(&db)
        .await
        .unwrap();

    // (suffix, visibility, sharing in this group)
    let members = [
        ("viewer", "group_default", false),
        ("shared", "group_default", true),
        ("not-sharing", "group_default", false),
        ("private", "private", true),
    ];
    let ids: Vec<String> = members
        .iter()
        .map(|(s, _, _)| format!("zones-{s}-{tag}"))
        .collect();
    for ((_, vis, sharing), id) in members.iter().zip(&ids) {
        sqlx::query(
            "INSERT INTO users (id, display_name, heart_rate_visibility,
                                hr_zone_labels, hr_zone_thresholds)
             VALUES ($1, 'z', $2, ARRAY['a','b','c','d'], ARRAY[70,100,140])",
        )
        .bind(id)
        .bind(vis)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO group_members (group_id, user_id, sharing) VALUES ($1, $2, $3)")
            .bind(&group)
            .bind(id)
            .bind(sharing)
            .execute(&db)
            .await
            .unwrap();
    }

    type Row = (
        String,
        String,
        Option<String>,
        String,
        bool,
        Option<Vec<String>>,
        Option<Vec<i32>>,
    );
    let rows: Vec<Row> = sqlx::query_as(ACTIVE_MEMBERS_SQL)
        .bind(&group)
        .bind(&ids[0])
        .fetch_all(&db)
        .await
        .unwrap();
    let visible = |id: &str| {
        let r = rows.iter().find(|r| r.0 == id).unwrap();
        assert_eq!(r.5.is_some(), r.6.is_some());
        r.5.is_some()
    };
    assert!(visible(&ids[0]), "own zones, even when not sharing");
    assert!(visible(&ids[1]), "sharing, group_default");
    assert!(!visible(&ids[2]), "not sharing in this group");
    assert!(!visible(&ids[3]), "private");

    sqlx::query("DELETE FROM groups WHERE id = $1")
        .bind(&group)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = ANY($1)")
        .bind(&ids)
        .execute(&db)
        .await
        .unwrap();
}
