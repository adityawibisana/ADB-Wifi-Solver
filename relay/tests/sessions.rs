//! Sharing and joining: a sharer registers, a developer asks by code or id, and the relay joins the two.

use adbqr_proto::auth::{self, AccessKey};
use adbqr_proto::{error, Msg, SessionKind, ShareEntry, PROTOCOL_VERSION};
use adbqr_relay::{KeyStore, Relay};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Setup {
    addr: SocketAddr,
    key: AccessKey,
}

async fn start() -> Setup {
    let key = AccessKey::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut relay = Relay::new(KeyStore::new(vec![key.clone()]));
    relay.accept_timeout = Duration::from_millis(500);
    tokio::spawn(adbqr_relay::serve(listener, relay, std::future::pending()));
    Setup { addr, key }
}

impl Setup {
    /// A connection that passed the handshake.
    async fn client(&self) -> Client {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", self.addr)).await.unwrap();
        let Msg::Challenge { challenge, .. } = recv(&mut ws).await else { panic!("no challenge") };
        let proof = auth::encode(&self.key.proof(&auth::decode(&challenge).unwrap()));
        send(&mut ws, &Msg::Auth { version: PROTOCOL_VERSION, proof }).await;
        assert_eq!(recv(&mut ws).await, Msg::AuthOk);
        ws
    }

    /// A sharer's control connection sharing `shares` as (id, code).
    async fn sharer(&self, shares: &[(&str, &str)]) -> Client {
        let mut ws = self.client().await;
        let shares = shares.iter().map(|(id, code)| ShareEntry { id: id.to_string(), code: code.to_string() }).collect();
        send(&mut ws, &Msg::Register { shares }).await;
        assert_eq!(recv(&mut ws).await, Msg::Registered { taken: vec![] });
        ws
    }
}

async fn send(ws: &mut Client, msg: &Msg) {
    ws.send(Message::Text(msg.to_json().into())).await.unwrap();
}

async fn recv(ws: &mut Client) -> Msg {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("no message") {
            Some(Ok(Message::Text(text))) => return Msg::from_json(text.as_str()).unwrap(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            other => panic!("expected a text message, got {other:?}"),
        }
    }
}

async fn recv_binary(ws: &mut Client) -> Vec<u8> {
    match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("no message") {
        Some(Ok(Message::Binary(data))) => data.to_vec(),
        other => panic!("expected binary, got {other:?}"),
    }
}

async fn closed(ws: &mut Client) -> bool {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("still open") {
            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return true,
            Some(Ok(_)) => continue,
        }
    }
}

/// The developer asks with `request`; the sharer accepts on a new connection. Returns both ends of the session.
async fn join(setup: &Setup, control: &mut Client, request: Msg, kind: SessionKind) -> (Client, Client) {
    let mut dev = setup.client().await;
    send(&mut dev, &request).await;
    let Msg::Incoming { session, share, kind: got } = recv(control).await else { panic!("no incoming") };
    assert_eq!(share, "s1");
    assert_eq!(got, kind);
    let mut data = setup.client().await;
    send(&mut data, &Msg::Accept { session }).await;
    assert_eq!(recv(&mut data).await, Msg::Connected);
    assert_eq!(recv(&mut dev).await, Msg::Connected);
    (dev, data)
}

#[tokio::test]
async fn pairing_by_code_joins_developer_and_sharer() {
    let setup = start().await;
    let mut control = setup.sharer(&[("s1", "482913")]).await;
    let (mut dev, mut data) = join(&setup, &mut control, Msg::Pair { code: "482913".into() }, SessionKind::Pair).await;

    dev.send(Message::Binary(b"hello".to_vec().into())).await.unwrap();
    assert_eq!(recv_binary(&mut data).await, b"hello");
    data.send(Message::Binary(vec![7u8; 100_000].into())).await.unwrap();
    assert_eq!(recv_binary(&mut dev).await.len(), 100_000);

    dev.close(None).await.unwrap();
    assert!(closed(&mut data).await, "closing one end closes the other");
    // The control connection stays up for the next session.
    send(&mut control, &Msg::Ping).await;
    assert_eq!(recv(&mut control).await, Msg::Pong);
}

#[tokio::test]
async fn opening_by_id_is_an_open_session() {
    let setup = start().await;
    let mut control = setup.sharer(&[("s1", "111111")]).await;
    let (mut dev, mut data) = join(&setup, &mut control, Msg::Open { share: "s1".into() }, SessionKind::Open).await;
    data.send(Message::Binary(b"x".to_vec().into())).await.unwrap();
    assert_eq!(recv_binary(&mut dev).await, b"x");
}

#[tokio::test]
async fn unknown_code_or_share_is_no_share() {
    let setup = start().await;
    let _control = setup.sharer(&[("s1", "482913")]).await;
    for request in [Msg::Pair { code: "000000".into() }, Msg::Open { share: "nope".into() }] {
        let mut dev = setup.client().await;
        send(&mut dev, &request).await;
        assert!(matches!(recv(&mut dev).await, Msg::Error { code, .. } if code == error::NO_SHARE));
    }
}

#[tokio::test]
async fn a_code_in_use_is_reported_taken() {
    let setup = start().await;
    let _first = setup.sharer(&[("s1", "482913")]).await;
    let mut second = setup.client().await;
    let shares = vec![
        ShareEntry { id: "s2".into(), code: "482913".into() },
        ShareEntry { id: "s3".into(), code: "555555".into() },
    ];
    send(&mut second, &Msg::Register { shares }).await;
    assert_eq!(recv(&mut second).await, Msg::Registered { taken: vec!["s2".into()] });
}

#[tokio::test]
async fn sharer_that_never_accepts_is_no_answer() {
    let setup = start().await;
    let mut control = setup.sharer(&[("s1", "482913")]).await;
    let mut dev = setup.client().await;
    send(&mut dev, &Msg::Pair { code: "482913".into() }).await;
    assert!(matches!(recv(&mut control).await, Msg::Incoming { .. }));
    assert!(matches!(recv(&mut dev).await, Msg::Error { code, .. } if code == error::NO_ANSWER));
}

#[tokio::test]
async fn shares_go_away_with_their_connection() {
    let setup = start().await;
    let control = setup.sharer(&[("s1", "482913")]).await;
    drop(control);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut dev = setup.client().await;
    send(&mut dev, &Msg::Open { share: "s1".into() }).await;
    assert!(matches!(recv(&mut dev).await, Msg::Error { code, .. } if code == error::NO_SHARE));
}

#[tokio::test]
async fn a_reconnecting_sharer_takes_its_shares_over() {
    let setup = start().await;
    let _stale = setup.sharer(&[("s1", "482913")]).await;
    let mut fresh = setup.sharer(&[("s1", "482913")]).await;
    let mut dev = setup.client().await;
    send(&mut dev, &Msg::Open { share: "s1".into() }).await;
    assert!(matches!(recv(&mut fresh).await, Msg::Incoming { .. }));
}
