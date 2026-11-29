//! Making a shared phone reachable for a tunnel: `adb tcpip 5555` so adbd listens on TCP, then an `adb forward`
//! from a local port to the phone's port 5555. That works over USB too, so the phone doesn't need to be on Wi-Fi.
//! These calls block; run them off the async runtime.

use crate::adb::{self, Adb};
use std::thread;
use std::time::{Duration, Instant};

const ADBD_PORT: &str = "5555";

/// Gets the phone at `serial` ready and returns a local port that reaches its adbd, and whether this turned on
/// `adb tcpip` (to turn it off again when sharing stops).
pub fn prepare(adb: &Adb, serial: &str) -> Result<(u16, bool), String> {
    let current = adb.shell(serial, "getprop service.adb.tcp.port").unwrap_or_default();
    let mut enabled = false;
    if current.trim() != ADBD_PORT {
        if !can_restart_adbd(serial) {
            return Err("The phone is connected by Wireless debugging, which adbqr can't share. \
                        Connect it with a USB cable, or with Switch to Wi-Fi (adb tcpip)."
                .into());
        }
        let out = adb.run(&["-s", serial, "tcpip", ADBD_PORT], Duration::from_secs(15))?;
        if !out.text.contains("restarting in TCP mode") {
            return Err(format!("adb tcpip failed: {}", out.text.trim()));
        }
        enabled = true;
        wait_online(adb, serial)?;
    }
    let out = adb.run(&["-s", serial, "forward", "tcp:0", &format!("tcp:{ADBD_PORT}")], Duration::from_secs(10))?;
    let port = out.text.trim().parse::<u16>().map_err(|_| format!("adb forward failed: {}", out.text.trim()))?;
    Ok((port, enabled))
}

/// USB serials and `ip:5555` keep working when adbd restarts in TCP mode; Wireless debugging connections don't.
fn can_restart_adbd(serial: &str) -> bool {
    if adb::is_mdns_serial(serial) {
        return false;
    }
    if adb::is_ip_port(serial) {
        return serial.ends_with(&format!(":{ADBD_PORT}"));
    }
    true
}

/// adbd restarts after `adb tcpip`; waits for the phone to come back.
fn wait_online(adb: &Adb, serial: &str) -> Result<(), String> {
    let start = Instant::now();
    thread::sleep(Duration::from_millis(500));
    while start.elapsed() < Duration::from_secs(20) {
        let devices = adb.quiet().devices().unwrap_or_default();
        if devices.iter().any(|d| d.serial == serial && d.state == "device") {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(300));
    }
    Err("The phone didn't come back after switching adb to TCP mode.".into())
}

pub fn remove_forward(adb: &Adb, serial: &str, port: u16) {
    let _ = adb.run(&["-s", serial, "forward", "--remove", &format!("tcp:{port}")], Duration::from_secs(10));
}

/// Undoes `adb tcpip`, so port 5555 isn't left open on the phone's network.
pub fn restore_usb(adb: &Adb, serial: &str) -> Result<(), String> {
    let out = adb.run(&["-s", serial, "usb"], Duration::from_secs(15))?;
    if out.text.contains("restarting in USB mode") {
        Ok(())
    } else {
        Err(out.text.trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_some_connections_survive_tcpip() {
        assert!(can_restart_adbd("R52W70XYZ12"));
        assert!(can_restart_adbd("192.168.1.20:5555"));
        assert!(!can_restart_adbd("192.168.1.20:37891"));
        assert!(!can_restart_adbd("adb-R52W70XYZ12-Qm8kLp._adb-tls-connect._tcp"));
    }
}
