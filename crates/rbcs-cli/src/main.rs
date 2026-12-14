use std::time::Duration;

use clap::{Parser, Subcommand};

mod commands;

/// Remote Build Cache Server.
#[derive(Parser, Debug)]
#[command(name = "rbcs", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the RBCS server.
    Server(commands::server::ServerArgs),
    /// Generate a password hash to be added to the configuration file.
    Password(commands::password::PasswordArgs),
    /// RBCS client commands.
    Client(commands::client::ClientArgs),
}

fn parse_duration(input: &str) -> Result<Duration, String> {
    humantime::parse_duration(input).map_err(|error| error.to_string())
}

fn main() -> anyhow::Result<()> {
    // Must precede the OTLP exporter, which builds an HTTP client.
    rbcs_common::tls::install_crypto_provider();
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // The OpenTelemetry batch exporter needs the tokio runtime context, so
    // logging is initialized after the runtime is created.
    let result = {
        let _guard = runtime.enter();
        #[cfg(feature = "otel")]
        rbcs_server_otel::init_logging("info");
        #[cfg(not(feature = "otel"))]
        rbcs_common::logging::init_logging("info");
        match cli.command {
            Command::Server(args) => runtime.block_on(commands::server::run(args)),
            Command::Password(args) => commands::password::run(args),
            Command::Client(args) => runtime.block_on(commands::client::run(args)),
        }
    };
    #[cfg(feature = "otel")]
    rbcs_server_otel::shutdown();
    result
}
