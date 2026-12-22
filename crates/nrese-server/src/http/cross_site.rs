//! A route's guard against requests a browser marks as coming from another site, by their
//! fetch metadata (`Sec-Fetch-Site`), else their `Origin`. It guards repository creation
//! by GraphDB's call (`POST /rest/repositories`), whose multipart body a browser sends to
//! another site without asking first. It runs before authentication and the handler, so
//! nothing of a refused request's body is read, not even what authentication reads ahead: a
//! router gets it as its outermost route layer (`super::routes`).
//!
//! The rule: `GET`, `HEAD` and `OPTIONS` pass. A request with `Sec-Fetch-Site` passes only
//! as `same-origin` or `none` (`same-site` too is refused). Without it, one with `Origin`
//! passes only when that origin's host and port are the server's own: `server.public_url`'s
//! when set, else the `Host` header's (`Origin: null` never). One with neither passes: every
//! client that isn't a browser. The header that decides is refused when sent twice or not as
//! text: `Sec-Fetch-Site` when present (then `Origin` isn't read), else `Origin`.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::state::AppState;

/// The guard: 403 for a request [`passes`] refuses, before anything of it is read.
pub(crate) async fn refuse(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if passes(request.method(), request.headers(), state.public_url()) {
        return next.run(request).await;
    }
    ApiError::forbidden(
        "a request a browser marked as coming from another site is refused on this route",
    )
    .into_response()
}

/// Whether a request of `method` with `headers` passes, the server's own origin being
/// `public_url`'s host and port when that is set, else the `Host` header's.
pub(crate) fn passes(method: &Method, headers: &HeaderMap, public_url: Option<&str>) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    // `Some(None)`: present, but not one value of text (repeated, or not text): refused.
    let value = |name| {
        let mut values = headers.get_all(name).iter();
        let first = values.next()?;
        Some(first.to_str().ok().filter(|_| values.next().is_none()))
    };
    if let Some(site) = value("sec-fetch-site") {
        return matches!(site, Some("same-origin" | "none"));
    }
    let Some(origin) = value("origin") else {
        return true;
    };
    // `null`, or no text: no origin of this server.
    let Some((scheme, origin)) = origin.and_then(authority) else {
        return false;
    };
    let own = match public_url {
        Some(url) => authority(url).map(|(_, own)| own),
        // The `Host` header names no scheme: a port it leaves out is the origin's scheme's.
        None => value("host")
            .flatten()
            .and_then(|host| authority(&format!("{scheme}://{host}")))
            .map(|(_, own)| own),
    };
    own.is_some_and(|own| own == origin)
}

/// The scheme of an origin or URL, and its host and port: in lower case, the scheme's
/// default port written where it is left out. `None` without a scheme (`null`).
fn authority(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    // A port follows the host's last `:`, after an IPv6 address's brackets.
    let host_end = authority.rfind(']').map_or(0, |end| end + 1);
    let port = match (authority[host_end..].contains(':'), scheme.as_str()) {
        (true, _) => "",
        (false, "http") => ":80",
        (false, "https") => ":443",
        (false, _) => "",
    };
    Some((scheme, format!("{authority}{port}")))
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};

    const PASS: bool = true;
    const REFUSE: bool = false;

    /// A row of the rule's table: the case, the request's method and headers, the
    /// server's `public_url`, and whether the request passes.
    type Row = (
        &'static str,
        Method,
        &'static [(&'static str, &'static str)],
        Option<&'static str>,
        bool,
    );

    /// Spec (`docs/ops/http-api.md`, GraphDB's repository calls): `GET`, `HEAD` and
    /// `OPTIONS` pass; a request with `Sec-Fetch-Site` passes only as `same-origin` or
    /// `none`; without it, one with `Origin` passes only when that origin's host and port
    /// are the server's own (`server.public_url`'s when set, else the `Host` header's;
    /// `null` never; hosts compared without case, as DNS names are); one with neither
    /// passes. A mark or origin that isn't one text value is refused. Every row is checked;
    /// the failures are reported together.
    #[test]
    fn the_rule_as_a_table() {
        const PUBLIC: Option<&str> = Some("https://example.org/x");
        let rows: &[Row] = &[
            (
                "GET marked cross-site",
                Method::GET,
                &[("sec-fetch-site", "cross-site")],
                None,
                PASS,
            ),
            (
                "HEAD with a foreign Origin",
                Method::HEAD,
                &[("origin", "https://elsewhere.example")],
                None,
                PASS,
            ),
            (
                "OPTIONS marked cross-site",
                Method::OPTIONS,
                &[("sec-fetch-site", "cross-site")],
                None,
                PASS,
            ),
            (
                "same-origin",
                Method::POST,
                &[("sec-fetch-site", "same-origin")],
                None,
                PASS,
            ),
            (
                "none (typed by the user)",
                Method::POST,
                &[("sec-fetch-site", "none")],
                None,
                PASS,
            ),
            (
                "cross-site",
                Method::POST,
                &[("sec-fetch-site", "cross-site")],
                None,
                REFUSE,
            ),
            (
                "same-site",
                Method::POST,
                &[("sec-fetch-site", "same-site")],
                None,
                REFUSE,
            ),
            (
                "an unknown mark",
                Method::POST,
                &[("sec-fetch-site", "sideways")],
                None,
                REFUSE,
            ),
            (
                "same-origin beside a foreign Origin: the mark decides",
                Method::POST,
                &[
                    ("sec-fetch-site", "same-origin"),
                    ("origin", "https://elsewhere.example"),
                    ("host", "localhost:7878"),
                ],
                None,
                PASS,
            ),
            (
                "cross-site beside the server's own Origin: the mark decides",
                Method::POST,
                &[
                    ("sec-fetch-site", "cross-site"),
                    ("origin", "http://localhost:7878"),
                    ("host", "localhost:7878"),
                ],
                None,
                REFUSE,
            ),
            (
                "Origin of the Host's host and port",
                Method::POST,
                &[
                    ("origin", "http://localhost:7878"),
                    ("host", "localhost:7878"),
                ],
                None,
                PASS,
            ),
            (
                "Origin on its scheme's default port, Host without a port",
                Method::POST,
                &[("origin", "https://example.org"), ("host", "example.org")],
                None,
                PASS,
            ),
            (
                "Origin of another port than the Host's",
                Method::POST,
                &[
                    ("origin", "http://localhost:9999"),
                    ("host", "localhost:7878"),
                ],
                None,
                REFUSE,
            ),
            (
                "Origin of another host than the Host's",
                Method::POST,
                &[
                    ("origin", "http://elsewhere.example:7878"),
                    ("host", "localhost:7878"),
                ],
                None,
                REFUSE,
            ),
            (
                "Origin without a Host",
                Method::POST,
                &[("origin", "http://localhost:7878")],
                None,
                REFUSE,
            ),
            (
                "Origin null",
                Method::POST,
                &[("origin", "null"), ("host", "localhost:7878")],
                None,
                REFUSE,
            ),
            (
                "Origin of public_url's host and port",
                Method::POST,
                &[("origin", "https://example.org"), ("host", "internal:7878")],
                PUBLIC,
                PASS,
            ),
            (
                "Origin of the Host's, public_url set to another",
                Method::POST,
                &[
                    ("origin", "http://internal:7878"),
                    ("host", "internal:7878"),
                ],
                PUBLIC,
                REFUSE,
            ),
            (
                "Origin of public_url's host on another port",
                Method::POST,
                &[("origin", "https://example.org:8443")],
                PUBLIC,
                REFUSE,
            ),
            (
                "Origin of public_url's host by another scheme",
                Method::POST,
                &[("origin", "http://example.org")],
                PUBLIC,
                REFUSE,
            ),
            (
                "an IPv6 Origin of the Host's address and port",
                Method::POST,
                &[("origin", "http://[::1]:7200"), ("host", "[::1]:7200")],
                None,
                PASS,
            ),
            (
                "an IPv6 Origin of another port than the Host's",
                Method::POST,
                &[("origin", "http://[::1]:7201"), ("host", "[::1]:7200")],
                None,
                REFUSE,
            ),
            (
                "an Origin whose host differs from the Host's in case only",
                Method::POST,
                &[
                    ("origin", "http://LocalHost:7878"),
                    ("host", "localhost:7878"),
                ],
                None,
                PASS,
            ),
            (
                "two marks, both same-origin: not one mark, refused",
                Method::POST,
                &[
                    ("sec-fetch-site", "same-origin"),
                    ("sec-fetch-site", "same-origin"),
                ],
                None,
                REFUSE,
            ),
            (
                "a mark that isn't text",
                Method::POST,
                &[("sec-fetch-site", "same-origin\u{e9}")],
                None,
                REFUSE,
            ),
            (
                "two Origins, both the Host's: not one origin, refused",
                Method::POST,
                &[
                    ("origin", "http://localhost:7878"),
                    ("origin", "http://localhost:7878"),
                    ("host", "localhost:7878"),
                ],
                None,
                REFUSE,
            ),
            ("neither header", Method::POST, &[], None, PASS),
            ("neither header, PUT", Method::PUT, &[], None, PASS),
            (
                "DELETE marked cross-site",
                Method::DELETE,
                &[("sec-fetch-site", "cross-site")],
                None,
                REFUSE,
            ),
        ];
        let mut wrong = Vec::new();
        for (case, method, headers, public_url, expected) in rows {
            let mut map = HeaderMap::new();
            for (name, value) in *headers {
                map.append(
                    HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            if super::passes(method, &map, *public_url) != *expected {
                wrong.push(format!(
                    "{case}: expected {}",
                    match expected {
                        true => "pass",
                        false => "refuse",
                    }
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
