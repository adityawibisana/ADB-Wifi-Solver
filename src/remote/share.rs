//! The phone owner's side. While any phone is shared, adbqr keeps a control connection to the relay with the shares
//! registered, and answers each session the relay announces on a new connection:
//! - pairing: check the code (SPAKE2 + Noise), ask the owner Allow / Deny, and add the developer to the agreed
//!   devices;
//! - tunnel: check the developer is agreed, get the phone ready (`adb tcpip`, `adb forward`) and pipe bytes.

use super::config::{Agreed, Phone};
use super::{bridge, client, direct, e2e, now, Active, Approval, Remote};
use adbqr_proto::auth::AccessKey;
use adbqr_proto::{Msg, SessionKind};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{oneshot, Notify};
use tokio_tungstenite::tungstenite::Message;

/// Keeps the control connection alive through proxies that drop idle connections.
const PING_EVERY: Duration = Duration::from_secs(25);
/// How long the owner has to answer Allow / Deny.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Developer → sharer, first message after the pairing handshake.
#[derive(Serialize, Deserialize)]
pub struct Hello {
    pub name: String,
}

/// Sharer → developer: the owner's answer.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairReply {
    Approved { share: String, owner: String, phone: Phone },
    Denied { reason: String },
}

/// Sharer → developer, first message in a tunnel: the phone is ready, or why not.
#[derive(Serialize, Deserialize)]
pub struct Ready {
    pub error: Option<String>,
    /// The developer's PC isn't on the phone's allowed list (any more).
    #[serde(default)]
    pub not_allowed: bool,
}

/// Runs for the whole app: shares while there's something to share and a relay to share it on.
pub async fn run(remote: Arc<Remote>) {
    let mut wait = Duration::from_secs(1);
    loop {
        let entries = remote.entries();
        let Some((server, key)) = remote.relay_target().filter(|_| !entries.is_empty()) else {
            remote.set_relay("off", "");
            remote.wake.notified().await;
            continue;
        };
        remote.set_relay("connecting", format!("Connecting to {server}..."));
        match control(&remote, &server, &key).await {
            Ok(()) => wait = Duration::from_secs(1),
            Err(e) => {
                remote.log(format!("remote: sharing: {e}"));
                remote.set_relay("error", format!("{e} Trying again in {} s.", wait.as_secs()));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = remote.wake.notified() => {}
                }
                wait = (wait * 2).min(RETRY_MAX);
            }
        }
    }
}

/// One control connection: registers the shares and starts a task per incoming session. Returns `Ok` when it
/// should reconnect or stop because the settings or shares changed.
async fn control(remote: &Arc<Remote>, server: &str, key: &AccessKey) -> Result<(), String> {
    let mut ws = client::connect(server, key).await.map_err(|e| e.to_string())?;
    let mut registered = remote.entries();
    client::send(&mut ws, &Msg::Register { shares: registered.clone() }).await.map_err(|e| e.to_string())?;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    // The relay answers every ping; silence this long means the connection is dead without having said so.
    let mut heard = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = remote.wake.notified() => {
                let same_relay = remote.relay_target().is_some_and(|(s, k)| s == server && k == *key);
                let entries = remote.entries();
                if !same_relay || entries.is_empty() {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
                if entries != registered {
                    registered = entries;
                    client::send(&mut ws, &Msg::Register { shares: registered.clone() }).await.map_err(|e| e.to_string())?;
                }
            }
            _ = ping.tick() => {
                if heard.elapsed() > PING_EVERY * 3 {
                    return Err("The relay stopped answering.".into());
                }
                client::send(&mut ws, &Msg::Ping).await.map_err(|e| e.to_string())?;
            }
            message = ws.next() => {
                heard = tokio::time::Instant::now();
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | None => return Err("The relay closed the connection.".into()),
                    Some(Err(e)) => return Err(format!("Lost the relay: {e}")),
                    Some(Ok(_)) => continue,
                };
                match Msg::from_json(text.as_str()) {
                    Ok(Msg::Registered { taken }) if taken.is_empty() => {
                        remote.set_relay("online", format!("Online at {server}"));
                    }
                    Ok(Msg::Registered { taken }) => {
                        // Another sharer on this relay has the same code: pick new ones.
                        remote.renew_codes(&taken);
                        registered = remote.entries();
                        client::send(&mut ws, &Msg::Register { shares: registered.clone() }).await.map_err(|e| e.to_string())?;
                    }
                    Ok(Msg::Incoming { session, share, kind }) => {
                        let (remote, server, key) = (remote.clone(), server.to_string(), key.clone());
                        tokio::spawn(async move {
                            let result = match kind {
                                SessionKind::Pair => pair(&remote, &server, &key, session, &share).await,
                                SessionKind::Open => tunnel(&remote, &server, &key, session, &share).await,
                            };
                            if let Err(e) = result {
                                remote.log(format!("remote: {e}"));
                            }
                        });
                    }
                    Ok(Msg::Error { message, .. }) => remote.log(format!("remote: relay: {message}")),
                    _ => {}
                }
            }
        }
    }
}

impl Remote {
    fn renew_codes(&self, ids: &[String]) {
        {
            let mut c = self.config.lock().unwrap();
            for id in ids {
                let code = c.new_code();
                if let Some(s) = c.share_mut(id) {
                    s.code = code;
                }
            }
        }
        self.save_quietly();
        self.changed();
    }

    fn is_agreed(&self, share: &str, key: &str) -> bool {
        self.config.lock().unwrap().share(share).is_some_and(|s| s.agreed.iter().any(|a| a.key == key))
    }

    fn agreed_name(&self, share: &str, key: &str) -> String {
        let c = self.config.lock().unwrap();
        c.share(share).and_then(|s| s.agreed.iter().find(|a| a.key == key)).map_or_else(String::new, |a| a.name.clone())
    }

    /// Adds or refreshes an agreed device.
    fn agree(&self, share: &str, key: &str, name: &str) {
        if let Some(s) = self.config.lock().unwrap().share_mut(share) {
            let t = now();
            match s.agreed.iter_mut().find(|a| a.key == key) {
                Some(a) => {
                    a.name = name.to_string();
                    a.last = t;
                }
                None => s.agreed.push(Agreed { key: key.to_string(), name: name.to_string(), added: t, last: t }),
            }
        }
        self.save_quietly();
        self.changed();
    }

    fn touch_agreed(&self, share: &str, key: &str) {
        if let Some(a) = self.config.lock().unwrap().share_mut(share).and_then(|s| s.agreed.iter_mut().find(|a| a.key == key)) {
            a.last = now();
        }
        self.save_quietly();
    }

    fn share_phone_of(&self, share: &str) -> Option<(String, Phone)> {
        self.config.lock().unwrap().share(share).map(|s| (s.code.clone(), s.phone.clone()))
    }
}

/// Pairing: someone entered a code. Only the share with that code is asked, so a wrong code fails the handshake.
async fn pair(remote: &Arc<Remote>, server: &str, key: &AccessKey, session: String, share: &str) -> Result<(), String> {
    let mut ws = client::join(server, key, &Msg::Accept { session }).await.map_err(|e| format!("pairing: {e}"))?;
    let (code, phone) = remote.share_phone_of(share).ok_or("pairing: that phone isn't shared any more")?;
    let me = remote.identity().ok_or("pairing: no identity key")?;
    let Ok(channel) = e2e::pair_as_sharer(&mut ws, &code, &me).await else {
        remote.audit(format!("someone tried a wrong code for {}", phone.title()));
        return Ok(());
    };
    let hello: Hello = channel.recv_json(&mut ws, Duration::from_secs(15)).await.map_err(|e| format!("pairing: {e}"))?;
    let who: String = hello.name.trim().chars().take(60).collect();
    let who = if who.is_empty() { "Someone".to_string() } else { who };
    let dev_key = e2e::encode(channel.remote_key());

    let allowed = if remote.is_agreed(share, &dev_key) {
        true // asking again with the code; already allowed
    } else {
        let (tx, rx) = oneshot::channel();
        let id = remote.next_id();
        let fingerprint = e2e::fingerprint(channel.remote_key());
        remote.audit(format!("{who} ({fingerprint}) asks to debug {}", phone.title()));
        remote.approvals.lock().unwrap().push(Approval { id, share: share.to_string(), who: who.clone(), fingerprint, answer: Some(tx) });
        remote.changed();
        if let Some(host) = remote.host() {
            host.attention();
        }
        // Pings while the owner decides, so a proxy in front of the relay doesn't drop the quiet connection.
        let gone = async {
            loop {
                match tokio::time::timeout(e2e::KEEPALIVE, ws.next()).await {
                    Ok(Some(Ok(Message::Close(_))) | Some(Err(_)) | None) => break,
                    Ok(Some(Ok(_))) => {}
                    Err(_) => {
                        if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        let answer = tokio::select! {
            answer = tokio::time::timeout(APPROVAL_TIMEOUT, rx) => matches!(answer, Ok(Ok(true))),
            // The developer gave up.
            _ = gone => false,
        };
        remote.approvals.lock().unwrap().retain(|a| a.id != id);
        remote.changed();
        answer
    };
    let reply = if allowed {
        remote.agree(share, &dev_key, &who);
        remote.audit(format!("allowed {who} ({}) to debug {}", e2e::fingerprint(channel.remote_key()), phone.title()));
        PairReply::Approved { share: share.to_string(), owner: remote.name(), phone }
    } else {
        remote.audit(format!("denied {who} ({}) for {}", e2e::fingerprint(channel.remote_key()), phone.title()));
        PairReply::Denied { reason: "The phone's owner didn't allow it.".into() }
    };
    let _ = channel.send_json(&mut ws, &reply).await;
    let _ = ws.close(None).await;
    Ok(())
}

/// A tunnel: an agreed developer's adb opened a connection to the phone.
async fn tunnel(remote: &Arc<Remote>, server: &str, key: &AccessKey, session: String, share: &str) -> Result<(), String> {
    let mut ws = client::join(server, key, &Msg::Accept { session }).await.map_err(|e| format!("tunnel: {e}"))?;
    let me = remote.identity().ok_or("tunnel: no identity key")?;
    let (_, phone) = remote.share_phone_of(share).ok_or("tunnel: that phone isn't shared any more")?;
    // Finish the handshake with anyone, so a PC that isn't allowed (any more) can be told so, encrypted. It gets
    // nothing else.
    let channel = e2e::tunnel_as_sharer(&mut ws, &me, |_| true).await.map_err(|e| format!("tunnel: {e}"))?;
    let dev_key = e2e::encode(channel.remote_key());
    if !remote.is_agreed(share, &dev_key) {
        let fingerprint = e2e::fingerprint(channel.remote_key());
        remote.audit(format!("refused a PC that isn't allowed for {} ({fingerprint})", phone.title()));
        let _ = channel.send_json(&mut ws, &Ready { error: None, not_allowed: true }).await;
        return Ok(());
    }
    let who = remote.agreed_name(share, &dev_key);
    let direct = remote.config.lock().unwrap().share(share).is_some_and(|s| s.direct);
    let session = Session {
        remote: remote.clone(),
        server: server.to_string(),
        share: share.to_string(),
        who,
        dev_key,
        title: phone.title(),
        tcpip: direct,
    };
    let host = remote.host().cloned().ok_or("adbqr isn't ready yet.")?;

    if direct {
        // The phone's own adbd, through `adb tcpip` and `adb forward`.
        let (serial, port) = match ready_phone(remote, share, &phone).await {
            Ok(ready) => ready,
            Err(e) => return session.refuse(ws, channel, e).await,
        };
        let result = match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(tcp) => session.run(ws, channel, tcp).await,
            Err(e) => session.refuse(ws, channel, format!("adb forward didn't work: {e}")).await,
        };
        tokio::task::spawn_blocking(move || host.release_phone(&serial, port));
        result
    } else {
        // adbqr stands in for adbd and passes each stream to this PC's adb server.
        let serialno = phone.serialno.clone();
        let ready = tokio::task::spawn_blocking(move || host.prepare_bridge(&serialno)).await.map_err(|e| e.to_string())?;
        let (serial, banner) = match ready {
            Ok(ready) => ready,
            Err(e) => return session.refuse(ws, channel, e).await,
        };
        let (near, far) = tokio::io::duplex(1 << 20);
        tokio::spawn(bridge::serve(far, bridge::adb_server(), serial, banner));
        session.run(ws, channel, near).await
    }
}

/// A tunnel session that got past the handshake.
struct Session {
    remote: Arc<Remote>,
    server: String,
    share: String,
    who: String,
    dev_key: String,
    title: String,
    /// Through the phone's own adbd (`adb tcpip`), so `adb usb` would cut it.
    tcpip: bool,
}

impl Session {
    /// Tells the developer why the phone can't be reached and ends the session.
    async fn refuse<L: e2e::Link>(&self, mut ws: L, channel: e2e::Channel, why: String) -> Result<(), String> {
        let _ = channel.send_json(&mut ws, &Ready { error: Some(why.clone()), not_allowed: false }).await;
        Err(format!("{} couldn't reach {}: {why}", self.who, self.title))
    }

    /// Carries the session to `phone` until either side ends it, or the owner stops it.
    async fn run<L, S>(self, mut ws: L, channel: e2e::Channel, phone: S) -> Result<(), String>
    where
        L: e2e::Link,
        S: AsyncRead + AsyncWrite + Send,
    {
        let Session { remote, server, share, who, dev_key, title, tcpip } = self;
        channel.send_json(&mut ws, &Ready { error: None, not_allowed: false }).await.map_err(|e| format!("tunnel: {e}"))?;
        let enabled = !remote.config.lock().unwrap().relay_only;
        let relay_udp = if enabled { client::relay_udp(&server).await } else { None };
        let direct_link = direct::owner_path(&mut ws, &channel, relay_udp, enabled).await.map_err(|e| format!("tunnel: {e}"))?;
        let direct = direct_link.is_some();
        let id = remote.next_id();
        let (sent, received, stop) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(Notify::new()));
        // Sharing stopped or the PC was revoked while the tunnel was being set up (adb tcpip can take a while), when
        // stop_sessions had nothing to stop yet. Checked with the list held, so a stop after this finds the session.
        let added = {
            let mut sessions = remote.sessions.lock().unwrap();
            let still = remote
                .config
                .lock()
                .unwrap()
                .share(&share)
                .is_some_and(|s| s.sharing && s.agreed.iter().any(|a| a.key == dev_key));
            if still {
                sessions.push(Active {
                    id,
                    share: share.clone(),
                    who: who.clone(),
                    key: dev_key.clone(),
                    since: now(),
                    sent: sent.clone(),
                    received: received.clone(),
                    stop: stop.clone(),
                    direct,
                    tcpip,
                });
            }
            still
        };
        if !added {
            let _ = ws.close().await;
            return Err(format!("{who}'s session to {title} was stopped before it started"));
        }
        remote.audit(format!("{who} connected to {title} ({})", if direct { "direct" } else { "through the relay" }));
        remote.touch_agreed(&share, &dev_key);
        remote.changed();

        match direct_link {
            Some(quic) => {
                // Nothing more goes through the relay.
                let _ = ws.close().await;
                drive(&remote, &stop, e2e::pump(quic, channel, phone, sent.clone(), received.clone())).await;
            }
            None => drive(&remote, &stop, e2e::pump(ws, channel, phone, sent.clone(), received.clone())).await,
        }
        remote.sessions.lock().unwrap().retain(|a| a.id != id);
        remote.touch_agreed(&share, &dev_key);
        remote.audit(format!(
            "{who} disconnected from {title} ({} sent to the phone, {} back)",
            bytes(received.load(Ordering::Relaxed)),
            bytes(sent.load(Ordering::Relaxed)),
        ));
        remote.changed();
        Ok(())
    }
}

/// Runs a session's pump until it ends or the owner stops it, redrawing the banner's byte counts once a second.
async fn drive(remote: &Remote, stop: &Notify, pump: impl std::future::Future<Output = ()>) {
    tokio::pin!(pump);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = &mut pump => break,
            _ = stop.notified() => break,
            _ = tick.tick() => remote.changed(),
        }
    }
}

/// Finds the shared phone in adb's list and makes its adbd reachable on a local port.
async fn ready_phone(remote: &Arc<Remote>, share: &str, phone: &Phone) -> Result<(String, u16), String> {
    let host = remote.host().cloned().ok_or("adbqr isn't ready yet.")?;
    let serialno = phone.serialno.clone();
    let (serial, port, enabled) =
        tokio::task::spawn_blocking(move || host.prepare_phone(&serialno)).await.map_err(|e| e.to_string())??;
    // Still on from an earlier share, waiting to be turned off: this share takes it over instead.
    let pending = remote.config.lock().unwrap().usb_pending.contains(&phone.serialno);
    if enabled || pending {
        {
            let mut c = remote.config.lock().unwrap();
            c.usb_pending.retain(|p| *p != phone.serialno);
            if let Some(s) = c.share_mut(share) {
                s.tcpip_by_us = true;
            }
        }
        remote.save_quietly();
    }
    if enabled {
        remote.log(format!("remote: turned on adb tcpip on {} for sharing", phone.title()));
    }
    Ok((serial, port))
}

pub fn bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.0} KB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_counts_read_well() {
        assert_eq!(bytes(12), "12 B");
        assert_eq!(bytes(4096), "4 KB");
        assert_eq!(bytes(3 * 1024 * 1024 + 400_000), "3.4 MB");
    }

    #[test]
    fn pair_replies_are_tagged() {
        let reply = PairReply::Denied { reason: "no".into() };
        assert_eq!(serde_json::to_string(&reply).unwrap(), r#"{"type":"denied","reason":"no"}"#);
    }
}
