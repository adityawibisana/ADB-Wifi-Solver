//! The whole flow against the real relay binary: an owner shares a (fake) phone, a developer pairs with the code,
//! the owner allows it, and bytes go through the tunnel to the phone and back. Then the owner revokes the
//! developer, and other people try a wrong code and get denied.
//!
//! Needs the relay built: `cargo build --manifest-path relay/Cargo.toml`, then
//! `cargo test -- --ignored end_to_end`.

use super::{Host, Phone, Remote};
use crate::adb::Adb;
use adbqr_proto::auth::AccessKey;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A host without adb whose one phone is an echo server, standing in for adbd.
struct FakeHost {
    name: &'static str,
    phone_port: u16,
}

impl Host for FakeHost {
    fn adb(&self) -> Option<Adb> {
        None
    }
    fn serial_for(&self, serialno: &str) -> Option<String> {
        (serialno == "SN1" && self.phone_port != 0).then(|| "fake-serial".into())
    }
    fn device_state(&self, _: &str) -> Option<String> {
        None
    }
    fn phone(&self, serialno: &str) -> Option<Phone> {
        Some(Phone { serialno: serialno.into(), name: Some("Test Phone".into()), model: None, android: Some("16".into()) })
    }
    fn log(&self, line: String) {
        eprintln!("[{}] {line}", self.name);
    }
    fn changed(&self) {}
    fn prepare_phone(&self, _: &str) -> Result<(String, u16, bool), String> {
        Ok(("fake-serial".into(), self.phone_port, false))
    }
    fn release_phone(&self, _: &str, _: u16) {}
}

struct RelayProcess(Child);

impl Drop for RelayProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn relay_binary() -> PathBuf {
    if let Ok(path) = std::env::var("ADBQR_RELAY_BIN") {
        return path.into();
    }
    let name = format!("adbqr-relay{}", std::env::consts::EXE_SUFFIX);
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("relay/target/debug").join(name)
}

async fn start_relay(key: &AccessKey) -> (RelayProcess, String) {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    start_relay_on(key, port).await
}

async fn start_relay_on(key: &AccessKey, port: u16) -> (RelayProcess, String) {
    let bin = relay_binary();
    assert!(bin.exists(), "build the relay first: cargo build --manifest-path relay/Cargo.toml ({})", bin.display());
    let child = Command::new(bin)
        .env("ADBQR_RELAY_LISTEN", format!("127.0.0.1:{port}"))
        .env("ADBQR_RELAY_KEYS", key.expose())
        .spawn()
        .unwrap();
    let process = RelayProcess(child);
    wait_for("the relay to listen", || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()).await;
    (process, format!("ws://127.0.0.1:{port}"))
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn echo_phone() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32 * 1024];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    port
}

fn remote(server: &str, key: &AccessKey, name: &'static str, phone_port: u16) -> Arc<Remote> {
    let r = Arc::new(Remote::default());
    r.set_server(server, key.expose(), name).unwrap();
    r.start(Arc::new(FakeHost { name, phone_port }));
    r
}

/// Pairs `dev` with `code`, answering on `owner` with `allow`. Returns the pairing message.
async fn pair(owner: &Arc<Remote>, dev: &Arc<Remote>, code: &str, allow: Option<bool>) -> (bool, String) {
    dev.pair(code).unwrap();
    if let Some(allow) = allow {
        wait_for("the owner to be asked", || !owner.dto().approvals.is_empty()).await;
        let id = owner.dto().approvals[0].id;
        owner.approve(id, allow);
    }
    wait_for("pairing to finish", || dev.pairing.lock().unwrap().as_ref().is_some_and(|p| !p.busy)).await;
    let p = dev.pairing.lock().unwrap().clone().unwrap();
    (p.ok, p.text)
}

async fn round_trip(port: u16, data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut adb = TcpStream::connect(("127.0.0.1", port)).await?;
    adb.write_all(data).await?;
    let mut back = vec![0u8; data.len()];
    tokio::time::timeout(Duration::from_secs(10), adb.read_exact(&mut back))
        .await
        .map_err(|_| std::io::Error::other("no echo"))??;
    Ok(back)
}

#[tokio::test]
#[ignore = "needs the relay binary; see the module docs"]
async fn end_to_end() {
    let key = AccessKey::generate();
    let (_relay, server) = start_relay(&key).await;
    whole_flow(&server, &key).await;
}

/// The same against a deployed relay:
/// `ADBQR_TEST_SERVER=wss://... ADBQR_TEST_KEY=ak_... cargo test -- --ignored deployed_relay`
#[tokio::test]
#[ignore = "needs ADBQR_TEST_SERVER and ADBQR_TEST_KEY"]
async fn deployed_relay() {
    let server = std::env::var("ADBQR_TEST_SERVER").expect("ADBQR_TEST_SERVER");
    let key = AccessKey::parse(&std::env::var("ADBQR_TEST_KEY").expect("ADBQR_TEST_KEY")).expect("a valid key");
    whole_flow(&server, &key).await;
}

async fn whole_flow(server: &str, key: &AccessKey) {
    let (server, key) = (server.to_string(), key.clone());

    let owner = remote(&server, &key, "Owner PC", echo_phone().await);
    owner.share_phone("SN1").unwrap();
    wait_for("the owner to be online", || owner.relay.lock().unwrap().state == "online").await;
    let share = owner.dto().shares[0].id.clone();
    let code = owner.dto().shares[0].code.clone();
    // The fake phone is an echo server, not something the bridge could talk to.
    owner.set_direct(&share, true).unwrap();

    // A wrong code finds nothing.
    let stranger = remote(&server, &key, "Stranger", 0);
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let (ok, text) = pair(&owner, &stranger, wrong, None).await;
    assert!(!ok && text.contains("No phone is shared with code"), "{text}");

    // The right code, denied.
    let (ok, text) = pair(&owner, &stranger, &code, Some(false)).await;
    assert!(!ok && text.contains("didn't allow"), "{text}");
    assert!(owner.dto().shares[0].agreed.is_empty());

    // The right code, allowed: the developer saves the phone and starts listening for adb.
    let dev = remote(&server, &key, "Dev PC", 0);
    let (ok, text) = pair(&owner, &dev, &code, Some(true)).await;
    assert!(ok, "{text}");
    let saved = dev.dto().saved;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].owner, "Owner PC");
    assert_eq!(saved[0].phone.title(), "Test Phone");
    assert_eq!(owner.dto().shares[0].agreed[0].name, "Dev PC");
    let port = dev.config.lock().unwrap().saved[0].port;

    // adb's connection goes through the relay to the phone and back.
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    wait_for("the tunnel listener", || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()).await;
    // That probe connection was a tunnel of its own; let it finish.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut adb = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    wait_for("the owner to see the session", || owner.dto().shares[0].sessions.iter().any(|s| s.who == "Dev PC")).await;
    // Both on one PC, so the direct path works and the data skips the relay.
    assert!(owner.dto().shares[0].sessions[0].direct, "expected a direct path");
    adb.write_all(&data).await.unwrap();
    let mut back = vec![0u8; data.len()];
    adb.read_exact(&mut back).await.unwrap();
    assert_eq!(back, data);
    assert_eq!(dev.dto().saved[0].path, "direct");
    drop(adb);
    wait_for("the session to end", || owner.dto().shares[0].sessions.is_empty()).await;

    // With direct connections off, the same goes through the relay.
    dev.set_direct_connections(false).unwrap();
    assert_eq!(round_trip(port, &data[..50_000]).await.unwrap(), &data[..50_000]);
    assert_eq!(dev.dto().saved[0].path, "relay");
    dev.set_direct_connections(true).unwrap();

    // Pairing again with the code while already agreed doesn't ask again.
    let (ok, text) = pair(&owner, &dev, &code, None).await;
    assert!(ok, "{text}");

    // Revoked: tunnels are refused and the developer is told why.
    let dev_key = owner.dto().shares[0].agreed[0].key.clone();
    owner.revoke_device(&share, &dev_key).unwrap();
    assert!(round_trip(port, b"x").await.is_err());
    wait_for("the developer to be told", || dev.dto().saved[0].text.contains("removed this PC")).await;

    // Stop sharing: the share leaves the relay.
    owner.set_sharing(&share, false).unwrap();
    wait_for("the owner to go offline", || owner.relay.lock().unwrap().state == "off").await;
    let (ok, text) = pair(&owner, &dev, &code, None).await;
    assert!(!ok && text.contains("No phone is shared"), "{text}");
}

/// The real thing on a phone plugged into this PC: one adbqr shares it, another connects through the relay, and adb
/// runs over the tunnel: shell, push and pull, logcat, scrcpy, and a relay restart. Once through the bridge, once
/// through `adb tcpip` (turned back off at the end).
/// `ADBQR_TEST_PHONE=<serial> cargo test -- --ignored --test-threads=1 real_phone`
mod real {
    use super::*;
    use crate::adb;

    struct RealHost {
        name: &'static str,
        adb: Adb,
    }

    impl Host for RealHost {
        fn adb(&self) -> Option<Adb> {
            Some(self.adb.clone())
        }
        fn serial_for(&self, serialno: &str) -> Option<String> {
            let devices = self.adb.quiet().devices().ok()?;
            devices.iter().find(|d| d.serial == serialno && d.state == "device").map(|d| d.serial.clone())
        }
        fn device_state(&self, serial: &str) -> Option<String> {
            let devices = self.adb.quiet().devices().ok()?;
            devices.iter().find(|d| d.serial == serial).map(|d| d.state.clone())
        }
        fn phone(&self, serialno: &str) -> Option<Phone> {
            let info = self.adb.phone_info(serialno).ok()?;
            Some(Phone { serialno: serialno.into(), name: info.name, model: info.model, android: info.android })
        }
        fn log(&self, line: String) {
            eprintln!("[{}] {line}", self.name);
        }
        fn changed(&self) {}
    }

    fn real(server: &str, key: &AccessKey, name: &'static str) -> Arc<Remote> {
        let adb = Adb::new(adb::locate(None).expect("adb"), None);
        let r = Arc::new(Remote::default());
        r.set_server(server, key.expose(), name).unwrap();
        r.start(Arc::new(RealHost { name, adb }));
        r
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a phone on USB and the relay binary; see the docs above"]
    async fn real_phone_bridge() {
        real_phone(false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a phone on USB and the relay binary; see the docs above"]
    async fn real_phone_tcpip() {
        real_phone(true).await;
    }

    async fn real_phone(direct: bool) {
        let serial = std::env::var("ADBQR_TEST_PHONE").expect("set ADBQR_TEST_PHONE to the phone's USB serial");
        let adb = Adb::new(adb::locate(None).unwrap(), None);
        let tcp_port_before = adb.shell(&serial, "getprop service.adb.tcp.port").unwrap_or_default();
        let key = AccessKey::generate();
        let (_relay, server) = start_relay(&key).await;
        let owner = real(&server, &key, "Owner PC");
        owner.share_phone(&serial).unwrap();
        wait_for("the owner to be online", || owner.relay.lock().unwrap().state == "online").await;
        let share = owner.dto().shares[0].id.clone();
        let code = owner.dto().shares[0].code.clone();
        owner.set_direct(&share, direct).unwrap();

        let dev = real(&server, &key, "Dev PC");
        let (ok, text) = pair(&owner, &dev, &code, Some(true)).await;
        assert!(ok, "{text}");
        let addr = dev.dto().saved[0].addr.clone();
        eprintln!("remote phone is {addr}");

        // adbqr runs `adb connect` on its own; wait until adb has the phone through the tunnel.
        let start = Instant::now();
        loop {
            let state = adb.quiet().devices().unwrap().into_iter().find(|d| d.serial == addr).map(|d| d.state);
            if state.as_deref() == Some("device") {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "adb never got {addr} online: {state:?} / {}", dev.dto().saved[0].text);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let out = adb.shell(&addr, "echo through-the-relay; getprop ro.product.model").unwrap();
        eprintln!("{out}");
        assert!(out.starts_with("through-the-relay"));
        assert!(owner.dto().shares[0].sessions.iter().any(|s| s.who == "Dev PC"));

        // Files both ways (adb's sync protocol) and a log dump.
        let dir = std::env::temp_dir().join(format!("adbqr-real-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (up, down) = (dir.join("up.bin"), dir.join("down.bin"));
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        std::fs::write(&up, &data).unwrap();
        let on_phone = "/data/local/tmp/adbqr-remote-test.bin";
        let t = Instant::now();
        let push = adb.run(&["-s", &addr, "push", up.to_str().unwrap(), on_phone], Duration::from_secs(120)).unwrap();
        assert!(push.success, "{}", push.text);
        let pull = adb.run(&["-s", &addr, "pull", on_phone, down.to_str().unwrap()], Duration::from_secs(120)).unwrap();
        assert!(pull.success, "{}", pull.text);
        eprintln!("3 MB up and back in {:?}", t.elapsed());
        assert!(std::fs::read(&down).unwrap() == data, "the file came back different");
        let _ = adb.shell(&addr, &format!("rm {on_phone}"));
        let _ = std::fs::remove_dir_all(&dir);
        let logcat = adb.run(&["-s", &addr, "logcat", "-d", "-t", "20"], Duration::from_secs(30)).unwrap();
        assert!(logcat.success && logcat.text.lines().count() >= 5, "{}", logcat.text);

        // The screen, through the tunnel.
        let opened = crate::scrcpy::open(adb.path(), &addr, "adbqr test (remote)", true);
        eprintln!("scrcpy: {opened:?}");
        assert!(opened.is_ok());
        tokio::time::sleep(Duration::from_secs(4)).await;

        // The relay goes away and comes back: both sides reconnect on their own and adb gets the phone back.
        let port: u16 = server.rsplit(':').next().unwrap().parse().unwrap();
        drop(_relay);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (_relay, _) = start_relay_on(&key, port).await;
        let start = Instant::now();
        loop {
            let back = adb.shell(&addr, "echo back").is_ok_and(|o| o == "back");
            if back {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(90), "no reconnect: {}", dev.dto().saved[0].text);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        eprintln!("reconnected after {:?}", start.elapsed());

        // Clean up: disconnect, stop sharing (adbd goes back to USB mode).
        dev.set_connect(&dev.dto().saved[0].share, false).unwrap();
        owner.set_sharing(&share, false).unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        let tcp_port = adb.shell(&serial, "getprop service.adb.tcp.port").unwrap_or_default();
        eprintln!("tcp port before: {tcp_port_before:?}, after stop: {tcp_port:?}");
        if !direct {
            assert_eq!(tcp_port, tcp_port_before, "the bridge doesn't touch the phone");
        }
    }
}
