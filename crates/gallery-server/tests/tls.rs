//! `tls.mode = "files"`: the server terminates TLS (1.3, 1.2 allowed) with certificate
//! files generated for the test, and picks up renewed files without a restart.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

use gallery_server::app::build_router;
use gallery_server::auth::PeerAddr;
use gallery_server::testing::TestApp;
use gallery_server::tls::{CertStore, TlsListener, server_config};

/// Writes a fresh self-signed certificate for `localhost` and returns its DER.
fn write_cert(dir: &Path, mtime: SystemTime) -> CertificateDer<'static> {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, ck.cert.pem()).unwrap();
    std::fs::write(&key_path, ck.signing_key.serialize_pem()).unwrap();
    for p in [&cert_path, &key_path] {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }
    ck.cert.der().clone()
}

fn connector(
    roots: &[&CertificateDer<'static>],
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> TlsConnector {
    let mut store = rustls::RootCertStore::empty();
    for r in roots {
        store.add((*r).clone()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(store)
        .with_no_client_auth();
    // What browsers and the mobile HTTP stacks offer.
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    TlsConnector::from(Arc::new(cfg))
}

/// GET /api/v1/health over TLS; returns the negotiated version, the peer
/// certificate and the response head.
async fn get_health(
    addr: SocketAddr,
    connector: &TlsConnector,
) -> std::io::Result<(rustls::ProtocolVersion, CertificateDer<'static>, String)> {
    let tcp = TcpStream::connect(addr).await?;
    let mut tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await?;
    let (_, conn) = tls.get_ref();
    let version = conn.protocol_version().unwrap();
    assert_eq!(
        conn.alpn_protocol(),
        Some(&b"http/1.1"[..]),
        "the server speaks HTTP/1.1 only"
    );
    let peer = conn.peer_certificates().unwrap()[0].clone().into_owned();
    tls.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut buf = Vec::new();
    tls.read_to_end(&mut buf).await?;
    Ok((version, peer, String::from_utf8_lossy(&buf).into_owned()))
}

#[tokio::test]
async fn serves_tls_and_reloads_renewed_certificates() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = SystemTime::now() - Duration::from_secs(3600);
    let first = write_cert(dir.path(), t0);
    let store = CertStore::load(&dir.path().join("cert.pem"), &dir.path().join("key.pem")).unwrap();

    let app = TestApp::with_config(|c| c.dev.insecure_stub_auth = false);
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = TlsListener::new(tcp, server_config(store.clone()).unwrap()).unwrap();
    let service =
        build_router(app.state().clone()).into_make_service_with_connect_info::<PeerAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, service).await;
    });

    // TLS 1.3 by default, TLS 1.2 still accepted.
    let v13 = connector(
        &[&first],
        &[&rustls::version::TLS13, &rustls::version::TLS12],
    );
    let (version, peer, response) = get_health(addr, &v13).await.unwrap();
    assert_eq!(version, rustls::ProtocolVersion::TLSv1_3);
    assert_eq!(peer, first);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response
            .to_ascii_lowercase()
            .contains("strict-transport-security"),
        "{response}"
    );
    let v12 = connector(&[&first], &[&rustls::version::TLS12]);
    let (version, _, response) = get_health(addr, &v12).await.unwrap();
    assert_eq!(version, rustls::ProtocolVersion::TLSv1_2);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    // Idle sockets of one client (here 127.0.0.2) beyond the per-client cap are closed
    // at once, and other clients are still served.
    let mut idle = Vec::new();
    for _ in 0..gallery_server::tls::MAX_PENDING_HANDSHAKES_PER_PEER + 4 {
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        sock.bind("127.0.0.2:0".parse().unwrap()).unwrap();
        let mut s = sock.connect(addr).await.unwrap();
        s.write_all(b"\x16\x03\x01").await.unwrap();
        idle.push(s);
    }
    let mut buf = [0u8; 1];
    let last = idle.last_mut().unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), last.read(&mut buf)).await;
    assert!(
        matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
        "a connection over the per-client cap is closed: {closed:?}"
    );
    let first_idle = idle.first_mut().unwrap();
    let open = tokio::time::timeout(Duration::from_millis(200), first_idle.read(&mut buf)).await;
    assert!(
        open.is_err(),
        "connections within the cap wait for their handshake"
    );
    let (_, _, response) = get_health(addr, &v13).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    // Unchanged files are not reloaded; a broken renewal keeps the old certificate.
    assert!(!store.reload_if_changed());
    std::fs::write(dir.path().join("cert.pem"), "not a certificate").unwrap();
    assert!(!store.reload_if_changed());
    assert_eq!(get_health(addr, &v13).await.unwrap().1, first);

    // A renewed certificate is served to new connections without a restart.
    let second = write_cert(dir.path(), t0 + Duration::from_secs(60));
    assert!(store.reload_if_changed());
    let both = connector(&[&first, &second], &[&rustls::version::TLS13]);
    let (_, peer, response) = get_health(addr, &both).await.unwrap();
    assert_eq!(peer, second);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    // New clients that only trust the old certificate are now refused (a fresh
    // connector: the earlier ones could resume their cached TLS sessions).
    let old_only = connector(&[&first], &[&rustls::version::TLS13]);
    assert!(get_health(addr, &old_only).await.is_err());

    drop(idle);
}

#[test]
fn mismatched_or_missing_files_are_rejected_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    write_cert(dir.path(), SystemTime::now());
    let other = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    std::fs::write(
        dir.path().join("other.pem"),
        other.signing_key.serialize_pem(),
    )
    .unwrap();
    let cert = dir.path().join("cert.pem");
    assert!(
        CertStore::load(&cert, &dir.path().join("other.pem")).is_err(),
        "key does not match"
    );
    assert!(CertStore::load(&cert, &dir.path().join("missing.pem")).is_err());
    assert!(
        CertStore::load(&dir.path().join("key.pem"), &dir.path().join("key.pem")).is_err(),
        "no certificate"
    );
}
