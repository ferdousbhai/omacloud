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

/// Combined scrypt ROMix RAM ceiling (`128 * N * r`). Covers `rustic_core`'s
/// `Params::RECOMMENDED` (`N = 2^17, r = 8, p = 1` = 128 MiB) and standard
/// restic repositories while rejecting multi-hundred-MiB / GiB OOM payloads.
const MAX_SCRYPT_BYTES: u64 = 128 * 1024 * 1024;
/// Upper bound on the scrypt PBKDF2 work buffer (`128 * r * p`).
const MAX_SCRYPT_PBKDF_BYTES: u64 = 1024 * 1024;
/// Combined scrypt work ceiling (`N * r * p`) to bound CPU amplification via `p`.
const MAX_SCRYPT_WORK: u64 = 1 << 21;
/// Upper bound on zstd back-reference window allocation (covers zstd levels 1..20).
const MAX_ZSTD_WINDOW: u64 = 16 * 1024 * 1024;
/// Upper bound on a decompressed config, snapshot, or index file (`Reader::file`).
const MAX_FILE_DECOMPRESSED: usize = 64 * 1024 * 1024;
/// Upper bound on a decompressed data or tree blob (`Reader::blob`).
const MAX_BLOB_DECOMPRESSED: usize = 32 * 1024 * 1024;

fn unzstd(data: &[u8], capacity_hint: usize, max_bytes: usize) -> Result<Vec<u8>> {
    // Cap pre-allocation, zstd window size, and total output so a tiny
    // compressed payload cannot OOM the browser or Worker WASM heap.
    let mut out = Vec::with_capacity(capacity_hint.min(max_bytes).min(1 << 20));
    let decoder = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(data, MAX_ZSTD_WINDOW)
        .map_err(|e| format!("not zstd: {e}"))?;
    let limit = (max_bytes as u64).saturating_add(1);
    decoder
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|e| format!("not zstd: {e}"))?;
    if out.len() > max_bytes {
        return Err(format!("decompressed data exceeds {max_bytes}-byte limit"));
    }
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
    fingerprint: Id,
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
        let log_n = (file.n >= 2)
            .then(|| file.n.ilog2())
            .filter(|&l| 1u32.checked_shl(l) == Some(file.n));
        let params = log_n
            .and_then(|l| u8::try_from(l).ok())
            // Bound combined scrypt RAM (128 * N * r), PBKDF2 buffer (128 * r * p),
            // and CPU work (N * r * p) so an untrusted key file cannot OOM/DoS the
            // browser or Worker isolate.
            .filter(|&l| {
                if file.r == 0 || file.p == 0 {
                    return false;
                }
                let Some(n) = 1u64.checked_shl(u32::from(l)) else {
                    return false;
                };
                let Some(nr) = n.checked_mul(u64::from(file.r)) else {
                    return false;
                };
                let Some(ram) = nr.checked_mul(128) else {
                    return false;
                };
                let Some(work) = nr.checked_mul(u64::from(file.p)) else {
                    return false;
                };
                let Some(pbkdf) = u64::from(file.r)
                    .checked_mul(u64::from(file.p))
                    .and_then(|rp| rp.checked_mul(128))
                else {
                    return false;
                };
                ram <= MAX_SCRYPT_BYTES && pbkdf <= MAX_SCRYPT_PBKDF_BYTES && work <= MAX_SCRYPT_WORK
            })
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
        let mut hasher = Sha256::new();
        hasher.update(b"omacloud-key-fingerprint-v1:");
        hasher.update(key);
        let fingerprint: Id = hasher.finalize().into();
        Ok(Self {
            key: Key::new(&key),
            fingerprint,
            packs: Vec::new(),
            pack_ids: HashMap::new(),
            blobs: HashMap::new(),
        })
    }

    /// Domain-separated SHA-256 fingerprint (64 hex chars) of the opened
    /// repository's 64-byte master key. Identical whether opened with a
    /// password or master key JSON.
    #[must_use]
    pub fn key_fingerprint(&self) -> String {
        hex::encode(self.fingerprint)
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
            Some(2) => unzstd(&plain[1..], plain.len().saturating_mul(2), MAX_FILE_DECOMPRESSED),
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
            let expected = usize::try_from(uncompressed).map_err(|_| "blob exceeds size limit".to_string())?;
            if expected > MAX_BLOB_DECOMPRESSED {
                return Err(format!("blob exceeds {MAX_BLOB_DECOMPRESSED}-byte limit"));
            }
            plain = unzstd(&plain, expected, expected)?;
            if plain.len() != expected {
                return Err("decompressed blob length mismatch".into());
            }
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

    fn test_reader() -> Reader {
        let master = serde_json::json!({
            "encrypt": STANDARD.encode([1u8; 32]),
            "mac": {
                "k": STANDARD.encode([2u8; 16]),
                "r": STANDARD.encode([3u8; 16]),
            }
        });
        Reader::with_key(&serde_json::to_vec(&master).unwrap()).unwrap()
    }

    /// Build a minimal valid zstd frame consisting solely of RLE blocks of `byte`,
    /// expanding to `total_len` bytes from a handful of compressed bytes.
    fn rle_zstd_frame(byte: u8, total_len: usize, window_descriptor: u8) -> Vec<u8> {
        let mut out = vec![
            0x28,
            0xB5,
            0x2F,
            0xFD, // Zstd magic
            0x00, // Frame_Header_Descriptor: single_segment=0, no checksum, no dict
            window_descriptor,
        ];
        let mut remaining = total_len;
        let max_block = 128 * 1024;
        while remaining > 0 {
            let chunk = remaining.min(max_block);
            remaining -= chunk;
            let last = u32::from(remaining == 0);
            // Block_Header: Last_Block (1 bit) | Block_Type=1 (RLE, 2 bits) | Block_Size (21 bits)
            let hdr = last | (1 << 1) | ((chunk as u32) << 3);
            out.extend_from_slice(&hdr.to_le_bytes()[..3]);
            out.push(byte);
        }
        out
    }

    #[test]
    fn open_rejects_excessive_scrypt_parameters() {
        // Excessively large N alone (2^24)
        let bad_n = br#"{"N":16777216,"r":8,"p":1,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", bad_n).is_err());
        // Excessively large r alone
        let bad_r = br#"{"N":32768,"r":1000,"p":1,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", bad_r).is_err());
        // Combined RAM bombs that previously bypassed independent N<=2^22, r<=64, p<=16 caps:
        // N=2^21, r=8 -> 2 GiB
        let ram_2gib = br#"{"N":2097152,"r":8,"p":1,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", ram_2gib).is_err());
        // N=2^18, r=8 -> 256 MiB (> 128 MiB cap)
        let ram_256mib = br#"{"N":262144,"r":8,"p":1,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", ram_256mib).is_err());
        // N=2^18, r=16, p=16 -> 512 MiB + 16x CPU
        let ram_cpu = br#"{"N":262144,"r":16,"p":16,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", ram_cpu).is_err());
        // N=2^17, r=8, p=16 -> 128 MiB RAM but 16x CPU (> MAX_SCRYPT_WORK)
        let cpu_bomb = br#"{"N":131072,"r":8,"p":16,"salt":"AAAA","data":"AAAA"}"#;
        assert!(Reader::open("pw", cpu_bomb).is_err());
        // N=1 or non-power-of-2 or r=0 or p=0
        for bad in [
            br#"{"N":1,"r":8,"p":1,"salt":"AAAA","data":"AAAA"}"#.as_slice(),
            br#"{"N":30000,"r":8,"p":1,"salt":"AAAA","data":"AAAA"}"#,
            br#"{"N":1024,"r":0,"p":1,"salt":"AAAA","data":"AAAA"}"#,
            br#"{"N":1024,"r":8,"p":0,"salt":"AAAA","data":"AAAA"}"#,
        ] {
            assert!(Reader::open("pw", bad).is_err());
        }
    }

    #[test]
    fn unzstd_bounds_output_and_window_size() {
        // window_descriptor = 7 << 3 => 2^(10+7) = 128 KiB window (fits max 128 KiB blocks).
        const WIN_128K: u8 = 7 << 3;
        // Normal frame within limit succeeds.
        let small = rle_zstd_frame(b'a', 1024, WIN_128K);
        assert_eq!(unzstd(&small, 1024, 1024).unwrap().len(), 1024);

        // One byte over max_bytes is rejected immediately.
        let over_one = rle_zstd_frame(b'a', 1025, WIN_128K);
        let err = unzstd(&over_one, 1024, 1024).unwrap_err();
        assert!(err.contains("exceeds"), "unexpected error: {err}");

        // Tiny zstd bomb (few KiB -> > 64 MiB) rejected by Reader::file.
        let reader = test_reader();
        let bomb = rle_zstd_frame(b' ', MAX_FILE_DECOMPRESSED + 4096, WIN_128K);
        assert!(bomb.len() < 4096, "bomb should be tiny on wire: {}", bomb.len());
        let mut tagged = Vec::with_capacity(1 + bomb.len());
        tagged.push(2);
        tagged.extend_from_slice(&bomb);
        let sealed = reader.seal([4; 16], &tagged).unwrap();
        let err = reader.file(&sealed).unwrap_err();
        assert!(err.contains("exceeds"), "expected size cap error, got: {err}");

        // Malicious frame header requesting a 128 MiB window (exponent=17 -> 2^(10+17) = 128 MiB)
        // is rejected before decoding.
        let huge_window = rle_zstd_frame(b'a', 16, 17 << 3);
        assert!(unzstd(&huge_window, 16, 1024).is_err());
    }

    #[test]
    fn blob_enforces_uncompressed_length_and_cap() {
        const WIN_128K: u8 = 7 << 3;
        let mut reader = test_reader();
        let payload = vec![b'x'; 2048];
        let blob_id = hex::encode(Sha256::digest(&payload));

        // 1. Index declaring uncompressed_length > MAX_BLOB_DECOMPRESSED is rejected before unzstd.
        let huge_idx = serde_json::json!({
            "packs": [{
                "id": "p1",
                "blobs": [{
                    "id": blob_id,
                    "offset": 0,
                    "length": 100,
                    "uncompressed_length": (MAX_BLOB_DECOMPRESSED as u32) + 1
                }]
            }]
        });
        let sealed_idx = reader.seal([5; 16], &serde_json::to_vec(&huge_idx).unwrap()).unwrap();
        reader.add_index(&sealed_idx).unwrap();
        let compressed = rle_zstd_frame(b'x', 2048, WIN_128K);
        let sealed_blob = reader.seal([6; 16], &compressed).unwrap();
        let err = reader.blob(&blob_id, &sealed_blob).unwrap_err();
        assert!(err.contains("exceeds"), "expected cap error, got: {err}");

        // 2. Zstd payload expanding larger than declared uncompressed_length is rejected.
        let small_idx = serde_json::json!({
            "packs": [{
                "id": "p1",
                "blobs": [{
                    "id": blob_id,
                    "offset": 0,
                    "length": 100,
                    "uncompressed_length": 512
                }]
            }]
        });
        let sealed_idx2 = reader.seal([7; 16], &serde_json::to_vec(&small_idx).unwrap()).unwrap();
        reader.add_index(&sealed_idx2).unwrap();
        let err2 = reader.blob(&blob_id, &sealed_blob).unwrap_err();
        assert!(err2.contains("exceeds"), "expected exceeded error, got: {err2}");

        // 3. Zstd payload expanding smaller than declared uncompressed_length is rejected.
        let big_idx = serde_json::json!({
            "packs": [{
                "id": "p1",
                "blobs": [{
                    "id": blob_id,
                    "offset": 0,
                    "length": 100,
                    "uncompressed_length": 4096
                }]
            }]
        });
        let sealed_idx3 = reader.seal([8; 16], &serde_json::to_vec(&big_idx).unwrap()).unwrap();
        reader.add_index(&sealed_idx3).unwrap();
        let err3 = reader.blob(&blob_id, &sealed_blob).unwrap_err();
        assert!(err3.contains("mismatch"), "expected length mismatch error, got: {err3}");

        // 4. Exact uncompressed_length matches and succeeds.
        let ok_idx = serde_json::json!({
            "packs": [{
                "id": "p1",
                "blobs": [{
                    "id": blob_id,
                    "offset": 0,
                    "length": 100,
                    "uncompressed_length": 2048
                }]
            }]
        });
        let sealed_idx4 = reader.seal([9; 16], &serde_json::to_vec(&ok_idx).unwrap()).unwrap();
        reader.add_index(&sealed_idx4).unwrap();
        assert_eq!(reader.blob(&blob_id, &sealed_blob).unwrap(), payload);
    }

    #[test]
    fn key_fingerprint_is_deterministic_and_distinct() {
        let a = test_reader();
        let b = test_reader();
        assert_eq!(a.key_fingerprint().len(), 64);
        assert_eq!(a.key_fingerprint(), b.key_fingerprint());

        let other = serde_json::json!({
            "encrypt": STANDARD.encode([9u8; 32]),
            "mac": {
                "k": STANDARD.encode([2u8; 16]),
                "r": STANDARD.encode([3u8; 16]),
            }
        });
        let c = Reader::with_key(&serde_json::to_vec(&other).unwrap()).unwrap();
        assert_ne!(a.key_fingerprint(), c.key_fingerprint());
    }
}
