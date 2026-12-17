//! Reading an Omacloud repository where the caller does the fetching: a web
//! page gets the bytes from the person's own storage and hands them here,
//! compiled to WebAssembly, to decrypt. So nothing here touches a network or
//! a disk, and the storage's key and the repository's password never leave
//! the browser.
//!
//! An Omacloud repository is a plain restic one (format 2): this reads the
//! key file, unpacked files (config, snapshots, indexes) and blobs in packs.

use std::{borrow::Cow, collections::HashMap, io::Read};

use aes256ctr_poly1305aes::{
    Aes256CtrPoly1305Aes,
    aead::{Aead, Nonce},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[cfg(target_arch = "wasm32")]
mod abi;
pub mod link;
pub mod recovery;
pub mod upload;

pub type Result<T> = std::result::Result<T, String>;

type Id = [u8; 32];

/// A blob's id from its hex.
fn id(hex_id: &str) -> Result<Id> {
    let mut id = [0; 32];
    hex::decode_to_slice(hex_id, &mut id).map_err(|_| format!("{hex_id:?} isn't an id"))?;
    Ok(id)
}

/// A repository's key: pre-expanded AES-256-CTR + Poly1305-AES cipher so each
/// blob decrypt doesn't redo the AES key schedule.
struct Key(Aes256CtrPoly1305Aes);

impl Key {
    fn new(raw: &[u8; 64]) -> Self {
        Self(Aes256CtrPoly1305Aes::new(raw.into()))
    }

    /// `data` is a nonce, the ciphertext and its MAC.
    fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        if data.len() < 32 {
            return Err("too short to be encrypted data".into());
        }
        self.0
            .decrypt(Nonce::<Aes256CtrPoly1305Aes>::from_slice(&data[..16]), &data[16..])
            .map_err(|_| "wrong key, or the data was changed".to_string())
    }

    /// The other way: `nonce`, then `plain` encrypted, then its MAC. The
    /// nonce must be random and used once; the caller brings it.
    fn encrypt(&self, nonce: [u8; 16], plain: &[u8]) -> Result<Vec<u8>> {
        let sealed = self
            .0
            .encrypt(Nonce::<Aes256CtrPoly1305Aes>::from_slice(&nonce), plain)
            .map_err(|_| "encrypting failed".to_string())?;
        let mut out = Vec::with_capacity(16 + sealed.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok(out)
    }
}

#[derive(Deserialize)]
struct KeyFile {
    #[serde(rename = "N")]
    n: u32,
    r: u32,
    p: u32,
    data: String,
    salt: String,
}

#[derive(Deserialize)]
struct MasterKey {
    mac: Mac,
    encrypt: String,
}

#[derive(Deserialize)]
struct Mac {
    k: String,
    r: String,
}

fn base64(s: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(s)
        .map_err(|_| "a key file field isn't base64".to_string())
}

fn unzstd(data: &[u8], capacity_hint: usize) -> Result<Vec<u8>> {
    // Cap pre-allocation so a tampered index header can't OOM the browser/WASM heap.
    let mut out = Vec::with_capacity(capacity_hint.min(1 << 20));
    ruzstd::decoding::StreamingDecoder::new(data)
        .map_err(|e| format!("not zstd: {e}"))?
        .read_to_end(&mut out)
        .map_err(|e| format!("not zstd: {e}"))?;
    Ok(out)
}

#[derive(Deserialize)]
struct IndexFile<'a> {
    #[serde(default, borrow)]
    packs: Vec<IndexPack<'a>>,
}

#[derive(Deserialize)]
struct IndexPack<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    #[serde(borrow)]
    blobs: Vec<IndexBlob<'a>>,
}

#[derive(Deserialize)]
struct IndexBlob<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    offset: u32,
    length: u32,
    uncompressed_length: Option<u32>,
}

/// Where a blob is: `length` bytes at `offset` of the pack.
#[derive(Clone, Serialize, Debug, PartialEq, Eq)]
pub struct Location {
    pub pack: String,
    pub offset: u32,
    pub length: u32,
    #[serde(skip)]
    compressed: bool,
}

/// Compact per-blob index entry referencing an interned pack id.
struct Entry {
    pack: u32,
    offset: u32,
    length: u32,
    uncompressed_length: Option<u32>,
}

/// An opened repository: its key, and where each blob is once the indexes
/// are in.
pub struct Reader {
    key: Key,
    packs: Vec<String>,
    pack_ids: HashMap<String, u32>,
    blobs: HashMap<Id, Entry>,
}

impl Reader {
    /// Open with the repository's password and one of its key files
    /// (`keys/<id>`, as stored). The wrong password for this file is an error.
    ///
    /// # Errors
    ///
    /// If the key file is damaged or the password doesn't open it.
    pub fn open(password: &str, key_file: &[u8]) -> Result<Self> {
        let file: KeyFile = serde_json::from_slice(key_file).map_err(|e| format!("not a key file: {e}"))?;
        let log_n = file.n.checked_ilog2().filter(|l| 1 << l == file.n);
        let params = log_n
            .and_then(|l| u8::try_from(l).ok())
            // cap scrypt work parameters so a malicious key file cannot OOM/DoS the browser or Worker
            .filter(|&l| l <= 22 && file.r >= 1 && file.r <= 64 && file.p >= 1 && file.p <= 16)
            .and_then(|l| scrypt::Params::new(l, file.r, file.p).ok())
            .ok_or("the key file's settings are damaged")?;
        let mut user = [0; 64];
        scrypt::scrypt(password.as_bytes(), &base64(&file.salt)?, &params, &mut user).map_err(|e| e.to_string())?;
        let master = Key::new(&user)
            .decrypt(&base64(&file.data)?)
            .map_err(|_| "the password doesn't open this repository".to_string())?;
        Self::with_key(&master)
    }

    /// Open with the repository's master key itself, as a key file holds it
    /// once opened (JSON: `mac.k`, `mac.r`, `encrypt`): no password is worked
    /// out, which is most of what opening costs. For a computer of the
    /// account, which holds the key (the daemon taking in uploads), and a
    /// browser given it in a web code or link.
    ///
    /// # Errors
    ///
    /// If it isn't a master key.
    pub fn with_key(master: &[u8]) -> Result<Self> {
        let master: MasterKey = serde_json::from_slice(master).map_err(|e| format!("not a master key: {e}"))?;
        let mut key = [0; 64];
        let parts = [
            (0, 32, base64(&master.encrypt)?),
            (32, 16, base64(&master.mac.k)?),
            (48, 16, base64(&master.mac.r)?),
        ];
        for (at, len, part) in parts {
            if part.len() != len {
                return Err("the master key is damaged".into());
            }
            key[at..at + len].copy_from_slice(&part);
        }
        Ok(Self {
            key: Key::new(&key),
            packs: Vec::new(),
            pack_ids: HashMap::new(),
            blobs: HashMap::new(),
        })
    }

    /// Encrypt with the repository's key, as its own files are: for what a
    /// browser leaves in the account's inbox. `nonce` must be random and
    /// used once.
    ///
    /// # Errors
    ///
    /// Never in practice: only if the cipher refuses the length.
    pub fn seal(&self, nonce: [u8; 16], plain: &[u8]) -> Result<Vec<u8>> {
        self.key.encrypt(nonce, plain)
    }

    /// Open what [`Reader::seal`] made.
    ///
    /// # Errors
    ///
    /// If it wasn't sealed with this repository's key.
    pub fn unseal(&self, sealed: &[u8]) -> Result<Vec<u8>> {
        self.key.decrypt(sealed)
    }

    /// The JSON of a config, snapshot or index file, as stored.
    ///
    /// # Errors
    ///
    /// If it doesn't decrypt with this repository's key.
    pub fn file(&self, stored: &[u8]) -> Result<Vec<u8>> {
        let plain = self.key.decrypt(stored)?;
        match plain.first() {
            Some(b'{' | b'[') => Ok(plain),
            Some(2) => unzstd(&plain[1..], plain.len().saturating_mul(2)),
            _ => Err("an unknown file format".into()),
        }
    }

    /// Take in an index file, as stored. Returns how many blobs it lists.
    ///
    /// # Errors
    ///
    /// If it doesn't decrypt or isn't an index.
    pub fn add_index(&mut self, stored: &[u8]) -> Result<usize> {
        let plain = self.file(stored)?;
        let index: IndexFile<'_> = serde_json::from_slice(&plain).map_err(|e| format!("not an index: {e}"))?;
        let total: usize = index.packs.iter().map(|p| p.blobs.len()).sum();
        self.blobs.reserve(total);
        let mut n = 0;
        for pack in index.packs {
            let pack_idx = match self.pack_ids.get(pack.id.as_ref()) {
                Some(&idx) => idx,
                None => {
                    let idx = u32::try_from(self.packs.len()).map_err(|_| "too many packs in index".to_string())?;
                    let owned = pack.id.into_owned();
                    self.packs.push(owned.clone());
                    _ = self.pack_ids.insert(owned, idx);
                    idx
                }
            };
            for blob in pack.blobs {
                _ = self.blobs.insert(
                    id(&blob.id)?,
                    Entry {
                        pack: pack_idx,
                        offset: blob.offset,
                        length: blob.length,
                        uncompressed_length: blob.uncompressed_length,
                    },
                );
                n += 1;
            }
        }
        Ok(n)
    }

    /// Where the blob is, to fetch that range of its pack.
    #[must_use]
    pub fn locate(&self, blob: &str) -> Option<Location> {
        let at = self.blobs.get(&id(blob).ok()?)?;
        Some(Location {
            pack: self.packs[at.pack as usize].clone(),
            offset: at.offset,
            length: at.length,
            compressed: at.uncompressed_length.is_some(),
        })
    }

    /// A blob's content from its bytes in the pack: a tree's JSON, or a
    /// piece of a file. Checked against the blob's id, so storage can't
    /// swap one blob for another.
    ///
    /// # Errors
    ///
    /// If the blob isn't indexed, doesn't decrypt, or isn't what its id says.
    pub fn blob(&self, blob: &str, stored: &[u8]) -> Result<Vec<u8>> {
        let want = id(blob)?;
        let at = self.blobs.get(&want).ok_or("not in the index")?;
        let mut plain = self.key.decrypt(stored)?;
        if let Some(uncompressed) = at.uncompressed_length {
            plain = unzstd(&plain, uncompressed as usize)?;
        }
        if Sha256::digest(&plain).as_slice() != want {
            return Err("the blob isn't what its id says".into());
        }
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_rejects_excessive_scrypt_parameters() {
        let bad = br#"{"N":16777216,"r":8,"p":1,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", bad).is_err());
        let bad_r = br#"{"N":32768,"r":1000,"p":1,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", bad_r).is_err());
    }
}
