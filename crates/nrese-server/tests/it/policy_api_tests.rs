use std::collections::BTreeSet;
use std::net::SocketAddr;

use axum::Json;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::post;
use axum::{Router, extract::Form};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use tower::util::ServiceExt;

use nrese_server::auth::{
    AuthConfig, JwtBearerConfig, MtlsConfig, OidcIntrospectionConfig, StaticBearerConfig,
};
use nrese_server::policy::{PolicyConfig, RateLimitConfig, RequestLimits, SparqlParseErrorProfile};

use crate::support::test_app_with_policy;

#[tokio::test]
async fn operator_diagnostics_requires_auth_when_static_bearer_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(static_policy())?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/runtime")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn query_endpoint_requires_auth_when_static_bearer_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(static_policy())?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn metrics_endpoint_can_be_disabled_by_policy() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(PolicyConfig {
        expose_metrics: false,
        ..PolicyConfig::default()
    })?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn query_endpoint_rejects_payloads_above_policy_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(PolicyConfig {
        limits: RequestLimits {
            max_query_bytes: 8,
            ..RequestLimits::default()
        },
        ..PolicyConfig::default()
    })?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query")
                .method(Method::POST)
                .header("content-type", "application/sparql-query")
                .body(Body::from("SELECT * WHERE { ?s ?p ?o }"))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}

#[tokio::test]
async fn update_endpoint_rejects_payloads_above_policy_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(PolicyConfig {
        limits: RequestLimits {
            max_update_bytes: 8,
            ..RequestLimits::default()
        },
        ..PolicyConfig::default()
    })?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("content-type", "application/sparql-update")
                .body(Body::from(
                    "INSERT DATA { <http://example.com/s> <http://example.com/p> <http://example.com/o> }",
                ))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/problem+json")
    );
    Ok(())
}

#[tokio::test]
async fn graph_store_put_rejects_payloads_above_policy_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(PolicyConfig {
        limits: RequestLimits {
            max_rdf_upload_bytes: 8,
            ..RequestLimits::default()
        },
        ..PolicyConfig::default()
    })?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/data?default")
                .method(Method::PUT)
                .header("content-type", "text/turtle")
                .body(Body::from(
                    "@prefix ex: <http://example.com/> . ex:s ex:p ex:o .",
                ))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/problem+json")
    );
    Ok(())
}

#[tokio::test]
async fn query_endpoint_enforces_rate_limit_policy() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(PolicyConfig {
        rate_limits: RateLimitConfig {
            read_requests_per_window: 1,
            ..RateLimitConfig::default()
        },
        ..PolicyConfig::default()
    })?;

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(first.status(), StatusCode::OK);

    let second = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        second
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/problem+json")
    );

    Ok(())
}

// Spec: an exhausted read bucket cannot block admin
// health/summary, whose details cost one admin request; /info still costs a read.
#[tokio::test]
async fn readiness_diagnostics_use_only_their_own_rate_bucket()
-> Result<(), Box<dyn std::error::Error>> {
    for uri in ["/api/v1/health", "/api/v1/repositories/nrese/summary"] {
        let mut policy = static_policy();
        policy.rate_limits = RateLimitConfig {
            read_requests_per_window: 1,
            admin_requests_per_window: 1,
            ..RateLimitConfig::default()
        };
        let app = test_app_with_policy(policy)?;
        let get = |uri: &str, token: &str| {
            Request::builder()
                .uri(uri)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
        };
        let query = "/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D";
        let response = app.clone().oneshot(get(query, "reader")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let response = app.clone().oneshot(get(uri, "admin")?).await?;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let json: serde_json::Value =
            serde_json::from_str(&crate::support::body_text(response).await?)?;
        assert_eq!(json["quad_count"], 0, "{uri}: {json}");
        assert_eq!(json["named_graph_count"], 0, "{uri}: {json}");
        let response = app.clone().oneshot(get(uri, "admin")?).await?;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{uri}");
        let response = app.oneshot(get("/dataset/info", "reader")?).await?;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    Ok(())
}

#[tokio::test]
async fn invalid_sparql_query_can_return_plain_text_for_fuseki_compat()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(PolicyConfig {
        sparql_parse_error_profile: SparqlParseErrorProfile::PlainText,
        ..PolicyConfig::default()
    })?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query")
                .method(Method::POST)
                .header("content-type", "application/sparql-query")
                .body(Body::from("SELECT WHERE {"))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/plain")
    );
    Ok(())
}

#[tokio::test]
async fn bearer_jwt_allows_read_role_on_query_endpoint() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(jwt_policy())?;
    let token = test_jwt(&["nrese.read"]);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn bearer_jwt_rejects_read_role_on_write_endpoint() -> Result<(), Box<dyn std::error::Error>>
{
    let app = test_app_with_policy(jwt_policy())?;
    let token = test_jwt(&["nrese.read"]);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/sparql-update")
                .body(Body::from(
                    "INSERT DATA { <http://example.com/s> <http://example.com/p> <http://example.com/o> }",
                ))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn bearer_jwt_allows_admin_role_on_admin_endpoint() -> Result<(), Box<dyn std::error::Error>>
{
    let app = test_app_with_policy(jwt_policy())?;
    let token = test_jwt(&["nrese.admin"]);

    let response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/runtime")
                .method(Method::GET)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn bearer_jwt_rejects_invalid_signature() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(jwt_policy())?;
    let token = encode(
        &Header::default(),
        &TestClaims::new(vec!["nrese.read".to_owned()]),
        &EncodingKey::from_secret(b"wrong-secret"),
    )?;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn mtls_allows_read_subject_on_query_endpoint() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(mtls_policy())?;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .header("x-client-cert-subject", "CN=reader-1,O=Test")
                .extension(from_proxy())
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn mtls_rejects_missing_subject_header() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(mtls_policy())?;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn mtls_rejects_unknown_subject() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(mtls_policy())?;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .header("x-client-cert-subject", "CN=unknown,O=Test")
                .extension(from_proxy())
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn oidc_introspection_allows_read_role_on_query_endpoint()
-> Result<(), Box<dyn std::error::Error>> {
    let server = MockIntrospectionServer::spawn(IntrospectionReply {
        active: true,
        scope: Some("nrese.read".to_owned()),
        scp: None,
        role: None,
        roles: None,
    })
    .await?;
    let app = test_app_with_policy(oidc_policy(server.url())?)?;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D")
                .method(Method::GET)
                .header("authorization", "Bearer oidc-read-token")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn oidc_introspection_rejects_inactive_token() -> Result<(), Box<dyn std::error::Error>> {
    let server = MockIntrospectionServer::spawn(IntrospectionReply {
        active: false,
        scope: Some("nrese.admin".to_owned()),
        scp: None,
        role: None,
        roles: None,
    })
    .await?;
    let app = test_app_with_policy(oidc_policy(server.url())?)?;

    let response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/runtime")
                .method(Method::GET)
                .header("authorization", "Bearer oidc-admin-token")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[derive(Serialize)]
struct TestClaims {
    exp: usize,
    iss: &'static str,
    aud: &'static str,
    roles: Vec<String>,
}

impl TestClaims {
    fn new(roles: Vec<String>) -> Self {
        Self {
            exp: 4_102_444_800,
            iss: "nrese-tests",
            aud: "nrese-api",
            roles,
        }
    }
}

fn test_jwt(roles: &[&str]) -> String {
    encode(
        &Header::default(),
        &TestClaims::new(roles.iter().map(|role| (*role).to_owned()).collect()),
        &EncodingKey::from_secret(b"test-secret"),
    )
    .expect("jwt")
}

fn static_policy() -> PolicyConfig {
    PolicyConfig {
        auth: AuthConfig::BearerStatic(StaticBearerConfig {
            read_token: Some("reader".to_owned()),
            admin_token: "admin".to_owned(),
        }),
        ..PolicyConfig::default()
    }
}

fn jwt_policy() -> PolicyConfig {
    PolicyConfig {
        auth: AuthConfig::BearerJwt(JwtBearerConfig {
            shared_secret: "test-secret".to_owned(),
            issuer: Some("nrese-tests".to_owned()),
            audience: Some("nrese-api".to_owned()),
            read_role: "nrese.read".to_owned(),
            admin_role: "nrese.admin".to_owned(),
            leeway_seconds: 0,
        }),
        ..PolicyConfig::default()
    }
}

fn mtls_policy() -> PolicyConfig {
    PolicyConfig {
        auth: AuthConfig::Mtls(MtlsConfig {
            subject_header: "x-client-cert-subject".to_owned(),
            read_subjects: BTreeSet::from(["CN=reader-1,O=Test".to_owned()]),
            admin_subjects: BTreeSet::from(["CN=admin-1,O=Test".to_owned()]),
            trusted_proxies: nrese_server::auth::peers::AddressRange::loopback(),
        }),
        ..PolicyConfig::default()
    }
}

fn oidc_policy(url: String) -> Result<PolicyConfig, Box<dyn std::error::Error>> {
    Ok(PolicyConfig {
        auth: AuthConfig::OidcIntrospection(OidcIntrospectionConfig::new(
            url.parse()?,
            None,
            None,
            "nrese.read".to_owned(),
            "nrese.admin".to_owned(),
            5_000,
        )?),
        ..PolicyConfig::default()
    })
}

#[derive(Debug, Clone, Serialize)]
struct IntrospectionReply {
    active: bool,
    scope: Option<String>,
    scp: Option<Vec<String>>,
    role: Option<String>,
    roles: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct IntrospectionForm {
    token: String,
    token_type_hint: Option<String>,
}

struct MockIntrospectionServer {
    address: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl MockIntrospectionServer {
    async fn spawn(reply: IntrospectionReply) -> Result<Self, Box<dyn std::error::Error>> {
        let app = Router::new().route(
            "/introspect",
            post(move |Form(form): Form<IntrospectionForm>| {
                let reply = reply.clone();
                async move {
                    assert!(!form.token.is_empty());
                    assert_eq!(form.token_type_hint.as_deref(), Some("access_token"));
                    Json(reply)
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock oidc server");
        });

        Ok(Self { address, task })
    }

    fn url(&self) -> String {
        format!("http://{}/introspect", self.address)
    }
}

impl Drop for MockIntrospectionServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A request as the TLS-terminating proxy on this host passes it on.
fn from_proxy() -> axum::extract::ConnectInfo<std::net::SocketAddr> {
    axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 50_000)))
}

/// The subject header counts only from the trusted proxies: from any other peer (or an
/// unknown one) it is dropped, so a client that reaches the port directly can't claim a
/// subject.
#[tokio::test]
async fn mtls_ignores_the_subject_header_from_untrusted_peers()
-> Result<(), Box<dyn std::error::Error>> {
    let ask = |peer: Option<[u8; 4]>| {
        let mut request = Request::builder()
            .uri("/ops/api/diagnostics/runtime")
            .method(Method::GET)
            .header("x-client-cert-subject", "CN=admin-1,O=Test");
        if let Some(peer) = peer {
            request = request.extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                peer, 50_000,
            ))));
        }
        request.body(Body::empty())
    };
    let app = test_app_with_policy(mtls_policy())?;
    let direct = app.clone().oneshot(ask(Some([10, 1, 2, 3]))?).await?;
    assert_eq!(direct.status(), StatusCode::UNAUTHORIZED);
    let unknown = app.clone().oneshot(ask(None)?).await?;
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
    let proxied = app.oneshot(ask(Some([127, 0, 0, 1]))?).await?;
    assert_eq!(proxied.status(), StatusCode::OK);
    // A proxy elsewhere, once its range is trusted.
    let mut policy = mtls_policy();
    if let AuthConfig::Mtls(config) = &mut policy.auth {
        config.trusted_proxies = vec!["10.0.0.0/8".parse()?];
    }
    let app = test_app_with_policy(policy)?;
    let proxied = app.clone().oneshot(ask(Some([10, 1, 2, 3]))?).await?;
    assert_eq!(proxied.status(), StatusCode::OK);
    let local = app.oneshot(ask(Some([127, 0, 0, 1]))?).await?;
    assert_eq!(
        local.status(),
        StatusCode::UNAUTHORIZED,
        "loopback isn't trusted then"
    );
    Ok(())
}

/// A request is authenticated before anything reads its body: without credentials an
/// oversized upload is refused as unauthenticated, not buffered first; and an unknown
/// repository doesn't answer anyone who isn't authenticated.
#[tokio::test]
async fn requests_are_authenticated_before_their_bodies_are_read() {
    let policy = PolicyConfig {
        limits: RequestLimits {
            max_query_bytes: 1024,
            max_update_bytes: 1024,
            max_rdf_upload_bytes: 1024,
            ..RequestLimits::default()
        },
        ..static_policy()
    };
    let app = test_app_with_policy(policy).expect("app");
    let oversized = "x".repeat(512 * 1024);
    let send = |token: Option<&'static str>, method: Method, uri: &'static str, body: String| {
        let app = app.clone();
        async move {
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/sparql-update");
            if let Some(token) = token {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            app.oneshot(request.body(Body::from(body)).expect("request"))
                .await
                .expect("response")
                .status()
        }
    };
    assert_eq!(
        send(None, Method::POST, "/dataset/update", oversized.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(Some("admin"), Method::POST, "/dataset/update", oversized).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        send(
            None,
            Method::GET,
            "/repositories/nowhere/size",
            String::new()
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            Some("reader"),
            Method::GET,
            "/repositories/nowhere/size",
            String::new()
        )
        .await,
        StatusCode::NOT_FOUND
    );
    // The public routes answer anyone.
    assert_eq!(
        send(None, Method::GET, "/healthz", String::new()).await,
        StatusCode::OK
    );
}

/// Whether no shared cache may store `response` (RFC 9111 §3, §5.2.2.3, §5.2.2.7): its
/// `Cache-Control` says `no-store`, or `private` for all of it.
fn kept_from_shared_caches(response: &axum::response::Response) -> bool {
    response
        .headers()
        .get_all(axum::http::header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|directive| directive.trim().to_ascii_lowercase())
        .any(|directive| directive == "no-store" || directive == "private")
}

/// In the `mtls` mode a TLS-terminating proxy stands in front of the server by design, and
/// one that also caches may store a GET answer by heuristic freshness (RFC 9111 §4.2.2) and
/// hand it to a requester with other access. An answer that depends on who asks says that
/// no shared cache may store it: the reads of a requester known by its certificate subject,
/// and the refusal of a requester who names none.
#[tokio::test]
async fn mtls_answers_that_depend_on_the_requester_are_kept_from_shared_caches()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_policy(mtls_policy())?;
    let ask = "/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D";
    let mut wrong = Vec::new();
    for path in [
        ask,
        "/dataset/data?default",
        "/repositories/nrese/statements",
        "/repositories/nrese/size",
        "/repositories/nrese/contexts",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .method(Method::GET)
                    .header("x-client-cert-subject", "CN=reader-1,O=Test")
                    .extension(from_proxy())
                    .body(Body::empty())?,
            )
            .await?;
        if response.status() != StatusCode::OK || !kept_from_shared_caches(&response) {
            wrong.push(format!(
                "reader-1 {path}: {} {:?}",
                response.status(),
                response.headers().get(axum::http::header::CACHE_CONTROL)
            ));
        }
    }
    let anonymous = app
        .oneshot(
            Request::builder()
                .uri(ask)
                .method(Method::GET)
                .extension(from_proxy())
                .body(Body::empty())?,
        )
        .await?;
    if anonymous.status() != StatusCode::UNAUTHORIZED || !kept_from_shared_caches(&anonymous) {
        wrong.push(format!(
            "anonymous {ask}: {} {:?}",
            anonymous.status(),
            anonymous.headers().get(axum::http::header::CACHE_CONTROL)
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Without authentication every requester is the same anonymous one, with every right: its
/// answers stay shareable, as an open endpoint's cache may keep them, and a stored one shows
/// nobody more than they could ask for themselves. A requester who names itself (a local
/// login) is told what its own access allows, and that answer is private to it.
#[tokio::test]
async fn without_authentication_only_answers_to_a_named_requester_are_private()
-> Result<(), Box<dyn std::error::Error>> {
    use base64::Engine;
    let app = test_app_with_policy(PolicyConfig::default())?;
    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/access/users/dana")
                .method(Method::PUT)
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"password":"a long enough secret","reason":"a local user"}"#,
                ))?,
        )
        .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let dana = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("dana:a long enough secret")
    );
    let ask = "/dataset/query?query=ASK%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D";
    let mut wrong = Vec::new();
    for (path, user) in [
        (ask, Some(&dana)),
        ("/api/v1/access/me", Some(&dana)),
        (ask, None),
        ("/dataset/data?default", None),
    ] {
        let mut request = Request::builder().uri(path).method(Method::GET);
        if let Some(user) = user {
            request = request.header("authorization", user.as_str());
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        let directive = response.headers().get(axum::http::header::CACHE_CONTROL);
        let held = match user {
            Some(_) => kept_from_shared_caches(&response),
            None => directive.is_none(),
        };
        if response.status() != StatusCode::OK || !held {
            wrong.push(format!(
                "{} {path}: {} {directive:?}",
                if user.is_some() { "dana" } else { "anonymous" },
                response.status()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}
