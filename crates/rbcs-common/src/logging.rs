//! Logging setup shared by the RBCS binaries.
//!
//! Logging is based on [`tracing`]. The verbosity can be controlled with the
//! `RUST_LOG` environment variable using the usual `tracing` filter syntax
//! (`RUST_LOG=rbcs_server=debug,info`); when unset, `info` is used.

use tracing_subscriber::EnvFilter;

/// Initializes the global tracing subscriber.
///
/// Must be called once at process startup; later calls are ignored.
pub fn init_logging(default_filter: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .try_init();
}
