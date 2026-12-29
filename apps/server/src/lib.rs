//! The server as a library, so integration tests can run it in-process.

mod api;
mod config;
mod hub;
mod ws;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::routing::get;
use axum_server::Handle;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use sleep_media_core::{bind_udp_std, local_ip_towards, turn};
use sleep_media_sfu::Sfu;
use sleep_storage::Storage;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

pub use config::{Config, Media, Metrics, Tls};
use hub::{Hub, TurnAccess};

pub(crate) struct App {
    pub storage: Storage,
    pub hub: Hub,
    pub open_registration: bool,
    pub session_ttl: Duration,
    pub auth_limiter: api::RateLimiter,
}

pub(crate) type Shared = Arc<App>;

pub struct Server {
    /// Actual address, useful when the config asked for port 0.
    pub addr: SocketAddr,
    handle: Handle<SocketAddr>,
    http: JoinHandle<std::io::Result<()>>,
}

impl Server {
    pub async fn start(config: Config) -> Result<Self> {
        if let Some(dir) = config.database.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let storage = Storage::open(&config.database).await.context("opening the database")?;

        if let Some(addr) = config.metrics.listen {
            serve_metrics(addr).await?;
        }

        let socket =
            bind_udp_std(config.media.listen).with_context(|| format!("binding UDP {}", config.media.listen))?;
        let candidates = media_candidates(&config.media, socket.local_addr()?.port());
        let turn = match config.media.turn {
            Some(listen) => Some(serve_turn(listen, socket.local_addr()?, &candidates).await?),
            None => None,
        };
        let (sfu, sfu_events, engine) = Sfu::new(socket, candidates);
        // A dedicated thread: API load must never delay a voice packet.
        std::thread::Builder::new().name("media".into()).spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .and_then(|runtime| runtime.block_on(engine));
            if let Err(e) = result {
                error!("media engine stopped: {e}");
            }
        })?;

        let app = Arc::new(App {
            storage,
            hub: Hub::new(sfu, turn),
            open_registration: config.open_registration,
            session_ttl: Duration::from_secs(u64::from(config.session_days) * 86_400),
            auth_limiter: api::RateLimiter::new(10, Duration::from_secs(60)),
        });
        tokio::spawn(hub::relay_sfu_events(app.clone(), sfu_events));

        let service = api::router(app).into_make_service_with_connect_info::<SocketAddr>();
        let handle = Handle::new();
        let http = match &config.tls {
            Some(tls) => {
                let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(&tls.cert, &tls.key)
                    .await
                    .context("loading the TLS certificate")?;
                tokio::spawn(axum_server::bind_rustls(config.listen, tls).handle(handle.clone()).serve(service))
            }
            None => {
                if !config.listen.ip().is_loopback() {
                    warn!("TLS is off: use a TLS proxy unless this is a trusted network");
                }
                tokio::spawn(axum_server::bind(config.listen).handle(handle.clone()).serve(service))
            }
        };
        let Some(addr) = handle.listening().await else {
            http.await??;
            anyhow::bail!("could not listen on {}", config.listen);
        };
        info!("API listening on {addr}");
        Ok(Self { addr, handle, http })
    }

    pub async fn stop(self) -> Result<()> {
        self.handle.graceful_shutdown(Some(Duration::from_secs(3)));
        self.http.await??;
        Ok(())
    }
}

fn media_candidates(config: &Media, port: u16) -> Vec<SocketAddr> {
    let mut ips = config.public_ips.clone();
    if ips.is_empty() {
        let bound = config.listen.ip();
        if !bound.is_unspecified() {
            ips.push(bound);
        } else {
            // TEST-NET-1: any routable address selects the default interface.
            match local_ip_towards((Ipv4Addr::new(192, 0, 2, 1), 9).into()) {
                Ok(ip) => ips.push(ip),
                Err(e) => warn!("no LAN address found ({e}); set media.public_ips"),
            }
            ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        }
    }
    ips.into_iter().map(|ip| SocketAddr::new(ip, port)).collect()
}

/// `media` is the SFU's socket, and `candidates` are its public addresses.
async fn serve_turn(listen: SocketAddr, media: SocketAddr, candidates: &[SocketAddr]) -> Result<TurnAccess> {
    let listener =
        tokio::net::TcpListener::bind(listen).await.with_context(|| format!("binding TURN on TCP {listen}"))?;
    let port = listener.local_addr()?.port();
    let target = match media.ip() {
        ip if !ip.is_unspecified() => media,
        IpAddr::V4(_) => (Ipv4Addr::LOCALHOST, media.port()).into(),
        IpAddr::V6(_) => (Ipv6Addr::LOCALHOST, media.port()).into(),
    };
    let users = turn::Users::default();
    tokio::spawn(turn::serve(listener, users.clone(), candidates.to_vec(), target));
    info!("TURN listening on TCP {port}");
    Ok(TurnAccess { users, addresses: candidates.iter().map(|c| SocketAddr::new(c.ip(), port)).collect() })
}

async fn serve_metrics(addr: SocketAddr) -> Result<()> {
    // The recorder is process-global; tests may start several servers.
    static RECORDER: OnceLock<PrometheusHandle> = OnceLock::new();
    let handle = RECORDER.get_or_init(install_recorder).clone();
    let upkeep = handle.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            upkeep.run_upkeep();
        }
    });
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding metrics {addr}"))?;
    let router = Router::new().route("/metrics", get(move || std::future::ready(handle.render())));
    tokio::spawn(async move { axum::serve(listener, router).await });
    info!("metrics on http://{addr}/metrics");
    Ok(())
}

fn install_recorder() -> PrometheusHandle {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    if metrics::set_global_recorder(recorder).is_err() {
        warn!("a metrics recorder is already installed; /metrics will be empty");
    }
    handle
}
