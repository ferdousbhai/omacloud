//! Authorizing Google Drive: Omacloud's own Google Cloud Desktop OAuth client
//! (`drive.file` scope: only the `Omacloud/` folder Omacloud creates, never the
//! rest of the person's Drive), with PKCE and a local loopback callback.
//!
//! Google requires a `client_secret` on Desktop OAuth token exchanges and
//! refreshes even with PKCE. For Omacloud's built-in client, that secret stays
//! on `omacloud.computer/google/token` (stateless pass-through, never stored
//! in the public source tree). A person who wants `omacloud.computer` out of
//! the path completely can supply their own Google Cloud Desktop client via
//! `OMACLOUD_GDRIVE_CLIENT_ID` and `OMACLOUD_GDRIVE_CLIENT_SECRET`.

use std::net::TcpListener;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use omacloud_core::http::{HttpResponse, Url};
use serde::Deserialize;

use crate::fail;
use crate::loopback::{
    Came, challenge, http_client, on_desktop, open_browser, post_form_retry, random_url_safe, wait_for_code,
};

/// Omacloud's public Google Cloud Desktop OAuth client ID (`omacloud-510708`,
/// `drive.file` scope). Its `client_secret` lives on `omacloud.computer/google/token`,
/// never in source. `OMACLOUD_GDRIVE_CLIENT_ID` / `OMACLOUD_GDRIVE_CLIENT_SECRET`
/// override this and talk straight to Google.
pub const DEFAULT_CLIENT_ID: &str = "637980067855-9t48n60218p3f1pgb6jcb76u0a540rgo.apps.googleusercontent.com";

const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const DEFAULT_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const DEFAULT_TOKEN_URL: &str = omacloud_core::gdrive::DEFAULT_TOKEN_URL;
const DEFAULT_REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const REDIRECT_PATH: &str = "/gdrive";

#[derive(Deserialize)]
struct Token {
    refresh_token: Option<String>,
}

/// The Google Cloud OAuth client ID, optional secret, and whether Omacloud's
/// built-in client is in use (when true, token exchange/refresh goes through
/// `omacloud.computer/google/token` so the secret never lives in source).
pub fn client_credentials() -> Result<(String, String, bool), fail::CliError> {
    if let Ok(id) = std::env::var("OMACLOUD_GDRIVE_CLIENT_ID")
        && !id.is_empty()
    {
        let secret = std::env::var("OMACLOUD_GDRIVE_CLIENT_SECRET").unwrap_or_default();
        return Ok((id, secret, false));
    }
    if !DEFAULT_CLIENT_ID.is_empty() {
        return Ok((DEFAULT_CLIENT_ID.to_string(), String::new(), true));
    }
    Err(fail::setup(
        "gdrive_not_configured",
        "this build of Omacloud has no built-in Google Drive OAuth client yet",
    )
    .hint(
        "set OMACLOUD_GDRIVE_CLIENT_ID and OMACLOUD_GDRIVE_CLIENT_SECRET from a Google Cloud Desktop OAuth client \
         (see docs/providers.md#google-drive)",
    ))
}

/// Auth and token endpoints, plus whether `token_url` should be persisted in
/// the repository options. `OMACLOUD_GDRIVE_OAUTH` overrides both for tests;
/// Omacloud's built-in client routes token exchange/refresh through
/// `<site>/google/token`; a user-supplied client talks directly to Google.
pub fn oauth_endpoints(built_in: bool) -> (String, String, bool) {
    let override_base = std::env::var("OMACLOUD_GDRIVE_OAUTH").ok().filter(|s| !s.is_empty());
    oauth_endpoints_with(built_in, override_base.as_deref(), &crate::plan::site())
}

fn oauth_endpoints_with(built_in: bool, override_base: Option<&str>, site: &str) -> (String, String, bool) {
    if let Some(base) = override_base {
        let base = base.trim_end_matches('/');
        return (format!("{base}/auth"), format!("{base}/token"), true);
    }
    if built_in {
        return (
            DEFAULT_AUTH_URL.to_string(),
            format!("{}/google/token", site.trim_end_matches('/')),
            true,
        );
    }
    (DEFAULT_AUTH_URL.to_string(), DEFAULT_TOKEN_URL.to_string(), false)
}

/// Optional stand-in Drive API base (`OMACLOUD_GDRIVE_API`, for tests).
pub fn api_override() -> Option<String> {
    std::env::var("OMACLOUD_GDRIVE_API")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/').to_string())
}

/// Authorize Google Drive and get an offline refresh token.
pub fn authorize(client_id: &str, client_secret: &str, token_url: Option<&str>) -> Result<String> {
    // one already allowed, for setting up where nobody is at a browser
    if let Ok(token) = std::env::var("OMACLOUD_GDRIVE_REFRESH_TOKEN")
        && !token.is_empty()
    {
        return Ok(token);
    }
    let stand_in = std::env::var("OMACLOUD_GDRIVE_OAUTH").is_ok_and(|s| !s.is_empty());
    let built_in = client_secret.is_empty() && client_id == DEFAULT_CLIENT_ID;
    let (auth_url, default_token_url, _) = oauth_endpoints(built_in);
    let token_url = token_url.unwrap_or(&default_token_url);
    let verifier = random_url_safe(48);
    let state = random_url_safe(16);
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("listening for Google's answer")?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}{REDIRECT_PATH}");
    let challenge_val = challenge(&verifier);
    let url = Url::parse_with_params(
        &auth_url,
        [
            ("client_id", client_id),
            ("redirect_uri", redirect.as_str()),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("access_type", "offline"),
            // Google returns a refresh token on re-authorization only when consent is asked again.
            ("prompt", "consent"),
            ("code_challenge", challenge_val.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
        ],
    )
    .map_err(|e| anyhow!("building Google authorization URL: {e}"))?;
    eprintln!("Allow Omacloud in Google Drive in your browser. If it didn't open, go to:\n\n  {url}\n");
    if !stand_in && on_desktop() {
        open_browser(&url);
    }
    let not_allowed = |what: &str, hint: &str| fail::setup("gdrive_not_allowed", what).hint(hint);
    let code = match wait_for_code(
        &listener,
        REDIRECT_PATH,
        &state,
        ("Google Drive is connected", "Close this tab and go back to Omacloud."),
        ("Google Drive isn't connected", "Omacloud wasn't allowed."),
    )? {
        Came::Code(code) => code,
        Came::Refused => {
            return Err(not_allowed("Omacloud wasn't allowed in Google Drive", "try again, and click Allow").into());
        }
        Came::TimedOut => {
            return Err(not_allowed(
                "Google Drive wasn't allowed after ten minutes",
                "try again, and click Allow in the browser",
            )
            .into());
        }
    };
    exchange(
        token_url,
        client_id,
        client_secret,
        &[
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect),
        ],
    )
}

fn token_request(url: &str, form: &[(&str, &str)]) -> Result<HttpResponse> {
    let client = http_client(Duration::from_secs(60))?;
    post_form_retry(&client, url, form, "Google")
}

fn exchange(token_url: &str, client_id: &str, client_secret: &str, fields: &[(&str, &str)]) -> Result<String> {
    let mut form = vec![("grant_type", "authorization_code"), ("client_id", client_id)];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret));
    }
    form.extend_from_slice(fields);
    let response = token_request(token_url, &form)?;
    let status = response.status;
    if !response.is_success() {
        let why = response.text_lossy();
        return Err(fail::setup(
            "gdrive_code_rejected",
            format!("Google refused the authorization code ({status}): {why}"),
        )
        .hint("authorize again for a new code")
        .into());
    }
    let token: Token = serde_json::from_slice(&response.body).context("Google token response")?;
    token
        .refresh_token
        .filter(|s| !s.is_empty())
        .context("Google returned no offline refresh token")
}

fn revoke_url(token_url: Option<&str>) -> String {
    let override_base = std::env::var("OMACLOUD_GDRIVE_OAUTH").ok().filter(|s| !s.is_empty());
    revoke_url_with(token_url, override_base.as_deref())
}

fn revoke_url_with(token_url: Option<&str>, override_base: Option<&str>) -> String {
    if let Some(url) = token_url
        && let Ok(parsed) = Url::parse(url)
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && let Some(path_prefix) = parsed.path().strip_suffix("/token")
    {
        return format!("http://{}{path_prefix}/revoke", parsed.host_header());
    }
    if let Some(base) = override_base {
        return format!("{}/revoke", base.trim_end_matches('/'));
    }
    DEFAULT_REVOKE_URL.to_string()
}

/// Revoke Omacloud's Google OAuth grant. Google's revoke endpoint invalidates
/// every token previously issued to this client for this Google account, so
/// this runs BEFORE authorizing a fresh token when cutting off a lost device.
pub fn revoke(refresh_token: &str, token_url: Option<&str>) -> Result<()> {
    let url = revoke_url(token_url);
    let response = token_request(&url, &[("token", refresh_token)])?;
    let status = response.status;
    // 400 invalid_token means already revoked
    if status == 400 {
        return Ok(());
    }
    ensure!(response.is_success(), "Google did not revoke the old token ({status})");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoke_url_follows_token_url() {
        assert_eq!(
            revoke_url_with(Some("https://oauth2.googleapis.com/token"), None),
            "https://oauth2.googleapis.com/revoke"
        );
        assert_eq!(
            revoke_url_with(Some("http://127.0.0.1:9999/oauth2/token"), None),
            "http://127.0.0.1:9999/oauth2/revoke"
        );
        // the omacloud.computer token proxy doesn't proxy revoke: Google's
        // revoke endpoint needs no client_secret and is called directly
        assert_eq!(
            revoke_url_with(Some("https://omacloud.computer/google/token"), None),
            "https://oauth2.googleapis.com/revoke"
        );
        assert_eq!(
            revoke_url_with(None, Some("http://127.0.0.1:8888/oauth")),
            "http://127.0.0.1:8888/oauth/revoke"
        );
        assert_eq!(
            revoke_url_with(Some("http://localhost:8080/token"), None),
            "http://localhost:8080/revoke"
        );
        assert_eq!(
            revoke_url_with(Some("http://localhost/token"), None),
            "http://localhost/revoke"
        );
        // Host-prefix spoofing, userinfo tricks, non-http schemes, and query tricks must not bypass host validation
        for bad in [
            "http://localhost.example.com/token",
            "http://127.0.0.1.evil.example/token",
            "http://localhost@evil.example/token",
            "https://localhost/token",
            "https://127.0.0.1:9999/token",
            "http://127.0.0.1:9999/other?x=/token",
            "http://127.0.0.1:9999/token#frag",
        ] {
            assert_eq!(
                revoke_url_with(Some(bad), None),
                DEFAULT_REVOKE_URL,
                "must reject spoofed or non-loopback token_url {bad}"
            );
        }
    }

    #[test]
    fn built_in_client_uses_site_token_proxy_and_keeps_secret_out_of_source() {
        assert!(!DEFAULT_CLIENT_ID.is_empty());
        assert!(DEFAULT_CLIENT_ID.ends_with(".apps.googleusercontent.com"));
        let (auth, token, persist) = oauth_endpoints_with(true, None, "https://omacloud.computer");
        assert_eq!(auth, DEFAULT_AUTH_URL);
        assert_eq!(token, "https://omacloud.computer/google/token");
        assert!(persist);
        let (auth2, token2, persist2) = oauth_endpoints_with(false, None, "https://omacloud.computer");
        assert_eq!(auth2, DEFAULT_AUTH_URL);
        assert_eq!(token2, DEFAULT_TOKEN_URL);
        assert!(!persist2);
    }
}
