use common::error::AppError;

pub(crate) async fn check_user_exists(db: &sqlx::PgPool, user_id: &str) -> Result<(), AppError> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)")
        .bind(user_id)
        .fetch_one(db)
        .await?;
    if !exists {
        return Err(AppError::NotFound("User not found".into()));
    }
    Ok(())
}

/// How long a handler may wait to hand a [`PermissionChangeEvent`] to the NATS
/// client. Publishing only queues the frame locally, so this bounds the
/// pathological case (client buffer full while disconnected) without adding
/// latency to the normal one.
const PERM_CHANGED_PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Fire-and-forget notification that heart-rate visibility may have changed.
///
/// Call only *after* the DB change has committed: ws-gateway re-reads the DB
/// when it sees the event, so publishing earlier could let it re-authorize
/// against the old state. Failure is logged, never surfaced — the write
/// already succeeded, and ws-gateway's periodic re-authorization catches up
/// on a lost event.
pub(crate) async fn publish_perm_changed(
    nats: &async_nats::Client,
    event: common::messages::PermissionChangeEvent,
) {
    use common::messages::subjects;

    let payload = event.payload().into();
    match tokio::time::timeout(
        PERM_CHANGED_PUBLISH_TIMEOUT,
        nats.publish(subjects::PERM_CHANGED, payload),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!(?event, "Failed to publish permission change hint: {e}");
        }
        Err(_) => {
            tracing::warn!(
                ?event,
                timeout_ms = PERM_CHANGED_PUBLISH_TIMEOUT.as_millis() as u64,
                "Timed out publishing permission change hint"
            );
        }
    }
}
