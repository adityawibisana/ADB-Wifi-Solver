//! `remote.json` in the app's config folder: the relay settings, this install's identity, the phones it shares
//! and the remote phones it connects to.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    /// Relay address, normalized: `wss://relay.example.com`.
    pub server: String,
    /// Relay access key, as typed.
    pub key: String,
    /// What the other person sees: "<name> wants to debug Pixel 8". Empty means this PC's name.
    pub name: String,
    /// Don't try direct connections; everything goes through the relay.
    pub relay_only: bool,
    /// This install's X25519 key pair, base64url. Made on first start.
    pub identity: Option<IdentityKeys>,
    /// Phones this PC shares.
    pub shares: Vec<Share>,
    /// Remote phones this PC paired with.
    pub saved: Vec<Saved>,
    /// Serial numbers of phones adbqr turned `adb tcpip` on for and still has to turn it off on: the phone wasn't
    /// connected when sharing stopped, or a tunnel was still using it. Tried until the phone is connected.
    pub usb_pending: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct IdentityKeys {
    pub private: String,
    pub public: String,
}

/// What a phone says about itself, passed to the developer when pairing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Phone {
    pub serialno: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub android: Option<String>,
}

impl Phone {
    pub fn title(&self) -> String {
        self.name.clone().or_else(|| self.model.clone()).unwrap_or_else(|| self.serialno.clone())
    }
}

/// A phone this PC shares.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Share {
    /// Random id the relay and agreed developers know it by.
    pub id: String,
    pub phone: Phone,
    /// 6 digits. Changes only on Revoke code.
    pub code: String,
    /// Registered with the relay. Off after Stop sharing.
    pub sharing: bool,
    pub agreed: Vec<Agreed>,
    /// Reach the phone through `adb tcpip` and its own adbd, which asks to allow each new PC. Off: adbqr stands in
    /// for adbd and passes streams to the owner's adb server, so nothing changes on the phone.
    pub direct: bool,
    /// adbqr turned on `adb tcpip`, so it turns it off when sharing stops.
    pub tcpip_by_us: bool,
}

/// A developer the owner allowed for a shared phone. They reconnect without asking.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Agreed {
    /// Their identity key, base64url.
    pub key: String,
    pub name: String,
    /// Unix seconds.
    pub added: u64,
    pub last: u64,
}

/// A remote phone this PC paired with.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Saved {
    pub share: String,
    /// The owner's identity key, base64url: tunnels only talk to that key.
    pub sharer_key: String,
    pub owner: String,
    pub phone: Phone,
    /// adb reaches the phone at `127.0.0.1:<port>`. Kept between runs so its adb serial stays the same.
    pub port: u16,
    /// Keep the tunnel up and adb connected.
    pub connect: bool,
    pub added: u64,
}

impl Config {
    /// The saved settings, or the defaults and why when there are none. A file that exists but can't be read is
    /// copied aside first: adbqr saves a new identity over it right after, which would lose the relay key, the
    /// shares and every pairing.
    pub fn load(path: &Path) -> (Config, Option<String>) {
        let error = match std::fs::read_to_string(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Config::default(), None),
            Err(e) => e.to_string(),
            Ok(text) => match serde_json::from_str(&text) {
                Ok(config) => return (config, None),
                Err(e) => e.to_string(),
            },
        };
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let backup = path.with_extension(format!("json.bad-{secs}"));
        let kept = match std::fs::copy(path, &backup) {
            Ok(_) => format!("kept it as {}", backup.display()),
            Err(e) => format!("and could not keep a copy: {e}"),
        };
        (Config::default(), Some(format!("remote: could not read {} ({error}); starting empty, {kept}", path.display())))
    }

    /// Writes to a temporary file first, so a crash can't leave half a file.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    pub fn share(&self, id: &str) -> Option<&Share> {
        self.shares.iter().find(|s| s.id == id)
    }

    pub fn share_mut(&mut self, id: &str) -> Option<&mut Share> {
        self.shares.iter_mut().find(|s| s.id == id)
    }

    /// If adbqr turned `adb tcpip` on for this share, hands turning it off to [`Config::usb_pending`].
    pub fn queue_usb(&mut self, id: &str) {
        let Some(s) = self.share_mut(id).filter(|s| s.tcpip_by_us) else { return };
        s.tcpip_by_us = false;
        let serialno = s.phone.serialno.clone();
        if !self.usb_pending.contains(&serialno) {
            self.usb_pending.push(serialno);
        }
    }

    pub fn saved(&self, share: &str) -> Option<&Saved> {
        self.saved.iter().find(|s| s.share == share)
    }

    pub fn saved_mut(&mut self, share: &str) -> Option<&mut Saved> {
        self.saved.iter_mut().find(|s| s.share == share)
    }

    /// A random 6-digit code no other share of this PC uses.
    pub fn new_code(&self) -> String {
        use rand::Rng;
        loop {
            let code = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
            if !self.shares.iter().any(|s| s.code == code) {
                return code;
            }
        }
    }
}

/// This PC's name, for when no name is set.
pub fn computer_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|n| !n.trim().is_empty()))
        .unwrap_or_else(|| "This PC".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads() {
        let dir = std::env::temp_dir().join(format!("adbqr-remote-test-{}", std::process::id()));
        let path = dir.join("remote.json");
        let share = Share { id: "s1".into(), code: "482913".into(), sharing: true, ..Share::default() };
        let config = Config { server: "wss://r".into(), key: "k".repeat(40), name: "Me".into(), shares: vec![share], ..Config::default() };
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path), (config, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_empty() {
        assert_eq!(Config::load(Path::new("does/not/exist.json")), (Config::default(), None));
    }

    #[test]
    fn broken_file_is_kept() {
        let dir = std::env::temp_dir().join(format!("adbqr-remote-broken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("remote.json");
        std::fs::write(&path, r#"{"server": 5}"#).unwrap();
        let (config, why) = Config::load(&path);
        assert_eq!(config, Config::default());
        assert!(why.unwrap().contains("kept it as"));
        let copies: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).collect();
        assert!(copies.iter().any(|e| e.file_name().to_string_lossy().starts_with("remote.json.bad-")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codes_are_six_digits_and_unique() {
        let mut config = Config::default();
        for _ in 0..50 {
            let code = config.new_code();
            assert!(code.len() == 6 && code.chars().all(|c| c.is_ascii_digit()), "{code}");
            assert!(!config.shares.iter().any(|s| s.code == code));
            config.shares.push(Share { code, ..Share::default() });
        }
    }

    #[test]
    fn phone_title_prefers_the_name() {
        let mut phone = Phone { serialno: "R5".into(), ..Phone::default() };
        assert_eq!(phone.title(), "R5");
        phone.model = Some("SM-S918B".into());
        assert_eq!(phone.title(), "SM-S918B");
        phone.name = Some("Galaxy S23 Ultra".into());
        assert_eq!(phone.title(), "Galaxy S23 Ultra");
    }
}
