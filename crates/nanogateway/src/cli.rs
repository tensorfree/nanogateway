use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nanogateway")]
pub struct Args {
    /// Path to a TOML config file (overrides built-in defaults)
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Address to listen on for the public proxy (e.g. "[::]:3000")
    #[arg(long, default_value = "[::]:3000")]
    pub bind_address: SocketAddr,

    /// Address to listen on for the admin REST API (e.g. "[::]:3001").
    /// Always bound. Serves an unauthenticated `/metrics` regardless of
    /// auth config, plus the auth-gated `/v1/api_keys/*` routes when
    /// `NANOGATEWAY_ADMIN_API_KEY` and `NANOGATEWAY_POSTGRES_URL` are
    /// both set (independent of `auth.required`).
    #[arg(long, default_value = "[::]:3001")]
    pub admin_bind_address: SocketAddr,
}
