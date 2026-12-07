//! The developer's side. Pairing with a code saves the remote phone; then, while it's set to connect, adbqr listens
//! on `127.0.0.1:<port>`, keeps `adb connect` pointed at it, and turns each TCP connection adb opens into a tunnel.

use super::config::Saved;
use super::share::{Hello, PairReply, Ready, APPROVAL_TIMEOUT};
use super::{client, direct, e2e, local_addr, now, LinkState, Pairing, Remote};
use adbqr_proto::{error, Msg};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};

/// Waits between `adb connect` tries that fail, doubling up to the maximum.
const RETRY_FIRST: Duration = Duration::from_secs(3);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// After a direct connection fails, use only the relay for this long.
const SKIP_DIRECT: Duration = Duration::from_secs(600);
/// The owner's PC may need a while for `adb tcpip`.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

/// `482913` -> `482 913`, the way it's shown.
pub fn spaced(code: &str) -> String {
    if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_string()
    }
}

impl Remote {
    fn pairing_status(&self, busy: bool, ok: bool, text: impl Into<String>) {
        *self.pairing.lock().unwrap() = Some(Pairing { busy, ok, text: text.into() });
        self.changed();
    }

    fn set_link(&self, share: &str, update: impl FnOnce(&mut LinkState)) {
        let mut links = self.links.lock().unwrap();
        update(links.entry(share.to_string()).or_default());
        drop(links);
        self.changed();
    }

    fn saved_of(&self, share: &str) -> Option<Saved> {
        self.config.lock().unwrap().saved(share).cloned()
    }
}

/// Pairs with the phone shared under `code` and starts connecting to it.
pub async fn pair(remote: Arc<Remote>, code: String) {
    match try_pair(&remote, &code).await {
        Ok(title) => {
            remote.audit(format!("paired with {title}"));
            remote.pairing_status(false, true, format!("Allowed. {title} is added below and connecting."));
        }
        Err(e) => {
            remote.log(format!("remote: pairing failed: {e}"));
            remote.pairing_status(false, false, e);
        }
    }
}

async fn try_pair(remote: &Arc<Remote>, code: &str) -> Result<String, String> {
    let (server, key) = remote.relay_target().ok_or("Set up the relay server first.")?;
    let me = remote.identity().ok_or("This PC has no identity key yet.")?;
    let mut ws = match client::join(&server, &key, &Msg::Pair { code: code.to_string() }).await {
        Ok(ws) => ws,
        Err(client::JoinError::Refused { code: c, .. }) if c == error::NO_SHARE => {
            return Err(format!(
                "No phone is shared with code {}. Check the code, and that the owner's adbqr is open and online.",
                spaced(code)
            ))
        }
        Err(client::JoinError::Refused { code: c, .. }) if c == error::NO_ANSWER => {
            return Err("The owner's adbqr didn't answer. Try again.".into())
        }
        Err(e) => return Err(e.to_string()),
    };
    let wrong_code = "The code didn't match. Check it with the phone's owner.";
    remote.pairing_status(true, false, "Checking the code...");
    // The owner's adbqr hangs up on a code that doesn't match; anything else is a real error.
    let failed = |e: e2e::Error| match e {
        e2e::Error::Closed => wrong_code.to_string(),
        e => format!("Pairing failed: {e}"),
    };
    let channel = e2e::pair_as_developer(&mut ws, code, &me).await.map_err(failed)?;
    channel.send_json(&mut ws, &Hello { name: remote.name() }).await.map_err(failed)?;
    remote.pairing_status(true, false, "Waiting for the owner to allow this PC...");
    let reply: PairReply = match channel.recv_json_patiently(&mut ws, APPROVAL_TIMEOUT + Duration::from_secs(10)).await {
        Ok(reply) => reply,
        Err(e2e::Error::Closed) => return Err(wrong_code.into()),
        Err(e) => return Err(format!("Pairing failed: {e}")),
    };
    let (share, owner, phone) = match reply {
        PairReply::Denied { reason } => return Err(reason),
        PairReply::Approved { share, owner, phone } => (share, owner, phone),
    };
    let title = phone.title();
    let sharer_key = e2e::encode(channel.remote_key());
    {
        let mut c = remote.config.lock().unwrap();
        let port = match c.saved(&share) {
            Some(s) => s.port,
            None => free_port().ok_or("No free local port for adb.")?,
        };
        c.saved.retain(|s| s.share != share);
        c.saved.push(Saved { share: share.clone(), sharer_key, owner, phone, port, connect: true, added: now() });
    }
    remote.save()?;
    start(remote, &share);
    Ok(title)
}

fn free_port() -> Option<u16> {
    std::net::TcpListener::bind("127.0.0.1:0").ok()?.local_addr().ok().map(|a| a.port())
}

/// Starts (or restarts) keeping a saved remote phone connected.
pub fn start(remote: &Arc<Remote>, share: &str) {
    if let Some(old) = remote.link_tasks.lock().unwrap().remove(share) {
        old.abort();
    }
    remote.set_link(share, |l| *l = LinkState { state: "connecting", text: "Starting...".into(), ..LinkState::default() });
    let task = tauri::async_runtime::spawn(link(remote.clone(), share.to_string()));
    remote.link_tasks.lock().unwrap().insert(share.to_string(), task);
}

/// Stops the tunnel listener and disconnects adb from the remote phone.
pub fn stop(remote: &Arc<Remote>, share: &str) {
    if let Some(task) = remote.link_tasks.lock().unwrap().remove(share) {
        task.abort();
    }
    remote.set_link(share, |l| *l = LinkState { state: "off", ..LinkState::default() });
    let (Some(saved), Some(host)) = (remote.saved_of(share), remote.host().cloned()) else { return };
    std::thread::spawn(move || {
        if let Some(adb) = host.adb() {
            let _ = adb.disconnect(&local_addr(saved.port));
        }
    });
}

/// Listens for adb and keeps it connected, until stopped.
async fn link(remote: Arc<Remote>, share: String) {
    let Some(saved) = remote.saved_of(&share) else { return };
    // A link being restarted may not have let go of the port yet; give it a moment before moving.
    let mut bound = TcpListener::bind(("127.0.0.1", saved.port)).await;
    for _ in 0..20 {
        if bound.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        bound = TcpListener::bind(("127.0.0.1", saved.port)).await;
    }
    let listener = match bound {
        Ok(l) => l,
        Err(_) => {
            // Something else took the port; move to another one.
            let Ok(l) = TcpListener::bind("127.0.0.1:0").await else {
                remote.set_link(&share, |l| *l = LinkState { state: "error", text: "No free local port.".into(), ..LinkState::default() });
                return;
            };
            let port = l.local_addr().map(|a| a.port()).unwrap_or_default();
            if let Some(s) = remote.config.lock().unwrap().saved_mut(&share) {
                s.port = port;
            }
            remote.save_quietly();
            l
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(saved.port);
    let accept = async {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(tunnel(remote.clone(), share.clone(), tcp));
        }
    };
    let addr = local_addr(port);
    tokio::join!(accept, keep_connected(&remote, &share, &addr));
}

/// Runs `adb connect` whenever adb isn't connected to the tunnel, waiting longer after failures.
async fn keep_connected(remote: &Arc<Remote>, share: &str, addr: &str) {
    let Some(host) = remote.host().cloned() else { return };
    let mut wait = RETRY_FIRST;
    let mut next = Instant::now();
    loop {
        let state = host.device_state(addr);
        match state.as_deref() {
            Some("device") => {
                wait = RETRY_FIRST;
                next = Instant::now();
                remote.set_link(share, |l| {
                    l.state = "connected";
                    l.text = String::new();
                });
            }
            Some("unauthorized") => remote.set_link(share, |l| {
                l.state = "unauthorized";
                l.text = "The phone asks whether to allow USB debugging from this PC. The owner taps Allow.".into();
            }),
            _ if Instant::now() >= next => {
                let Some(adb) = host.adb() else {
                    tokio::time::sleep(RETRY_FIRST).await;
                    continue;
                };
                // adb calls it connected as soon as TCP connects, even when the tunnel fails right after; only a
                // phone that comes online resets the wait.
                next = Instant::now() + wait;
                wait = (wait * 2).min(RETRY_MAX);
                let a = addr.to_string();
                let offline = state.is_some();
                let result = tokio::task::spawn_blocking(move || {
                    if offline {
                        let _ = adb.disconnect(&a);
                    }
                    adb.connect(&a)
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                if let Err(e) = result {
                    remote.set_link(share, |l| {
                        l.state = "error";
                        // A tunnel's own reason says more than adb's "failed to connect".
                        if l.text.is_empty() || l.text == "Starting..." {
                            l.text = e;
                        }
                    });
                }
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One TCP connection from adb, carried to the phone.
async fn tunnel(remote: Arc<Remote>, share: String, tcp: TcpStream) {
    remote.set_link(&share, |l| l.active += 1);
    let result = carry(&remote, &share, tcp).await;
    remote.set_link(&share, |l| {
        l.active = l.active.saturating_sub(1);
        if let Err(e) = &result {
            l.state = "error";
            l.text = e.clone();
        }
    });
    if let Err(e) = result {
        remote.log(format!("remote: {e}"));
    }
}

async fn carry(remote: &Arc<Remote>, share: &str, tcp: TcpStream) -> Result<(), String> {
    let (server, key) = remote.relay_target().ok_or("Set up the relay server first.")?;
    let me = remote.identity().ok_or("This PC has no identity key yet.")?;
    let saved = remote.saved_of(share).ok_or("Unknown remote phone.")?;
    let (owner, title) = (saved.owner.clone(), saved.phone.title());
    let sharer_key = e2e::decode(&saved.sharer_key).ok_or("The owner's key is damaged; pair again.")?;
    let mut ws = match client::join(&server, &key, &Msg::Open { share: share.to_string() }).await {
        Ok(ws) => ws,
        Err(client::JoinError::Refused { code, .. }) if code == error::NO_SHARE => {
            return Err(format!("{owner}'s adbqr isn't online, or stopped sharing {title}."))
        }
        Err(client::JoinError::Refused { code, .. }) if code == error::NO_ANSWER => {
            return Err(format!("{owner}'s adbqr didn't answer."))
        }
        Err(e) => return Err(e.to_string()),
    };
    let channel = match e2e::tunnel_as_developer(&mut ws, &me, &sharer_key).await {
        Ok(c) => c,
        Err(e2e::Error::Closed) => return Err(format!("Lost the connection to {owner}'s PC.")),
        Err(e) => return Err(e.to_string()),
    };
    let ready: Ready = channel.recv_json(&mut ws, READY_TIMEOUT).await.map_err(|e| format!("{title}: {e}"))?;
    if ready.not_allowed {
        return Err(format!("{owner} removed this PC from {title}'s allowed PCs. Enter the code again to ask again."));
    }
    if let Some(e) = ready.error {
        return Err(format!("On {owner}'s PC: {e}"));
    }
    let skip = remote.links.lock().unwrap().get(share).and_then(|l| l.skip_direct_until).is_some_and(|t| Instant::now() < t);
    let enabled = !remote.config.lock().unwrap().relay_only && !skip;
    let relay_udp = if enabled { client::relay_udp(&server).await } else { None };
    let direct_link = direct::developer_path(&mut ws, &channel, relay_udp, enabled).await.map_err(|e| format!("{title}: {e}"))?;
    let direct = direct_link.is_some();
    remote.set_link(share, |l| {
        if l.state == "error" {
            l.state = "connecting";
        }
        l.text = String::new();
        l.path = if direct { "direct" } else { "relay" };
        if enabled && !direct {
            l.skip_direct_until = Some(Instant::now() + SKIP_DIRECT);
        }
    });
    match direct_link {
        Some(quic) => {
            let _ = ws.close(None).await;
            e2e::pump(quic, channel, tcp, Arc::default(), Arc::default()).await;
        }
        None => e2e::pump(ws, channel, tcp, Arc::default(), Arc::default()).await,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_shown_in_two_groups() {
        assert_eq!(spaced("482913"), "482 913");
        assert_eq!(spaced("12"), "12");
    }

    #[test]
    fn free_ports_are_found() {
        assert!(free_port().is_some_and(|p| p > 0));
    }
}
