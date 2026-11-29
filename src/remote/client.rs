//! Connecting to the relay: the WebSocket, then the access-key handshake. Every relay connection, for a test,
//! sharing or a tunnel, starts here.

use adbqr_proto::auth::{self, AccessKey};
use adbqr_proto::{Msg, CLOSE_AUTH_FAILED, PROTOCOL_VERSION, WS_PATH};
use futures_util::{SinkExt, StreamExt};
use std::fmt;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{self, http::Uri, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Why connecting failed, split by which setting is probably wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The address is wrong or the relay is down.
    Address(String),
    /// The relay answered and refused the access key.
    Key,
    /// Anything after that: the connection dropped, or the relay sent something unexpected.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Address(e) | Error::Other(e) => f.write_str(e),
            Error::Key => f.write_str("The relay refused the access key."),
        }
    }
}

/// `relay.example.com` -> `wss://relay.example.com`. Accepts ws, wss, http and https, and rejects anything
/// without a host.
pub fn normalize_server(input: &str) -> Result<String, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("Enter the relay's address.".into());
    }
    let (scheme, rest) = match text.split_once("://") {
        None => ("wss", text),
        Some((scheme @ ("ws" | "wss"), rest)) => (scheme, rest),
        Some(("https", rest)) => ("wss", rest),
        Some(("http", rest)) => ("ws", rest),
        Some((scheme, _)) => return Err(format!("{scheme}:// isn't a relay address; use wss://")),
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err(format!("{text} has no host name."));
    }
    let text = format!("{scheme}://{rest}");
    let uri: Uri = text.parse().map_err(|_| format!("{text} isn't a valid address."))?;
    if uri.host().is_none_or(str::is_empty) {
        return Err(format!("{text} has no host name."));
    }
    Ok(text)
}

/// The WebSocket URL for a saved address: its own path if it has one, else [`WS_PATH`].
pub fn ws_url(server: &str) -> String {
    let has_path = server.parse::<Uri>().is_ok_and(|u| !matches!(u.path(), "" | "/"));
    if has_path {
        server.to_string()
    } else {
        format!("{}{WS_PATH}", server.trim_end_matches('/'))
    }
}

/// Opens a WebSocket to the relay and proves the key. Returns the socket ready for the next request.
pub async fn connect(server: &str, key: &AccessKey) -> Result<Ws, Error> {
    let url = ws_url(server);
    let mut ws = match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url)).await {
        Err(_) => return Err(Error::Address(format!("No answer from {server} within {}s.", CONNECT_TIMEOUT.as_secs()))),
        Ok(Err(e)) => return Err(Error::Address(describe(server, e))),
        Ok(Ok((ws, _))) => ws,
    };
    let not_relay = || Error::Address(format!("{server} answered, but it isn't an adbqr relay."));
    let challenge = match recv(&mut ws).await {
        Ok(Some(Msg::Challenge { challenge, udp_port, .. })) => {
            remember_udp(server, udp_port);
            auth::decode(&challenge).ok_or_else(not_relay)?
        }
        Ok(_) => return Err(not_relay()),
        Err(e) => return Err(e),
    };
    let proof = auth::encode(&key.proof(&challenge));
    send(&mut ws, &Msg::Auth { version: PROTOCOL_VERSION, proof }).await?;
    match recv(&mut ws).await {
        Ok(Some(Msg::AuthOk)) => Ok(ws),
        Ok(Some(Msg::Error { code, message })) if code == "version" => {
            Err(Error::Other(format!("This adbqr and the relay are different versions: {message}. Update both.")))
        }
        Ok(Some(other)) => Err(Error::Other(format!("Unexpected reply from the relay: {other:?}"))),
        Ok(None) => Err(Error::Other("The relay closed the connection.".into())),
        Err(e) => Err(e),
    }
}

/// Why joining a session failed.
#[derive(Debug)]
pub enum JoinError {
    Relay(Error),
    /// The relay answered with an error: `code` is one of [`adbqr_proto::error`].
    Refused { code: String, message: String },
}

impl fmt::Display for JoinError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            JoinError::Relay(e) => e.fmt(f),
            JoinError::Refused { message, .. } => f.write_str(message),
        }
    }
}

/// Connects, sends `request` ([`Msg::Pair`], [`Msg::Open`] or [`Msg::Accept`]) and waits until the relay joins the
/// session. The relay gives the sharer [`adbqr_proto::ACCEPT_TIMEOUT`] to pick up, so this waits a bit longer.
pub async fn join(server: &str, key: &AccessKey, request: &Msg) -> Result<Ws, JoinError> {
    let mut ws = connect(server, key).await.map_err(JoinError::Relay)?;
    send(&mut ws, request).await.map_err(JoinError::Relay)?;
    let wait = adbqr_proto::ACCEPT_TIMEOUT + Duration::from_secs(5);
    match recv_within(&mut ws, wait).await {
        Ok(Some(Msg::Connected)) => Ok(ws),
        Ok(Some(Msg::Error { code, message })) => Err(JoinError::Refused { code, message }),
        Ok(other) => Err(JoinError::Relay(Error::Other(format!("Unexpected reply from the relay: {other:?}")))),
        Err(e) => Err(JoinError::Relay(e)),
    }
}

/// Relay address -> its UDP helper's port, as last announced.
static UDP_PORTS: std::sync::Mutex<Vec<(String, Option<u16>)>> = std::sync::Mutex::new(Vec::new());

fn remember_udp(server: &str, port: Option<u16>) {
    let mut ports = UDP_PORTS.lock().unwrap();
    ports.retain(|(s, _)| s != server);
    ports.push((server.to_string(), port));
}

/// The relay's UDP address helper, if it announced one: its host from the address, and the announced port. IPv4,
/// to match the direct path's socket.
pub async fn relay_udp(server: &str) -> Option<std::net::SocketAddr> {
    let port = UDP_PORTS.lock().unwrap().iter().find(|(s, _)| s == server).and_then(|(_, p)| *p)?;
    let uri: Uri = server.parse().ok()?;
    let host = uri.host()?.trim_start_matches('[').trim_end_matches(']').to_string();
    let mut found = tokio::net::lookup_host((host.as_str(), port)).await.ok()?;
    found.find(|a| a.is_ipv4())
}

pub async fn send(ws: &mut Ws, msg: &Msg) -> Result<(), Error> {
    ws.send(Message::Text(msg.to_json().into())).await.map_err(|e| Error::Other(format!("Lost the relay: {e}")))
}

/// The next control message, `None` if the relay closed normally. A 4001 close is [`Error::Key`].
pub async fn recv(ws: &mut Ws) -> Result<Option<Msg>, Error> {
    recv_within(ws, REPLY_TIMEOUT).await
}

/// [`recv`] with its own time limit.
pub async fn recv_within(ws: &mut Ws, timeout: Duration) -> Result<Option<Msg>, Error> {
    loop {
        let next = tokio::time::timeout(timeout, ws.next()).await;
        let message = match next {
            Err(_) => return Err(Error::Other("The relay stopped answering.".into())),
            Ok(None) => return Ok(None),
            Ok(Some(Err(e))) => return Err(Error::Other(format!("Lost the relay: {e}"))),
            Ok(Some(Ok(m))) => m,
        };
        match message {
            Message::Text(text) => {
                return Msg::from_json(text.as_str())
                    .map(Some)
                    .map_err(|_| Error::Other(format!("The relay sent something adbqr doesn't understand: {text}")))
            }
            Message::Close(Some(frame)) if u16::from(frame.code) == CLOSE_AUTH_FAILED => return Err(Error::Key),
            Message::Close(_) => return Ok(None),
            _ => continue,
        }
    }
}

/// A readable reason for a failed WebSocket connect.
fn describe(server: &str, e: tungstenite::Error) -> String {
    match e {
        tungstenite::Error::Http(response) => match response.status().as_u16() {
            404 => format!("{server} answered, but has no relay at {WS_PATH}. Is the address right?"),
            code => format!("{server} answered with HTTP {code}; is it an adbqr relay?"),
        },
        tungstenite::Error::Tls(e) => format!("Secure connection to {server} failed: {e}"),
        tungstenite::Error::Url(e) => format!("{server} isn't a valid address: {e}"),
        tungstenite::Error::Io(e) => format!("Can't reach {server}: {e}"),
        e => format!("Can't connect to {server}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adbqr_proto::CLOSE_AUTH_FAILED;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    #[test]
    fn server_addresses_are_normalized() {
        assert_eq!(normalize_server(" relay.example.com/ ").unwrap(), "wss://relay.example.com");
        assert_eq!(normalize_server("https://relay.example.com:8443").unwrap(), "wss://relay.example.com:8443");
        assert_eq!(normalize_server("http://10.0.0.5:8080").unwrap(), "ws://10.0.0.5:8080");
        assert_eq!(normalize_server("wss://h/adbqr").unwrap(), "wss://h/adbqr");
        assert!(normalize_server("").is_err());
        assert!(normalize_server("ftp://x").unwrap_err().contains("ftp://"));
        assert!(normalize_server("wss://").is_err());
    }

    #[test]
    fn ws_url_adds_the_default_path() {
        assert_eq!(ws_url("wss://relay.example.com"), "wss://relay.example.com/ws");
        assert_eq!(ws_url("ws://10.0.0.5:8080"), "ws://10.0.0.5:8080/ws");
        assert_eq!(ws_url("wss://h/adbqr"), "wss://h/adbqr");
    }

    /// A stand-in relay that runs the handshake against `key`.
    async fn fake_relay(key: AccessKey) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let key = key.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let challenge = auth::new_challenge();
                    let hello = Msg::Challenge { version: 1, challenge: auth::encode(&challenge), key_id_hint: None, udp_port: Some(9) };
                    ws.send(Message::Text(hello.to_json().into())).await.unwrap();
                    let Some(Ok(Message::Text(text))) = ws.next().await else { return };
                    let Ok(Msg::Auth { proof, .. }) = Msg::from_json(text.as_str()) else { return };
                    if key.verify(&challenge, &auth::decode(&proof).unwrap()) {
                        ws.send(Message::Text(Msg::AuthOk.to_json().into())).await.unwrap();
                    } else {
                        let frame = CloseFrame { code: CloseCode::from(CLOSE_AUTH_FAILED), reason: "wrong access key".into() };
                        let _ = ws.send(Message::Close(Some(frame))).await;
                    }
                });
            }
        });
        format!("ws://{addr}")
    }

    #[tokio::test]
    async fn connects_with_the_right_key() {
        let key = AccessKey::generate();
        let server = fake_relay(key.clone()).await;
        assert!(connect(&server, &key).await.is_ok());
        // It announced its UDP helper on port 9 of the same host.
        assert_eq!(relay_udp(&server).await, Some("127.0.0.1:9".parse().unwrap()));
    }

    #[tokio::test]
    async fn wrong_key_is_reported_as_the_key() {
        let server = fake_relay(AccessKey::generate()).await;
        assert_eq!(connect(&server, &AccessKey::generate()).await.unwrap_err(), Error::Key);
    }

    #[tokio::test]
    async fn nothing_listening_is_reported_as_the_address() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let err = connect(&format!("ws://{addr}"), &AccessKey::generate()).await.unwrap_err();
        assert!(matches!(err, Error::Address(_)), "{err:?}");
    }
}
