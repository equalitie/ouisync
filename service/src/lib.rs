pub mod any_entry;
pub mod ffi;
pub mod logger;
pub mod protocol;
pub mod transport;

mod async_counter;
mod config_keys;
mod config_migration;
mod config_store;
mod connection;
mod coop_rw_lock;
mod device_id;
mod dht;
mod error;
mod file;
mod futures_map;
mod metrics;
mod network;
mod repository;
mod socket;
mod state;
mod stream;
mod subscription;
mod tls;

#[cfg(test)]
mod test_utils;

pub use error::Error;

use config_store::{ConfigError, ConfigKey, ConfigStore};
use connection::Connection;
use futures_util::{StreamExt, future, stream::FuturesUnordered};
use ouisync_redact::Redacted;
use protocol::NetworkDefaults;
use state::State;
use std::{
    convert::Infallible,
    io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    fs, select,
    sync::watch,
    time::{self, Instant, MissedTickBehavior},
};
use transport::{
    AcceptedConnection, ClientError,
    local::{AcceptedLocalConnection, AuthKey, LocalEndpoint, LocalServer},
};

const REPOSITORY_EXPIRATION_POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
// Max time for a client to complete the connection setup (authentication for local clients, TLS and
// websocket handshake for remote ones).
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(10);

const LOCAL_ENDPOINT_NAME: &str = "local_endpoint";
// Don't use comments here so the file can be parsed as json.
const LOCAL_ENDPOINT_KEY: ConfigKey<LocalEndpoint> =
    ConfigKey::new(LOCAL_ENDPOINT_NAME, "").private();

pub struct Service {
    state: Arc<State>,
    // `None` between the local listener failing and `run` rebinding it.
    local_server: Option<LocalServer>,
    // The (resolved) endpoint the local listener is bound to. Kept separately so we can rebind to it
    // even while `local_server` is `None`, and so `local_endpoint()` never has to unwrap.
    local_endpoint: LocalEndpoint,
    connections: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send>>>,
    closed: watch::Sender<bool>,
}

impl Service {
    pub async fn init(
        config_dir: PathBuf,
        local_endpoint: Option<LocalEndpoint>,
    ) -> Result<Self, Error> {
        let config = ConfigStore::new(config_dir);

        config_migration::run(&config).await;

        let local_endpoint_entry = config.entry(LOCAL_ENDPOINT_KEY);
        let (local_endpoint, is_default) = if let Some(local_endpoint) = local_endpoint {
            (local_endpoint, false)
        } else {
            match local_endpoint_entry.get().await {
                Ok(value) => (value, false),
                Err(ConfigError::NotFound) => (default_service_endpoint(), true),
                Err(error) => return Err(error.into()),
            }
        };

        let local_endpoint = absolutize(local_endpoint, config.dir());

        let local_server = match LocalServer::bind(local_endpoint).await {
            Ok(local_server) => Ok(local_server),
            // The default unix socket path might be too long (e.g. inside a sandboxed app
            // container). Fall back to TCP in that case. Only do this for the default endpoint -
            // explicitly configured endpoint fails instead.
            //
            // NOTE: Too long path is reported as `InvalidInput` without any more specific
            // indication (the only other cause of `InvalidInput` is a path containing a null byte
            // which shouldn't happen here).
            Err(error) if is_default && error.kind() == io::ErrorKind::InvalidInput => {
                tracing::debug!(
                    ?error,
                    "failed to bind the default unix socket, falling back to TCP"
                );

                LocalServer::bind(default_service_tcp_endpoint()).await
            }
            Err(error) => Err(error),
        }
        .map_err(|error| match error.kind() {
            io::ErrorKind::AddrInUse => Error::ServiceAlreadyRunning,
            _ => Error::Bind(error),
        })?;

        // Write the endpoint back to the config. This is useful in these cases:
        //
        // 1. The TCP address might change - e.g, when the port was 0 or it was taken, a random port
        // will be used instead.
        //
        // 2. The local endpoint was given explicitly with the `local_endpoint` argument.
        //
        // In other cases it's unnecessary but harmless so we do it always for simplicity.
        local_endpoint_entry.set(local_server.endpoint()).await?;

        let resolved_endpoint = local_server.endpoint().clone();

        tracing::debug!(
            addr = %Redacted::new(local_server.endpoint().addr()),
            "local server listening"
        );

        let state = State::init(config).await?;
        let state = Arc::new(state);

        Ok(Self {
            state,
            local_server: Some(local_server),
            local_endpoint: resolved_endpoint,
            connections: FuturesUnordered::new(),
            closed: watch::Sender::new(false),
        })
    }

    /// Runs the service. The future returned from this function never completes (unless it errors)
    /// but it's safe to cancel and optionally restart any number of times.
    //
    // Note we are using `Infallible` for the `Ok` variant which reads a bit weird but it just means
    // the function never returns `Ok`. When `!` (the "never" type) is stabilized we should use
    // that instead.
    pub async fn run(&mut self) -> Result<Infallible, Error> {
        let mut repo_expiration_interval = time::interval(REPOSITORY_EXPIRATION_POLL_INTERVAL);
        repo_expiration_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        // Rebinding of the local listener in progress (see `rebind_local_server`). If `run` is
        // cancelled in the middle of it, the next `run` starts a new one.
        let mut local_rebind = None;

        loop {
            // If the local listener is gone (the accept arm below dropped it after a fatal error, or
            // a previous `run` was cancelled while rebinding it), start rebinding it. The rebind
            // runs concurrently with everything else below, so the existing connections keep being
            // served in the meantime.
            if self.local_server.is_none() && local_rebind.is_none() {
                local_rebind = Some(Box::pin(rebind_local_server(
                    self.local_endpoint.clone(),
                    &self.state.config,
                )));
            }

            select! {
                result = accept_local(self.local_server.as_ref()) => {
                    match result {
                        Ok(conn) => self.start_connection(AcceptedConnection::Local(conn)),
                        // The local listener's socket can be invalidated by the OS independently
                        // of anything we did (e.g. iOS tearing down a backgrounded app's sockets),
                        // and nothing else will ever recreate it. Drop the dead listener so the top
                        // of the loop starts rebinding it.
                        Err(error) => {
                            tracing::warn!(?error, "local server accept failed, rebinding");
                            self.local_server = None;
                        }
                    }
                }
                server = wait_for_rebind(local_rebind.as_mut()) => {
                    local_rebind = None;
                    self.local_endpoint = server.endpoint().clone();
                    self.local_server = Some(server);
                }
                result = self.state.remote_accept() => {
                    // The remote listener is only used on servers, where stopping the service is
                    // preferable to rebinding the listener: the failure gets noticed and the
                    // service restarted by whatever supervises it. Log it loudly, so the cause is
                    // clear from the log.
                    let conn = result.map_err(|error| {
                        let addr = self.state.session_get_remote_control_listener_addr();

                        tracing::error!(
                            ?error,
                            addr = ?addr.map(Redacted::new),
                            "remote control listener failed, stopping the service"
                        );

                        Error::Accept(error)
                    })?;
                    self.start_connection(AcceptedConnection::Remote(conn));
                }
                Some(_) = self.connections.next() => (),
                _ = repo_expiration_interval.tick() => {
                    self.state.delete_expired_repositories().await;
                }
            }
        }
    }

    pub async fn close(&mut self) {
        // Signal connections to close themselves
        self.closed.send(true).ok();

        // Wait for each connection to shutdown and close the state.
        future::join(
            self.state.close(),
            self.connections.by_ref().collect::<()>(),
        )
        .await;
    }

    pub fn local_endpoint(&self) -> &LocalEndpoint {
        &self.local_endpoint
    }

    pub fn store_dirs(&self) -> Vec<PathBuf> {
        self.state.store_dirs()
    }

    pub async fn set_store_dirs(&mut self, paths: Vec<PathBuf>) -> Result<(), Error> {
        self.state.session_set_store_dirs(paths).await
    }

    /// Initialize network according to the stored config.
    pub async fn init_network(&self) {
        self.state
            .session_init_network(NetworkDefaults {
                bind: vec![],
                port_forwarding_enabled: false,
                local_discovery_enabled: false,
            })
            .await
    }

    /// Enable or disable syncing for all currently open repos.
    pub async fn set_sync_enabled_all(&mut self, enabled: bool) -> Result<(), Error> {
        self.state.set_all_repositories_sync_enabled(enabled).await
    }

    pub fn enable_panic_monitor(&self) {
        self.state.enable_panic_monitor();
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// Initializes the service with the local server listening on a random loopback TCP port
    /// (regardless of the default transport on the current platform).
    #[cfg(test)]
    pub(crate) async fn init_tcp(config_dir: PathBuf) -> Self {
        let local_endpoint = LocalEndpoint::Tcp {
            addr: (Ipv4Addr::LOCALHOST, 0).into(),
            auth_key: AuthKey::random(),
        };

        Self::init(config_dir, Some(local_endpoint)).await.unwrap()
    }

    fn start_connection(&self, accepted: AcceptedConnection) {
        let state = self.state.clone();
        let mut closed_rx = self.closed.subscribe();

        let task = async move {
            // Don't let a client which never completes the setup hold the connection (and block
            // `close`) forever.
            let result = select! {
                result = time::timeout(FINALIZE_TIMEOUT, accepted.finalize()) => result,
                _ = closed_rx.wait_for(|closed| *closed) => return,
            };

            let Some((reader, writer)) = result.unwrap_or_else(|_| {
                tracing::debug!("client didn't complete the connection setup in time");
                None
            }) else {
                return;
            };

            let mut conn = Connection::new(reader, writer);

            let closed = select! {
                _ = conn.run(&state) => false,
                _ = closed_rx.wait_for(|closed| *closed) => true,
            };

            if closed {
                conn.close().await;
            }
        };

        self.connections.push(Box::pin(task));
    }
}

/// Accepts the next connection on the local listener, or waits forever if there is none.
async fn accept_local(server: Option<&LocalServer>) -> io::Result<AcceptedLocalConnection> {
    match server {
        Some(server) => server.accept().await,
        None => future::pending().await,
    }
}

/// Waits for the rebinding of the local listener to complete, or forever if there is none.
async fn wait_for_rebind<F>(rebind: Option<&mut F>) -> LocalServer
where
    F: Future<Output = LocalServer> + Unpin,
{
    match rebind {
        Some(rebind) => rebind.await,
        None => future::pending().await,
    }
}

/// Binds a new local listener, preferably to the same address as before. If it's a TCP address and
/// its port has been taken in the meantime, binds to a random one instead and writes it to the
/// endpoint file, so the clients can find it. Retries with capped exponential backoff instead of
/// giving up, since giving up here would mean no local client (i.e. the app's own UI) could ever
/// talk to this service again until restarted.
///
/// The old listener needs to be dropped before calling this, otherwise its port counts as taken
/// (or, for a unix socket, its socket file isn't considered stale and so isn't removed).
async fn rebind_local_server(endpoint: LocalEndpoint, config: &ConfigStore) -> LocalServer {
    const MIN_DELAY: Duration = Duration::from_millis(50);
    const MAX_DELAY: Duration = Duration::from_secs(5);
    // Failing for longer than this is logged as an error, at most once per this interval.
    const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);

    let started = Instant::now();
    let mut delay = MIN_DELAY;
    let mut attempts = 0;
    let mut error_logged_at: Option<Instant> = None;

    loop {
        attempts += 1;

        let result = match LocalServer::bind(endpoint.clone()).await {
            // Someone else took the port. Waiting for it to be freed would likely take long (if it
            // happens at all), so bind to a random port instead.
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => match &endpoint {
                LocalEndpoint::Tcp { addr, auth_key } => {
                    tracing::warn!(
                        port = addr.port(),
                        "local server port taken, using a random one"
                    );
                    LocalServer::bind(LocalEndpoint::Tcp {
                        addr: SocketAddr::new(addr.ip(), 0),
                        auth_key: *auth_key,
                    })
                    .await
                }
                LocalEndpoint::Unix(_) => Err(error),
            },
            result => result,
        };

        match result {
            Ok(server) => {
                if server.endpoint() != &endpoint
                    && let Err(error) = config
                        .entry(LOCAL_ENDPOINT_KEY)
                        .set(server.endpoint())
                        .await
                {
                    tracing::error!(
                        ?error,
                        "failed to save the new local endpoint, local clients won't find it"
                    );
                }

                tracing::info!(
                    addr = %Redacted::new(server.endpoint().addr()),
                    attempts,
                    elapsed = ?started.elapsed(),
                    "local server rebound"
                );

                return server;
            }
            Err(error) => {
                let elapsed = started.elapsed();

                if elapsed < ERROR_LOG_INTERVAL {
                    tracing::warn!(?error, ?delay, "local server rebind failed, retrying");
                } else if error_logged_at
                    .is_none_or(|logged_at| logged_at.elapsed() >= ERROR_LOG_INTERVAL)
                {
                    tracing::error!(
                        ?error,
                        attempts,
                        ?elapsed,
                        "local server still can't be rebound, retrying"
                    );
                    error_logged_at = Some(Instant::now());
                }

                time::sleep(delay).await;
                delay = (delay * 2).min(MAX_DELAY);
            }
        }
    }
}

/// Returns the endpoint for establishing local connection to the service.
///
/// The endpoint is read from the config file. If it doesn't exist (services prior to the explicit
/// local endpoint support didn't write it when using unix domain socket) falls back to the default
/// unix socket in the config dir, if it exists. The config file takes precedence because the socket
/// file might be a stale leftover from a previous service run (e.g. if it crashed) while the
/// current service is listening somewhere else.
pub async fn service_endpoint(config_dir: &Path) -> Result<LocalEndpoint, ClientError> {
    match ConfigStore::new(config_dir)
        .entry(LOCAL_ENDPOINT_KEY)
        .get()
        .await
    {
        Ok(endpoint) => Ok(absolutize(endpoint, config_dir)),
        Err(ConfigError::NotFound) => {
            let unix_path = config_dir.join(unix_socket_name());

            if fs::try_exists(&unix_path).await? {
                Ok(LocalEndpoint::Unix(unix_path))
            } else {
                Err(ClientError::InvalidEndpoint(ConfigError::NotFound))
            }
        }
        Err(error) => Err(ClientError::InvalidEndpoint(error)),
    }
}

/// Resolves relative unix socket path against the config dir.
fn absolutize(addr: LocalEndpoint, config_dir: &Path) -> LocalEndpoint {
    match addr {
        LocalEndpoint::Unix(path) if path.is_relative() => {
            LocalEndpoint::Unix(config_dir.join(path))
        }
        LocalEndpoint::Unix(_) | LocalEndpoint::Tcp { .. } => addr,
    }
}

fn default_service_endpoint() -> LocalEndpoint {
    // TODO: use unix sockets on windows too
    if cfg!(unix) {
        LocalEndpoint::Unix(unix_socket_name())
    } else {
        default_service_tcp_endpoint()
    }
}

fn default_service_tcp_endpoint() -> LocalEndpoint {
    LocalEndpoint::Tcp {
        addr: (Ipv4Addr::LOCALHOST, 0).into(),
        auth_key: AuthKey::random(),
    }
}

fn unix_socket_name() -> PathBuf {
    Path::new(LOCAL_ENDPOINT_NAME).with_added_extension("sock")
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, time::SystemTime};

    use assert_matches::assert_matches;
    use ouisync::WriteSecrets;
    use rcgen::{Certificate, CertificateParams, KeyPair};
    use tempfile::TempDir;
    use tokio::{fs, io::AsyncReadExt};
    use tokio_rustls::rustls::{self, ClientConfig};

    use crate::{
        test_utils::{ServiceRunner, init_log},
        tls,
    };

    use super::transport::remote::RemoteClient;
    use super::*;

    fn tcp_port(endpoint: &LocalEndpoint) -> u16 {
        match endpoint {
            LocalEndpoint::Tcp { addr, .. } => addr.port(),
            LocalEndpoint::Unix(_) => panic!("not a TCP endpoint"),
        }
    }

    #[cfg(unix)]
    fn unix_path(endpoint: &LocalEndpoint) -> &Path {
        match endpoint {
            LocalEndpoint::Unix(path) => path,
            LocalEndpoint::Tcp { .. } => panic!("not a unix endpoint"),
        }
    }

    /// Initializes the service with the local server listening on a unix socket (regardless of the
    /// default transport on the current platform).
    #[cfg(unix)]
    async fn init_unix_service(config_dir: PathBuf) -> Service {
        let local_endpoint = LocalEndpoint::Unix(unix_socket_name());
        Service::init(config_dir, Some(local_endpoint))
            .await
            .unwrap()
    }

    // A local client which connects but never authenticates must not block closing the service.
    #[tokio::test]
    async fn close_with_unauthenticated_local_client() {
        let temp_dir = TempDir::new().unwrap();
        let service = Service::init_tcp(temp_dir.path().join("config")).await;
        let port = tcp_port(service.local_endpoint());
        let runner = ServiceRunner::start(service);

        let _client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        // Give the service time to accept the connection.
        time::sleep(Duration::from_millis(100)).await;

        let mut service = runner.stop().await;
        time::timeout(Duration::from_secs(5), service.close())
            .await
            .unwrap();
    }

    // A local client which connects but never authenticates gets disconnected after a while, to
    // not hold resources forever.
    #[tokio::test(start_paused = true)]
    async fn unauthenticated_local_client_times_out() {
        let temp_dir = TempDir::new().unwrap();
        let service = Service::init_tcp(temp_dir.path().join("config")).await;
        let port = tcp_port(service.local_endpoint());
        let runner = ServiceRunner::start(service);

        let mut client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();

        // The service closes the connection, so reading returns EOF (or an error).
        let mut buffer = [0; 1];
        let result = time::timeout(Duration::from_secs(60), client.read(&mut buffer))
            .await
            .unwrap();
        assert_matches!(result, Ok(0) | Err(_));

        runner.stop().await.close().await;
    }

    #[tokio::test]
    async fn already_running() {
        let temp_dir = TempDir::new().unwrap();

        let mut service0 = Service::init(temp_dir.path().join("config"), None)
            .await
            .unwrap();

        assert_matches!(
            Service::init(temp_dir.path().join("config"), None)
                .await
                .map(|_| ()),
            Err(Error::ServiceAlreadyRunning)
        );

        service0.close().await;
    }

    // Regression test for the local listener's socket being invalidated independently of
    // anything the service did (e.g. iOS tearing down a backgrounded app's sockets): the service
    // must rebind and keep accepting new local connections on the same port, instead of its
    // whole run loop dying because one `accept()` call failed.
    #[tokio::test]
    async fn rebind_local_server() {
        let temp_dir = TempDir::new().unwrap();
        let mut service = Service::init_tcp(temp_dir.path().join("config")).await;
        let port = tcp_port(service.local_endpoint());

        // Exercise the same rebind path `run()` takes on an accept error (drop the old listener
        // and bind a new one), without needing to simulate the OS invalidating the fd (which is
        // OS/platform specific). The port is free, so the new listener gets the same one.
        service.local_server = None;

        let server = time::timeout(
            Duration::from_secs(5),
            super::rebind_local_server(service.local_endpoint.clone(), &service.state.config),
        )
        .await
        .expect("rebind_local_server timed out");

        assert_eq!(tcp_port(server.endpoint()), port);
        service.local_server = Some(server);

        let runner = ServiceRunner::start(service);

        // A fresh connection to the same port must still be accepted after rebinding.
        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("failed to connect after rebind");

        let mut service = runner.stop().await;
        service.close().await;
    }

    // Regression test for `run()` being cancelled while `rebind_local_server` had already dropped
    // the old listener (so the `Service` is left with no local listener), then restarted: `run()`
    // must rebind on entry rather than panic on a missing listener.
    #[tokio::test]
    async fn run_rebinds_missing_local_server_on_start() {
        let temp_dir = TempDir::new().unwrap();
        let mut service = Service::init_tcp(temp_dir.path().join("config")).await;
        let port = tcp_port(service.local_endpoint());

        // Simulate the state left behind by a cancel during rebind: the listener is gone.
        service.local_server = None;

        let runner = ServiceRunner::start(service);

        // The rebind happens inside `run()` right after start, so retry briefly until the listener
        // comes back up on the same port.
        let connect = async {
            loop {
                match tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                    Ok(stream) => break stream,
                    Err(_) => time::sleep(Duration::from_millis(10)).await,
                }
            }
        };
        time::timeout(Duration::from_secs(5), connect)
            .await
            .expect("listener never came back up after restart with a missing listener");

        let mut service = runner.stop().await;
        assert_eq!(tcp_port(service.local_endpoint()), port);
        service.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_unix_socket_path() {
        use crate::{protocol::Request, transport::local::LocalClient};

        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");
        let socket_dir = temp_dir.path().join("sockets");

        fs::create_dir_all(&config_dir).await.unwrap();
        fs::create_dir_all(&socket_dir).await.unwrap();

        for (configured, expected) in [
            // absolute path
            (socket_dir.join("a.sock"), socket_dir.join("a.sock")),
            // relative path is resolved against the config dir
            (PathBuf::from("b.sock"), config_dir.join("b.sock")),
        ] {
            let local_endpoint = LocalEndpoint::Unix(configured);
            let service = Service::init(config_dir.clone(), Some(local_endpoint))
                .await
                .unwrap();
            assert_eq!(
                service.local_endpoint(),
                &LocalEndpoint::Unix(expected.clone())
            );
            let runner = ServiceRunner::start(service);

            let addr = service_endpoint(&config_dir).await.unwrap();
            assert_eq!(addr, LocalEndpoint::Unix(expected));

            let mut client = LocalClient::connect(&addr).await.unwrap();
            let _: u64 = client
                .invoke(Request::SessionGetCurrentProtocolVersion)
                .await
                .unwrap();

            runner.stop().await.close().await;
        }
    }

    // A unix socket left behind by a service which is no longer running (e.g. because it crashed)
    // doesn't prevent starting a new one.
    #[cfg(unix)]
    #[tokio::test]
    async fn init_with_stale_unix_socket() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");
        let socket_path = config_dir.join(unix_socket_name());

        fs::create_dir_all(&config_dir).await.unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket_path).unwrap());
        assert!(fs::try_exists(&socket_path).await.unwrap());

        let mut service = init_unix_service(config_dir).await;
        assert_eq!(unix_path(service.local_endpoint()), socket_path);

        let endpoint = service.local_endpoint().clone();
        let runner = ServiceRunner::start(service);

        transport::local::connect(&endpoint)
            .await
            .expect("failed to connect");

        service = runner.stop().await;
        service.close().await;
    }

    // A unix socket left behind in the config dir doesn't shadow the endpoint the service actually
    // listens on.
    #[cfg(unix)]
    #[tokio::test]
    async fn service_endpoint_ignores_stale_unix_socket() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");
        let socket_path = config_dir.join(unix_socket_name());

        fs::create_dir_all(&config_dir).await.unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket_path).unwrap());

        let service = Service::init_tcp(config_dir.clone()).await;
        let expected = service.local_endpoint().clone();
        let runner = ServiceRunner::start(service);

        let endpoint = service_endpoint(&config_dir).await.unwrap();
        assert_eq!(endpoint, expected);

        transport::local::connect(&endpoint)
            .await
            .expect("failed to connect");

        runner.stop().await.close().await;
    }

    // Without the config file, the endpoint falls back to the unix socket in the config dir.
    #[cfg(unix)]
    #[tokio::test]
    async fn service_endpoint_falls_back_to_unix_socket() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");
        let socket_path = config_dir.join(unix_socket_name());

        fs::create_dir_all(&config_dir).await.unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();

        assert_eq!(
            service_endpoint(&config_dir).await.unwrap(),
            LocalEndpoint::Unix(socket_path)
        );
    }

    // Neither the config file nor the unix socket exist.
    #[tokio::test]
    async fn service_endpoint_missing() {
        let temp_dir = TempDir::new().unwrap();

        assert_matches!(
            service_endpoint(temp_dir.path()).await,
            Err(ClientError::InvalidEndpoint(ConfigError::NotFound))
        );
    }

    // On unix platforms, the default endpoint is a unix socket in the config dir.
    #[cfg(unix)]
    #[tokio::test]
    async fn default_endpoint_unix() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");

        let mut service = Service::init(config_dir.clone(), None).await.unwrap();
        assert_eq!(
            service.local_endpoint(),
            &LocalEndpoint::Unix(config_dir.join(unix_socket_name()))
        );

        service.close().await;
    }

    // If the default unix socket path is too long, falls back to TCP.
    #[cfg(unix)]
    #[tokio::test]
    async fn default_endpoint_falls_back_to_tcp_if_path_too_long() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = long_config_dir(&temp_dir);

        let service = Service::init(config_dir.clone(), None).await.unwrap();
        assert_matches!(service.local_endpoint(), LocalEndpoint::Tcp { .. });

        let expected = service.local_endpoint().clone();
        let runner = ServiceRunner::start(service);

        // The fallback endpoint is written to the config so clients can find it.
        let endpoint = service_endpoint(&config_dir).await.unwrap();
        assert_eq!(endpoint, expected);

        transport::local::connect(&endpoint)
            .await
            .expect("failed to connect");

        runner.stop().await.close().await;
    }

    // Explicitly specified unix socket with too long path fails instead of falling back to TCP.
    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_unix_endpoint_with_too_long_path() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = long_config_dir(&temp_dir);

        assert_matches!(
            Service::init(
                config_dir,
                Some(LocalEndpoint::Unix(unix_socket_name()))
            )
            .await
            .map(|_| ()),
            Err(Error::Bind(error)) if error.kind() == io::ErrorKind::InvalidInput
        );
    }

    // Unix socket with too long path configured in the config file fails instead of falling back
    // to TCP.
    #[cfg(unix)]
    #[tokio::test]
    async fn configured_unix_endpoint_with_too_long_path() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = long_config_dir(&temp_dir);

        ConfigStore::new(config_dir.clone())
            .entry(LOCAL_ENDPOINT_KEY)
            .set(&LocalEndpoint::Unix(unix_socket_name()))
            .await
            .unwrap();

        assert_matches!(
            Service::init(config_dir, None).await.map(|_| ()),
            Err(Error::Bind(error)) if error.kind() == io::ErrorKind::InvalidInput
        );
    }

    /// Config dir whose path is too long for the default unix socket in it.
    #[cfg(unix)]
    fn long_config_dir(temp_dir: &TempDir) -> PathBuf {
        temp_dir.path().join("c".repeat(120))
    }

    // The socket file of a running service is not considered stale.
    #[cfg(unix)]
    #[tokio::test]
    async fn already_running_unix() {
        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");

        let mut service0 = init_unix_service(config_dir.clone()).await;

        assert_matches!(
            Service::init(config_dir, None).await.map(|_| ()),
            Err(Error::ServiceAlreadyRunning)
        );

        service0.close().await;
    }

    // Like `rebind_local_server` but with a unix socket, whose file stays behind after the old
    // listener is dropped.
    #[cfg(unix)]
    #[tokio::test]
    async fn rebind_local_server_unix() {
        let temp_dir = TempDir::new().unwrap();
        let mut service = init_unix_service(temp_dir.path().join("config")).await;
        let endpoint = service.local_endpoint().clone();

        service.local_server = None;
        assert!(fs::try_exists(unix_path(&endpoint)).await.unwrap());

        let server = time::timeout(
            Duration::from_secs(5),
            super::rebind_local_server(service.local_endpoint.clone(), &service.state.config),
        )
        .await
        .expect("rebind_local_server timed out");

        assert_eq!(server.endpoint(), &endpoint);
        service.local_server = Some(server);

        let runner = ServiceRunner::start(service);

        transport::local::connect(&endpoint)
            .await
            .expect("failed to connect after rebind");

        let mut service = runner.stop().await;
        service.close().await;
    }

    // Like `run_rebinds_missing_local_server_on_start` but with a unix socket.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_rebinds_missing_local_server_on_start_unix() {
        let temp_dir = TempDir::new().unwrap();
        let mut service = init_unix_service(temp_dir.path().join("config")).await;
        let endpoint = service.local_endpoint().clone();

        service.local_server = None;

        let runner = ServiceRunner::start(service);

        let connect = async {
            loop {
                match transport::local::connect(&endpoint).await {
                    Ok(_) => break,
                    Err(_) => time::sleep(Duration::from_millis(10)).await,
                }
            }
        };
        time::timeout(Duration::from_secs(5), connect)
            .await
            .expect("listener never came back up after restart with a missing listener");

        let mut service = runner.stop().await;
        assert_eq!(service.local_endpoint(), &endpoint);
        service.close().await;
    }

    // Like `close_with_unauthenticated_local_client` but with a unix socket client which never
    // completes the protocol negotiation.
    #[cfg(unix)]
    #[tokio::test]
    async fn close_with_stalled_unix_client() {
        let temp_dir = TempDir::new().unwrap();
        let service = init_unix_service(temp_dir.path().join("config")).await;
        let path = unix_path(service.local_endpoint()).to_owned();
        let runner = ServiceRunner::start(service);

        let _client = tokio::net::UnixStream::connect(&path).await.unwrap();
        // Give the service time to accept the connection.
        time::sleep(Duration::from_millis(100)).await;

        let mut service = runner.stop().await;
        time::timeout(Duration::from_secs(5), service.close())
            .await
            .unwrap();
    }

    // Like `unauthenticated_local_client_times_out` but with a unix socket client which never
    // completes the protocol negotiation.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn stalled_unix_client_times_out() {
        let temp_dir = TempDir::new().unwrap();
        let service = init_unix_service(temp_dir.path().join("config")).await;
        let path = unix_path(service.local_endpoint()).to_owned();
        let runner = ServiceRunner::start(service);

        let mut client = tokio::net::UnixStream::connect(&path).await.unwrap();

        // The service closes the connection, so reading returns EOF (or an error).
        let mut buffer = [0; 1];
        let result = time::timeout(Duration::from_secs(60), client.read(&mut buffer))
            .await
            .unwrap();
        assert_matches!(result, Ok(0) | Err(_));

        runner.stop().await.close().await;
    }

    #[tokio::test]
    async fn tls_cert_renewal() {
        async fn gen_cert(expires_in: Duration) -> (Certificate, KeyPair) {
            let signing_key = KeyPair::generate().unwrap();

            let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
            params.not_before = SystemTime::UNIX_EPOCH.into();
            params.not_after = (tls::test_utils::now() + expires_in).into();

            let cert = params.self_signed(&signing_key).unwrap();

            (cert, signing_key)
        }

        fn create_client_config(trusted_cert: &Certificate) -> Arc<ClientConfig> {
            let mut root_cert_store = rustls::RootCertStore::empty();
            root_cert_store.add(trusted_cert.der().clone()).unwrap();

            let mut config = rustls::ClientConfig::builder()
                .with_root_certificates(root_cert_store)
                .with_no_client_auth();
            config.time_provider = Arc::new(tls::test_utils::TokioTimeProvider);

            Arc::new(config)
        }

        async fn save_cert(config_dir: &Path, cert: &Certificate, signing_key: &KeyPair) {
            fs::write(config_dir.join("cert.pem"), &cert.pem())
                .await
                .unwrap();
            fs::write(config_dir.join("key.pem"), signing_key.serialize_pem())
                .await
                .unwrap();
        }

        init_log();

        let temp_dir = TempDir::new().unwrap();
        let config_dir = temp_dir.path().join("config");

        let service = Service::init(config_dir.clone(), None).await.unwrap();

        let (cert_old, signing_key_old) = gen_cert(Duration::from_hours(24)).await;
        let (cert_new, signing_key_new) = gen_cert(Duration::from_hours(48)).await;

        // Setup the server to use the first cert
        save_cert(&config_dir, &cert_old, &signing_key_old).await;

        let port = service
            .state()
            .session_bind_remote_control(Some((Ipv4Addr::LOCALHOST, 0).into()))
            .await
            .unwrap();
        let host = format!("localhost:{port}");

        let service_runner = ServiceRunner::start(service);

        let repo_secrets = WriteSecrets::random();

        // This request succeeds because the trusted cert is still valid
        let mut client = RemoteClient::connect(&host, create_client_config(&cert_old))
            .await
            .unwrap();
        assert_matches!(client.mirror_exists(&repo_secrets.id).await, Ok(false));
        client.close().await;

        // Advance the time to expire the first cert
        //
        // NOTE: Using paused time so this test doesn't actually take 25 hours. Not pausing time for
        // the whole test because that was triggering very large time advances which caused the
        // cert to expire prematurely.
        time::pause();
        time::sleep(Duration::from_hours(25)).await;
        time::resume();

        // This request fails because the trusted cert expired
        assert_matches!(
            RemoteClient::connect(&host, create_client_config(&cert_old)).await,
            Err(ClientError::Connect(_))
        );

        // This request fails too because the server is still using the old cert
        assert_matches!(
            RemoteClient::connect(&host, create_client_config(&cert_new)).await,
            Err(ClientError::Connect(_))
        );

        // Renew the cert
        save_cert(&config_dir, &cert_new, &signing_key_new).await;

        // The cert reload happens in the background and there is currently no way to tell when it
        // completes. Let's try a couple of times before giving up.
        let mut client = retry(|| RemoteClient::connect(&host, create_client_config(&cert_new)))
            .await
            .unwrap();

        assert_matches!(client.mirror_exists(&repo_secrets.id).await, Ok(false));
        client.close().await;

        // Cleanup
        service_runner.stop().await.close().await;
    }

    async fn retry<Fun, Fut, T, E>(mut f: Fun) -> Result<T, E>
    where
        Fun: FnMut() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let mut last_error = None;

        match time::timeout(Duration::from_secs(5), async {
            loop {
                match f().await {
                    Ok(value) => break value,
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                }
            }
        })
        .await
        {
            Ok(result) => Ok(result),
            Err(_) => {
                if let Some(error) = last_error {
                    Err(error)
                } else {
                    panic!("timeout")
                }
            }
        }
    }
}
