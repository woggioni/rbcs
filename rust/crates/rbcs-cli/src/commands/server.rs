//! `rbcs server` command.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use clap::Args;
use tracing::{debug, info};

use rbcs_common::config::{ServerConfig, default_server_config, server_config_path};
use rbcs_server::Server;

#[derive(Args, Debug)]
pub struct ServerArgs {
    /// Read the configuration from this file.
    #[arg(short, long, value_name = "CONFIG_FILE")]
    pub config_file: Option<PathBuf>,

    /// Exit after the specified time (e.g. "30s", "5m").
    #[arg(short, long, value_name = "TIMEOUT", value_parser = super::super::parse_duration)]
    pub timeout: Option<Duration>,
}

pub async fn run(args: ServerArgs) -> anyhow::Result<()> {
    let config_file = server_config_path(args.config_file);
    if !config_file.exists() {
        if let Some(parent) = config_file.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create configuration directory '{}'",
                    parent.display()
                )
            })?;
        }
        info!(
            "Creating default configuration file at '{}'",
            config_file.display()
        );
        let default = default_server_config();
        std::fs::write(&config_file, default.to_toml_string()?)
            .with_context(|| format!("failed to write '{}'", config_file.display()))?;
    }
    debug!("Using configuration file '{}'", config_file.display());
    let config = ServerConfig::load(&config_file)?;
    debug!("Server configuration:\n{}", config.to_toml_string()?);

    let server = Server::new(config);
    let handle = server.run().await?;

    match args.timeout {
        Some(timeout) => {
            tokio::select! {
                _ = shutdown_signal() => info!("Received shutdown signal"),
                _ = tokio::time::sleep(timeout) => info!("Timeout reached, shutting down"),
            }
        }
        None => {
            shutdown_signal().await;
            info!("Received shutdown signal");
        }
    }
    handle.shutdown().await?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
