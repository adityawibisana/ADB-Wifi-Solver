//! End-to-end checks of the access-key handshake against a real relay on a local port.

use adbqr_proto::auth::{self, AccessKey};
use adbqr_proto::{Msg, CLOSE_AUTH_FAILED, CLOSE_AUTH_TIMEOUT, CLOSE_PROTOCOL, PROTOCOL_VERSION};
use adbqr_relay::{watch_config, KeyStore, Relay};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start(keys: KeyStore) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut relay = Relay::new(keys);
    relay.auth_timeout = Duration::from_millis(300);
    tokio::spawn(adbqr_relay::serve(listener, relay, std::future::pending()));
    addr
}

async fn connect(addr: SocketAddr) -> (Client, Vec<u8>) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await.unwrap();
    match recv(&mut ws).await {
        Msg::Challenge { version, challenge, key_id_hint, .. } => {
            assert_eq!(version, PROTOCOL_VERSION);
            assert_eq!(key_id_hint, None);
            (ws, auth::decode(&challenge).unwrap())
        }
        other => panic!("expected a challenge, got {other:?}"),
    }
}

async fn send(ws: &mut Client, msg: &Msg) {
    ws.send(Message::Text(msg.to_json().into())).await.unwrap();
}

async fn recv(ws: &mut Client) -> Msg {
    match ws.next().await {
        Some(Ok(Message::Text(text))) => Msg::from_json(text.as_str()).unwrap(),
        other => panic!("expected a text message, got {other:?}"),
    }
}

async fn close_code(ws: &mut Client) -> u16 {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("relay didn't close") {
            Some(Ok(Message::Close(Some(frame)))) => return frame.code.into(),
            Some(Ok(Message::Text(_))) => continue,
            other => panic!("expected a close frame, got {other:?}"),
        }
    }
}

async fn authenticate(addr: SocketAddr, key: &AccessKey) -> Client {
    let (mut ws, challenge) = connect(addr).await;
    send(&mut ws, &Msg::Auth { version: PROTOCOL_VERSION, proof: auth::encode(&key.proof(&challenge)) }).await;
    ws
}

#[tokio::test]
async fn right_key_is_accepted() {
    let key = AccessKey::generate();
    let addr = start(KeyStore::new(vec![key.clone()])).await;
    let mut ws = authenticate(addr, &key).await;
    assert_eq!(recv(&mut ws).await, Msg::AuthOk);
    send(&mut ws, &Msg::Ping).await;
    assert_eq!(recv(&mut ws).await, Msg::Pong);
}

#[tokio::test]
async fn any_active_key_works() {
    let (old, new) = (AccessKey::generate(), AccessKey::generate());
    let addr = start(KeyStore::new(vec![new.clone(), old.clone()])).await;
    for key in [&old, &new] {
        let mut ws = authenticate(addr, key).await;
        assert_eq!(recv(&mut ws).await, Msg::AuthOk);
    }
}

#[tokio::test]
async fn wrong_key_is_closed_with_4001() {
    let addr = start(KeyStore::new(vec![AccessKey::generate()])).await;
    let mut ws = authenticate(addr, &AccessKey::generate()).await;
    assert_eq!(close_code(&mut ws).await, CLOSE_AUTH_FAILED);
}

#[tokio::test]
async fn proof_for_another_challenge_is_rejected() {
    let key = AccessKey::generate();
    let addr = start(KeyStore::new(vec![key.clone()])).await;
    let (mut ws, _) = connect(addr).await;
    let replayed = key.proof(&auth::new_challenge());
    send(&mut ws, &Msg::Auth { version: PROTOCOL_VERSION, proof: auth::encode(&replayed) }).await;
    assert_eq!(close_code(&mut ws).await, CLOSE_AUTH_FAILED);
}

#[tokio::test]
async fn silent_client_times_out() {
    let addr = start(KeyStore::new(vec![AccessKey::generate()])).await;
    let (mut ws, _) = connect(addr).await;
    assert_eq!(close_code(&mut ws).await, CLOSE_AUTH_TIMEOUT);
}

#[tokio::test]
async fn nothing_but_auth_is_accepted_first() {
    let addr = start(KeyStore::new(vec![AccessKey::generate()])).await;

    let (mut ws, _) = connect(addr).await;
    send(&mut ws, &Msg::Ping).await;
    assert_eq!(close_code(&mut ws).await, CLOSE_PROTOCOL);

    let (mut ws, _) = connect(addr).await;
    ws.send(Message::Text("x".repeat(2000).into())).await.unwrap();
    assert_eq!(close_code(&mut ws).await, CLOSE_PROTOCOL);

    let (mut ws, _) = connect(addr).await;
    ws.send(Message::Binary(vec![0u8; 8].into())).await.unwrap();
    assert_eq!(close_code(&mut ws).await, CLOSE_PROTOCOL);
}

#[tokio::test]
async fn other_protocol_version_is_refused() {
    let key = AccessKey::generate();
    let addr = start(KeyStore::new(vec![key.clone()])).await;
    let (mut ws, challenge) = connect(addr).await;
    send(&mut ws, &Msg::Auth { version: PROTOCOL_VERSION + 1, proof: auth::encode(&key.proof(&challenge)) }).await;
    assert!(matches!(recv(&mut ws).await, Msg::Error { code, .. } if code == "version"));
    assert_eq!(close_code(&mut ws).await, CLOSE_PROTOCOL);
}

#[tokio::test]
async fn health_check_answers() {
    let addr = start(KeyStore::new(vec![AccessKey::generate()])).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("ok"), "{response}");
}

#[tokio::test]
async fn editing_the_config_rotates_keys() {
    let (old, new) = (AccessKey::generate(), AccessKey::generate());
    let dir = std::env::temp_dir().join(format!("adbqr-relay-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("relay.toml");
    std::fs::write(&path, format!("keys = [\"{}\"]\n", old.expose())).unwrap();

    let keys = KeyStore::new(vec![old.clone()]);
    tokio::spawn(watch_config(path.clone(), keys.clone(), Duration::from_millis(20)));
    let addr = start(keys.clone()).await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    std::fs::write(&path, "keys = [\"broken\"]\n").unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*keys.get(), vec![old.clone()], "a broken edit keeps the old keys");

    std::fs::write(&path, format!("keys = [\"{}\"]\n", new.expose())).unwrap();
    for _ in 0..100 {
        if *keys.get() == vec![new.clone()] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(*keys.get(), vec![new.clone()]);

    let mut ws = authenticate(addr, &new).await;
    assert_eq!(recv(&mut ws).await, Msg::AuthOk);
    let mut ws = authenticate(addr, &old).await;
    assert_eq!(close_code(&mut ws).await, CLOSE_AUTH_FAILED);
    let _ = std::fs::remove_dir_all(&dir);
}
