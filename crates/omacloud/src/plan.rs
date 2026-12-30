//! What omacloud.computer does for an account (`server/src/paid.ts`), from a
//! computer's side. The account there is a key this computer made and
//! keeps; the site knows only its hash, and whether Stripe says a
//! subscription is paid for. No sign-in, no email: the key in a request is
//! the whole of it. `OMACLOUD_SITE` names another copy of the site, for
//! trying one.

use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result};
use omacloud_core::{head::write_private, http::HttpClient};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{fail, loopback::http_client};

fn is_valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct Plan {
    key: String,
    site: String,
    client: HttpClient,
}

pub fn site() -> String {
    std::env::var("OMACLOUD_SITE")
        .unwrap_or_else(|_| "https://omacloud.computer".into())
        .trim_end_matches('/')
        .to_string()
}

fn save_key(path: &Path, key: &str) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    if let Some(parent) = path.parent() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    write_private(path, key.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

impl Plan {
    fn with(key: String) -> Option<Self> {
        let client = http_client(Duration::from_secs(30)).ok()?;
        Some(Self {
            key,
            site: site(),
            client,
        })
    }

    /// This computer's key at the site, if it made one.
    pub fn read(path: &Path) -> Option<Self> {
        let key = fs::read_to_string(path).ok()?.trim().to_string();
        is_valid_key(&key).then(|| Self::with(key)).flatten()
    }

    /// The same, made now if there's none.
    ///
    /// # Errors
    ///
    /// If the key can't be written.
    pub fn make(path: &Path) -> Result<Self> {
        if let Some(plan) = Self::read(path) {
            return Ok(plan);
        }
        let key = hex::encode(rand::random::<[u8; 32]>());
        save_key(path, &key)?;
        Self::with(key).context("making a client for omacloud.computer")
    }

    /// Take `key` as this computer's key at the site: the one the account
    /// made on another computer, got back with the recovery code.
    ///
    /// # Errors
    ///
    /// If it isn't one, or can't be written.
    pub fn adopt(path: &Path, key: &str) -> Result<Self> {
        anyhow::ensure!(is_valid_key(key), "that isn't a key of omacloud.computer's");
        save_key(path, key)?;
        Self::with(key.to_string()).context("making a client for omacloud.computer")
    }

    /// The key itself: what the recovery code gets back (`leave_for_recovery`),
    /// and the account's other computers are given when its storage is here.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Where paying for it starts. It names the key's hash, never the key.
    pub fn subscribe_url(&self) -> String {
        format!(
            "{}/subscribe/{}",
            self.site,
            hex::encode(Sha256::digest(self.key.as_bytes()))
        )
    }

    /// The same for a plan with storage, `100gb` or `500gb` (monthly by default, or yearly).
    pub fn subscribe_url_for(&self, plan: &str, yearly: bool) -> String {
        if yearly {
            format!("{}?plan={plan}&interval=year", self.subscribe_url())
        } else {
            format!("{}?plan={plan}", self.subscribe_url())
        }
    }

    /// How much storage the plan paid for holds at the site, in bytes: 0 with
    /// none, or when the site can't say.
    pub fn storage_paid(&self) -> u64 {
        self.status()
            .ok()
            .and_then(|s| s["storage"].as_f64())
            .map_or(0, |bytes| bytes as u64)
    }

    /// Have the site make this account's bucket, if it hasn't, and a key to
    /// it: `bucket`, `endpoint`, `region`, `access_key_id` and
    /// `secret_access_key`. The secret is given this once.
    ///
    /// # Errors
    ///
    /// If the plan has no storage, or the site refuses or can't be reached.
    pub fn storage(&self) -> Result<Value> {
        self.call("POST", "/api/storage", None)
    }

    /// Move the subscription to another plan: Stripe charges or credits the
    /// difference for the rest of the month. What the site says of it
    /// (`changed`, and the plan's `storage`).
    ///
    /// # Errors
    ///
    /// If there's no subscription or no such plan, the storage holds more
    /// than the plan's, or the site can't be reached.
    pub fn change(&self, plan: &str, yearly: bool) -> Result<Value> {
        let body = if yearly {
            serde_json::json!({ "plan": plan, "interval": "year" }).to_string()
        } else {
            serde_json::json!({ "plan": plan }).to_string()
        };
        self.call("POST", "/api/plan", Some(body))
    }

    /// How full the account's storage at the site is: `used` and `quota`
    /// in bytes, and the `bucket` it is.
    ///
    /// # Errors
    ///
    /// If the plan has no storage, or the site can't be reached.
    pub fn storage_standing(&self) -> Result<Value> {
        self.call("GET", "/api/storage", None)
    }

    /// Leave the storage's key `access_key_id` with the site, as `record`:
    /// signed and sealed to the account's computers, for one whose key was
    /// taken back. The site keeps it only while that's the key in use.
    ///
    /// # Errors
    ///
    /// If it isn't the key in use, or the site can't be reached.
    pub fn leave_key(&self, access_key_id: &str, record: &str) -> Result<()> {
        let body = serde_json::json!({ "access_key_id": access_key_id, "record": record }).to_string();
        self.call("PUT", "/api/storage/key", Some(body)).map(|_| ())
    }

    /// Leave this key with the site, `sealed` so only the recovery code of
    /// `account` (its root's public key) opens it: what gets someone with
    /// the code and no computer back into their storage.
    ///
    /// # Errors
    ///
    /// If the site refuses or can't be reached.
    pub fn leave_for_recovery(&self, account: &str, sealed: &str) -> Result<()> {
        let body = serde_json::json!({ "account": account, "sealed": sealed }).to_string();
        self.call("PUT", "/api/recovery", Some(body)).map(|_| ())
    }

    /// What [`Self::leave_for_recovery`] left for `account`, if anything.
    ///
    /// # Errors
    ///
    /// If the site can't be reached.
    pub fn left_for_recovery(account: &str) -> Result<Option<String>> {
        let client = http_client(Duration::from_secs(30))?;
        let response = client
            .request(
                "GET",
                &format!("{}/api/recovery/{account}", site()),
                &[],
                None,
                None,
                1024 * 1024,
            )
            .map_err(|e| fail::unavailable(format!("omacloud.computer didn't answer: {e}")))?;
        if response.status == 404 {
            return Ok(None);
        }
        anyhow::ensure!(response.is_success(), "omacloud.computer answered {}", response.status);
        let said: Value = serde_json::from_slice(&response.body)?;
        Ok(said["sealed"].as_str().map(str::to_string))
    }

    fn call(&self, method: &str, path: &str, body: Option<String>) -> Result<Value> {
        let auth = format!("Bearer {}", self.key);
        let mut headers = vec![("authorization", auth.as_str())];
        if body.is_some() {
            headers.push(("content-type", "application/json"));
        }
        let response = self
            .client
            .request(
                method,
                &format!("{}{path}", self.site),
                &headers,
                body.as_deref().map(str::as_bytes),
                None,
                4 * 1024 * 1024,
            )
            .map_err(|e| fail::unavailable(format!("omacloud.computer didn't answer: {e}")))?;
        let status = response.status;
        let said: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        if response.is_success() {
            return Ok(said);
        }
        let message = said["error"]["message"]
            .as_str()
            .map_or_else(|| format!("omacloud.computer answered {status}"), str::to_string);
        // in the site's words: it knows whether one ended or never was
        Err(if status == 402 {
            let err = fail::setup("not_subscribed", message.clone());
            if message.contains("omacloud subscription plan") {
                err.into()
            } else {
                err.hint("`omacloud subscription plan 100gb` starts one").into()
            }
        } else if (400..500).contains(&status) {
            fail::usage(message).into()
        } else {
            fail::unavailable(message).into()
        })
    }

    /// Where the account stands at the site: whether it subscribes
    /// (`active`, `status`, `until`), its `plan` and the `storage` it holds.
    ///
    /// # Errors
    ///
    /// If the site can't be reached.
    pub fn status(&self) -> Result<Value> {
        self.call("GET", "/api/subscription", None)
    }

    /// Stripe's page for changing the card or ending the subscription.
    ///
    /// # Errors
    ///
    /// If there's no subscription, or the site can't be reached.
    pub fn portal(&self) -> Result<String> {
        let said = self.call("POST", "/api/portal", None)?;
        said["url"]
            .as_str()
            .map(str::to_string)
            .context("the site gave no address")
    }
}
