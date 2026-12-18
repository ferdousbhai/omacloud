//! Disposable local stat-cache (`base-tree.bin`) keyed by `base.tree`.
//!
//! Stores `(rel_path, kind, size, mtime, mode, symlink_target)` plus per-directory
//! Merkle `tree_id`s beside `state.json` (mode `0600`) so idle rescans and local
//! change detection avoid opening the restic repository or decrypting tree blobs.
//! Rebuilt transparently from `base.tree` on miss, tree-ID mismatch, or corruption.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::OsStr,
    fs,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    rc::Rc,
};

use anyhow::Result;
use rustic_core::{
    TreeId,
    jiff::Timestamp,
    repofile::{Node, NodeType},
};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"OMATREE1";
const VERSION: u32 = 1;
const MAX_DEPTH: usize = 256;

const TAG_FILE: u8 = 0;
const TAG_DIR: u8 = 1;
const TAG_SYMLINK: u8 = 2;
const TAG_OTHER: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CachedKind {
    File,
    Dir {
        /// Merkle tree ID for O(1) subtree reuse across incremental updates.
        tree_id: Option<[u8; 32]>,
        children: BTreeMap<String, CachedNode>,
    },
    Symlink {
        target: PathBuf,
    },
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedNode {
    pub(crate) kind: CachedKind,
    pub(crate) size: u64,
    pub(crate) mtime: Option<Timestamp>,
    pub(crate) mode: Option<u32>,
}

impl CachedNode {
    #[must_use]
    pub(crate) fn is_dir(&self) -> bool {
        matches!(self.kind, CachedKind::Dir { .. })
    }

    #[must_use]
    pub(crate) fn is_file(&self) -> bool {
        matches!(self.kind, CachedKind::File)
    }

    #[must_use]
    pub(crate) fn children(&self) -> Option<&BTreeMap<String, CachedNode>> {
        match &self.kind {
            CachedKind::Dir { children, .. } => Some(children),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) fn symlink_target(&self) -> Option<&Path> {
        match &self.kind {
            CachedKind::Symlink { target } => Some(target.as_path()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseTreeCache {
    pub(crate) tree_id: String,
    pub(crate) root: BTreeMap<String, CachedNode>,
}

impl BaseTreeCache {
    #[must_use]
    pub(crate) fn empty() -> Self {
        Self {
            tree_id: String::new(),
            root: BTreeMap::new(),
        }
    }

    #[must_use]
    pub(crate) fn matches(&self, expected_tree_hex: &str) -> bool {
        self.tree_id == expected_tree_hex
    }

    /// Top-level account folders (non-dot directories in root), matching `account_folders_in`.
    #[must_use]
    pub(crate) fn account_folders(&self) -> BTreeSet<String> {
        self.root
            .iter()
            .filter(|(name, node)| node.is_dir() && !name.starts_with('.'))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Look up `path` relative to the root tree, mirroring `Trees::with_lookup`.
    #[must_use]
    pub(crate) fn lookup(&self, path: &Path) -> Option<&CachedNode> {
        let mut comps = path.components();
        let first = comps.next()?;
        let mut dir = &self.root;
        let mut current = first;
        loop {
            let name = current.as_os_str();
            let node = match name.to_str() {
                Some(s) => dir.get(s),
                None => dir.get(&*name.to_string_lossy()),
            }?;
            match comps.next() {
                None => return Some(node),
                Some(next) => {
                    dir = node.children()?;
                    current = next;
                }
            }
        }
    }

    /// Build or incrementally update the cache to match `new_tree_id` (`new_tree_hex`),
    /// reusing unchanged subtrees in O(1) by comparing directory Merkle tree IDs.
    pub(crate) fn update_from<F>(
        old: Option<Self>,
        new_tree_id: Option<TreeId>,
        new_tree_hex: String,
        read_nodes: &F,
    ) -> Result<Self>
    where
        F: Fn(Option<TreeId>) -> Result<Rc<HashMap<String, Node>>>,
    {
        if new_tree_id.is_none() {
            return Ok(Self::empty());
        }
        if let Some(prev) = old.as_ref()
            && prev.tree_id == new_tree_hex
        {
            return Ok(old.expect("checked Some"));
        }
        let old_root = old.map(|c| c.root);
        let root = update_dir(old_root, new_tree_id, read_nodes)?;
        Ok(Self {
            tree_id: new_tree_hex,
            root,
        })
    }

    #[must_use]
    pub(crate) fn load_file(path: &Path, expected_tree_hex: &str) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        let cache = Self::decode(&bytes)?;
        cache.matches(expected_tree_hex).then_some(cache)
    }

    pub(crate) fn save_file(&self, path: &Path) -> Result<()> {
        crate::head::write_private(path, &self.encode())
    }

    #[must_use]
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(1024);
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&VERSION.to_le_bytes());
        write_str(&mut buf, &self.tree_id);
        encode_map(&mut buf, &self.root);
        let digest = Sha256::digest(&buf);
        buf.extend_from_slice(&digest);
        buf
    }

    #[must_use]
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < MAGIC.len() + 4 + 32 {
            return None;
        }
        let (payload, checksum) = bytes.split_at(bytes.len() - 32);
        if Sha256::digest(payload).as_slice() != checksum {
            return None;
        }
        let mut cur = Cursor::new(payload);
        if cur.read_exact(MAGIC.len())? != MAGIC {
            return None;
        }
        if cur.read_u32()? != VERSION {
            return None;
        }
        let tree_id = cur.read_string()?;
        let root = decode_map(&mut cur, 0)?;
        if cur.remaining() != 0 {
            return None;
        }
        Some(Self { tree_id, root })
    }
}

fn tree_id_bytes(id: Option<TreeId>) -> Option<[u8; 32]> {
    let id = id?;
    let mut out = [0u8; 32];
    hex::decode_to_slice(id.to_hex().as_str(), &mut out).ok()?;
    Some(out)
}

fn update_dir<F>(
    mut old_dir: Option<BTreeMap<String, CachedNode>>,
    new_id: Option<TreeId>,
    read_nodes: &F,
) -> Result<BTreeMap<String, CachedNode>>
where
    F: Fn(Option<TreeId>) -> Result<Rc<HashMap<String, Node>>>,
{
    let nodes = read_nodes(new_id)?;
    let mut out = BTreeMap::new();
    for (name, node) in nodes.iter() {
        let old_entry = old_dir.as_mut().and_then(|d| d.remove(name));
        let kind = if node.is_dir() {
            let sub_bytes = tree_id_bytes(node.subtree);
            let children = match old_entry {
                Some(CachedNode {
                    kind: CachedKind::Dir { tree_id, children },
                    ..
                }) if tree_id == sub_bytes => children,
                Some(CachedNode {
                    kind: CachedKind::Dir { children, .. },
                    ..
                }) => update_dir(Some(children), node.subtree, read_nodes)?,
                _ => update_dir(None, node.subtree, read_nodes)?,
            };
            CachedKind::Dir {
                tree_id: sub_bytes,
                children,
            }
        } else if node.is_file() {
            CachedKind::File
        } else if matches!(node.node_type, NodeType::Symlink { .. }) {
            CachedKind::Symlink {
                target: node.node_type.to_link().to_path_buf(),
            }
        } else {
            CachedKind::Other
        };
        _ = out.insert(
            name.clone(),
            CachedNode {
                kind,
                size: node.meta.size,
                mtime: node.meta.mtime,
                mode: node.meta.mode,
            },
        );
    }
    Ok(out)
}

fn write_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    write_u32(buf, u32::try_from(bytes.len()).expect("entry fits in u32"));
    buf.extend_from_slice(bytes);
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    write_bytes(buf, s.as_bytes());
}

fn write_mtime(buf: &mut Vec<u8>, mtime: Option<Timestamp>) {
    match mtime {
        Some(ts) => {
            buf.push(1);
            buf.extend_from_slice(&ts.as_second().to_le_bytes());
            buf.extend_from_slice(&ts.subsec_nanosecond().to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn write_mode(buf: &mut Vec<u8>, mode: Option<u32>) {
    match mode {
        Some(m) => {
            buf.push(1);
            write_u32(buf, m);
        }
        None => buf.push(0),
    }
}

fn encode_map(buf: &mut Vec<u8>, map: &BTreeMap<String, CachedNode>) {
    write_u32(buf, u32::try_from(map.len()).expect("map len fits in u32"));
    for (name, node) in map {
        write_str(buf, name);
        match &node.kind {
            CachedKind::File => {
                buf.push(TAG_FILE);
                write_u64(buf, node.size);
                write_mtime(buf, node.mtime);
                write_mode(buf, node.mode);
            }
            CachedKind::Dir { tree_id, children } => {
                buf.push(TAG_DIR);
                match tree_id {
                    Some(id) => {
                        buf.push(1);
                        buf.extend_from_slice(id);
                    }
                    None => buf.push(0),
                }
                write_mtime(buf, node.mtime);
                write_mode(buf, node.mode);
                encode_map(buf, children);
            }
            CachedKind::Symlink { target } => {
                buf.push(TAG_SYMLINK);
                write_bytes(buf, target.as_os_str().as_bytes());
                write_mtime(buf, node.mtime);
                write_mode(buf, node.mode);
            }
            CachedKind::Other => {
                buf.push(TAG_OTHER);
                write_mtime(buf, node.mtime);
                write_mode(buf, node.mode);
            }
        }
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_exact(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Some(slice)
    }

    fn read_u8(&mut self) -> Option<u8> {
        Some(self.read_exact(1)?[0])
    }

    fn read_u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.read_exact(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    }

    fn read_i32(&mut self) -> Option<i32> {
        let b: [u8; 4] = self.read_exact(4)?.try_into().ok()?;
        Some(i32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Option<u64> {
        let b: [u8; 8] = self.read_exact(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(b))
    }

    fn read_i64(&mut self) -> Option<i64> {
        let b: [u8; 8] = self.read_exact(8)?.try_into().ok()?;
        Some(i64::from_le_bytes(b))
    }

    fn read_bytes(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.read_u32()?).ok()?;
        self.read_exact(len)
    }

    fn read_string(&mut self) -> Option<String> {
        std::str::from_utf8(self.read_bytes()?).ok().map(str::to_string)
    }

    fn read_mtime(&mut self) -> Option<Option<Timestamp>> {
        match self.read_u8()? {
            0 => Some(None),
            1 => {
                let secs = self.read_i64()?;
                let nanos = self.read_i32()?;
                Some(Some(Timestamp::new(secs, nanos).ok()?))
            }
            _ => None,
        }
    }

    fn read_mode(&mut self) -> Option<Option<u32>> {
        match self.read_u8()? {
            0 => Some(None),
            1 => Some(Some(self.read_u32()?)),
            _ => None,
        }
    }
}

fn decode_map(cur: &mut Cursor<'_>, depth: usize) -> Option<BTreeMap<String, CachedNode>> {
    if depth > MAX_DEPTH {
        return None;
    }
    let count = usize::try_from(cur.read_u32()?).ok()?;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        let name = cur.read_string()?;
        let tag = cur.read_u8()?;
        let node = match tag {
            TAG_FILE => {
                let size = cur.read_u64()?;
                let mtime = cur.read_mtime()?;
                let mode = cur.read_mode()?;
                CachedNode {
                    kind: CachedKind::File,
                    size,
                    mtime,
                    mode,
                }
            }
            TAG_DIR => {
                let tree_id = match cur.read_u8()? {
                    0 => None,
                    1 => Some(cur.read_exact(32)?.try_into().ok()?),
                    _ => return None,
                };
                let mtime = cur.read_mtime()?;
                let mode = cur.read_mode()?;
                let children = decode_map(cur, depth + 1)?;
                CachedNode {
                    kind: CachedKind::Dir { tree_id, children },
                    size: 0,
                    mtime,
                    mode,
                }
            }
            TAG_SYMLINK => {
                let raw = cur.read_bytes()?;
                let target = PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
                let mtime = cur.read_mtime()?;
                let mode = cur.read_mode()?;
                CachedNode {
                    kind: CachedKind::Symlink { target },
                    size: 0,
                    mtime,
                    mode,
                }
            }
            TAG_OTHER => {
                let mtime = cur.read_mtime()?;
                let mode = cur.read_mode()?;
                CachedNode {
                    kind: CachedKind::Other,
                    size: 0,
                    mtime,
                    mode,
                }
            }
            _ => return None,
        };
        _ = map.insert(name, node);
    }
    Some(map)
}

/// Walk `children` recursively, appending every non-excluded leaf and empty directory
/// to `out` (mirroring `walk_tree_nodes`). Returns `true` if this directory is empty.
pub(crate) fn walk_cached_dir(
    children: &BTreeMap<String, CachedNode>,
    prefix: &Path,
    skip: &impl Fn(&Path, bool) -> bool,
    out: &mut BTreeSet<PathBuf>,
) -> bool {
    let mut empty = true;
    for (name, node) in children {
        let path = prefix.join(OsStr::new(name));
        let is_dir = node.is_dir();
        if skip(&path, is_dir) {
            continue;
        }
        empty = false;
        if let Some(sub) = node.children() {
            if walk_cached_dir(sub, &path, skip, out) {
                _ = out.insert(path);
            }
        } else {
            _ = out.insert(path);
        }
    }
    empty
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn sample_cache() -> BaseTreeCache {
        let mut docs = BTreeMap::new();
        _ = docs.insert(
            "notes.md".into(),
            CachedNode {
                kind: CachedKind::File,
                size: 42,
                mtime: Timestamp::new(1_700_000_000, 123_456_789).ok(),
                mode: Some(0o644),
            },
        );
        _ = docs.insert(
            "link".into(),
            CachedNode {
                kind: CachedKind::Symlink {
                    target: PathBuf::from("../target.txt"),
                },
                size: 0,
                mtime: Timestamp::new(1_700_000_001, 0).ok(),
                mode: Some(0o777),
            },
        );
        _ = docs.insert(
            "empty".into(),
            CachedNode {
                kind: CachedKind::Dir {
                    tree_id: None,
                    children: BTreeMap::new(),
                },
                size: 0,
                mtime: None,
                mode: Some(0o755),
            },
        );
        let mut root = BTreeMap::new();
        _ = root.insert(
            "Documents".into(),
            CachedNode {
                kind: CachedKind::Dir {
                    tree_id: Some([0xab; 32]),
                    children: docs,
                },
                size: 0,
                mtime: None,
                mode: Some(0o755),
            },
        );
        _ = root.insert(
            ".omacloud".into(),
            CachedNode {
                kind: CachedKind::Dir {
                    tree_id: Some([0xcd; 32]),
                    children: BTreeMap::new(),
                },
                size: 0,
                mtime: None,
                mode: None,
            },
        );
        BaseTreeCache {
            tree_id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            root,
        }
    }

    #[test]
    fn roundtrip_and_file_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base-tree.bin");
        let cache = sample_cache();
        cache.save_file(&path).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = BaseTreeCache::load_file(&path, &cache.tree_id).expect("cache hit");
        assert_eq!(loaded, cache);
        assert_eq!(loaded.account_folders(), BTreeSet::from(["Documents".to_string()]));
        assert_eq!(
            loaded
                .lookup(Path::new("Documents/link"))
                .and_then(CachedNode::symlink_target),
            Some(Path::new("../target.txt"))
        );

        // Tree-ID mismatch returns None (triggers rebuild).
        assert!(BaseTreeCache::load_file(&path, "deadbeef").is_none());
    }

    #[test]
    fn corruption_and_truncation_return_none() {
        let cache = sample_cache();
        let mut bytes = cache.encode();
        assert!(BaseTreeCache::decode(&bytes).is_some());

        // Flip a byte in the payload -> SHA-256 mismatch.
        bytes[12] ^= 0xff;
        assert!(BaseTreeCache::decode(&bytes).is_none());

        // Truncated file -> None.
        let truncated = &cache.encode()[..20];
        assert!(BaseTreeCache::decode(truncated).is_none());
    }
}
