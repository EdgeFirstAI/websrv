// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Refusal of state-changing requests and WebSocket upgrades a browser makes
//! for a page of another site.

use axum::extract::{Request, State};
use axum::http::header::{HOST, ORIGIN, UPGRADE};
use axum::http::uri::Scheme;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};

/// Header a browser sets to the relation between the page that makes a
/// request and the server.
pub const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// Whether `headers` are those of a request made for a page of another site,
/// for a server reached with `scheme`.
///
/// With a `Sec-Fetch-Site` header, any value other than `same-origin` and
/// `none` is. Without one, an `Origin` header is unless its scheme is `scheme`
/// and its host and port are those of the `Host` header; the default port of
/// `scheme`, 443 for `https` and 80 otherwise, is the same as no port in both.
/// A request with neither header is not.
pub fn is_cross_site(headers: &HeaderMap, scheme: &Scheme) -> bool {
    if let Some(site) = headers.get(SEC_FETCH_SITE) {
        return !matches!(site.as_bytes(), b"same-origin" | b"none");
    }
    let Some(origin) = headers.get(ORIGIN) else {
        return false;
    };
    let origin = origin
        .to_str()
        .ok()
        .and_then(|origin| origin.split_once("://"));
    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    let (Some((origin_scheme, authority)), Some(host)) = (origin, host) else {
        return true;
    };
    let default_port = if *scheme == Scheme::HTTPS {
        ":443"
    } else {
        ":80"
    };
    let bare = |authority: &str| -> usize {
        authority
            .strip_suffix(default_port)
            .map_or(authority.len(), str::len)
    };
    !origin_scheme.eq_ignore_ascii_case(scheme.as_str())
        || !authority[..bare(authority)].eq_ignore_ascii_case(&host[..bare(host)])
}

/// Whether `method` can change state: any method other than `GET`, `HEAD` and
/// `OPTIONS`.
pub fn is_write(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Whether `headers` ask for an upgrade to the WebSocket protocol: an
/// `Upgrade` header that lists `websocket`, in any case.
pub fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers.get_all(UPGRADE).iter().any(|upgrade| {
        upgrade
            .as_bytes()
            .split(|byte| *byte == b',')
            .any(|protocol| protocol.trim_ascii().eq_ignore_ascii_case(b"websocket"))
    })
}

/// Middleware that answers `403` with `{"error": "..."}` to a request for
/// which [`is_cross_site`] holds for the scheme in its state and whose method
/// [`is_write`] or which [`is_websocket_upgrade`], and passes any other
/// request on.
pub async fn refuse_cross_site(
    State(scheme): State<Scheme>,
    request: Request,
    next: Next,
) -> Response {
    let guarded = is_write(request.method()) || is_websocket_upgrade(request.headers());
    if guarded && is_cross_site(request.headers(), &scheme) {
        let error = "requests from a page of another site are refused";
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response();
    }
    next.run(request).await
}

/// Puts [`refuse_cross_site`], for a server reached with `scheme`, in front
/// of every route of `router` and of its fallback.
pub fn guard(router: Router, scheme: Scheme) -> Router {
    router.layer(middleware::from_fn_with_state(scheme, refuse_cross_site))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(name, value) in pairs {
            map.insert(name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn every_method_but_get_head_and_options_is_a_write() {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(!is_write(&method), "{method}");
        }
        for method in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::CONNECT,
            Method::TRACE,
            Method::from_bytes(b"PURGE").unwrap(),
        ] {
            assert!(is_write(&method), "{method}");
        }
    }

    #[test]
    fn an_upgrade_header_naming_websocket_is_a_websocket_upgrade() {
        for upgrade in ["websocket", "WebSocket", "h2c, websocket", " websocket "] {
            assert!(
                is_websocket_upgrade(&headers(&[("upgrade", upgrade)])),
                "{upgrade:?}"
            );
        }
        for upgrade in ["h2c", "", "websockets", "web socket"] {
            assert!(
                !is_websocket_upgrade(&headers(&[("upgrade", upgrade)])),
                "{upgrade:?}"
            );
        }
        assert!(!is_websocket_upgrade(&headers(&[(
            "connection",
            "upgrade"
        )])));
        let mut other_bytes = HeaderMap::new();
        other_bytes.insert(
            UPGRADE,
            HeaderValue::from_bytes(b"h2c\xff, websocket").unwrap(),
        );
        assert!(is_websocket_upgrade(&other_bytes));
    }

    #[test]
    fn a_request_without_browser_headers_is_not_cross_site() {
        for scheme in [Scheme::HTTP, Scheme::HTTPS] {
            assert!(!is_cross_site(&headers(&[]), &scheme));
            assert!(!is_cross_site(&headers(&[("host", "unit.local")]), &scheme));
        }
    }

    #[test]
    fn sec_fetch_site_decides_when_present() {
        for site in ["same-origin", "none"] {
            let request = headers(&[("sec-fetch-site", site), ("origin", "https://other.test")]);
            assert!(!is_cross_site(&request, &Scheme::HTTPS), "{site}");
        }
        for site in ["cross-site", "same-site", "", "SAME-ORIGIN"] {
            let request = headers(&[
                ("sec-fetch-site", site),
                ("origin", "https://unit.local"),
                ("host", "unit.local"),
            ]);
            assert!(is_cross_site(&request, &Scheme::HTTPS), "{site:?}");
        }
    }

    #[test]
    fn origin_is_compared_with_the_served_scheme_and_host_without_sec_fetch_site() {
        for (scheme, origin, host) in [
            (Scheme::HTTPS, "https://unit.local", "unit.local"),
            (Scheme::HTTPS, "https://Unit.Local", "unit.local"),
            (Scheme::HTTPS, "HTTPS://unit.local", "unit.local:443"),
            (Scheme::HTTPS, "https://unit.local", "unit.local:443"),
            (Scheme::HTTPS, "https://unit.local:443", "unit.local"),
            (Scheme::HTTPS, "https://unit.local:8443", "unit.local:8443"),
            (Scheme::HTTPS, "https://[fe80::1]", "[fe80::1]:443"),
            (Scheme::HTTP, "http://unit.local", "unit.local"),
            (Scheme::HTTP, "http://unit.local", "unit.local:80"),
            (
                Scheme::HTTP,
                "http://10.10.41.101:8080",
                "10.10.41.101:8080",
            ),
            (Scheme::HTTP, "http://unit.local:443", "unit.local:443"),
        ] {
            let request = headers(&[("origin", origin), ("host", host)]);
            assert!(
                !is_cross_site(&request, &scheme),
                "{scheme} {origin} {host}"
            );
        }
        for (scheme, origin, host) in [
            (Scheme::HTTPS, "http://unit.local", "unit.local"),
            (Scheme::HTTPS, "http://unit.local:443", "unit.local:443"),
            (Scheme::HTTPS, "https://other.test", "unit.local"),
            (Scheme::HTTPS, "https://unit.local:8443", "unit.local"),
            (Scheme::HTTPS, "https://unit.local", "unit.local:80"),
            (Scheme::HTTPS, "https://unit.local.other.test", "unit.local"),
            (Scheme::HTTPS, "null", "unit.local"),
            (Scheme::HTTPS, "unit.local", "unit.local"),
            (Scheme::HTTP, "https://unit.local", "unit.local"),
            (Scheme::HTTP, "http://unit.local", "unit.local:443"),
            (Scheme::HTTP, "http://unit.local:443", "unit.local"),
        ] {
            let request = headers(&[("origin", origin), ("host", host)]);
            assert!(is_cross_site(&request, &scheme), "{scheme} {origin} {host}");
        }
        let no_host = headers(&[("origin", "https://unit.local")]);
        assert!(is_cross_site(&no_host, &Scheme::HTTPS));
    }
}
