//! A direct path between the two PCs for a tunnel, so data doesn't have to go through the relay (lower latency,
//! no relay bandwidth). Tried after the tunnel's handshake; if it doesn't work within a few seconds (a strict NAT
//! on either side, UDP blocked), the tunnel simply stays on the relay.
//!
//! How: each side binds a UDP socket and lists the addresses the other could reach it at: its LAN address, and its
//! public address as the relay sees it (the relay answers a small UDP "what's my address" request). The lists are
//! swapped inside the end-to-end encrypted channel. The owner punches holes toward the developer's addresses and
//! listens for QUIC; the developer connects to the owner's addresses, all at once, and the first that answers wins.
//!
//! The QUIC connection is pinned both ways through the encrypted channel: the owner's certificate is made for this
//! one session and its SHA-256 is in the owner's list, so the developer accepts nothing else; the developer then
//! sends a one-time token from that list as the first bytes, so the owner accepts nobody else. The data itself
//! stays inside the same Noise channel as on the relay.

use super::e2e;
use bytes::Bytes;
use futures_util::{Sink, Stream};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;
use tokio::io::Join;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

/// How long to try before staying on the relay.
pub const TRY_FOR: Duration = Duration::from_secs(3);
use adbqr_proto::{REFLECT_LEN, REFLECT_MAGIC};
const TOKEN_LEN: usize = 32;

/// What each side tells the other, inside the encrypted channel. An empty list means "relay only".
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Offer {
    pub addrs: Vec<String>,
    /// Owner only: SHA-256 of its QUIC certificate, base64url.
    #[serde(default)]
    pub cert: String,
    /// Owner only: what the developer sends first on the QUIC stream, base64url.
    #[serde(default)]
    pub token: String,
}

/// Developer → owner after trying: whether it got through directly.
#[derive(Serialize, Deserialize)]
pub struct Tried {
    pub direct: bool,
}

/// Owner → developer: whether it got the developer's stream too, so both switch, or neither does.
#[derive(Serialize, Deserialize)]
pub struct Agreed {
    pub direct: bool,
}

/// How long each side waits for the other's next step while agreeing on the path.
const STEP: Duration = Duration::from_secs(10);

/// The owner's side of choosing the path, right after telling the developer the phone is ready. `Ok(None)` means
/// stay on the relay; `Err` means the relay link broke meanwhile.
pub async fn owner_path<L: e2e::Link>(
    ws: &mut L,
    channel: &e2e::Channel,
    relay_udp: Option<SocketAddr>,
    enabled: bool,
) -> Result<Option<QuicLink>, e2e::Error> {
    let listener = if enabled { local(relay_udp).await.ok().and_then(|l| Listener::new(l).ok()) } else { None };
    channel.send_json(ws, &listener.as_ref().map(Listener::offer).unwrap_or_default()).await?;
    let theirs: Offer = channel.recv_json(ws, STEP).await?;
    let peer = parse_addrs(&theirs.addrs);
    let accepting = listener.filter(|_| !peer.is_empty()).map(|l| tokio::spawn(l.accept(peer)));
    let tried: Tried = channel.recv_json(ws, TRY_FOR + STEP).await?;
    let link = match accepting {
        Some(task) if tried.direct => task.await.ok().flatten(),
        Some(task) => {
            task.abort();
            None
        }
        None => None,
    };
    channel.send_json(ws, &Agreed { direct: link.is_some() }).await?;
    Ok(link)
}

/// The developer's side of choosing the path, right after the phone is ready.
pub async fn developer_path<L: e2e::Link>(
    ws: &mut L,
    channel: &e2e::Channel,
    relay_udp: Option<SocketAddr>,
    enabled: bool,
) -> Result<Option<QuicLink>, e2e::Error> {
    let local = if enabled { local(relay_udp).await.ok() } else { None };
    let mine = Offer { addrs: local.iter().flat_map(|l| &l.addrs).map(SocketAddr::to_string).collect(), ..Offer::default() };
    channel.send_json(ws, &mine).await?;
    let theirs: Offer = channel.recv_json(ws, STEP).await?;
    let link = match local {
        Some(local) if !theirs.addrs.is_empty() => connect(local, &theirs).await,
        _ => None,
    };
    channel.send_json(ws, &Tried { direct: link.is_some() }).await?;
    let agreed: Agreed = channel.recv_json(ws, TRY_FOR + STEP).await?;
    Ok(link.filter(|_| agreed.direct))
}

/// This PC's main LAN address: the one a connection to the internet would leave from. Sends nothing.
fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?; // TEST-NET-1: never routed, only picks the interface
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// Asks the relay's UDP helper which address this socket shows up as.
async fn reflect(socket: &tokio::net::UdpSocket, relay: SocketAddr) -> Option<SocketAddr> {
    let mut ask = REFLECT_MAGIC.to_vec();
    ask.resize(REFLECT_LEN, 0);
    let mut buf = [0u8; 128];
    for _ in 0..3 {
        socket.send_to(&ask, relay).await.ok()?;
        if let Ok(Ok((n, from))) = tokio::time::timeout(Duration::from_millis(300), socket.recv_from(&mut buf)).await {
            if from == relay && buf[..n].starts_with(REFLECT_MAGIC) {
                return std::str::from_utf8(&buf[REFLECT_MAGIC.len()..n]).ok()?.parse().ok();
            }
        }
    }
    None
}

/// One side's socket and the addresses it can be reached at.
pub struct Local {
    socket: tokio::net::UdpSocket,
    pub addrs: Vec<SocketAddr>,
}

/// Binds a socket and works out its addresses. `relay_udp` is the relay's UDP helper, if it has one.
pub async fn local(relay_udp: Option<SocketAddr>) -> io::Result<Local> {
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let port = socket.local_addr()?.port();
    let mut addrs = Vec::new();
    if let Some(ip) = lan_ip() {
        addrs.push(SocketAddr::new(ip, port));
    }
    // Both on one PC (tests, or sharing with yourself).
    addrs.push(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port));
    if let Some(relay) = relay_udp {
        if let Some(public) = reflect(&socket, relay).await {
            if !addrs.contains(&public) {
                addrs.push(public);
            }
        }
    }
    Ok(Local { socket, addrs })
}

pub fn parse_addrs(addrs: &[String]) -> Vec<SocketAddr> {
    addrs.iter().filter_map(|a| a.parse().ok()).take(8).collect()
}

fn transport() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(10)));
    t.max_idle_timeout(Some(quinn::IdleTimeout::try_from(Duration::from_secs(60)).expect("idle timeout")));
    t
}

/// The owner's side, before sending its offer: a certificate and token for this session.
pub struct Listener {
    local: Local,
    cert: rustls::pki_types::CertificateDer<'static>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
    token: Vec<u8>,
}

impl Listener {
    pub fn new(local: Local) -> Result<Listener, String> {
        let made = rcgen::generate_simple_self_signed(vec!["adbqr".to_string()]).map_err(|e| e.to_string())?;
        let cert = made.cert.der().clone();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()).into();
        Ok(Listener { local, cert, key, token: adbqr_proto::auth::new_challenge().to_vec() })
    }

    pub fn offer(&self) -> Offer {
        Offer {
            addrs: self.local.addrs.iter().map(SocketAddr::to_string).collect(),
            cert: e2e::encode(&Sha256::digest(&self.cert)),
            token: e2e::encode(&self.token),
        }
    }

    /// Punches toward the developer's addresses and waits for its QUIC stream with the right token.
    pub async fn accept(self, peer: Vec<SocketAddr>) -> Option<QuicLink> {
        for _ in 0..3 {
            for addr in &peer {
                let _ = self.local.socket.send_to(b"adbqr-punch", addr).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .ok()?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert], self.key)
            .ok()?;
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).ok()?;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        config.transport_config(Arc::new(transport()));
        let socket = self.local.socket.into_std().ok()?;
        let endpoint = quinn::Endpoint::new(quinn::EndpointConfig::default(), Some(config), socket, Arc::new(quinn::TokioRuntime)).ok()?;
        let token = self.token;
        let found = tokio::time::timeout(TRY_FOR + Duration::from_secs(2), async {
            while let Some(incoming) = endpoint.accept().await {
                let Ok(conn) = incoming.await else { continue };
                let Ok(Ok((send, mut recv))) = tokio::time::timeout(Duration::from_secs(2), conn.accept_bi()).await else { continue };
                let mut got = [0u8; TOKEN_LEN];
                let read = tokio::time::timeout(Duration::from_secs(2), recv.read_exact(&mut got)).await;
                if matches!(read, Ok(Ok(_))) && got[..] == token[..] {
                    return Some(QuicLink::new(send, recv, conn, endpoint.clone()));
                }
                conn.close(1u32.into(), b"wrong token");
            }
            None
        })
        .await;
        found.ok().flatten()
    }
}

/// The developer's side: connects to all of the owner's addresses at once and keeps the first that works.
pub async fn connect(local: Local, offer: &Offer) -> Option<QuicLink> {
    let peer = parse_addrs(&offer.addrs);
    let cert = e2e::decode(&offer.cert)?;
    let token = e2e::decode(&offer.token)?;
    if peer.is_empty() || token.len() != TOKEN_LEN {
        return None;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(Pinned { sha256: cert, provider: provider.clone() });
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).ok()?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(Arc::new(transport()));
    let socket = local.socket.into_std().ok()?;
    let mut endpoint = quinn::Endpoint::new(quinn::EndpointConfig::default(), None, socket, Arc::new(quinn::TokioRuntime)).ok()?;
    endpoint.set_default_client_config(config);

    let attempts = peer.into_iter().filter_map(|addr| endpoint.connect(addr, "adbqr").ok()).map(|connecting| {
        Box::pin(async move {
            let conn = connecting.await.ok()?;
            let (mut send, recv) = conn.open_bi().await.ok()?;
            Some((conn, send.write_all(&[]).await.ok().map(|_| send)?, recv))
        })
    });
    let first = async {
        let mut pending: Vec<_> = attempts.collect();
        while !pending.is_empty() {
            let (result, _, rest) = futures_util::future::select_all(pending).await;
            if let Some(found) = result {
                return Some(found);
            }
            pending = rest;
        }
        None
    };
    let (conn, mut send, recv) = tokio::time::timeout(TRY_FOR, first).await.ok().flatten()?;
    send.write_all(&token).await.ok()?;
    Some(QuicLink::new(send, recv, conn, endpoint))
}

/// Accepts exactly one certificate: the one whose SHA-256 came through the encrypted channel.
#[derive(Debug)]
struct Pinned {
    sha256: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity.as_ref())[..] == self.sha256[..] {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("not the owner's certificate for this session".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

type Frames = Framed<Join<quinn::RecvStream, quinn::SendStream>, LengthDelimitedCodec>;

/// A QUIC stream that behaves like the relay's WebSocket for [`e2e::pump`]: each binary message is one
/// length-prefixed frame; a ping is an empty frame and comes out the other end as a pong.
pub struct QuicLink {
    frames: Frames,
    // Kept so the connection and its socket live as long as the link.
    _conn: quinn::Connection,
    _endpoint: quinn::Endpoint,
}

impl QuicLink {
    fn new(send: quinn::SendStream, recv: quinn::RecvStream, conn: quinn::Connection, endpoint: quinn::Endpoint) -> QuicLink {
        let codec = LengthDelimitedCodec::builder().max_frame_length(adbqr_proto::MAX_FRAME).new_codec();
        QuicLink { frames: Framed::new(tokio::io::join(recv, send), codec), _conn: conn, _endpoint: endpoint }
    }
}

fn io_err(e: io::Error) -> tungstenite::Error {
    tungstenite::Error::Io(e)
}

impl Stream for QuicLink {
    type Item = Result<Message, tungstenite::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(match ready!(Pin::new(&mut self.frames).poll_next(cx)) {
            None => None,
            Some(Err(e)) => Some(Err(io_err(e))),
            Some(Ok(frame)) if frame.is_empty() => Some(Ok(Message::Pong(Bytes::new()))),
            Some(Ok(frame)) => Some(Ok(Message::Binary(frame.freeze()))),
        })
    }
}

impl Sink<Message> for QuicLink {
    type Error = tungstenite::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        <Frames as Sink<Bytes>>::poll_ready(Pin::new(&mut self.frames), cx).map_err(io_err)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        let frame = match item {
            Message::Binary(data) => data,
            Message::Ping(_) => Bytes::new(),
            // Closing is done by poll_close; other kinds don't occur here.
            _ => return Ok(()),
        };
        Pin::new(&mut self.frames).start_send(frame).map_err(io_err)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        <Frames as Sink<Bytes>>::poll_flush(Pin::new(&mut self.frames), cx).map_err(io_err)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        <Frames as Sink<Bytes>>::poll_close(Pin::new(&mut self.frames), cx).map_err(io_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};

    async fn pair() -> (Option<QuicLink>, Option<QuicLink>) {
        let listener = Listener::new(local(None).await.unwrap()).unwrap();
        let offer = listener.offer();
        let dev = local(None).await.unwrap();
        let dev_addrs = dev.addrs.clone();
        let owner = tokio::spawn(listener.accept(dev_addrs));
        let dev = connect(dev, &offer).await;
        (dev, owner.await.unwrap())
    }

    #[tokio::test]
    async fn direct_link_carries_frames_both_ways() {
        let (dev, owner) = pair().await;
        let (mut dev, mut owner) = (dev.expect("developer side"), owner.expect("owner side"));
        dev.send(Message::Binary(Bytes::from_static(b"hello"))).await.unwrap();
        assert_eq!(owner.next().await.unwrap().unwrap(), Message::Binary(Bytes::from_static(b"hello")));
        owner.send(Message::Ping(Bytes::new())).await.unwrap();
        assert!(matches!(dev.next().await.unwrap().unwrap(), Message::Pong(_)));
        let big = Bytes::from(vec![9u8; 100_000]);
        owner.send(Message::Binary(big.clone())).await.unwrap();
        assert_eq!(dev.next().await.unwrap().unwrap(), Message::Binary(big));
    }

    #[tokio::test]
    async fn another_certificate_is_refused() {
        let listener = Listener::new(local(None).await.unwrap()).unwrap();
        let mut offer = listener.offer();
        offer.cert = e2e::encode(&[0u8; 32]);
        let dev = local(None).await.unwrap();
        let dev_addrs = dev.addrs.clone();
        let owner = tokio::spawn(listener.accept(dev_addrs));
        assert!(connect(dev, &offer).await.is_none());
        assert!(owner.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_wrong_token_is_refused() {
        let listener = Listener::new(local(None).await.unwrap()).unwrap();
        let mut offer = listener.offer();
        offer.token = e2e::encode(&[7u8; TOKEN_LEN]);
        let dev = local(None).await.unwrap();
        let dev_addrs = dev.addrs.clone();
        let owner = tokio::spawn(listener.accept(dev_addrs));
        let _dev = connect(dev, &offer).await; // gets through TLS, but the owner won't take it
        assert!(owner.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_relay_helper_reports_the_address() {
        let helper = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let helper_addr = helper.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 128];
            let (n, from) = helper.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, REFLECT_LEN);
            let mut reply = REFLECT_MAGIC.to_vec();
            reply.extend_from_slice(from.to_string().as_bytes());
            helper.send_to(&reply, from).await.unwrap();
        });
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(reflect(&socket, helper_addr).await, Some(socket.local_addr().unwrap()));
    }
}
