mod cli;
mod commands;
mod config;
mod jsonl;
mod output;

use clap::Parser;
use cli::{
    AccountCommands, AuthCommands, BatchCommands, Commands, ConfigCommands, ExampleCommands,
    FileCommands, ModelCommands, ProjectCommands, WebhookCommands,
};
use config::{ServerOverrides, build_client, load_config, load_credentials, resolve_account};
use output::OutputFormat;
use std::io::IsTerminal;
use std::sync::Arc;

#[tokio::main]
async fn main() {
    // Exit cleanly on broken pipe (e.g. `dw files list | head -1`)
    reset_sigpipe();
    dw_client::tls::install_pqc_crypto_provider();

    if let Err(e) = run().await {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

/// Reset SIGPIPE to default behaviour so broken pipes cause a clean exit
/// instead of a panic. Rust ignores SIGPIPE by default.
#[cfg(unix)]
fn reset_sigpipe() {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Refreshes OAuth access tokens in memory for long-running API clients.
struct OAuthTokenProvider {
    account_name: String,
    cached_token: tokio::sync::Mutex<Option<(String, i64)>>,
}

impl OAuthTokenProvider {
    fn new(account_name: String) -> Self {
        Self {
            account_name,
            cached_token: tokio::sync::Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for OAuthTokenProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OAuthTokenProvider")
            .field("account_name", &self.account_name)
            .finish_non_exhaustive()
    }
}

impl dw_client::TokenProvider for OAuthTokenProvider {
    fn bearer_token<'a>(
        &'a self,
        _surface: dw_client::ApiSurface,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, dw_client::DwError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let now = chrono::Utc::now().timestamp();
            let mut cached = self.cached_token.lock().await;
            if let Some((token, expires_at)) = cached.as_ref()
                && expires_at.saturating_sub(now) >= 60
            {
                return Ok(token.clone());
            }

            let refreshed = commands::auth::ensure_valid_oauth_token(&self.account_name, 60)
                .await
                .map_err(|error| match error.downcast::<dw_client::DwError>() {
                    Ok(dw_err) => dw_err,
                    Err(other) => dw_client::DwError::Config(other.to_string()),
                })?;
            let credentials = config::load_credentials();
            let account = credentials
                .accounts
                .get(&self.account_name)
                .ok_or_else(|| {
                    dw_client::DwError::Config(format!(
                        "OAuth account '{}' disappeared while loading its access token.",
                        self.account_name
                    ))
                })?;
            let expires_at = account.access_token_expires_at.ok_or_else(|| {
                dw_client::DwError::Config(format!(
                    "OAuth account '{}' has no access-token expiry.",
                    self.account_name
                ))
            })?;
            let access_token = account
                .access_token
                .clone()
                .filter(|token| !token.is_empty())
                .unwrap_or(refreshed);
            *cached = Some((access_token.clone(), expires_at));
            Ok(access_token)
        })
    }
}

/// Hint on first run when no accounts are stored.
fn maybe_show_welcome(credentials: &config::Credentials) {
    if !credentials.accounts.is_empty() {
        return;
    }
    if !std::io::stderr().is_terminal() {
        return;
    }
    eprintln!(
        "Not logged in. Run `dw login` to authenticate or `dw login --api-key <KEY>` for headless setup."
    );
}

async fn run() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();

    let mut config = load_config();
    let credentials = load_credentials();

    let format = cli.output.unwrap_or_else(OutputFormat::default_for_stdout);

    let api_key_override = cli.api_key.clone();
    let base_url_override = cli
        .base_url
        .as_deref()
        .or(cli.server_admin.as_deref())
        .or(cli.server.as_deref());
    let server_overrides = ServerOverrides {
        both: cli.base_url.as_deref().or(cli.server.as_deref()),
        ai: cli.server_ai.as_deref(),
        admin: cli.server_admin.as_deref(),
    };

    match cli.command {
        // --- Auth commands (don't require existing credentials) ---
        Commands::Login(args) => {
            commands::auth::login(
                &args,
                &mut config,
                api_key_override.as_deref(),
                base_url_override,
            )
            .await
        }
        Commands::Logout(args) => commands::auth::logout(&args, &mut config).await,
        Commands::Auth(subcmd) => match subcmd {
            AuthCommands::Token(args) => {
                commands::auth::auth_token(
                    cli.account.as_deref(),
                    args.min_ttl,
                    api_key_override.as_deref(),
                )
                .await
            }
            AuthCommands::Status => commands::auth::auth_status(cli.account.as_deref(), format),
        },
        Commands::Completions(args) => {
            use clap::CommandFactory;
            let mut cmd = cli::Cli::command();
            clap_complete::generate(args.shell, &mut cmd, "dw", &mut std::io::stdout());
            Ok(())
        }
        Commands::Update => commands::update::run().await,
        Commands::Project(subcmd) => match subcmd {
            ProjectCommands::Init {
                name,
                template,
                with_sdks,
            } => commands::project::init(name.as_deref(), template.as_deref(), &with_sdks),
            ProjectCommands::Setup => commands::project::setup(),
            ProjectCommands::Run { step, args } => {
                commands::project::run(
                    &step,
                    &args,
                    cli.account.as_deref(),
                    api_key_override.as_deref(),
                )
                .await
            }
            ProjectCommands::RunAll { from, r#continue } => {
                commands::project::run_all(
                    from,
                    r#continue,
                    cli.account.as_deref(),
                    api_key_override.as_deref(),
                )
                .await
            }
            ProjectCommands::Status => commands::project::status(),
            ProjectCommands::Clean => commands::project::clean(),
            ProjectCommands::Info => commands::project::info(),
        },
        Commands::Examples(subcmd) => match subcmd {
            ExampleCommands::List => {
                commands::examples::list();
                Ok(())
            }
            ExampleCommands::Clone { name, dir } => {
                commands::examples::clone_example(&name, dir.as_deref()).await
            }
        },

        // --- Config commands (local operations) ---
        Commands::Config(subcmd) => match subcmd {
            ConfigCommands::Show => {
                commands::config::show(&config);
                Ok(())
            }
            ConfigCommands::SetUrl { url } => commands::config::set_url(&mut config, &url),
            ConfigCommands::SetAiUrl { url } => commands::config::set_ai_url(&mut config, &url),
            ConfigCommands::SetAdminUrl { url } => {
                commands::config::set_admin_url(&mut config, &url)
            }
            ConfigCommands::ResetUrls => commands::config::reset_urls(&mut config),
        },

        // --- Local file commands (no auth needed) ---
        Commands::Files(ref subcmd) if subcmd.is_local() => match subcmd {
            FileCommands::Validate { path } => commands::files::validate(path),
            FileCommands::Prepare(args) => commands::files::prepare(args).await,
            FileCommands::Stats { path } => commands::files::stats(path, format),
            FileCommands::Sample {
                path,
                count,
                output_file,
            } => commands::files::sample(path, *count, output_file.as_deref()),
            FileCommands::Merge { paths, output_file } => {
                commands::files::merge(paths, output_file.as_deref())
            }
            FileCommands::Split {
                path,
                chunk_size,
                output_dir,
            } => commands::files::split(path, *chunk_size, output_dir.as_deref()),
            FileCommands::Diff { a, b } => commands::files::diff(a, b, format),
            _ => unreachable!(),
        },

        // --- Account commands (local operations) ---
        Commands::Account(subcmd) => match subcmd {
            AccountCommands::List => {
                commands::account::list(&config, &credentials, format);
                Ok(())
            }
            AccountCommands::Switch { name } => commands::account::switch(&name, &mut config),
            AccountCommands::Current => {
                commands::account::current(&config, &credentials);
                Ok(())
            }
            AccountCommands::Rename { current, new } => {
                commands::account::rename(&current, &new, &mut config)
            }
            AccountCommands::Remove { name } => commands::account::remove(&name, &mut config),
        },

        // --- Commands requiring authentication ---
        cmd => {
            if api_key_override.as_deref().is_none_or(str::is_empty) {
                maybe_show_welcome(&credentials);
            }
            let (account_name, mut account) =
                match resolve_account(cli.account.as_deref(), &config, &credentials) {
                    Ok((account_name, account)) => {
                        (Some(account_name.to_string()), account.clone())
                    }
                    Err(_)
                        if cli.account.is_none()
                            && api_key_override.as_deref().is_some_and(|k| !k.is_empty()) =>
                    {
                        (None, config::Account::default())
                    }
                    Err(e) => anyhow::bail!("{}", e),
                };
            let token_provider = (account.auth_mode.as_deref() == Some("oauth")
                && api_key_override.as_deref().is_none_or(str::is_empty))
            .then(|| {
                account_name.map(|name| {
                    Arc::new(OAuthTokenProvider::new(name)) as Arc<dyn dw_client::TokenProvider>
                })
            })
            .flatten();
            if let Some(api_key) = api_key_override.filter(|k| !k.is_empty()) {
                account.inference_key = Some(api_key.clone());
                account.platform_key = Some(api_key);
                if cli.account.is_none() {
                    account.user_id.clear();
                    account.account_type = "personal".to_string();
                    account.org_id = None;
                }
            }
            let client = build_client(&account, &config, &server_overrides, token_provider)?;
            let client_cfg = config.client.clone().unwrap_or_default();
            let poll_interval = client_cfg.effective_poll_interval();
            let max_retries = client_cfg.max_retries;

            match cmd {
                Commands::Whoami => commands::auth::whoami(&client).await,

                Commands::Models(subcmd) => match subcmd {
                    ModelCommands::List { r#type } => {
                        commands::models::list(&client, r#type.as_deref(), format).await
                    }
                    ModelCommands::Get { model } => {
                        commands::models::get(&client, &model, format).await
                    }
                },

                Commands::Files(subcmd) => match subcmd {
                    FileCommands::Upload(args) => {
                        commands::files::upload(&client, &args, format).await
                    }
                    FileCommands::List {
                        limit,
                        after,
                        all,
                        purpose,
                    } => {
                        commands::files::list(
                            &client,
                            limit,
                            after.as_deref(),
                            all,
                            &purpose,
                            format,
                        )
                        .await
                    }
                    FileCommands::Get { id } => commands::files::get(&client, &id, format).await,
                    FileCommands::Delete { id, yes } => {
                        commands::files::delete(&client, &id, yes).await
                    }
                    FileCommands::Content { id, output_file } => {
                        commands::files::content(&client, &id, output_file.as_deref()).await
                    }
                    FileCommands::CostEstimate {
                        id,
                        completion_window,
                    } => {
                        commands::files::cost_estimate(
                            &client,
                            &id,
                            completion_window.as_deref(),
                            format,
                        )
                        .await
                    }
                    // Local file commands handled in pre-auth branch via is_local()
                    _ => unreachable!("local file commands handled before auth"),
                },

                Commands::Batches(subcmd) => match subcmd {
                    BatchCommands::Create(args) => {
                        commands::batches::create(&client, &args, format).await
                    }
                    BatchCommands::List {
                        limit,
                        after,
                        all,
                        active_first,
                    } => {
                        commands::batches::list(
                            &client,
                            limit,
                            after.as_deref(),
                            all,
                            active_first,
                            format,
                        )
                        .await
                    }
                    BatchCommands::Get { id } => commands::batches::get(&client, &id, format).await,
                    BatchCommands::Cancel { id, yes } => {
                        commands::batches::cancel(&client, &id, yes).await
                    }
                    BatchCommands::Retry { id } => {
                        commands::batches::retry(&client, &id, format).await
                    }
                    BatchCommands::Results {
                        ids,
                        output_file,
                        from_file,
                    } => {
                        commands::batches::results(
                            &client,
                            &ids,
                            from_file.as_deref(),
                            output_file.as_deref(),
                        )
                        .await
                    }
                    BatchCommands::Run(args) => {
                        commands::batches::run(&client, &args, format, poll_interval, max_retries)
                            .await
                    }
                    BatchCommands::Watch { ids } => {
                        commands::batches::watch_batches(&client, &ids, poll_interval, max_retries)
                            .await
                    }
                    BatchCommands::Analytics { ids, from_file } => {
                        commands::batches::analytics(&client, &ids, from_file.as_deref(), format)
                            .await
                    }
                },

                Commands::Stream(args) => {
                    commands::stream::run(&client, &args, poll_interval, max_retries).await
                }

                Commands::Realtime(args) => commands::realtime::run(&client, &args).await,

                Commands::Usage(args) => commands::usage::run(&client, &args, format).await,

                Commands::Requests(args) => {
                    commands::usage::list_requests(&client, &args, format).await
                }

                Commands::Webhooks(subcmd) => match subcmd {
                    WebhookCommands::Create {
                        url,
                        events,
                        description,
                    } => {
                        commands::webhooks::create(
                            &client,
                            &account,
                            &url,
                            events.as_deref(),
                            description.as_deref(),
                            format,
                        )
                        .await
                    }
                    WebhookCommands::List => {
                        commands::webhooks::list(&client, &account, format).await
                    }
                    WebhookCommands::Delete { id, yes } => {
                        commands::webhooks::delete(&client, &account, &id, yes).await
                    }
                    WebhookCommands::RotateSecret { id } => {
                        commands::webhooks::rotate_secret(&client, &account, &id).await
                    }
                },

                // These are handled above and won't reach here
                Commands::Login(_)
                | Commands::Logout(_)
                | Commands::Auth(_)
                | Commands::Account(_)
                | Commands::Config(_)
                | Commands::Examples(_)
                | Commands::Completions(_)
                | Commands::Update
                | Commands::Project(_) => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dw_client::TokenProvider as _;
    use std::path::Path;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct HomeGuard(Option<std::ffi::OsString>);

    impl HomeGuard {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("HOME");
            // SAFETY: this unit test is the only test in the binary that changes
            // process-wide credential lookup, and the guard restores it on drop.
            unsafe { std::env::set_var("HOME", path) };
            Self(previous)
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            // SAFETY: restores the environment mutation made by `HomeGuard::set`.
            unsafe {
                if let Some(previous) = self.0.as_ref() {
                    std::env::set_var("HOME", previous);
                } else {
                    std::env::remove_var("HOME");
                }
            }
        }
    }

    #[tokio::test]
    async fn oauth_token_provider_preserves_transient_refresh_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
                "error": "temporarily_unavailable",
                "error_description": "token service is temporarily unavailable"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let home = tempfile::TempDir::new().unwrap();
        let _home_guard = HomeGuard::set(home.path());
        let config_dir = home.path().join(".dw");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            "active_account = \"default\"\ndefault_output = \"table\"\n",
        )
        .unwrap();
        std::fs::write(
            config_dir.join("credentials.toml"),
            format!(
                r#"[accounts.default]
display_name = "Jane Example"
auth_mode = "oauth"
refresh_token = "dwr_transient"
access_token = "eyJ.expired.transient"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal"
"#,
                server.uri()
            ),
        )
        .unwrap();

        let provider = OAuthTokenProvider::new("default".to_string());
        let error = provider
            .bearer_token(dw_client::ApiSurface::Ai)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, dw_client::DwError::Api { status: 503, .. }),
            "expected the original 503 response, got {error:?}"
        );
        assert!(
            error.is_transient(),
            "503 refresh errors must stay retryable"
        );
        server.verify().await;
    }
}
