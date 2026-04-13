mod cli;

use clap::Parser;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let args = cli::Args::parse();

    let config = match args.config {
        Some(path) => match nanogateway_config::Config::from_file(&path) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("{e}");
                return ExitCode::FAILURE;
            }
        },
        None => nanogateway_config::Config::default(),
    };

    // TODO: remove this debug print once the gateway is functional
    tracing::debug!("{config:#?}");
    ExitCode::SUCCESS
}
