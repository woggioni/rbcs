//! Server lifecycle: binding, accepting connections and graceful shutdown.

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use hyper_util::server::graceful::{GracefulShutdown, Watcher};
use ipnet::IpNet;
use openssl::ssl::{Ssl, SslContext};
use openssl::x509::{X509, X509Ref};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_openssl::SslStream;
use tracing::{debug, info, warn};

use rbcs_common::ConfigError;
use rbcs_common::config::ServerConfig;

use crate::activity::{Activity, IdleTimeouts, MonitoredIo, idle_watchdog};
use crate::state::ConnectionInfo;
use crate::state::ServerState;
use crate::tls::{self, TlsError};
use crate::{cache, handler, proxy_protocol};

/// Maximum time to wait for in-flight connections during shutdown.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Minimum time allowed for a TLS handshake.
const MIN_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors raised while running the server.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Tls(#[from] TlsError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Cache(#[from] rbcs_api::CacheError),
    #[error("{0}")]
    Other(String),
}

/// The RBCS server.
pub struct Server {
    config: ServerConfig,
}

impl Server {
    pub fn new(config: ServerConfig) -> Self {
        Self { config }
    }

    /// Binds the listening socket and starts accepting connections.
    pub async fn run(self) -> Result<ServerHandle, ServerError> {
        let backend = cache::create_backend(&self.config.cache).await?;
        let state = Arc::new(ServerState::new(self.config.clone(), Arc::clone(&backend)));
        let tls = self
            .config
            .tls
            .as_ref()
            .map(tls::build_context)
            .transpose()?;
        let listener = bind(&self.config).await?;
        let local_addr = listener.local_addr()?;
        let timeouts = IdleTimeouts {
            read: self.config.connection.read_idle_timeout,
            write: self.config.connection.write_idle_timeout,
            all: self.config.connection.idle_timeout,
        };
        let proxy_protocol_enabled = self.config.bind.proxy_protocol;
        let trusted_proxies: Arc<Vec<IpNet>> = Arc::new(self.config.bind.trusted_proxies.clone());
        info!(
            address = %local_addr,
            path = state.prefix.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "/".to_string()),
            cache = state.config.cache.type_name(),
            tls = tls.is_some(),
            "RBCS server is listening"
        );
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let join = tokio::spawn(async move {
            let graceful = GracefulShutdown::new();
            loop {
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, peer)) => {
                                debug!(%peer, "accepted connection");
                                let watcher = graceful.watcher();
                                let state = Arc::clone(&state);
                                let tls = tls.clone();
                                let trusted_proxies = Arc::clone(&trusted_proxies);
                                tokio::spawn(async move {
                                    let connection = serve_connection(
                                        stream, peer, tls, timeouts,
                                        proxy_protocol_enabled, trusted_proxies,
                                    ).await;
                                    match connection {
                                        Ok(Some((io, info, activity))) => {
                                            if let Err(error) = watch_connection(io, info, state, watcher, activity, timeouts).await {
                                                debug!(%peer, "connection closed: {error}");
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(error) => debug!(%peer, "connection failed: {error}"),
                                    }
                                });
                            }
                            Err(error) => {
                                warn!("failed to accept connection: {error}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
            if tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, graceful.shutdown())
                .await
                .is_err()
            {
                warn!("timed out while waiting for connections to shut down");
            }
            backend.close().await?;
            Ok::<(), ServerError>(())
        });
        Ok(ServerHandle {
            local_addr,
            stop: stop_tx,
            join: Some(join),
        })
    }
}

/// Handle to a running server.
pub struct ServerHandle {
    local_addr: SocketAddr,
    stop: watch::Sender<bool>,
    join: Option<JoinHandle<Result<(), ServerError>>>,
}

impl ServerHandle {
    /// Address the server is bound to, useful when port 0 was requested.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Waits for the server task to finish on its own.
    pub async fn wait(&mut self) -> Result<(), ServerError> {
        match self.join.as_mut() {
            Some(join) => join
                .await
                .map_err(|error| ServerError::Other(format!("server task failed: {error}")))?,
            None => Ok(()),
        }
    }

    /// Stops accepting connections, waits for in-flight requests and releases
    /// the cache backend.
    pub async fn shutdown(mut self) -> Result<(), ServerError> {
        let _ = self.stop.send(true);
        self.wait().await?;
        info!("RBCS server has been gracefully shut down");
        Ok(())
    }
}

type PreparedConnection = (Box<dyn AsyncStream>, ConnectionInfo, Arc<Activity>);

/// Trait alias for the boxed connection stream passed to hyper.
trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

/// Performs proxy-protocol and TLS handling, returning the stream ready to be
/// served and its connection information.
async fn serve_connection(
    mut stream: TcpStream,
    mut peer: SocketAddr,
    tls: Option<SslContext>,
    timeouts: IdleTimeouts,
    proxy_protocol_enabled: bool,
    trusted_proxies: Arc<Vec<IpNet>>,
) -> Result<Option<PreparedConnection>, ServerError> {
    if proxy_protocol_enabled {
        match proxy_protocol::read_header(&mut stream, &trusted_proxies).await {
            Ok(Some(forwarded)) => peer = forwarded,
            Ok(None) => {}
            Err(error) => {
                // The client did not speak the proxy protocol; close.
                return Err(ServerError::Other(format!(
                    "invalid proxy protocol header: {error}"
                )));
            }
        }
    }
    let activity = Arc::new(Activity::new());
    let monitored = MonitoredIo::new(stream, Arc::clone(&activity));
    match tls {
        Some(context) => {
            let mut ssl = Ssl::new(&context)
                .map_err(|error| ServerError::Other(format!("TLS setup failed: {error}")))?;
            ssl.set_accept_state();
            let mut tls_stream = SslStream::new(ssl, monitored)
                .map_err(|error| ServerError::Other(format!("TLS setup failed: {error}")))?;
            let handshake_timeout = if timeouts.read.is_zero() {
                MIN_TLS_HANDSHAKE_TIMEOUT
            } else {
                timeouts.read.max(MIN_TLS_HANDSHAKE_TIMEOUT)
            };
            match tokio::time::timeout(handshake_timeout, Pin::new(&mut tls_stream).accept()).await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    return Err(ServerError::Other(format!("TLS handshake failed: {error}")));
                }
                Err(_) => {
                    return Err(ServerError::Other("TLS handshake timed out".to_string()));
                }
            }
            // Unlike on the client side, OpenSSL leaves the peer's own
            // certificate out of the chain it reports to a server.
            let client_cert = {
                let ssl = tls_stream.ssl();
                let mut chain: Vec<X509> = ssl.peer_certificate().into_iter().collect();
                if let Some(issuers) = ssl.peer_cert_chain() {
                    chain.extend(issuers.iter().map(X509Ref::to_owned));
                }
                if chain.is_empty() { None } else { Some(chain) }
            };
            let client_cert = client_cert
                .map(|chain| {
                    chain
                        .iter()
                        .map(|certificate| certificate.to_der())
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()
                .map_err(|error| {
                    ServerError::Other(format!("failed to encode client certificate: {error}"))
                })?;
            let info = ConnectionInfo {
                peer,
                client_cert,
                tls: true,
            };
            Ok(Some((Box::new(tls_stream), info, activity)))
        }
        None => {
            let info = ConnectionInfo {
                peer,
                client_cert: None,
                tls: false,
            };
            Ok(Some((Box::new(monitored), info, activity)))
        }
    }
}

/// Serves HTTP requests on an established connection, applying idle
/// timeouts.
async fn watch_connection(
    io: Box<dyn AsyncStream>,
    info: ConnectionInfo,
    state: Arc<ServerState>,
    watcher: Watcher,
    activity: Arc<Activity>,
    timeouts: IdleTimeouts,
) -> Result<(), ServerError> {
    let service_state = Arc::clone(&state);
    let info = Arc::new(info);
    let service = service_fn(move |request| {
        let state = Arc::clone(&service_state);
        let info = Arc::clone(&info);
        async move { Ok::<_, std::convert::Infallible>(handler::handle(state, request, &info).await) }
    });
    let connection = http1::Builder::new()
        .keep_alive(true)
        .serve_connection(TokioIo::new(io), service);
    let watched = watcher.watch(connection);
    if timeouts.is_enabled() {
        tokio::pin!(watched);
        tokio::select! {
            result = &mut watched => {
                result.map_err(|error| ServerError::Other(format!("connection error: {error}")))?;
            }
            _ = idle_watchdog(activity, timeouts) => {
                debug!("closing connection after idle timeout");
            }
        }
    } else {
        watched
            .await
            .map_err(|error| ServerError::Other(format!("connection error: {error}")))?;
    }
    Ok(())
}

async fn bind(config: &ServerConfig) -> Result<TcpListener, ServerError> {
    let host = config.bind.host.as_str();
    let port = config.bind.port;
    let address = match host.parse::<IpAddr>() {
        Ok(address) => SocketAddr::new(address, port),
        Err(_) => tokio::net::lookup_host((host, port))
            .await?
            .next()
            .ok_or_else(|| {
                ServerError::Other(format!("cannot resolve bind address '{host}:{port}'"))
            })?,
    };
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    let listener = socket.listen(config.bind.backlog)?;
    Ok(listener)
}
