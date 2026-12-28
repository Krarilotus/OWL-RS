//! The packaging files stay in step with what they package.

use std::path::Path;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The image is built with the compiler `rust-toolchain.toml` pins.
#[test]
fn checkout_the_image_builds_with_the_pinned_toolchain() {
    let toolchain = read("rust-toolchain.toml");
    let pinned = toolchain
        .lines()
        .find_map(|line| line.strip_prefix("channel = "))
        .expect("a channel")
        .trim_matches('"');
    let dockerfile = read("Dockerfile");
    let image = dockerfile
        .lines()
        .find_map(|line| line.strip_prefix("ARG RUST_VERSION="))
        .expect("ARG RUST_VERSION");
    assert_eq!(
        image, pinned,
        "bump the Dockerfile's RUST_VERSION with rust-toolchain.toml"
    );
}

/// The image's build stage takes the source revision as a build argument
/// (`--build-arg NRESE_BUILD_REVISION=…`, empty by default) before it runs `cargo build`, so
/// the build's environment carries it to the server, which names it on `/version`.
#[test]
fn checkout_the_image_build_hands_its_revision_to_cargo() {
    let dockerfile = read("Dockerfile");
    let lines: Vec<&str> = dockerfile.lines().map(str::trim).collect();
    let stage = lines
        .iter()
        .position(|line| line.starts_with("FROM ") && line.ends_with(" AS build"))
        .expect("the build stage");
    let end = lines[stage + 1..]
        .iter()
        .position(|line| line.starts_with("FROM "))
        .map_or(lines.len(), |next| stage + 1 + next);
    let build = &lines[stage..end];
    let argument = build
        .iter()
        .position(|line| *line == "ARG NRESE_BUILD_REVISION=");
    let cargo = build
        .iter()
        .position(|line| line.contains("cargo build"))
        .expect("the cargo build");
    assert!(
        argument.is_some_and(|argument| argument < cargo),
        "the build stage declares `ARG NRESE_BUILD_REVISION=` before its cargo build"
    );
}

/// The compose file for ResearchSpace points it at an endpoint the server has, and sets
/// the default graph ResearchSpace needs.
#[test]
fn checkout_the_researchspace_setup_uses_the_combined_endpoint() {
    let compose = read("ops/researchspace/docker-compose.yml");
    assert!(compose.contains("sparqlEndpoint=http://nrese:8080/dataset/sparql"));
    assert!(compose.contains("NRESE_DEFAULT_GRAPH: union"));
}
