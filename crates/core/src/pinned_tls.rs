use std::sync::Arc;
#[cfg(feature = "client")]
use std::time::Duration;

use rustls::{
    ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{
        WebPkiSupportedAlgorithms, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
    },
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha256};
#[cfg(feature = "client")]
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::client::IntoClientRequest,
};

pub use crate::auth::Fingerprint;

#[cfg(feature = "client")]
pub(crate) type Socket = WebSocketStream<MaybeTlsStream<crate::route::RouteStream>>;

#[cfg(feature = "livekit-tls")]
mod livekit;
#[cfg(feature = "livekit-tls")]
pub use livekit::register;

/// Make aws-lc-rs the process's TLS provider. It offers the hybrid post-quantum key
/// exchange X25519MLKEM768 first and plain X25519 as the fallback, so an older server
/// still connects. reqwest and tungstenite take it for the connections they set up
/// themselves (no pin: the configured trust roots); reqwest panics without one, so
/// every program calls this before it builds an HTTP client. Later calls do nothing.
pub fn install_crypto_provider() {
    // Fails only when a provider is already installed.
    let _ = aws_lc_rs::default_provider().install_default();
}

pub fn fingerprint(der: &[u8]) -> Fingerprint {
    Sha256::digest(der).into()
}

/// The server presented a TLS certificate other than the pinned one.
#[derive(Debug, thiserror::Error)]
#[error("server TLS certificate fingerprint mismatch")]
pub struct PinMismatch;

/// Whether an error, or any error it wraps, is a [`PinMismatch`] from the pinned verifier.
pub fn is_pin_mismatch(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if error.is::<PinMismatch>() {
            return true;
        }
        if let Some(Error::Other(other)) = error.downcast_ref::<Error>() {
            return other.0.is::<PinMismatch>();
        }
        // An I/O error's source skips the error it wraps, so look inside it first.
        next = match error
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
        {
            Some(inner) => Some(inner as &(dyn std::error::Error + 'static)),
            None => error.source(),
        };
    }
    false
}

/// Whether an error is the event stream's upgrade answered with 401 Unauthorized: the
/// session it used is gone.
#[cfg(feature = "client")]
pub fn is_unauthorized(error: &(dyn std::error::Error + 'static)) -> bool {
    use tokio_tungstenite::tungstenite::{Error as Socket, http::StatusCode};
    matches!(error.downcast_ref::<Socket>(), Some(Socket::Http(response))
        if response.status() == StatusCode::UNAUTHORIZED)
}

/// Build an HTTPS-only client using the configured trust roots or an explicit leaf certificate pin.
#[cfg(feature = "https-client")]
pub fn https_client(
    pin: Option<Fingerprint>,
) -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    build_https_client(pin.map(pinned_https_config).transpose()?)
}

/// Connect to the event stream using the same trust decision as the HTTPS API. An
/// `anyhow` error keeps each cause reachable by `chain()`, such as a 401 answer.
#[cfg(feature = "client")]
pub(crate) async fn events_socket(
    server: &crate::auth::KnownServer,
    token: &str,
) -> anyhow::Result<Socket> {
    use anyhow::Context as _;
    install_crypto_provider();
    let mut url = server.address.join("v1/events")?;
    url.set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid event origin"))?;
    let mut request = url.as_str().into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse()?);
    request.headers_mut().insert(
        crate::presence::FEATURES_HEADER,
        crate::presence::FEATURES.parse()?,
    );
    let connector = server
        .tls_fingerprint
        .map(pinned_config)
        .transpose()?
        .map(|config| Connector::Rustls(Arc::new(config)));
    let host = url
        .host_str()
        .context("event origin has no host")?
        .to_owned();
    let port = url
        .port_or_known_default()
        .context("event origin has no port")?;
    // Room for a full chat record inline, so a later server can stop leaving out larger ones.
    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(16_384))
        .max_frame_size(Some(16_384));
    let timeout = Duration::from_secs(10);
    let stream = crate::route::connect_tcp(&host, port, timeout).await?;
    let (socket, _) = tokio::time::timeout(
        timeout,
        client_async_tls_with_config(request, stream, Some(limits), connector),
    )
    .await??;
    Ok(socket)
}

/// reqwest only sets ALPN on TLS it builds itself, so offer HTTP/2 here. The event
/// WebSocket keeps `pinned_config` without ALPN: its upgrade needs HTTP/1.1.
#[cfg(feature = "https-client")]
fn pinned_https_config(pin: Fingerprint) -> Result<ClientConfig, rustls::Error> {
    let mut config = pinned_config(pin)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

fn pinned_config(pin: Fingerprint) -> Result<ClientConfig, rustls::Error> {
    let provider = aws_lc_rs::default_provider();
    let verifier = Arc::new(PinnedCertificate {
        pin,
        algorithms: provider.signature_verification_algorithms,
    });
    Ok(ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

/// How often an HTTP/2 connection is pinged, also while idle, to keep it warm and find
/// a dead one: a ping unanswered for 10 s closes it.
#[cfg(feature = "https-client")]
const H2_PING: std::time::Duration = std::time::Duration::from_secs(20);
/// An unused connection is closed after this long. Until then the pings keep it ready, so
/// the first click after reading a while needs no new TCP and TLS handshake.
const POOL_IDLE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

fn build_https_client(
    tls: Option<ClientConfig>,
) -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    use std::time::Duration;
    install_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        // A connection kept for reuse goes stale after a network change or a NAT timeout;
        // these find that out before a request waits on it. Pings are frames inside the
        // connection, so they also work through SOCKS5, Tor and WireGuard.
        .pool_idle_timeout(POOL_IDLE)
        .tcp_keepalive(Duration::from_secs(30));
    #[cfg(feature = "https-client")]
    {
        builder = builder
            .http2_keep_alive_interval(H2_PING)
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true);
    }
    #[cfg(feature = "client")]
    {
        builder = crate::route::configure_reqwest(builder)?;
    }
    if let Some(tls) = tls {
        builder = builder.use_preconfigured_tls(tls);
    }
    Ok(builder.build()?)
}

#[derive(Debug)]
struct PinnedCertificate {
    pin: Fingerprint,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if fingerprint(end_entity.as_ref()) != self.pin {
            return Err(Error::Other(rustls::OtherError(Arc::new(PinMismatch))));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "client")]
    #[test]
    fn only_a_401_upgrade_answer_counts_as_unauthorized() {
        use tokio_tungstenite::tungstenite::{Error as Socket, http::Response};
        let answer = |status: u16| {
            let response = Response::builder().status(status).body(None).unwrap();
            let error: Box<dyn std::error::Error + Send + Sync> =
                Box::new(Socket::Http(response.into()));
            error
        };
        assert!(is_unauthorized(answer(401).as_ref()));
        // As the event stream hands it on.
        let handed: anyhow::Error = anyhow::Error::new(Socket::Http(
            Response::builder().status(401).body(None).unwrap().into(),
        ));
        assert!(handed.chain().any(is_unauthorized));
        assert!(!is_unauthorized(answer(403).as_ref()));
        let refused = std::io::Error::other("connect to 10.0.40.1:4010 failed");
        assert!(!is_unauthorized(&refused));
    }

    #[test]
    fn accepts_only_the_pinned_leaf_even_for_another_hostname() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let other = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let verifier = PinnedCertificate {
            pin: fingerprint(cert.cert.der().as_ref()),
            algorithms: aws_lc_rs::default_provider().signature_verification_algorithms,
        };
        let ip = "192.0.2.1".try_into().unwrap();
        let now = UnixTime::now();
        assert!(
            verifier
                .verify_server_cert(cert.cert.der(), &[], &ip, &[], now)
                .is_ok()
        );
        let error = verifier
            .verify_server_cert(other.cert.der(), &[cert.cert.der().clone()], &ip, &[], now)
            .unwrap_err();
        assert!(is_pin_mismatch(&error));
    }

    /// A real handshake against another certificate reports the typed mismatch through
    /// reqwest's error chain.
    #[cfg(feature = "https-client")]
    #[tokio::test]
    async fn a_changed_certificate_is_reported_as_a_pin_mismatch() {
        use std::io::Read;

        let served = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pinned = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![served.cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(
                        served.signing_key.serialize_der().into(),
                    ),
                )
                .unwrap(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let connection = rustls::ServerConnection::new(config).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let _ = stream.read(&mut [0; 1]);
        });
        let client = https_client(Some(fingerprint(pinned.cert.der().as_ref()))).unwrap();
        let error = client
            .get(format!("https://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(is_pin_mismatch(&error), "{error:?}");
        server.join().unwrap();

        let unrelated = std::io::Error::other("connection refused");
        assert!(!is_pin_mismatch(&unrelated));
    }

    /// The negotiated ALPN and the client's first bytes, or `None` if the handshake failed.
    #[cfg(feature = "client")]
    type Seen = Option<(Option<Vec<u8>>, [u8; 24])>;

    /// Accept one TLS connection offering HTTP/2 and HTTP/1.1, then stop listening.
    #[cfg(feature = "client")]
    fn serve_once(
        cert: &rcgen::CertifiedKey<rcgen::KeyPair>,
    ) -> (u16, std::thread::JoinHandle<Seen>) {
        use std::io::Read;

        let mut config =
            rustls::ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(
                        cert.signing_key.serialize_der().into(),
                    ),
                )
                .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            drop(listener);
            let connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let mut start = [0; 24];
            stream.read_exact(&mut start).ok()?;
            Some((stream.conn.alpn_protocol().map(<[u8]>::to_vec), start))
        });
        (port, server)
    }

    /// A server that turns the event stream's session away answers its upgrade with 401;
    /// the error the client gets says so.
    #[cfg(feature = "client")]
    #[tokio::test]
    async fn a_refused_event_stream_is_reported_as_unauthorized() {
        use std::io::{Read, Write};
        let _route = crate::route::tests::TEST_LOCK.lock().await;
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config =
            rustls::ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(
                        cert.signing_key.serialize_der().into(),
                    ),
                )
                .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let (mut request, mut buf) = (Vec::new(), [0; 1024]);
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "the request ended early");
                request.extend_from_slice(&buf[..n]);
            }
            let answer = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n";
            stream.write_all(answer).unwrap();
            stream.flush().unwrap();
        });
        let known = crate::auth::KnownServer {
            address: format!("https://127.0.0.1:{port}/").parse().unwrap(),
            server_id: [0; 32],
            tls_fingerprint: Some(fingerprint(cert.cert.der().as_ref())),
        };
        let error = events_socket(&known, "token").await.err().expect("refused");
        server.join().unwrap();
        assert!(error.chain().any(is_unauthorized), "{error:?}");
    }

    /// Offering HTTP/2 changes neither trust nor the event stream: the pinned API client
    /// speaks HTTP/2 when the server offers it, a wrong pin still fails, and the event
    /// WebSocket offers no ALPN, so its upgrade stays on HTTP/1.1.
    #[cfg(feature = "client")]
    #[tokio::test]
    async fn api_requests_use_http2_but_the_event_socket_stays_on_http1() {
        let _route = crate::route::tests::TEST_LOCK.lock().await;
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pin = fingerprint(cert.cert.der().as_ref());

        // The test servers never answer, so every request below fails after its first bytes.
        let (port, server) = serve_once(&cert);
        let _ = https_client(Some(pin))
            .unwrap()
            .get(format!("https://127.0.0.1:{port}/v1/health"))
            .send()
            .await;
        let (alpn, start) = server.join().unwrap().unwrap();
        assert_eq!(alpn.as_deref(), Some(&b"h2"[..]));
        assert_eq!(&start, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");

        let (port, server) = serve_once(&cert);
        let other = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let error = https_client(Some(fingerprint(other.cert.der().as_ref())))
            .unwrap()
            .get(format!("https://127.0.0.1:{port}/v1/health"))
            .send()
            .await
            .unwrap_err();
        assert!(is_pin_mismatch(&error), "{error:?}");
        assert!(server.join().unwrap().is_none());

        let (port, server) = serve_once(&cert);
        let known = crate::auth::KnownServer {
            address: format!("https://127.0.0.1:{port}/").parse().unwrap(),
            server_id: [0; 32],
            tls_fingerprint: Some(pin),
        };
        let _ = events_socket(&known, "token").await;
        let (alpn, start) = server.join().unwrap().unwrap();
        assert_eq!(alpn, None);
        assert!(start.starts_with(b"GET /v1/events HTTP/1.1"));
    }

    /// The key exchange a test server agreed on, and whether its handshake finished.
    #[cfg(feature = "client")]
    type Agreed = (Option<rustls::NamedGroup>, bool);

    /// Accept one TLS connection on a server that knows only `groups`. The group is
    /// agreed before the client checks the certificate, so it is known even when the
    /// client then turns the server down.
    #[cfg(feature = "client")]
    fn serve_key_exchange(
        cert: &rcgen::CertifiedKey<rcgen::KeyPair>,
        groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> (u16, std::thread::JoinHandle<Agreed>) {
        let provider = rustls::crypto::CryptoProvider {
            kx_groups: groups,
            ..aws_lc_rs::default_provider()
        };
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
            )
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            drop(listener);
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let finished = connection.complete_io(&mut socket).is_ok();
            let group = connection.negotiated_key_exchange_group();
            (group.map(|group| group.name()), finished)
        });
        (port, server)
    }

    /// Every app connection offers the hybrid post-quantum key exchange: a server that
    /// accepts nothing but X25519MLKEM768 agrees on it with the pinned API client, the
    /// event stream, and the clients reqwest and tungstenite set up themselves for a
    /// server with a public certificate (no pin). Those last two then turn this test
    /// server's self-signed certificate down, as they should.
    #[cfg(feature = "client")]
    #[tokio::test]
    async fn every_connection_negotiates_the_post_quantum_key_exchange() {
        use rustls::{NamedGroup, crypto::aws_lc_rs::kx_group};
        let _route = crate::route::tests::TEST_LOCK.lock().await;
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pin = fingerprint(cert.cert.der().as_ref());
        let hybrid_only = || serve_key_exchange(&cert, vec![kx_group::X25519MLKEM768]);
        let hybrid = Some(NamedGroup::X25519MLKEM768);

        for pin in [Some(pin), None] {
            let (port, server) = hybrid_only();
            let _ = https_client(pin)
                .unwrap()
                .get(format!("https://127.0.0.1:{port}/v1/health"))
                .send()
                .await;
            assert_eq!(server.join().unwrap(), (hybrid, pin.is_some()));

            let (port, server) = hybrid_only();
            let known = crate::auth::KnownServer {
                address: format!("https://127.0.0.1:{port}/").parse().unwrap(),
                server_id: [0; 32],
                tls_fingerprint: pin,
            };
            let _ = events_socket(&known, "token").await;
            assert_eq!(server.join().unwrap(), (hybrid, pin.is_some()));
        }

        // LiveKit signaling uses `pinned_config` and `build_https_client` as well.
        assert_eq!(
            pinned_config(pin).unwrap().crypto_provider().kx_groups[0].name(),
            NamedGroup::X25519MLKEM768
        );
        let default = rustls::crypto::CryptoProvider::get_default().unwrap();
        assert_eq!(default.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
    }

    /// A server that knows only classic X25519, such as an older one, still connects.
    #[cfg(feature = "client")]
    #[tokio::test]
    async fn a_server_without_post_quantum_key_exchange_still_connects() {
        use rustls::{NamedGroup, crypto::aws_lc_rs::kx_group};
        let _route = crate::route::tests::TEST_LOCK.lock().await;
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let pin = fingerprint(cert.cert.der().as_ref());
        let classic = (Some(NamedGroup::X25519), true);

        let (port, server) = serve_key_exchange(&cert, vec![kx_group::X25519]);
        let _ = https_client(Some(pin))
            .unwrap()
            .get(format!("https://127.0.0.1:{port}/v1/health"))
            .send()
            .await;
        assert_eq!(server.join().unwrap(), classic);

        let (port, server) = serve_key_exchange(&cert, vec![kx_group::X25519]);
        let known = crate::auth::KnownServer {
            address: format!("https://127.0.0.1:{port}/").parse().unwrap(),
            server_id: [0; 32],
            tls_fingerprint: Some(pin),
        };
        let _ = events_socket(&known, "token").await;
        assert_eq!(server.join().unwrap(), classic);
    }
}
