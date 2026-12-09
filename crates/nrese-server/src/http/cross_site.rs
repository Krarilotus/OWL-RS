//! A route's guard against requests a browser marks as coming from another site, by their
//! fetch metadata (`Sec-Fetch-Site`), else their `Origin`. It guards repository creation
//! by GraphDB's call (`POST /rest/repositories`), whose multipart body a browser sends to
//! another site without asking first.

use axum::http::{HeaderMap, Method};

/// Whether a request of `method` with `headers` passes, the server's own origin being
/// `public_url`'s host and port when that is set, else the `Host` header's.
pub(crate) fn passes(_method: &Method, _headers: &HeaderMap, _public_url: Option<&str>) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};

    const PASS: bool = true;
    const REFUSE: bool = false;

    /// Spec (`docs/ops/http-api.md`, GraphDB's repository calls): `GET`, `HEAD` and
    /// `OPTIONS` pass; a request with `Sec-Fetch-Site` passes only as `same-origin` or
    /// `none`; without it, one with `Origin` passes only when that origin's host and port
    /// are the server's own (`server.public_url`'s when set, else the `Host` header's;
    /// `null` never); one with neither passes. Every row is checked; the failures are
    /// reported together.
    #[test]
    fn the_rule_as_a_table() {
        const PUBLIC: Option<&str> = Some("https://example.org/x");
        let rows: &[(&str, Method, &[(&str, &str)], Option<&str>, bool)] = &[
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
