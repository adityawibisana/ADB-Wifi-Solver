//! End-to-end encryption between the two adbqr PCs, over a relay session. The relay only sees ciphertext.
//!
//! Each install has a long-term X25519 key pair (its identity).
//! - **Pairing** (first contact, by 6-digit code): SPAKE2 turns the code into a strong shared key, which is the PSK
//!   of a `Noise_XXpsk3` handshake. Both sides learn each other's identity key; a wrong code fails the handshake.
//!   A passive observer can't brute-force the code offline, because SPAKE2 messages don't reveal it.
//! - **Tunnels** (every later connection): `Noise_IK`. The developer already knows the sharer's key, and the sharer
//!   checks the developer's key against the phone's agreed devices before answering.
//!
//! After the handshake, every binary frame is one Noise transport message.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{de::DeserializeOwned, Serialize};
use snow::{Builder, HandshakeState, TransportState};
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{self, Message};

const PAIR_PATTERN: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
const TUNNEL_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const PAIR_PROLOGUE: &[u8] = b"adbqr-pair-v1";
const TUNNEL_PROLOGUE: &[u8] = b"adbqr-tunnel-v1";
/// Plaintext per data frame. Noise allows up to 65535 bytes per message.
const CHUNK: usize = 16 * 1024;
const TAG: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// WebSocket pings on an idle tunnel, so proxies in front of the relay (nginx closes idle ones after 60 s by
/// default) and NAT routers don't drop a quiet adb connection.
pub const KEEPALIVE: Duration = Duration::from_secs(20);

/// A WebSocket to the relay, in either direction (client or, in tests, server).
pub trait Link: Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message, Error = tungstenite::Error> + Unpin + Send {}
impl<T> Link for T where T: Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message, Error = tungstenite::Error> + Unpin + Send {}

/// This install's long-term key pair, base64url in `remote.json`.
#[derive(Clone)]
pub struct Identity {
    pub private: Vec<u8>,
    pub public: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Identity {
        let pair = Builder::new(TUNNEL_PATTERN.parse().unwrap()).generate_keypair().expect("X25519 key pair");
        Identity { private: pair.private, public: pair.public }
    }
}

pub fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// A short, readable fingerprint of a key, to tell devices apart: `3F9A-C2E1`.
pub fn fingerprint(key: &[u8]) -> String {
    let hex: String = key.iter().take(4).map(|b| format!("{b:02X}")).collect();
    format!("{}-{}", &hex[..4], &hex[4..])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The other side closed before the handshake finished. During pairing, usually a wrong code.
    Closed,
    /// The other side's key isn't one this side accepts.
    NotAllowed,
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::Closed => f.write_str("the other side closed the connection"),
            Error::NotAllowed => f.write_str("not an agreed device"),
            Error::Failed(e) => f.write_str(e),
        }
    }
}

fn failed(e: impl std::fmt::Display) -> Error {
    Error::Failed(e.to_string())
}

async fn send_frame<L: Link>(link: &mut L, data: Vec<u8>) -> Result<(), Error> {
    link.send(Message::Binary(data.into())).await.map_err(|_| Error::Closed)
}

async fn recv_frame<L: Link>(link: &mut L) -> Result<Vec<u8>, Error> {
    loop {
        match link.next().await {
            Some(Ok(Message::Binary(data))) => return Ok(data.to_vec()),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err(Error::Closed),
            Some(Ok(_)) => continue,
        }
    }
}

async fn recv_frame_within<L: Link>(link: &mut L) -> Result<Vec<u8>, Error> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, recv_frame(link)).await.map_err(|_| failed("the other side stopped answering"))?
}

async fn write_handshake<L: Link>(link: &mut L, noise: &mut HandshakeState) -> Result<(), Error> {
    let mut buf = vec![0u8; 1024];
    let len = noise.write_message(&[], &mut buf).map_err(failed)?;
    buf.truncate(len);
    send_frame(link, buf).await
}

async fn read_handshake<L: Link>(link: &mut L, noise: &mut HandshakeState) -> Result<(), Error> {
    let frame = recv_frame_within(link).await?;
    let mut buf = vec![0u8; frame.len()];
    noise.read_message(&frame, &mut buf).map(|_| ()).map_err(|_| Error::Closed)
}

/// An established encrypted channel.
pub struct Channel {
    state: Arc<Mutex<TransportState>>,
    remote: Vec<u8>,
}

impl Channel {
    fn new(noise: HandshakeState) -> Result<Channel, Error> {
        let remote = noise.get_remote_static().map(<[u8]>::to_vec).unwrap_or_default();
        let state = noise.into_transport_mode().map_err(failed)?;
        Ok(Channel { state: Arc::new(Mutex::new(state)), remote })
    }

    /// The other side's identity key.
    pub fn remote_key(&self) -> &[u8] {
        &self.remote
    }

    fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out = vec![0u8; plain.len() + TAG];
        let len = self.state.lock().unwrap().write_message(plain, &mut out).map_err(failed)?;
        out.truncate(len);
        Ok(out)
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, Error> {
        let mut out = vec![0u8; sealed.len()];
        let len = self.state.lock().unwrap().read_message(sealed, &mut out).map_err(|_| failed("a frame didn't decrypt"))?;
        out.truncate(len);
        Ok(out)
    }

    pub async fn send_json<L: Link, T: Serialize>(&self, link: &mut L, value: &T) -> Result<(), Error> {
        let sealed = self.seal(&serde_json::to_vec(value).map_err(failed)?)?;
        send_frame(link, sealed).await
    }

    /// The next message, waiting up to `timeout`.
    pub async fn recv_json<L: Link, T: DeserializeOwned>(&self, link: &mut L, timeout: Duration) -> Result<T, Error> {
        let frame = tokio::time::timeout(timeout, recv_frame(link)).await.map_err(|_| failed("no answer in time"))??;
        serde_json::from_slice(&self.open(&frame)?).map_err(failed)
    }

    /// Like [`Channel::recv_json`], for a long wait (a person deciding): pings the relay every [`KEEPALIVE`]
    /// meanwhile, so a proxy in front of it doesn't drop the quiet connection.
    pub async fn recv_json_patiently<L: Link, T: DeserializeOwned>(&self, link: &mut L, timeout: Duration) -> Result<T, Error> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(failed("no answer in time"));
            }
            // Cancelling recv_frame between messages loses nothing: the next message stays queued.
            match tokio::time::timeout(left.min(KEEPALIVE), recv_frame(link)).await {
                Ok(frame) => return serde_json::from_slice(&self.open(&frame?)?).map_err(failed),
                Err(_) => link.send(Message::Ping(Vec::new().into())).await.map_err(|_| Error::Closed)?,
            }
        }
    }
}

const SPAKE_DEV: &[u8] = b"adbqr-developer";
const SPAKE_SHARER: &[u8] = b"adbqr-sharer";

/// SPAKE2 over the link: the shared key both sides get from the same code, or different keys for different codes.
async fn spake<L: Link>(link: &mut L, code: &str, developer: bool) -> Result<[u8; 32], Error> {
    let (pw, a, b) = (Password::new(code.as_bytes()), SpakeId::new(SPAKE_DEV), SpakeId::new(SPAKE_SHARER));
    let (state, outbound) = if developer {
        Spake2::<Ed25519Group>::start_a(&pw, &a, &b)
    } else {
        Spake2::<Ed25519Group>::start_b(&pw, &a, &b)
    };
    send_frame(link, outbound).await?;
    let inbound = recv_frame_within(link).await?;
    let key = state.finish(&inbound).map_err(|e| failed(format!("key exchange failed: {e:?}")))?;
    key.try_into().map_err(|_| failed("key exchange gave a key of the wrong size"))
}

/// Developer side of pairing. On success, [`Channel::remote_key`] is the sharer's identity.
pub async fn pair_as_developer<L: Link>(link: &mut L, code: &str, me: &Identity) -> Result<Channel, Error> {
    let psk = spake(link, code, true).await?;
    let mut noise = Builder::new(PAIR_PATTERN.parse().unwrap())
        .local_private_key(&me.private)
        .and_then(|b| b.psk(3, &psk))
        .and_then(|b| b.prologue(PAIR_PROLOGUE))
        .and_then(|b| b.build_initiator())
        .map_err(failed)?;
    write_handshake(link, &mut noise).await?;
    read_handshake(link, &mut noise).await?;
    write_handshake(link, &mut noise).await?;
    Channel::new(noise)
}

/// Sharer side of pairing, with the share's code. Fails with [`Error::Closed`] if the developer used another code.
pub async fn pair_as_sharer<L: Link>(link: &mut L, code: &str, me: &Identity) -> Result<Channel, Error> {
    let psk = spake(link, code, false).await?;
    let mut noise = Builder::new(PAIR_PATTERN.parse().unwrap())
        .local_private_key(&me.private)
        .and_then(|b| b.psk(3, &psk))
        .and_then(|b| b.prologue(PAIR_PROLOGUE))
        .and_then(|b| b.build_responder())
        .map_err(failed)?;
    read_handshake(link, &mut noise).await?;
    write_handshake(link, &mut noise).await?;
    read_handshake(link, &mut noise).await?;
    Channel::new(noise)
}

/// Developer side of a tunnel to a sharer whose key is `sharer`.
pub async fn tunnel_as_developer<L: Link>(link: &mut L, me: &Identity, sharer: &[u8]) -> Result<Channel, Error> {
    let mut noise = Builder::new(TUNNEL_PATTERN.parse().unwrap())
        .local_private_key(&me.private)
        .and_then(|b| b.remote_public_key(sharer))
        .and_then(|b| b.prologue(TUNNEL_PROLOGUE))
        .and_then(|b| b.build_initiator())
        .map_err(failed)?;
    write_handshake(link, &mut noise).await?;
    read_handshake(link, &mut noise).await?;
    Channel::new(noise)
}

/// Sharer side of a tunnel: answers only developers `allowed` accepts.
pub async fn tunnel_as_sharer<L: Link>(link: &mut L, me: &Identity, allowed: impl Fn(&[u8]) -> bool) -> Result<Channel, Error> {
    let mut noise = Builder::new(TUNNEL_PATTERN.parse().unwrap())
        .local_private_key(&me.private)
        .and_then(|b| b.prologue(TUNNEL_PROLOGUE))
        .and_then(|b| b.build_responder())
        .map_err(failed)?;
    read_handshake(link, &mut noise).await?;
    if !noise.get_remote_static().is_some_and(&allowed) {
        return Err(Error::NotAllowed);
    }
    write_handshake(link, &mut noise).await?;
    Channel::new(noise)
}

/// Moves bytes between `tcp` (adb's connection, or the phone's) and the encrypted link until either side closes. Counts bytes in `sent` (TCP to
/// link) and `received` (link to TCP).
pub async fn pump<L, S>(link: L, channel: Channel, tcp: S, sent: Arc<AtomicU64>, received: Arc<AtomicU64>)
where
    L: Link,
    S: AsyncRead + AsyncWrite + Send,
{
    let (mut link_tx, mut link_rx) = link.split();
    let (mut tcp_rx, mut tcp_tx) = tokio::io::split(tcp);
    let channel = &channel;
    let up = async {
        let mut buf = vec![0u8; CHUNK];
        let mut keepalive = tokio::time::interval(KEEPALIVE);
        keepalive.tick().await;
        loop {
            let n = tokio::select! {
                read = tcp_rx.read(&mut buf) => match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                },
                _ = keepalive.tick() => {
                    if link_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            let Ok(sealed) = channel.seal(&buf[..n]) else { break };
            if link_tx.send(Message::Binary(sealed.into())).await.is_err() {
                break;
            }
            sent.fetch_add(n as u64, Ordering::Relaxed);
        }
        let _ = link_tx.send(Message::Close(None)).await;
    };
    let down = async {
        // Pings go out every KEEPALIVE and the other end answers, so this long without anything means the link is
        // dead even if no error says so (a laptop asleep, a dropped Wi-Fi without a reset).
        while let Ok(Some(Ok(message))) = tokio::time::timeout(KEEPALIVE * 3, link_rx.next()).await {
            match message {
                Message::Binary(data) => {
                    let Ok(plain) = channel.open(&data) else { break };
                    if tcp_tx.write_all(&plain).await.is_err() {
                        break;
                    }
                    received.fetch_add(plain.len() as u64, Ordering::Relaxed);
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = tcp_tx.shutdown().await;
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    /// Two WebSocket ends joined over localhost, as the relay would join them.
    async fn link_pair() -> (impl Link, impl Link) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}")).await.unwrap();
        (client, server.await.unwrap())
    }

    #[tokio::test]
    async fn pairing_with_the_same_code_exchanges_identities() {
        let (mut dev_link, mut sharer_link) = link_pair().await;
        let (dev, sharer) = (Identity::generate(), Identity::generate());
        let sharer_key = sharer.public.clone();
        let s = tokio::spawn(async move {
            let channel = pair_as_sharer(&mut sharer_link, "482913", &sharer).await.unwrap();
            let hello: String = channel.recv_json(&mut sharer_link, Duration::from_secs(5)).await.unwrap();
            channel.send_json(&mut sharer_link, &format!("{hello} back")).await.unwrap();
            channel.remote_key().to_vec()
        });
        let channel = pair_as_developer(&mut dev_link, "482913", &dev).await.unwrap();
        assert_eq!(channel.remote_key(), sharer_key);
        channel.send_json(&mut dev_link, &"hi").await.unwrap();
        let reply: String = channel.recv_json(&mut dev_link, Duration::from_secs(5)).await.unwrap();
        assert_eq!(reply, "hi back");
        assert_eq!(s.await.unwrap(), dev.public);
    }

    #[tokio::test]
    async fn pairing_with_another_code_fails_on_both_sides() {
        let (mut dev_link, mut sharer_link) = link_pair().await;
        let s = tokio::spawn(async move {
            let result = pair_as_sharer(&mut sharer_link, "482913", &Identity::generate()).await;
            drop(sharer_link); // what the sharer does on failure
            result.err()
        });
        let dev = pair_as_developer(&mut dev_link, "000000", &Identity::generate()).await;
        assert_eq!(s.await.unwrap(), Some(Error::Closed));
        // The developer's last handshake message went out, so it only learns from the next read.
        if let Ok(channel) = dev {
            let reply: Result<String, _> = channel.recv_json(&mut dev_link, Duration::from_secs(5)).await;
            assert_eq!(reply, Err(Error::Closed));
        }
    }

    #[tokio::test]
    async fn tunnel_accepts_only_agreed_developers() {
        let (dev, other, sharer) = (Identity::generate(), Identity::generate(), Identity::generate());
        for (who, expect_ok) in [(&dev, true), (&other, false)] {
            let (mut dev_link, mut sharer_link) = link_pair().await;
            let (s, agreed) = (sharer.clone(), dev.public.clone());
            let task = tokio::spawn(async move {
                tunnel_as_sharer(&mut sharer_link, &s, |k| k == agreed.as_slice()).await.map(|c| c.remote_key().to_vec())
            });
            let dev_side = tunnel_as_developer(&mut dev_link, who, &sharer.public).await;
            let sharer_side = task.await.unwrap();
            if expect_ok {
                assert!(dev_side.is_ok());
                assert_eq!(sharer_side.unwrap(), dev.public);
            } else {
                // The sharer hangs up without answering.
                assert_eq!(dev_side.err(), Some(Error::Closed));
                assert_eq!(sharer_side.unwrap_err(), Error::NotAllowed);
            }
        }
    }

    #[tokio::test]
    async fn pump_carries_tcp_both_ways() {
        let (mut dev_link, mut sharer_link) = link_pair().await;
        let (dev, sharer) = (Identity::generate(), Identity::generate());
        let sharer_pub = sharer.public.clone();
        let sharer_channel = tokio::spawn(async move {
            let c = tunnel_as_sharer(&mut sharer_link, &sharer, |_| true).await.unwrap();
            (c, sharer_link)
        });
        let dev_channel = tunnel_as_developer(&mut dev_link, &dev, &sharer_pub).await.unwrap();
        let (sharer_channel, sharer_link) = sharer_channel.await.unwrap();

        // "phone": an echo server behind the sharer. "adb": a client in front of the developer.
        let phone = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let phone_addr = phone.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = phone.accept().await.unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = s.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                s.write_all(&buf[..n]).await.unwrap();
            }
        });
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let front_addr = front.local_addr().unwrap();
        let counters = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (up, down) = counters.clone();
        tokio::spawn(async move {
            let (s, _) = front.accept().await.unwrap();
            pump(dev_link, dev_channel, s, up, down).await;
        });
        tokio::spawn(async move {
            let s = TcpStream::connect(phone_addr).await.unwrap();
            pump(sharer_link, sharer_channel, s, Arc::default(), Arc::default()).await;
        });

        let mut adb = TcpStream::connect(front_addr).await.unwrap();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (mut r, mut w) = adb.split();
        let write = async {
            w.write_all(&data).await.unwrap();
        };
        let mut echoed = vec![0u8; data.len()];
        let read = async {
            r.read_exact(&mut echoed).await.unwrap();
        };
        tokio::join!(write, read);
        assert_eq!(echoed, data);
        assert_eq!(counters.0.load(Ordering::Relaxed), data.len() as u64);
        assert_eq!(counters.1.load(Ordering::Relaxed), data.len() as u64);
    }

    #[test]
    fn fingerprints_are_short() {
        assert_eq!(fingerprint(&[0x3f, 0x9a, 0xc2, 0xe1, 0x00]), "3F9A-C2E1");
    }
}
