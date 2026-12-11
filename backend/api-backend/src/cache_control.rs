//! `Cache-Control` for authenticated API responses.

use axum::http::{HeaderValue, header};
use axum::response::Response;

/// Mark a response as uncacheable by browsers and intermediaries.
///
/// Applied to every authenticated route: those bodies carry per-user data,
/// heart rate history included, which must not linger in a browser cache or
/// be handed out by a shared proxy. Overwrites whatever a handler set.
pub async fn no_store(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    #[tokio::test]
    async fn sets_no_store_and_overrides_existing_value() {
        let resp = Response::builder()
            .header(header::CACHE_CONTROL, "public, max-age=3600")
            .body(Body::empty())
            .unwrap();
        let resp = no_store(resp).await;
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(resp.headers()[header::PRAGMA], "no-cache");
        assert_eq!(
            resp.headers().get_all(header::CACHE_CONTROL).iter().count(),
            1
        );
    }
}
