//! The https listener, with a real client.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use axum::{Router, extract::ConnectInfo, routing::get};
use lmforge::config::LmForgeConfig;
use lmforge::server::serve;
use lmforge::server::tls::{Certificate, TlsListener};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

fn config_in(folder: &Path) -> LmForgeConfig {
    let mut config = LmForgeConfig::default();
    config.data_dir = Some(folder.to_string_lossy().into_owned());
    config.tls.enabled = true;
    config
}

/// A server that answers with the client's address, and the way to stop it.
async fn start(certificate: &Certificate) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TlsListener::bind("127.0.0.1:0", certificate).await.unwrap();
    let address = listener.address();
    let app = Router::new().route(
        "/peer",
        get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }),
    );
    let (stop, stopped) = oneshot::channel::<()>();
    let plain = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stopped = async {
        let _ = stopped.await;
    };
    tokio::spawn(serve(plain, Some(listener), app, stopped, Duration::ZERO));
    (address, stop)
}

fn client_that_trusts(certificate: &Certificate) -> reqwest::Client {
    let pem = std::fs::read(&certificate.cert_file).unwrap();
    reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(&pem).unwrap()])
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

#[tokio::test]
async fn answers_a_client_that_trusts_the_certificate_and_knows_its_address() {
    let folder = tempfile::tempdir().unwrap();
    let certificate = Certificate::ensure(&config_in(folder.path())).unwrap();
    let (address, _stop) = start(&certificate).await;
    let client = client_that_trusts(&certificate);

    for name in ["localhost", "127.0.0.1"] {
        let url = format!("https://{name}:{}/peer", address.port());
        let answer = client.get(url).send().await.unwrap();
        assert_eq!(answer.text().await.unwrap(), "127.0.0.1");
    }
    let stranger = reqwest::Client::new();
    let refused = stranger.get(format!("https://{address}/peer")).send().await;
    assert!(refused.unwrap_err().is_connect());
}

#[tokio::test]
async fn a_client_that_says_nothing_does_not_keep_others_waiting() {
    let folder = tempfile::tempdir().unwrap();
    let certificate = Certificate::ensure(&config_in(folder.path())).unwrap();
    let (address, _stop) = start(&certificate).await;

    let _silent = TcpStream::connect(address).await.unwrap();
    let url = format!("https://{address}/peer");
    let answer = client_that_trusts(&certificate).get(url).send().await;
    assert!(answer.unwrap().status().is_success());
}

#[tokio::test]
async fn stops_listening_with_the_daemon() {
    let folder = tempfile::tempdir().unwrap();
    let certificate = Certificate::ensure(&config_in(folder.path())).unwrap();
    let (address, stop) = start(&certificate).await;

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while TcpStream::connect(address).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the port is still open");
}

#[test]
fn the_certificate_stays_until_it_is_renewed_and_its_key_is_private() {
    let folder = tempfile::tempdir().unwrap();
    let config = config_in(folder.path());
    let first = Certificate::ensure(&config).unwrap().fingerprint().unwrap();
    assert_eq!(first.len(), 32 * 3 - 1);
    assert_eq!(
        Certificate::ensure(&config).unwrap().fingerprint().unwrap(),
        first
    );

    #[cfg(unix)]
    {
        let key = folder.path().join("tls/key.pem");
        let mode = std::os::unix::fs::PermissionsExt::mode(&key.metadata().unwrap().permissions());
        assert_eq!(mode & 0o777, 0o600);
    }

    Certificate::of(&config).unwrap().create().unwrap();
    assert_ne!(
        Certificate::ensure(&config).unwrap().fingerprint().unwrap(),
        first
    );
}

#[tokio::test]
async fn own_files_are_used_and_never_made() {
    let folder = tempfile::tempdir().unwrap();
    let made = Certificate::ensure(&config_in(folder.path())).unwrap();
    let mut config = config_in(&folder.path().join("other"));
    config.tls.cert_file = Some(made.cert_file.to_string_lossy().into_owned());
    assert!(
        Certificate::ensure(&config).is_err(),
        "a certificate without its key"
    );

    config.tls.key_file = Some(
        folder
            .path()
            .join("tls/key.pem")
            .to_string_lossy()
            .into_owned(),
    );
    let own = Certificate::ensure(&config).unwrap();
    assert_eq!(own.fingerprint().unwrap(), made.fingerprint().unwrap());

    config.tls.cert_file = Some(
        folder
            .path()
            .join("missing.pem")
            .to_string_lossy()
            .into_owned(),
    );
    let missing = Certificate::ensure(&config).unwrap();
    let error = TlsListener::bind("127.0.0.1:0", &missing)
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("missing.pem"), "{error:#}");
}
