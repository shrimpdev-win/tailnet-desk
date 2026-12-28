//! Tailscale-only sockets. A first-contact probe never yields an application stream.
use super::*;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::verify_tls13_signature,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    ClientConfig, DigitallySignedStruct, Error, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::{borrow::Borrow, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

pub type TailnetTlsStream = TlsStream<TcpStream>;
const HANDSHAKE: Duration = Duration::from_secs(10);
// Leaves the rest of HANDSHAKE for TLS itself.
const HANDSHAKE_CLI_TIMEOUT: Duration = Duration::from_secs(8);

fn tls(e: impl std::fmt::Display) -> TailnetError {
    TailnetError::Tls(e.to_string())
}

/// Windows reports a peer that was gone again before the accept as an error of the accept.
fn accept_failed(e: std::io::Error) -> TailnetError {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
    match e.kind() {
        ConnectionAborted | ConnectionReset => TailnetError::PeerNotVerified(e.to_string()),
        _ => tls(e),
    }
}

#[derive(Debug)]
struct Pinned {
    expected: [u8; 32],
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let hash: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        if self.expected != hash {
            return Err(Error::General("certificate fingerprint mismatch".into()));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            msg,
            cert,
            sig,
            &provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated)] // The workspace pins the ring provider.
fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn build_tls13_server_config(
    identity: &TlsIdentity,
) -> Result<Arc<ServerConfig>, TailnetError> {
    if parse_fingerprint(&identity.fingerprint_sha256)
        != Some(Sha256::digest(&identity.cert_der).into())
    {
        return Err(tls("identity fingerprint mismatch"));
    }
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls)?
        .with_no_client_auth()
        .with_single_cert(
            vec![identity.cert_der.clone().into()],
            PrivatePkcs8KeyDer::from(identity.key_der.clone()).into(),
        )
        .map_err(tls)?;
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

pub fn build_tls13_client_config(
    expected_fingerprint_sha256: Option<String>,
) -> Result<Arc<ClientConfig>, TailnetError> {
    let expected = expected_fingerprint_sha256
        .as_deref()
        .and_then(parse_fingerprint)
        .ok_or_else(|| tls("a confirmed SHA-256 fingerprint is required"))?;
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { expected }))
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

fn reject_self(local: SocketAddr, remote: SocketAddr) -> Result<(), TailnetError> {
    let ip = remote.ip().to_canonical();
    if ip.is_loopback() || ip == local.ip().to_canonical() {
        return Err(TailnetError::PeerNotVerified(ip.to_string()));
    }
    Ok(())
}

async fn verify_endpoint(
    local: SocketAddr,
    remote: SocketAddr,
) -> Result<VerifiedPeer, TailnetError> {
    reject_self(local, remote)?;
    let IpAddr::V4(ip) = validate_bind_addr(remote)?.ip() else {
        return Err(TailnetError::ForbiddenBindAddress(remote));
    };
    let IpAddr::V4(own) = validate_bind_addr(local)?.ip() else {
        return Err(TailnetError::ForbiddenBindAddress(local));
    };
    tokio::task::spawn_blocking(move || {
        CliTailscaleClient::new()
            .with_timeout(HANDSHAKE_CLI_TIMEOUT)
            .verified_connection(own, ip)
    })
    .await
    .map_err(tls)?
}

pub struct TailnetTlsListener {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    #[cfg(test)]
    loopback: bool,
}

impl TailnetTlsListener {
    pub async fn bind(
        addr: SocketAddr,
        identity: impl Borrow<TlsIdentity>,
    ) -> Result<Self, TailnetError> {
        let addr = validate_bind_addr(addr)?;
        let IpAddr::V4(ip) = addr.ip() else {
            return Err(TailnetError::ForbiddenBindAddress(addr));
        };
        tokio::task::spawn_blocking(move || CliTailscaleClient::new().validate_local_ip(ip))
            .await
            .map_err(tls)??;
        let config = build_tls13_server_config(identity.borrow())?;
        let listener = TcpListener::bind(addr).await.map_err(tls)?;
        Ok(Self {
            listener,
            acceptor: TlsAcceptor::from(config),
            #[cfg(test)]
            loopback: false,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TailnetError> {
        self.listener.local_addr().map_err(tls)
    }

    #[cfg(test)]
    async fn bind_loopback_for_test(config: Arc<ServerConfig>) -> Self {
        Self {
            listener: TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap(),
            acceptor: TlsAcceptor::from(config),
            loopback: true,
        }
    }

    pub async fn accept(&self) -> Result<(TailnetTlsStream, VerifiedPeer), TailnetError> {
        let (socket, local, remote) = self.accept_tcp().await?;
        self.finish_accept(socket, local, remote).await
    }

    /// Return an unauthenticated socket, the local endpoint, then the remote endpoint.
    /// `Tls` means that the listener itself failed.
    pub async fn accept_tcp(&self) -> Result<(TcpStream, SocketAddr, SocketAddr), TailnetError> {
        let (socket, remote) = self.listener.accept().await.map_err(accept_failed)?;
        // From here on it is about this connection, and the listener works.
        let failed = |e: std::io::Error| TailnetError::PeerNotVerified(e.to_string());
        let local = socket.local_addr().map_err(failed)?;
        let check = reject_self(local, remote);
        #[cfg(test)]
        let check = if self.loopback { Ok(()) } else { check };
        check?;
        socket.set_nodelay(true).map_err(failed)?;
        Ok((socket, local, remote))
    }

    /// Recheck the endpoints before using them as the basis for authentication.
    pub async fn finish_accept(
        &self,
        socket: TcpStream,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Result<(TailnetTlsStream, VerifiedPeer), TailnetError> {
        let failed = |e: std::io::Error| TailnetError::PeerNotVerified(e.to_string());
        if local != self.local_addr()?
            || local != socket.local_addr().map_err(failed)?
            || remote != socket.peer_addr().map_err(failed)?
        {
            return Err(TailnetError::PeerNotVerified(
                "socket endpoint mismatch".into(),
            ));
        }
        socket.set_nodelay(true).map_err(failed)?;
        timeout(HANDSHAKE, async {
            let verify = verify_endpoint(local, remote);
            #[cfg(test)]
            let verify = async {
                if self.loopback {
                    Ok(VerifiedPeer {
                        peer_id: "loopback".into(),
                        tailnet_name: "test".into(),
                        tags: Vec::new(),
                        tags_verified: false,
                        tailscale_ip: Ipv4Addr::LOCALHOST,
                        host_name: "test".into(),
                        dns_name: "test".into(),
                        verified_at_unix: 0,
                        ttl_secs: u64::MAX,
                    })
                } else {
                    verify.await
                }
            };
            let peer = verify.await?;
            let session = self.acceptor.accept(socket).await.map_err(tls)?;
            Ok((TlsStream::Server(session), peer))
        })
        .await
        .map_err(tls)?
    }
}

pub struct TailnetTlsClient;
impl TailnetTlsClient {
    pub async fn connect(
        addr: SocketAddr,
        expected_fingerprint_sha256: Option<String>,
    ) -> Result<TailnetTlsStream, TailnetError> {
        Self::connect_verified(addr, expected_fingerprint_sha256)
            .await
            .map(|(stream, _)| stream)
    }

    /// Return the identity verified for this socket without a second CLI lookup.
    pub async fn connect_verified(
        addr: SocketAddr,
        expected_fingerprint_sha256: Option<String>,
    ) -> Result<(TailnetTlsStream, VerifiedPeer), TailnetError> {
        validate_bind_addr(addr)?;
        let config = build_tls13_client_config(expected_fingerprint_sha256)?;
        timeout(HANDSHAKE, async {
            let socket = TcpStream::connect(addr).await.map_err(tls)?;
            let _ = socket.set_nodelay(true);
            let peer = verify_endpoint(
                socket.local_addr().map_err(tls)?,
                socket.peer_addr().map_err(tls)?,
            )
            .await?;
            let stream = connect_socket(socket, config).await?;
            Ok((stream, peer))
        })
        .await
        .map_err(tls)?
    }
}

async fn connect_socket(
    socket: TcpStream,
    config: Arc<ClientConfig>,
) -> Result<TailnetTlsStream, TailnetError> {
    let _ = socket.set_nodelay(true);
    let name = ServerName::IpAddress(socket.peer_addr().map_err(tls)?.ip().into());
    let session = TlsConnector::from(config)
        .connect(name, socket)
        .await
        .map_err(tls)?;
    Ok(TlsStream::Client(session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{
        server::{ClientHello, ResolvesServerCert},
        sign::CertifiedKey,
        ProtocolVersion,
    };
    fn identity() -> TlsIdentity {
        TlsIdentity::generate_self_signed("host", Ipv4Addr::new(100, 64, 1, 2)).unwrap()
    }
    #[derive(Debug)]
    struct WrongSigner(Arc<CertifiedKey>);
    impl ResolvesServerCert for WrongSigner {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
    }
    async fn handshake(
        server: Arc<ServerConfig>,
        client: Arc<ClientConfig>,
    ) -> Result<(TailnetTlsStream, TailnetTlsStream), TailnetError> {
        let listener = TailnetTlsListener::bind_loopback_for_test(server).await;
        let addr = listener.local_addr()?;
        let (accepted, connected) = tokio::join!(listener.accept(), async {
            let s = TcpStream::connect(addr).await.map_err(tls)?;
            connect_socket(s, client).await
        });
        let conn = connected?;
        let (incoming, _) = accepted?;
        Ok((conn, incoming))
    }
    #[tokio::test]
    async fn self_is_denied_before_cli_and_handshake() {
        let local = "100.64.0.1:41730".parse().unwrap();
        for remote in [
            "100.64.0.1:57222",
            "127.0.0.9:7890",
            "[::1]:1234",
            "[::ffff:100.64.0.1]:1234",
        ] {
            assert!(matches!(
                verify_endpoint(local, remote.parse().unwrap()).await,
                Err(TailnetError::PeerNotVerified(_))
            ));
        }
        let server = build_tls13_server_config(&identity()).unwrap();
        let mut listener = TailnetTlsListener::bind_loopback_for_test(server).await;
        listener.loopback = false;
        let _client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        assert!(matches!(
            listener.accept_tcp().await,
            Err(TailnetError::PeerNotVerified(_))
        ));
    }

    #[test]
    fn a_peer_that_is_gone_before_the_accept_is_no_fault_of_the_listener() {
        let failed = |code| accept_failed(std::io::Error::from_raw_os_error(code));
        // WSAECONNABORTED and WSAECONNRESET.
        for code in [10053, 10054] {
            assert!(matches!(failed(code), TailnetError::PeerNotVerified(_)));
        }
        // WSAEMFILE, WSAENETDOWN and WSAENOTSOCK.
        for code in [10024, 10050, 10038] {
            assert!(matches!(failed(code), TailnetError::Tls(_)), "{code}");
        }
    }

    #[tokio::test]
    async fn verified_connect_rejects_invalid_endpoints_and_mandatory_pin_omission() {
        let addr = "127.0.0.1:41730".parse().unwrap();
        assert!(matches!(
            TailnetTlsClient::connect_verified(addr, None).await,
            Err(TailnetError::ForbiddenBindAddress(_))
        ));
        let addr = "100.64.0.1:41730".parse().unwrap();
        for error in [
            TailnetTlsClient::connect_verified(addr, None)
                .await
                .unwrap_err(),
            TailnetTlsClient::connect(addr, None).await.unwrap_err(),
        ] {
            assert!(matches!(error, TailnetError::Tls(ref s) if s.contains("confirmed SHA-256")));
        }
    }

    #[tokio::test]
    async fn split_accept_checks_addresses_and_does_not_wait_for_an_idle_peer() {
        let id = identity();
        let server = build_tls13_server_config(&id).unwrap();
        let listener = TailnetTlsListener::bind_loopback_for_test(server).await;
        let addr = listener.local_addr().unwrap();
        let idle = TcpStream::connect(addr).await.unwrap();
        let (first, local, remote) = listener.accept_tcp().await.unwrap();
        assert!(first.nodelay().unwrap());
        assert_eq!((local, remote), (addr, idle.local_addr().unwrap()));
        let client = build_tls13_client_config(Some(id.fingerprint_sha256.clone())).unwrap();
        let serve = async {
            let (socket, local, remote) = listener.accept_tcp().await.unwrap();
            assert!(socket.nodelay().unwrap());
            socket.set_nodelay(false).unwrap();
            listener.finish_accept(socket, local, remote).await.unwrap()
        };
        let connect = async {
            connect_socket(TcpStream::connect(addr).await.unwrap(), client)
                .await
                .unwrap()
        };
        let ((incoming, peer), outgoing) = timeout(Duration::from_secs(5), async {
            tokio::join!(serve, connect)
        })
        .await
        .unwrap();
        assert_eq!(peer.peer_id, "loopback");
        for stream in [incoming, outgoing] {
            assert!(stream.get_ref().0.nodelay().unwrap());
            assert_eq!(
                stream.get_ref().1.protocol_version(),
                Some(ProtocolVersion::TLSv1_3)
            );
        }
        assert!(matches!(
            listener.finish_accept(first, local, addr).await,
            Err(TailnetError::PeerNotVerified(_))
        ));
    }

    #[tokio::test]
    async fn nodelay_on_both_tls_sockets() {
        let id = identity();
        let server = build_tls13_server_config(&id).unwrap();
        let client = build_tls13_client_config(Some(id.fingerprint_sha256.clone())).unwrap();
        let (outgoing, incoming) = handshake(server, client).await.unwrap();
        assert!(
            outgoing.get_ref().0.nodelay().unwrap(),
            "client TCP_NODELAY"
        );
        assert!(
            incoming.get_ref().0.nodelay().unwrap(),
            "server TCP_NODELAY"
        );
    }
    #[tokio::test]
    async fn tls13_only_and_pin_required() {
        let id = identity();
        let server = build_tls13_server_config(&id).unwrap();
        let client = build_tls13_client_config(Some(id.fingerprint_sha256.clone())).unwrap();
        let (outgoing, incoming) = handshake(server.clone(), client).await.unwrap();
        for stream in [outgoing, incoming] {
            assert_eq!(
                stream.get_ref().1.protocol_version(),
                Some(ProtocolVersion::TLSv1_3)
            );
        }
        assert!(build_tls13_client_config(None).is_err());
        let wrong = build_tls13_client_config(Some("00".repeat(32))).unwrap();
        let err = handshake(server.clone(), wrong).await.unwrap_err();
        assert!(err.to_string().contains("fingerprint mismatch"));
        let legacy = ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let error = handshake(server, Arc::new(legacy))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.to_lowercase().contains("protocolversion")
                || error.to_lowercase().contains("protocol version"),
            "{error}"
        );
        assert!(
            TailnetTlsListener::bind("127.0.0.1:41730".parse().unwrap(), &id)
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn valid_pin_does_not_replace_handshake_signature() {
        let id = identity();
        let mut server = build_tls13_server_config(&id).unwrap();
        let other = identity();
        let signer = rustls::crypto::ring::sign::any_supported_type(
            &PrivatePkcs8KeyDer::from(other.key_der.clone()).into(),
        )
        .unwrap();
        Arc::make_mut(&mut server).cert_resolver = Arc::new(WrongSigner(Arc::new(
            CertifiedKey::new(vec![id.cert_der.clone().into()], signer),
        )));
        let client = build_tls13_client_config(Some(id.fingerprint_sha256.clone())).unwrap();
        let err = handshake(server, client).await.unwrap_err().to_string();
        assert!(err.to_lowercase().contains("signature"), "{err}");
    }
}
