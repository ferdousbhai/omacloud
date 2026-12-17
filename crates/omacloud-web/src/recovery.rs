//! Account recovery code helpers for opening Storage at Omacloud directly in
//! a browser without rotating any computer's storage key.
//!
//! Matches `omacloud_core::devices::{root_key, open_with}` byte-for-byte.

use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};

use crate::Result;

fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn root_key(code: &str) -> Result<SigningKey> {
    let norm = normalize_code(code);
    if norm.len() != 28 {
        return Err("a recovery code has 28 characters".into());
    }
    let seed: [u8; 32] = Sha256::new()
        .chain_update(b"omacloud-recovery-v1\n")
        .chain_update(norm.as_bytes())
        .finalize()
        .into();
    Ok(SigningKey::from_bytes(&seed))
}

/// The account's root public key (64 hex chars) derived from a 28-char recovery code.
///
/// # Errors
///
/// If `code` does not contain 28 alphanumeric characters.
pub fn root_hex(code: &str) -> Result<String> {
    let key = root_key(code)?;
    Ok(hex::encode(key.verifying_key().to_bytes()))
}

/// Unseal a hex-encoded `crypto_box` sealed box addressed to the account root key.
///
/// # Errors
///
/// If `code` is malformed, `sealed_hex` isn't hex, or the box wasn't sealed to this recovery code.
pub fn open(code: &str, sealed_hex: &str) -> Result<Vec<u8>> {
    let key = root_key(code)?;
    let sealed = hex::decode(sealed_hex.trim()).map_err(|_| "sealed secret is not hex".to_string())?;
    crypto_box::SecretKey::from(key.to_scalar_bytes())
        .unseal(&sealed)
        .map_err(|_| "this recovery code does not open the secret".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_core_root_key_and_unseals_epoch_box() {
        let code = omacloud_core::devices::new_recovery_code();
        let core_key = omacloud_core::devices::root_key(&code).unwrap();
        let expected_hex = omacloud_core::devices::public_hex(&core_key);
        assert_eq!(root_hex(&code).unwrap(), expected_hex);
        assert_eq!(root_hex(&code.to_uppercase().replace('-', " ")).unwrap(), expected_hex);

        let sealed = omacloud_core::epoch::seal(&expected_hex, &"secret-token-123").unwrap();
        let opened: String = serde_json::from_slice(&open(&code, &sealed).unwrap()).unwrap();
        assert_eq!(opened, "secret-token-123");
        assert!(open("AAAA-BBBB-CCCC-DDDD-EEEE-FFFF-GGGG", &sealed).is_err());
    }
}
