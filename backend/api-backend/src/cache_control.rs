//! `Cache-Control` for authenticated API responses.
//!
//! Default: nothing is cached ([`no_store`]). The one exception is history
//! that can no longer change ([`finalized_json`]): heart-rate data older than
//! the ingest back-fill limit. Those responses may stay in the *browser's*
//! private cache for an hour and revalidate with `ETag` / `If-None-Match`.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// `Cache-Control` of a finalized response. `private`: per-user data, never
/// for a shared cache (Cloudflare, a corporate proxy). One hour bounds how
/// long a revoked viewer, or a timezone change, can leave a stale copy behind
/// in the browser that already fetched it.
pub const FINALIZED_CACHE_CONTROL: &str = "private, max-age=3600";

/// Mark a response as uncacheable by browsers and intermediaries, unless the
/// handler already chose a `Cache-Control` of its own.
///
/// Applied to every authenticated route: those bodies carry per-user data,
/// heart rate history included, which must not linger in a browser cache or
/// be handed out by a shared proxy. A handler opts out only by setting the
/// header itself, which only [`finalized_json`] does. Error responses
/// (`AppError`) never carry one, so they always get `no-store`.
pub async fn no_store(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    }
    resp
}

/// Serialize `value` as JSON; if `finalized`, make it cacheable for an hour in
/// the browser, with a content `ETag`, answering a matching `If-None-Match`
/// with `304 Not Modified` and no body.
///
/// Not `finalized` gives a plain JSON response, left to [`no_store`].
///
/// `Vary: Cookie` keys the browser's copy on the session cookie: paths like
/// `/api/users/me/...` mean someone else after a re-login, and a new login
/// always gets a new cookie. Logout additionally sends
/// `Clear-Site-Data: "cache"`.
pub fn finalized_json<T: Serialize>(value: &T, finalized: bool, req: &HeaderMap) -> Response {
    let body = match serde_json::to_vec(value) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("Failed to serialize response: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if !finalized {
        return json_response(body);
    }

    let etag = etag_for(&body);
    let not_modified = req
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .any(|v| if_none_match_hits(v, &etag));
    let mut resp = if not_modified {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        json_response(body)
    };
    let h = resp.headers_mut();
    // A hex digest in quotes is always a valid header value.
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(FINALIZED_CACHE_CONTROL),
    );
    h.insert(header::VARY, HeaderValue::from_static("Cookie"));
    resp
}

fn json_response(body: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(body));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

/// Strong `ETag` of a response body: the first 128 bits of its SHA-256.
fn etag_for(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    format!("\"{}\"", hex::encode(&digest[..16]))
}

/// RFC 9110 §13.1.2: `*`, or a comma-separated list compared weakly (a `W/`
/// prefix is ignored).
fn if_none_match_hits(value: &HeaderValue, etag: &str) -> bool {
    let Ok(value) = value.to_str() else {
        return false;
    };
    value.split(',').map(str::trim).any(|candidate| {
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sets_no_store_when_the_handler_chose_nothing() {
        let resp = Response::builder().body(Body::empty()).unwrap();
        let resp = no_store(resp).await;
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(resp.headers()[header::PRAGMA], "no-cache");
    }

    #[tokio::test]
    async fn keeps_a_cache_control_the_handler_chose() {
        let resp = Response::builder()
            .header(header::CACHE_CONTROL, FINALIZED_CACHE_CONTROL)
            .body(Body::empty())
            .unwrap();
        let resp = no_store(resp).await;
        assert_eq!(
            resp.headers().get_all(header::CACHE_CONTROL).iter().count(),
            1
        );
        assert_eq!(
            resp.headers()[header::CACHE_CONTROL],
            FINALIZED_CACHE_CONTROL
        );
        assert!(resp.headers().get(header::PRAGMA).is_none());
    }

    async fn body_bytes(resp: Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn live_json_carries_no_cache_headers() {
        let resp = finalized_json(&[1, 2, 3], false, &HeaderMap::new());
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get(header::CACHE_CONTROL).is_none());
        assert!(resp.headers().get(header::ETAG).is_none());
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(body_bytes(resp).await, b"[1,2,3]");
    }

    #[tokio::test]
    async fn finalized_json_is_privately_cacheable_with_an_etag() {
        let resp = finalized_json(&[1, 2, 3], true, &HeaderMap::new());
        assert_eq!(resp.status(), StatusCode::OK);
        let h = resp.headers();
        assert_eq!(h[header::CACHE_CONTROL], "private, max-age=3600");
        assert_eq!(h[header::VARY], "Cookie");
        let etag = h[header::ETAG].to_str().unwrap().to_owned();
        assert!(etag.starts_with('"') && etag.ends_with('"') && etag.len() == 34);
        // The middleware must leave it alone.
        let resp = no_store(resp).await;
        assert_eq!(
            resp.headers()[header::CACHE_CONTROL],
            FINALIZED_CACHE_CONTROL
        );
        assert_eq!(body_bytes(resp).await, b"[1,2,3]");
    }

    fn with_inm(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, HeaderValue::from_str(v).unwrap());
        h
    }

    #[tokio::test]
    async fn matching_if_none_match_gets_304_without_body() {
        let first = finalized_json(&[1, 2, 3], true, &HeaderMap::new());
        let etag = first.headers()[header::ETAG].to_str().unwrap().to_owned();

        for inm in [
            etag.clone(),
            format!("W/{etag}"),
            format!("\"other\", {etag}"),
            "*".to_owned(),
        ] {
            let resp = finalized_json(&[1, 2, 3], true, &with_inm(&inm));
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "{inm}");
            assert_eq!(resp.headers()[header::ETAG], etag.as_str());
            assert_eq!(
                resp.headers()[header::CACHE_CONTROL],
                FINALIZED_CACHE_CONTROL
            );
            assert!(body_bytes(resp).await.is_empty());
        }
    }

    #[tokio::test]
    async fn changed_body_or_live_window_ignores_if_none_match() {
        let etag = finalized_json(&[1, 2, 3], true, &HeaderMap::new()).headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_owned();
        let changed = finalized_json(&[1, 2, 4], true, &with_inm(&etag));
        assert_eq!(changed.status(), StatusCode::OK);
        assert_ne!(changed.headers()[header::ETAG], etag.as_str());

        let live = finalized_json(&[1, 2, 3], false, &with_inm(&etag));
        assert_eq!(live.status(), StatusCode::OK);
    }
}
