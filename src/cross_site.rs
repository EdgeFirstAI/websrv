// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Refusal of requests a browser makes for a page of another site.

use axum::extract::Request;
use axum::http::header::{HOST, ORIGIN};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

/// Header a browser sets to the relation between the page that makes a
/// request and the server.
pub const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// Whether `headers` are those of a request made for a page of another site.
///
/// With a `Sec-Fetch-Site` header, any value other than `same-origin` and
/// `none` is. Without one, an `Origin` header is when its host and port
/// differ from the `Host` header or there is no `Host` header; the default
/// port of the origin's scheme, 443 for `https` and 80 otherwise, is the same
/// as no port in both. A request with neither header is not.
pub fn is_cross_site(headers: &HeaderMap) -> bool {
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
    match (origin, host) {
        (Some((scheme, authority)), Some(host)) => {
            let default_port = if scheme.eq_ignore_ascii_case("https") {
                ":443"
            } else {
                ":80"
            };
            let bare = |authority: &str| -> usize {
                authority
                    .strip_suffix(default_port)
                    .map_or(authority.len(), str::len)
            };
            !authority[..bare(authority)].eq_ignore_ascii_case(&host[..bare(host)])
        }
        _ => true,
    }
}

/// Middleware that answers `403` with `{"error": "..."}` to a request for
/// which [`is_cross_site`] holds, and passes any other request on.
pub async fn refuse_cross_site(request: Request, next: Next) -> Response {
    if is_cross_site(request.headers()) {
        let error = "requests from a page of another site are refused";
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": error })),
        )
            .into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for &(name, value) in pairs {
            map.insert(name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn a_request_without_browser_headers_is_not_cross_site() {
        assert!(!is_cross_site(&headers(&[])));
        assert!(!is_cross_site(&headers(&[("host", "unit.local")])));
    }

    #[test]
    fn sec_fetch_site_decides_when_present() {
        for site in ["same-origin", "none"] {
            let request = headers(&[("sec-fetch-site", site), ("origin", "https://other.test")]);
            assert!(!is_cross_site(&request), "{site}");
        }
        for site in ["cross-site", "same-site", "", "SAME-ORIGIN"] {
            let request = headers(&[
                ("sec-fetch-site", site),
                ("origin", "https://unit.local"),
                ("host", "unit.local"),
            ]);
            assert!(is_cross_site(&request), "{site:?}");
        }
    }

    #[test]
    fn origin_is_compared_with_host_without_sec_fetch_site() {
        for (origin, host) in [
            ("https://unit.local", "unit.local"),
            ("https://Unit.Local", "unit.local"),
            ("http://10.10.41.101:8080", "10.10.41.101:8080"),
            ("https://unit.local", "unit.local:443"),
            ("https://unit.local:443", "unit.local"),
            ("http://unit.local", "unit.local:80"),
            ("HTTPS://unit.local", "unit.local:443"),
            ("https://[fe80::1]", "[fe80::1]:443"),
            ("http://unit.local:443", "unit.local:443"),
        ] {
            let request = headers(&[("origin", origin), ("host", host)]);
            assert!(!is_cross_site(&request), "{origin} {host}");
        }
        for (origin, host) in [
            ("https://other.test", "unit.local"),
            ("https://unit.local:8443", "unit.local"),
            ("https://unit.local", "unit.local:80"),
            ("http://unit.local", "unit.local:443"),
            ("http://unit.local:443", "unit.local"),
            ("https://unit.local.other.test", "unit.local"),
            ("null", "unit.local"),
            ("unit.local", "unit.local"),
        ] {
            let request = headers(&[("origin", origin), ("host", host)]);
            assert!(is_cross_site(&request), "{origin} {host}");
        }
        assert!(is_cross_site(&headers(&[("origin", "https://unit.local")])));
    }
}
