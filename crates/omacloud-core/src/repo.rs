//! Opening restic repositories through rustic_core.

use std::collections::BTreeMap;

use std::sync::Arc;

use anyhow::{Context, Result};
use rustic_backend::BackendOptions;
use rustic_core::{
    ALL_FILE_TYPES, ConfigOptions, Credentials, FileType, Id, IndexedFullStatus, IndexedIdsStatus, KeyOptions,
    Repository, RepositoryBackends, RepositoryOptions,
    repofile::{ConfigFile, MasterKey, SnapshotFile, SnapshotId},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) type Repo = Repository<IndexedFullStatus>;

/// The largest pack a new repository aims for, in MiB.
const PACK_SIZE_LIMIT_MIB: u64 = 64;

/// Where a repository lives: an opendal URL such as `opendal:s3` with its
/// options (endpoint, bucket, keys), or a local path.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RepoSpec {
    pub repository: String,
    #[serde(default)]
    pub options: BTreeMap<String, String>,
}

/// Backend options that are this device's own business (transfer limits),
/// not the repository's.
const LOCAL_OPTIONS: &[&str] = &["bandwidth", "connections"];

impl RepoSpec {
    /// At a provider (S3, Dropbox or Google Drive), as opposed to a local path.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.repository.starts_with("opendal:") || self.is_gdrive()
    }

    /// In someone's Dropbox.
    #[must_use]
    pub fn is_dropbox(&self) -> bool {
        self.repository == "opendal:dropbox"
    }

    /// In someone's Google Drive.
    #[must_use]
    pub fn is_gdrive(&self) -> bool {
        self.repository == "gdrive"
    }

    /// Whether a web link opens this storage in a browser, and the browser
    /// can upload there: it needs an address a browser reads without the key,
    /// and an inbox a computer takes in. A bucket or Dropbox; a web code also
    /// opens Google Drive, to read.
    #[must_use]
    pub fn supports_web_link(&self) -> bool {
        self.repository.starts_with("opendal:")
    }

    /// The path of `name` directly under this location's root in its bucket.
    pub(crate) fn under_root(&self, name: &str) -> String {
        let root = self.options.get("root").map_or("", |r| r.trim_end_matches('/'));
        format!("{root}/{name}")
    }

    /// Use another key for this location.
    pub fn set_key(&mut self, key: &crate::bucket_key::Credentials) {
        use crate::bucket_key::Credentials;
        match key {
            Credentials::S3 {
                access_key_id,
                secret_access_key,
            } => {
                _ = self.options.insert("access_key_id".into(), access_key_id.clone());
                _ = self
                    .options
                    .insert("secret_access_key".into(), secret_access_key.clone());
            }
            Credentials::OAuth { refresh_token } => {
                _ = self.options.insert("refresh_token".into(), refresh_token.clone());
            }
        }
    }

    fn backends(&self) -> Result<RepositoryBackends> {
        let backends = self.raw_backends()?;
        // `bandwidth`: this device's cap, whatever the backend
        match self.options.get("bandwidth") {
            Some(rate) => {
                let rate = crate::throttle::parse_rate(rate)?;
                let throttled = crate::throttle::Throttled::new(backends.repository(), rate);
                Ok(RepositoryBackends::new(Arc::new(throttled), backends.repo_hot()))
            }
            None => Ok(backends),
        }
    }

    fn raw_backends(&self) -> Result<RepositoryBackends> {
        let mut options = self.options.clone();
        _ = options.remove("bandwidth");
        if self.is_gdrive() {
            let backend = crate::gdrive::GdriveBackend::new(&options)?;
            return Ok(RepositoryBackends::new(Arc::new(backend), None));
        }
        if self.is_dropbox() {
            // Dropbox is slow per request (a pull reads each file with at
            // least one), and limits writes more than reads: enough at once
            // that a pull of many small files doesn't crawl, few enough that
            // pack uploads mostly don't need retrying
            _ = options.entry("connections".into()).or_insert("16".into());
        }
        if !self.is_remote() {
            options.retain(|k, _| !LOCAL_OPTIONS.contains(&k.as_str()));
        }
        rustic_backend::opendal::use_http_transport(crate::net::transport());
        Ok(BackendOptions::default()
            .repository(&self.repository)
            .options(options)
            .to_backends()?)
    }

    pub fn init(&self, password: &str) -> Result<MasterKey> {
        let repo = Repository::new(&RepositoryOptions::default(), &self.backends()?)?.init(
            &Credentials::password(password),
            &KeyOptions::default(),
            &ConfigOptions::default()
                .set_pack_padding(true)
                // packs otherwise grow with the repository, without limit,
                // and a retry resends a whole pack; Dropbox also caps an upload
                // at 150 MB
                .set_datapack_size_limit(bytesize::ByteSize::mib(PACK_SIZE_LIMIT_MIB))
                .set_treepack_size_limit(bytesize::ByteSize::mib(PACK_SIZE_LIMIT_MIB)),
        )?;
        Ok(repo.key())
    }

    /// Where epoch `n` of this repository lives: a local path gets a `.e<n>`
    /// suffix; a bucket's gets its own root in the bucket.
    #[must_use]
    pub fn for_epoch(&self, n: u64) -> Self {
        if n == 0 {
            return self.clone();
        }
        let mut spec = self.clone();
        if spec.is_remote() {
            _ = spec
                .options
                .insert("root".into(), self.under_root(&format!("omacloud-e{n}")));
        } else {
            spec.repository = format!("{}.e{n}", self.repository);
        }
        spec
    }

    /// Delete every file of the repository it can, then (for a local path)
    /// the directory itself. Returns how many files remain: a bucket with
    /// delete protection (object lock, R2 bucket locks) refuses to delete
    /// files still under retention, and those wait for a later try; the
    /// first refusal ends this one.
    ///
    /// # Errors
    ///
    /// If listing fails.
    pub fn destroy(&self) -> Result<usize> {
        // a protected object stays protected: retrying a refused delete only
        // waits (OpenDAL takes R2's 409 for a temporary error and backs off)
        let mut spec = self.clone();
        if spec.is_remote() {
            _ = spec.options.insert("retry".into(), "off".into());
        }
        let be = spec.backends()?.repository();
        let mut left = 0;
        for tpe in ALL_FILE_TYPES {
            for id in be.list(tpe)? {
                if left > 0 {
                    left += 1;
                } else if let Err(e) = be.remove(tpe, &id, false) {
                    log::debug!("keeping {tpe:?} {id}: {e}");
                    left = 1;
                }
            }
        }
        // the config file has no content id, so listing doesn't return it;
        // it goes last, so a partly deleted repository still says what it is
        if left == 0 {
            if let Err(e) = be.remove(FileType::Config, &Id::default(), false) {
                log::debug!("keeping config: {e}");
                return Ok(1);
            }
            let local = self.repository.strip_prefix("local:").unwrap_or(&self.repository);
            if !local.contains(':') && std::path::Path::new(local).is_dir() {
                std::fs::remove_dir_all(local)?;
            }
        }
        Ok(left)
    }

    /// Copy every file of this repository, as stored, to `dest`, so it
    /// opens there with the same password. Returns the number of files copied.
    ///
    /// # Errors
    ///
    /// If `dest` already holds a repository, or reading or writing fails.
    pub fn copy_files_to(&self, dest: &Self) -> Result<usize> {
        let (from, to) = (self.backends()?.repository(), dest.backends()?.repository());
        anyhow::ensure!(
            to.list(FileType::Config)?.is_empty(),
            "{} already holds a repository",
            dest.repository
        );
        to.create()?;
        let mut n = 0;
        // config last: until it exists, the copy isn't a repository yet
        for tpe in [
            FileType::Key,
            FileType::Pack,
            FileType::Index,
            FileType::Snapshot,
            FileType::Config,
        ] {
            let ids = from.list(tpe)?;
            if ids.len() <= 1 {
                for id in ids {
                    let bytes = from.read_full(tpe, &id)?;
                    to.write_bytes(tpe, &id, false, bytes.into())?;
                    n += 1;
                }
            } else {
                let workers = ids.len().min(8);
                let chunk = ids.len().div_ceil(workers);
                std::thread::scope(|scope| -> Result<()> {
                    let handles: Vec<_> = ids
                        .chunks(chunk)
                        .map(|part| {
                            let (from, to) = (&from, &to);
                            scope.spawn(move || -> Result<()> {
                                for id in part {
                                    let bytes = from.read_full(tpe, id)?;
                                    to.write_bytes(tpe, id, false, bytes.into())?;
                                }
                                Ok(())
                            })
                        })
                        .collect();
                    for h in handles {
                        h.join().expect("copy worker")?;
                    }
                    Ok(())
                })?;
                n += ids.len();
            }
        }
        Ok(n)
    }

    pub(crate) fn open_ids(&self, key: &MasterKey) -> Result<Repository<IndexedIdsStatus>> {
        Ok(Repository::new(&RepositoryOptions::default(), &self.backends()?)?
            .open(&Credentials::Masterkey(key.clone()))?
            .to_indexed_ids()?)
    }

    /// Open with the master key (no key derivation) and load the full index.
    pub(crate) fn open(&self, key: &MasterKey) -> Result<Repo> {
        self.open_known(key, None)
    }

    /// [`RepoSpec::open`], with the config as read before if given: without
    /// listing and reading the config file again.
    pub(crate) fn open_known(&self, key: &MasterKey, config: Option<ConfigFile>) -> Result<Repo> {
        let repo = Repository::new(&RepositoryOptions::default(), &self.backends()?)?;
        Ok(match config {
            Some(config) => repo.open_with_config(key, config)?,
            None => repo.open(&Credentials::Masterkey(key.clone()))?,
        }
        .to_indexed()?)
    }

    /// What a config read here with `key` is kept under: it holds for the
    /// same location, credentials and key alone. Storage emptied and given
    /// back comes with other credentials, so its missing config is noticed.
    pub(crate) fn mark(&self, key: &MasterKey) -> Result<String> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(self, key))?)))
    }
}

/// Copy snapshots (full hex ids) from `src` into `dest`, re-encrypting with
/// `dest`'s key; snapshots already there are not copied again. Returns each
/// source id with its id in `dest`.
pub(crate) fn copy_snapshots(
    src: &Repo,
    dest: &RepoSpec,
    dest_key: &MasterKey,
    ids: &[String],
) -> Result<BTreeMap<String, String>> {
    // a copy is the same snapshot under a new id: match on what it records
    let ident = |s: &SnapshotFile| (hex(&s.tree), s.time.timestamp(), s.hostname.clone());
    let wanted = src.get_snapshots(ids)?;
    let dest_repo = dest.open_ids(dest_key)?;
    let present: BTreeMap<_, _> = dest_repo
        .get_all_snapshots()?
        .into_iter()
        .map(|s| (ident(&s), snapshot_hex(&s.id)))
        .collect();
    let missing: Vec<_> = wanted.iter().filter(|s| !present.contains_key(&ident(s))).collect();
    let now = if missing.is_empty() {
        present
    } else {
        src.copy(&dest_repo, missing)?;
        dest_repo
            .get_all_snapshots()?
            .into_iter()
            .map(|s| (ident(&s), snapshot_hex(&s.id)))
            .collect()
    };
    wanted
        .iter()
        .map(|s| {
            let to = now
                .get(&ident(s))
                .with_context(|| format!("snapshot {} missing after copy", snapshot_hex(&s.id)))?;
            Ok((snapshot_hex(&s.id), to.clone()))
        })
        .collect()
}

/// Full length hex of an id; rustic's `Display` may abbreviate.
pub(crate) fn hex(id: &Id) -> String {
    id.to_hex().as_str().to_string()
}

pub(crate) fn snapshot_hex(id: &SnapshotId) -> String {
    hex(id)
}
