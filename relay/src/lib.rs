//! adbqr-relay: a WebSocket server both adbqr PCs connect out to. For now it only checks the access key;
//! sessions and the tunnel come next.

use adbqr_proto::auth::{self, AccessKey};
use adbqr_proto::{Msg, CLOSE_AUTH_FAILED, CLOSE_AUTH_TIMEOUT, CLOSE_PROTOCOL, MAX_AUTH_MESSAGE, PROTOCOL_VERSION};
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;
use tracing::{info, warn};

pub const DEFAULT_LISTEN: &str = "0.0.0.0:8080";
/// Environment variables that override or add to the config file.
pub const ENV_LISTEN: &str = "ADBQR_RELAY_LISTEN";
pub const ENV_KEYS: &str = "ADBQR_RELAY_KEYS";
/// Largest WebSocket message after auth. Data frames will be chunked well below this.
const MAX_MESSAGE: usize = 1 << 20;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen: Option<String>,
    #[serde(default)]
    keys: Vec<String>,
}

#[derive(Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub keys: Vec<AccessKey>,
}

impl Config {
    /// Builds the config from the file's text (empty if there's no file) and the two environment variables.
    /// `ADBQR_RELAY_LISTEN` replaces `listen`; `ADBQR_RELAY_KEYS` (comma-separated) adds to `keys`.
    pub fn parse(toml_text: &str, env_listen: Option<&str>, env_keys: Option<&str>) -> Result<Config, String> {
        let file: FileConfig = toml::from_str(toml_text).map_err(|e| format!("config: {e}"))?;
        let listen = env_listen.map(str::to_string).or(file.listen).unwrap_or_else(|| DEFAULT_LISTEN.to_string());
        let listen = listen.parse().map_err(|e| format!("listen address {listen:?}: {e}"))?;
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
        Ok(Config { listen, keys })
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
        Ok((Config::parse(&text, env_listen.as_deref(), env_keys.as_deref())?, path))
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

#[derive(Clone)]
pub struct Relay {
    pub keys: KeyStore,
    pub auth_timeout: Duration,
}

impl Relay {
    pub fn new(keys: KeyStore) -> Relay {
        Relay { keys, auth_timeout: adbqr_proto::AUTH_TIMEOUT }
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
    let hello = Msg::Challenge { version: PROTOCOL_VERSION, challenge: auth::encode(&challenge), key_id_hint: None };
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

    while let Some(Ok(message)) = ws.recv().await {
        let reply = match message {
            Message::Text(text) => match Msg::from_json(text.as_str()) {
                Ok(Msg::Ping) => Msg::Pong,
                _ => Msg::Error { code: "unsupported".into(), message: "not supported by this relay yet".into() },
            },
            Message::Binary(_) => Msg::Error { code: "unsupported".into(), message: "no session".into() },
            Message::Close(_) => break,
            // WebSocket pings are answered by axum.
            Message::Ping(_) | Message::Pong(_) => continue,
        };
        if !send(&mut ws, &reply).await {
            break;
        }
    }
    info!(peer, "disconnected");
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
