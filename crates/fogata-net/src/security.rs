//! How connections are secured, and why each kind is safe from traffic recorded now and
//! decrypted later by a quantum computer.
//!
//! QUIC connections run TLS 1.3 from libp2p-tls, on rustls with aws-lc-rs: its first choice of
//! key exchange is the hybrid X25519MLKEM768 (X25519 and ML-KEM-768 together, safe while either
//! holds), and it still settles on X25519 with a peer that lacks ML-KEM. Every version released
//! so far has it.
//!
//! TCP and relayed connections offer the same TLS 1.3 first and Noise second, which every
//! version before this one has alone and whose key exchange is X25519 only: two current
//! versions settle on TLS, and so on the hybrid exchange; an older one asks for Noise and still
//! gets in. Which of the two is used is agreed in the clear, so someone in the path who rewrites
//! it can push a connection down to Noise, which is still authenticated and private today; only
//! a recording made in the meantime then waits for a quantum computer. Noise goes once versions
//! without TLS on TCP have to update.

use std::iter::{Chain, Map};

use either::Either;
use futures::{
    TryFutureExt,
    future::{self, MapOk},
};
use libp2p::{
    PeerId,
    core::{
        either::EitherFuture,
        upgrade::{InboundConnectionUpgrade, OutboundConnectionUpgrade, UpgradeInfo},
    },
    identity::Keypair,
    noise, tls,
};

pub(crate) type SetupError = Box<dyn std::error::Error + Send + Sync>;

/// The handshakes of TCP and relayed connections: TLS 1.3 with the hybrid exchange first, then
/// Noise for older versions.
pub(crate) fn upgrade(key: &Keypair) -> Result<Select<tls::Config, noise::Config>, SetupError> {
    Ok(Select(tls::Config::new(key)?, noise::Config::new(key)?))
}

/// Either of two handshakes, the first preferred when dialing; a listener takes whichever the
/// dialer asks for. libp2p's own (`SelectSecurityUpgrade`, MIT) is private to its builder,
/// which cannot wrap TCP as the node does (see `strangers::StrangerSetup`).
#[derive(Debug, Clone)]
pub(crate) struct Select<A, B>(A, B);

impl<A: UpgradeInfo, B: UpgradeInfo> UpgradeInfo for Select<A, B> {
    type Info = Either<A::Info, B::Info>;
    type InfoIter = Chain<
        Map<<A::InfoIter as IntoIterator>::IntoIter, fn(A::Info) -> Self::Info>,
        Map<<B::InfoIter as IntoIterator>::IntoIter, fn(B::Info) -> Self::Info>,
    >;

    fn protocol_info(&self) -> Self::InfoIter {
        let a = self.0.protocol_info().into_iter();
        let b = self.1.protocol_info().into_iter();
        a.map(Either::Left as fn(A::Info) -> _)
            .chain(b.map(Either::Right as fn(B::Info) -> _))
    }
}

type Selected<FA, FB, TA, TB> = MapOk<
    EitherFuture<FA, FB>,
    fn(future::Either<(PeerId, TA), (PeerId, TB)>) -> (PeerId, future::Either<TA, TB>),
>;

impl<C, A, B, TA, TB> InboundConnectionUpgrade<C> for Select<A, B>
where
    A: InboundConnectionUpgrade<C, Output = (PeerId, TA)>,
    B: InboundConnectionUpgrade<C, Output = (PeerId, TB)>,
{
    type Output = (PeerId, future::Either<TA, TB>);
    type Error = Either<A::Error, B::Error>;
    type Future = Selected<A::Future, B::Future, TA, TB>;

    fn upgrade_inbound(self, socket: C, info: Self::Info) -> Self::Future {
        match info {
            Either::Left(info) => EitherFuture::First(self.0.upgrade_inbound(socket, info)),
            Either::Right(info) => EitherFuture::Second(self.1.upgrade_inbound(socket, info)),
        }
        .map_ok(future::Either::factor_first)
    }
}

impl<C, A, B, TA, TB> OutboundConnectionUpgrade<C> for Select<A, B>
where
    A: OutboundConnectionUpgrade<C, Output = (PeerId, TA)>,
    B: OutboundConnectionUpgrade<C, Output = (PeerId, TB)>,
{
    type Output = (PeerId, future::Either<TA, TB>);
    type Error = Either<A::Error, B::Error>;
    type Future = Selected<A::Future, B::Future, TA, TB>;

    fn upgrade_outbound(self, socket: C, info: Self::Info) -> Self::Future {
        match info {
            Either::Left(info) => EitherFuture::First(self.0.upgrade_outbound(socket, info)),
            Either::Right(info) => EitherFuture::Second(self.1.upgrade_outbound(socket, info)),
        }
        .map_ok(future::Either::factor_first)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use futures::StreamExt;
    use libp2p::{
        Multiaddr, Swarm, SwarmBuilder,
        swarm::{SwarmEvent, dummy},
        tcp, yamux,
    };
    use rustls::{
        NamedGroup, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{CryptoProvider, aws_lc_rs},
        pki_types::{CertificateDer, ServerName, UnixTime},
        server::danger::{ClientCertVerified, ClientCertVerifier},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream, UdpSocket},
    };

    use super::*;

    /// TLS's numbers for the key exchanges (the IANA TLS Supported Groups registry).
    const X25519MLKEM768: u16 = 0x11ec;
    const X25519: u16 = 0x001d;

    // ---- A peer whose TLS lacks ML-KEM ----

    /// A provider with only the classical exchanges, as rustls on ring had them before ML-KEM.
    fn classical_provider() -> Arc<CryptoProvider> {
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![
            aws_lc_rs::kx_group::X25519,
            aws_lc_rs::kx_group::SECP256R1,
            aws_lc_rs::kx_group::SECP384R1,
        ];
        provider
            .cipher_suites
            .retain(|suite| suite.tls13().is_some());
        Arc::new(provider)
    }

    /// Takes any certificate: libp2p's own checks are on the side of the current peer.
    #[derive(Debug)]
    struct AnyCertificate(Arc<CryptoProvider>);

    impl AnyCertificate {
        fn schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    impl ServerCertVerifier for AnyCertificate {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.schemes()
        }
    }

    impl ClientCertVerifier for AnyCertificate {
        fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
            &[]
        }
        fn verify_client_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            Ok(ClientCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.schemes()
        }
    }

    /// A libp2p certificate and its key, as they are: rustls's own loading would refuse the
    /// critical extension that carries the libp2p identity.
    fn certified(
        provider: &CryptoProvider,
        certificate: CertificateDer<'static>,
        private_key: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> Arc<rustls::sign::SingleCertAndKey> {
        let key = provider.key_provider.load_private_key(private_key).unwrap();
        Arc::new(rustls::sign::CertifiedKey::new(vec![certificate], key).into())
    }

    /// A libp2p client (its certificate, its ALPN) whose TLS lacks ML-KEM.
    fn classical_client(key: &Keypair) -> rustls::ClientConfig {
        let (certificate, private_key) = tls::certificate::generate(key).unwrap();
        let provider = classical_provider();
        let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider.clone())))
            .with_client_cert_resolver(certified(&provider, certificate, private_key));
        config.alpn_protocols = vec![b"libp2p".to_vec()];
        config
    }

    /// A libp2p server whose TLS lacks ML-KEM.
    fn classical_server(key: &Keypair) -> rustls::ServerConfig {
        let (certificate, private_key) = tls::certificate::generate(key).unwrap();
        let provider = classical_provider();
        let mut config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(Arc::new(AnyCertificate(provider.clone())))
            .with_cert_resolver(certified(&provider, certificate, private_key));
        config.alpn_protocols = vec![b"libp2p".to_vec()];
        config
    }

    /// A QUIC handshake in memory between these TLS settings; the exchange both ends settled
    /// on.
    fn quic_handshake(
        client: rustls::ClientConfig,
        server: rustls::ServerConfig,
    ) -> Result<u16, rustls::Error> {
        use rustls::quic::{ClientConnection, ServerConnection, Version};
        let name = ServerName::try_from("l").unwrap();
        let params = b"transport parameters".to_vec();
        let mut client =
            ClientConnection::new(Arc::new(client), Version::V1, name, params.clone())?;
        let mut server = ServerConnection::new(Arc::new(server), Version::V1, params)?;
        // What one end has to send, passed on a key epoch at a time, as QUIC packets carry it.
        macro_rules! pass {
            ($from:expr, $to:expr) => {
                loop {
                    let mut bytes = Vec::new();
                    let key_change = $from.write_hs(&mut bytes);
                    if !bytes.is_empty() {
                        $to.read_hs(&bytes)?;
                    }
                    if key_change.is_none() {
                        break;
                    }
                }
            };
        }
        for _ in 0..8 {
            pass!(client, server);
            pass!(server, client);
            if !client.is_handshaking() && !server.is_handshaking() {
                let group = |g: Option<&'static dyn rustls::crypto::SupportedKxGroup>| {
                    u16::from(g.expect("an exchange was settled").name())
                };
                let ours = group(client.negotiated_key_exchange_group());
                assert_eq!(ours, group(server.negotiated_key_exchange_group()));
                return Ok(ours);
            }
        }
        panic!("the handshake did not end");
    }

    /// The TLS settings every QUIC connection of the node uses (libp2p-quic's `Config::new`
    /// makes them so) settle on the hybrid exchange between two current peers, and on X25519,
    /// still completing, with a peer whose TLS lacks ML-KEM on either side.
    #[test]
    fn quic_settles_on_the_hybrid_exchange_and_classical_peers_still_connect() {
        let (a, b) = (Keypair::generate_ed25519(), Keypair::generate_ed25519());
        let current_client = || tls::make_client_config(&a, None).unwrap();
        let current_server = || tls::make_server_config(&b).unwrap();
        assert_eq!(
            current_client().crypto_provider().kx_groups[0].name(),
            NamedGroup::X25519MLKEM768
        );
        assert_eq!(
            quic_handshake(current_client(), current_server()),
            Ok(X25519MLKEM768)
        );
        assert_eq!(
            quic_handshake(classical_client(&a), current_server()),
            Ok(X25519)
        );
        assert_eq!(
            quic_handshake(current_client(), classical_server(&b)),
            Ok(X25519)
        );
    }

    // ---- What goes over the wire ----

    /// The group of the key share in the first ServerHello among these handshake messages.
    fn server_hello_group(mut messages: &[u8]) -> Option<u16> {
        while messages.len() >= 4 {
            let len = u32::from_be_bytes([0, messages[1], messages[2], messages[3]]) as usize;
            let body = messages.get(4..4 + len)?;
            if messages[0] == 2 {
                // Version, random, session id, cipher suite, compression, extensions.
                let session_id = usize::from(*body.get(34)?);
                let mut extensions = body.get(35 + session_id + 3 + 2..)?;
                while extensions.len() >= 4 {
                    let kind = u16::from_be_bytes([extensions[0], extensions[1]]);
                    let len = usize::from(u16::from_be_bytes([extensions[2], extensions[3]]));
                    let data = extensions.get(4..4 + len)?;
                    if kind == 0x0033 {
                        return Some(u16::from_be_bytes([*data.first()?, *data.get(1)?]));
                    }
                    extensions = &extensions[4 + len..];
                }
                return None;
            }
            messages = &messages[4 + len..];
        }
        None
    }

    /// The group of the ServerHello in what a TCP server sent: a TLS handshake record after the
    /// protocol negotiation.
    fn tcp_server_hello_group(sent: &[u8]) -> Option<u16> {
        (0..sent.len().saturating_sub(6)).find_map(|at| {
            if sent[at..at + 3] != [0x16, 0x03, 0x03] || sent[at + 5] != 2 {
                return None;
            }
            let len = usize::from(u16::from_be_bytes([sent[at + 3], sent[at + 4]]));
            server_hello_group(sent.get(at + 5..at + 5 + len)?)
        })
    }

    /// A QUIC variable-length integer, taken off the front of `bytes`.
    fn varint(bytes: &mut &[u8]) -> Option<u64> {
        let len = 1usize << (bytes.first()? >> 6);
        let value = bytes
            .get(..len)?
            .iter()
            .enumerate()
            .fold(0u64, |n, (i, b)| {
                (n << 8) | u64::from(if i == 0 { b & 0x3f } else { *b })
            });
        *bytes = &bytes[len..];
        Some(value)
    }

    /// The group of the ServerHello a QUIC server sent in its Initial packets, opened with the
    /// keys anyone derives from the client's first destination connection id (RFC 9001 §5.2).
    fn quic_server_hello_group(client_first: &[u8], from_server: &[Vec<u8>]) -> Option<u16> {
        let dcid_len = usize::from(*client_first.get(5)?);
        let dcid = client_first.get(6..6 + dcid_len)?;
        let suite = aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256.tls13()?;
        let keys = rustls::quic::Keys::initial(
            rustls::quic::Version::V1,
            suite,
            suite.quic?,
            dcid,
            rustls::Side::Client,
        )
        .remote;
        let mut crypto: Vec<(u64, Vec<u8>)> = Vec::new();
        for datagram in from_server {
            let mut packet = &datagram[..];
            // Long-header packets, coalesced; a short header takes the rest of the datagram.
            while packet.first().is_some_and(|first| first & 0x80 != 0) {
                let first = packet[0];
                let kind = (first >> 4) & 0x03;
                let mut rest = packet.get(5..)?;
                for _ in 0..2 {
                    let len = usize::from(*rest.first()?);
                    rest = rest.get(1 + len..)?;
                }
                if kind == 0 {
                    let token = varint(&mut rest)? as usize;
                    rest = rest.get(token..)?;
                }
                let length = varint(&mut rest)? as usize;
                let pn_at = packet.len() - rest.len();
                let end = pn_at + length;
                if kind == 0 {
                    let mut first_plain = first;
                    let mut number = [0u8; 4];
                    number.copy_from_slice(packet.get(pn_at..pn_at + 4)?);
                    let sample = packet.get(pn_at + 4..pn_at + 20)?;
                    keys.header
                        .decrypt_in_place(sample, &mut first_plain, &mut number)
                        .ok()?;
                    let pn_len = usize::from(first_plain & 0x03) + 1;
                    let mut header = packet[..pn_at + pn_len].to_vec();
                    header[0] = first_plain;
                    header[pn_at..].copy_from_slice(&number[..pn_len]);
                    let pn = number[..pn_len]
                        .iter()
                        .fold(0u64, |n, b| (n << 8) | u64::from(*b));
                    let mut payload = packet.get(pn_at + pn_len..end)?.to_vec();
                    let mut frames = keys
                        .packet
                        .decrypt_in_place(pn, &header, &mut payload)
                        .ok()?;
                    while let Some(&frame) = frames.first() {
                        match frame {
                            // Padding, ping.
                            0x00 | 0x01 => frames = &frames[1..],
                            // Ack (with ECN counts for 0x03).
                            0x02 | 0x03 => {
                                frames = &frames[1..];
                                let (_largest, _delay) =
                                    (varint(&mut frames)?, varint(&mut frames)?);
                                let ranges = varint(&mut frames)?;
                                varint(&mut frames)?;
                                for _ in 0..2 * ranges + if frame == 0x03 { 3 } else { 0 } {
                                    varint(&mut frames)?;
                                }
                            }
                            0x06 => {
                                frames = &frames[1..];
                                let offset = varint(&mut frames)?;
                                let len = varint(&mut frames)? as usize;
                                crypto.push((offset, frames.get(..len)?.to_vec()));
                                frames = &frames[len..];
                            }
                            _ => return None,
                        }
                    }
                }
                packet = packet.get(end..)?;
            }
        }
        crypto.sort();
        let mut stream = Vec::new();
        for (offset, data) in crypto {
            if offset as usize <= stream.len() {
                let skip = stream.len() - offset as usize;
                stream.extend_from_slice(data.get(skip..).unwrap_or_default());
            }
        }
        server_hello_group(&stream)
    }

    #[test]
    fn varints_are_read_as_rfc_9000_has_them() {
        for (bytes, value) in [
            (&[0x25][..], 37),
            (&[0x7b, 0xbd], 15293),
            (&[0x9d, 0x7f, 0x3e, 0x7d], 494878333),
        ] {
            let mut rest = bytes;
            assert_eq!(varint(&mut rest), Some(value));
            assert!(rest.is_empty());
        }
    }

    // ---- Real connections ----

    #[derive(Debug, Default)]
    struct Recorded {
        to_server: Vec<Vec<u8>>,
        to_client: Vec<Vec<u8>>,
    }

    /// Passes UDP datagrams between one client and `server`, keeping a copy of each.
    async fn udp_relay(server: SocketAddr) -> (SocketAddr, Arc<Mutex<Recorded>>) {
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        back.connect(server).await.unwrap();
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let client = Arc::new(Mutex::new(None));
        let address = front.local_addr().unwrap();
        tokio::spawn({
            let (front, back, recorded, client) = (
                front.clone(),
                back.clone(),
                recorded.clone(),
                client.clone(),
            );
            async move {
                let mut buf = vec![0u8; 65536];
                while let Ok((n, from)) = front.recv_from(&mut buf).await {
                    *client.lock().unwrap() = Some(from);
                    recorded.lock().unwrap().to_server.push(buf[..n].to_vec());
                    let _ = back.send(&buf[..n]).await;
                }
            }
        });
        tokio::spawn({
            let recorded = recorded.clone();
            async move {
                let mut buf = vec![0u8; 65536];
                while let Ok(n) = back.recv(&mut buf).await {
                    recorded.lock().unwrap().to_client.push(buf[..n].to_vec());
                    let to = *client.lock().unwrap();
                    if let Some(to) = to {
                        let _ = front.send_to(&buf[..n], to).await;
                    }
                }
            }
        });
        (address, recorded)
    }

    /// Passes one TCP connection on to `server`, keeping a copy of what the server sends.
    async fn tcp_relay(server: SocketAddr) -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let copy = recorded.clone();
        tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(server).await.unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = server.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
            });
            let mut buf = vec![0u8; 65536];
            while let Ok(n @ 1..) = server_read.read(&mut buf).await {
                copy.lock().unwrap().extend_from_slice(&buf[..n]);
                if client_write.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
        (address, recorded)
    }

    /// A Fogata node on a free port, which it takes for both QUIC and TCP.
    fn start_node() -> (crate::NodeHandle, crate::NodeEvents, u16) {
        let port = loop {
            let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = udp.local_addr().unwrap().port();
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                break port;
            }
        };
        let (node, events) = crate::start(crate::NodeConfig {
            identity: Arc::new(fogata_crypto::DeviceIdentity::generate().unwrap()),
            groups: Vec::new(),
            friends: None,
            listen_port: port,
            bootstrap: Vec::new(),
            use_dht: false,
            use_mdns: false,
            bridge: false,
            peers: Vec::new(),
            remembered: Vec::new(),
            hidden: false,
            spill_dir: None,
        })
        .unwrap();
        (node, events, port)
    }

    /// Dials `address` and waits for the connection to be set up.
    async fn connects(swarm: &mut Swarm<dummy::Behaviour>, address: Multiaddr) -> bool {
        swarm.dial(address).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match swarm.select_next_some().await {
                    SwarmEvent::ConnectionEstablished { .. } => return true,
                    SwarmEvent::OutgoingConnectionError { error, .. } => {
                        panic!("the connection failed: {error}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    /// A peer with the node's own TCP (and QUIC, which is libp2p-quic's default).
    fn current_peer() -> Swarm<dummy::Behaviour> {
        SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_quic()
            .with_other_transport(crate::node::tcp_transport)
            .unwrap()
            .with_behaviour(|_| dummy::Behaviour)
            .unwrap()
            .build()
    }

    /// A peer as every version before this one has TCP: Noise alone.
    fn noise_only_peer() -> Swarm<dummy::Behaviour> {
        SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .unwrap()
            .with_behaviour(|_| dummy::Behaviour)
            .unwrap()
            .build()
    }

    /// A node and a peer with the current transports settle QUIC on the hybrid exchange, as
    /// the server's first packets show on the wire.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_settles_quic_on_the_hybrid_exchange() {
        let (_node, _events, port) = start_node();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (relay, recorded) = udp_relay(([127, 0, 0, 1], port).into()).await;
        let mut peer = current_peer();
        let address = format!("/ip4/127.0.0.1/udp/{}/quic-v1", relay.port());
        assert!(connects(&mut peer, address.parse().unwrap()).await);
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            quic_server_hello_group(&recorded.to_server[0], &recorded.to_client),
            Some(X25519MLKEM768)
        );
    }

    /// Over TCP a node and a peer with the current transports settle on TLS and its hybrid
    /// exchange; a peer with Noise alone, as every older version has it, still gets in.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_settles_tcp_on_the_hybrid_exchange_and_older_versions_still_connect() {
        let (_node, _events, port) = start_node();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (relay, recorded) = tcp_relay(([127, 0, 0, 1], port).into()).await;
        let mut peer = current_peer();
        let address = format!("/ip4/127.0.0.1/tcp/{}", relay.port());
        assert!(connects(&mut peer, address.parse().unwrap()).await);
        assert_eq!(
            tcp_server_hello_group(&recorded.lock().unwrap()),
            Some(X25519MLKEM768)
        );

        let (relay, recorded) = tcp_relay(([127, 0, 0, 1], port).into()).await;
        let mut older = noise_only_peer();
        let address = format!("/ip4/127.0.0.1/tcp/{}", relay.port());
        assert!(connects(&mut older, address.parse().unwrap()).await);
        assert_eq!(tcp_server_hello_group(&recorded.lock().unwrap()), None);
    }

    /// A current peer dialing an older version over TCP falls back to Noise and gets in.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_current_peer_reaches_an_older_version_over_tcp() {
        let mut older = noise_only_peer();
        older
            .listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .unwrap();
        let listening = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = older.select_next_some().await {
                break address;
            }
        };
        let accepted = tokio::spawn(async move {
            loop {
                if let SwarmEvent::ConnectionEstablished { .. } = older.select_next_some().await {
                    return;
                }
            }
        });
        let mut peer = current_peer();
        assert!(connects(&mut peer, listening).await);
        tokio::time::timeout(Duration::from_secs(20), accepted)
            .await
            .expect("the older version took the connection")
            .unwrap();
    }
}
