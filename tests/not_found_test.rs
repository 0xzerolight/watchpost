//! Router-level proofs that a request watchpost has no page for still gets
//! one: the styled shell with its nav, a calm notice and a way back.
//!
//! The router used to answer an unknown path with an empty 404 and a wrong
//! method with an empty 405, which a browser paints as a blank white page.
//! These pin the fallbacks' place in the middleware stack as well as their
//! body: they are registered before the layers, so an install without a token
//! still sends the request to `/setup` and every answer carries the CSP. The
//! body never repeats the path or the method it was asked for.

mod common;

use axum::Router;
use axum::http::StatusCode;

use common::{app, body_string, dead_base, get_from, state_without_a_token};
use watchpost::routes::router;

/// An install with a token: the setup gate lets every request through.
fn configured() -> Router {
    app()
}

/// An install nobody has given a token to yet.
fn unconfigured() -> Router {
    router(state_without_a_token(dead_base()))
}

fn header(resp: &axum::response::Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
}

#[tokio::test]
async fn an_unknown_path_renders_the_styled_not_found_page() {
    let resp = get_from(&configured(), "/does-not-exist").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let content_type = header(&resp, "content-type").unwrap_or_default();
    assert!(content_type.starts_with("text/html"), "{content_type:?}");
    assert!(
        header(&resp, "content-security-policy").is_some(),
        "the fallback must sit inside the security-header layer"
    );

    let body = body_string(resp).await;
    assert!(body.starts_with("<!DOCTYPE html>"), "{body}");
    assert!(body.contains("<nav"), "{body}");
    assert!(body.contains(r#"href="/analytics""#), "{body}");
    assert!(body.contains("<h1>Not found</h1>"), "{body}");
    // One calm notice: a stale bookmark is not an alert.
    assert_eq!(
        body.matches(r#"role="status">That page or item does not exist."#)
            .count(),
        1,
        "{body}"
    );
    assert!(!body.contains("wp-notice-error"), "{body}");
    assert!(
        body.contains(r#"<a href="/repos">Back to repos</a>"#),
        "{body}"
    );
    assert!(
        !body.contains("does-not-exist"),
        "the path was echoed: {body}"
    );
}

#[tokio::test]
async fn a_wrong_method_renders_the_same_shell_without_echoing_the_request() {
    for path in ["/sync", "/settings/repos"] {
        let resp = get_from(&configured(), path).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert!(header(&resp, "content-security-policy").is_some(), "{path}");

        let body = body_string(resp).await;
        assert!(body.starts_with("<!DOCTYPE html>"), "{path}: {body}");
        assert!(body.contains("<nav"), "{path}: {body}");
        assert!(body.contains("<h1>Not a page</h1>"), "{path}: {body}");
        assert!(!body.contains(path), "{path} was echoed: {body}");
        assert!(
            !body.contains("GET"),
            "{path}: the method was echoed: {body}"
        );
    }
}

/// This one already passes before the change: it pins that the gate keeps
/// wrapping whatever answers a miss, so a fallback registered after the layers
/// (which would skip the gate) fails here.
#[tokio::test]
async fn an_unconfigured_install_sends_an_unknown_path_to_setup() {
    let resp = get_from(&unconfigured(), "/does-not-exist").await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    assert_eq!(header(&resp, "location").as_deref(), Some("/setup"));
}
