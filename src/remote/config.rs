//! `remote.json` in the app's config folder: the relay settings, and later the shared and saved phones.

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
}

impl Config {
    pub fn load(path: &Path) -> Config {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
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
        let config = Config { server: "wss://r".into(), key: "k".repeat(40), name: "Me".into() };
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path), config);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_broken_file_is_empty() {
        assert_eq!(Config::load(Path::new("does/not/exist.json")), Config::default());
    }
}
