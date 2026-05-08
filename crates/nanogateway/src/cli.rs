use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nanogateway")]
pub struct Args {
    /// Path to a TOML config file (overrides built-in defaults)
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Address to listen on for the public proxy (e.g. "0.0.0.0:3000")
    #[arg(long, default_value = "0.0.0.0:3000")]
    pub bind_address: SocketAddr,

    /// Address to listen on for the admin REST API (e.g. "0.0.0.0:3001").
    /// Only bound when `[auth] enabled = true` — otherwise the admin
    /// surface is not exposed at all.
    #[arg(long, default_value = "0.0.0.0:3001")]
    pub admin_bind_address: SocketAddr,
}
