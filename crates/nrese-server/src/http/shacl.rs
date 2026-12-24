//! SHACL validation over HTTP: `GET` validates against the repository's shapes graph,
//! `POST` against the shapes in the body. The answer is the validation report, as RDF or
//! as JSON, whether the data conforms or not; only ill-formed shapes are an error.

use axum::body::Bytes;
use axum::extract::RawQuery;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use nrese_store::{
    GraphResultFormat, ReadModel, ShaclRefusal, ShaclResultText, ShaclValidation,
    ShaclValidationRequest, ShapesSource, ValidatedGraphs,
};
use serde::ser::SerializeStruct as _;
use serde::{Serialize, Serializer};

use crate::error::ApiError;
use crate::http::media::{GRAPHS, Offers, content_format, header_value_str, negotiated};
use crate::http::rdf_payload::parse_rdf_base_iri;
use crate::http::requests::accept_header_value;
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportFormat {
    Rdf(GraphResultFormat),
    Json,
}

/// The report's formats: Turtle unless the client prefers another.
const REPORTS: Offers<ReportFormat> = &[
    ("text/turtle", ReportFormat::Rdf(GraphResultFormat::Turtle)),
    ("application/json", ReportFormat::Json),
    (
        "application/n-triples",
        ReportFormat::Rdf(GraphResultFormat::NTriples),
    ),
    (
        "application/rdf+xml",
        ReportFormat::Rdf(GraphResultFormat::RdfXml),
    ),
    (
        "application/ld+json",
        ReportFormat::Rdf(GraphResultFormat::JsonLd),
    ),
    (
        "application/n-quads",
        ReportFormat::Rdf(GraphResultFormat::NQuads),
    ),
    (
        "application/trig",
        ReportFormat::Rdf(GraphResultFormat::TriG),
    ),
];

/// The media types a report is sent as, for the API's description.
pub(super) fn report_media() -> impl Iterator<Item = &'static str> {
    REPORTS.iter().map(|(media, _)| *media)
}

/// `graph=<IRI>` or `default` (else every graph but the shapes), `shapes-graph=<IRI>`
/// (stored shapes other than the configured graph), `infer=false` (asserted statements
/// only).
fn request_from(raw_query: Option<&str>) -> Result<ShaclValidationRequest, ApiError> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(raw_query.unwrap_or_default())
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let mut request = ShaclValidationRequest::default();
    for (key, value) in pairs {
        match key.as_str() {
            "graph" | "default" if request.graphs != ValidatedGraphs::AllData => {
                return Err(ApiError::bad_request(
                    "give one graph, or default, or neither",
                ));
            }
            "graph" => request.graphs = ValidatedGraphs::Named(value),
            "default" => request.graphs = ValidatedGraphs::Default,
            "shapes-graph" => request.shapes = ShapesSource::Graph(value),
            "infer" => match value.as_str() {
                "true" => request.read_model = ReadModel::Materialised,
                "false" => request.read_model = ReadModel::Asserted,
                other => {
                    return Err(ApiError::bad_request(format!(
                        "infer must be true or false, not '{other}'"
                    )));
                }
            },
            _ => {}
        }
    }
    Ok(request)
}

pub async fn validate(
    state: AppState,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    shapes: Option<Bytes>,
    scope: nrese_store::ReadScope,
) -> Result<Response, ApiError> {
    state.ensure_serving()?;
    let (_, format) = negotiated(accept_header_value(&headers), REPORTS)?;
    let mut request = request_from(raw_query.as_deref())?;
    if let Some(payload) = shapes {
        state.policy().enforce_rdf_upload_bytes(payload.len())?;
        let content_type = header_value_str(headers.get(header::CONTENT_TYPE));
        let shapes_format = content_format(content_type, GRAPHS)
            .filter(|_| !crate::http::media::media_type_matches(content_type, "text/plain"))
            .ok_or_else(|| {
                ApiError::unsupported_media_type(format!(
                    "send the shapes as an RDF graph, not '{}'",
                    content_type.unwrap_or_default()
                ))
            })?;
        request.shapes = ShapesSource::Payload {
            format: shapes_format,
            base_iri: parse_rdf_base_iri(&headers)?,
            payload: payload.to_vec(),
        };
    }

    let store = state.store();
    let cancellation = nrese_store::CancellationToken::new();
    let token = cancellation.clone();
    let validation = super::blocking::within(
        state.policy().timeouts.query,
        cancellation,
        "validation exceeded policy timeout",
        move || store.validate_shacl(&scope, &request, &token),
    )
    .await?
    .map_err(|error| match error {
        // Stopped as a query is: by its deadline, or by the memory queries may hold.
        nrese_store::StoreError::SparqlEvaluation(_) if !error.is_request_error() => {
            super::sparql::map_query_error(&state.policy(), error)
        }
        error if error.is_term_too_deep() => {
            ApiError::bad_request(format!("{error} (rdf.max_triple_term_depth)"))
        }
        error if error.is_request_error() => ApiError::bad_request(error.to_string()),
        error => ApiError::internal(error.to_string()),
    })?;

    let (media_type, body) = match format {
        ReportFormat::Json => (
            "application/json",
            serde_json::to_vec(&report_json(&validation))
                .map_err(|error| ApiError::internal(error.to_string()))?,
        ),
        ReportFormat::Rdf(format) => (
            format.media_type(),
            validation
                .serialize(format)
                .map_err(|error| ApiError::internal(error.to_string()))?,
        ),
    };
    let mut response = (StatusCode::OK, body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    Ok(response)
}

/// The JSON report: `conforms`, what was validated, one object per result with SHACL's
/// property names, and the failures (SPARQL-based constraints that couldn't be
/// evaluated; `conforms` is then false).
fn report_json(validation: &ShaclValidation) -> serde_json::Value {
    let results = validation.results_text();
    serde_json::json!({
        "conforms": validation.report.conforms(),
        "revision": validation.revision,
        "shapes": validation.shapes,
        "results": ResultsJson(&results),
        "failures": validation.report.failures,
    })
}

struct ResultJson<'a>(&'a ShaclResultText);

impl Serialize for ResultJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let result = self.0;
        let mut out = serializer.serialize_struct("ShaclResult", 8)?;
        out.serialize_field("focusNode", &result.focus_node)?;
        out.serialize_field("resultPath", &result.path)?;
        out.serialize_field("value", &result.value)?;
        out.serialize_field("sourceShape", &result.source_shape)?;
        out.serialize_field("sourceConstraintComponent", &result.component)?;
        out.serialize_field("resultSeverity", &result.severity)?;
        out.serialize_field("resultMessage", &result.messages)?;
        out.serialize_field("resultMessageLanguage", &result.message_languages)?;
        out.end()
    }
}

#[derive(Debug)]
struct ResultsJson<'a>(&'a [ShaclResultText]);

impl Serialize for ResultsJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(ResultJson))
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct RefusalJson<'a> {
    results: ResultsJson<'a>,
    results_omitted: usize,
    failures: &'a [String],
    failures_omitted: usize,
}

pub(crate) fn refusal_json(refusal: &ShaclRefusal) -> RefusalJson<'_> {
    RefusalJson {
        results: ResultsJson(&refusal.results),
        results_omitted: refusal.results_omitted,
        failures: &refusal.failures,
        failures_omitted: refusal.failures_omitted,
    }
}

pub(crate) fn refusal_counts_json(refusal: &ShaclRefusal) -> RefusalJson<'static> {
    RefusalJson {
        results: ResultsJson(&[]),
        results_omitted: refusal.results_omitted + refusal.results.len(),
        failures: &[],
        failures_omitted: refusal.failures_omitted + refusal.failures.len(),
    }
}

#[cfg(test)]
mod tests {
    use nrese_store::{ReadModel, ShapesSource, ValidatedGraphs};

    use super::request_from;

    #[test]
    fn parameters_select_what_is_validated() {
        let request = request_from(None).expect("default");
        assert_eq!(request.graphs, ValidatedGraphs::AllData);
        assert_eq!(request.shapes, ShapesSource::Stored);
        assert_eq!(request.read_model, ReadModel::Materialised);

        let request = request_from(Some(
            "graph=http%3A%2F%2Fex%2Fg&shapes-graph=http%3A%2F%2Fex%2Fshapes&infer=false",
        ))
        .expect("parameters");
        assert_eq!(
            request.graphs,
            ValidatedGraphs::Named("http://ex/g".to_owned())
        );
        assert_eq!(
            request.shapes,
            ShapesSource::Graph("http://ex/shapes".to_owned())
        );
        assert_eq!(request.read_model, ReadModel::Asserted);

        assert_eq!(
            request_from(Some("default")).expect("default graph").graphs,
            ValidatedGraphs::Default
        );
        assert!(request_from(Some("default&graph=http%3A%2F%2Fex%2Fg")).is_err());
        assert!(request_from(Some("infer=maybe")).is_err());
    }
}
