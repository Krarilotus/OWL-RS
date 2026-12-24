//! The engine API's description (OpenAPI 3.1), generated from the handlers' annotations and
//! the types they take and return, served at `GET /api/v1/openapi.json`: clients and the
//! frontend generate their code from it, so they can't drift from the server. Tests check
//! that every `/api/v1` route is described, and that each answer they get is listed, with
//! its status and media type.
//!
//! The engine API's own operations are annotated where they are handled; the standard
//! protocols' operations (SPARQL, the Graph Store Protocol, SHACL validation, ...), whose
//! handlers also serve `/dataset/…`, are described by the functions below.

use axum::Json;
use axum::response::{IntoResponse, Response};
use utoipa::OpenApi;
use utoipa::openapi::path::Operation;
use utoipa::openapi::request_body::RequestBodyBuilder;
use utoipa::openapi::{Content, Header, Ref, RefOr, Required, ResponseBuilder};

use super::media::{GRAPHS, Offers, SOLUTIONS};

/// An error, as every endpoint reports one (RFC 9457 problem details,
/// `application/problem+json`).
#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
pub(crate) struct Problem {
    /// The problem's kind, a URI (`https://nrese.dev/problems/…`).
    r#type: String,
    title: String,
    status: u16,
    detail: String,
    /// For a rejected commit (type `reasoner-reject`, `rule-reject`, `undecided-reject`,
    /// `shacl-reject` or `commit-reject`): the rule or constraint and any statements shown. For
    /// `shacl-reject`, the first listed result's component and focus node, with an empty evidence list.
    reasoner_reject: Option<serde_json::Value>,
    /// The request's id, as in the `x-request-id` header; a 500 is in the server's log under it.
    request_id: Option<String>,
    /// For `shacl-reject`, the refusing `results` in the validation report's JSON form, with
    /// sorted messages, the validation `failures`, and the counts `results_omitted` and
    /// `failures_omitted` for items left out by the count or memory limit.
    shacl: Option<serde_json::Value>,
    /// For `undecided-reject`: the gate, the causes, and the profile that would decide.
    undecided: Option<serde_json::Value>,
    /// For a commit refused on its consistency: the `verdict` and its `causes`.
    consistency: Option<serde_json::Value>,
    /// For `rule-reject`: the rule's explanation, in the form of `reasoner_reject`.
    rule_reject: Option<serde_json::Value>,
    /// Of an import that failed: what its load published, if anything.
    load_effect: Option<serde_json::Value>,
    /// Of a rebuild or a change of settings or rules that failed after it published: what.
    write_effect: Option<serde_json::Value>,
    /// For `incomplete-answer`: what `complete` would refer to (`owl2-dl`, …).
    regime: Option<String>,
    /// For `incomplete-answer`: why, each with its `source` and `text`.
    reasons: Option<Vec<serde_json::Value>>,
    /// For `incomplete-answer`: the counts `lower`, `upper` and `unresolved`, where known.
    bounds: Option<serde_json::Value>,
    /// For `incomplete-answer`: the first candidates neither proved nor refuted.
    unresolved: Option<Vec<String>>,
}

/// Whether `content`'s schema is the shared one named `schema`.
fn refers(content: &RefOr<Content>, schema: &str) -> bool {
    matches!(content, RefOr::T(content)
        if matches!(&content.schema, Some(RefOr::Ref(to))
            if to.ref_location.strip_prefix("#/components/schemas/") == Some(schema)))
}

/// Describes every response whose body is a [`Problem`] with the media type the server
/// sends it as, `application/problem+json`, instead of utoipa's default `application/json`.
struct ProblemMedia;

impl utoipa::Modify for ProblemMedia {
    fn modify(&self, doc: &mut utoipa::openapi::OpenApi) {
        for operation in operations(doc) {
            for response in operation.responses.responses.values_mut() {
                let RefOr::T(response) = response else {
                    continue;
                };
                response.content = std::mem::take(&mut response.content)
                    .into_iter()
                    .map(|(media, content)| match media == "application/json" {
                        true if refers(&content, "Problem") => {
                            (crate::error::PROBLEM_JSON.to_owned(), content)
                        }
                        _ => (media, content),
                    })
                    .collect();
            }
        }
    }
}

/// Every operation of `doc`.
fn operations(doc: &mut utoipa::openapi::OpenApi) -> impl Iterator<Item = &mut Operation> {
    doc.paths.paths.values_mut().flat_map(|item| {
        let methods = [&mut item.get, &mut item.head, &mut item.put, &mut item.post];
        let methods = methods.into_iter();
        methods.chain([&mut item.patch, &mut item.delete]).flatten()
    })
}

/// The answers that don't depend on what an operation does, and [`gives`] which have them.
const SHARED: [(&str, &str, &str); 10] = [
    ("401", "NotAuthenticated", "No valid credentials"),
    ("403", "NotAllowed", "The requester may not do this"),
    ("404", "NotFound", "No such repository or surface"),
    ("408", "Timeout", "Timed out; nothing committed"),
    ("413", "TooLarge", "Past a size or memory budget"),
    ("429", "TooManyRequests", "Rate limited"),
    ("500", "ServerFault", "The server's fault; see `detail`"),
    ("502", "ServiceFailed", "A `SERVICE` endpoint failed"),
    ("503", "Unavailable", "Not ready, or full; try again"),
    ("504", "ServiceLate", "A `SERVICE` endpoint was late"),
];

/// Whether `operation` can answer `status`, one of [`SHARED`], whatever it does.
///
/// Any can meet a fault. An operation open to anyone says so (`security(())`) and lists its
/// own answers besides. Any other passes the login (`super::authentication`), then the access
/// check and the rate limit (`AppState::authorize`), and can meet a full server. The parameter
/// `id` names a repository, which may not exist. A body may come too slowly
/// (`super::authentication`), or be too large (`policy.limits`, `crate::app`). What runs a
/// query, which a format or an incomplete answer can refuse, or an update can call a `SERVICE`.
fn gives(operation: &Operation, status: &str) -> bool {
    let login = operation.security.is_none();
    let body = operation.request_body.is_some();
    let mut parameters = operation.parameters.iter().flatten();
    match status {
        "404" => parameters.any(|p| matches!(p, RefOr::T(p) if p.name == "id")),
        "408" => login && body,
        "413" => body,
        "500" => true,
        "502" | "504" => {
            let answers = &operation.responses.responses;
            let query = answers.contains_key("406") && answers.contains_key("422");
            let name = operation.operation_id.as_deref();
            query || matches!(name, Some("update" | "session_commit"))
        }
        _ => login,
    }
}

/// The headers that answers carry, which the annotations name.
const HEADERS: [(&str, &str); 19] = [
    ("Deprecation", "Since when (RFC 9745)"),
    ("Link", "The route to use instead"),
    ("Location", "The path of what was made"),
    ("NRESE-Completeness", "Whether answers may be missing"),
    ("NRESE-SHACL", "What the SHACL gate didn't check"),
    ("Retry-After", "Seconds, where it may then succeed"),
    ("Trailer", "Names the trailer with the SHA-256"),
    ("WWW-Authenticate", "The credentials taken"),
    ("x-nrese-backup-format", "`n-quads`"),
    ("x-nrese-image-manifest", "The image's manifest, as JSON"),
    ("x-nrese-last-revision", "The last record's revision"),
    ("x-nrese-latest-inferred", "Its inferred statements"),
    ("x-nrese-latest-quads", "The latest revision's statements"),
    ("x-nrese-latest-revision", "The primary's latest revision"),
    ("x-nrese-latest-terms", "Its dictionary's terms"),
    ("x-nrese-quad-count", "The statements in the backup"),
    ("x-nrese-records", "How many records follow"),
    ("x-nrese-source-revision", "The backup's revision"),
    ("Upgrade", "`HTTP/1.1`"),
];

/// The reference to one of [`HEADERS`].
fn header(name: &str) -> RefOr<Header> {
    RefOr::Ref(Ref::new(format!("#/components/headers/{name}")))
}

/// Describes once, as components, what many operations have, and refers to it: the answers of
/// [`SHARED`], where the operation has no text of its own for the status; the [`HEADERS`]; and
/// the media types of an [`RdfDocument`].
struct Shared;

impl utoipa::Modify for Shared {
    fn modify(&self, doc: &mut utoipa::openapi::OpenApi) {
        let components = doc.components.get_or_insert_default();
        for (name, description) in HEADERS {
            let mut header = Header::default();
            header.description = Some(description.to_owned());
            components.headers.insert(name.to_owned(), header.into());
        }
        for (status, name, description) in SHARED {
            let problem = Content::new(Some(Ref::from_schema_name("Problem")));
            let response = ResponseBuilder::new().description(description);
            let mut response = response
                .content(crate::error::PROBLEM_JSON, problem)
                .build();
            for (of, carried) in [("401", "WWW-Authenticate"), ("503", "Retry-After")] {
                if status == of {
                    response.headers.insert(carried.to_owned(), header(carried));
                }
            }
            let responses = &mut components.responses;
            responses.insert(name.to_owned(), response.into());
        }
        let document = || Content::new(Some(Ref::from_schema_name("RdfDocument")));
        let payload = names(GRAPHS).filter(|media| *media != "text/plain");
        let payload = payload.fold(RequestBodyBuilder::new(), |body, media| {
            body.content(media, document())
        });
        let payload = payload.required(Some(Required::True)).build();
        let bodies = &mut components.request_bodies;
        bodies.insert("RdfDocument".to_owned(), payload.into());

        for operation in operations(doc) {
            if let Some(RefOr::T(body)) = &operation.request_body
                && body.content.values().any(|c| refers(c, "RdfDocument"))
            {
                let mut to = Ref::new("#/components/requestBodies/RdfDocument");
                to.description = body.description.clone().unwrap_or_default();
                operation.request_body = Some(RefOr::Ref(to));
            }
            for (status, name, _) in SHARED {
                if gives(operation, status) {
                    let own = operation.responses.responses.entry(status.to_owned());
                    own.or_insert_with(|| Ref::from_response_name(name).into());
                }
            }
            for response in operation.responses.responses.values_mut() {
                let RefOr::T(response) = response else {
                    continue;
                };
                for (name, named) in &mut response.headers {
                    *named = header(name);
                }
            }
        }
    }
}

/// An RDF document in the format its `Content-Type` names: a graph format of [`GRAPHS`], but
/// not `text/plain`, which says nothing about RDF.
#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
pub(super) struct RdfDocument(String);

fn names<T>(offers: Offers<T>) -> impl Iterator<Item = &'static str> {
    offers.iter().map(|(media, _)| *media)
}

/// A 200 in each of `media`, the types its handler sends: read from the table the handler
/// chooses by, so a format added there is described.
fn sent(description: &str, media: impl Iterator<Item = &'static str>) -> utoipa::openapi::Response {
    let response = ResponseBuilder::new().description(description);
    let any = || Content::new(None::<Ref>);
    let response = media.fold(response, |response, media| response.content(media, any()));
    response.build()
}

/// A graph, under the name of its format that `Accept` gives.
pub(super) struct Graph;

impl utoipa::ToResponse<'static> for Graph {
    fn response() -> (&'static str, RefOr<utoipa::openapi::Response>) {
        let description = "The graph, in the format `Accept` asks for (N-Triples by default)";
        ("Graph", sent(description, names(GRAPHS)).into())
    }
}

/// What a query answers: solutions, a graph, or with `explain` JSON.
struct QueryResults;

impl utoipa::ToResponse<'static> for QueryResults {
    fn response() -> (&'static str, RefOr<utoipa::openapi::Response>) {
        let solutions = SOLUTIONS.iter().map(|(_, format)| format.media_type());
        let media = solutions.chain(["application/json"]).chain(names(GRAPHS));
        let mut results = sent(
            "`SELECT` and `ASK`: SPARQL results (JSON by default; no CSV or TSV for `ASK`). \
             `CONSTRUCT` and `DESCRIBE`: RDF (N-Triples by default). With `explain`: JSON. Without \
             a query, where it is optional: the service description (Turtle)",
            media,
        );
        let status = "NRESE-Completeness";
        results.headers.insert(status.to_owned(), header(status));
        ("QueryResults", results.into())
    }
}

/// The refusal of a query whose exact answers can't be proven complete.
pub(super) struct IncompleteAnswer;

impl utoipa::ToResponse<'static> for IncompleteAnswer {
    fn response() -> (&'static str, RefOr<utoipa::openapi::Response>) {
        let description = "Exact answers asked for, by `dl-answers=exact` or the server's \
            `dl.answers`, that can't be proven complete";
        let problem = Content::new(Some(Ref::from_schema_name("Problem")));
        let status = "NRESE-Completeness";
        let mut refusal = ResponseBuilder::new().description(description);
        refusal = refusal.content(crate::error::PROBLEM_JSON, problem);
        let mut refusal = refusal.build();
        refusal.headers.insert(status.to_owned(), header(status));
        ("IncompleteAnswer", refusal.into())
    }
}

/// A SHACL validation report.
struct ValidationReport;

impl utoipa::ToResponse<'static> for ValidationReport {
    fn response() -> (&'static str, RefOr<utoipa::openapi::Response>) {
        let description = "The validation report, whether the data conforms or not: RDF (Turtle \
            by default), or JSON with `conforms`, `revision`, `shapes`, `results` and `failures`";
        let report = sent(description, super::shacl::report_media());
        ("ValidationReport", report.into())
    }
}

/// A query sent as a form (`application/x-www-form-urlencoded`): every parameter in the
/// body, none in the URL.
#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
struct QueryForm {
    /// The query, once.
    query: String,
    #[schema(rename = "default-graph-uri")]
    default_graph_uri: Option<Vec<String>>,
    #[schema(rename = "named-graph-uri")]
    named_graph_uri: Option<Vec<String>>,
    infer: Option<bool>,
    /// See the query parameter `inference-scope`.
    #[schema(rename = "inference-scope")]
    inference_scope: Option<String>,
    explain: Option<String>,
    #[schema(rename = "dl-answers")]
    dl_answers: Option<String>,
}

/// An update sent as a form: every parameter in the body, none in the URL.
#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
pub(super) struct UpdateForm {
    /// The update, once.
    update: String,
    #[schema(rename = "using-graph-uri")]
    using_graph_uri: Option<Vec<String>>,
    #[schema(rename = "using-named-graph-uri")]
    using_named_graph_uri: Option<Vec<String>>,
}

/// A form sent to the combined endpoint: a query's or an update's; one with both `query` and
/// `update`, or neither, is a 400.
#[derive(utoipa::ToSchema)]
#[expect(dead_code)]
#[serde(untagged)]
enum SparqlForm {
    Query(QueryForm),
    Update(UpdateForm),
}

const ID: &str = "The repository's id (`nrese` is the default one)";

macro_rules! protocol {
    ($name:ident, $($spec:tt)*) => {
        #[utoipa::path($($spec)*)]
        #[expect(dead_code)]
        fn $name() {}
    };
}

/// A route kept for clients of an earlier release: described as deprecated (its answers
/// carry `Deprecation` and a `Link` to its successor).
macro_rules! deprecated {
    ($name:ident, $($spec:tt)*) => {
        #[utoipa::path($($spec)*)]
        #[deprecated]
        #[expect(dead_code)]
        fn $name() {}
    };
}

pub(crate) const OPERATOR_OFF: &str = "The operator surface is off in this deployment";
protocol!(
    capabilities,
    get,
    path = "/api/v1/capabilities",
    tag = "server",
    responses(
        (
            status = 200,
            description = "What the server offers: protocols, reasoning modes, features",
            body = serde_json::Value
        ),
        (status = 404, description = OPERATOR_OFF, body = Problem)
    )
);
const HEALTH: &str = "Readiness (`status`, `ready`), the default repository's revision and \
    counts, how the server runs, and `degraded`: what doesn't work";
protocol!(
    health,
    get,
    path = "/api/v1/health",
    tag = "server",
    responses(
        (status = 200, description = HEALTH, body = serde_json::Value),
        (status = 404, description = OPERATOR_OFF, body = Problem),
        (
            status = 503,
            description = "Not ready: the same document, its `status` saying why; or a problem document, too many logins at once",
            content(
                (serde_json::Value = "application/json"),
                (Problem = "application/problem+json")
            ),
            headers(("Retry-After"))
        )
    )
);
protocol!(
    diagnostics,
    get,
    path = "/api/v1/diagnostics",
    tag = "server",
    responses(
        (
            status = 200,
            description = "How the server runs: version, deployment posture, readiness, revision, quad and graph counts, store mode, durability, reasoning mode, profile and read model, and which surfaces are enabled",
            body = serde_json::Value
        ),
        (status = 404, description = OPERATOR_OFF, body = Problem)
    )
);
protocol!(
    ai_status,
    get,
    path = "/api/v1/ai/status",
    tag = "server",
    responses((
        status = 200,
        description = "Whether AI query suggestions are on, and their provider",
        body = serde_json::Value
    ))
);
protocol!(
    ai_query_suggestions,
    post,
    path = "/api/v1/ai/query-suggestions",
    tag = "server",
    request_body(
        content = serde_json::Value,
        description =
            "`prompt`: what the user asks for, in words; optional `locale` and `current_query`"
    ),
    responses(
        (
            status = 200,
            description = "Suggested SPARQL queries",
            body = serde_json::Value
        ),
        (status = 400, description = "Not JSON", body = Problem),
        (
            status = 404,
            description = "Suggestions are off",
            body = Problem
        ),
        (
            status = 415,
            description = "Another `Content-Type` than `application/json`",
            body = Problem
        ),
        (
            status = 422,
            description = "JSON without a `prompt`, or with a member of another type",
            body = Problem
        ),
        (
            status = 503,
            description = "Suggestions are on, and their provider can't be reached or failed; or not ready, or full",
            body = Problem,
            headers(("Retry-After"))
        )
    )
);
protocol!(
    image,
    post,
    path = "/api/v1/repositories/{id}/image",
    tag = "data",
    params(("id" = String, Path, description = ID)),
    responses(
        (
            status = 200,
            description = "An image backup written to `backups/` of the data directory",
            body = serde_json::Value
        ),
        (
            status = 403,
            description = "Administrators only",
            body = Problem
        )
    )
);
pub(super) const NO_SAVED_QUERY: &str = "None the requester may read";
deprecated!(
    saved_queries_before,
    get,
    path = "/api/v1/queries",
    tag = "queries",
    responses((
        status = 200,
        description = "As `GET /api/v1/saved-queries`",
        body = serde_json::Value,
        headers(("Deprecation"), ("Link"))
    ))
);
deprecated!(
    saved_query_before,
    get,
    path = "/api/v1/queries/{space}/{name}",
    tag = "queries",
    params(("space" = String, Path), ("name" = String, Path)),
    responses(
        (
            status = 200,
            description = "As `GET /api/v1/saved-queries/{space}/{name}`",
            body = serde_json::Value,
            headers(("Deprecation"), ("Link"))
        ),
        (status = 404, description = NO_SAVED_QUERY, body = Problem)
    )
);
deprecated!(
    saved_query_put_before,
    put,
    path = "/api/v1/queries/{space}/{name}",
    tag = "queries",
    params(("space" = String, Path), ("name" = String, Path)),
    request_body = nrese_store::access::QueryDraft,
    responses(
        (
            status = 200,
            description = "As `PUT /api/v1/saved-queries/{space}/{name}`",
            body = serde_json::Value,
            headers(("Deprecation"), ("Link"))
        ),
        (
            status = 400,
            description = "Not a SPARQL query or update, or a bad name",
            body = Problem
        ),
        (
            status = 404,
            description = "No such space or repository",
            body = Problem
        )
    )
);
deprecated!(
    saved_query_delete_before,
    delete,
    path = "/api/v1/queries/{space}/{name}",
    tag = "queries",
    params(("space" = String, Path), ("name" = String, Path)),
    responses(
        (
            status = 204,
            description = "As `DELETE /api/v1/saved-queries/{space}/{name}`",
            headers(("Deprecation"), ("Link"))
        ),
        (status = 404, description = NO_SAVED_QUERY, body = Problem)
    )
);

protocol!(
    info,
    get,
    path = "/api/v1/repositories/{id}/info",
    tag = "repositories",
    params(("id" = String, Path, description = ID)),
    responses((
        status = 200,
        description = "Readiness, sizes and settings; whole-dataset readers or administrators only",
        body = serde_json::Value
    ))
);
protocol!(
    summary,
    get,
    path = "/api/v1/repositories/{id}/summary",
    tag = "repositories",
    params(("id" = String, Path, description = ID)),
    responses((
        status = 200,
        description = "As `…/info`, for operators",
        body = serde_json::Value
    ))
);
protocol!(
    reasoning,
    get,
    path = "/api/v1/repositories/{id}/reasoning",
    tag = "reasoning",
    params(("id" = String, Path, description = ID)),
    responses((
        status = 200,
        description = "The ruleset, the last run, consistency, diagnostics",
        body = serde_json::Value
    ))
);
protocol!(
    service_description,
    get,
    path = "/api/v1/repositories/{id}/service-description",
    tag = "sparql",
    params(("id" = String, Path, description = ID)),
    responses((
        status = 200,
        description = "The SPARQL service description",
        content_type = "text/turtle",
        body = String
    ))
);
// The SPARQL Protocol's operations, as their handlers take them (`requests.rs`): the query or
// update once, in the URL (`GET`) or in the body (`POST`), never both; the failures are those
// of docs/ops/http-api.md, "Endpoint contracts".
const QUERY_400: &str = "A syntax error (as `text/plain` where the server is set so); an empty or \
    repeated query, or one in the URL beside one that is the body; a parameter value it doesn't take; `inference-scope` with `infer=false`, a \
    pseudo-graph or no graph in the dataset, a `FROM NAMED` graph that isn't also a `FROM` \
    graph, or inside a transaction with operations pending; or a result the asked format can't write (RDF/XML: a predicate that doesn't end in an XML name)";
const UPDATE_400: &str = "A syntax error (as `text/plain` where the server is set so); an empty or \
    repeated update, or one in the URL beside one that is the body; a commit a consistency check or the SHACL gate rejects";
const DENIED: &str =
    "Not allowed: the requester may not do this, or read or write a graph it names";
const SHAPES_UNUSABLE: &str = "The SHACL gate's stored shapes don't compile \
    (`shacl-shapes-unusable`); nothing committed. Repair or clear the shapes graph";
const QUERY_408: &str = "Timed out (`budgets.query_timeout`), or an operator cancelled it";
const QUERY_413: &str =
    "Past `budgets.query_text`, or the query's memory past `budgets.query_memory`";
const QUERY_501: &str = "`inference-scope=dataset` where this server can't serve it: \
    `reasoner.equality = \"compact\"`, `reasoner.unnamed_classes = \"skip\"`, no support sets \
    for the rules in force, a text or vector search, ranked globally or by the reader \
    (`store.search_scope`), or a computed spatial relation";
const SCOPE: &str = "`dataset`: the inferred statements are those that follow from the \
    dataset's graphs alone (`FROM` and `FROM NAMED`, or `default-graph-uri` and \
    `named-graph-uri`), without the store's default graph; answers are `not-certified`";
const UNAVAILABLE: &str = "Not ready or unavailable, or `budgets.total_query_memory` taken; \
    try again. A reader of some graphs whose view of the inferred statements has no room, by \
    either budget, is told only that the server's query memory is in use, with no limit";
pub(super) const AFTER_BODY: &str = "With a SPARQL body; a form carries it in the body instead";
pub(super) const HTTP_1_0: &str = "An HTTP/1.0 request of a reader who may not read every \
    graph: use HTTP/1.1 or HTTP/2";
pub(super) const NO_FORMAT: &str = "No format the `Accept` header takes";
protocol!(query_get, get, path = "/api/v1/repositories/{id}/query", tag = "sparql",
    params(("id" = String, Path, description = ID), ("query" = String, Query, description = "The query, once"),
        ("default-graph-uri" = Option<Vec<String>>, Query), ("named-graph-uri" = Option<Vec<String>>, Query),
        ("infer" = Option<bool>, Query, description = "Whether inferred statements are read (default true)"),
        ("inference-scope" = Option<String>, Query, description = SCOPE),
        ("explain" = Option<String>, Query, description = "`true`, `false` or `plan`"),
        ("dl-answers" = Option<String>, Query, description = "`certain-where-complete`, `sound` or `exact`")),
    responses((status = 200, response = QueryResults),
        (status = 400, description = QUERY_400, content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 403, description = DENIED, body = Problem),
        (status = 404, description = "No such repository", body = Problem),
        (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = QUERY_408, body = Problem), (status = 413, description = QUERY_413, body = Problem),
        (status = 422, response = IncompleteAnswer),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade"))), (status = 501, description = QUERY_501, body = Problem),
        (status = 503, description = UNAVAILABLE, body = Problem, headers(("Retry-After")))));
protocol!(query_post, post, path = "/api/v1/repositories/{id}/query", tag = "sparql",
    params(("id" = String, Path, description = ID),
        ("default-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("named-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("infer" = Option<bool>, Query, description = AFTER_BODY),
        ("inference-scope" = Option<String>, Query, description = AFTER_BODY), ("explain" = Option<String>, Query, description = AFTER_BODY),
        ("dl-answers" = Option<String>, Query, description = AFTER_BODY)),
    request_body(description = "The query, as a form, or as the body (read as the query whatever its media type)",
        content((String = "application/sparql-query"), (QueryForm = "application/x-www-form-urlencoded"))),
    responses((status = 200, response = QueryResults),
        (status = 400, description = QUERY_400, content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 403, description = DENIED, body = Problem),
        (status = 404, description = "No such repository", body = Problem),
        (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = QUERY_408, body = Problem), (status = 413, description = QUERY_413, body = Problem),
        (status = 422, response = IncompleteAnswer),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade"))), (status = 501, description = QUERY_501, body = Problem),
        (status = 503, description = UNAVAILABLE, body = Problem, headers(("Retry-After")))));
protocol!(update, post, path = "/api/v1/repositories/{id}/update", tag = "sparql",
    params(("id" = String, Path, description = ID),
        ("using-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("using-named-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY)),
    request_body(description = "The update, as the body (`text/plain` or no `Content-Type` read the same) or a form",
        content((String = "application/sparql-update"), (String = "text/plain"),
            (UpdateForm = "application/x-www-form-urlencoded"))),
    responses((status = 204, description = "Committed and synced", headers(("NRESE-SHACL"))),
        (status = 400, description = UPDATE_400, content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 403, description = DENIED, body = Problem),
        (status = 404, description = "No such repository, or updates are off in this deployment", body = Problem),
        (status = 408, description = "Timed out (`budgets.update_timeout`); nothing committed", body = Problem),
        (status = 409, description = SHAPES_UNUSABLE, body = Problem),
        (status = 413, description = "Past `budgets.update_size`", body = Problem),
        (status = 415, description = "Another `Content-Type`", body = Problem),
        (status = 503, description = UNAVAILABLE, body = Problem, headers(("Retry-After")))));
protocol!(sparql_get, get, path = "/api/v1/repositories/{id}/sparql", tag = "sparql",
    params(("id" = String, Path, description = ID),
        ("query" = Option<String>, Query, description = "The query, once; without it, the service description"),
        ("default-graph-uri" = Option<Vec<String>>, Query), ("named-graph-uri" = Option<Vec<String>>, Query),
        ("infer" = Option<bool>, Query), ("inference-scope" = Option<String>, Query),
        ("explain" = Option<String>, Query), ("dl-answers" = Option<String>, Query)),
    responses((status = 200, response = QueryResults),
        (status = 400, description = QUERY_400, content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 403, description = DENIED, body = Problem),
        (status = 404, description = "No such repository", body = Problem),
        (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = QUERY_408, body = Problem), (status = 413, description = QUERY_413, body = Problem),
        (status = 422, response = IncompleteAnswer),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade"))), (status = 501, description = QUERY_501, body = Problem),
        (status = 503, description = UNAVAILABLE, body = Problem, headers(("Retry-After")))));
protocol!(sparql_post, post, path = "/api/v1/repositories/{id}/sparql", tag = "sparql",
    params(("id" = String, Path, description = ID),
        ("default-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("named-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("infer" = Option<bool>, Query, description = AFTER_BODY), ("inference-scope" = Option<String>, Query, description = AFTER_BODY),
        ("explain" = Option<String>, Query, description = AFTER_BODY), ("dl-answers" = Option<String>, Query, description = AFTER_BODY),
        ("using-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("using-named-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY)),
    request_body(description = "A query or an update, by the body's media type or the form's field; \
        with a SPARQL body, the other parameters in the URL, as for `…/query` and `…/update`",
        content((String = "application/sparql-query"), (String = "application/sparql-update"),
            (SparqlForm = "application/x-www-form-urlencoded"))),
    responses((status = 200, response = QueryResults),
        (status = 204, description = "An update committed, as `POST …/update`", headers(("NRESE-SHACL"))),
        (status = 400, description = "As `…/query` or `…/update`; a form with both `query` and `update`, or neither",
            content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 403, description = DENIED, body = Problem),
        (status = 404, description = "No such repository; for an update, updates off in this deployment", body = Problem),
        (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = "Timed out, or an operator cancelled the query", body = Problem),
        (status = 409, description = SHAPES_UNUSABLE, body = Problem),
        (status = 413, description = "Past the query's or the update's budgets", body = Problem),
        (status = 415, description = "Another `Content-Type`, none included", body = Problem),
        (status = 422, response = IncompleteAnswer),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade"))), (status = 501, description = QUERY_501, body = Problem),
        (status = 503, description = UNAVAILABLE, body = Problem, headers(("Retry-After")))));
// A query on a session's data, by one handler for both methods.
const SESSION: &str = "The session's id";
pub(super) const NO_SESSION: &str = "No such session, or it expired";
protocol!(session_query_get, get, path = "/api/v1/repositories/{id}/sessions/{session}/query", tag = "sessions",
    description = "A query on the data as the session's operations would leave it. It refuses `explain=true` and `explain=plan` (400).",
    params(("id" = String, Path, description = ID), ("session" = String, Path, description = SESSION),
        ("query" = String, Query, description = "The query, once"),
        ("default-graph-uri" = Option<Vec<String>>, Query), ("named-graph-uri" = Option<Vec<String>>, Query),
        ("infer" = Option<bool>, Query), ("inference-scope" = Option<String>, Query, description = SCOPE),
        ("dl-answers" = Option<String>, Query)),
    responses((status = 200, response = QueryResults),
        (status = 400, description = QUERY_400, content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 404, description = NO_SESSION, body = Problem), (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = QUERY_408, body = Problem), (status = 413, description = QUERY_413, body = Problem),
        (status = 422, response = IncompleteAnswer),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade"))), (status = 501, description = QUERY_501, body = Problem)));
protocol!(session_query_post, post, path = "/api/v1/repositories/{id}/sessions/{session}/query", tag = "sessions",
    description = "A query on the data as the session's operations would leave it. It refuses `explain=true` and `explain=plan` (400).",
    params(("id" = String, Path, description = ID), ("session" = String, Path, description = SESSION),
        ("query" = Option<String>, Query, description = "The query, where the request has no body"),
        ("default-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("named-graph-uri" = Option<Vec<String>>, Query, description = AFTER_BODY),
        ("infer" = Option<bool>, Query, description = AFTER_BODY), ("inference-scope" = Option<String>, Query, description = AFTER_BODY),
        ("dl-answers" = Option<String>, Query, description = AFTER_BODY)),
    request_body(description = "The query, as for `…/query`; or no body, and the query in the URL",
        content((Option<String> = "application/sparql-query"), (Option<QueryForm> = "application/x-www-form-urlencoded"))),
    responses((status = 200, response = QueryResults),
        (status = 400, description = QUERY_400, content((Problem = "application/problem+json"), (String = "text/plain"))),
        (status = 404, description = NO_SESSION, body = Problem), (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = QUERY_408, body = Problem), (status = 413, description = QUERY_413, body = Problem),
        (status = 422, response = IncompleteAnswer),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade"))), (status = 501, description = QUERY_501, body = Problem)));
// Writes of RDF, and the Graph Store Protocol's operations on one graph.
const GRAPH: &str = "The graph's IRI; the default graph without";
const DEFAULT: &str = "The default graph; not together with `graph`";
const GRAPH_400: &str = "Not an IRI, more than one graph, or `graph` together with `default`";
const READ_400: &str = "Not an IRI, more than one graph, or `graph` together with `default`; \
    or a graph the asked format can't write (RDF/XML: a predicate that doesn't end in an XML name)";
const WRITE_400: &str = "RDF that can't be read; not an IRI, more than one graph, or `graph` \
    together with `default`; a commit a consistency check or the SHACL gate rejects";
pub(super) const NOT_RDF: &str = "Another `Content-Type`, `text/plain` or none";
pub(super) const READ_408: &str = "No output within `budgets.graph_read_timeout`";
pub(super) const HELD_413: &str = "Over HTTP/1.0, which gets the answer whole: past \
    `budgets.query_memory`";
const NO_GRAPH: &str = "No such graph that the requester may read, or no such repository";
protocol!(tell, post, path = "/api/v1/repositories/{id}/tell", tag = "data",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = GRAPH), ("default" = Option<String>, Query, description = DEFAULT)),
    request_body(content = RdfDocument, description = "Statements to add, as RDF"),
    responses((status = 204, description = "Added", headers(("NRESE-SHACL"))), (status = 400, description = WRITE_400, body = Problem),
        (status = 409, description = SHAPES_UNUSABLE, body = Problem), (status = 415, description = NOT_RDF, body = Problem)));
protocol!(data_get, get, path = "/api/v1/repositories/{id}/data", tag = "data",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = GRAPH), ("default" = Option<String>, Query, description = DEFAULT)),
    responses((status = 200, response = Graph), (status = 400, description = READ_400, body = Problem),
        (status = 404, description = NO_GRAPH, body = Problem), (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = READ_408, body = Problem), (status = 413, description = HELD_413, body = Problem),
        (status = 426, description = HTTP_1_0, body = Problem, headers(("Upgrade")))));
protocol!(data_head, head, path = "/api/v1/repositories/{id}/data", tag = "data",
    description = "Whether the graph exists, without its statements.",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = GRAPH), ("default" = Option<String>, Query, description = DEFAULT)),
    responses((status = 200, response = Graph), (status = 400, description = GRAPH_400, body = Problem),
        (status = 404, description = NO_GRAPH, body = Problem), (status = 406, description = NO_FORMAT, body = Problem),
        (status = 408, description = READ_408, body = Problem)));
protocol!(data_put, put, path = "/api/v1/repositories/{id}/data", tag = "data",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = GRAPH), ("default" = Option<String>, Query, description = DEFAULT)),
    request_body(content = RdfDocument, description = "The statements that replace the graph's"),
    responses((status = 200, description = "The named graph replaced", headers(("NRESE-SHACL"))),
        (status = 201, description = "The named graph created", headers(("NRESE-SHACL"))),
        (status = 204, description = "The default graph replaced", headers(("NRESE-SHACL"))),
        (status = 400, description = WRITE_400, body = Problem),
        (status = 409, description = SHAPES_UNUSABLE, body = Problem), (status = 415, description = NOT_RDF, body = Problem)));
protocol!(data_post, post, path = "/api/v1/repositories/{id}/data", tag = "data",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = GRAPH), ("default" = Option<String>, Query, description = DEFAULT)),
    request_body(content = RdfDocument, description = "Statements to add to the graph"),
    responses((status = 200, description = "Added to the named graph", headers(("NRESE-SHACL"))),
        (status = 201, description = "The named graph created", headers(("NRESE-SHACL"))),
        (status = 204, description = "Added to the default graph", headers(("NRESE-SHACL"))),
        (status = 400, description = WRITE_400, body = Problem),
        (status = 409, description = SHAPES_UNUSABLE, body = Problem), (status = 415, description = NOT_RDF, body = Problem)));
protocol!(data_delete, delete, path = "/api/v1/repositories/{id}/data", tag = "data",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = GRAPH), ("default" = Option<String>, Query, description = DEFAULT)),
    responses((status = 204, description = "The graph's statements removed", headers(("NRESE-SHACL"))),
        (status = 400, description = "As for a read; or a commit a consistency check or the SHACL gate rejects", body = Problem),
        (status = 404, description = "No such named graph, or no such repository", body = Problem),
        (status = 408, description = "Timed out (`budgets.graph_write_timeout`); nothing committed", body = Problem),
        (status = 409, description = SHAPES_UNUSABLE, body = Problem)));
// RDF for a session's commit, by one handler for both methods.
protocol!(session_data_post, post, path = "/api/v1/repositories/{id}/sessions/{session}/data", tag = "sessions",
    description = "RDF data to add at the commit.",
    params(("id" = String, Path, description = ID), ("session" = String, Path, description = SESSION),
        ("graph" = Option<Vec<String>>, Query, description = "The graphs (IRIs); else those the data names")),
    request_body(content = RdfDocument, description = "The statements to add, as RDF"),
    responses((status = 204, description = "Collected: read and added at the commit"),
        (status = 400, description = "`graph` isn't an IRI", body = Problem), (status = 404, description = NO_SESSION, body = Problem),
        (status = 415, description = NOT_RDF, body = Problem),
        (status = 503, description = "No room in the memory queries and sessions share; the operations collected so far are kept", body = Problem, headers(("Retry-After")))));
protocol!(session_data_delete, delete, path = "/api/v1/repositories/{id}/sessions/{session}/data", tag = "sessions",
    description = "RDF data to remove at the commit.",
    params(("id" = String, Path, description = ID), ("session" = String, Path, description = SESSION),
        ("graph" = Option<Vec<String>>, Query, description = "The graphs (IRIs); else those the data names")),
    request_body(content = RdfDocument, description = "The statements to remove, as RDF"),
    responses((status = 204, description = "Collected: read and removed at the commit"),
        (status = 400, description = "`graph` isn't an IRI", body = Problem), (status = 404, description = NO_SESSION, body = Problem),
        (status = 415, description = NOT_RDF, body = Problem),
        (status = 503, description = "No room in the memory queries and sessions share; the operations collected so far are kept", body = Problem, headers(("Retry-After")))));
// SHACL validation.
const VALIDATED: &str = "Validate this graph only; every graph but those of shapes without";
const VALIDATED_DEFAULT: &str = "Validate the default graph only; not together with `graph`";
const ASSERTED: &str = "`false`: asserted statements only (default true)";
const SHACL_400: &str = "Ill-formed shapes, a parameter value it doesn't take, or a report the asked format can't write";
protocol!(shacl_get, get, path = "/api/v1/repositories/{id}/shacl", tag = "shacl",
    description = "Validates the data against the repository's stored shapes.",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = VALIDATED), ("default" = Option<String>, Query, description = VALIDATED_DEFAULT),
        ("shapes-graph" = Option<String>, Query, description = "The graph that holds the shapes; the configured one without"),
        ("infer" = Option<bool>, Query, description = ASSERTED)),
    responses((status = 200, response = ValidationReport), (status = 400, description = SHACL_400, body = Problem),
        (status = 406, description = NO_FORMAT, body = Problem), (status = 408, description = QUERY_408, body = Problem),
        (status = 413, description = "Past `budgets.query_memory`", body = Problem)));
protocol!(shacl_post, post, path = "/api/v1/repositories/{id}/shacl", tag = "shacl",
    description = "Validates the data against the shapes in the body, which aren't stored.",
    params(("id" = String, Path, description = ID), ("graph" = Option<String>, Query, description = VALIDATED), ("default" = Option<String>, Query, description = VALIDATED_DEFAULT),
        ("infer" = Option<bool>, Query, description = ASSERTED)),
    request_body(content = RdfDocument, description = "The shapes to validate against"),
    responses((status = 200, response = ValidationReport), (status = 400, description = SHACL_400, body = Problem),
        (status = 406, description = NO_FORMAT, body = Problem), (status = 415, description = NOT_RDF, body = Problem)));
protocol!(autocomplete, get, path = "/api/v1/repositories/{id}/autocomplete", tag = "data",
    params(("id" = String, Path, description = ID), ("q" = String, Query, description = "What was typed"),
        ("limit" = Option<usize>, Query, minimum = 1, maximum = 1000, description = "How many at most (10)"),
        ("infer" = Option<bool>, Query, description = ASSERTED)),
    responses((status = 200, description = "`suggestions`, the best first: resources a word of whose label or local name starts so",
            body = serde_json::Value),
        (status = 400, description = "An empty `q`, or a `limit` that isn't between 1 and 1000", body = Problem)));
// Both answer JSON unless `Accept` names one of the two N-Triples types, and never 406.
protocol!(
    classification,
    get,
    path = "/api/v1/repositories/{id}/classification",
    tag = "reasoning",
    params(("id" = String, Path, description = ID)),
    responses(
        (
            status = 200,
            description = "The class hierarchy under OWL 2 DL, with whether it is complete: JSON, or N-Triples where \
            `Accept` names `application/n-triples` or `text/plain`",
            content(
                (serde_json::Value = "application/json"),
                ("application/n-triples")
            ),
            headers(("NRESE-Completeness"))
        ),
        (
            status = 408,
            description = "Timed out (`budgets.query_timeout`)",
            body = Problem
        )
    )
);
protocol!(
    realisation,
    get,
    path = "/api/v1/repositories/{id}/realisation",
    tag = "reasoning",
    params(("id" = String, Path, description = ID)),
    responses(
        (
            status = 200,
            description = "Each named individual's types under OWL 2 DL, with whether they are complete: JSON, or \
            N-Triples where `Accept` names `application/n-triples` or `text/plain`",
            content(
                (serde_json::Value = "application/json"),
                ("application/n-triples")
            ),
            headers(("NRESE-Completeness"))
        ),
        (
            status = 408,
            description = "Timed out (`budgets.query_timeout`)",
            body = Problem
        )
    )
);
protocol!(
    backup,
    get,
    path = "/api/v1/repositories/{id}/backup",
    tag = "data",
    params(("id" = String, Path, description = ID)),
    responses(
        (
            status = 200,
            description = "Every asserted statement; its SHA-256 closes it as a comment",
            content_type = "application/n-quads",
            body = String,
            headers(
                ("x-nrese-backup-format"),
                ("x-nrese-source-revision"),
                ("x-nrese-quad-count"),
                ("Trailer")
            )
        ),
        (status = 408, description = READ_408, body = Problem),
        (status = 413, description = HELD_413, body = Problem)
    )
);
protocol!(
    restore,
    post,
    path = "/api/v1/repositories/{id}/restore",
    tag = "data",
    params(("id" = String, Path, description = ID)),
    request_body(
        content = String,
        content_type = "application/n-quads",
        description = "A backup"
    ),
    responses(
        (
            status = 200,
            description = "Restored",
            body = super::responses::AdminRestoreResponse,
            headers(("NRESE-SHACL"))
        ),
        (
            status = 400,
            description = "Another `Content-Type`, or none; N-Quads that can't be read; or a checksum that doesn't match. \
            Nothing changed",
            body = Problem
        )
    )
);

#[derive(OpenApi)]
#[openapi(
    modifiers(&ProblemMedia, &Shared),
    components(responses(Graph, IncompleteAnswer, QueryResults, ValidationReport)),
    info(
        title = "NRESE engine API",
        description = "Every capability of the engine, the same for every repository \
            (ADR-0007), and users, workspaces and graph policies (ADR-0008). Errors are \
            problem details (`application/problem+json`). The standard protocols (SPARQL \
            1.1/1.2 Protocol, Graph Store Protocol, RDF4J REST) are served as well; this \
            describes the engine API's routes."
    ),
    paths(
        super::api_v1::repositories,
        super::api_v1::repository_get,
        super::api_v1::repository_put,
        super::api_v1::repository_patch,
        super::api_v1::repository_delete,
        info,
        summary,
        reasoning,
        service_description,
        query_get,
        query_post,
        update,
        sparql_get,
        sparql_post,
        tell,
        data_get,
        data_head,
        data_put,
        data_post,
        data_delete,
        shacl_get,
        shacl_post,
        autocomplete,
        classification,
        realisation,
        backup,
        restore,
        image,
        capabilities,
        health,
        diagnostics,
        ai_status,
        ai_query_suggestions,
        saved_queries_before,
        saved_query_before,
        saved_query_put_before,
        saved_query_delete_before,
        super::api_v1::namespaces_get,
        super::api_v1::namespace_put,
        super::api_v1::namespace_delete,
        super::api_v1::explain,
        super::api_v1::running_queries,
        super::api_v1::cancel_query,
        super::cache_api::cache_get,
        super::cache_api::cache_delete,
        super::cache_api::pin_put,
        super::cache_api::pin_delete,
        super::api_v1::graphs,
        super::api_v1::shapes_get,
        super::api_v1::shapes_put,
        super::api_v1::shapes_delete,
        super::api_v1::rules_get,
        super::api_v1::rules_put,
        super::api_v1::rules_delete,
        super::api_v1::import,
        super::api_v1::server_files,
        super::api_v1::import_server_files,
        super::api_v1::jobs,
        super::api_v1::job,
        super::api_v1::job_cancel,
        super::api_v1::rematerialise,
        super::api_v1::session_begin,
        super::api_v1::session_rollback,
        super::api_v1::session_update,
        session_data_post,
        session_data_delete,
        session_query_get,
        session_query_post,
        super::api_v1::session_commit,
        super::access_api::overview,
        super::access_api::me,
        super::access_api::login,
        super::access_api::logout,
        super::access_api::settings_put,
        super::access_api::role_put,
        super::access_api::role_delete,
        super::access_api::user_put,
        super::access_api::user_delete,
        super::access_api::workspaces,
        super::access_api::workspace,
        super::access_api::workspace_put,
        super::access_api::workspace_delete,
        super::access_api::member_put,
        super::access_api::member_delete,
        super::access_api::history,
        super::access_api::import,
        super::access_api::export,
        super::access_api::saved_queries,
        super::access_api::saved_query,
        super::access_api::saved_query_put,
        super::access_api::saved_query_delete,
        super::draft_check::capabilities,
        super::draft_check::check,
        crate::replication::log,
        crate::replication::image,
        crate::replication::status,
        openapi,
    ),
    tags(
        (name = "server", description = "The server: capabilities, health, diagnostics, AI query suggestions"),
        (name = "repositories", description = "Repositories: each a store with its own data and reasoning"),
        (name = "sparql", description = "SPARQL queries and updates"),
        (name = "data", description = "Graphs, imports, backups"),
        (name = "namespaces", description = "Prefixes"),
        (name = "sessions", description = "Client transactions: writes collected over requests, committed as one"),
        (name = "reasoning", description = "Inferences, their explanations, the class hierarchy"),
        (name = "shacl", description = "Validation"),
        (name = "access", description = "Users, workspaces, personal spaces, role rules, logins (ADR-0008)"),
        (name = "queries", description = "Saved queries, in personal spaces and workspaces"),
        (name = "draft-check", description = "Isolated checks of pinned inputs for a data-modelling application (store-check/1); no repository is read or written"),
        (name = "replication", description = "Read replicas: a primary's log and image, a replica's status (docs/ops/replication.md)"),
    )
)]
pub struct ApiDoc;

/// This description.
#[utoipa::path(get, path = "/api/v1/openapi.json", tag = "repositories", security(()),
    responses((status = 200, description = "The OpenAPI description", body = serde_json::Value)))]
pub async fn openapi() -> Response {
    let mut doc = ApiDoc::openapi();
    doc.info.version = env!("CARGO_PKG_VERSION").to_owned();
    Json(doc).into_response()
}
