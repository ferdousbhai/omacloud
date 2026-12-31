//! Failures as the output contract's error codes and kinds. A command
//! raises a [`CliError`] for what it knows (not set up, not found, a refused
//! code); it travels in the `anyhow::Error` and [`classify`] finds it. The
//! rest is recognised by type: the sync engine's membership errors, the
//! storage refusing the key or being out of reach, a network failure. Anything
//! else is `error`. Every failure exits 1; the `kind` says its class (the
//! exit code each class had before Omacloud took Omarchy's 0 and 1).
//!
//! | code | kind | exit before |
//! |---|---|---|
//! | `error` (anything unrecognised), `verification_failed`, `pending`, `command_failed`, `cancelled` | `error` | 1 |
//! | `usage`, `confirmation_required`, `terminal_required`, `ambiguous`, `already_set_up`, `exists`, `unsupported`, `same_key`, `whole_folder` | `usage` | 2 |
//! | `not_set_up`, `storage_gone`, `dropbox_not_allowed`, `dropbox_code_rejected`, `gdrive_not_allowed`, `gdrive_code_rejected`, `gdrive_not_configured`, `not_approved`, `removed`, `recovery_code_rejected`, `join_code_rejected`, `no_account`, `key_refused`, `settings_off`, `no_hard_links`, `folder_not_writable`, `not_subscribed` | `setup` | 3 |
//! | `not_found` | `not_found` | 4 |
//! | `unavailable` | `unavailable` | 5 |

use omacloud_core::{
    DeviceError, HeadError, Membership, NoCloudFolder, SyncIncomplete,
    bucket::{NoCreateOnly, key_refused as storage_refused_key, unreachable},
    epoch::EpochError,
};

pub use crate::output::CliError;
use crate::output::Kind;

/// A computer set up on storage Omacloud dropped.
pub fn storage_gone(kind: &str) -> CliError {
    CliError::new(
        "storage_gone",
        Kind::Setup,
        format!("this computer was set up on {kind}, which Omacloud no longer uses"),
    )
    .hint(
        "Try: omacloud init --provider <omacloud|gdrive|dropbox|r2|hetzner|s3|folder>  \
         (the old config is kept aside and local files stay untouched)",
    )
}

/// A computer set up to sync one folder whole, as the first versions did.
pub fn whole_folder() -> CliError {
    CliError::new(
        "whole_folder",
        Kind::Usage,
        "this computer syncs one folder whole, which Omacloud no longer does",
    )
    .hint(
        "Try: omacloud init --folders Desktop,Documents,Pictures  \
         (the old config is kept aside and local files stay untouched)",
    )
}

/// The storage refusing a key this command was just given.
pub fn key_refused(message: impl Into<String>) -> CliError {
    setup("key_refused", message).hint(
        "Check the key id/secret and bucket permissions, or re-allow Dropbox/Google Drive. \
         Try: omacloud bucket set-key --here-only",
    )
}

pub fn usage(message: impl Into<String>) -> CliError {
    CliError::new("usage", Kind::Usage, message)
}

pub fn unsupported(message: impl Into<String>) -> CliError {
    CliError::new("unsupported", Kind::Usage, message)
}

pub fn not_found(message: impl Into<String>) -> CliError {
    CliError::new("not_found", Kind::NotFound, message)
}

pub fn setup(code: &str, message: impl Into<String>) -> CliError {
    CliError::new(code, Kind::Setup, message)
}

pub fn unavailable(message: impl Into<String>) -> CliError {
    CliError::new("unavailable", Kind::Unavailable, message)
}

pub fn not_set_up() -> CliError {
    setup("not_set_up", "this computer isn't set up with Omacloud")
        .hint("Try: omacloud init --help  (run `omacloud init` in a terminal, or open the Omacloud app)")
}

pub fn recovery_code_rejected(message: impl Into<String>) -> CliError {
    setup("recovery_code_rejected", message)
        .hint("Check the 28-character recovery code in OMACLOUD_RECOVERY_CODE. Try: omacloud init --help")
}

pub fn settings_off(what: &str) -> CliError {
    setup(
        "settings_off",
        format!("{what} travel with settings sync, which is off here"),
    )
    .hint("Try: omacloud choose settings sync")
}

/// A command that prints a secret, asked to print it anywhere but a
/// person's terminal.
pub fn terminal_required(what: &str) -> CliError {
    CliError::new(
        "terminal_required",
        Kind::Usage,
        format!("this prints {what}, so it only prints to a terminal, never as JSON or into a pipe"),
    )
    .hint(
        "Ask the owner to run this directly in their own terminal (stdin and stdout TTY, without --json, --quiet, \
         --ids-only or --count) and keep what it shows private",
    )
}

/// A destructive command without `--yes`, where nobody can be asked.
#[allow(dead_code)]
pub fn confirmation_required(what: &str) -> CliError {
    CliError::new(
        "confirmation_required",
        Kind::Usage,
        format!("{what} requires confirmation; nothing was changed"),
    )
    .hint("Confirm with the owner first, then re-run with --yes")
}

/// A destructive command without `--yes`, carrying the exact runnable retry command.
pub fn confirmation_required_with(what: &str, retry_cmd: &str) -> CliError {
    CliError::new(
        "confirmation_required",
        Kind::Usage,
        format!("{what} requires confirmation; nothing was changed"),
    )
    .hint(format!("Confirm with the owner first, then Try: {retry_cmd}"))
}

/// The contract's error for `e`: a [`CliError`] it carries, else what its
/// type says, else `error`.
pub fn classify(e: &anyhow::Error) -> CliError {
    if let Some(known) = e.chain().find_map(|c| c.downcast_ref::<CliError>()) {
        return known.clone();
    }
    let message = format!("{e:#}");
    match e.downcast_ref::<Membership>() {
        Some(Membership::NotApproved) => {
            return setup("not_approved", message).hint(
                "On an approved computer, compare fingerprints with `omacloud devices list`, then \
                 Try: omacloud devices approve <fingerprint>",
            );
        }
        Some(Membership::Revoked) => {
            return setup("removed", message).hint(
                "Local files stay untouched. To re-join, confirm with owner then \
                 Try: omacloud devices sign-out --yes && omacloud init --help",
            );
        }
        None => {}
    }
    if is_waiting(e) {
        return CliError::new("pending", Kind::Error, message)
            .hint("Key rotation or grant is in progress; wait a minute then Try: omacloud sync");
    }
    if e.downcast_ref::<SyncIncomplete>().is_some() {
        return CliError::new("pending", Kind::Error, message).hint("Try: omacloud sync");
    }
    if is_rollback(e) {
        return CliError::new("verification_failed", Kind::Error, message).hint(
            "Storage records are older than this computer saw (rollback or old restore); \
             check the account from another computer. Try: omacloud status",
        );
    }
    if is_unverified(e) {
        return CliError::new("verification_failed", Kind::Error, message).hint(
            "Storage served an unverified history; check the account from another computer. Try: omacloud status",
        );
    }
    if e.downcast_ref::<NoCloudFolder>().is_some() {
        return not_found(message).hint("Try: omacloud choose  (or `omacloud status`)");
    }
    if e.downcast_ref::<NoCreateOnly>().is_some() {
        return unsupported(message).hint(
            "Use another bucket/provider, or pass --coordination-bucket on Hetzner object-lock buckets. \
             Try: omacloud init --help",
        );
    }
    if storage_refused_key(e) {
        return key_refused(format!("the storage refused this computer's key: {message}")).hint(
            "If the account rotated its storage key, get the new key and \
             Try: omacloud bucket set-key --access-key-id <id> --here-only  \
             (or `omacloud bucket set-key --here-only` for Dropbox/Google Drive)",
        );
    }
    if unreachable(e) || e.chain().any(network_failure) {
        return unavailable(message).hint("Check network/drive mount or inspect cached state. Try: omacloud status");
    }
    CliError::new("error", Kind::Error, message)
        .hint("Try: omacloud status  (or inspect `journalctl --user -u omacloud -n 50`)")
}

/// A key rotation in progress, or a grant not written yet: worth waiting for.
pub fn is_waiting(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<EpochError>(),
        Some(EpochError::Pending { .. } | EpochError::NoKey { .. })
    )
}

/// Records older than what this computer saw: the bucket was restored from
/// an old copy, or someone with its key rolled it back.
fn is_rollback(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<HeadError>(), Some(HeadError::Rollback { .. }))
        || matches!(e.downcast_ref::<DeviceError>(), Some(DeviceError::Rollback { .. }))
        || matches!(e.downcast_ref::<EpochError>(), Some(EpochError::Rollback { .. }))
}

/// A history this computer refuses: heads, devices or keys that don't verify.
pub fn is_unverified(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HeadError>().is_some()
        || e.downcast_ref::<DeviceError>().is_some()
        || e.downcast_ref::<EpochError>().is_some()
}

/// A connection that couldn't be made or was lost: as the system says it, or
/// as the HTTP client does when it gave up first (its connect timeout).
fn network_failure(e: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::ErrorKind as K;
    if e.downcast_ref::<omacloud_core::http::HttpError>()
        .is_some_and(omacloud_core::http::HttpError::is_network)
    {
        return true;
    }
    e.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            K::ConnectionRefused
                | K::ConnectionReset
                | K::ConnectionAborted
                | K::NotConnected
                | K::TimedOut
                | K::HostUnreachable
                | K::NetworkUnreachable
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_failures_keep_their_code_and_kind() {
        let e: anyhow::Error = not_found("no device abc").into();
        let e = e.context("approving");
        let c = classify(&e);
        assert_eq!(
            (c.code.as_str(), c.kind, c.message.as_str()),
            ("not_found", Kind::NotFound, "no device abc")
        );
    }

    #[test]
    fn membership_and_network_by_type() {
        let c = classify(&anyhow::Error::new(Membership::NotApproved));
        assert_eq!((c.code.as_str(), c.kind), ("not_approved", Kind::Setup));
        let c = classify(&anyhow::Error::new(Membership::Revoked));
        assert_eq!((c.code.as_str(), c.kind), ("removed", Kind::Setup));
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        let c = classify(&anyhow::Error::new(io).context("reaching the storage"));
        assert_eq!((c.code.as_str(), c.kind), ("unavailable", Kind::Unavailable));
        assert!(c.hint.is_some());
        let c = classify(&anyhow::Error::new(SyncIncomplete {
            stats: omacloud_core::Stats {
                retries: 8,
                ..omacloud_core::Stats::default()
            },
        }));
        assert_eq!((c.code.as_str(), c.kind), ("pending", Kind::Error));
        assert!(c.hint.is_some());
        let c = classify(&anyhow::anyhow!("something else"));
        assert_eq!(
            (c.code.as_str(), c.kind, c.message.as_str()),
            ("error", Kind::Error, "something else")
        );
    }
}
