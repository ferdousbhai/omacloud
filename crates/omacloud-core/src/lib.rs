//! omacloud sync engine.
//!
//! Folders sync live through restic repositories: [`sync::Engine`] pushes
//! local changes as snapshots and pulls other devices' snapshots, and
//! [`head`] keeps the order of snapshots signed and verifiable, so the
//! coordinator can relay history but not rewrite it.

pub mod account;
pub mod agents;
pub(crate) mod base_cache;
pub mod bucket;
pub mod bucket_key;
pub mod chromium;
pub(crate) mod curl;
pub mod devices;
pub mod epoch;
pub mod gdrive;
pub mod git_bundles;
pub mod head;
pub mod http;
pub mod ignore;
pub mod inbox;
pub mod merged;
pub mod net;
pub(crate) mod nm_dbus;
pub mod repo;
pub mod secrets;
pub mod settings;
pub mod storage;
pub mod sync;
pub mod theme;
pub mod throttle;
pub mod wifi;

pub use bucket::{BucketCoordinator, Inbox, Links, coordinator_beside};
pub use devices::{Anchor, DeviceChain, DeviceError, JoinRequest, fingerprint};
pub use gdrive::{GdriveBackend, GdriveCoordinator};
pub use head::{Coordinator, DirCoordinator, Head, HeadError, HeadTracker};
pub use ignore::Ignores;

/// Default number of days earlier versions and deleted files stay restorable:
/// the least of what iCloud, Dropbox and Google Drive keep.
pub const VERSIONS_KEPT_DAYS: u32 = 30;

/// How long earlier versions and deleted files stay restorable by default.
pub const VERSIONS_KEPT: std::time::Duration = std::time::Duration::from_secs(VERSIONS_KEPT_DAYS as u64 * 24 * 3600);
pub use repo::RepoSpec;
pub use rustic_core::{jiff, repofile::MasterKey};
pub use sync::{
    Arrived, CHOICES, Deleted, Engine, Folders, KeyChange, Membership, NOISY_EVERY, NOISY_PUSHES, NoCloudFolder, Noisy,
    PACKAGES, ProgressCallback, Rotated, SECRETS, SettingsSetup, SettingsStatus, Setup, State, Stats, SyncIncomplete,
    SyncProgress, Version,
};
