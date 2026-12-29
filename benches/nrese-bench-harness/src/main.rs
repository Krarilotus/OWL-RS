mod cli;
mod io;
mod layout;
mod model;
mod normalize;
mod querymix;
mod request;
mod scaling;

use std::env;

use anyhow::Result;

use crate::cli::parse_cli;
use crate::model::Command;

#[tokio::main]
async fn main() -> Result<()> {
    let cli = parse_cli(env::args().collect())?;

    match cli.command {
        Command::WriteScaling(config) => scaling::run_write_scaling(config).await,
        Command::Generate(config) => scaling::run_generate(&config),
        Command::QueryMix(config) => querymix::run_query_mix(&config).await.map(drop),
    }
}
