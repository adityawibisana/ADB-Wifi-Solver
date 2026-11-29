//! Access-key handshake. The key itself never goes over the wire: the client proves it has the key by
//! answering a random challenge with `HMAC-SHA256(key, challenge ‖ "adbqr-relay-v1")`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use rand::RngCore;
use sha2::Sha256;
use std::fmt;

/// Prefix of keys made by `adbqr-relay gen-key`. Any other string of [`MIN_KEY_LEN`] or more also works.
pub const KEY_PREFIX: &str = "ak_";
/// Shortest key accepted, in characters.
pub const MIN_KEY_LEN: usize = 32;
pub const CHALLENGE_LEN: usize = 32;
const CONTEXT: &[u8] = b"adbqr-relay-v1";

/// A relay access key. The key is the string's bytes, so a key can be any long string, not just one from
/// `gen-key`. Debug output is redacted so a key can't end up in a log by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessKey(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    TooShort(usize),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            KeyError::TooShort(len) => write!(f, "access key is {len} characters; it needs at least {MIN_KEY_LEN}"),
        }
    }
}

impl std::error::Error for KeyError {}

impl fmt::Debug for AccessKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("AccessKey(..)")
    }
}

impl AccessKey {
    /// A new random key: `ak_` plus 32 random bytes in base64url.
    pub fn generate() -> AccessKey {
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        AccessKey(format!("{KEY_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
    }

    /// Accepts any string of at least [`MIN_KEY_LEN`] characters once surrounding whitespace is trimmed.
    pub fn parse(text: &str) -> Result<AccessKey, KeyError> {
        let text = text.trim();
        let len = text.chars().count();
        if len < MIN_KEY_LEN {
            return Err(KeyError::TooShort(len));
        }
        Ok(AccessKey(text.to_string()))
    }

    /// The key as text, for printing from `gen-key` or saving in a config file.
    pub fn expose(&self) -> &str {
        &self.0
    }

    fn mac(&self, challenge: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_bytes()).expect("HMAC takes any key length");
        mac.update(challenge);
        mac.update(CONTEXT);
        mac
    }

    /// The client's answer to `challenge`.
    pub fn proof(&self, challenge: &[u8]) -> Vec<u8> {
        self.mac(challenge).finalize().into_bytes().to_vec()
    }

    /// Constant-time check that `proof` answers `challenge` for this key.
    pub fn verify(&self, challenge: &[u8], proof: &[u8]) -> bool {
        self.mac(challenge).verify_slice(proof).is_ok()
    }
}

/// Index of the key in `keys` that `proof` was made with. Every key is checked, so the time taken doesn't
/// show which one matched.
pub fn find_key(keys: &[AccessKey], challenge: &[u8], proof: &[u8]) -> Option<usize> {
    let mut found = None;
    for (i, key) in keys.iter().enumerate() {
        if key.verify(challenge, proof) && found.is_none() {
            found = Some(i);
        }
    }
    found
}

pub fn new_challenge() -> [u8; CHALLENGE_LEN] {
    let mut challenge = [0u8; CHALLENGE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut challenge);
    challenge
}

pub fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_parse_back() {
        let key = AccessKey::generate();
        assert!(key.expose().starts_with(KEY_PREFIX));
        assert_eq!(key.expose().len(), 3 + 43);
        assert_eq!(AccessKey::parse(&format!("  {}\n", key.expose())).unwrap(), key);
        assert_ne!(AccessKey::generate(), key);
    }

    #[test]
    fn short_keys_are_rejected() {
        assert_eq!(AccessKey::parse("too short"), Err(KeyError::TooShort(9)));
        assert!(AccessKey::parse(&"x".repeat(MIN_KEY_LEN)).is_ok());
    }

    #[test]
    fn proof_matches_only_its_key_and_challenge() {
        let key = AccessKey::generate();
        let challenge = new_challenge();
        let proof = key.proof(&challenge);
        assert!(key.verify(&challenge, &proof));
        assert!(!AccessKey::generate().verify(&challenge, &proof));
        assert!(!key.verify(&new_challenge(), &proof));
        assert!(!key.verify(&challenge, &proof[..31]));
    }

    #[test]
    fn proof_is_hmac_of_challenge_and_context() {
        // HMAC-SHA256(key = "k" * 32, "abc" ‖ "adbqr-relay-v1"), so other implementations can check against it.
        let key = AccessKey::parse(&"k".repeat(32)).unwrap();
        let mut mac = Hmac::<Sha256>::new_from_slice(&[b'k'; 32]).unwrap();
        mac.update(b"abcadbqr-relay-v1");
        assert_eq!(key.proof(b"abc"), mac.finalize().into_bytes().to_vec());
    }

    #[test]
    fn find_key_picks_the_matching_key() {
        let keys = [AccessKey::generate(), AccessKey::generate()];
        let challenge = new_challenge();
        assert_eq!(find_key(&keys, &challenge, &keys[1].proof(&challenge)), Some(1));
        assert_eq!(find_key(&keys, &challenge, &AccessKey::generate().proof(&challenge)), None);
        assert_eq!(find_key(&[], &challenge, &keys[0].proof(&challenge)), None);
    }

    #[test]
    fn debug_hides_the_key() {
        assert_eq!(format!("{:?}", AccessKey::generate()), "AccessKey(..)");
    }
}
