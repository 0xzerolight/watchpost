//! Router-level proofs for the security-header middleware, driven through the
//! real `axum::Router` via `tower::ServiceExt::oneshot`.
//!
//! The headers are pinned end to end rather than unit-tested on the middleware
//! alone, because two of the guarantees are about *where* the layer sits: a
//! CSRF-rejected POST never reaches a handler and must still be decorated, and
//! an asset response must keep the year-long `immutable` it sets for itself.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use common::{TOKEN, app, body_string, get, header};

/// Every header that must ride on every response, whatever the status.
fn assert_common_headers(resp: &axum::response::Response, what: &str) {
    assert_eq!(header(resp, "x-content-type-options"), "nosniff", "{what}");
    assert_eq!(header(resp, "x-frame-options"), "DENY", "{what}");
    assert_eq!(header(resp, "referrer-policy"), "same-origin", "{what}");
    assert_eq!(
        header(resp, "cross-origin-opener-policy"),
        "same-origin",
        "{what}"
    );
    // `/repos/{id}` and `/settings` answer an htmx swap with a fragment at the
    // page's own URL, so a cache has to key on the target too.
    assert_eq!(header(resp, "vary"), "accept-encoding, hx-target", "{what}");
    assert!(
        !header(resp, "content-security-policy").is_empty(),
        "{what}"
    );
}

#[tokio::test]
async fn the_repositories_page_carries_every_header() {
    let resp = get("/repos").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_common_headers(&resp, "index");
}

/// Pinned byte-for-byte. `script-src` is a bare `'self'` — no `'unsafe-inline'`
/// anywhere, which is the whole point of the shell's htmx config being a served
/// file — and the only relaxations left are `data: https:` for images (the
/// favicon is inlined as a data URI, and markdown-rendered event notes embed
/// https screenshots). A change to any of them is a deliberate decision, not a
/// drive-by edit.
#[tokio::test]
async fn the_policy_is_exactly_this() {
    let resp = get("/repos").await;
    assert_eq!(
        header(&resp, "content-security-policy"),
        "default-src 'self'; base-uri 'none'; form-action 'self'; \
         frame-ancestors 'none'; object-src 'none'; img-src 'self' data: https:; \
         style-src 'self'; script-src 'self'; connect-src 'self'"
    );
}

/// `no-cache` revalidates but keeps the page in the back/forward cache, so
/// Back stays instant. `no-store` would turn it into a full refetch.
#[tokio::test]
async fn html_is_revalidated_not_unstored() {
    let resp = get("/repos").await;
    assert!(header(&resp, "content-type").starts_with("text/html"));
    assert_eq!(header(&resp, "cache-control"), "no-cache");
}

#[tokio::test]
async fn assets_keep_their_immutable_year() {
    let resp = get("/assets/app.css").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_common_headers(&resp, "app.css");
    assert_eq!(
        header(&resp, "cache-control"),
        "public, max-age=31536000, immutable"
    );
}

/// A rejected POST never reaches a handler, which is exactly why the layer
/// sits outside CSRF: a 403 rendered by the middleware is still a document the
/// browser parses.
#[tokio::test]
async fn a_csrf_rejection_is_decorated_too() {
    let resp = app()
        .oneshot(
            Request::post("/sync")
                .header("cookie", format!("wp_csrf_http={TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_common_headers(&resp, "csrf rejection");
}

#[tokio::test]
async fn a_404_is_decorated_too() {
    let resp = get("/assets/nope.js").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_common_headers(&resp, "404");
}

/// `style-src 'self'` blocks the inline `<style>` htmx injects for its request
/// indicators, which would leave every spinner permanently visible. The opt-out
/// and the replacement rules have to travel with the policy.
#[tokio::test]
async fn the_htmx_indicator_styles_are_ours_now() {
    let js = body_string(get("/assets/htmx-config.js").await).await;
    assert!(
        js.contains("htmx.config.includeIndicatorStyles = false"),
        "htmx-config.js must switch off htmx's injected indicator <style>"
    );

    let css = body_string(get("/assets/app.css").await).await;
    for rule in [
        ".htmx-indicator",
        ".htmx-request .htmx-indicator",
        ".htmx-request.htmx-indicator",
    ] {
        assert!(css.contains(rule), "app.css is missing `{rule}`");
    }
}
