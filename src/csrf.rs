//! CSRF protection: double-submit cookie with a header-only comparison.
//!
//! The CSRF cookie holds 32 random bytes as hex. Every state-changing
//! request must echo that exact value back in the `x-csrf-token` header; the
//! two are compared in constant time. Because the token only ever travels back
//! in a header (never in a form field), an attacker's cross-site form post
//! cannot carry it — the browser will attach the cookie but not the header, and
//! same-origin policy keeps the attacker from reading the cookie to forge one.
//!
//! The cookie is deliberately **not** `HttpOnly`: the token is server-embedded
//! into rendered pages, so scripts never need `document.cookie`, but the spec
//! keeps the flag off so a page can recover the token client-side if needed.
//! `SameSite=Lax` is a second line of defence, not the primary one.
//!
//! The other two attributes are about the cookie surviving rather than
//! defending. `Max-Age` gives it 30 days: a session cookie dies with the
//! browser, and the page rendered from a stale bfcache entry afterwards then
//! carries a token with no cookie behind it — a 403 the user cannot explain or
//! clear. `Secure` is added only when `x-forwarded-proto` says the browser
//! spoke HTTPS, because setting it unconditionally would make the cookie
//! invisible to a plain-HTTP deployment and break every POST there.
//!
//! The two schemes use two names, `__Secure-wp_csrf` over HTTPS and
//! `wp_csrf_http` otherwise, chosen by [`cookie_name`] alone. An instance is
//! often reachable both ways on one hostname, and cookies are shared across the
//! schemes: a browser neither sends a `Secure` cookie over plain HTTP nor lets
//! plain HTTP overwrite it. Under one name, a single HTTPS visit therefore
//! refused every plain-HTTP POST for the cookie's whole lifetime. The
//! `__Secure-` prefix also makes the browser itself refuse that name from an
//! insecure origin.
//!
//! Neither name is the bare `wp_csrf` that releases up to 1.5.0 set for both
//! schemes. A browser that visited one of those over HTTPS still holds it as a
//! `Secure` cookie for up to 30 days, and plain HTTP can neither send nor
//! replace it, so reusing the name there would keep that browser locked out.
//!
//! Only a cookie shaped like one this module minted (64 lowercase hex) is
//! honoured. On a safe request anything else is replaced, on an unsafe one it
//! can never authorise: a value the server never issued is not a secret, so an
//! attacker who can plant a cookie must not be able to satisfy the other half
//! by simply echoing what they planted.
//!
//! First-visit correctness is the whole point of the ordering below: on a GET
//! with no cookie the token is generated *before* the handler runs and stashed
//! in the request extensions, so the first page render already embeds a token
//! that matches the cookie set on that same response. Without that, the first
//! POST of a session would always 403.
//!
//! The cookie rides on HTML responses only. Nothing else embeds the token, and
//! an asset is `public, immutable` for a year: a shared cache that stored one
//! together with its `Set-Cookie` would hand the same token to every visitor.

use std::fmt::Write as _;

use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use crate::errors::AppError;
use crate::routes::security::is_html;

/// Name of the double-submit cookie when the browser spoke plain HTTP.
pub const CSRF_COOKIE: &str = "wp_csrf_http";
/// Name of the double-submit cookie when the browser spoke HTTPS.
pub const SECURE_CSRF_COOKIE: &str = "__Secure-wp_csrf";
/// Header that must echo the cookie value on unsafe methods.
pub const CSRF_HEADER: &str = "x-csrf-token";
/// Cookie lifetime in seconds (30 days).
const COOKIE_MAX_AGE: u32 = 2_592_000;

/// The CSRF token for the current request.
///
/// Extracted from the request extensions (set by [`csrf_middleware`] on a
/// first visit), falling back to the CSRF cookie. If neither is present —
/// only possible when the middleware is not layered on the router — the token
/// is the empty string, which no unsafe request can validate against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsrfToken(pub String);

impl<S> FromRequestParts<S> for CsrfToken
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(token) = parts.extensions.get::<CsrfToken>() {
            return Ok(token.clone());
        }
        Ok(CsrfToken(
            cookie_value(&parts.headers, cookie_name(&parts.headers))
                .unwrap_or_default()
                .to_owned(),
        ))
    }
}

/// Read one cookie out of the `cookie` header(s).
///
/// Hand-rolled rather than pulling in a cookie crate: watchpost sets one cookie
/// per response at most and never needs attribute parsing, quoting, or signing.
fn cookie_value<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| key.trim() == name)
        .map(|(_, value)| value.trim())
}

/// Does `s` have the shape [`generate_token`] produces — 64 lowercase hex?
///
/// A cookie that fails this never came from here: it is a truncated value, a
/// leftover from another app on the same host, or a probe. Checking the shape
/// first is what lets a malformed cookie be *replaced* on a safe request
/// instead of wedging the session into permanent 403s.
fn is_token_format(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Did the request reach the proxy over HTTPS?
///
/// Only the first hop's scheme matters: `x-forwarded-proto` accumulates one
/// entry per proxy, and the leftmost is the one the browser actually spoke.
fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"))
}

/// The CSRF cookie's name for this request's scheme.
///
/// Reading and writing both ask here, so the cookie a page sets is always the
/// one its POST is checked against. Accepting either name on the read path was
/// rejected: over HTTPS it would honour a `wp_csrf_http` planted from plain HTTP.
fn cookie_name(headers: &HeaderMap) -> &'static str {
    if forwarded_https(headers) {
        SECURE_CSRF_COOKIE
    } else {
        CSRF_COOKIE
    }
}

/// 32 bytes of OS randomness as lowercase hex (64 chars).
fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS RNG unavailable");
    bytes.iter().fold(String::with_capacity(64), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Double-submit CSRF middleware, layered on the whole router.
pub async fn csrf_middleware(mut req: Request, next: Next) -> Response {
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let name = cookie_name(req.headers());

    if !safe {
        // Unsafe method: both halves must be present and identical, and the
        // handler must not run otherwise.
        let sent = req
            .headers()
            .get(CSRF_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let stored = cookie_value(req.headers(), name).unwrap_or_default();
        // A cookie this server never minted is not a secret, so echoing it back
        // proves nothing; `ct_eq` on slices is length-aware and short-circuit
        // free, and a well-formed `stored` forces `sent` to match it exactly.
        let matches: bool =
            is_token_format(stored) && sent.as_bytes().ct_eq(stored.as_bytes()).into();
        return if matches {
            next.run(req).await
        } else {
            AppError::Csrf.into_response()
        };
    }

    // A malformed cookie is treated as no cookie at all: it is overwritten here
    // rather than carried forward, since keeping it would 403 every POST.
    if let Some(existing) = cookie_value(req.headers(), name)
        .filter(|value| is_token_format(value))
        .map(str::to_owned)
    {
        req.extensions_mut().insert(CsrfToken(existing));
        return next.run(req).await;
    }

    let token = generate_token();
    req.extensions_mut().insert(CsrfToken(token.clone()));
    let mut resp = next.run(req).await;
    if !is_html(&resp) {
        return resp;
    }
    let mut cookie = format!("{name}={token}; Path=/; SameSite=Lax; Max-Age={COOKIE_MAX_AGE}");
    if name == SECURE_CSRF_COOKIE {
        cookie.push_str("; Secure");
    }
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, value);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        headers
    }

    #[test]
    fn cookie_value_picks_the_named_pair() {
        let headers = headers("a=1; wp_csrf_http=deadbeef; b=2");
        assert_eq!(cookie_value(&headers, CSRF_COOKIE), Some("deadbeef"));
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[test]
    fn cookie_value_ignores_prefix_collisions() {
        let headers = headers(
            "xwp_csrf_http=nope; wp_csrf_http_other=nope2; __Secure-wp_csrf=nope3; wp_csrf=old",
        );
        assert_eq!(cookie_value(&headers, CSRF_COOKIE), None);
    }

    #[test]
    fn the_plain_http_name_is_not_the_one_older_releases_set_as_secure() {
        assert_ne!(CSRF_COOKIE, "wp_csrf");
        assert_ne!(SECURE_CSRF_COOKIE, "wp_csrf");
    }

    #[test]
    fn each_scheme_has_its_own_cookie_name() {
        let mut headers = HeaderMap::new();
        assert_eq!(cookie_name(&headers), "wp_csrf_http");
        headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        assert_eq!(cookie_name(&headers), "wp_csrf_http");
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(cookie_name(&headers), "__Secure-wp_csrf");
    }

    #[test]
    fn generated_tokens_are_hex_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn generated_tokens_pass_the_format_check() {
        assert!(is_token_format(&generate_token()));
    }

    #[test]
    fn is_token_format_rejects_anything_else() {
        let valid = "0123456789abcdef".repeat(4);
        assert!(is_token_format(&valid));
        assert!(!is_token_format(""));
        assert!(!is_token_format("abc123"));
        // Right alphabet, wrong length.
        assert!(!is_token_format(&valid[..63]));
        assert!(!is_token_format(&format!("{valid}0")));
        // Right length, wrong alphabet.
        assert!(!is_token_format(&valid.to_uppercase()));
        assert!(!is_token_format(&"g".repeat(64)));
        assert!(!is_token_format(&format!("{} ", &valid[..63])));
    }

    #[test]
    fn forwarded_https_reads_only_the_first_hop() {
        let proto = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-proto", HeaderValue::from_str(value).unwrap());
            forwarded_https(&headers)
        };
        assert!(proto("https"));
        assert!(proto("HTTPS"));
        assert!(proto(" https , http"));
        assert!(!proto("http"));
        assert!(!proto("http, https"));
        assert!(!proto(""));
        assert!(!forwarded_https(&HeaderMap::new()));
    }
}
