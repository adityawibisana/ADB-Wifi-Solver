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
/// How long the relay waits for the sharer to [`Msg::Accept`] a session.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest binary frame in a session. Senders chunk data well below this.
pub const MAX_FRAME: usize = 1 << 17;

/// The relay's UDP address helper, for direct connections: a datagram of [`REFLECT_LEN`] bytes starting with this
/// gets back this followed by the sender's `ip:port` as the relay sees it. Requests are padded to the full length
/// so an answer is never bigger than its question.
pub const REFLECT_MAGIC: &[u8] = b"adbqr-reflect1";
pub const REFLECT_LEN: usize = 64;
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
        /// UDP port of the relay's address helper (see [`REFLECT_MAGIC`]), on the same host, if it runs one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        udp_port: Option<u16>,
    },
    /// Client → relay. `proof` is base64url of [`auth::AccessKey::proof`].
    Auth { version: u32, proof: String },
    /// Relay → client: the key was accepted.
    AuthOk,
    Ping,
    Pong,

    /// Sharer → relay, on its control connection: the phones it shares now, replacing the previous list.
    Register { shares: Vec<ShareEntry> },
    /// Relay → sharer: the list is active, except shares whose code another sharer already uses.
    Registered { taken: Vec<String> },
    /// Developer → relay: connect to the share with this 6-digit code, to pair with it.
    Pair { code: String },
    /// Developer → relay: connect to a share paired before, by its id.
    Open { share: String },
    /// Relay → sharer, on its control connection: someone wants a session with `share`. The sharer answers by
    /// opening a new connection and sending [`Msg::Accept`].
    Incoming { session: String, share: String, kind: SessionKind },
    /// Sharer → relay, as the first request on a new connection: join this session.
    Accept { session: String },
    /// Relay → both ends: the two connections are joined. From here on only binary frames, end-to-end encrypted,
    /// pass between them, and closing one closes the other.
    Connected,
    /// Either side: a request was refused. The connection stays open unless a close frame follows.
    Error { code: String, message: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ShareEntry {
    pub id: String,
    pub code: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// First contact by code: key exchange and the owner's Allow / Deny.
    Pair,
    /// A tunnel to the phone from a developer the owner allowed before.
    Open,
}

/// Error codes in [`Msg::Error`].
pub mod error {
    /// No share has that code or id: wrong code, or its owner isn't online.
    pub const NO_SHARE: &str = "no_share";
    /// The sharer didn't pick up the session in time.
    pub const NO_ANSWER: &str = "no_answer";
    /// The request isn't valid here.
    pub const BAD_REQUEST: &str = "bad_request";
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
    fn session_messages_round_trip() {
        let msgs = [
            Msg::Register { shares: vec![ShareEntry { id: "s1".into(), code: "482913".into() }] },
            Msg::Incoming { session: "x".into(), share: "s1".into(), kind: SessionKind::Pair },
            Msg::Connected,
        ];
        for msg in msgs {
            assert_eq!(Msg::from_json(&msg.to_json()).unwrap(), msg);
        }
        assert_eq!(Msg::Pair { code: "1".into() }.to_json(), r#"{"type":"pair","code":"1"}"#);
    }

    #[test]
    fn challenge_hint_is_optional() {
        let msg = Msg::Challenge { version: 1, challenge: "c".into(), key_id_hint: None, udp_port: None };
        assert_eq!(msg.to_json(), r#"{"type":"challenge","version":1,"challenge":"c"}"#);
        assert_eq!(Msg::from_json(&msg.to_json()).unwrap(), msg);
    }
}
