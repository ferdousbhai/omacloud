//! A file a browser sends to its account: the browser's half of
//! `omacloud_core::inbox`, which has the reasons. The session's key signs
//! where the file goes and what it is; a member computer's endorsement of
//! that key rides along; the repository's key seals the lot.

use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Reader, Result};

/// What a computer's inbox takes: sealed with the repository's key, a
/// header's length (4 bytes, little endian), the header, and the content.
/// `seed` is the session's signing key and `endorsement` a member's word for
/// it, both as the web link carried them; `mtime` is when the file last
/// changed (Unix milliseconds); `nonce` must be random and used once.
///
/// # Errors
///
/// If the seed isn't 32 bytes or the endorsement isn't JSON.
pub fn make(
    reader: &Reader,
    seed: &[u8],
    endorsement: &str,
    path: &str,
    mtime: u64,
    nonce: [u8; 16],
    content: &[u8],
) -> Result<Vec<u8>> {
    let seed: [u8; 32] = seed.try_into().map_err(|_| "the upload key is damaged".to_string())?;
    let endorsement: Value = serde_json::from_str(endorsement).map_err(|_| "the upload key is damaged".to_string())?;
    // as `omacloud_core::inbox::upload_signed_bytes` spells it
    let signed = format!("omacloud-upload-v1\n{path}\n{}\n", hex::encode(Sha256::digest(content)));
    let sig = SigningKey::from_bytes(&seed).sign(signed.as_bytes());
    let header = json!({
        "v": 1,
        "path": path,
        "mtime": mtime,
        "endorsement": endorsement,
        "sig": hex::encode(sig.to_bytes()),
    })
    .to_string();
    let len = u32::try_from(header.len()).map_err(|_| "the header is too long".to_string())?;
    let mut plain = Vec::with_capacity(4 + header.len() + content.len());
    plain.extend_from_slice(&len.to_le_bytes());
    plain.extend_from_slice(header.as_bytes());
    plain.extend_from_slice(content);
    reader.seal(nonce, &plain)
}

/// A signed inbox file-management action (`delete`, `rename`, or `mkdir`) sealed
/// with the repository's key so a member computer executes it and syncs the result.
///
/// # Errors
///
/// If `seed` isn't 32 bytes, `endorsement` isn't JSON, or `op` is unsupported.
pub fn make_action(
    reader: &Reader,
    seed: &[u8],
    endorsement: &str,
    op: &str,
    path: &str,
    to: &str,
    nonce: [u8; 16],
) -> Result<Vec<u8>> {
    if !matches!(op, "delete" | "rename" | "mkdir") {
        return Err(format!("unsupported action {op:?}"));
    }
    let seed: [u8; 32] = seed.try_into().map_err(|_| "the upload key is damaged".to_string())?;
    let endorsement: Value = serde_json::from_str(endorsement).map_err(|_| "the upload key is damaged".to_string())?;
    let signed = format!("omacloud-inbox-v2\n{op}\n{path}\n{to}\n");
    let sig = SigningKey::from_bytes(&seed).sign(signed.as_bytes());
    let mut header = json!({
        "v": 2,
        "op": op,
        "path": path,
        "endorsement": endorsement,
        "sig": hex::encode(sig.to_bytes()),
    });
    if !to.is_empty() {
        header["to"] = json!(to);
    }
    let header_str = header.to_string();
    let len = u32::try_from(header_str.len()).map_err(|_| "the header is too long".to_string())?;
    let mut plain = Vec::with_capacity(4 + header_str.len());
    plain.extend_from_slice(&len.to_le_bytes());
    plain.extend_from_slice(header_str.as_bytes());
    reader.seal(nonce, &plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    #[test]
    fn make_action_round_trips_through_core_inbox_open_item() {
        let master = serde_json::json!({
            "encrypt": STANDARD.encode([1u8; 32]),
            "mac": { "k": STANDARD.encode([2u8; 16]), "r": STANDARD.encode([3u8; 16]) },
        })
        .to_string();
        let reader = Reader::with_key(master.as_bytes()).unwrap();
        let device = SigningKey::generate(&mut rand::rng());
        let (seed, pub_hex) = omacloud_core::inbox::session_key();
        let endorsement = omacloud_core::inbox::Endorsement::new(&device, &pub_hex, 5000);
        let end_json = serde_json::to_string(&endorsement).unwrap();
        let member = omacloud_core::devices::public_hex(&device);

        let sealed = make_action(
            &reader,
            &seed,
            &end_json,
            "rename",
            "Work/old.md",
            "Work/new.md",
            [9u8; 16],
        )
        .unwrap();
        let plain = reader.unseal(&sealed).unwrap();
        let item = omacloud_core::inbox::open_item(&plain, 1000, |d| d == member).unwrap();
        assert_eq!(
            item,
            omacloud_core::inbox::InboxItem::Rename {
                from: std::path::PathBuf::from("Work/old.md"),
                to: std::path::PathBuf::from("Work/new.md"),
            }
        );
    }
}
