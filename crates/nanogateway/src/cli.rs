use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nanogateway")]
pub struct Args {
    /// Path to a TOML config file (overrides built-in defaults)
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Address to listen on (e.g. "0.0.0.0:3000")
    #[arg(long, default_value = "0.0.0.0:3000")]
    pub bind_address: SocketAddr,
}
