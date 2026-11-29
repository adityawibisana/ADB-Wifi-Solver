//! Wire format shared by adbqr and adbqr-relay: control messages and the access-key handshake.
//!
//! Every connection starts the same way. The relay sends [`Msg::Challenge`], the client answers with
//! [`Msg::Auth`] carrying an HMAC of the challenge (see [`auth`]), and the relay replies [`Msg::AuthOk`] or
//! closes with [`CLOSE_AUTH_FAILED`]. Nothing else is accepted before that.

pub mod auth;

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Bumped when a change to the messages breaks older clients or relays.
pub const PROTOCOL_VERSION: u32 = 1;
/// The relay's WebSocket endpoint.
pub const WS_PATH: &str = "/ws";
/// How long the relay waits for [`Msg::Auth`] before closing.
pub const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest message the relay reads before the client has authenticated.
pub const MAX_AUTH_MESSAGE: usize = 1024;

/// WebSocket close codes the relay uses.
pub const CLOSE_AUTH_FAILED: u16 = 4001;
pub const CLOSE_AUTH_TIMEOUT: u16 = 4002;
pub const CLOSE_PROTOCOL: u16 = 4003;

/// A control message, sent as a JSON text frame: `{"type": "challenge", ...}`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    /// Relay → client, first message on every connection. `challenge` is base64url.
    Challenge {
        version: u32,
        challenge: String,
        /// Reserved for per-user keys; the relay leaves it out while there's one shared key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_id_hint: Option<String>,
    },
    /// Client → relay. `proof` is base64url of [`auth::AccessKey::proof`].
    Auth { version: u32, proof: String },
    /// Relay → client: the key was accepted.
    AuthOk,
    Ping,
    Pong,
    /// Either side: a request was refused. The connection stays open unless a close frame follows.
    Error { code: String, message: String },
}

impl Msg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("Msg always serializes")
    }

    pub fn from_json(text: &str) -> Result<Msg, serde_json::Error> {
        serde_json::from_str(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_use_a_type_tag() {
        let msg = Msg::Auth { version: 1, proof: "abc".into() };
        assert_eq!(msg.to_json(), r#"{"type":"auth","version":1,"proof":"abc"}"#);
        assert_eq!(Msg::from_json(r#"{"type":"auth_ok"}"#).unwrap(), Msg::AuthOk);
    }

    #[test]
    fn challenge_hint_is_optional() {
        let msg = Msg::Challenge { version: 1, challenge: "c".into(), key_id_hint: None };
        assert_eq!(msg.to_json(), r#"{"type":"challenge","version":1,"challenge":"c"}"#);
        assert_eq!(Msg::from_json(&msg.to_json()).unwrap(), msg);
    }
}
