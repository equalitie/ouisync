mod geo_ip;

use crate::{
    config_keys::BIND_METRICS_KEY,
    config_store::{ConfigError, ConfigStore},
    error::Error,
    tls::TlsConfig,
};
use geo_ip::{CountryCode, GeoIp};
use hyper::{Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use metrics::{Gauge, Key, KeyName, Label, Level, Metadata, Recorder, Unit};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusRecorder};
use ouisync::{Network, PeerInfoCollector, PeerState, PublicRuntimeId};
use ouisync_net::tcp::accept_with_retries;
use ouisync_redact::Redacted;
use scoped_task::ScopedAbortHandle;
use std::{
    collections::HashMap,
    convert::Infallible,
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    select,
    sync::Semaphore,
    task::{self, JoinSet},
};
use tokio_rustls::TlsAcceptor;
use tracing::{Instrument, Span, instrument};

// Path to the geo ip database, relative to the config store root.
const GEO_IP_PATH: &str = "GeoLite2-Country.mmdb";

// Rate limit for metrics collection (at most once per this interval)
const COLLECT_INTERVAL: Duration = Duration::from_secs(10);

// Max number of concurrent connections
const MAX_CONNECTIONS: usize = 256;

// Connection read and write timeout
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct MetricsServer {
    inner: Mutex<Option<Inner>>,
}

struct Inner {
    _handle: ScopedAbortHandle,
    listener_addr: SocketAddr,
}

impl MetricsServer {
    pub async fn init(
        config: &ConfigStore,
        network: &Network,
        tls_config: &TlsConfig,
    ) -> Result<Self, Error> {
        let entry = config.entry(BIND_METRICS_KEY);

        let addr = match entry.get().await {
            Ok(addr) => Some(addr),
            Err(ConfigError::NotFound) => None,
            Err(error) => return Err(error.into()),
        };

        let inner = if let Some(addr) = addr {
            Some(start(config, network, tls_config, addr).await?)
        } else {
            None
        };

        Ok(Self {
            inner: Mutex::new(inner),
        })
    }

    pub async fn bind(
        &self,
        config: &ConfigStore,
        network: &Network,
        tls_config: &TlsConfig,
        addr: SocketAddr,
    ) -> Result<(), Error> {
        let inner = start(config, network, tls_config, addr).await?;
        *self.inner.lock().unwrap() = Some(inner);
        config.entry(BIND_METRICS_KEY).set(&addr).await?;

        Ok(())
    }

    pub async fn unbind(&self, config: &ConfigStore) -> Result<(), Error> {
        *self.inner.lock().unwrap() = None;
        config.entry(BIND_METRICS_KEY).remove().await?;

        Ok(())
    }

    pub fn listener_addr(&self) -> Option<SocketAddr> {
        self.inner
            .lock()
            .unwrap()
            .as_ref()
            .map(|inner| inner.listener_addr)
    }

    pub fn close(&self) {
        *self.inner.lock().unwrap() = None;
    }
}

#[instrument(name = "metrics", skip_all)]
async fn start(
    config: &ConfigStore,
    network: &Network,
    tls_config: &TlsConfig,
    addr: SocketAddr,
) -> Result<Inner, Error> {
    let recorder = PrometheusBuilder::new().build_recorder();
    let recorder_handle = recorder.handle();

    let (collect_requester, collect_acceptor) = sync::new(COLLECT_INTERVAL);

    let tcp_listener = TcpListener::bind(&addr).await.map_err(Error::Bind)?;

    let listener_addr = match tcp_listener.local_addr() {
        Ok(addr) => {
            tracing::info!("listening on {}", Redacted::new(addr));
            addr
        }
        Err(error) => {
            tracing::error!(?error, "failed to retrieve the listening address");
            addr
        }
    };

    let tls_acceptor = TlsAcceptor::from(tls_config.server().await?);

    task::spawn(
        collect(
            collect_acceptor,
            recorder,
            network.peer_info_collector(),
            config.dir().join(GEO_IP_PATH),
        )
        .instrument(Span::current()),
    );

    let handle = task::spawn(
        async move {
            let mut tasks = JoinSet::new();
            let semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS));

            loop {
                let accept = async {
                    // unwrap is ok because we don't `close` the semaphore.
                    let permit = semaphore.clone().acquire_owned().await.unwrap();
                    let result = accept_with_retries(|| tcp_listener.accept()).await;

                    match result {
                        Ok((stream, addr)) => Ok((stream, addr, permit)),
                        Err(error) => Err(error),
                    }
                };

                let result = select! {
                    result = accept => result,
                    _ = tasks.join_next(), if !tasks.is_empty() => continue,
                };

                let (stream, addr, permit) = match result {
                    Ok(conn) => conn,
                    // Temporary errors are retried by `accept_with_retries`, so this means the
                    // listener stopped working.
                    Err(error) => {
                        tracing::error!(?error, "metrics listener failed, stopping it");
                        break;
                    }
                };

                let stream = match set_timeout(stream) {
                    Ok(stream) => stream,
                    Err(error) => {
                        tracing::warn!(?error, "failed to set TCP read/write timeout");
                        continue;
                    }
                };

                let tls_acceptor = tls_acceptor.clone();
                let recorder_handle = recorder_handle.clone();
                let collect_requester = collect_requester.clone();

                let task = async move {
                    let _permit = permit;

                    let stream = match tls_acceptor.accept(stream).await {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::debug!(?error, "TLS handshake failed");
                            return;
                        }
                    };

                    let service = move |_req| {
                        let recorder_handle = recorder_handle.clone();
                        let collect_requester = collect_requester.clone();

                        async move {
                            collect_requester.request().await;
                            tracing::debug!("serving metrics");

                            let content = recorder_handle.render();

                            Ok::<_, Infallible>(Response::new(content))
                        }
                    };

                    tracing::debug!("connection opened");

                    match http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service_fn(service))
                        .await
                    {
                        Ok(()) => tracing::debug!("connection closed"),
                        Err(error) => tracing::debug!(?error, "connection failed"),
                    }
                }
                .instrument(tracing::info_span!("client", addr = %Redacted::new(addr)));

                tasks.spawn(task);
            }
        }
        .instrument(Span::current()),
    )
    .abort_handle()
    .into();

    Ok(Inner {
        _handle: handle,
        listener_addr,
    })
}

fn set_timeout(stream: TcpStream) -> io::Result<TcpStream> {
    let stream = stream.into_std()?;
    stream.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    stream.try_into()
}

async fn collect(
    mut acceptor: sync::Acceptor,
    recorder: PrometheusRecorder,
    peer_info_collector: PeerInfoCollector,
    geo_ip_path: PathBuf,
) {
    let peer_count_key_name = KeyName::from("ouisync_peers_count");
    recorder.describe_gauge(
        peer_count_key_name.clone(),
        Some(Unit::Count),
        "number of active peers".into(),
    );
    let mut peer_count_gauges = GaugeMap::default();

    let collect_duration_key_name = KeyName::from("ouisync_metrics_collect_duration_seconds");
    recorder.describe_gauge(
        collect_duration_key_name.clone(),
        Some(Unit::Seconds),
        "duration of metrics collection".into(),
    );
    let collect_duration_gauge = recorder.register_gauge(
        &Key::from_name(collect_duration_key_name),
        &Metadata::new(module_path!(), Level::INFO, None),
    );

    let mut active_peers = HashMap::<PublicRuntimeId, CountryCode>::default();
    let mut geo_ip = GeoIp::new(geo_ip_path);

    while let Some(_tx) = acceptor.accept().await {
        let start = Instant::now();

        if let Err(error) = geo_ip.refresh().await {
            tracing::error!(
                ?error,
                "Failed to load GeoIP database from {}",
                geo_ip.path().display()
            );
        }

        active_peers.clear();

        for peer in peer_info_collector.collect() {
            let PeerState::Active { id, .. } = peer.state else {
                continue;
            };

            let country = active_peers.entry(id).or_insert(CountryCode::UNKNOWN);
            if *country == CountryCode::UNKNOWN {
                *country = geo_ip
                    .lookup(peer.addr.ip())
                    .unwrap_or(CountryCode::UNKNOWN);
            }
        }

        peer_count_gauges.reset();

        for country in active_peers.values().copied() {
            peer_count_gauges
                .fetch(country, &recorder, &peer_count_key_name)
                .increment(1.0);
        }

        let duration_s = start.elapsed().as_secs_f64();
        collect_duration_gauge.set(duration_s);

        tracing::trace!("Metrics collected in {:.2} s", duration_s);
    }
}

#[derive(Default)]
struct GaugeMap(HashMap<CountryCode, Gauge>);

impl GaugeMap {
    fn fetch(
        &mut self,
        country: CountryCode,
        recorder: &PrometheusRecorder,
        key_name: &KeyName,
    ) -> &Gauge {
        self.0.entry(country).or_insert_with(|| {
            let label = Label::new("country", country.to_string());
            let key = Key::from_parts(key_name.clone(), vec![label]);

            recorder.register_gauge(&key, &Metadata::new(module_path!(), Level::INFO, None))
        })
    }

    fn reset(&self) {
        for gauge in self.0.values() {
            gauge.set(0.0);
        }
    }
}

/// Utilities to request and rate-limit metrics collection.
mod sync {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };
    use tokio::sync::{mpsc, oneshot};

    pub(super) fn new(interval: Duration) -> (Requester, Acceptor) {
        let (tx, rx) = mpsc::channel(1);

        let requester = Requester {
            interval,
            last: Arc::new(Mutex::new(Instant::now())),
            tx,
        };

        let acceptor = Acceptor { rx };

        (requester, acceptor)
    }

    #[derive(Clone)]
    pub(super) struct Requester {
        interval: Duration,
        last: Arc<Mutex<Instant>>,
        tx: mpsc::Sender<oneshot::Sender<()>>,
    }

    impl Requester {
        /// Requests a metrics collection.
        pub async fn request(&self) {
            {
                let mut last = self.last.lock().unwrap();

                if last.elapsed() < self.interval {
                    return;
                } else {
                    *last = Instant::now();
                }
            }

            let (tx, rx) = oneshot::channel();
            self.tx.send(tx).await.ok();
            rx.await.ok();
        }
    }

    pub(super) struct Acceptor {
        rx: mpsc::Receiver<oneshot::Sender<()>>,
    }

    impl Acceptor {
        /// Requests a metrics collection request.
        pub async fn accept(&mut self) -> Option<oneshot::Sender<()>> {
            self.rx.recv().await
        }
    }
}
