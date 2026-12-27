//! What the server logs at `WARN` and above for an answer that fails: a 500 once, under the
//! id its answer carries; an expected refusal not at all, but for one for memory, which has its
//! cause; an answer that breaks off after its head, and an AI provider's failure, with their cause.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use nrese_store::CancellationToken;
use tower::util::ServiceExt;
use tower_http::request_id::PropagateRequestIdLayer;

use super::result_stream::{Pace, Reader, stream_blocking};
use crate::ai::{AiConfig, AiProviderConfig, AiSuggestionService, GeminiConfig, SuggestionContext};
use crate::error::{ApiError, Verbatim};

/// What this thread logs, on which a test's runtime runs every task.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (log, guard)
    }

    /// The lines since the last call.
    fn lines(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.0.lock().unwrap());
        let text = String::from_utf8(bytes).unwrap();
        text.lines().map(str::to_owned).collect()
    }
}

/// Spec (docs/ops/http-api.md, the 500 row): a server's fault is logged once, with its cause,
/// under the id its answer carries: with `HEAD` too, where an answer stays as written, and for
/// what the framework answers on its own, whose text is cut short; where that text isn't read,
/// the line says so. A line break in a cause starts no line, and a long cause is cut. A refusal
/// that is expected isn't logged.
#[tokio::test]
async fn a_500_is_logged_once_under_its_answers_id() {
    let long = format!("first\nsecond {}", "x".repeat(10_000));
    let app = Router::new()
        .route("/fault", get(|| async { ApiError::internal("disk\nfull") }))
        .route(
            "/long-fault",
            get(|| async { ApiError::internal("y".repeat(100_000)) }),
        )
        .route(
            "/framework",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, long) }),
        )
        .route(
            "/verbatim",
            get(|| async {
                let status = StatusCode::INTERNAL_SERVER_ERROR;
                (status, axum::Extension(Verbatim), "as written").into_response()
            }),
        )
        .route("/busy", get(|| async { ApiError::busy("later") }))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(axum::middleware::map_response(super::problems::problems));
    let (log, _guard) = Log::start();
    for (method, uri, cause) in [
        (Method::GET, "/fault", Some(r"disk\nfull")),
        (Method::HEAD, "/fault", Some(r"disk\nfull")),
        (Method::GET, "/long-fault", Some("yyy")),
        (Method::GET, "/framework", Some(r"first\nsecond xxx")),
        (Method::HEAD, "/framework", Some("no cause told")),
        (Method::GET, "/verbatim", Some("no cause told")),
        (Method::GET, "/busy", None),
    ] {
        let request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("x-request-id", "req-1")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap();
        let lines = log.lines();
        let Some(cause) = cause else {
            assert!(lines.is_empty(), "{method} {uri}: {lines:?}");
            continue;
        };
        assert_eq!(lines.len(), 1, "{method} {uri}: {lines:?}");
        let line = &lines[0];
        assert!(line.contains("ERROR"), "{method} {uri}: {line}");
        assert!(line.contains("\"req-1\""), "{method} {uri}: {line}");
        let detail = format!("detail=\"{cause}");
        assert!(line.contains(&detail), "{method} {uri}: {line}");
        assert!(line.len() < 1_300, "{method} {uri}: {} bytes", line.len());
    }
}

/// How an answer goes on once its head and its first row are out.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    Ends,
    /// The server fails.
    Fails,
    /// A limit of the request's stops it.
    Limited,
    /// The client reads no further until the producer has given up, then reads what is left.
    Stalls,
    /// The client leaves; the producer fails after it.
    Leaves,
}

/// Spec: an answer that the server's fault breaks off after its head went out is logged once,
/// with the cause, cut if long: its client sees a cut connection alone, and no status can tell
/// it any more.
/// One that ends, one that a limit stops, and one whose client stops reading or leaves log
/// nothing.
#[tokio::test]
async fn an_answer_a_fault_breaks_off_is_logged_with_its_cause() {
    let (log, _guard) = Log::start();
    for then in [
        Then::Ends,
        Then::Fails,
        Then::Limited,
        Then::Stalls,
        Then::Leaves,
    ] {
        let (ended, end) = std::sync::mpsc::channel();
        let (leave, left) = std::sync::mpsc::channel::<()>();
        let response = stream_blocking(
            Pace::Stall {
                first: tokio::time::Instant::now() + Duration::from_secs(120),
                stall: Duration::from_millis(match then {
                    Then::Stalls => 50,
                    _ => 120_000,
                }),
            },
            CancellationToken::new(),
            nrese_exec::Envelope::unlimited,
            Reader::Every,
            "text/plain",
            "timeout",
            move |writer| {
                // Dropped with this closure, once the producer has its result.
                let _ended = ended;
                let mut write = |bytes: &[u8]| {
                    std::io::Write::write_all(writer, bytes)
                        .and_then(|()| std::io::Write::flush(writer))
                        .map_err(|error| ApiError::internal(error.to_string()))
                };
                write(b"a row")?;
                match then {
                    Then::Ends => Ok(()),
                    Then::Fails => Err(ApiError::internal(format!(
                        "a page is gone: {}",
                        "y".repeat(100_000)
                    ))),
                    Then::Limited => Err(ApiError::timeout("too slow")),
                    // More than the channel holds.
                    Then::Stalls => (0..64).try_for_each(|_| write(&[b'x'; 1 << 16])),
                    Then::Leaves => {
                        let _ = left.recv_timeout(Duration::from_secs(120));
                        Err(ApiError::internal("a page is gone"))
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{then:?}");
        // Never sent to: it ends when the producer has.
        let wait: fn(std::sync::mpsc::Receiver<()>) = |end| {
            let _ = end.recv_timeout(Duration::from_secs(120));
        };
        if then == Then::Leaves {
            drop(response);
            leave.send(()).unwrap();
            tokio::task::spawn_blocking(move || wait(end))
                .await
                .unwrap();
        } else {
            if then == Then::Stalls {
                tokio::task::spawn_blocking(move || wait(end))
                    .await
                    .unwrap();
            }
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
            assert_eq!(body.is_err(), then != Then::Ends, "{then:?}");
        }
        let lines = log.lines();
        assert_eq!(
            lines.len(),
            usize::from(then == Then::Fails),
            "{then:?}: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| line.contains("ERROR")
                && line.contains("a page is gone")
                && line.len() < 1_300),
            "{then:?}: {} bytes",
            lines.concat().len()
        );
    }
}

/// Spec: an AI provider's failure is logged once, by its kind. The provider's address, the key
/// sent to it and what it answered stay out of the log.
#[tokio::test]
async fn an_ai_providers_failure_is_logged_by_its_kind_alone() {
    let listener = || async { tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap() };
    let refusing = listener().await;
    let refusing_at = refusing.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().fallback(|| async { (StatusCode::BAD_GATEWAY, "answer-body") });
        axum::serve(refusing, app).await.unwrap();
    });
    // Its connections are accepted by the system and never answered.
    let silent = listener().await;
    let silent_at = silent.local_addr().unwrap();
    let closed = listener().await;
    let closed_at = closed.local_addr().unwrap();
    drop(closed);
    let (log, _guard) = Log::start();
    for (at, timeout, kind) in [
        (refusing_at, 60_000, "answered 502"),
        (silent_at, 200, "timed out"),
        (closed_at, 60_000, "unreachable"),
    ] {
        let service = AiSuggestionService::new(AiConfig {
            enabled: true,
            provider: AiProviderConfig::Gemini(GeminiConfig {
                api_key: "secret-key".to_owned(),
                api_base: format!("http://{at}"),
            }),
            request_timeout: Duration::from_millis(timeout),
            ..AiConfig::default()
        })
        .unwrap();
        let outcome = service
            .suggest(SuggestionContext {
                locale: "en".to_owned(),
                prompt: "classes".to_owned(),
                current_query: None,
                quad_count: 0,
                named_graph_count: 0,
                reasoning_mode: "disabled",
                reasoning_profile: "none",
                reasoning_read_model: "asserted",
            })
            .await;
        assert!(
            matches!(outcome, Err(ApiError::ServiceUnavailable(_))),
            "{kind}"
        );
        let lines = log.lines();
        assert_eq!(lines.len(), 1, "{kind}: {lines:?}");
        let line = &lines[0];
        assert!(line.contains("WARN") && line.contains(kind), "{line}");
        for hidden in ["secret-key", "answer-body", &at.to_string()] {
            assert!(!line.contains(hidden), "{kind}: {line}");
        }
    }
}
