//! The daemon's second listener: HTTPS for other machines (ADR-016).
//!
//! Plain HTTP stays on `bind_address`, for this machine. The certificate is made
//! here unless the user has one; nobody vouches for it, so clients recognise it
//! by its fingerprint.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{ConnectInfo, Request, connect_info::Connected};
use axum::serve::{IncomingStream, Listener};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{ServerConfig, crypto::aws_lc_rs};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tracing::{debug, warn};

use crate::config::LmForgeConfig;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The certificate chain and its key, as PEM files.
pub struct Certificate {
    pub cert_file: PathBuf,
    key_file: PathBuf,
}

impl Certificate {
    /// The files of the user, or those LMForge made, which may not exist yet.
    pub fn of(config: &LmForgeConfig) -> Result<Self> {
        match (&config.tls.cert_file, &config.tls.key_file) {
            (Some(cert), Some(key)) => Ok(Self {
                cert_file: crate::config::normalize_dir(cert),
                key_file: crate::config::normalize_dir(key),
            }),
            (None, None) => {
                let folder = config.data_dir().join("tls");
                Ok(Self {
                    cert_file: folder.join("cert.pem"),
                    key_file: folder.join("key.pem"),
                })
            }
            _ => anyhow::bail!("[tls] needs both cert_file and key_file, or neither"),
        }
    }

    /// Make the certificate if it is LMForge's own and not there yet.
    pub fn ensure(config: &LmForgeConfig) -> Result<Self> {
        let certificate = Self::of(config)?;
        if config.tls.cert_file.is_none() && !certificate.cert_file.exists() {
            certificate.create()?;
        }
        Ok(certificate)
    }

    /// Make a new certificate and key. Clients that trust the old one refuse it.
    pub fn create(&self) -> Result<()> {
        // Windows does not list the loopback addresses among those of the machine.
        let mut names = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
        if let Some(host) = sysinfo::System::host_name() {
            let short = host.split('.').next().unwrap_or(&host).to_string();
            names.extend([format!("{short}.local"), short, host]);
        }
        let networks = sysinfo::Networks::new_with_refreshed_list();
        let addresses = networks.values().flat_map(|network| network.ip_networks());
        let reachable = addresses.filter(|network| match network.addr {
            IpAddr::V4(ip) => !ip.is_link_local(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
        });
        names.extend(reachable.map(|network| network.addr.to_string()));
        names.sort();
        names.dedup();

        let mut params = rcgen::CertificateParams::new(names)?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "LMForge");
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;

        let folder = self.cert_file.parent().context("no folder")?;
        std::fs::create_dir_all(folder)
            .with_context(|| format!("Cannot create {}", folder.display()))?;
        // The key first: a certificate without its key would be kept for good.
        crate::config::global::write_owner_only(&self.key_file, &key.serialize_pem())
            .and_then(|()| std::fs::write(&self.cert_file, cert.pem()))
            .with_context(|| format!("Cannot write the certificate in {}", folder.display()))
    }

    fn chain(&self) -> Result<Vec<CertificateDer<'static>>> {
        let file = || format!("Cannot read the certificate {}", self.cert_file.display());
        let chain: Vec<_> = CertificateDer::pem_file_iter(&self.cert_file)
            .and_then(|certificates| certificates.collect())
            .with_context(file)?;
        anyhow::ensure!(!chain.is_empty(), "{}: it is empty", file());
        Ok(chain)
    }

    /// SHA-256 of the certificate, as `openssl x509 -fingerprint` writes it.
    pub fn fingerprint(&self) -> Result<String> {
        let digest = Sha256::digest(&self.chain()?[0]);
        let bytes: Vec<String> = digest.iter().map(|byte| format!("{byte:02X}")).collect();
        Ok(bytes.join(":"))
    }

    fn server_config(&self) -> Result<ServerConfig> {
        let key = PrivateKeyDer::from_pem_file(&self.key_file)
            .with_context(|| format!("Cannot read the key {}", self.key_file.display()))?;
        let mut config = ServerConfig::builder_with_provider(aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(self.chain()?, key)
            .context("The certificate and its key do not work together")?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }
}

/// Addresses to give to other machines, for this port.
pub fn addresses(bind: &str, port: u16) -> Vec<String> {
    let host = bind.trim_matches(['[', ']']);
    if host.parse::<IpAddr>().is_ok_and(|ip| !ip.is_unspecified()) {
        return vec![crate::config::url("https", bind, port)];
    }
    let networks = sysinfo::Networks::new_with_refreshed_list();
    let mut found: Vec<_> = networks
        .values()
        .flat_map(|network| network.ip_networks())
        .map(|network| network.addr)
        .filter(|ip| ip.is_ipv4() && !ip.is_loopback())
        .map(|ip| format!("https://{ip}:{port}"))
        .collect();
    found.sort();
    found
}

/// Accepts TLS connections. Each handshake runs on its own, so that a client
/// that says nothing does not keep the others waiting.
pub struct TlsListener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, Peer)>,
    address: SocketAddr,
}

impl TlsListener {
    pub async fn bind(address: &str, certificate: &Certificate) -> Result<Self> {
        let acceptor = TlsAcceptor::from(Arc::new(certificate.server_config()?));
        let tcp = TcpListener::bind(address)
            .await
            .with_context(|| format!("Cannot listen on {address} for https"))?;
        let address = tcp.local_addr()?;
        let (tx, ready) = mpsc::channel(16);
        tokio::spawn(async move {
            loop {
                let (stream, peer) = tokio::select! {
                    () = tx.closed() => return,
                    accepted = tcp.accept() => match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => {
                            // Out of file descriptors, for example. Trying again at once does not help.
                            warn!(%error, "Cannot accept an https connection");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        }
                    },
                };
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    let _ = stream.set_nodelay(true);
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(stream)) => {
                            let _ = tx.send((stream, Peer(peer))).await;
                        }
                        Ok(Err(error)) => debug!(%peer, %error, "TLS handshake failed"),
                        Err(_) => debug!(%peer, "TLS handshake timed out"),
                    }
                });
            }
        });
        Ok(Self { ready, address })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = Peer;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(accepted) => accepted,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Peer> {
        Ok(Peer(self.address))
    }
}

/// The client's address. `Connected` cannot be implemented for `SocketAddr` here.
#[derive(Clone, Copy, Debug)]
pub struct Peer(SocketAddr);

impl Connected<IncomingStream<'_, TlsListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        *stream.remote_addr()
    }
}

/// Serve the API over https until `stop` completes.
pub(super) async fn serve(
    listener: TlsListener,
    app: Router,
    stop: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let app = app.layer(axum::middleware::map_request(peer_as_socket_address));
    axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
        .with_graceful_shutdown(stop)
        .await
}

/// Hand the client's address on in the form the plain listener gives it.
async fn peer_as_socket_address(mut request: Request) -> Request {
    if let Some(ConnectInfo(Peer(address))) = request.extensions_mut().remove() {
        request.extensions_mut().insert(ConnectInfo(address));
    }
    request
}
