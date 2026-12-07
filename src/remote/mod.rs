//! Remote debugging through a relay (issue #2).
//!
//! **Sharing** (the phone's owner): each shared phone has a permanent 6-digit code. A developer who enters it is
//! shown to the owner, who allows or denies them; allowed developers become the phone's agreed devices and later
//! reconnect without asking. See [`share`].
//!
//! **Connecting** (the developer): after pairing, adbqr listens on `127.0.0.1:<port>` and runs `adb connect` to it,
//! so the remote phone is an ordinary adb device. Each TCP connection adb opens becomes an end-to-end encrypted
//! tunnel through the relay to the phone's adbd. See [`connect`].

mod bridge;
mod client;
mod config;
mod connect;
mod direct;
mod e2e;
mod phone;
mod share;
#[cfg(test)]
mod end_to_end;

use crate::adb::Adb;
use adbqr_proto::auth::AccessKey;
use adbqr_proto::ShareEntry;
use config::{Config, IdentityKeys, Share};
pub use config::Phone;
use e2e::Identity;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{oneshot, Notify};

/// What the remote code needs from the rest of the app.
pub trait Host: Send + Sync + 'static {
    fn adb(&self) -> Option<Adb>;
    /// adb serial of the connected phone with this serial number, USB first.
    fn serial_for(&self, serialno: &str) -> Option<String>;
    /// State of a device in adb's last device list (`device`, `offline`, `unauthorized`), if it's listed.
    fn device_state(&self, serial: &str) -> Option<String>;
    /// What the app knows about a connected phone.
    fn phone(&self, serialno: &str) -> Option<Phone>;
    fn log(&self, line: String);
    fn changed(&self);
    /// Someone asks to pair: get the owner's attention (flash the taskbar button).
    fn attention(&self) {}

    /// Makes the phone's adbd reachable on a local port: returns its adb serial, the port, and whether this turned
    /// on `adb tcpip`. Blocks.
    fn prepare_phone(&self, serialno: &str) -> Result<(String, u16, bool), String> {
        let adb = self.adb().ok_or("adb wasn't found on the owner's PC.")?;
        let serial = self.serial_for(serialno).ok_or("The phone isn't connected to the owner's PC.")?;
        let (port, enabled) = phone::prepare(&adb, &serial)?;
        Ok((serial, port, enabled))
    }

    /// For sharing without `adb tcpip`: the phone's adb serial and what to tell the developer's adb about it.
    /// Blocks.
    fn prepare_bridge(&self, serialno: &str) -> Result<(String, bridge::Banner), String> {
        let adb = self.adb().ok_or("adb wasn't found on the owner's PC.")?;
        let serial = self.serial_for(serialno).ok_or("The phone isn't connected to the owner's PC.")?;
        let banner = bridge::banner_for(&adb, &serial)?;
        Ok((serial, banner))
    }

    /// Undoes [`Host::prepare_phone`]'s port forward. Blocks.
    fn release_phone(&self, serial: &str, port: u16) {
        if let Some(adb) = self.adb() {
            phone::remove_forward(&adb, serial, port);
        }
    }
}

/// The sharer's connection to the relay.
#[derive(Clone, Serialize, Default)]
pub struct RelayStatus {
    /// `off` (nothing shared), `connecting`, `online` or `error`.
    state: &'static str,
    text: String,
}

/// A tunnel session into a shared phone.
struct Active {
    id: u64,
    share: String,
    who: String,
    key: String,
    since: u64,
    sent: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
    stop: Arc<Notify>,
    /// Going over the direct path, not the relay.
    direct: bool,
    /// Through the phone's own adbd (`adb tcpip`), so `adb usb` would cut it.
    tcpip: bool,
}

/// A developer waiting for the owner's Allow / Deny.
struct Approval {
    id: u64,
    share: String,
    who: String,
    fingerprint: String,
    answer: Option<oneshot::Sender<bool>>,
}

/// The developer's pairing attempt.
#[derive(Clone, Serialize)]
struct Pairing {
    busy: bool,
    ok: bool,
    text: String,
}

/// How a saved remote phone's tunnel is doing.
#[derive(Clone, Default)]
struct LinkState {
    /// `off`, `connecting`, `connected`, `unauthorized` or `error`.
    state: &'static str,
    text: String,
    /// Tunnels open now.
    active: usize,
    /// How the last tunnel goes: `direct` or `relay`.
    path: &'static str,
    /// After a direct connection didn't work, don't try again for a while: each try costs a few seconds.
    skip_direct_until: Option<std::time::Instant>,
}

#[derive(Default)]
pub struct Remote {
    config: Mutex<Config>,
    path: Mutex<Option<PathBuf>>,
    host: OnceLock<Arc<dyn Host>>,
    /// Wakes the sharer's relay connection when the shares or the relay settings change.
    wake: Notify,
    relay: Mutex<RelayStatus>,
    sessions: Mutex<Vec<Active>>,
    approvals: Mutex<Vec<Approval>>,
    next_id: AtomicU64,
    pairing: Mutex<Option<Pairing>>,
    links: Mutex<HashMap<String, LinkState>>,
    link_tasks: Mutex<HashMap<String, tauri::async_runtime::JoinHandle<()>>>,
}

/// Result of Test connection. `field` names the setting that's probably wrong: `server` or `key`.
#[derive(Serialize, Debug, PartialEq)]
pub struct TestResult {
    ok: bool,
    field: Option<&'static str>,
    text: String,
}

impl TestResult {
    fn failed(field: Option<&'static str>, text: impl Into<String>) -> TestResult {
        TestResult { ok: false, field, text: text.into() }
    }
}

/// What the Remote tab shows.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dto {
    server: String,
    key: String,
    name: String,
    /// Shown when the name is empty.
    default_name: String,
    /// Direct connections are allowed.
    direct: bool,
    /// Server and key are saved, so sharing and connecting can start.
    configured: bool,
    relay: RelayStatus,
    shares: Vec<ShareDto>,
    approvals: Vec<ApprovalDto>,
    pairing: Option<Pairing>,
    saved: Vec<SavedDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShareDto {
    id: String,
    phone: Phone,
    code: String,
    sharing: bool,
    /// Uses `adb tcpip` instead of the bridge.
    direct: bool,
    /// adb sees the phone now.
    connected: bool,
    sessions: Vec<SessionDto>,
    agreed: Vec<AgreedDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionDto {
    who: String,
    direct: bool,
    since: u64,
    sent: u64,
    received: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgreedDto {
    key: String,
    name: String,
    fingerprint: String,
    added: u64,
    last: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalDto {
    id: u64,
    who: String,
    phone: String,
    fingerprint: String,
    /// The phone will also ask to allow the developer's PC (`adb tcpip` mode).
    direct: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SavedDto {
    share: String,
    owner: String,
    phone: Phone,
    /// What to `adb connect` to.
    addr: String,
    connect: bool,
    state: &'static str,
    text: String,
    active: usize,
    /// `direct` or `relay` while connected.
    path: &'static str,
}

fn now() -> u64 {
    crate::history::now()
}

impl Remote {
    pub fn load(&self, path: &Path) -> String {
        let (config, problem) = Config::load(path);
        let mut line = format!(
            "remote: relay {}, {} shared phone(s), {} remote phone(s)",
            if config.server.is_empty() { "not set" } else { &config.server },
            config.shares.len(),
            config.saved.len()
        );
        if let Some(problem) = problem {
            line = format!("{problem}; {line}");
        }
        *self.config.lock().unwrap() = config;
        *self.path.lock().unwrap() = Some(path.to_path_buf());
        line
    }

    /// Starts sharing what was shared when adbqr last closed, and reconnects remote phones.
    pub fn start(self: &Arc<Self>, host: Arc<dyn Host>) {
        let _ = self.host.set(host);
        let needs_identity = self.config.lock().unwrap().identity.is_none();
        if needs_identity {
            let id = Identity::generate();
            let keys = IdentityKeys { private: e2e::encode(&id.private), public: e2e::encode(&id.public) };
            self.config.lock().unwrap().identity = Some(keys);
            self.save_quietly();
        }
        tauri::async_runtime::spawn(share::run(self.clone()));
        let me = Arc::downgrade(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(USB_RETRY);
            let Some(me) = me.upgrade() else { return };
            me.restore_pending();
        });
        let saved: Vec<String> =
            self.config.lock().unwrap().saved.iter().filter(|s| s.connect).map(|s| s.share.clone()).collect();
        for share in saved {
            connect::start(self, &share);
        }
    }

    fn host(&self) -> Option<&Arc<dyn Host>> {
        self.host.get()
    }

    fn log(&self, line: String) {
        if let Some(h) = self.host() {
            h.log(line);
        }
    }

    fn changed(&self) {
        if let Some(h) = self.host() {
            h.changed();
        }
    }

    fn save(&self) -> Result<(), String> {
        let Some(path) = self.path.lock().unwrap().clone() else { return Ok(()) };
        let config = self.config.lock().unwrap().clone();
        config.save(&path).map_err(|e| format!("Could not save {}: {e}", path.display()))
    }

    /// Logs `line` and appends it, with the time, to `remote-audit.log` next to `remote.json`: who asked, who was
    /// allowed or denied, who connected when and how much data moved.
    fn audit(&self, line: String) {
        self.log(format!("remote: {line}"));
        let Some(path) = self.path.lock().unwrap().as_ref().map(|p| p.with_file_name(AUDIT_FILE)) else { return };
        // Keep it from growing forever: past 1 MB the old part moves to remote-audit.old.log.
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::rename(&path, path.with_file_name("remote-audit.old.log"));
        }
        use std::io::Write;
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&path);
        if let Ok(mut file) = file {
            let _ = writeln!(file, "{}  {line}", timestamp(now()));
        }
    }

    fn save_quietly(&self) {
        if let Err(e) = self.save() {
            self.log(format!("remote: {e}"));
        }
    }

    fn identity(&self) -> Option<Identity> {
        let c = self.config.lock().unwrap();
        let keys = c.identity.as_ref()?;
        Some(Identity { private: e2e::decode(&keys.private)?, public: e2e::decode(&keys.public)? })
    }

    /// The saved relay address and key, if both are usable.
    fn relay_target(&self) -> Option<(String, AccessKey)> {
        let c = self.config.lock().unwrap();
        let key = AccessKey::parse(&c.key).ok()?;
        (!c.server.is_empty()).then(|| (c.server.clone(), key))
    }

    /// The name the other person sees.
    fn name(&self) -> String {
        let name = self.config.lock().unwrap().name.trim().to_string();
        if name.is_empty() {
            config::computer_name()
        } else {
            name
        }
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn set_relay(&self, state: &'static str, text: impl Into<String>) {
        *self.relay.lock().unwrap() = RelayStatus { state, text: text.into() };
        self.changed();
    }

    pub fn server(&self) -> String {
        self.config.lock().unwrap().server.clone()
    }

    /// A saved remote phone's adb serial and name, for opening its screen.
    pub fn screen_target(&self, share: &str) -> Option<(String, String)> {
        let c = self.config.lock().unwrap();
        c.saved(share).map(|s| (local_addr(s.port), s.phone.title()))
    }

    /// The remote phone adb knows as `serial` (`127.0.0.1:<port>`), and its owner's name.
    pub fn local_phone(&self, serial: &str) -> Option<(Phone, String)> {
        let c = self.config.lock().unwrap();
        c.saved.iter().find(|s| local_addr(s.port) == serial).map(|s| (s.phone.clone(), s.owner.clone()))
    }

    pub fn dto(&self) -> Dto {
        let c = self.config.lock().unwrap().clone();
        let host = self.host();
        let sessions = self.sessions.lock().unwrap();
        let shares = c
            .shares
            .iter()
            .map(|s| ShareDto {
                id: s.id.clone(),
                phone: s.phone.clone(),
                code: s.code.clone(),
                sharing: s.sharing,
                direct: s.direct,
                connected: host.is_some_and(|h| h.serial_for(&s.phone.serialno).is_some()),
                sessions: sessions
                    .iter()
                    .filter(|a| a.share == s.id)
                    .map(|a| SessionDto {
                        who: a.who.clone(),
                        direct: a.direct,
                        since: a.since,
                        sent: a.sent.load(Ordering::Relaxed),
                        received: a.received.load(Ordering::Relaxed),
                    })
                    .collect(),
                agreed: s
                    .agreed
                    .iter()
                    .map(|a| AgreedDto {
                        key: a.key.clone(),
                        name: a.name.clone(),
                        fingerprint: e2e::decode(&a.key).map(|k| e2e::fingerprint(&k)).unwrap_or_default(),
                        added: a.added,
                        last: a.last,
                    })
                    .collect(),
            })
            .collect();
        drop(sessions);
        let approvals = self
            .approvals
            .lock()
            .unwrap()
            .iter()
            .map(|a| ApprovalDto {
                id: a.id,
                who: a.who.clone(),
                phone: c.share(&a.share).map(|s| s.phone.title()).unwrap_or_default(),
                fingerprint: a.fingerprint.clone(),
                direct: c.share(&a.share).is_some_and(|s| s.direct),
            })
            .collect();
        let links = self.links.lock().unwrap();
        let saved = c
            .saved
            .iter()
            .map(|s| {
                let link = links.get(&s.share).cloned().unwrap_or_default();
                SavedDto {
                    share: s.share.clone(),
                    owner: s.owner.clone(),
                    phone: s.phone.clone(),
                    addr: local_addr(s.port),
                    connect: s.connect,
                    state: if s.connect && !link.state.is_empty() { link.state } else if s.connect { "connecting" } else { "off" },
                    text: link.text,
                    active: link.active,
                    path: link.path,
                }
            })
            .collect();
        drop(links);
        Dto {
            server: c.server.clone(),
            key: c.key.clone(),
            name: c.name.clone(),
            default_name: config::computer_name(),
            direct: !c.relay_only,
            configured: !c.server.is_empty() && AccessKey::parse(&c.key).is_ok(),
            relay: self.relay.lock().unwrap().clone(),
            shares,
            approvals,
            pairing: self.pairing.lock().unwrap().clone(),
            saved,
        }
    }

    /// Validates and saves the relay settings.
    pub fn set_server(&self, server: &str, key: &str, name: &str) -> Result<(), String> {
        let server = client::normalize_server(server)?;
        let key = AccessKey::parse(key).map_err(|e| capitalize(&e.to_string()))?;
        {
            let mut c = self.config.lock().unwrap();
            c.server = server;
            c.key = key.expose().to_string();
            c.name = name.trim().to_string();
        }
        self.save()?;
        self.wake.notify_one();
        Ok(())
    }

    /// Connects to `server` and runs the key handshake, without saving anything.
    pub async fn test(server: &str, key: &str) -> TestResult {
        let server = match client::normalize_server(server) {
            Ok(s) => s,
            Err(e) => return TestResult::failed(Some("server"), e),
        };
        let key = match AccessKey::parse(key) {
            Ok(k) => k,
            Err(e) => return TestResult::failed(Some("key"), capitalize(&e.to_string())),
        };
        match client::connect(&server, &key).await {
            Ok(_) => TestResult { ok: true, field: None, text: format!("Connected to {server}; the key works.") },
            Err(e @ client::Error::Address(_)) => TestResult::failed(Some("server"), e.to_string()),
            Err(e @ client::Error::Key) => TestResult::failed(Some("key"), e.to_string()),
            Err(e) => TestResult::failed(None, e.to_string()),
        }
    }

    /// Allows or stops direct connections. Takes effect for new tunnels.
    pub fn set_direct_connections(&self, on: bool) -> Result<(), String> {
        self.config.lock().unwrap().relay_only = !on;
        for link in self.links.lock().unwrap().values_mut() {
            link.skip_direct_until = None;
        }
        self.save()?;
        self.changed();
        Ok(())
    }

    // ---------- sharing ----------

    /// The shares to register with the relay.
    fn entries(&self) -> Vec<ShareEntry> {
        let c = self.config.lock().unwrap();
        c.shares.iter().filter(|s| s.sharing).map(|s| ShareEntry { id: s.id.clone(), code: s.code.clone() }).collect()
    }

    /// Starts sharing the phone with this serial number, reusing its old share (code, agreed devices) if any.
    pub fn share_phone(&self, serialno: &str) -> Result<(), String> {
        if self.relay_target().is_none() {
            return Err("Set up the relay server first.".into());
        }
        let phone = self
            .host()
            .and_then(|h| h.phone(serialno))
            .unwrap_or_else(|| Phone { serialno: serialno.into(), ..Phone::default() });
        {
            let mut c = self.config.lock().unwrap();
            if let Some(s) = c.shares.iter_mut().find(|s| s.phone.serialno == serialno) {
                s.sharing = true;
                s.phone = phone;
            } else {
                let code = c.new_code();
                let id = e2e::encode(&adbqr_proto::auth::new_challenge()[..16]);
                c.shares.push(Share { id, phone, code, sharing: true, ..Share::default() });
            }
        }
        self.log(format!("remote: sharing {serialno}"));
        self.save()?;
        self.wake.notify_one();
        self.changed();
        Ok(())
    }

    /// Starts or stops sharing. Stopping ends its sessions and turns `adb tcpip` off again if adbqr turned it on.
    pub fn set_sharing(&self, id: &str, on: bool) -> Result<(), String> {
        let title = {
            let mut c = self.config.lock().unwrap();
            let Some(s) = c.share_mut(id) else { return Err("That phone isn't shared.".into()) };
            s.sharing = on;
            let title = s.phone.title();
            if !on {
                c.queue_usb(id);
            }
            title
        };
        if !on {
            self.stop_sessions(|a| a.share == id);
            self.answer_all(id, false);
        }
        self.audit(format!("{} sharing {title}", if on { "started" } else { "stopped" }));
        self.save()?;
        self.wake.notify_one();
        self.changed();
        Ok(())
    }

    /// Stops sharing and forgets the share: its code and agreed devices.
    pub fn remove_share(&self, id: &str) -> Result<(), String> {
        self.set_sharing(id, false)?;
        self.config.lock().unwrap().shares.retain(|s| s.id != id);
        self.save()?;
        self.changed();
        Ok(())
    }

    /// Uses `adb tcpip` and the phone's own adbd (the phone asks to allow each new PC) instead of the bridge.
    pub fn set_direct(&self, id: &str, on: bool) -> Result<(), String> {
        {
            let mut c = self.config.lock().unwrap();
            let Some(s) = c.share_mut(id) else { return Err("That phone isn't shared.".into()) };
            s.direct = on;
            if !on {
                c.queue_usb(id);
            }
        }
        // Sessions already running keep going their way, and adb tcpip stays on until none of them use it; new
        // ones use the new way.
        self.save()?;
        self.changed();
        Ok(())
    }

    /// Turns `adb tcpip` off again on the phones in [`Config::usb_pending`] that are connected and that no
    /// tunnel uses. Blocks; runs every few seconds on its own thread.
    fn restore_pending(&self) {
        let pending = self.config.lock().unwrap().usb_pending.clone();
        if pending.is_empty() {
            return;
        }
        let Some(host) = self.host().cloned() else { return };
        let Some(adb) = host.adb() else { return };
        for serialno in pending {
            let shares: Vec<String> = {
                let c = self.config.lock().unwrap();
                c.shares.iter().filter(|s| s.phone.serialno == serialno).map(|s| s.id.clone()).collect()
            };
            if self.sessions.lock().unwrap().iter().any(|a| a.tcpip && shares.contains(&a.share)) {
                continue;
            }
            let Some(serial) = host.serial_for(&serialno) else { continue }; // tried again when it's connected
            match phone::restore_usb(&adb, &serial) {
                Ok(()) => host.log(format!("remote: {serialno} is back in USB mode; port 5555 is closed")),
                Err(e) => host.log(format!("remote: could not turn adb tcpip off on {serialno}: {e}")),
            }
            self.config.lock().unwrap().usb_pending.retain(|p| *p != serialno);
            self.save_quietly();
        }
    }

    /// Gives the share a new code. Agreed devices keep working; the old code stops working.
    pub fn revoke_code(&self, id: &str) -> Result<(), String> {
        {
            let mut c = self.config.lock().unwrap();
            let code = c.new_code();
            let Some(s) = c.share_mut(id) else { return Err("That phone isn't shared.".into()) };
            s.code = code;
        }
        let title = self.config.lock().unwrap().share(id).map(|s| s.phone.title()).unwrap_or_default();
        self.audit(format!("new code for {title}; the old one no longer works"));
        self.save()?;
        self.wake.notify_one();
        self.changed();
        Ok(())
    }

    /// Removes an agreed device and ends its sessions. It has to ask again with the code.
    pub fn revoke_device(&self, id: &str, key: &str) -> Result<(), String> {
        let revoked = {
            let mut c = self.config.lock().unwrap();
            let s = c.share_mut(id);
            let found = s.as_ref().and_then(|s| s.agreed.iter().find(|a| a.key == key)).map(|a| a.name.clone());
            let title = s.as_ref().map(|s| s.phone.title()).unwrap_or_default();
            if let Some(s) = s {
                s.agreed.retain(|a| a.key != key);
            }
            found.map(|name| (name, title))
        };
        if let Some((name, title)) = revoked {
            let fingerprint = e2e::decode(key).map(|k| e2e::fingerprint(&k)).unwrap_or_default();
            self.audit(format!("revoked {name} ({fingerprint}) for {title}"));
        }
        self.stop_sessions(|a| a.share == id && a.key == key);
        self.save()?;
        self.changed();
        Ok(())
    }

    fn stop_sessions(&self, which: impl Fn(&Active) -> bool) {
        for a in self.sessions.lock().unwrap().iter().filter(|a| which(a)) {
            a.stop.notify_one();
        }
    }

    /// The owner's answer to a developer asking to pair.
    pub fn approve(&self, id: u64, allow: bool) {
        let mut approvals = self.approvals.lock().unwrap();
        if let Some(a) = approvals.iter_mut().find(|a| a.id == id) {
            if let Some(answer) = a.answer.take() {
                let _ = answer.send(allow);
            }
        }
        approvals.retain(|a| a.id != id);
        drop(approvals);
        self.changed();
    }

    fn answer_all(&self, share: &str, allow: bool) {
        let ids: Vec<u64> = self.approvals.lock().unwrap().iter().filter(|a| a.share == share).map(|a| a.id).collect();
        for id in ids {
            self.approve(id, allow);
        }
    }

    // ---------- connecting ----------

    /// Pairs with the phone shared under `code`, in the background.
    pub fn pair(self: &Arc<Self>, code: &str) -> Result<(), String> {
        let code: String = code.chars().filter(char::is_ascii_digit).collect();
        if code.len() != 6 {
            return Err("The code has 6 digits.".into());
        }
        if self.relay_target().is_none() {
            return Err("Set up the relay server first.".into());
        }
        if self.pairing.lock().unwrap().as_ref().is_some_and(|p| p.busy) {
            return Err("Already connecting.".into());
        }
        *self.pairing.lock().unwrap() = Some(Pairing { busy: true, ok: false, text: "Connecting to the relay...".into() });
        self.changed();
        tauri::async_runtime::spawn(connect::pair(self.clone(), code));
        Ok(())
    }

    pub fn dismiss_pairing(&self) {
        let mut p = self.pairing.lock().unwrap();
        if p.as_ref().is_some_and(|p| !p.busy) {
            *p = None;
        }
        drop(p);
        self.changed();
    }

    /// Keeps a saved remote phone connected, or disconnects it.
    pub fn set_connect(self: &Arc<Self>, share: &str, on: bool) -> Result<(), String> {
        {
            let mut c = self.config.lock().unwrap();
            let Some(s) = c.saved_mut(share) else { return Err("Unknown remote phone.".into()) };
            s.connect = on;
        }
        self.save()?;
        if on {
            connect::start(self, share);
        } else {
            connect::stop(self, share);
        }
        self.changed();
        Ok(())
    }

    /// Disconnects and forgets a remote phone. Connecting again needs the code.
    pub fn forget(self: &Arc<Self>, share: &str) -> Result<(), String> {
        connect::stop(self, share);
        self.config.lock().unwrap().saved.retain(|s| s.share != share);
        self.links.lock().unwrap().remove(share);
        self.save()?;
        self.changed();
        Ok(())
    }
}

const AUDIT_FILE: &str = "remote-audit.log";
/// How often phones waiting for `adb usb` are tried again.
const USB_RETRY: std::time::Duration = std::time::Duration::from_secs(3);

/// `2026-11-29 09:40:00 UTC`.
fn timestamp(secs: u64) -> String {
    // Days to a civil date: http://howardhinnant.github.io/date_algorithms.html#civil_from_days
    let z = (secs / 86_400) as i64 + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let t = secs % 86_400;
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC", t / 3600, t % 3600 / 60, t % 60)
}

pub fn local_addr(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => format!("{}{}.", c.to_uppercase(), chars.as_str().trim_end_matches('.')),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_server_validates_and_normalizes() {
        let remote = Remote::default();
        assert!(remote.set_server("", &"k".repeat(40), "").unwrap_err().contains("address"));
        assert_eq!(
            remote.set_server("relay.example.com", "short", "").unwrap_err(),
            "Access key is 5 characters; it needs at least 32."
        );
        remote.set_server("relay.example.com", &format!(" {} ", "k".repeat(40)), " Me ").unwrap();
        let dto = remote.dto();
        assert_eq!(dto.server, "wss://relay.example.com");
        assert_eq!(dto.key, "k".repeat(40));
        assert!(dto.configured);
        assert_eq!(remote.name(), "Me");
    }

    #[tokio::test]
    async fn test_points_at_the_wrong_field() {
        assert_eq!(Remote::test("", "").await.field, Some("server"));
        assert_eq!(Remote::test("wss://x", "short").await.field, Some("key"));
    }

    #[test]
    fn sharing_needs_the_relay_and_keeps_the_code() {
        let remote = Remote::default();
        assert!(remote.share_phone("R5").unwrap_err().contains("relay"));
        remote.set_server("relay.example.com", &"k".repeat(40), "").unwrap();
        remote.share_phone("R5").unwrap();
        let code = remote.dto().shares[0].code.clone();
        let id = remote.dto().shares[0].id.clone();
        assert_eq!(remote.entries().len(), 1);

        remote.set_sharing(&id, false).unwrap();
        assert!(remote.entries().is_empty());
        remote.share_phone("R5").unwrap();
        assert_eq!(remote.dto().shares.len(), 1, "sharing again reuses the share");
        assert_eq!(remote.dto().shares[0].code, code, "and its code");

        remote.revoke_code(&id).unwrap();
        assert_ne!(remote.dto().shares[0].code, code);
        remote.remove_share(&id).unwrap();
        assert!(remote.dto().shares.is_empty());
    }

    #[test]
    fn timestamps_are_utc_dates() {
        assert_eq!(timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(timestamp(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(timestamp(1_795_945_240), "2026-11-29 09:40:40 UTC");
    }

    #[test]
    fn audit_lines_go_to_the_file() {
        let dir = std::env::temp_dir().join(format!("adbqr-audit-test-{}", std::process::id()));
        let remote = Remote::default();
        remote.load(&dir.join("remote.json"));
        remote.audit("allowed Dev PC to debug Pixel 8".into());
        let text = std::fs::read_to_string(dir.join(AUDIT_FILE)).unwrap();
        assert!(text.trim_end().ends_with("UTC  allowed Dev PC to debug Pixel 8"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pairing_codes_must_be_six_digits() {
        let remote = Arc::new(Remote::default());
        assert!(remote.pair("12345").unwrap_err().contains("6 digits"));
    }

    #[test]
    fn approvals_deliver_the_answer() {
        let remote = Remote::default();
        let (tx, mut rx) = oneshot::channel();
        let approval = Approval { id: 7, share: "s".into(), who: "Dev".into(), fingerprint: String::new(), answer: Some(tx) };
        remote.approvals.lock().unwrap().push(approval);
        remote.approve(7, true);
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(remote.approvals.lock().unwrap().is_empty());
    }
}
