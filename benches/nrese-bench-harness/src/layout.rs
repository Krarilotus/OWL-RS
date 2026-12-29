//! Endpoint layouts of the engines the harness talks to.
//!
//! NRESE is always the system under test. The *reference* side is any engine we compare
//! against (ADR-0004: QLever and GraphDB are the parity targets; Fuseki remains a
//! correctness reference). Each engine exposes query, update and Graph Store endpoints at
//! different paths; this module is the single place that knows them.

use crate::model::{BasicAuthConfig, ServiceConnectionConfig};

/// Which engine a reference endpoint runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceKind {
    /// Apache Jena Fuseki dataset URL, e.g. `http://host:3030/ds`.
    Fuseki,
    /// GraphDB / RDF4J repository URL, e.g. `http://host:7200/repositories/repo`.
    Graphdb,
    /// QLever server URL, e.g. `http://host:7001`.
    Qlever,
}

impl ReferenceKind {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "fuseki" => Ok(Self::Fuseki),
            "graphdb" | "rdf4j" => Ok(Self::Graphdb),
            "qlever" => Ok(Self::Qlever),
            other => Err(format!(
                "unsupported reference kind '{other}' (expected fuseki, graphdb or qlever)"
            )),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fuseki => "Fuseki",
            Self::Graphdb => "GraphDB",
            Self::Qlever => "QLever",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointLayout {
    Nrese,
    Reference(ReferenceKind),
}

pub struct ServiceTarget {
    pub label: &'static str,
    pub base_url: String,
    pub layout: EndpointLayout,
    pub basic_auth: Option<BasicAuthConfig>,
}

impl ServiceTarget {
    pub fn nrese(config: ServiceConnectionConfig) -> Self {
        Self::with_layout("NRESE", EndpointLayout::Nrese, config)
    }

    pub fn reference(kind: ReferenceKind, config: ServiceConnectionConfig) -> Self {
        Self::with_layout(kind.label(), EndpointLayout::Reference(kind), config)
    }

    fn with_layout(
        label: &'static str,
        layout: EndpointLayout,
        config: ServiceConnectionConfig,
    ) -> Self {
        Self {
            label,
            base_url: config.base_url,
            layout,
            basic_auth: config.basic_auth,
        }
    }

    pub fn query_endpoint(&self) -> String {
        self.layout.query_endpoint(&self.base_url)
    }

    pub fn update_endpoint(&self) -> String {
        self.layout.update_endpoint(&self.base_url)
    }

    /// Graph Store endpoint without a graph selector.
    pub fn data_endpoint_base(&self) -> String {
        self.layout.data_endpoint_base(&self.base_url)
    }
}

impl EndpointLayout {
    pub fn query_endpoint(self, base_url: &str) -> String {
        match self {
            Self::Nrese => join_url(base_url, "/dataset/query"),
            Self::Reference(ReferenceKind::Fuseki) => join_url(base_url, "/query"),
            Self::Reference(ReferenceKind::Graphdb | ReferenceKind::Qlever) => {
                base_url.trim_end_matches('/').to_owned()
            }
        }
    }

    pub fn update_endpoint(self, base_url: &str) -> String {
        match self {
            Self::Nrese => join_url(base_url, "/dataset/update"),
            Self::Reference(ReferenceKind::Fuseki) => join_url(base_url, "/update"),
            Self::Reference(ReferenceKind::Graphdb) => join_url(base_url, "/statements"),
            Self::Reference(ReferenceKind::Qlever) => base_url.trim_end_matches('/').to_owned(),
        }
    }

    /// QLever serves the Graph Store Protocol on its root path in recent versions.
    pub fn data_endpoint_base(self, base_url: &str) -> String {
        match self {
            Self::Nrese => join_url(base_url, "/dataset/data"),
            Self::Reference(ReferenceKind::Fuseki) => join_url(base_url, "/data"),
            Self::Reference(ReferenceKind::Graphdb) => join_url(base_url, "/rdf-graphs/service"),
            Self::Reference(ReferenceKind::Qlever) => join_url(base_url, "/"),
        }
    }
}

fn join_url(base_url: &str, suffix: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), suffix)
}

#[cfg(test)]
mod tests {
    use crate::model::ServiceConnectionConfig;

    use super::{ReferenceKind, ServiceTarget};

    #[test]
    fn nrese_layout_builds_dataset_endpoints() {
        let target = ServiceTarget::nrese(ServiceConnectionConfig::new("http://127.0.0.1:8080/"));
        assert_eq!(
            target.query_endpoint(),
            "http://127.0.0.1:8080/dataset/query"
        );
        assert_eq!(
            target.update_endpoint(),
            "http://127.0.0.1:8080/dataset/update"
        );
        assert_eq!(
            target.data_endpoint_base(),
            "http://127.0.0.1:8080/dataset/data"
        );
    }

    #[test]
    fn reference_layouts_follow_each_engine() {
        let fuseki = ServiceTarget::reference(
            ReferenceKind::Fuseki,
            ServiceConnectionConfig::new("http://h:3030/ds"),
        );
        assert_eq!(fuseki.query_endpoint(), "http://h:3030/ds/query");
        assert_eq!(fuseki.data_endpoint_base(), "http://h:3030/ds/data");

        let graphdb = ServiceTarget::reference(
            ReferenceKind::Graphdb,
            ServiceConnectionConfig::new("http://h:7200/repositories/r"),
        );
        assert_eq!(graphdb.query_endpoint(), "http://h:7200/repositories/r");
        assert_eq!(
            graphdb.update_endpoint(),
            "http://h:7200/repositories/r/statements"
        );
        assert_eq!(
            graphdb.data_endpoint_base(),
            "http://h:7200/repositories/r/rdf-graphs/service"
        );
        assert_eq!(graphdb.label, "GraphDB");

        let qlever = ServiceTarget::reference(
            ReferenceKind::Qlever,
            ServiceConnectionConfig::new("http://h:7001/"),
        );
        assert_eq!(qlever.query_endpoint(), "http://h:7001");
        assert_eq!(qlever.update_endpoint(), "http://h:7001");
    }

    #[test]
    fn reference_kind_parsing_is_strict() {
        assert_eq!(
            ReferenceKind::parse("GraphDB").unwrap(),
            ReferenceKind::Graphdb
        );
        assert!(ReferenceKind::parse("blazegraph").is_err());
    }
}
