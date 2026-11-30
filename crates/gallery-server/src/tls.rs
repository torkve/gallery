//! TLS termination with certificate files (`tls.mode = "files"`, DESIGN.md §10
//! "Transport"): rustls with the ring provider, TLS 1.3 and 1.2, ALPN `http/1.1`, and
//! certificates reloaded when the files change or on SIGHUP.
//!
//! [`TlsListener`] implements axum's `Listener`: a background task accepts TCP
//! connections and runs each handshake in its own task with a timeout, so a slow
//! client never delays other accepts; at most [`MAX_PENDING_HANDSHAKES`] (and
//! [`MAX_PENDING_HANDSHAKES_PER_PEER`] per client) are in flight; finished streams are handed to `accept()`
//! through a channel. Graceful shutdown and `ConnectInfo` work as with plain TCP.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, anyhow};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// Handshake deadline.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the certificate files are checked for changes.
pub const RELOAD_POLL: Duration = Duration::from_secs(60);
/// Connections between `accept` and their hand-over to the HTTP server (handshakes in
/// progress plus finished streams waiting to be served), in total. Connections beyond
/// it are closed right after `accept`, so a flood cannot grow tasks and file
/// descriptors without bound (the systemd unit's descriptor limit is far above this).
pub const MAX_PENDING_HANDSHAKES: usize = 4096;
/// Pending connections per peer address (IPv6: per /64); more are closed at once, so
/// one client's idle sockets cannot use up [`MAX_PENDING_HANDSHAKES`].
pub const MAX_PENDING_HANDSHAKES_PER_PEER: usize = 16;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Loads and checks a certificate chain and its private key.
pub fn load_certified_key(cert: &Path, key: &Path) -> anyhow::Result<CertifiedKey> {
    let certs = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("reading {}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("parsing {}", cert.display()))?;
    if certs.is_empty() {
        return Err(anyhow!("{} contains no certificate", cert.display()));
    }
    let key_der = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("reading the private key {}", key.display()))?;
    let ck = CertifiedKey::from_der(certs, key_der, &provider())
        .with_context(|| format!("{} does not match {}", key.display(), cert.display()))?;
    Ok(ck)
}

/// The certificate resolver: the current key, swappable at runtime.
#[derive(Debug)]
pub struct CertStore {
    cert: PathBuf,
    key: PathBuf,
    current: RwLock<Arc<CertifiedKey>>,
    stamp: RwLock<Option<FileStamp>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    cert: (Option<SystemTime>, u64),
    key: (Option<SystemTime>, u64),
}

fn stamp_of(p: &Path) -> (Option<SystemTime>, u64) {
    match std::fs::metadata(p) {
        Ok(m) => (m.modified().ok(), m.len()),
        Err(_) => (None, 0),
    }
}

impl CertStore {
    /// Loads the files (an error here is fatal at startup).
    pub fn load(cert: &Path, key: &Path) -> anyhow::Result<Arc<CertStore>> {
        let stamp = FileStamp {
            cert: stamp_of(cert),
            key: stamp_of(key),
        };
        let ck = load_certified_key(cert, key)?;
        Ok(Arc::new(CertStore {
            cert: cert.to_owned(),
            key: key.to_owned(),
            current: RwLock::new(Arc::new(ck)),
            stamp: RwLock::new(Some(stamp)),
        }))
    }

    /// Reloads the files; on failure the previous certificate stays in use.
    pub fn reload(&self) -> anyhow::Result<()> {
        let stamp = FileStamp {
            cert: stamp_of(&self.cert),
            key: stamp_of(&self.key),
        };
        let ck = load_certified_key(&self.cert, &self.key)?;
        *self.current.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(ck);
        *self.stamp.write().unwrap_or_else(|p| p.into_inner()) = Some(stamp);
        Ok(())
    }

    /// Reloads when the files' modification time or size changed. Returns whether a
    /// new certificate was installed.
    pub fn reload_if_changed(&self) -> bool {
        let now = FileStamp {
            cert: stamp_of(&self.cert),
            key: stamp_of(&self.key),
        };
        let changed = self
            .stamp
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            != Some(&now);
        if !changed {
            return false;
        }
        match self.reload() {
            Ok(()) => {
                tracing::info!(cert = %self.cert.display(), "TLS certificate reloaded");
                true
            }
            Err(e) => {
                // Remember the stamp so a broken file is reported once per change.
                *self.stamp.write().unwrap_or_else(|p| p.into_inner()) = Some(now);
                tracing::error!(
                    error = format!("{e:#}"),
                    "TLS certificate reload failed; keeping the previous one"
                );
                false
            }
        }
    }

    /// The certificate currently served.
    pub fn current(&self) -> Arc<CertifiedKey> {
        self.current
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl ResolvesServerCert for CertStore {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current())
    }
}

/// The rustls server configuration over `store`.
pub fn server_config(store: Arc<CertStore>) -> anyhow::Result<rustls::ServerConfig> {
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .context("TLS protocol versions")?
        .with_no_client_auth()
        .with_cert_resolver(store);
    // HTTP/1.1 only: the server is built without hyper's `http2` feature, and
    // advertising `h2` would make every h2-capable client fail after the handshake.
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Watches the certificate files (polling every `poll`) and SIGHUP; reloads on change.
pub fn spawn_reloader(store: Arc<CertStore>, poll: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .map_err(|e| tracing::warn!(error = %e, "cannot install SIGHUP handler"))
            .ok();
        let mut tick = tokio::time::interval(poll);
        tick.tick().await;
        loop {
            let forced = tokio::select! {
                _ = tick.tick() => false,
                Some(()) = async { match hup.as_mut() { Some(h) => h.recv().await, None => std::future::pending().await } } => true,
            };
            if forced {
                match store.reload() {
                    Ok(()) => tracing::info!("TLS certificate reloaded (SIGHUP)"),
                    Err(e) => tracing::error!(
                        error = format!("{e:#}"),
                        "TLS certificate reload failed; keeping the previous one"
                    ),
                }
            } else {
                store.reload_if_changed();
            }
        }
    })
}

/// A TLS listener for `axum::serve` (see module docs).
#[derive(Debug)]
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr, PendingSlot)>,
    local: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The admission key of a peer: the address, or the /64 prefix for IPv6.
fn peer_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

/// Connections between `accept()` and their hand-over to the HTTP server, per peer
/// and in total. Admission never blocks the accept loop: a connection over a cap is
/// closed at once, so idle sockets from one client cannot hold the listener.
#[derive(Debug, Default)]
struct Pending {
    total: usize,
    per_peer: HashMap<IpAddr, usize>,
}

/// Releases a pending slot on drop.
struct PendingSlot {
    pending: Arc<Mutex<Pending>>,
    key: IpAddr,
}

impl Drop for PendingSlot {
    fn drop(&mut self) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.total = p.total.saturating_sub(1);
        if let Some(n) = p.per_peer.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                p.per_peer.remove(&self.key);
            }
        }
    }
}

fn admit(pending: &Arc<Mutex<Pending>>, peer: IpAddr) -> Option<PendingSlot> {
    let key = peer_key(peer);
    let mut p = pending.lock().unwrap_or_else(|e| e.into_inner());
    let mine = p.per_peer.get(&key).copied().unwrap_or(0);
    if p.total >= MAX_PENDING_HANDSHAKES || mine >= MAX_PENDING_HANDSHAKES_PER_PEER {
        return None;
    }
    p.total += 1;
    p.per_peer.insert(key, mine + 1);
    Some(PendingSlot {
        pending: pending.clone(),
        key,
    })
}

impl TlsListener {
    /// Starts accepting on `tcp` with `config`.
    pub fn new(tcp: TcpListener, config: rustls::ServerConfig) -> io::Result<TlsListener> {
        let local = tcp.local_addr()?;
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let (tx, rx) = mpsc::channel(64);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let task = tokio::spawn(async move {
            loop {
                let (stream, peer) = match tcp.accept().await {
                    Ok(x) => x,
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Some(slot) = admit(&pending, peer.ip()) else {
                    tracing::debug!(%peer, "too many pending TLS handshakes; connection closed");
                    drop(stream);
                    continue;
                };
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    // The slot travels with the stream through the channel and is
                    // released only when the HTTP server takes the connection.
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            // Bounded like the handshake: a server that stops taking
                            // connections must not pin the slot forever.
                            let _ =
                                tokio::time::timeout(HANDSHAKE_TIMEOUT, tx.send((tls, peer, slot)))
                                    .await;
                        }
                        Ok(Err(e)) => tracing::debug!(%peer, error = %e, "TLS handshake failed"),
                        Err(_) => tracing::debug!(%peer, "TLS handshake timed out"),
                    }
                });
            }
        });
        Ok(TlsListener { rx, local, task })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some((tls, peer, _slot)) => (tls, peer),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}
