//! Shared configuration model and utility code for RBCS.
//!
//! This crate hosts everything that is used by more than one RBCS binary:
//!
//! * the TOML configuration schema ([`config`]) with validation and
//!   `${env:...}` interpolation
//! * CIDR helpers ([`cidr`])
//! * key digest algorithms ([`digest`])
//! * password hashing ([`password`])
//! * logging setup ([`logging`])
//! * byte-size parsing ([`bytesize`])
//! * connection pooling, value spooling and streamed reads for the remote
//!   cache backends ([`backend`])

pub mod backend;
pub mod bytesize;
pub mod cidr;
pub mod config;
pub mod digest;
pub mod error;
pub mod interpolate;
pub mod keys;
pub mod logging;
pub mod password;

pub use error::ConfigError;
