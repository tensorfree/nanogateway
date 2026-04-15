mod cli;
mod proxy;

use clap::Parser;
use pingora_core::server::Server;
use std::collections::HashSet;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = cli::Args::parse();

    let (config, user_specified_providers) = match args.config {
        Some(path) => match nanogateway_config::Config::from_file(&path) {
            Ok(loaded) => (loaded.config, loaded.user_specified_providers),
            Err(e) => {
                tracing::error!("{e}");
                return ExitCode::FAILURE;
            }
        },
        None => (nanogateway_config::Config::default(), HashSet::new()),
    };

    let mut server = match Server::new(None) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("failed to create server: {e}");
            return ExitCode::FAILURE;
        }
    };
    server.bootstrap();

    let gateway = match proxy::NanoGatewayProxy::new(config, &user_specified_providers) {
        Ok(g) => g,
        Err(errors) => {
            for e in &errors {
                tracing::error!("{e}");
            }
            return ExitCode::FAILURE;
        }
    };
    let mut proxy_service = pingora_proxy::http_proxy_service(&server.configuration, gateway);

    let bind_address = args.bind_address.to_string();

    #[cfg(not(feature = "e2e_tests"))]
    proxy_service.add_tcp(&bind_address);
    // In e2e tests, we enable `SO_REUSEPORT` so that the test harness can hold a socket
    // on the same port to avoid a TOCTOU race when discovering a free port.
    // See `tests/proxy.rs` for details.
    #[cfg(feature = "e2e_tests")]
    {
        let mut sock_opt = pingora_core::listeners::TcpSocketOptions::default();
        sock_opt.so_reuseport = Some(true);
        proxy_service.add_tcp_with_settings(&bind_address, sock_opt);
    }

    server.add_service(proxy_service);

    tracing::info!("listening on {bind_address}");
    server.run_forever();
}
