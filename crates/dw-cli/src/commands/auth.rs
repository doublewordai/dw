use crate::cli::{LoginArgs, LogoutArgs};
use crate::config::{self, Account, Config, Credentials};
use crate::output::{OutputFormat, format_timestamp};
use anyhow::Context as _;
use dw_client::oauth::{self, DeviceAuthorizationResponse, DevicePollOutcome, OAuthTokenResponse};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const OAUTH_CLIENT_ID: &str = "dw-cli";
const OAUTH_SCOPES: &str = "inference batches files models:read profile offline_access";

/// Handle `dw login`, preserving the non-interactive API-key path.
pub async fn login(
    args: &LoginArgs,
    config: &mut Config,
    credentials: &mut Credentials,
    api_key: Option<&str>,
    base_url_override: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(api_key) = api_key {
        return login_with_key(api_key, credentials, config, base_url_override).await;
    }

    if args.device {
        login_device(args, credentials, config, base_url_override).await
    } else {
        login_browser(args, credentials, config, base_url_override).await
    }
}

/// Login with a provided API key (headless/agent mode).
async fn login_with_key(
    api_key: &str,
    credentials: &mut Credentials,
    config: &mut Config,
    base_url_override: Option<&str>,
) -> anyhow::Result<()> {
    let servers = config.servers.clone().unwrap_or_default();
    let ai_base_url = base_url_override.unwrap_or(&servers.ai);
    let client = dw_client::DwClient::new(
        dw_client::DwClientConfig::builder()
            .ai_base_url(ai_base_url)
            .admin_base_url(config::oauth_base_url(None, config, base_url_override))
            .inference_key(api_key)
            .build(),
    )?;

    let params = dw_client::types::files::ListFilesParams {
        limit: Some(1),
        ..Default::default()
    };
    match client.list_files(&params).await {
        Ok(_) => {}
        Err(dw_client::DwError::Unauthenticated) => {
            anyhow::bail!("Invalid API key. Check the key and try again.");
        }
        Err(e) => {
            eprintln!("Warning: could not verify key ({}). Storing anyway.", e);
        }
    }

    let account_name = "default".to_string();
    let account = Account {
        display_name: "API Key".to_string(),
        user_id: "unknown".to_string(),
        email: "unknown".to_string(),
        api_key: api_key.to_string(),
        inference_key: Some(api_key.to_string()),
        ai_base_url: base_url_override.map(str::to_string),
        base_url: base_url_override.map(str::to_string),
        account_type: "personal".to_string(),
        ..Default::default()
    };

    credentials.accounts.insert(account_name.clone(), account);
    config.active_account = Some(account_name);
    config::save_credentials(credentials)?;
    config::save_config(config)?;

    eprintln!("Logged in with API key. Active account: default");
    eprintln!(
        "Note: some commands (webhooks, whoami) require full login via `dw login` (browser flow)."
    );
    Ok(())
}

/// Browser-based OAuth Authorization Code + PKCE S256 login.
async fn login_browser(
    args: &LoginArgs,
    credentials: &mut Credentials,
    config: &mut Config,
    base_url_override: Option<&str>,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let pkce = oauth::generate_pkce();
    let base_url = config::oauth_base_url(None, config, base_url_override);
    let authorize_url = oauth::build_authorize_url(
        &base_url,
        OAUTH_CLIENT_ID,
        &redirect_uri,
        OAUTH_SCOPES,
        &pkce.code_challenge,
        &pkce.state,
    )?;

    if args.no_browser {
        eprintln!("Open this URL in your browser to authenticate:");
    } else {
        eprintln!("Opening browser for authentication...");
        if open::that(&authorize_url).is_err() {
            eprintln!("Could not open browser automatically.");
        }
    }
    // Always print a usable fallback, including when browser launch succeeds.
    eprintln!("  {authorize_url}");
    eprintln!("Waiting for authentication (press Ctrl+C to cancel)...");

    let code = wait_for_authorization_code(&listener, &pkce.state).await?;
    let token = oauth::exchange_authorization_code(
        &base_url,
        OAUTH_CLIENT_ID,
        &code,
        &redirect_uri,
        &pkce.code_verifier,
    )
    .await
    .context("Could not exchange the OAuth authorization code")?;

    complete_oauth_login(
        token,
        args.r#as.as_deref(),
        base_url_override,
        config,
        credentials,
    )
    .await
}

/// Read and validate the loopback callback, then return its authorization code.
async fn wait_for_authorization_code(
    listener: &tokio::net::TcpListener,
    expected_state: &str,
) -> anyhow::Result<String> {
    use tokio::io::AsyncReadExt;

    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(300), listener.accept())
        .await
        .map_err(|_| anyhow::anyhow!("Login timed out after 5 minutes."))??;

    let mut request = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        if request.len() >= 16 * 1024 {
            send_response(&mut stream, "400 Bad Request", "Request too large.").await?;
            anyhow::bail!("OAuth callback request was too large.");
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&buf[..n]);
    }

    let request = String::from_utf8_lossy(&request);
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("");

    match parse_callback(path, expected_state) {
        Ok(code) => {
            send_response(
                &mut stream,
                "200 OK",
                "Authentication successful! You can close this tab.",
            )
            .await?;
            Ok(code)
        }
        Err(error) => {
            send_response(&mut stream, "400 Bad Request", "Authentication failed.").await?;
            Err(error)
        }
    }
}

/// Parse a callback request target and enforce the exact CSRF state.
fn parse_callback(path: &str, expected_state: &str) -> anyhow::Result<String> {
    let url = url::Url::parse(&format!("http://127.0.0.1{path}"))
        .context("Invalid OAuth callback URL")?;
    if url.path() != "/callback" {
        anyhow::bail!("Unexpected OAuth callback path '{}'.", url.path());
    }
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();

    if params.contains_key("error") {
        anyhow::bail!(
            "Authorization was denied{}.",
            params
                .get("error_description")
                .map(|message| format!(": {message}"))
                .unwrap_or_default()
        );
    }
    match params.get("state") {
        Some(state) if state == expected_state => {}
        _ => anyhow::bail!("CSRF state mismatch. Login aborted."),
    }
    params
        .get("code")
        .filter(|code| !code.is_empty())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("No authorization code in callback"))
}

async fn send_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    message: &str,
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let html = format!(
        r#"<!DOCTYPE html>
<html><head><title>DW CLI</title></head>
<body style="font-family: sans-serif; display: flex; justify-content: center; align-items: center; height: 100vh; margin: 0;">
<div style="text-align: center;">
<h2>{message}</h2>
<p style="color: #666;">You can close this tab and return to your terminal.</p>
</div>
</body></html>"#
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len(),
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// RFC 8628 Device Authorization login.
async fn login_device(
    args: &LoginArgs,
    credentials: &mut Credentials,
    config: &mut Config,
    base_url_override: Option<&str>,
) -> anyhow::Result<()> {
    let base_url = config::oauth_base_url(None, config, base_url_override);
    let authorization = oauth::start_device_authorization(&base_url, OAUTH_CLIENT_ID, OAUTH_SCOPES)
        .await
        .context("Could not start device authorization")?;

    eprintln!();
    eprintln!("To authenticate, enter this code:");
    eprintln!();
    eprintln!("    {}", authorization.user_code);
    eprintln!();
    eprintln!("Verification URL: {}", authorization.verification_uri);
    eprintln!(
        "Open this URL with the code pre-filled:\n  {}",
        authorization.verification_uri_complete
    );

    if !args.no_browser && open::that(&authorization.verification_uri_complete).is_err() {
        eprintln!("Could not open browser automatically; use the URL above.");
    }
    eprintln!("Waiting for device authorization...");

    let token = poll_device_flow(&base_url, &authorization, Duration::from_secs).await?;
    complete_oauth_login(
        token,
        args.r#as.as_deref(),
        base_url_override,
        config,
        credentials,
    )
    .await
}

/// Poll until the device code succeeds or reaches a terminal RFC 8628 error.
/// The delay conversion is injectable so the full state machine has fast tests.
async fn poll_device_flow<F>(
    base_url: &str,
    authorization: &DeviceAuthorizationResponse,
    delay: F,
) -> anyhow::Result<OAuthTokenResponse>
where
    F: Fn(u64) -> Duration,
{
    let started = Instant::now();
    let expires_after = Duration::from_secs(authorization.expires_in);
    let mut interval = authorization.interval;

    loop {
        if started.elapsed() >= expires_after {
            anyhow::bail!("Device authorization expired. Run 'dw login --device' to try again.");
        }
        match oauth::poll_device_token(base_url, OAUTH_CLIENT_ID, &authorization.device_code)
            .await?
        {
            DevicePollOutcome::Ready(token) => return Ok(token),
            DevicePollOutcome::Pending => {}
            DevicePollOutcome::SlowDown => {
                interval = interval.saturating_add(5);
                eprintln!("Server requested slower device polling; next interval: {interval}s.");
            }
            DevicePollOutcome::Denied(description) => {
                anyhow::bail!("Device authorization denied: {description}");
            }
            DevicePollOutcome::Expired => {
                anyhow::bail!(
                    "Device authorization expired. Run 'dw login --device' to try again."
                );
            }
        }
        tokio::time::sleep(delay(interval)).await;
    }
}

/// Populate account metadata using only the read-only OAuth profile routes.
async fn complete_oauth_login(
    token: OAuthTokenResponse,
    custom_name: Option<&str>,
    base_url_override: Option<&str>,
    config: &mut Config,
    credentials: &mut Credentials,
) -> anyhow::Result<()> {
    if token.access_token.is_empty() {
        anyhow::bail!("OAuth server returned an empty access token.");
    }
    let base_url = config::oauth_base_url(None, config, base_url_override);
    let client = dw_client::DwClient::new(
        dw_client::DwClientConfig::builder()
            .admin_base_url(&base_url)
            .platform_key(&token.access_token)
            .inference_key(&token.access_token)
            .build(),
    )?;
    let user = client
        .get_current_user()
        .await
        .context("Could not load the authenticated user profile")?;

    let is_organization = !token.org_id.is_empty() && token.org_id != user.id;
    let (display_name, org_name, account_type, generated_name) = if is_organization {
        let organizations = client
            .list_user_organizations(&user.id)
            .await
            .context("Could not load organizations for the authorized billing account")?;
        let organization = organizations
            .iter()
            .find(|organization| organization.id == token.org_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Authorized billing organization '{}' was not returned by the profile API.",
                    token.org_id
                )
            })?;
        let org_name = organization
            .display_name
            .clone()
            .or_else(|| organization.name.clone())
            .unwrap_or_else(|| token.org_id.clone());
        let slug = organization
            .name
            .as_deref()
            .map(slugify)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                organization
                    .display_name
                    .as_deref()
                    .map(slugify)
                    .filter(|name| !name.is_empty())
            })
            .unwrap_or_else(|| token.org_id.clone());
        (org_name.clone(), Some(org_name), "organization", slug)
    } else {
        let display_name = user
            .display_name
            .clone()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                if user.username.is_empty() {
                    user.email
                        .split('@')
                        .next()
                        .unwrap_or("Personal Account")
                        .to_string()
                } else {
                    user.username.clone()
                }
            });
        (display_name, None, "personal", "personal".to_string())
    };

    let account_name = match custom_name {
        Some(name) if name.trim().is_empty() => anyhow::bail!("--as name cannot be empty."),
        Some(name) => name.trim().to_string(),
        None => generated_name,
    };
    let expires_at = chrono::Utc::now()
        .timestamp()
        .saturating_add(token.expires_in);
    let account = Account {
        display_name,
        user_id: user.id,
        email: user.email,
        auth_mode: Some("oauth".to_string()),
        refresh_token: token.refresh_token,
        access_token: Some(token.access_token),
        access_token_expires_at: Some(expires_at),
        oauth_client_id: Some(OAUTH_CLIENT_ID.to_string()),
        base_url: Some(base_url.clone()),
        ai_base_url: base_url_override.map(|_| base_url),
        org_id: if token.org_id.is_empty() {
            None
        } else {
            Some(token.org_id)
        },
        account_type: account_type.to_string(),
        org_name,
        ..Default::default()
    };

    let final_name = deduplicated_account_name(account_name, &account, credentials);
    credentials.accounts.insert(final_name.clone(), account);
    config.active_account = Some(final_name.clone());
    config::save_credentials(credentials)?;
    config::save_config(config)?;

    eprintln!(
        "Logged in as {}. Active account: {}",
        credentials.accounts[&final_name].display_name, final_name
    );
    Ok(())
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut previous_dash = false;
    for character in value.trim().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
            previous_dash = false;
        } else if !slug.is_empty() && !previous_dash {
            slug.push('-');
            previous_dash = true;
        }
    }
    slug.trim_end_matches('-').to_string()
}

fn deduplicated_account_name(
    account_name: String,
    account: &Account,
    credentials: &Credentials,
) -> String {
    if let Some((existing_key, existing_account)) = credentials
        .accounts
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(&account_name))
    {
        if config::is_same_context(existing_account, account) {
            return existing_key.clone();
        }
        let mut suffix = 2;
        loop {
            let candidate = format!("{account_name}-{suffix}");
            if !credentials
                .accounts
                .keys()
                .any(|key| key.eq_ignore_ascii_case(&candidate))
            {
                return candidate;
            }
            suffix += 1;
        }
    }
    account_name
}

/// Return a cached JWT or refresh it while excluding concurrent CLI processes.
pub async fn ensure_valid_oauth_token(
    account_key: &str,
    min_ttl_secs: i64,
    base_url_override: Option<&str>,
) -> anyhow::Result<String> {
    let now = chrono::Utc::now().timestamp();
    let config = config::load_config();
    let credentials = config::load_credentials();
    let (_, account) = config::resolve_account(Some(account_key), &config, &credentials)
        .map_err(|error| anyhow::anyhow!(error))?;
    if let Some(token) = cached_access_token(account, now, min_ttl_secs) {
        return Ok(token);
    }

    let _lock = CredentialsLock::acquire()?;

    // Another process may have completed a rotation while this process waited.
    let credentials = config::load_credentials();
    let (_, account) = config::resolve_account(Some(account_key), &config, &credentials)
        .map_err(|error| anyhow::anyhow!(error))?;
    let now = chrono::Utc::now().timestamp();
    if let Some(token) = cached_access_token(account, now, min_ttl_secs) {
        return Ok(token);
    }

    let refresh_token = account.refresh_token.as_deref().ok_or_else(|| {
        anyhow::anyhow!("Session expired or revoked. Run 'dw login' to re-authenticate.")
    })?;
    let client_id = account
        .oauth_client_id
        .as_deref()
        .unwrap_or(OAUTH_CLIENT_ID);
    let base_url = config::oauth_base_url(Some(account), &config, base_url_override);
    let token = match oauth::refresh_access_token(&base_url, client_id, refresh_token).await {
        Ok(token) => token,
        Err(dw_client::DwError::Api { ref error, .. }) if error == "invalid_grant" => {
            anyhow::bail!("Session expired or revoked. Run 'dw login' to re-authenticate.");
        }
        Err(error) => return Err(error).context("Could not refresh OAuth access token"),
    };
    if token.access_token.is_empty() {
        anyhow::bail!("OAuth server returned an empty access token while refreshing.");
    }

    let mut credentials = credentials;
    let (resolved_key, _) = config::resolve_account(Some(account_key), &config, &credentials)
        .map_err(|error| anyhow::anyhow!(error))?;
    let resolved_key = resolved_key.to_string();
    let expires_at = chrono::Utc::now()
        .timestamp()
        .saturating_add(token.expires_in);
    let account = credentials.accounts.get_mut(&resolved_key).ok_or_else(|| {
        anyhow::anyhow!("Account '{account_key}' disappeared while refreshing credentials.")
    })?;
    if let Some(refresh_token) = token.refresh_token {
        account.refresh_token = Some(refresh_token);
    }
    account.access_token_expires_at = Some(expires_at);
    let access_token = token.access_token;
    account.access_token = Some(access_token.clone());
    config::save_credentials(&credentials)?;
    Ok(access_token)
}

fn cached_access_token(account: &Account, now: i64, min_ttl_secs: i64) -> Option<String> {
    let token = account
        .access_token
        .as_ref()
        .filter(|token| !token.is_empty())?;
    let expires_at = account.access_token_expires_at?;
    (expires_at.saturating_sub(now) >= min_ttl_secs).then(|| token.clone())
}

#[cfg(unix)]
struct CredentialsLock(std::fs::File);

#[cfg(unix)]
impl CredentialsLock {
    fn acquire() -> anyhow::Result<Self> {
        use std::os::fd::AsRawFd;
        let path = config::ensure_config_dir()?.join("credentials.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if result != 0 {
            return Err(std::io::Error::last_os_error()).context("Could not lock credentials file");
        }
        Ok(Self(file))
    }
}

#[cfg(unix)]
impl Drop for CredentialsLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Windows has no flock fallback here; retain atomic writes and a clear no-op lock.
#[cfg(not(unix))]
struct CredentialsLock(std::fs::File);

#[cfg(not(unix))]
impl CredentialsLock {
    fn acquire() -> anyhow::Result<Self> {
        let path = config::ensure_config_dir()?.join("credentials.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self(file))
    }
}

/// Print one dynamic credential, with no status text on stdout.
pub async fn auth_token(
    account_override: Option<&str>,
    min_ttl_secs: i64,
    base_url_override: Option<&str>,
    api_key_override: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(api_key) = api_key_override.filter(|key| !key.is_empty()) {
        println!("{api_key}");
        return Ok(());
    }

    let config = config::load_config();
    let credentials = config::load_credentials();
    let (account_key, account) = config::resolve_account(account_override, &config, &credentials)
        .map_err(|error| anyhow::anyhow!(error))?;
    let account_key = account_key.to_string();
    if account.auth_mode.as_deref() == Some("oauth") {
        let token = ensure_valid_oauth_token(&account_key, min_ttl_secs, base_url_override).await?;
        println!("{token}");
        return Ok(());
    }

    let token = account
        .inference_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .or_else(|| (!account.api_key.is_empty()).then_some(account.api_key.as_str()))
        .ok_or_else(|| anyhow::anyhow!("Account '{account_key}' has no inference API key."))?
        .to_string();
    println!("{token}");
    Ok(())
}

/// Show account and expiry metadata without exposing credential material.
pub fn auth_status(account_override: Option<&str>, format: OutputFormat) -> anyhow::Result<()> {
    let config = config::load_config();
    let credentials = config::load_credentials();
    let (account_key, account) = config::resolve_account(account_override, &config, &credentials)
        .map_err(|error| anyhow::anyhow!(error))?;
    let mode = account.auth_mode.as_deref().unwrap_or("api_key");
    let now = chrono::Utc::now().timestamp();
    let remaining = account
        .access_token_expires_at
        .map(|expires_at| expires_at.saturating_sub(now));
    let expiry_status = match remaining {
        Some(seconds) if seconds <= 0 => "expired",
        Some(seconds) if seconds < 300 => "expires_soon",
        Some(_) => "valid",
        None if mode == "oauth" => "unknown",
        None => "not_applicable",
    };

    if format == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "account": account_key,
                "auth_mode": mode,
                "account_type": &account.account_type,
                "billing_org_id": &account.org_id,
                "billing_org_name": &account.org_name,
                "access_token_expires_at": account.access_token_expires_at,
                "access_token_status": expiry_status,
                "access_token_expires_in_seconds": remaining,
            }))?
        );
        return Ok(());
    }

    println!("Account:        {account_key}");
    println!("Auth mode:      {mode}");
    println!("Account type:   {}", account.account_type);
    println!(
        "Billing org:    {}",
        account
            .org_name
            .as_deref()
            .or(account.org_id.as_deref())
            .unwrap_or("personal")
    );
    if mode == "oauth" {
        let expiry = account
            .access_token_expires_at
            .map(format_timestamp)
            .unwrap_or_else(|| "unknown".to_string());
        println!("Access token:   {expiry_status} ({expiry})");
    }
    Ok(())
}

/// Handle `dw logout`, revoking OAuth refresh grants before local removal.
pub async fn logout(
    args: &LogoutArgs,
    config: &mut Config,
    credentials: &mut Credentials,
    base_url_override: Option<&str>,
) -> anyhow::Result<()> {
    if args.all {
        let accounts: Vec<_> = credentials
            .accounts
            .iter()
            .map(|(name, account)| (name.clone(), account.clone()))
            .collect();
        revoke_accounts(&accounts, config, base_url_override).await;
        credentials.accounts.clear();
        config.active_account = None;
        config::save_credentials(credentials)?;
        config::save_config(config)?;
        eprintln!("Logged out of all accounts. Local credentials removed.");
        return Ok(());
    }

    let requested_name = args
        .account
        .as_deref()
        .or(config.active_account.as_deref())
        .ok_or_else(|| anyhow::anyhow!("No active account to log out of."))?;
    let account_name = credentials
        .accounts
        .keys()
        .find(|key| key.eq_ignore_ascii_case(requested_name))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Account '{}' not found.", requested_name))?;
    let account = credentials.accounts[&account_name].clone();
    revoke_accounts(
        &[(account_name.clone(), account)],
        config,
        base_url_override,
    )
    .await;

    credentials.accounts.remove(&account_name);
    if config.active_account.as_deref() == Some(&account_name) {
        config.active_account = credentials.accounts.keys().next().cloned();
    }
    config::save_credentials(credentials)?;
    config::save_config(config)?;
    eprintln!(
        "Logged out of '{}'. Local credentials removed.",
        account_name
    );
    Ok(())
}

async fn revoke_accounts(
    accounts: &[(String, Account)],
    config: &Config,
    base_url_override: Option<&str>,
) {
    for (name, account) in accounts {
        let Some(refresh_token) = account.refresh_token.as_deref() else {
            continue;
        };
        let base_url = config::oauth_base_url(Some(account), config, base_url_override);
        let client_id = account
            .oauth_client_id
            .as_deref()
            .unwrap_or(OAUTH_CLIENT_ID);
        if let Err(error) =
            oauth::revoke_token(&base_url, client_id, refresh_token, "refresh_token").await
        {
            eprintln!(
                "Warning: could not revoke OAuth session for '{}': {}. Removing local credentials anyway.",
                name, error
            );
        }
    }
}

/// Handle `dw whoami`.
pub async fn whoami(client: &dw_client::DwClient) -> anyhow::Result<()> {
    let user = client.get_current_user().await?;
    println!(
        "User:    {} ({})",
        user.display_name.unwrap_or(user.username),
        user.email
    );
    println!("ID:      {}", user.id);
    if let Some(roles) = &user.roles {
        println!("Roles:   {}", roles.join(", "));
    }
    if let Some(balance) = user.credit_balance {
        println!("Credits: ${:.2}", balance);
    }
    if let Some(orgs) = &user.organizations
        && !orgs.is_empty()
    {
        println!("Orgs:");
        for org in orgs {
            let name = org
                .display_name
                .as_deref()
                .or(org.name.as_deref())
                .unwrap_or(&org.id);
            let role = org.role.as_deref().unwrap_or("member");
            println!("  - {} ({})", name, role);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_requires_exact_state_and_returns_code() {
        assert_eq!(
            parse_callback(
                "/callback?code=dwa_test&state=expected%20state",
                "expected state"
            )
            .unwrap(),
            "dwa_test"
        );
        let error = parse_callback("/callback?code=dwa_test&state=wrong", "expected")
            .unwrap_err()
            .to_string();
        assert!(error.contains("CSRF state mismatch"));
        assert!(parse_callback("/callback?code=dwa_test", "expected").is_err());
        assert!(parse_callback("/other?code=dwa_test&state=expected", "expected").is_err());
    }

    #[test]
    fn cached_token_requires_the_full_requested_ttl() {
        let now = 1_764_602_400;
        let account = Account {
            access_token: Some("eyJ.test.token".to_string()),
            access_token_expires_at: Some(now + 60),
            ..Default::default()
        };
        assert!(cached_access_token(&account, now, 60).is_some());
        assert!(cached_access_token(&account, now, 61).is_none());
        assert!(cached_access_token(&account, now + 61, 0).is_none());
    }

    #[test]
    fn organization_names_become_stable_account_slugs() {
        assert_eq!(slugify("Acme Corp"), "acme-corp");
        assert_eq!(slugify("  acme-corp  "), "acme-corp");
    }
}
