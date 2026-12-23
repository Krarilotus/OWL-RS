use axum::extract::RawQuery;
use axum::http::{HeaderMap, header};

use nrese_store::{GraphResultFormat, GraphTarget};

use crate::error::ApiError;

pub fn parse_graph_target(raw_query: &RawQuery) -> Result<GraphTarget, ApiError> {
    let Some(raw) = raw_query.0.as_deref() else {
        return Ok(GraphTarget::DefaultGraph);
    };
    if raw.trim().is_empty() {
        return Ok(GraphTarget::DefaultGraph);
    }

    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(raw)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;

    let mut graph: Option<String> = None;
    let mut has_default = false;
    for (key, value) in pairs {
        if key == "default" {
            has_default = true;
            continue;
        }
        if key == "graph" && nrese_sparql::compat::names_default_graph(&value) {
            // Jena's name for the default graph (nrese_sparql::compat).
            has_default = true;
            continue;
        }
        if key == "graph" {
            if graph.is_some() {
                return Err(ApiError::bad_request(
                    "multiple graph query parameters are not supported",
                ));
            }
            graph = Some(value);
        }
    }

    if has_default && graph.is_some() {
        return Err(ApiError::bad_request(
            "graph and default query parameters are mutually exclusive",
        ));
    }

    if let Some(graph_iri) = graph {
        if graph_iri.trim().is_empty() {
            return Err(ApiError::bad_request(
                "graph query parameter must not be empty",
            ));
        }
        return Ok(GraphTarget::NamedGraph(graph_iri));
    }

    Ok(GraphTarget::DefaultGraph)
}

pub fn parse_graph_content_format(
    content_type: Option<&str>,
) -> Result<GraphResultFormat, ApiError> {
    parse_labeled_rdf_content_format(content_type, "graph")
}

pub fn parse_tell_content_format(
    content_type: Option<&str>,
) -> Result<GraphResultFormat, ApiError> {
    parse_labeled_rdf_content_format(content_type, "tell")
}

/// The base IRI of a payload, its `Content-Location`: an absolute one. The server doesn't
/// resolve a relative one, which would make the data depend on the address a proxy shows.
pub fn parse_rdf_base_iri(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get(header::CONTENT_LOCATION) else {
        return Ok(None);
    };
    let refused = |why: String| {
        ApiError::bad_request(format!(
            "Content-Location must be an absolute IRI, the payload's base: {why}"
        ))
    };
    let value = value.to_str().map_err(|error| refused(error.to_string()))?;
    if value.trim().is_empty() {
        return Ok(None);
    }
    let base = nrese_rdf::NamedNode::new(value.trim());
    let base = base.map_err(|error| refused(error.to_string()))?;
    Ok(Some(base.into_string()))
}

fn parse_labeled_rdf_content_format(
    content_type: Option<&str>,
    surface: &str,
) -> Result<GraphResultFormat, ApiError> {
    use crate::http::media::{GRAPHS, content_format};
    // `text/plain` is an output alias only: as a payload type it says nothing about RDF.
    content_format(content_type, GRAPHS)
        .filter(|_| !crate::http::media::media_type_matches(content_type, "text/plain"))
        .ok_or_else(|| {
            ApiError::unsupported_media_type(format!(
                "unsupported {surface} content type: {}",
                if content_type.unwrap_or_default().is_empty() {
                    "<missing>"
                } else {
                    content_type.unwrap_or_default()
                }
            ))
        })
}

#[cfg(test)]
mod tests {
    use axum::extract::RawQuery;
    use nrese_store::{GraphResultFormat, GraphTarget};

    use axum::http::{HeaderMap, HeaderValue, header};

    use super::{
        parse_graph_content_format, parse_graph_target, parse_rdf_base_iri,
        parse_tell_content_format,
    };

    #[test]
    fn graph_target_defaults_to_default_graph() {
        let target = parse_graph_target(&RawQuery(None)).expect("target should parse");
        assert_eq!(target, GraphTarget::DefaultGraph);
    }

    #[test]
    fn graph_target_accepts_named_graph_parameter() {
        let target = parse_graph_target(&RawQuery(Some(
            "graph=http%3A%2F%2Fexample.com%2Fg".to_owned(),
        )))
        .expect("target should parse");
        assert_eq!(
            target,
            GraphTarget::NamedGraph("http://example.com/g".to_owned())
        );
    }

    #[test]
    fn graph_target_rejects_conflicting_default_and_graph() {
        let result = parse_graph_target(&RawQuery(Some(
            "default=&graph=http%3A%2F%2Fexample.com%2Fg".to_owned(),
        )));
        assert!(result.is_err());
    }

    #[test]
    fn rdf_content_type_rejects_unknown_media_type() {
        let result = parse_graph_content_format(Some("application/json"));
        assert!(result.is_err());
    }

    #[test]
    fn accepted_graph_content_types() {
        for (content_type, expected) in [
            ("text/turtle; charset=utf-8", GraphResultFormat::Turtle),
            (
                "application/rdf+xml; charset=utf-8",
                GraphResultFormat::RdfXml,
            ),
        ] {
            let format = parse_graph_content_format(Some(content_type)).expect(content_type);
            assert_eq!(format, expected, "{content_type}");
        }
    }

    #[test]
    fn tell_content_type_uses_tell_surface_label() {
        let error = parse_tell_content_format(Some("application/json"))
            .expect_err("tell content type should fail");
        assert!(error.to_string().contains("unsupported tell content type"));
    }

    #[test]
    fn rdf_base_iri_reads_content_location_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_LOCATION,
            HeaderValue::from_static("https://www.w3.org/ns/prov.ttl"),
        );

        assert_eq!(
            parse_rdf_base_iri(&headers).unwrap().as_deref(),
            Some("https://www.w3.org/ns/prov.ttl")
        );
    }
}
