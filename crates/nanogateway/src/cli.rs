use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nanogateway")]
pub struct Args {
    /// Path to a TOML config file (overrides built-in defaults)
    #[arg(long)]
    pub config: Option<PathBuf>,
}
