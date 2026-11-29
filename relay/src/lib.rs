//! adbqr-relay: a WebSocket server both adbqr PCs connect out to.
//!
//! Every connection first proves the access key. Then a sharer keeps a control connection open and registers its
//! shares (id + 6-digit code). A developer asks for a share by code ([`Msg::Pair`]) or id ([`Msg::Open`]); the
//! relay tells the sharer ([`Msg::Incoming`]), the sharer opens a second connection and [`Msg::Accept`]s, and the
//! relay joins the two. After that it only forwards binary frames, which are end-to-end encrypted.

use adbqr_proto::auth::{self, AccessKey};
use adbqr_proto::{error, Msg, SessionKind, ShareEntry, ACCEPT_TIMEOUT, CLOSE_AUTH_FAILED, CLOSE_AUTH_TIMEOUT};
use adbqr_proto::{CLOSE_PROTOCOL, MAX_AUTH_MESSAGE, PROTOCOL_VERSION};
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

pub const DEFAULT_LISTEN: &str = "0.0.0.0:8080";
/// Environment variables that override or add to the config file.
pub const ENV_LISTEN: &str = "ADBQR_RELAY_LISTEN";
pub const ENV_UDP: &str = "ADBQR_RELAY_UDP";
pub const ENV_KEYS: &str = "ADBQR_RELAY_KEYS";
/// Largest WebSocket message after auth. Data frames will be chunked well below this.
const MAX_MESSAGE: usize = 1 << 20;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen: Option<String>,
    udp: Option<String>,
    #[serde(default)]
    keys: Vec<String>,
}

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    /// Where the UDP address helper for direct connections listens; `None` turns it off.
    pub udp: Option<SocketAddr>,
    pub keys: Vec<AccessKey>,
}

impl Config {
    /// Builds the config from the file's text (empty if there's no file) and the two environment variables.
    /// `ADBQR_RELAY_LISTEN` replaces `listen`; `ADBQR_RELAY_KEYS` (comma-separated) adds to `keys`.
    pub fn parse(toml_text: &str, env_listen: Option<&str>, env_keys: Option<&str>) -> Result<Config, String> {
        Config::parse_with_udp(toml_text, env_listen, env_keys, None)
    }

    /// [`Config::parse`] plus `ADBQR_RELAY_UDP`, which replaces `udp`. `udp` defaults to the listen address (same
    /// port, UDP); `"off"` turns the helper off.
    pub fn parse_with_udp(
        toml_text: &str,
        env_listen: Option<&str>,
        env_keys: Option<&str>,
        env_udp: Option<&str>,
    ) -> Result<Config, String> {
        let file: FileConfig = toml::from_str(toml_text).map_err(|e| format!("config: {e}"))?;
        let listen = env_listen.map(str::to_string).or(file.listen).unwrap_or_else(|| DEFAULT_LISTEN.to_string());
        let listen: SocketAddr = listen.parse().map_err(|e| format!("listen address {listen:?}: {e}"))?;
        let udp = match env_udp.map(str::to_string).or(file.udp) {
            None => Some(listen),
            Some(u) if u.eq_ignore_ascii_case("off") => None,
            Some(u) => Some(u.parse().map_err(|e| format!("udp address {u:?}: {e}"))?),
        };
        let env_keys = env_keys.unwrap_or("").split(',').map(str::trim).filter(|k| !k.is_empty());
        let mut keys: Vec<AccessKey> = Vec::new();
        for (i, text) in file.keys.iter().map(String::as_str).chain(env_keys).enumerate() {
            let key = AccessKey::parse(text).map_err(|e| format!("key #{}: {e}", i + 1))?;
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        if keys.is_empty() {
            return Err(format!("no access keys; add one to `keys` or {ENV_KEYS} (make one with `adbqr-relay gen-key`)"));
        }
        Ok(Config { listen, udp, keys })
    }

    /// Reads `path` if given, otherwise `relay.toml` in the current folder if it exists, plus the environment.
    pub fn load(path: Option<&Path>) -> Result<(Config, Option<PathBuf>), String> {
        let path = match path {
            Some(p) => Some(p.to_path_buf()),
            None => Some(PathBuf::from("relay.toml")).filter(|p| p.exists()),
        };
        let text = match &path {
            Some(p) => std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
            None => String::new(),
        };
        let env_listen = std::env::var(ENV_LISTEN).ok();
        let env_keys = std::env::var(ENV_KEYS).ok();
        let env_udp = std::env::var(ENV_UDP).ok();
        let config = Config::parse_with_udp(&text, env_listen.as_deref(), env_keys.as_deref(), env_udp.as_deref())?;
        Ok((config, path))
    }
}

/// The active access keys. Swapped as a whole when the config file changes, so keys can be rotated without
/// restarting the relay.
#[derive(Clone, Default)]
pub struct KeyStore(Arc<RwLock<Arc<Vec<AccessKey>>>>);

impl KeyStore {
    pub fn new(keys: Vec<AccessKey>) -> KeyStore {
        KeyStore(Arc::new(RwLock::new(Arc::new(keys))))
    }

    pub fn get(&self) -> Arc<Vec<AccessKey>> {
        self.0.read().unwrap().clone()
    }

    pub fn set(&self, keys: Vec<AccessKey>) {
        *self.0.write().unwrap() = Arc::new(keys);
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Checks the config file every `interval` and reloads the keys when it changes. A broken edit is logged and
/// the old keys stay active. The listen address is only read at startup.
pub async fn watch_config(path: PathBuf, keys: KeyStore, interval: Duration) {
    let mut last = modified(&path);
    loop {
        tokio::time::sleep(interval).await;
        let now = modified(&path);
        if now == last {
            continue;
        }
        last = now;
        match Config::load(Some(&path)) {
            Ok((config, _)) => {
                info!("{}: reloaded, {} active key(s)", path.display(), config.keys.len());
                keys.set(config.keys);
            }
            Err(e) => warn!("{e}; keeping the previous keys"),
        }
    }
}

/// A share a sharer's control connection registered.
struct Registration {
    code: String,
    /// The control connection's number, so its shares go when it does.
    conn: u64,
    /// Pushes messages to that connection.
    tx: mpsc::UnboundedSender<Msg>,
}

/// Who is online and which sessions wait for their sharer.
#[derive(Default)]
struct Hub {
    shares: HashMap<String, Registration>,
    /// Session id -> where to hand the sharer's connection once it accepts.
    pending: HashMap<String, oneshot::Sender<WebSocket>>,
}

impl Hub {
    /// Replaces what connection `conn` shares. Returns the ids whose code another connection already uses.
    fn register(&mut self, conn: u64, tx: &mpsc::UnboundedSender<Msg>, shares: Vec<ShareEntry>) -> Vec<String> {
        self.shares.retain(|_, r| r.conn != conn);
        let mut taken = Vec::new();
        for entry in shares {
            let clash = self.shares.iter().any(|(id, r)| r.code == entry.code && *id != entry.id);
            if clash || entry.code.is_empty() {
                taken.push(entry.id);
                continue;
            }
            // The same share from another connection is that sharer reconnecting; the newest one wins.
            self.shares.insert(entry.id, Registration { code: entry.code, conn, tx: tx.clone() });
        }
        taken
    }

    fn unregister(&mut self, conn: u64) {
        self.shares.retain(|_, r| r.conn != conn);
    }

    fn find(&self, by_code: Option<&str>, by_id: Option<&str>) -> Option<(String, mpsc::UnboundedSender<Msg>)> {
        self.shares
            .iter()
            .find(|(id, r)| by_code == Some(r.code.as_str()) || by_id == Some(id.as_str()))
            .map(|(id, r)| (id.clone(), r.tx.clone()))
    }
}

#[derive(Clone)]
pub struct Relay {
    pub keys: KeyStore,
    pub auth_timeout: Duration,
    pub accept_timeout: Duration,
    /// Announced to clients so they can find their public address for direct connections.
    pub udp_port: Option<u16>,
    hub: Arc<Mutex<Hub>>,
    next_conn: Arc<AtomicU64>,
}

impl Relay {
    pub fn new(keys: KeyStore) -> Relay {
        Relay {
            keys,
            auth_timeout: adbqr_proto::AUTH_TIMEOUT,
            accept_timeout: ACCEPT_TIMEOUT,
            udp_port: None,
            hub: Arc::default(),
            next_conn: Arc::default(),
        }
    }
}

pub fn router(relay: Relay) -> Router {
    Router::new()
        .route(adbqr_proto::WS_PATH, get(upgrade))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(relay)
}

pub async fn serve(listener: TcpListener, relay: Relay, shutdown: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()> {
    let app = router(relay).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app).with_graceful_shutdown(shutdown).await
}

/// Answers "what's my address" datagrams, so two PCs behind NAT can find the public address to give each other for
/// a direct connection. Answers only well-formed, full-size requests, with something no bigger.
pub async fn udp_helper(socket: tokio::net::UdpSocket) {
    let mut buf = [0u8; 512];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else { continue };
        if n != adbqr_proto::REFLECT_LEN || !buf.starts_with(adbqr_proto::REFLECT_MAGIC) {
            continue;
        }
        let mut reply = adbqr_proto::REFLECT_MAGIC.to_vec();
        reply.extend_from_slice(from.to_string().as_bytes());
        let _ = socket.send_to(&reply, from).await;
    }
}

/// The client's address for the log: the first `X-Forwarded-For` entry when behind a reverse proxy.
fn client_ip(headers: &HeaderMap, addr: SocketAddr) -> String {
    let forwarded = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
    match forwarded.and_then(|v| v.split(',').next()).map(str::trim).filter(|v| !v.is_empty()) {
        Some(ip) => ip.to_string(),
        None => addr.ip().to_string(),
    }
}

async fn upgrade(ws: WebSocketUpgrade, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, State(relay): State<Relay>) -> Response {
    let peer = client_ip(&headers, addr);
    ws.max_message_size(MAX_MESSAGE).on_upgrade(move |socket| connection(socket, peer, relay))
}

async fn send(ws: &mut WebSocket, msg: &Msg) -> bool {
    ws.send(Message::Text(msg.to_json().into())).await.is_ok()
}

async fn close(mut ws: WebSocket, code: u16, reason: &'static str) {
    let _ = ws.send(Message::Close(Some(CloseFrame { code, reason: Utf8Bytes::from_static(reason) }))).await;
}

async fn connection(mut ws: WebSocket, peer: String, relay: Relay) {
    let challenge = auth::new_challenge();
    let hello = Msg::Challenge {
        version: PROTOCOL_VERSION,
        challenge: auth::encode(&challenge),
        key_id_hint: None,
        udp_port: relay.udp_port,
    };
    if !send(&mut ws, &hello).await {
        return;
    }
    let first = match tokio::time::timeout(relay.auth_timeout, ws.recv()).await {
        Err(_) => {
            info!(peer, "no auth within {:?}, closing", relay.auth_timeout);
            return close(ws, CLOSE_AUTH_TIMEOUT, "auth timeout").await;
        }
        Ok(Some(Ok(message))) => message,
        Ok(_) => return,
    };
    let text = match &first {
        Message::Text(text) if text.len() <= MAX_AUTH_MESSAGE => text.as_str(),
        _ => {
            info!(peer, "first message isn't a small text frame, closing");
            return close(ws, CLOSE_PROTOCOL, "expected auth").await;
        }
    };
    let (version, proof) = match Msg::from_json(text) {
        Ok(Msg::Auth { version, proof }) => (version, auth::decode(&proof).unwrap_or_default()),
        _ => {
            info!(peer, "first message isn't auth, closing");
            return close(ws, CLOSE_PROTOCOL, "expected auth").await;
        }
    };
    if version != PROTOCOL_VERSION {
        info!(peer, "client speaks protocol v{version}, relay speaks v{PROTOCOL_VERSION}");
        let message = format!("relay speaks protocol v{PROTOCOL_VERSION}, client sent v{version}");
        send(&mut ws, &Msg::Error { code: "version".into(), message }).await;
        return close(ws, CLOSE_PROTOCOL, "unsupported version").await;
    }
    let Some(index) = auth::find_key(&relay.keys.get(), &challenge, &proof) else {
        warn!(peer, "auth failed: wrong access key");
        return close(ws, CLOSE_AUTH_FAILED, "wrong access key").await;
    };
    info!(peer, "authenticated with key #{}", index + 1);
    if !send(&mut ws, &Msg::AuthOk).await {
        return;
    }

    let conn = relay.next_conn.fetch_add(1, Ordering::Relaxed);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let next = requests(&mut ws, &peer, &relay, conn, &tx, &mut rx).await;
    relay.hub.lock().unwrap().unregister(conn);
    match next {
        Next::Done => info!(peer, "disconnected"),
        Next::Join(other, share) => {
            info!(peer, share = short(&share), "session started");
            let (up, down) = splice(ws, *other).await;
            info!(peer, share = short(&share), "session ended: {up} bytes to the sharer, {down} back");
        }
        // The developer's task joins the two; if it gave up meanwhile, this connection just closes.
        Next::Hand(to) => {
            let _ = to.send(ws);
        }
    }
}

/// What a connection turns into once it's past control messages.
enum Next {
    Done,
    /// A developer whose sharer accepted: join with this connection.
    Join(Box<WebSocket>, String),
    /// A sharer's session connection: hand it to the developer waiting for it.
    Hand(oneshot::Sender<WebSocket>),
}

/// Answers control messages after auth until the connection closes or becomes part of a session.
async fn requests(
    ws: &mut WebSocket,
    peer: &str,
    relay: &Relay,
    conn: u64,
    tx: &mpsc::UnboundedSender<Msg>,
    rx: &mut mpsc::UnboundedReceiver<Msg>,
) -> Next {
    loop {
        let message = tokio::select! {
            // Sessions for a sharer's control connection.
            Some(pushed) = rx.recv() => {
                if !send(ws, &pushed).await {
                    return Next::Done;
                }
                continue;
            }
            message = ws.recv() => match message {
                Some(Ok(message)) => message,
                _ => return Next::Done,
            },
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => return Next::Done,
            Message::Binary(_) => {
                send(ws, &bad_request("binary data before a session")).await;
                continue;
            }
            // WebSocket pings are answered by axum.
            Message::Ping(_) | Message::Pong(_) => continue,
        };
        let reply = match Msg::from_json(text.as_str()) {
            Ok(Msg::Ping) => Msg::Pong,
            Ok(Msg::Register { shares }) => {
                let count = shares.len();
                let taken = relay.hub.lock().unwrap().register(conn, tx, shares);
                info!(peer, "sharing {} phone(s)", count - taken.len());
                Msg::Registered { taken }
            }
            Ok(Msg::Pair { code }) => return wait_for_sharer(ws, peer, relay, Some(&code), None).await,
            Ok(Msg::Open { share }) => return wait_for_sharer(ws, peer, relay, None, Some(&share)).await,
            Ok(Msg::Accept { session }) => {
                let waiting = relay.hub.lock().unwrap().pending.remove(&session);
                let Some(to) = waiting else {
                    let message = "That session is gone.".to_string();
                    send(ws, &Msg::Error { code: error::NO_ANSWER.into(), message }).await;
                    return Next::Done;
                };
                return Next::Hand(to);
            }
            _ => bad_request("not a request"),
        };
        if !send(ws, &reply).await {
            return Next::Done;
        }
    }
}

/// Tells the sharer of the share with this code or id about a new session and waits for it to accept.
async fn wait_for_sharer(ws: &mut WebSocket, peer: &str, relay: &Relay, code: Option<&str>, id: Option<&str>) -> Next {
    let found = relay.hub.lock().unwrap().find(code, id);
    let Some((share, sharer)) = found else {
        let (what, message) = match code {
            Some(_) => ("code", "No phone is shared with that code."),
            None => ("id", "The phone's owner isn't online."),
        };
        info!(peer, "no share with that {what}");
        send(ws, &Msg::Error { code: error::NO_SHARE.into(), message: message.into() }).await;
        return Next::Done;
    };
    let session = auth::encode(&auth::new_challenge()[..16]);
    let (to, from) = oneshot::channel();
    relay.hub.lock().unwrap().pending.insert(session.clone(), to);
    let kind = if code.is_some() { SessionKind::Pair } else { SessionKind::Open };
    let _ = sharer.send(Msg::Incoming { session: session.clone(), share: share.clone(), kind });
    let accepted = tokio::time::timeout(relay.accept_timeout, from).await;
    relay.hub.lock().unwrap().pending.remove(&session);
    match accepted {
        Ok(Ok(mut other)) => {
            let joined = send(&mut other, &Msg::Connected).await && send(ws, &Msg::Connected).await;
            if joined {
                Next::Join(Box::new(other), share)
            } else {
                Next::Done
            }
        }
        _ => {
            info!(peer, share = short(&share), "the sharer didn't answer");
            let message = "The phone's owner didn't answer.".to_string();
            send(ws, &Msg::Error { code: error::NO_ANSWER.into(), message }).await;
            Next::Done
        }
    }
}

fn bad_request(message: &str) -> Msg {
    Msg::Error { code: error::BAD_REQUEST.into(), message: message.into() }
}

/// The first characters of an id, enough to follow it through the log.
fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

/// Forwards binary frames both ways until either side closes, then closes the other. Returns the bytes sent each
/// way: developer to sharer, and back.
async fn splice(dev: WebSocket, sharer: WebSocket) -> (u64, u64) {
    let (mut dev_tx, mut dev_rx) = dev.split();
    let (mut sharer_tx, mut sharer_rx) = sharer.split();
    let mut up = 0u64;
    let mut down = 0u64;
    loop {
        tokio::select! {
            message = dev_rx.next() => match message {
                Some(Ok(Message::Binary(data))) => {
                    up += data.len() as u64;
                    if sharer_tx.send(Message::Binary(data)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            message = sharer_rx.next() => match message {
                Some(Ok(Message::Binary(data))) => {
                    down += data.len() as u64;
                    if dev_tx.send(Message::Binary(data)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    let _ = dev_tx.send(Message::Close(None)).await;
    let _ = sharer_tx.send(Message::Close(None)).await;
    (up, down)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> String {
        c.to_string().repeat(40)
    }

    #[test]
    fn config_reads_file_and_env() {
        let text = format!("listen = \"127.0.0.1:9000\"\nkeys = [\"{}\", \"{}\"]\n", key('a'), key('b'));
        let config = Config::parse(&text, None, None).unwrap();
        assert_eq!(config.listen, "127.0.0.1:9000".parse().unwrap());
        assert_eq!(config.udp, Some(config.listen), "UDP helper on the same port by default");
        let off = Config::parse_with_udp(&text, None, None, Some("off")).unwrap();
        assert_eq!(off.udp, None);
        let moved = Config::parse_with_udp(&text, None, None, Some("0.0.0.0:3478")).unwrap();
        assert_eq!(moved.udp, Some("0.0.0.0:3478".parse().unwrap()));
        assert_eq!(config.keys.len(), 2);

        let env_keys = format!(" {} , {},", key('c'), key('a'));
        let config = Config::parse(&text, Some("0.0.0.0:1"), Some(&env_keys)).unwrap();
        assert_eq!(config.listen, "0.0.0.0:1".parse().unwrap());
        assert_eq!(config.keys.len(), 3, "env adds keys and duplicates are dropped");
    }

    #[test]
    fn config_without_file_uses_defaults() {
        let config = Config::parse("", None, Some(&key('a'))).unwrap();
        assert_eq!(config.listen, DEFAULT_LISTEN.parse().unwrap());
    }

    #[test]
    fn config_errors_are_specific() {
        assert!(Config::parse("", None, None).unwrap_err().contains("no access keys"));
        assert!(Config::parse("keys = [\"short\"]", None, None).unwrap_err().contains("key #1"));
        assert!(Config::parse("kyes = []", None, None).unwrap_err().contains("unknown field"));
        let bad_listen = format!("listen = \"nope\"\nkeys = [\"{}\"]", key('a'));
        assert!(Config::parse(&bad_listen, None, None).unwrap_err().contains("listen address"));
    }

    #[test]
    fn client_ip_prefers_forwarded_for() {
        let addr: SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(&headers, addr), "10.0.0.1");
        headers.insert("x-forwarded-for", "203.0.113.7, 10.0.0.2".parse().unwrap());
        assert_eq!(client_ip(&headers, addr), "203.0.113.7");
    }
}
