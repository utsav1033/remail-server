//! `remail-server`: starts the SMTP and IMAP listeners.

use std::path::PathBuf;

use clap::Parser;
use remail_server::Server;
use remail_server::config::Config;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// TOML config file (see config/remail.toml). Defaults are used if omitted.
    #[arg(short, long)]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Log level from RUST_LOG, e.g. RUST_LOG=debug. Defaults to info.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let config = Config::load(args.config.as_deref())?;
    let server = Server::bind(config).await?;

    tokio::select! {
        () = server.run() => {}
        () = shutdown_signal() => tracing::info!("shutting down"),
    }
    Ok(())
}

/// Ctrl-C, or SIGTERM (what `docker stop` sends). Inside a container the
/// server is PID 1, which ignores SIGTERM unless it handles it explicitly.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("installing SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
