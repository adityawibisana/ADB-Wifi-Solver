//! An adbd stand-in on the owner's PC, so a phone can be shared without `adb tcpip`.
//!
//! The developer's adb talks the device protocol (CNXN, OPEN, WRTE, OKAY, CLSE) through the tunnel. This answers
//! like a phone's adbd would, but carries each stream to the owner's own adb server instead: it opens
//! `host:transport:<serial>` there, then the requested service (`shell:`, `sync:`, `logcat`...), and moves bytes.
//! So it works for any phone the owner's adb sees: USB, Wi-Fi or Wireless debugging, with no change to the phone.
//!
//! Only that one phone is reachable: every stream is bound to its serial before the service is sent.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};

const A_CNXN: u32 = 0x4e58_4e43;
const A_AUTH: u32 = 0x4854_5541;
const A_OPEN: u32 = 0x4e45_504f;
const A_OKAY: u32 = 0x5941_4b4f;
const A_CLSE: u32 = 0x4553_4c43;
const A_WRTE: u32 = 0x4554_5257;
/// Protocol version that skips data checksums.
const A_VERSION: u32 = 0x0100_0001;
const MAX_PAYLOAD: u32 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub cmd: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub data: Vec<u8>,
}

impl Packet {
    fn new(cmd: u32, arg0: u32, arg1: u32, data: Vec<u8>) -> Packet {
        Packet { cmd, arg0, arg1, data }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.data.len());
        let checksum: u32 = self.data.iter().map(|&b| b as u32).fold(0u32, u32::wrapping_add);
        for v in [self.cmd, self.arg0, self.arg1, self.data.len() as u32, checksum, self.cmd ^ 0xffff_ffff] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.data);
        out
    }
}

pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R, max: u32) -> io::Result<Packet> {
    let mut header = [0u8; 24];
    r.read_exact(&mut header).await?;
    let word = |i: usize| u32::from_le_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
    let (cmd, arg0, arg1, len, magic) = (word(0), word(1), word(2), word(3), word(5));
    if magic != cmd ^ 0xffff_ffff {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad adb packet header"));
    }
    if len > max.max(MAX_PAYLOAD) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "adb packet too large"));
    }
    let mut data = vec![0u8; len as usize];
    r.read_exact(&mut data).await?;
    Ok(Packet { cmd, arg0, arg1, data })
}

/// What the bridge says about the phone when adb connects.
#[derive(Clone, Debug, Default)]
pub struct Banner {
    pub product: String,
    pub model: String,
    pub device: String,
    pub features: Vec<String>,
}

impl Banner {
    fn text(&self) -> String {
        // delayed_ack changes flow control; this bridge does the classic one OKAY per WRTE.
        let features: Vec<&str> = self.features.iter().map(String::as_str).filter(|f| *f != "delayed_ack").collect();
        format!(
            "device::ro.product.name={};ro.product.model={};ro.product.device={};features={}",
            self.product,
            self.model,
            self.device,
            features.join(",")
        )
    }
}

/// The owner's adb server.
pub fn adb_server() -> SocketAddr {
    let port = std::env::var("ANDROID_ADB_SERVER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(5037);
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Sends one request on an adb server connection: `host:transport:...`, or a service once bound to a device.
async fn request(s: &mut TcpStream, req: &str) -> Result<(), String> {
    s.write_all(format!("{:04x}{req}", req.len()).as_bytes()).await.map_err(|e| e.to_string())?;
    let mut status = [0u8; 4];
    s.read_exact(&mut status).await.map_err(|e| e.to_string())?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let mut len = [0u8; 4];
            s.read_exact(&mut len).await.map_err(|e| e.to_string())?;
            let len = usize::from_str_radix(std::str::from_utf8(&len).unwrap_or("0"), 16).unwrap_or(0);
            let mut msg = vec![0u8; len.min(64 * 1024)];
            s.read_exact(&mut msg).await.map_err(|e| e.to_string())?;
            Err(String::from_utf8_lossy(&msg).into_owned())
        }
        other => Err(format!("unexpected reply from adb: {}", String::from_utf8_lossy(other))),
    }
}

/// Whether the developer may open `service`. The adb server answers `host:`, `host-serial:`, `host-local:` and
/// the like itself, even on a connection already bound to the phone, so they would reach the owner's adb server
/// and every other phone on it (`host:transport:<other>`, `host:kill`, `host:connect:...`).
fn allowed_service(service: &str) -> bool {
    !service.trim_start().to_ascii_lowercase().starts_with("host")
}

/// A connection to the phone's `service` through the adb server.
async fn open_service(server: SocketAddr, serial: &str, service: &str) -> Result<TcpStream, String> {
    if !allowed_service(service) {
        return Err(format!("refused {service}: only the shared phone's services can be opened"));
    }
    let mut s = TcpStream::connect(server).await.map_err(|e| format!("adb server: {e}"))?;
    request(&mut s, &format!("host:transport:{serial}")).await?;
    request(&mut s, service).await?;
    Ok(s)
}

struct Stream {
    /// Data from the developer, for the adb server.
    to_server: mpsc::UnboundedSender<Vec<u8>>,
    /// The developer acknowledged our last WRTE.
    acked: Arc<Notify>,
    reader: tokio::task::JoinHandle<()>,
}

type Streams = Arc<Mutex<HashMap<u32, Stream>>>;

/// Serves the device protocol on `link` (the tunnel to the developer's adb) for the phone at `serial`, until the
/// developer disconnects.
pub async fn serve<S>(link: S, server: SocketAddr, serial: String, banner: Banner) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut rx, mut tx) = tokio::io::split(link);
    let (out, mut out_rx) = mpsc::unbounded_channel::<Packet>();
    let writer = tokio::spawn(async move {
        while let Some(p) = out_rx.recv().await {
            if tx.write_all(&p.encode()).await.is_err() {
                break;
            }
        }
    });

    // adb starts with CNXN. With auth off (as here: the owner's Allow is the consent), the reply is our CNXN.
    let hello = read_packet(&mut rx, MAX_PAYLOAD).await?;
    if hello.cmd != A_CNXN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "adb didn't start with CNXN"));
    }
    let max = hello.arg1.clamp(4096, MAX_PAYLOAD);
    let mut text = banner.text().into_bytes();
    text.push(0);
    let _ = out.send(Packet::new(A_CNXN, A_VERSION, max, text));

    let streams: Streams = Arc::default();
    let next_id = Arc::new(AtomicU32::new(1));
    let result = loop {
        let p = match read_packet(&mut rx, max).await {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break Ok(()),
            Err(e) => break Err(e),
        };
        match p.cmd {
            A_OPEN => {
                let service = String::from_utf8_lossy(&p.data).trim_end_matches('\0').to_string();
                let local = next_id.fetch_add(1, Ordering::Relaxed);
                let (out, streams, serial) = (out.clone(), streams.clone(), serial.clone());
                tokio::spawn(open(out, streams, server, serial, service, local, p.arg0, max));
            }
            A_WRTE => {
                let known = streams.lock().unwrap().get(&p.arg1).map(|s| s.to_server.send(p.data).is_ok());
                if known != Some(true) {
                    let _ = out.send(Packet::new(A_CLSE, 0, p.arg0, Vec::new()));
                }
            }
            A_OKAY => {
                if let Some(s) = streams.lock().unwrap().get(&p.arg1) {
                    s.acked.notify_one();
                }
            }
            A_CLSE => {
                if let Some(s) = streams.lock().unwrap().remove(&p.arg1) {
                    s.reader.abort();
                }
            }
            // A new CNXN means adb started over: drop everything and answer again.
            A_CNXN => {
                for (_, s) in streams.lock().unwrap().drain() {
                    s.reader.abort();
                }
                let mut text = banner.text().into_bytes();
                text.push(0);
                let _ = out.send(Packet::new(A_CNXN, A_VERSION, max, text));
            }
            A_AUTH => {}
            _ => {}
        }
    };
    for (_, s) in streams.lock().unwrap().drain() {
        s.reader.abort();
    }
    drop(out);
    let _ = writer.await;
    result
}

/// Opens one stream: the service on the adb server, then data both ways with adb's one-OKAY-per-WRTE flow control.
#[allow(clippy::too_many_arguments)]
async fn open(
    out: mpsc::UnboundedSender<Packet>,
    streams: Streams,
    server: SocketAddr,
    serial: String,
    service: String,
    local: u32,
    remote: u32,
    max: u32,
) {
    let socket = match open_service(server, &serial, &service).await {
        Ok(s) => s,
        Err(_) => {
            let _ = out.send(Packet::new(A_CLSE, 0, remote, Vec::new()));
            return;
        }
    };
    let (mut sock_rx, mut sock_tx) = socket.into_split();
    let (to_server, mut from_dev) = mpsc::unbounded_channel::<Vec<u8>>();
    let acked = Arc::new(Notify::new());

    // Phone -> developer: one WRTE at a time, each waiting for the developer's OKAY.
    let reader = {
        let (out, acked, streams) = (out.clone(), acked.clone(), streams.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; max as usize];
            loop {
                let n = match sock_rx.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                if out.send(Packet::new(A_WRTE, local, remote, buf[..n].to_vec())).is_err() {
                    return;
                }
                acked.notified().await;
            }
            streams.lock().unwrap().remove(&local);
            let _ = out.send(Packet::new(A_CLSE, local, remote, Vec::new()));
        })
    };
    streams.lock().unwrap().insert(local, Stream { to_server, acked, reader });
    let _ = out.send(Packet::new(A_OKAY, local, remote, Vec::new()));

    // Developer -> phone: write, then OKAY so adb sends the next WRTE.
    while let Some(data) = from_dev.recv().await {
        if sock_tx.write_all(&data).await.is_err() {
            break;
        }
        if out.send(Packet::new(A_OKAY, local, remote, Vec::new())).is_err() {
            break;
        }
    }
    let _ = sock_tx.shutdown().await;
}

/// The banner for a phone, from what the owner's adb knows about it. Blocks.
pub fn banner_for(adb: &crate::adb::Adb, serial: &str) -> Result<Banner, String> {
    let props = adb.shell(serial, "getprop ro.product.name; getprop ro.product.model; getprop ro.product.device")?;
    let mut lines = props.lines().map(str::trim);
    let mut next = || lines.next().unwrap_or_default().to_string();
    let (product, model, device) = (next(), next(), next());
    let out = adb.run(&["-s", serial, "features"], std::time::Duration::from_secs(10))?;
    let features = out.text.split(['\n', ',']).map(str::trim).filter(|f| !f.is_empty()).map(str::to_string).collect();
    Ok(Banner { product, model, device, features })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn refuses_host_services() {
        for s in ["host:kill", "host:transport:other", "host-serial:x:features", "host-local:devices", " HOST:version"] {
            assert!(!allowed_service(s), "{s}");
        }
        for s in ["shell:id", "sync:", "tcp:8080", "exec:cmd package list packages", "reboot:"] {
            assert!(allowed_service(s), "{s}");
        }
    }

    #[test]
    fn packets_round_trip() {
        let p = Packet::new(A_WRTE, 3, 7, b"hello".to_vec());
        let bytes = p.encode();
        assert_eq!(&bytes[..4], b"WRTE");
        let back = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
            read_packet(&mut bytes.as_slice(), MAX_PAYLOAD).await.unwrap()
        });
        assert_eq!(back, p);
    }

    #[test]
    fn banner_hides_delayed_ack() {
        let b = Banner { product: "p".into(), model: "m".into(), device: "d".into(), features: vec!["shell_v2".into(), "delayed_ack".into(), "cmd".into()] };
        assert_eq!(b.text(), "device::ro.product.name=p;ro.product.model=m;ro.product.device=d;features=shell_v2,cmd");
    }

    /// A stand-in adb server: accepts `host:transport:SN1`, then `echo:` streams echo and anything else fails.
    async fn fake_adb_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    for expect in ["host:transport:SN1", "echo:"] {
                        let mut len = [0u8; 4];
                        s.read_exact(&mut len).await.unwrap();
                        let len = usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap();
                        let mut req = vec![0u8; len];
                        s.read_exact(&mut req).await.unwrap();
                        if req != expect.as_bytes() {
                            let msg = "unknown service";
                            s.write_all(format!("FAIL{:04x}{msg}", msg.len()).as_bytes()).await.unwrap();
                            return;
                        }
                        s.write_all(b"OKAY").await.unwrap();
                    }
                    let mut buf = vec![0u8; 8192];
                    loop {
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn bridge_answers_like_adbd_and_carries_streams() {
        let server = fake_adb_server().await;
        let (host, bridge) = tokio::io::duplex(1 << 20);
        let banner = Banner { product: "p".into(), model: "M".into(), device: "d".into(), features: vec!["shell_v2".into()] };
        tokio::spawn(serve(bridge, server, "SN1".into(), banner));
        let (mut rx, mut tx) = tokio::io::split(host);

        tx.write_all(&Packet::new(A_CNXN, A_VERSION, MAX_PAYLOAD, b"host::features=shell_v2\0".to_vec()).encode()).await.unwrap();
        let cnxn = read_packet(&mut rx, MAX_PAYLOAD).await.unwrap();
        assert_eq!(cnxn.cmd, A_CNXN);
        assert!(String::from_utf8_lossy(&cnxn.data).starts_with("device::ro.product.name=p;ro.product.model=M"));

        // A service the phone doesn't have is closed.
        tx.write_all(&Packet::new(A_OPEN, 10, 0, b"nope:\0".to_vec()).encode()).await.unwrap();
        let p = read_packet(&mut rx, MAX_PAYLOAD).await.unwrap();
        assert_eq!((p.cmd, p.arg1), (A_CLSE, 10));

        // An echo stream: OPEN, OKAY, then WRTE both ways with OKAYs.
        tx.write_all(&Packet::new(A_OPEN, 11, 0, b"echo:\0".to_vec()).encode()).await.unwrap();
        let okay = read_packet(&mut rx, MAX_PAYLOAD).await.unwrap();
        assert_eq!((okay.cmd, okay.arg1), (A_OKAY, 11));
        let id = okay.arg0;
        let mut echoed = Vec::new();
        for chunk in [b"hello ".to_vec(), b"bridge".to_vec()] {
            tx.write_all(&Packet::new(A_WRTE, 11, id, chunk).encode()).await.unwrap();
        }
        while echoed.len() < 12 {
            let p = read_packet(&mut rx, MAX_PAYLOAD).await.unwrap();
            match p.cmd {
                A_OKAY => assert_eq!((p.arg0, p.arg1), (id, 11)),
                A_WRTE => {
                    echoed.extend_from_slice(&p.data);
                    tx.write_all(&Packet::new(A_OKAY, 11, id, Vec::new()).encode()).await.unwrap();
                }
                other => panic!("unexpected {other:x}"),
            }
        }
        assert_eq!(echoed, b"hello bridge");

        // Closing from the developer's side ends the stream quietly.
        tx.write_all(&Packet::new(A_CLSE, 11, id, Vec::new()).encode()).await.unwrap();
    }
}
