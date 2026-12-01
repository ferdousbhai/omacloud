//! What omacloud.computer does for an account (`server/src/paid.ts`), from a
//! computer's side. The account there is a key this computer made and
//! keeps; the site knows only its hash, what passkeys were left with it, and
//! whether Stripe says a subscription is paid for. No sign-in, no
//! email: the key in a request is the whole of it. `OMACLOUD_SITE` names
//! another copy of the site, for trying one.

use std::{fs, io::Write as _, os::unix::fs::OpenOptionsExt as _, path::Path, time::Duration};

use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::fail;

pub struct Plan {
    key: String,
    site: String,
    client: reqwest::blocking::Client,
}

pub fn site() -> String {
    std::env::var("OMACLOUD_SITE")
        .unwrap_or_else(|_| "https://omacloud.computer".into())
        .trim_end_matches('/')
        .to_string()
}

impl Plan {
    fn with(key: String) -> Option<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("omacloud/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .ok()?;
        Some(Self {
            key,
            site: site(),
            client,
        })
    }

    /// This computer's key at the site, if it made one.
    pub fn read(path: &Path) -> Option<Self> {
        let key = fs::read_to_string(path).ok()?.trim().to_string();
        (key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self::with(key))
            .flatten()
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
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(key.as_bytes()))
            .with_context(|| format!("writing {}", path.display()))?;
        Self::with(key).context("making a client for omacloud.computer")
    }

    /// Take `key` as this computer's key at the site: the one the account
    /// made on another computer, got back with the recovery code.
    ///
    /// # Errors
    ///
    /// If it isn't one, or can't be written.
    pub fn adopt(path: &Path, key: &str) -> Result<Self> {
        anyhow::ensure!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "that isn't a key of omacloud.computer's"
        );
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(key.as_bytes()))
            .with_context(|| format!("writing {}", path.display()))?;
        Self::with(key.to_string()).context("making a client for omacloud.computer")
    }

    /// The key itself: what a browser needs to keep a passkey with the site.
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

    /// The same for a plan with storage, `100gb` or `500gb`.
    pub fn subscribe_url_for(&self, plan: &str) -> String {
        format!("{}?plan={plan}", self.subscribe_url())
    }

    /// How much storage the plan paid for holds at the site, in bytes: 0 on
    /// the connector's plan, with none, or when the site can't say.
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
        self.call(reqwest::Method::POST, "/api/storage", None)
    }

    /// Move the subscription to another plan: Stripe charges or credits the
    /// difference for the rest of the month. What the site says of it
    /// (`changed`, and the plan's `storage`).
    ///
    /// # Errors
    ///
    /// If there's no subscription or no such plan, the storage holds more
    /// than the plan's, or the site can't be reached.
    pub fn change(&self, plan: &str) -> Result<Value> {
        let body = serde_json::json!({ "plan": plan }).to_string();
        self.call(reqwest::Method::POST, "/api/plan", Some(body))
    }

    /// How full the account's storage at the site is: `used` and `quota`
    /// in bytes, and the `bucket` it is.
    ///
    /// # Errors
    ///
    /// If the plan has no storage, or the site can't be reached.
    pub fn storage_standing(&self) -> Result<Value> {
        self.call(reqwest::Method::GET, "/api/storage", None)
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
        self.call(reqwest::Method::PUT, "/api/recovery", Some(body)).map(|_| ())
    }

    /// What [`Self::leave_for_recovery`] left for `account`, if anything.
    ///
    /// # Errors
    ///
    /// If the site can't be reached.
    pub fn left_for_recovery(account: &str) -> Result<Option<String>> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("omacloud/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()?;
        let response = client
            .get(format!("{}/api/recovery/{account}", site()))
            .send()
            .map_err(|e| fail::unavailable(format!("omacloud.computer didn't answer: {e}")))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let said: Value = serde_json::from_str(&response.error_for_status()?.text()?)?;
        Ok(said["sealed"].as_str().map(str::to_string))
    }

    fn call(&self, method: reqwest::Method, path: &str, body: Option<String>) -> Result<Value> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.site))
            .bearer_auth(&self.key);
        if let Some(body) = body {
            request = request.header("Content-Type", "application/json").body(body);
        }
        let response = request
            .send()
            .map_err(|e| fail::unavailable(format!("omacloud.computer didn't answer: {e}")))?;
        let status = response.status();
        let said: Value = response
            .text()
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(said);
        }
        let message = said["error"]["message"]
            .as_str()
            .map_or_else(|| format!("omacloud.computer answered {status}"), str::to_string);
        // in the site's words: it knows whether one ended or never was
        Err(if status == reqwest::StatusCode::PAYMENT_REQUIRED {
            fail::setup("not_subscribed", message)
                .hint("`omacloud subscribe` starts one")
                .into()
        } else if status.is_client_error() {
            fail::usage(message).into()
        } else {
            fail::unavailable(message).into()
        })
    }

    /// Where the account stands at the site: whether it subscribes
    /// (`active`, `status`, `until`), its connectors, and how many passkeys
    /// were left there.
    ///
    /// # Errors
    ///
    /// If the site can't be reached.
    pub fn status(&self) -> Result<Value> {
        self.call(reqwest::Method::GET, "/api/subscription", None)
    }

    /// Whether it's paid for now; `false` too when the site can't say.
    pub fn active(&self) -> bool {
        self.status().is_ok_and(|s| s["active"] == Value::Bool(true))
    }

    /// Stripe's page for changing the card or ending the subscription.
    ///
    /// # Errors
    ///
    /// If there's no subscription, or the site can't be reached.
    pub fn portal(&self) -> Result<String> {
        let said = self.call(reqwest::Method::POST, "/api/portal", None)?;
        said["url"]
            .as_str()
            .map(str::to_string)
            .context("the site gave no address")
    }

    /// Have the site run the connector `name` with `settings`: its address.
    ///
    /// # Errors
    ///
    /// If the subscription isn't paid for, or the site refuses or can't be reached.
    pub fn connect(&self, name: &str, settings: &str) -> Result<String> {
        let said = self.call(
            reqwest::Method::PUT,
            &format!("/api/connectors/{name}"),
            Some(settings.to_string()),
        )?;
        said["url"]
            .as_str()
            .map(str::to_string)
            .context("the site gave no address")
    }

    /// Have the site take the connector `name` down.
    ///
    /// # Errors
    ///
    /// If the site can't be reached.
    pub fn disconnect(&self, name: &str) -> Result<()> {
        self.call(reqwest::Method::DELETE, &format!("/api/connectors/{name}"), None)
            .map(|_| ())
    }

    /// Have the site drop every passkey's sealed note: after the account
    /// moved to new keys, they open nothing.
    ///
    /// # Errors
    ///
    /// If the site can't be reached.
    pub fn forget_passkeys(&self) -> Result<()> {
        self.call(reqwest::Method::DELETE, "/api/passkeys", None).map(|_| ())
    }
}
