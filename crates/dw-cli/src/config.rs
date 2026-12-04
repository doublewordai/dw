use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const DEFAULT_ADMIN_URL: &str = "https://app.doubleword.ai";
static CREDENTIALS_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Global CLI configuration stored in ~/.dw/config.toml.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub active_account: Option<String>,
    #[serde(default = "default_output")]
    pub default_output: String,
    #[serde(default)]
    pub servers: Option<ServerConfig>,
    #[serde(default)]
    pub client: Option<ClientConfig>,
}

/// HTTP client settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// Request timeout in seconds. Default: 300 (5 minutes).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Connect timeout in seconds. Default: 10.
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Max retries on transient errors (network, 429, 5xx). Default: 1.
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    /// Polling interval in seconds for `watch` and `stream`. Default: 2. Minimum: 1.
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
}

impl ClientConfig {
    /// Get poll interval, clamped to at least 1 second.
    pub fn effective_poll_interval(&self) -> u64 {
        self.poll_interval_secs.max(1)
    }

    /// Get request timeout, clamped to at least 1 second (0 would mean instant timeout).
    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.max(1)
    }

    /// Get connect timeout, clamped to at least 1 second.
    pub fn effective_connect_timeout_secs(&self) -> u64 {
        self.connect_timeout_secs.max(1)
    }
}

fn default_timeout_secs() -> u64 {
    300
}
fn default_connect_timeout_secs() -> u64 {
    10
}
fn default_max_retries() -> u32 {
    1
}
fn default_poll_interval_secs() -> u64 {
    2
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            timeout_secs: default_timeout_secs(),
            connect_timeout_secs: default_connect_timeout_secs(),
            max_retries: default_max_retries(),
            poll_interval_secs: default_poll_interval_secs(),
        }
    }
}

fn default_output() -> String {
    "table".to_string()
}

/// Server URL overrides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_ai_url")]
    pub ai: String,
    #[serde(default = "default_admin_url")]
    pub admin: String,
}

fn default_ai_url() -> String {
    "https://api.doubleword.ai".to_string()
}

fn default_admin_url() -> String {
    DEFAULT_ADMIN_URL.to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            ai: default_ai_url(),
            admin: default_admin_url(),
        }
    }
}

/// Credentials stored in ~/.dw/credentials.toml.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(default)]
    pub accounts: BTreeMap<String, Account>,
}

impl Credentials {
    /// Mutate credentials using a fresh, exclusively locked snapshot.
    ///
    /// The lock is acquired before reading so a mutation can never write a
    /// startup-time snapshot over tokens rotated by another CLI process.
    pub fn update_locked<F, R>(f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut Credentials) -> anyhow::Result<R>,
    {
        let lock = CredentialsLock::acquire()?;
        Self::update_with_lock(&lock, f)
    }

    /// Re-read and mutate credentials while the caller retains an existing lock.
    /// This is used by OAuth flows that must hold the lock across an HTTP call.
    pub(crate) fn update_with_lock<F, R>(_lock: &CredentialsLock, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut Credentials) -> anyhow::Result<R>,
    {
        let mut fresh = Self::read_fresh()?;
        let result = f(&mut fresh)?;
        save_credentials(&fresh)?;
        Ok(result)
    }

    /// Read a fresh snapshot while holding the credentials lock.
    pub(crate) fn read_with_lock(_lock: &CredentialsLock) -> anyhow::Result<Self> {
        Self::read_fresh()
    }

    fn read_fresh() -> anyhow::Result<Self> {
        let path = config_dir().join("credentials.toml");
        match std::fs::read_to_string(&path) {
            Ok(contents) => toml::from_str(&contents)
                .map_err(|error| anyhow::anyhow!("Could not parse {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("Could not read {}", path.display())),
        }
    }
}

/// A stored account (personal or org-scoped).
///
/// Fields added for OAuth are optional/defaulted so credentials written by
/// older versions continue to load without migration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub email: String,
    /// Legacy single-key credential. Existing files used `inference_key` instead.
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub inference_key: Option<String>,
    #[serde(default)]
    pub inference_key_id: Option<String>,
    #[serde(default)]
    pub platform_key: Option<String>,
    #[serde(default)]
    pub platform_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// Access-token expiry as Unix epoch seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token_expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    /// OAuth/admin base URL used for refresh and revocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Optional per-account inference URL, primarily for development servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_base_url: Option<String>,
    #[serde(default)]
    pub org_id: Option<String>,
    /// "personal" or "organization"
    #[serde(default = "default_account_type")]
    pub account_type: String,
    /// Org display name (only for org accounts).
    #[serde(default)]
    pub org_name: Option<String>,
}

/// Descriptive alias for consumers that refer to the credentials schema type.
#[allow(dead_code)]
pub type AccountCredentials = Account;

fn default_account_type() -> String {
    "personal".to_string()
}

impl Account {
    /// Human-readable display name for this account.
    /// Priority: display_name → email prefix → provided key.
    /// May return empty only if all three sources are empty (malformed credentials).
    pub fn effective_display<'a>(&'a self, key: &'a str) -> &'a str {
        if !self.display_name.is_empty() {
            return &self.display_name;
        }
        // email.split('@').next() returns a slice of self.email — valid for 'a
        let prefix = self.email.split('@').next().unwrap_or("");
        if !prefix.is_empty() {
            return prefix;
        }
        key
    }
}

/// Check if an account is the same context (same user_id, same account type, same org).
pub fn is_same_context(a: &Account, b: &Account) -> bool {
    a.user_id == b.user_id && a.account_type == b.account_type && a.org_id == b.org_id
}

/// Get the DW config directory path.
pub fn config_dir() -> PathBuf {
    dirs::home_dir()
        .expect("Could not determine home directory")
        .join(".dw")
}

/// Ensure the config directory exists.
pub fn ensure_config_dir() -> std::io::Result<PathBuf> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Load config from ~/.dw/config.toml.
pub fn load_config() -> Config {
    let path = config_dir().join("config.toml");
    load_toml_file(&path).unwrap_or_default()
}

/// Save config to ~/.dw/config.toml.
pub fn save_config(config: &Config) -> std::io::Result<()> {
    let dir = ensure_config_dir()?;
    let path = dir.join("config.toml");
    let contents = toml::to_string_pretty(config)
        .map_err(|e| std::io::Error::other(format!("TOML serialize error: {e}")))?;
    std::fs::write(&path, contents)
}

/// Load credentials from ~/.dw/credentials.toml.
pub fn load_credentials() -> Credentials {
    let path = config_dir().join("credentials.toml");
    load_toml_file(&path).unwrap_or_default()
}

/// Save credentials atomically with owner-only permissions.
///
/// Readers either see the previous complete TOML document or the new one,
/// never a partially-written file while a rotated token is being persisted.
pub fn save_credentials(creds: &Credentials) -> std::io::Result<()> {
    let dir = ensure_config_dir()?;
    let path = dir.join("credentials.toml");
    let temp_path = dir.join(format!(
        ".credentials.toml.tmp.{}.{}",
        std::process::id(),
        CREDENTIALS_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let contents = toml::to_string_pretty(creds)
        .map_err(|e| std::io::Error::other(format!("TOML serialize error: {e}")))?;

    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, &path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Exclusive inter-process lock for credential read-modify-write operations.
pub(crate) struct CredentialsLock(std::fs::File);

impl CredentialsLock {
    pub(crate) fn acquire() -> anyhow::Result<Self> {
        let path = ensure_config_dir()?.join("credentials.lock");
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("Could not lock credentials file");
            }
        }
        Ok(Self(file))
    }
}

impl Drop for CredentialsLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
        #[cfg(not(unix))]
        {
            let _ = &self.0;
        }
    }
}

/// Resolve the active account from CLI flag, config, or error.
pub fn resolve_account<'a>(
    account_override: Option<&str>,
    config: &Config,
    credentials: &'a Credentials,
) -> Result<(&'a str, &'a Account), String> {
    let account_name = account_override
        .or(config.active_account.as_deref())
        .ok_or_else(|| {
            "No active account. Run `dw login` to authenticate or `dw account switch <name>` to select an account.".to_string()
        })?;

    // Find in credentials: try key match first, then display name match
    let (key, account) = credentials
        .accounts
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(account_name))
        .or_else(|| {
            let mut matches = credentials
                .accounts
                .iter()
                .filter(|(k, a)| a.effective_display(k).eq_ignore_ascii_case(account_name));
            let first = matches.next()?;
            // Ambiguous: multiple display name matches — return None to fall through to error
            if matches.next().is_some() {
                None
            } else {
                Some(first)
            }
        })
        .ok_or_else(|| {
            format!(
                "Account '{}' not found. Run `dw account list` to see available accounts.",
                account_name
            )
        })?;

    Ok((key, account))
}

/// Server URL overrides from CLI flags.
pub struct ServerOverrides<'a> {
    /// --server: sets both AI and Admin to the same URL.
    pub both: Option<&'a str>,
    /// --server-ai: override just the inference API URL.
    pub ai: Option<&'a str>,
    /// --server-admin: override just the admin API URL.
    pub admin: Option<&'a str>,
}

/// Build a DwClient from resolved account and config.
///
/// Priority for each URL: CLI flag > config.toml > default.
/// --server sets both; --server-ai / --server-admin override individually.
pub fn build_client(
    account: &Account,
    config: &Config,
    overrides: &ServerOverrides,
    token_provider: Option<std::sync::Arc<dyn dw_client::TokenProvider>>,
) -> Result<dw_client::DwClient, dw_client::DwError> {
    let servers = config.servers.as_ref().cloned().unwrap_or_default();

    // --server-ai > --server > config > default
    let ai_base_url = overrides
        .ai
        .or(overrides.both)
        .map(str::to_string)
        .or_else(|| account.ai_base_url.clone())
        .unwrap_or(servers.ai);

    // --server-admin > --server/--base-url > account > config > default
    let admin_base_url = overrides
        .admin
        .or(overrides.both)
        .map(str::to_string)
        .or_else(|| account.base_url.clone())
        .unwrap_or(servers.admin);

    let client_config = config.client.as_ref().cloned().unwrap_or_default();

    let mut builder = dw_client::DwClientConfig::builder()
        .ai_base_url(ai_base_url)
        .admin_base_url(admin_base_url)
        .timeout(std::time::Duration::from_secs(
            client_config.effective_timeout_secs(),
        ))
        .connect_timeout(std::time::Duration::from_secs(
            client_config.effective_connect_timeout_secs(),
        ))
        .max_retries(client_config.max_retries);

    if let Some(key) = account
        .inference_key
        .as_ref()
        .filter(|key| !key.is_empty())
        .or_else(|| (!account.api_key.is_empty()).then_some(&account.api_key))
    {
        builder = builder.inference_key(key.clone());
    }
    if let Some(ref key) = account.platform_key {
        builder = builder.platform_key(key.clone());
    }
    if let Some(provider) = token_provider {
        builder = builder.token_provider(provider);
    }

    dw_client::DwClient::new(builder.build())
}

/// Resolve the OAuth/admin base URL with the same precedence as client creation.
pub fn oauth_base_url(
    account: Option<&Account>,
    config: &Config,
    base_url_override: Option<&str>,
) -> String {
    base_url_override
        .map(str::to_string)
        .or_else(|| account.and_then(|a| a.base_url.clone()))
        .or_else(|| config.servers.as_ref().map(|s| s.admin.clone()))
        .unwrap_or_else(default_admin_url)
        .trim_end_matches('/')
        .to_string()
}

/// Resolve the server that owns an account's refresh token.
///
/// Refresh and revocation deliberately ignore CLI/environment URL overrides:
/// sending a stored refresh token to another host could disclose it.
pub fn account_oauth_base_url(account: &Account) -> String {
    account
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .unwrap_or(DEFAULT_ADMIN_URL)
        .trim_end_matches('/')
        .to_string()
}

fn load_toml_file<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let contents = std::fs::read_to_string(path).ok()?;
    match toml::from_str(&contents) {
        Ok(v) => Some(v),
        Err(e) => {
            eprintln!("Warning: could not parse {}: {}", path.display(), e);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_credentials_deserialize_without_oauth_fields() {
        let credentials: Credentials = toml::from_str(
            r#"
[accounts.default]
display_name = "Legacy"
user_id = "33333333-3333-3333-3333-333333333333"
email = "jane@example.com"
inference_key = "sk-legacy"
account_type = "personal"
"#,
        )
        .unwrap();
        let account = &credentials.accounts["default"];
        assert!(account.api_key.is_empty());
        assert_eq!(account.inference_key.as_deref(), Some("sk-legacy"));
        assert_eq!(account.auth_mode, None);
        assert_eq!(account.refresh_token, None);
        assert_eq!(account.access_token_expires_at, None);
    }

    #[test]
    fn access_token_expiry_round_trips() {
        let account: Account = toml::from_str(
            r#"
auth_mode = "oauth"
access_token = "eyJ.test.token"
access_token_expires_at = 1764603300
refresh_token = "dwr_test"
"#,
        )
        .unwrap();
        assert_eq!(account.access_token_expires_at, Some(1764603300));
        let encoded = toml::to_string(&account).unwrap();
        assert!(encoded.contains("access_token_expires_at = 1764603300"));
        assert!(!encoded.contains("platform_key ="));
    }

    #[test]
    fn large_pqc_ml_dsa_87_access_token_round_trips_in_credentials_toml() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"ML-DSA-87","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            r#"{"sub":"33333333-3333-3333-3333-333333333333","scope":"inference batches files models:read profile offline_access"}"#,
        );
        let sig = URL_SAFE_NO_PAD.encode(vec![0x5au8; 4627]);
        let pqc_jwt = format!("{header}.{payload}.{sig}");
        assert!(pqc_jwt.len() > 6300);

        let mut creds = Credentials::default();
        creds.accounts.insert(
            "default".to_string(),
            Account {
                display_name: "PQC User".to_string(),
                auth_mode: Some("oauth".to_string()),
                refresh_token: Some("dwr_compact_refresh_secret".to_string()),
                access_token: Some(pqc_jwt.clone()),
                access_token_expires_at: Some(1_900_000_000),
                account_type: "personal".to_string(),
                ..Default::default()
            },
        );

        let encoded = toml::to_string_pretty(&creds).unwrap();
        let decoded: Credentials = toml::from_str(&encoded).unwrap();
        assert_eq!(
            decoded.accounts["default"].access_token.as_deref(),
            Some(pqc_jwt.as_str())
        );
        assert_eq!(
            decoded.accounts["default"].refresh_token.as_deref(),
            Some("dwr_compact_refresh_secret")
        );
    }
}
