// Copyright 2026 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Refusal of requests a browser makes for a page of another site.

use axum::extract::{Request, State};
use axum::http::header::{HOST, ORIGIN};
use axum::http::uri::Scheme;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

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

/// Middleware that answers `403` with `{"error": "..."}` to a request for
/// which [`is_cross_site`] holds for the scheme in its state, and passes any
/// other request on.
pub async fn refuse_cross_site(
    State(scheme): State<Scheme>,
    request: Request,
    next: Next,
) -> Response {
    if is_cross_site(request.headers(), &scheme) {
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
