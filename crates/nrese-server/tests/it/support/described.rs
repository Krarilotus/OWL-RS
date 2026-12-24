//! Every answer a tested server gives is one its OpenAPI description lists: [`build_app`]
//! serves the product's app and compares each answer's route, method, status and media type
//! with the description. An answer that isn't described fails the test that got it; on an app
//! served on a socket, it closes the connection.
//!
//! Not compared: response bodies, and servers started as a process of their own.

use std::sync::OnceLock;

use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use nrese_server::AppState;
use serde_json::Value;
use utoipa::OpenApi;

/// Routes the description leaves out: a path, or with a `/` at its end every path under it.
/// It describes the engine API (`/api/v1`); these are:
const NOT_DESCRIBED: [&str; 13] = [
    // the RDF4J REST protocol and GraphDB's repository calls, described by those projects;
    "/protocol",
    "/repositories",
    "/repositories/",
    "/rest/",
    // pages for a browser;
    "/",
    "/console",
    "/console/",
    "/ops",
    "/ui",
    // what a supervisor or a metrics collector reads (docs/ops/http-api.md).
    "/healthz",
    "/readyz",
    "/version",
    "/metrics",
];

/// The operator routes of earlier releases, and the engine API's routes with their handlers.
const EARLIER: [(&str, &str); 8] = [
    ("capabilities", "capabilities"),
    ("health/extended", "health"),
    ("diagnostics/runtime", "diagnostics"),
    ("diagnostics/reasoning", "repositories/{id}/reasoning"),
    ("dataset/summary", "repositories/{id}/summary"),
    ("admin/dataset/backup", "repositories/{id}/backup"),
    ("admin/dataset/restore", "repositories/{id}/restore"),
    ("admin/dataset/image", "repositories/{id}/image"),
];

/// The header that says whether an answer is complete: the one a client must not miss, so
/// the description lists it wherever it is sent.
const COMPLETENESS: &str = "NRESE-Completeness";

/// The product's app, each of its answers compared with the description.
pub fn build_app(state: AppState) -> Router {
    nrese_server::build_app(state).layer(axum::middleware::from_fn(compare))
}

async fn compare(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().cloned();
    let response = next.run(request).await;
    // Without a route, the answer is the router's own 404.
    if let Some(route) = route {
        let media = response.headers().get(header::CONTENT_TYPE);
        let media = media.map(|value| value.to_str().expect("a media type is ASCII"));
        let media = media.map(|value| value.split(';').next().unwrap_or_default().trim());
        let told = response.headers().contains_key(COMPLETENESS);
        if let Err(finding) = described(&method, route.as_str(), response.status(), media, told) {
            panic!("{finding}");
        }
    }
    response
}

/// The path that describes `route`: its own, or for a route that serves the default
/// repository or clients of an earlier release, the engine API's route with the same handler.
fn described_path(route: &str) -> String {
    let repository = "/api/v1/repositories/{id}";
    if route == "/dataset" {
        return format!("{repository}/sparql");
    }
    if let Some(capability) = route.strip_prefix("/dataset/") {
        return format!("{repository}/{capability}");
    }
    if let Some(ai) = route.strip_prefix("/api/ai/") {
        return format!("/api/v1/ai/{ai}");
    }
    let earlier = route.strip_prefix("/ops/api/");
    let earlier = earlier.and_then(|old| EARLIER.iter().find(|(from, _)| *from == old));
    earlier.map_or_else(|| route.to_owned(), |(_, to)| format!("/api/v1/{to}"))
}

fn description() -> &'static Value {
    static DESCRIPTION: OnceLock<Value> = OnceLock::new();
    DESCRIPTION.get_or_init(|| {
        let description = nrese_server::http::openapi::ApiDoc::openapi();
        serde_json::to_value(description).expect("the description is JSON")
    })
}

/// Whether `body`, a 200's JSON to `method` (`get`) on the described `path`, has the form the
/// description gives it: every required member, none it doesn't name, each of its type.
pub fn body_is_as_described(method: &str, path: &str, body: &Value) -> bool {
    let answer = &description()["paths"][path][method]["responses"]["200"];
    fits(&answer["content"]["application/json"]["schema"], body)
}

fn fits(schema: &Value, body: &Value) -> bool {
    if let Some(to) = schema["$ref"].as_str() {
        let named = description().pointer(to.trim_start_matches('#'));
        return fits(named.expect("a reference names a schema"), body);
    }
    if let Some(forms) = schema["oneOf"].as_array() {
        return forms.iter().filter(|form| fits(form, body)).count() == 1;
    }
    let is = |kind: &str| match &schema["type"] {
        Value::Array(kinds) => kinds.iter().any(|one| one == kind),
        one => one == kind,
    };
    match body {
        Value::Null => is("null"),
        Value::Bool(_) => is("boolean"),
        Value::Number(number) => is("integer") && (number.is_u64() || number.is_i64()),
        Value::String(_) => is("string"),
        Value::Array(items) => is("array") && items.iter().all(|item| fits(&schema["items"], item)),
        Value::Object(members) => {
            let mut required = schema["required"].as_array().into_iter().flatten();
            let member = |name: &String| schema["properties"].get(name);
            is("object")
                && required.all(|name| members.contains_key(name.as_str().unwrap_or_default()))
                && (members.iter())
                    .all(|(name, value)| member(name).is_some_and(|s| fits(s, value)))
        }
    }
}

/// Whether the description lists an answer of `status` as `media` to `method` on `route`, with
/// [`COMPLETENESS`] if the answer `told` it; if not, what is missing.
fn described(
    method: &Method,
    route: &str,
    status: StatusCode,
    media: Option<&str>,
    told: bool,
) -> Result<(), String> {
    let description = description();
    let path = described_path(route);
    let answer = format!("{method} {route}: {status} as {media:?}");
    let Some(item) = description["paths"].get(&path) else {
        let left_out = NOT_DESCRIBED.iter().any(|root| {
            path == *root || (*root != "/" && root.ends_with('/') && path.starts_with(root))
        });
        return match left_out {
            true => Ok(()),
            false => Err(format!("{answer}: {path} is not described")),
        };
    };
    // The router answers HEAD by GET where the route has no HEAD of its own.
    let own = item.get(method.as_str().to_lowercase());
    let head = *method == Method::HEAD;
    let Some(operation) = own.or_else(|| item.get("get").filter(|_| head)) else {
        // A method the route doesn't take is refused, after the login where the route asks one.
        return match status {
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::UNAUTHORIZED => Ok(()),
            _ => Err(format!("{answer}: the method is not described")),
        };
    };
    let Some(listed) = operation["responses"].get(status.as_str()) else {
        return Err(format!("{answer}: the status is not described"));
    };
    let reference = listed["$ref"].as_str().and_then(|to| to.strip_prefix('#'));
    let listed = reference.map_or(Some(listed), |to| description.pointer(to));
    let listed = listed.expect("a reference names a component");
    if told && listed["headers"].get(COMPLETENESS).is_none() {
        return Err(format!("{answer}: {COMPLETENESS} is not described"));
    }
    let listed = listed["content"].as_object();
    match media {
        Some(media) if listed.is_some_and(|content| content.contains_key(media)) => Ok(()),
        // An answer to HEAD may leave out what the body would be (RFC 9110 §9.3.2).
        None if head || listed.is_none_or(serde_json::Map::is_empty) => Ok(()),
        // An error to HEAD has no body, so no client reads one by the type it names.
        Some(_) if head && !status.is_success() => Ok(()),
        _ => Err(format!(
            "{answer}: the media type is not described; listed: {:?}",
            listed.map(|content| content.keys().collect::<Vec<_>>())
        )),
    }
}
