use anyhow::Result;
use clap::Parser;

use lmforge::{cli, config, logging};

#[tokio::main]
async fn main() -> Result<()> {
    let args = cli::Cli::parse();

    // The config says what to log and where, so it comes first.
    let config = config::load(&args)?;
    logging::init(&args, &config)?;

    // Dispatch to subcommand
    cli::dispatch(args, config).await
}
