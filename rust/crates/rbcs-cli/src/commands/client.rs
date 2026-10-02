//! `rbcs client` commands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use bytes::Bytes;
use clap::{Args, Subcommand};
use rand::Rng as _;
use sha2::Digest as _;

use rbcs_api::CacheValueMetadata;
use rbcs_client::Client;
use rbcs_common::config::{ClientConfig, client_config_path};

#[derive(Args, Debug)]
pub struct ClientArgs {
    /// Path to the client configuration file.
    #[arg(short, long, value_name = "CONFIGURATION_FILE")]
    pub configuration: Option<PathBuf>,

    /// Name of the client profile to use.
    #[arg(short, long, value_name = "PROFILE")]
    pub profile: Option<String>,

    #[command(subcommand)]
    pub command: Option<ClientCommand>,
}

#[derive(Subcommand, Debug)]
pub enum ClientCommand {
    /// Fetch a value from the cache with the specified key.
    Get(GetArgs),
    /// Add or replace a value in the cache.
    Put(PutArgs),
    /// Check server health.
    Health,
    /// Run a load test against the server.
    Benchmark(BenchmarkArgs),
}

#[derive(Args, Debug)]
pub struct GetArgs {
    /// The key of the value to fetch.
    #[arg(short, long, value_name = "KEY", default_value = "")]
    pub key: String,

    /// File where the retrieved value is written (defaults to stdout).
    #[arg(short, long, value_name = "VALUE_FILE")]
    pub value: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct PutArgs {
    /// The key for the new value, derived from the content when omitted.
    #[arg(short, long, value_name = "KEY")]
    pub key: Option<String>,

    /// Serve the file inline in browsers instead of downloading it.
    #[arg(short, long)]
    pub inline: bool,

    /// MIME type of the file, detected from the file name when omitted.
    #[arg(short = 't', long = "type", value_name = "MIME_TYPE")]
    pub mime_type: Option<String>,

    /// File containing the value to add (defaults to stdin).
    #[arg(short, long, value_name = "VALUE_FILE")]
    pub value: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct BenchmarkArgs {
    /// Total number of elements to insert.
    #[arg(short, long, value_name = "NUMBER_OF_ENTRIES", default_value_t = 1000)]
    pub entries: usize,

    /// Size of each cache value in bytes.
    #[arg(short, long, value_name = "SIZE", default_value_t = 0x1000)]
    pub size: usize,

    /// Insert completely random byte values.
    #[arg(short, long)]
    pub random: bool,
}

pub async fn run(args: ClientArgs) -> anyhow::Result<()> {
    let configuration_file = client_config_path(args.configuration);
    if !configuration_file.exists() {
        bail!(
            "client configuration file '{}' does not exist",
            configuration_file.display()
        );
    }
    let configuration = ClientConfig::load(&configuration_file)?;
    let Some(command) = args.command else {
        println!("Available profiles:");
        for name in configuration.profiles.keys() {
            println!("{name}");
        }
        return Ok(());
    };
    let Some(profile_name) = args.profile else {
        bail!("a profile name must be specified using the '-p' command line parameter");
    };
    let profile = configuration.profile(&profile_name)?;
    let client = Client::new(profile)?;
    match command {
        ClientCommand::Get(args) => get(&client, args).await,
        ClientCommand::Put(args) => put(&client, args).await,
        ClientCommand::Health => health(&client).await,
        ClientCommand::Benchmark(args) => benchmark(&client, profile.max_connections, args).await,
    }
}

async fn get(client: &Client, args: GetArgs) -> anyhow::Result<()> {
    match client.get(&args.key).await {
        Ok(Some(value)) => {
            match args.value {
                Some(path) => std::fs::write(&path, &value)
                    .with_context(|| format!("failed to write '{}'", path.display()))?,
                None => {
                    use std::io::Write as _;
                    std::io::stdout().write_all(&value)?;
                }
            }
            Ok(())
        }
        Ok(None) => bail!("no value found for key '{}'", args.key),
        Err(error) => Err(error.into()),
    }
}

async fn put(client: &Client, args: PutArgs) -> anyhow::Result<()> {
    let (content, mime_type, content_disposition, key) = match &args.value {
        Some(path) => {
            let content = std::fs::read(path)
                .with_context(|| format!("failed to read '{}'", path.display()))?;
            let mime_type = args
                .mime_type
                .clone()
                .or_else(|| mime_guess::from_path(path).first_raw().map(str::to_string));
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let content_disposition = if args.inline {
                "inline".to_string()
            } else {
                format!("attachment; filename=\"{file_name}\"")
            };
            let key = match &args.key {
                Some(key) => key.clone(),
                None => derive_key_from_content(&content),
            };
            (content, mime_type, Some(content_disposition), key)
        }
        None => {
            use std::io::Read as _;
            let mut content = Vec::new();
            std::io::stdin().read_to_end(&mut content)?;
            let content_disposition = args.inline.then(|| "inline".to_string());
            let key = args.key.clone().unwrap_or_else(random_key);
            (content, args.mime_type.clone(), content_disposition, key)
        }
    };
    let metadata = CacheValueMetadata::new(content_disposition, mime_type);
    client.put(&key, Bytes::from(content), &metadata).await?;
    let url = client.base_url().join(&key)?;
    println!("{url}");
    Ok(())
}

async fn health(client: &Client) -> anyhow::Result<()> {
    let mut nonce = vec![0u8; 0xa0];
    rand::rng().fill(&mut nonce[..]);
    let response = client.health_check(&nonce).await?;
    if response.len() < nonce.len() {
        bail!("empty or truncated response from the server");
    }
    let tail = &response[response.len() - nonce.len()..];
    if tail != nonce.as_slice() {
        bail!("server nonce does not match");
    }
    println!("OK");
    Ok(())
}

async fn benchmark(
    client: &Client,
    max_connections: usize,
    args: BenchmarkArgs,
) -> anyhow::Result<()> {
    let concurrency = max_connections.saturating_mul(5).max(1);
    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(args.entries);
    for _ in 0..args.entries {
        let mut key_bytes = [0u8; 16];
        rand::rng().fill(&mut key_bytes);
        let key = hex(&key_bytes);
        let value = if args.random {
            let mut value = vec![0u8; args.size];
            rand::rng().fill(&mut value[..]);
            value
        } else {
            let byte = rand::rng().random::<u8>();
            vec![byte; args.size]
        };
        entries.push((key, value));
    }

    println!("Starting insertion");
    let start = Instant::now();
    for chunk in entries.chunks(concurrency) {
        let futures = chunk.iter().map(|(key, value)| {
            let key = key.clone();
            let value = value.clone();
            async move {
                client
                    .put(&key, Bytes::from(value), &CacheValueMetadata::default())
                    .await
                    .map(|()| key)
            }
        });
        for result in futures_util::future::join_all(futures).await {
            result.map_err(|error| anyhow::anyhow!("insertion failed: {error}"))?;
        }
    }
    let elapsed = start.elapsed();
    println!("Insertion rate: {:.2} ops/s", rate(args.entries, elapsed));
    println!("Inserted {} entries", entries.len());

    println!("Starting retrieval");
    let start = Instant::now();
    let mut errors = 0usize;
    for chunk in entries.chunks(concurrency) {
        let futures = chunk.iter().map(|(key, expected)| {
            let key = key.clone();
            let expected = expected.clone();
            async move {
                match client.get(&key).await {
                    Ok(Some(value)) if value.as_ref() == expected.as_slice() => Ok(()),
                    Ok(Some(_)) => Err(format!("value mismatch for key '{key}'")),
                    Ok(None) => Err(format!("missing entry for key '{key}'")),
                    Err(error) => Err(format!("request failed for key '{key}': {error}")),
                }
            }
        });
        for result in futures_util::future::join_all(futures).await {
            if let Err(message) = result {
                errors += 1;
                eprintln!("{message}");
            }
        }
    }
    let elapsed = start.elapsed();
    let success_rate = (entries.len() - errors) as f64 / entries.len().max(1) as f64;
    println!(
        "Successfully retrieved {}/{} ({:.1}%)",
        entries.len() - errors,
        entries.len(),
        success_rate * 100.0
    );
    println!("Retrieval rate: {:.2} ops/s", rate(entries.len(), elapsed));
    Ok(())
}

fn rate(operations: usize, elapsed: Duration) -> f64 {
    operations as f64 / elapsed.as_secs_f64().max(f64::EPSILON)
}

/// Derives a stable UUID-shaped key from the content, like the original
/// client: MD5 of the SHA-512 digest, with the UUID version and variant bits
/// set.
fn derive_key_from_content(content: &[u8]) -> String {
    let digest = sha2::Sha512::digest(content);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&md5::Md5::digest(digest));
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format_uuid(&bytes)
}

fn random_key() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format_uuid(&bytes)
}

fn format_uuid(bytes: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(result, "{byte:02x}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_keys_are_stable_and_uuid_shaped() {
        let first = derive_key_from_content(b"hello");
        let second = derive_key_from_content(b"hello");
        assert_eq!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(&first[14..15], "3");
        assert_ne!(first, derive_key_from_content(b"world"));
    }

    #[test]
    fn random_keys_are_unique() {
        assert_ne!(random_key(), random_key());
        assert_eq!(&random_key()[14..15], "4");
    }
}
