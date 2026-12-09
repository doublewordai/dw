use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use wiremock::matchers::{body_string, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const USER_ID: &str = "33333333-3333-3333-3333-333333333333";
const ORG_ID: &str = "11111111-1111-1111-1111-111111111111";

#[derive(Debug, Default)]
struct RecordingTokenProvider {
    surfaces: Mutex<Vec<dw_client::ApiSurface>>,
}

impl dw_client::TokenProvider for RecordingTokenProvider {
    fn bearer_token<'a>(
        &'a self,
        surface: dw_client::ApiSurface,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, dw_client::DwError>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.surfaces.lock().unwrap().push(surface);
            Ok(match surface {
                dw_client::ApiSurface::Ai => "test-ai-token",
                dw_client::ApiSurface::Admin => "test-admin-token",
            }
            .to_string())
        })
    }
}

async fn loopback_get(url: impl reqwest::IntoUrl) -> reqwest::Response {
    dw_client::tls::client_builder()
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap()
}

fn dw_command(home: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_dw"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .env_remove("DW_API_KEY")
        .env_remove("DW_BASE_URL");
    command
}

fn write_account(home: &Path, account_toml: &str) {
    let directory = home.join(".dw");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("config.toml"),
        "active_account = \"default\"\ndefault_output = \"table\"\n",
    )
    .unwrap();
    std::fs::write(
        directory.join("credentials.toml"),
        format!("[accounts.default]\n{account_toml}\n"),
    )
    .unwrap();
}

fn token_json(access_token: &str, refresh_token: &str) -> serde_json::Value {
    serde_json::json!({
        "access_token": access_token,
        "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
        "token_type": "Bearer",
        "expires_in": 900,
        "refresh_token": refresh_token,
        "scope": "inference batches files models:read profile offline_access",
        "org_id": USER_ID
    })
}

async fn mount_profile(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/admin/api/v1/users/current"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": USER_ID,
            "username": "jane",
            "email": "jane@example.com",
            "display_name": "Jane Example"
        })))
        .expect(1)
        .mount(server)
        .await;
}

async fn output_with_timeout(
    command: &mut tokio::process::Command,
    seconds: u64,
) -> std::process::Output {
    tokio::time::timeout(Duration::from_secs(seconds), command.output())
        .await
        .expect("dw command timed out")
        .expect("could not run dw")
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "dw failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_login_completes_pkce_and_saves_oauth_account() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.browser.access", "dwr_browser")),
        )
        .expect(1)
        .mount(&server)
        .await;
    mount_profile(&server).await;

    let home = TempDir::new().unwrap();
    let mut child = dw_command(home.path());
    child
        .args(["login", "--no-browser", "--org", "acme-corp", "--base-url"])
        .arg(server.uri())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = child.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stderr).lines();

    let authorize_url = loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("timed out waiting for authorization URL")
            .unwrap()
            .expect("dw exited before printing authorization URL");
        let candidate = line.trim();
        if candidate.starts_with("http") && candidate.contains("/oauth/authorize?") {
            break candidate.to_string();
        }
    };
    let authorize_url = url::Url::parse(&authorize_url).unwrap();
    let query: HashMap<String, String> = authorize_url.query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "dw-cli");
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["scope"],
        "inference batches files models:read profile offline_access"
    );
    assert_eq!(query["code_challenge"].len(), 43);
    assert_eq!(query["org"], "acme-corp");

    let callback_url = format!(
        "{}?code=dwa_browser&state={}",
        query["redirect_uri"],
        urlencoding::encode(&query["state"])
    );
    let response = loopback_get(callback_url).await;
    assert_eq!(response.status(), 200);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("login did not finish")
        .unwrap();
    let mut stdout = String::new();
    use tokio::io::AsyncReadExt;
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .await
        .unwrap();
    assert!(
        status.success(),
        "login stderr: {:?}",
        lines.next_line().await
    );
    assert!(stdout.is_empty());

    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("auth_mode = \"oauth\""));
    assert!(credentials.contains("access_token = \"eyJ.browser.access\""));
    assert!(credentials.contains("refresh_token = \"dwr_browser\""));
    assert!(credentials.contains("oauth_client_id = \"dw-cli\""));
    assert!(credentials.contains(&format!("base_url = \"{}\"", server.uri())));

    let requests = server.received_requests().await.unwrap();
    let token_request = requests
        .iter()
        .find(|request| request.url.path() == "/oauth/token")
        .unwrap();
    let form: HashMap<String, String> = url::form_urlencoded::parse(&token_request.body)
        .into_owned()
        .collect();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["code"], "dwa_browser");
    assert_eq!(form["redirect_uri"], query["redirect_uri"]);
    assert_eq!(form["code_verifier"].len(), 43);
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
        query["code_challenge"]
    );
    server.verify().await;
}

#[tokio::test]
async fn device_login_handles_pending_slow_down_and_success() {
    let server = MockServer::start().await;
    for response in [
        ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": "authorization_pending"
        })),
        ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": "slow_down"
        })),
        ResponseTemplate::new(200).set_body_json(token_json("eyJ.device.access", "dwr_device")),
    ]
    .into_iter()
    {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(response)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/oauth/device/code"))
        .and(body_string(
            "client_id=dw-cli&scope=inference+batches+files+models%3Aread+profile+offline_access",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "device_code": "dwd_device",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://app.doubleword.ai/oauth/device",
            "verification_uri_complete": "https://app.doubleword.ai/oauth/device?user_code=ABCD-EFGH",
            "expires_in": 30,
            "interval": 0
        })))
        .expect(1)
        .mount(&server)
        .await;
    mount_profile(&server).await;

    let home = TempDir::new().unwrap();
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["login", "--device", "--no-browser", "--base-url"])
            .arg(server.uri()),
        15,
    )
    .await;
    assert_success(&output);
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ABCD-EFGH"));
    assert!(stderr.contains("user_code=ABCD-EFGH"));
    assert!(stderr.contains("next interval: 5s"));

    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("access_token = \"eyJ.device.access\""));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/oauth/token")
            .count(),
        3
    );
    server.verify().await;
}

#[tokio::test]
async fn auth_token_cached_fast_path_and_status_are_machine_safe() {
    let home = TempDir::new().unwrap();
    let expires_at = chrono::Utc::now().timestamp() + 3600;
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Acme Corp"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_cached"
access_token = "eyJ.cached.access"
access_token_expires_at = {expires_at}
oauth_client_id = "dw-cli"
base_url = "http://127.0.0.1:9"
org_id = "{ORG_ID}"
org_name = "Acme Corp"
account_type = "organization""#
        ),
    );

    let output = output_with_timeout(
        dw_command(home.path()).args(["auth", "token", "--base-url", "http://127.0.0.1:9"]),
        5,
    )
    .await;
    assert_success(&output);
    assert_eq!(output.stdout, b"eyJ.cached.access\n");
    assert!(output.stderr.is_empty());

    let status = output_with_timeout(
        dw_command(home.path()).args(["auth", "status", "--output", "json"]),
        5,
    )
    .await;
    assert_success(&status);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["account"], "default");
    assert_eq!(status["auth_mode"], "oauth");
    assert_eq!(status["billing_org_id"], ORG_ID);
    assert_eq!(status["access_token_expires_at"], expires_at);
    assert!(status.get("access_token").is_none());
}

#[tokio::test]
async fn auth_token_returns_environment_and_legacy_keys_without_network() {
    let home = TempDir::new().unwrap();
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["auth", "token"])
            .env("DW_API_KEY", "sk-environment"),
        5,
    )
    .await;
    assert_success(&output);
    assert_eq!(output.stdout, b"sk-environment\n");

    write_account(
        home.path(),
        r#"display_name = "Legacy"
inference_key = "sk-legacy"
account_type = "personal""#,
    );
    let output = output_with_timeout(dw_command(home.path()).args(["auth", "token"]), 5).await;
    assert_success(&output);
    assert_eq!(output.stdout, b"sk-legacy\n");
}

#[tokio::test]
async fn concurrent_auth_token_processes_rotate_only_once_and_persist_tokens() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_single_use",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.refreshed.access", "dwr_rotated")),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": "invalid_grant",
            "error_description": "single-use refresh token already consumed"
        })))
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_single_use"
access_token = "eyJ.expired.access"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );

    let mut children = Vec::new();
    for _ in 0..8 {
        let mut child = dw_command(home.path());
        child
            .args(["auth", "token", "--min-ttl", "60", "--base-url"])
            .arg(server.uri())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        children.push(child.spawn().unwrap());
    }
    for child in children {
        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .expect("concurrent dw auth token timed out")
            .unwrap();
        assert_success(&output);
        assert_eq!(output.stdout, b"eyJ.refreshed.access\n");
        assert!(output.stderr.is_empty());
    }

    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("access_token = \"eyJ.refreshed.access\""));
    assert!(credentials.contains("refresh_token = \"dwr_rotated\""));
    assert!(!credentials.contains("dwr_single_use"));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/oauth/token")
            .count(),
        1
    );
    server.verify().await;
}

#[tokio::test]
async fn device_login_rejects_an_organization_slug() {
    let server = MockServer::start().await;
    let home = TempDir::new().unwrap();
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["login", "--device", "--org", "acme-corp", "--base-url"])
            .arg(server.uri()),
        5,
    )
    .await;

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--device"), "unexpected stderr: {stderr}");
    assert!(stderr.contains("--org"), "unexpected stderr: {stderr}");
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "conflicting flags must be rejected before any OAuth network traffic"
    );
}

#[tokio::test]
async fn standalone_token_provider_supports_all_methods_and_both_surfaces() {
    let server = MockServer::start().await;
    let provider = Arc::new(RecordingTokenProvider::default());
    let client = dw_client::DwClient::new(
        dw_client::DwClientConfig::builder()
            .ai_base_url(server.uri())
            .admin_base_url(server.uri())
            .token_provider(provider.clone())
            .max_retries(0)
            .build(),
    )
    .unwrap();

    let mut expected_surfaces = Vec::new();
    for (surface, surface_name) in [
        (dw_client::ApiSurface::Ai, "ai"),
        (dw_client::ApiSurface::Admin, "admin"),
    ] {
        let token = match surface {
            dw_client::ApiSurface::Ai => "test-ai-token",
            dw_client::ApiSurface::Admin => "test-admin-token",
        };
        for (http_method, method_name) in [
            ("GET", "get"),
            ("POST", "post"),
            ("DELETE", "delete"),
            ("PATCH", "patch"),
        ] {
            let request_path = format!("/standalone/{surface_name}/{method_name}");
            Mock::given(method(http_method))
                .and(path(request_path.clone()))
                .and(wiremock::matchers::header(
                    "authorization",
                    format!("Bearer {token}"),
                ))
                .respond_with(ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;

            let request = match http_method {
                "GET" => client.get(surface, &request_path),
                "POST" => client.post(surface, &request_path),
                "DELETE" => client.delete(surface, &request_path),
                "PATCH" => client.patch(surface, &request_path),
                _ => unreachable!(),
            }
            .expect("a token provider must not require a static key");
            let response = client.send_raw(request).await.unwrap();
            assert_eq!(response.status(), 204);
            expected_surfaces.push(surface);
        }
    }

    assert_eq!(
        provider.surfaces.lock().unwrap().as_slice(),
        expected_surfaces.as_slice()
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 8);
    server.verify().await;
}

#[tokio::test]
async fn normal_command_automatically_refreshes_and_uses_fresh_jwt() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.command.access", "dwr_command_rotated")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/api/v1/users/current"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.command.access",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": USER_ID,
            "username": "jane",
            "email": "jane@example.com",
            "display_name": "Jane Example"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_command"
access_token = "eyJ.expired.command"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["whoami", "--base-url"])
            .arg(server.uri()),
        5,
    )
    .await;
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("jane@example.com"));
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("refresh_token = \"dwr_command_rotated\""));
    server.verify().await;
}

#[tokio::test]
async fn long_lived_client_refreshes_an_expiring_token_before_the_next_request() {
    let server = MockServer::start().await;
    let mut first_token = token_json("eyJ.dynamic.first", "dwr_dynamic_second");
    first_token["expires_in"] = serde_json::json!(61);
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_dynamic_initial",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(first_token))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_dynamic_second",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.dynamic.second", "dwr_dynamic_final")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/batch_dynamic"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.dynamic.first",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "id": "batch_dynamic",
                    "object": "batch",
                    "endpoint": "/v1/chat/completions",
                    "input_file_id": "file_input",
                    "completion_window": "24h",
                    "status": "completed",
                    "output_file_id": "file_dynamic",
                    "created_at": 1
                }))
                // Let the 61-second token enter its 60-second refresh window.
                .set_delay(Duration::from_millis(2100)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files/file_dynamic/content"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.dynamic.second",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"result\":\"ok\"}\n"))
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    let expires_at = chrono::Utc::now().timestamp() + 30;
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
auth_mode = "oauth"
refresh_token = "dwr_dynamic_initial"
access_token = "eyJ.dynamic.initial"
access_token_expires_at = {expires_at}
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["batches", "results", "batch_dynamic", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;

    assert_success(&output);
    assert_eq!(output.stdout, b"{\"result\":\"ok\"}\n");
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("access_token = \"eyJ.dynamic.second\""));
    assert!(credentials.contains("refresh_token = \"dwr_dynamic_final\""));
    server.verify().await;
}

#[tokio::test]
async fn invalid_grant_is_actionable_and_never_writes_stdout() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": "invalid_grant",
            "error_description": "grant revoked"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
auth_mode = "oauth"
refresh_token = "dwr_revoked"
access_token = "eyJ.expired.access"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["auth", "token", "--base-url"])
            .arg(server.uri()),
        5,
    )
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Session expired or revoked. Run 'dw login' to re-authenticate.")
    );
    server.verify().await;
}

#[tokio::test]
async fn logout_revokes_refresh_grant_before_removing_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .and(body_string(
            "client_id=dw-cli&token=dwr_logout&token_type_hint=refresh_token",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
auth_mode = "oauth"
refresh_token = "dwr_logout"
access_token = "eyJ.logout.access"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["logout", "--base-url"])
            .arg(server.uri()),
        5,
    )
    .await;
    assert_success(&output);
    assert!(output.stdout.is_empty());
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(!credentials.contains("dwr_logout"));
    assert!(!credentials.contains("accounts.default"));
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_listener_ignores_idle_and_wrong_state_requests() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(token_json("eyJ.noise.access", "dwr_noise")),
        )
        .expect(1)
        .mount(&server)
        .await;
    mount_profile(&server).await;

    let home = TempDir::new().unwrap();
    let mut command = dw_command(home.path());
    command
        .args(["login", "--no-browser", "--base-url"])
        .arg(server.uri())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let authorize_url = loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("timed out waiting for authorization URL")
            .unwrap()
            .expect("dw exited before printing authorization URL");
        let candidate = line.trim();
        if candidate.starts_with("http") && candidate.contains("/oauth/authorize?") {
            break candidate.to_string();
        }
    };
    let authorize_url = url::Url::parse(&authorize_url).unwrap();
    let query: HashMap<String, String> = authorize_url.query_pairs().into_owned().collect();
    let redirect_url = url::Url::parse(&query["redirect_uri"]).unwrap();

    // Keep a connection open without writing an HTTP request. The listener
    // must time it out and continue accepting rather than hanging or exiting.
    let _idle = tokio::net::TcpStream::connect((
        redirect_url.host_str().unwrap(),
        redirect_url.port().unwrap(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let wrong_state = format!(
        "{}?error=access_denied&error_description=attacker&state=wrong-state",
        query["redirect_uri"]
    );
    let response = tokio::time::timeout(Duration::from_secs(10), loopback_get(wrong_state))
        .await
        .expect("wrong-state callback was not handled after the idle connection");
    assert_eq!(response.status(), 400);

    let favicon = format!(
        "http://{}:{}/favicon.ico",
        redirect_url.host_str().unwrap(),
        redirect_url.port().unwrap()
    );
    assert_eq!(loopback_get(favicon).await.status(), 400);

    let callback_url = format!(
        "{}?code=dwa_after_noise&state={}",
        query["redirect_uri"],
        urlencoding::encode(&query["state"])
    );
    assert_eq!(loopback_get(callback_url).await.status(), 200);
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("login did not finish after the valid callback")
        .unwrap();
    assert_success(&output);
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("access_token = \"eyJ.noise.access\""));
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn callback_succeeds_when_the_browser_drops_the_socket() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.dropped.access", "dwr_dropped")),
        )
        .expect(1)
        .mount(&server)
        .await;
    mount_profile(&server).await;

    let home = TempDir::new().unwrap();
    let mut command = dw_command(home.path());
    command
        .args(["login", "--no-browser", "--base-url"])
        .arg(server.uri())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let authorize_url = loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("timed out waiting for authorization URL")
            .unwrap()
            .expect("dw exited before printing authorization URL");
        let candidate = line.trim();
        if candidate.starts_with("http") && candidate.contains("/oauth/authorize?") {
            break candidate.to_string();
        }
    };
    let authorize_url = url::Url::parse(&authorize_url).unwrap();
    let query: HashMap<String, String> = authorize_url.query_pairs().into_owned().collect();
    let redirect_url = url::Url::parse(&query["redirect_uri"]).unwrap();
    let callback_target = format!(
        "/callback?code=dwa_dropped&state={}",
        urlencoding::encode(&query["state"])
    );

    use tokio::io::AsyncWriteExt;
    let mut stream = tokio::net::TcpStream::connect((
        redirect_url.host_str().unwrap(),
        redirect_url.port().unwrap(),
    ))
    .await
    .unwrap();
    stream
        .write_all(
            format!(
                "GET {callback_target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                redirect_url.host_str().unwrap()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    // Half-close the request and immediately drop our side instead of waiting
    // for the HTML success page. Login must still exchange the valid code.
    stream.shutdown().await.unwrap();
    drop(stream);

    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("login did not finish after the callback socket closed")
        .unwrap();
    assert_success(&output);
    assert!(output.stdout.is_empty());
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("access_token = \"eyJ.dropped.access\""));
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn account_rename_waits_for_rotation_and_preserves_new_refresh_token() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_before_rename",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.rename.access", "dwr_after_rename"))
                .set_delay(Duration::from_millis(1200)),
        )
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_before_rename"
access_token = "eyJ.expired.access"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );

    let mut token_command = dw_command(home.path());
    token_command
        .args(["auth", "token", "--base-url"])
        .arg(server.uri())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let token = token_command.spawn().unwrap();

    let request_started = tokio::time::Instant::now();
    loop {
        let saw_refresh = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|request| request.url.path() == "/oauth/token");
        if saw_refresh {
            break;
        }
        assert!(
            request_started.elapsed() < Duration::from_secs(3),
            "refresh request did not reach the OAuth server"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut rename_command = dw_command(home.path());
    rename_command
        .args(["account", "rename", "default", "renamed"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let rename = rename_command.spawn().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (token, rename) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(token.wait_with_output(), rename.wait_with_output())
    })
    .await
    .expect("token rotation and account rename timed out");
    let token = token.unwrap();
    let rename = rename.unwrap();
    assert_success(&token);
    assert_eq!(token.stdout, b"eyJ.rename.access\n");
    assert_success(&rename);

    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("[accounts.renamed]"));
    assert!(credentials.contains("refresh_token = \"dwr_after_rename\""));
    assert!(!credentials.contains("dwr_before_rename"));
    let config = std::fs::read_to_string(home.path().join(".dw/config.toml")).unwrap();
    assert!(config.contains("active_account = \"renamed\""));
    server.verify().await;
}

#[tokio::test]
async fn refresh_and_revoke_ignore_environment_base_url_override() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_pinned",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.pinned.access", "dwr_pinned_rotated")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .and(body_string(
            "client_id=dw-cli&token=dwr_pinned_rotated&token_type_hint=refresh_token",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
auth_mode = "oauth"
refresh_token = "dwr_pinned"
access_token = "eyJ.expired.access"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );
    let output = output_with_timeout(
        dw_command(home.path())
            .args(["auth", "token"])
            .env("DW_BASE_URL", "http://127.0.0.1:9"),
        5,
    )
    .await;
    assert_success(&output);
    assert_eq!(output.stdout, b"eyJ.pinned.access\n");

    let output = output_with_timeout(
        dw_command(home.path())
            .args(["logout"])
            .env("DW_BASE_URL", "http://127.0.0.1:9"),
        5,
    )
    .await;
    assert_success(&output);
    server.verify().await;
}

#[tokio::test]
async fn project_run_refreshes_oauth_and_honors_explicit_api_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_project",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.project.access", "dwr_project_rotated")),
        )
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
auth_mode = "oauth"
refresh_token = "dwr_project"
access_token = "eyJ.almost_expired.project"
access_token_expires_at = {}
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            chrono::Utc::now().timestamp() + 300,
            server.uri()
        ),
    );
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("dw.toml"),
        "[steps.capture]\nrun = \"printf '%s' \\\"$DOUBLEWORD_API_KEY\\\" > project-token.txt\"\n",
    )
    .unwrap();

    let output = output_with_timeout(
        dw_command(home.path())
            .args(["project", "run", "capture"])
            .current_dir(project.path())
            .env("DW_BASE_URL", "http://127.0.0.1:9"),
        5,
    )
    .await;
    assert_success(&output);
    assert_eq!(
        std::fs::read_to_string(project.path().join("project-token.txt")).unwrap(),
        "eyJ.project.access"
    );
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("refresh_token = \"dwr_project_rotated\""));

    let output = output_with_timeout(
        dw_command(home.path())
            .args(["project", "run", "capture"])
            .current_dir(project.path())
            .env("DW_API_KEY", "sk-explicit-project"),
        5,
    )
    .await;
    assert_success(&output);
    assert_eq!(
        std::fs::read_to_string(project.path().join("project-token.txt")).unwrap(),
        "sk-explicit-project"
    );
    server.verify().await;
}

#[tokio::test]
async fn large_pqc_ml_dsa_87_jwt_works_across_refresh_cache_auth_token_and_bearer_headers() {
    let server = MockServer::start().await;
    let header_b64 = URL_SAFE_NO_PAD.encode(r#"{"alg":"ML-DSA-87","typ":"JWT","kid":"dw-pqc-1"}"#);
    let payload_b64 = URL_SAFE_NO_PAD.encode(format!(
        r#"{{"sub":"{USER_ID}","org_id":"{ORG_ID}","scope":"inference batches files models:read profile offline_access"}}"#
    ));
    // 4,627-byte ML-DSA-87 signature -> ~6.5 KiB total JWT.
    let sig_b64 = URL_SAFE_NO_PAD.encode(vec![0x7bu8; 4627]);
    let pqc_access_token = format!("{header_b64}.{payload_b64}.{sig_b64}");
    assert!(pqc_access_token.len() > 6400);

    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_pqc_initial",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json(&pqc_access_token, "dwr_pqc_rotated")),
        )
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/admin/api/v1/users/current"))
        .and(wiremock::matchers::header(
            "authorization",
            format!("Bearer {pqc_access_token}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": USER_ID,
            "username": "jane",
            "email": "jane@example.com",
            "display_name": "Jane Example"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_pqc_initial"
access_token = "eyJ.expired"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );

    // 1. Refresh mints & persists the ~6.5 KiB ML-DSA-87 JWT cleanly.
    let refreshed = output_with_timeout(dw_command(home.path()).args(["auth", "token"]), 10).await;
    assert_success(&refreshed);
    assert_eq!(
        String::from_utf8(refreshed.stdout).unwrap(),
        format!("{pqc_access_token}\n")
    );

    // 2. Subsequent `dw auth token` serves the cached ~6.5 KiB JWT without hitting `/oauth/token`.
    let cached = output_with_timeout(dw_command(home.path()).args(["auth", "token"]), 10).await;
    assert_success(&cached);
    assert_eq!(
        String::from_utf8(cached.stdout).unwrap(),
        format!("{pqc_access_token}\n")
    );

    // 3. `dw whoami` sends the full ~6.5 KiB `Authorization: Bearer ...` header cleanly.
    let whoami = output_with_timeout(
        dw_command(home.path())
            .args(["whoami", "--server-admin"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&whoami);
    assert!(String::from_utf8_lossy(&whoami.stdout).contains("Jane Example"));

    server.verify().await;
}

#[tokio::test]
async fn keys_subcommand_is_rejected_as_unrecognized() {
    let home = TempDir::new().unwrap();
    for args in [
        &["keys"][..],
        &["keys", "list"][..],
        &["keys", "create", "--name", "ci"][..],
        &["keys", "delete", "123", "--yes"][..],
    ] {
        let output = output_with_timeout(dw_command(home.path()).args(args), 5).await;
        assert!(
            !output.status.success(),
            "expected `dw {:?}` to fail as unrecognized",
            args
        );
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("unrecognized subcommand 'keys'"),
            "unexpected stderr for {:?}: {stderr}",
            args
        );
    }
}

#[tokio::test]
async fn usage_works_for_personal_and_org_oauth_accounts_with_refresh() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_usage_personal",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_json(
            "eyJ.usage.personal",
            "dwr_usage_personal_rotated",
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/api/v1/usage"))
        .and(wiremock::matchers::query_param(
            "start_date",
            "2026-03-01T00:00:00Z",
        ))
        .and(wiremock::matchers::query_param(
            "end_date",
            "2026-03-31T00:00:00Z",
        ))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.usage.personal",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_input_tokens": 12500,
            "total_output_tokens": 3400,
            "total_request_count": 42,
            "total_batch_count": 3,
            "avg_requests_per_batch": 14.0,
            "total_cost": "0.123450000",
            "estimated_realtime_cost": "0.246900000",
            "by_model": [{
                "model": "Qwen3-30B",
                "input_tokens": 12500,
                "output_tokens": 3400,
                "cost": "0.123450000",
                "request_count": 42
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut org_token = token_json("eyJ.usage.org", "dwr_usage_org_rotated");
    org_token["org_id"] = serde_json::json!(ORG_ID);
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_usage_org",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(org_token))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/api/v1/usage"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.usage.org",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_input_tokens": 90000,
            "total_output_tokens": 18000,
            "total_request_count": 120,
            "total_batch_count": 6,
            "avg_requests_per_batch": 20.0,
            "total_cost": "1.980000000",
            "estimated_realtime_cost": "3.960000000",
            "by_model": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Personal OAuth account
    let personal_home = TempDir::new().unwrap();
    write_account(
        personal_home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_usage_personal"
access_token = "eyJ.expired"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );
    let personal_out = output_with_timeout(
        dw_command(personal_home.path())
            .args([
                "usage",
                "--since",
                "2026-03-01",
                "--until",
                "2026-03-31",
                "--output",
                "json",
                "--base-url",
            ])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&personal_out);
    let personal_usage: serde_json::Value = serde_json::from_slice(&personal_out.stdout).unwrap();
    assert_eq!(personal_usage["total_request_count"], 42);
    assert_eq!(personal_usage["by_model"][0]["model"], "Qwen3-30B");

    // Org OAuth account
    let org_home = TempDir::new().unwrap();
    write_account(
        org_home.path(),
        &format!(
            r#"display_name = "Acme Corp"
user_id = "{ORG_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_usage_org"
access_token = "eyJ.expired"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
org_id = "{ORG_ID}"
org_name = "Acme Corp"
account_type = "organization""#,
            server.uri()
        ),
    );
    let org_out = output_with_timeout(
        dw_command(org_home.path())
            .args(["usage", "--output", "json", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&org_out);
    let org_usage: serde_json::Value = serde_json::from_slice(&org_out.stdout).unwrap();
    assert_eq!(org_usage["total_request_count"], 120);
    assert_eq!(org_usage["total_cost"], "1.980000000");

    server.verify().await;
}

#[tokio::test]
async fn requests_works_for_oauth_account_with_refresh() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(body_string(
            "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_requests",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("eyJ.requests.access", "dwr_requests_rotated")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/api/v1/requests"))
        .and(wiremock::matchers::query_param("limit", "5"))
        .and(wiremock::matchers::query_param("skip", "0"))
        .and(wiremock::matchers::query_param("model", "Qwen3-30B"))
        .and(wiremock::matchers::query_param("status_code", "200"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.requests.access",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "entries": [{
                "id": 101,
                "timestamp": "2026-12-09T10:00:00Z",
                "method": "POST",
                "uri": "/ai/v1/chat/completions",
                "model": "Qwen3-30B",
                "status_code": 200,
                "duration_ms": 145,
                "prompt_tokens": 120,
                "completion_tokens": 80,
                "total_tokens": 200,
                "custom_id": "req-001"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();
    write_account(
        home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_requests"
access_token = "eyJ.expired"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );

    let output = output_with_timeout(
        dw_command(home.path())
            .args([
                "requests",
                "--limit",
                "5",
                "--model",
                "Qwen3-30B",
                "--status",
                "200",
                "--output",
                "json",
                "--base-url",
            ])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&output);
    let entry: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(entry["id"], 101);
    assert_eq!(entry["model"], "Qwen3-30B");
    assert_eq!(entry["custom_id"], "req-001");

    server.verify().await;
}

#[tokio::test]
async fn webhooks_crud_works_for_personal_and_org_oauth_accounts_with_refresh() {
    let server = MockServer::start().await;

    for (owner_id, initial_refresh, rotated_refresh, fresh_access, webhook_id) in [
        (
            USER_ID,
            "dwr_wh_personal",
            "dwr_wh_personal_rotated",
            "eyJ.wh.personal",
            "wh_personal_1",
        ),
        (
            ORG_ID,
            "dwr_wh_org",
            "dwr_wh_org_rotated",
            "eyJ.wh.org",
            "wh_org_1",
        ),
    ] {
        let mut refreshed = token_json(fresh_access, rotated_refresh);
        refreshed["org_id"] = serde_json::json!(owner_id);
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string(format!(
                "grant_type=refresh_token&client_id=dw-cli&refresh_token={initial_refresh}"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(refreshed))
            .expect(1)
            .mount(&server)
            .await;

        let collection_path = format!("/admin/api/v1/users/{owner_id}/webhooks");
        let item_path = format!("{collection_path}/{webhook_id}");
        let rotate_path = format!("{item_path}/rotate-secret");
        let expected_auth = format!("Bearer {fresh_access}");

        let webhook_json = serde_json::json!({
            "id": webhook_id,
            "user_id": owner_id,
            "url": "https://example.com/hook",
            "enabled": true,
            "event_types": ["batch.completed", "batch.failed"],
            "description": "Batch completion hook",
            "created_at": "2026-12-09T10:00:00Z",
            "updated_at": "2026-12-09T10:00:00Z"
        });
        let mut with_initial_secret = webhook_json.clone();
        with_initial_secret["secret"] = serde_json::json!("whsec_initial");
        let mut with_rotated_secret = webhook_json.clone();
        with_rotated_secret["secret"] = serde_json::json!("whsec_rotated");

        Mock::given(method("POST"))
            .and(path(collection_path.clone()))
            .and(wiremock::matchers::header(
                "authorization",
                expected_auth.as_str(),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(with_initial_secret))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(collection_path))
            .and(wiremock::matchers::header(
                "authorization",
                expected_auth.as_str(),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([webhook_json])),
            )
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(rotate_path))
            .and(wiremock::matchers::header(
                "authorization",
                expected_auth.as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(with_rotated_secret))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("DELETE"))
            .and(path(item_path))
            .and(wiremock::matchers::header(
                "authorization",
                expected_auth.as_str(),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
    }

    // 1. Personal OAuth account (refreshes on first command, reuses cached fresh token on subsequent commands)
    let personal_home = TempDir::new().unwrap();
    write_account(
        personal_home.path(),
        &format!(
            r#"display_name = "Jane Example"
user_id = "{USER_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_wh_personal"
access_token = "eyJ.expired"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
account_type = "personal""#,
            server.uri()
        ),
    );

    let created = output_with_timeout(
        dw_command(personal_home.path())
            .args([
                "webhooks",
                "create",
                "--url",
                "https://example.com/hook",
                "--events",
                "batch.completed,batch.failed",
                "--description",
                "Batch completion hook",
                "--output",
                "json",
                "--base-url",
            ])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&created);
    let created_json: serde_json::Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(created_json["id"], "wh_personal_1");
    assert!(
        String::from_utf8_lossy(&created.stderr).contains("whsec_initial"),
        "expected initial signing secret on stderr"
    );

    let listed = output_with_timeout(
        dw_command(personal_home.path())
            .args(["webhooks", "list", "--output", "json", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&listed);
    let listed_json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed_json["id"], "wh_personal_1");

    let rotated = output_with_timeout(
        dw_command(personal_home.path())
            .args(["webhooks", "rotate-secret", "wh_personal_1", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&rotated);
    assert!(
        String::from_utf8_lossy(&rotated.stderr).contains("whsec_rotated"),
        "expected rotated signing secret on stderr"
    );

    let deleted = output_with_timeout(
        dw_command(personal_home.path())
            .args(["webhooks", "delete", "wh_personal_1", "--yes", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&deleted);

    let personal_creds =
        std::fs::read_to_string(personal_home.path().join(".dw/credentials.toml")).unwrap();
    assert!(personal_creds.contains("refresh_token = \"dwr_wh_personal_rotated\""));

    // 2. Organization OAuth account (hits /admin/api/v1/users/{ORG_ID}/webhooks*)
    let org_home = TempDir::new().unwrap();
    write_account(
        org_home.path(),
        &format!(
            r#"display_name = "Acme Corp"
user_id = "{ORG_ID}"
email = "jane@example.com"
auth_mode = "oauth"
refresh_token = "dwr_wh_org"
access_token = "eyJ.expired"
access_token_expires_at = 1
oauth_client_id = "dw-cli"
base_url = "{}"
org_id = "{ORG_ID}"
org_name = "Acme Corp"
account_type = "organization""#,
            server.uri()
        ),
    );

    let created = output_with_timeout(
        dw_command(org_home.path())
            .args([
                "webhooks",
                "create",
                "--url",
                "https://example.com/hook",
                "--events",
                "batch.completed,batch.failed",
                "--output",
                "json",
                "--base-url",
            ])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&created);
    let created_json: serde_json::Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(created_json["id"], "wh_org_1");
    assert_eq!(created_json["user_id"], ORG_ID);

    let listed = output_with_timeout(
        dw_command(org_home.path())
            .args(["webhooks", "list", "--output", "json", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&listed);
    let listed_json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed_json["id"], "wh_org_1");

    let rotated = output_with_timeout(
        dw_command(org_home.path())
            .args(["webhooks", "rotate-secret", "wh_org_1", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&rotated);
    assert!(String::from_utf8_lossy(&rotated.stderr).contains("whsec_rotated"));

    let deleted = output_with_timeout(
        dw_command(org_home.path())
            .args(["webhooks", "delete", "wh_org_1", "--yes", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&deleted);

    let org_creds = std::fs::read_to_string(org_home.path().join(".dw/credentials.toml")).unwrap();
    assert!(org_creds.contains("refresh_token = \"dwr_wh_org_rotated\""));

    server.verify().await;
}

#[tokio::test]
async fn webhooks_use_current_for_api_key_login_and_jwt_override() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/v1/files"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.stored.token",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [],
            "has_more": false
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/admin/api/v1/users/current/webhooks"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.stored.token",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "id": "wh_current_1",
                "user_id": USER_ID,
                "url": "https://example.com/current",
                "enabled": true,
                "created_at": "2026-12-09T10:00:00Z",
                "updated_at": "2026-12-09T10:00:00Z"
            }])),
        )
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/admin/api/v1/users/current/webhooks"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.env.override",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "id": "wh_override_1",
                "user_id": USER_ID,
                "url": "https://example.com/override",
                "enabled": true,
                "created_at": "2026-12-09T10:00:00Z",
                "updated_at": "2026-12-09T10:00:00Z"
            }])),
        )
        .expect(1)
        .mount(&server)
        .await;

    // 1. `dw login --api-key` stores platform_key alongside inference_key and maps user_id="unknown" -> "current"
    let home = TempDir::new().unwrap();
    let login = output_with_timeout(
        dw_command(home.path())
            .args(["login", "--api-key", "eyJ.stored.token", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&login);
    let credentials = std::fs::read_to_string(home.path().join(".dw/credentials.toml")).unwrap();
    assert!(credentials.contains("platform_key = \"eyJ.stored.token\""));
    assert!(credentials.contains("inference_key = \"eyJ.stored.token\""));

    let listed = output_with_timeout(
        dw_command(home.path())
            .args(["webhooks", "list", "--output", "json", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&listed);
    let listed_json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed_json["id"], "wh_current_1");

    // 2. Clean environment (no credentials.toml) with DW_API_KEY also resolves to "current"
    let empty_home = TempDir::new().unwrap();
    let override_listed = output_with_timeout(
        dw_command(empty_home.path())
            .env("DW_API_KEY", "eyJ.env.override")
            .args(["webhooks", "list", "--output", "json", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&override_listed);
    let override_json: serde_json::Value = serde_json::from_slice(&override_listed.stdout).unwrap();
    assert_eq!(override_json["id"], "wh_override_1");

    server.verify().await;
}

#[tokio::test]
async fn models_list_and_get_fall_back_to_v1_models_on_admin_403() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/admin/api/v1/models"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.oidc.workload",
        ))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "error": "Forbidden",
            "message": "OIDC workload tokens cannot access admin routes"
        })))
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer eyJ.oidc.workload",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8",
                    "object": "model",
                    "created": 1700000000,
                    "owned_by": "doubleword"
                },
                {
                    "id": "Qwen/Qwen3-235B-A22B-FP8",
                    "object": "model",
                    "created": 1700000000,
                    "owned_by": "doubleword"
                }
            ]
        })))
        .expect(2)
        .mount(&server)
        .await;

    let home = TempDir::new().unwrap();

    // 1. `dw models list` falls back to /v1/models on 403 from /admin/api/v1/models
    let list_out = output_with_timeout(
        dw_command(home.path())
            .env("DW_API_KEY", "eyJ.oidc.workload")
            .args(["models", "list", "--output", "json", "--base-url"])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&list_out);
    let lines: Vec<serde_json::Value> = String::from_utf8_lossy(&list_out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["alias"], "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8");
    assert_eq!(lines[0]["model_name"], "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8");
    assert_eq!(lines[1]["alias"], "Qwen/Qwen3-235B-A22B-FP8");

    // 2. `dw models get <alias>` (case-insensitive) also works via the fallback
    let get_out = output_with_timeout(
        dw_command(home.path())
            .env("DW_API_KEY", "eyJ.oidc.workload")
            .args([
                "models",
                "get",
                "qwen/qwen3-vl-30b-a3b-instruct-fp8",
                "--output",
                "json",
                "--base-url",
            ])
            .arg(server.uri()),
        10,
    )
    .await;
    assert_success(&get_out);
    let model_json: serde_json::Value = serde_json::from_slice(&get_out.stdout).unwrap();
    assert_eq!(model_json["alias"], "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8");
    assert_eq!(
        model_json["model_name"],
        "Qwen/Qwen3-VL-30B-A3B-Instruct-FP8"
    );

    server.verify().await;
}
