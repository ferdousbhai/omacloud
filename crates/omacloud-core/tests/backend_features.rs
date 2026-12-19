//! Native S3 and Dropbox storage backends construct cleanly from `RepoSpec` options.
use std::collections::BTreeMap;

use omacloud_core::storage::open_store;

#[test]
fn s3_store_constructs_and_supports_start_after() -> anyhow::Result<()> {
    let options: BTreeMap<String, String> = [
        ("bucket", "test-bucket"),
        ("region", "us-east-1"),
        ("access_key_id", "test"),
        ("secret_access_key", "test"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let store = open_store("s3", &options, None)?;
    assert_eq!(store.scheme(), "s3");
    assert!(store.supports_start_after());
    Ok(())
}

/// Dropbox must work as a public PKCE app (no `client_secret`) and expose
/// create-only writes (`add` + `strict_conflict`).
#[test]
fn dropbox_store_supports_secretless_pkce_config() -> anyhow::Result<()> {
    let options: BTreeMap<String, String> = [("root", "/test"), ("client_id", "app"), ("refresh_token", "token")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let store = open_store("dropbox", &options, None)?;
    assert_eq!(store.scheme(), "dropbox");
    assert!(!store.supports_start_after());
    Ok(())
}
