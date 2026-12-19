//! Authorizing Dropbox: Omacloud's own Dropbox app, a public client with
//! PKCE, so no app secret ships.
//!
//! On a desktop, Dropbox sends the browser back to a fixed port here with
//! the code, so nobody copies anything; elsewhere (over ssh, say) Dropbox
//! shows the code and it's pasted. Either way the code is worthless without
//! the verifier, which never leaves this process.

use std::net::TcpListener;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use omacloud_core::http::{HttpClient, HttpResponse, Url};
use serde::Deserialize;

use crate::fail;
use crate::loopback::{
    Came, challenge, http_client, on_desktop, open_browser, post_form_retry, random_url_safe, wait_for_code,
};

pub const OLD_TOKEN_FILE: &str = "dropbox-old-token";

/// Omacloud's Dropbox app (App folder access, files read and write).
pub const APP_KEY: &str = "337rl43cn3fcoj8";

/// Where Dropbox sends the browser back: registered with the app, so the
/// port is fixed.
const REDIRECT_PORT: u16 = 53691;
const REDIRECT_PATH: &str = "/dropbox";

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: Option<String>,
}

fn agent() -> Result<HttpClient> {
    http_client(Duration::from_secs(60))
}

fn authorize_url(params: &[(&str, &str)]) -> Result<String> {
    let mut all = vec![
        ("client_id", APP_KEY),
        ("response_type", "code"),
        ("token_access_type", "offline"),
    ];
    all.extend_from_slice(params);
    Url::parse_with_params("https://www.dropbox.com/oauth2/authorize", all)
        .map_err(|e| anyhow!("building Dropbox authorization URL: {e}"))
}

/// Authorize Omacloud's app and get an offline refresh token.
pub fn authorize() -> Result<String> {
    // one already allowed, for setting up where nobody is at a browser
    if let Ok(token) = std::env::var("OMACLOUD_DROPBOX_REFRESH_TOKEN")
        && !token.is_empty()
    {
        return Ok(token);
    }
    let verifier = random_url_safe(48);
    let challenge = challenge(&verifier);
    let listener = on_desktop()
        .then(|| TcpListener::bind(("127.0.0.1", REDIRECT_PORT)).ok())
        .flatten();
    let Some(listener) = listener else {
        let url = authorize_url(&[
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
        ])?;
        eprintln!("Open this Dropbox authorization URL, allow Omacloud, and paste the code it shows:\n\n  {url}\n");
        let code = crate::read_secret("OMACLOUD_DROPBOX_AUTH_CODE", "Dropbox authorization code")?;
        return exchange(&[("code", &code), ("code_verifier", &verifier)]);
    };
    let redirect = format!("http://127.0.0.1:{REDIRECT_PORT}{REDIRECT_PATH}");
    let state = random_url_safe(16);
    let url = authorize_url(&[
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("redirect_uri", redirect.as_str()),
        ("state", state.as_str()),
    ])?;
    eprintln!("Allow Omacloud in Dropbox in your browser. If it didn't open, go to:\n\n  {url}\n");
    open_browser(&url);
    let not_allowed = |what: &str, hint: &str| fail::setup("dropbox_not_allowed", what).hint(hint);
    let code = match wait_for_code(
        &listener,
        REDIRECT_PATH,
        &state,
        ("Dropbox is connected", "Close this tab and go back to Omacloud."),
        ("Dropbox isn't connected", "Omacloud wasn't allowed."),
    )? {
        Came::Code(code) => code,
        Came::Refused => {
            return Err(not_allowed("Omacloud wasn't allowed in Dropbox", "try again, and click Allow").into());
        }
        Came::TimedOut => {
            return Err(not_allowed(
                "Dropbox wasn't allowed after ten minutes",
                "try again, and click Allow in the browser",
            )
            .into());
        }
    };
    exchange(&[
        ("code", &code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect),
    ])
}

/// A request to Dropbox's token service. One turned down as too fast wasn't
/// used, so it can go again, and asking someone to allow Omacloud again is the
/// worse way to wait.
fn token_request(client: &HttpClient, form: &[(&str, &str)]) -> Result<HttpResponse> {
    post_form_retry(client, "https://api.dropboxapi.com/oauth2/token", form, "Dropbox")
}

/// Trade an authorization code for an offline refresh token.
fn exchange(fields: &[(&str, &str)]) -> Result<String> {
    let client = agent()?;
    let mut form = vec![("grant_type", "authorization_code"), ("client_id", APP_KEY)];
    form.extend_from_slice(fields);
    let response = token_request(&client, &form)?;
    let status = response.status;
    if !response.is_success() {
        // what Dropbox says about a refused code: it never repeats the code
        let why = response.text_lossy();
        return Err(fail::setup(
            "dropbox_code_rejected",
            format!("Dropbox refused the authorization code ({status}): {why}"),
        )
        .hint("authorize again for a new code")
        .into());
    }
    let token: Token = serde_json::from_slice(&response.body).context("Dropbox token response")?;
    token.refresh_token.context("Dropbox returned no offline refresh token")
}

/// An address Dropbox serves one file at to anyone, for a few hours or until
/// the file is deleted: how a web link's browser reads what was left for
/// it before it has the token. `path` is from the top of the app's folder.
pub fn temporary_link(refresh_token: &str, path: &str) -> Result<String> {
    let client = agent()?;
    let token = token_request(
        &client,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", APP_KEY),
        ],
    )?;
    ensure!(
        token.is_success(),
        "Dropbox refused this computer's sign-in ({})",
        token.status
    );
    let access = serde_json::from_slice::<Token>(&token.body)
        .context("Dropbox token response")?
        .access_token;
    let auth = format!("Bearer {access}");
    let body = serde_json::json!({ "path": path }).to_string();
    let answer = client
        .request(
            "POST",
            "https://api.dropboxapi.com/2/files/get_temporary_link",
            &[("authorization", auth.as_str()), ("content-type", "application/json")],
            Some(body.as_bytes()),
            None,
            1024 * 1024,
        )
        .context("asking Dropbox for a link")?;
    ensure!(answer.is_success(), "Dropbox gave no link ({})", answer.status);
    let said: serde_json::Value = serde_json::from_slice(&answer.body).context("Dropbox's link answer")?;
    said["link"]
        .as_str()
        .map(str::to_string)
        .context("Dropbox's answer held no link")
}

/// Revoke an old authorization after every remaining computer has switched.
pub fn revoke(refresh_token: &str) -> Result<()> {
    let client = agent()?;
    // Dropbox refuses an empty secret: a public app sends none
    let token = token_request(
        &client,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", APP_KEY),
        ],
    )?;
    // refused: it's revoked already
    if matches!(token.status, 400 | 401) {
        return Ok(());
    }
    ensure!(
        token.is_success(),
        "the old Dropbox token could not be refreshed ({})",
        token.status
    );
    let access: Token = serde_json::from_slice(&token.body)?;
    let auth = format!("Bearer {}", access.access_token);
    let response = client
        .request(
            "POST",
            "https://api.dropboxapi.com/2/auth/token/revoke",
            &[("authorization", auth.as_str()), ("content-type", "application/json")],
            Some(b"null"),
            None,
            1024 * 1024,
        )
        .context("revoking the old Dropbox token")?;
    ensure!(
        response.is_success(),
        "Dropbox did not revoke the old token ({})",
        response.status
    );
    Ok(())
}
