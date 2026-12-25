pub mod access;
pub mod ai;
pub mod app;
pub mod auth;
pub mod config;
pub mod error;
pub mod federation;
pub mod http;
pub mod policy;
mod rate_limit;
mod reject_view;
pub mod replication;
pub mod repositories;
pub mod repository_config;
mod runtime_posture;
pub mod state;
pub mod threads;

pub use app::build_app;
pub use config::{
    CliCommand, CliConfig, ConvertCommand, LoadCommand, PrintQueryCommand, QueryCommand,
    ServerConfig,
};
pub use runtime_posture::DeploymentPosture;
pub use state::AppState;

/// The source revision the build was given (`NRESE_BUILD_REVISION` in the build's
/// environment, e.g. the Dockerfile's build argument), trimmed; `None` without one or for
/// an empty one. Never guessed: nothing asks git at build time.
pub fn build_revision() -> Option<&'static str> {
    option_env!("NRESE_BUILD_REVISION")
        .map(str::trim)
        .filter(|revision| !revision.is_empty())
}
