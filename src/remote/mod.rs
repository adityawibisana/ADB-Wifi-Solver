//! Remote debugging through a relay (issue #2). For now: the relay settings and testing them.

mod client;
mod config;

use adbqr_proto::auth::AccessKey;
use config::Config;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
pub struct Remote {
    config: Mutex<Config>,
    path: Mutex<Option<PathBuf>>,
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
    /// Server and key are saved, so sharing and connecting can start.
    configured: bool,
}

impl Remote {
    pub fn load(&self, path: &Path) -> String {
        let config = Config::load(path);
        let line = format!("remote: relay {}", if config.server.is_empty() { "not set" } else { &config.server });
        *self.config.lock().unwrap() = config;
        *self.path.lock().unwrap() = Some(path.to_path_buf());
        line
    }

    fn save(&self) -> Result<(), String> {
        let Some(path) = self.path.lock().unwrap().clone() else { return Ok(()) };
        let config = self.config.lock().unwrap().clone();
        config.save(&path).map_err(|e| format!("Could not save {}: {e}", path.display()))
    }

    pub fn dto(&self) -> Dto {
        let c = self.config.lock().unwrap();
        Dto {
            server: c.server.clone(),
            key: c.key.clone(),
            name: c.name.clone(),
            default_name: config::computer_name(),
            configured: !c.server.is_empty() && AccessKey::parse(&c.key).is_ok(),
        }
    }

    pub fn server(&self) -> String {
        self.config.lock().unwrap().server.clone()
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
        self.save()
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
        assert_eq!(remote.set_server("relay.example.com", "short", "").unwrap_err(), "Access key is 5 characters; it needs at least 32.");
        remote.set_server("relay.example.com", &format!(" {} ", "k".repeat(40)), " Me ").unwrap();
        let dto = remote.dto();
        assert_eq!(dto.server, "wss://relay.example.com");
        assert_eq!(dto.key, "k".repeat(40));
        assert!(dto.configured);
        assert_eq!(dto.name, "Me");
    }

    #[tokio::test]
    async fn test_points_at_the_wrong_field() {
        assert_eq!(Remote::test("", "").await.field, Some("server"));
        assert_eq!(Remote::test("wss://x", "short").await.field, Some("key"));
    }
}
