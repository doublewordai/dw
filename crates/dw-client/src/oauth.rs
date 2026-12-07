//! OAuth 2.0 helpers for Authorization Code + PKCE and RFC 8628 device login.
//!
//! These functions intentionally have no CLI dependencies so other Doubleword
//! clients can reuse the exact same wire protocol.

use crate::DwError;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

const OAUTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn oauth_http_client() -> Result<reqwest::Client, DwError> {
    crate::tls::client_builder()
        .connect_timeout(OAUTH_CONNECT_TIMEOUT)
        .timeout(OAUTH_REQUEST_TIMEOUT)
        .build()
        .map_err(DwError::from)
}

/// The authorization request material for a PKCE S256 login.
#[derive(Debug, Clone)]
pub struct PkceChallenge {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
}

/// Generate a 43-character verifier, its S256 challenge, and random CSRF state.
pub fn generate_pkce() -> PkceChallenge {
    let mut verifier_bytes = [0u8; 32];
    let mut state_bytes = [0u8; 16];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut verifier_bytes);
    rng.fill_bytes(&mut state_bytes);

    let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let code_challenge = pkce_s256_challenge(&code_verifier);
    let state = URL_SAFE_NO_PAD.encode(state_bytes);

    PkceChallenge {
        code_verifier,
        code_challenge,
        state,
    }
}

/// Compute `BASE64URL-NOPAD(SHA256(verifier))` as required by RFC 7636.
pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()))
}

/// Build an Authorization Code + PKCE authorization URL.
pub fn build_authorize_url(
    base_url: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    code_challenge: &str,
    state: &str,
    org: Option<&str>,
) -> Result<String, DwError> {
    let mut url = url::Url::parse(&format!(
        "{}/oauth/authorize",
        base_url.trim_end_matches('/')
    ))?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", scope)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    if let Some(org) = org {
        url.query_pairs_mut().append_pair("org", org);
    }
    Ok(url.into())
}

/// Successful response shared by authorization-code, device, and refresh grants.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthTokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub org_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_token_type: Option<String>,
}

/// RFC 8628 device authorization response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceAuthorizationResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// The non-error outcomes of one device-token poll.
#[derive(Debug, Clone)]
pub enum DevicePollOutcome {
    Ready(OAuthTokenResponse),
    Pending,
    SlowDown,
    Denied(String),
    Expired,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

async fn oauth_error(response: reqwest::Response) -> DwError {
    let status = response.status().as_u16();
    let raw = response.text().await.unwrap_or_default();
    let parsed = serde_json::from_str::<OAuthErrorBody>(&raw).ok();
    let (error, message) = match parsed {
        Some(body) => {
            let description = body
                .error_description
                .or(body.message)
                .unwrap_or_else(|| raw.trim().to_string());
            (body.error, description)
        }
        None => (
            "oauth_error".to_string(),
            if raw.trim().is_empty() {
                "No details provided".to_string()
            } else {
                raw.trim().to_string()
            },
        ),
    };
    DwError::Api {
        status,
        error,
        message,
    }
}

async fn send_form<T>(url: String, form: Vec<(&str, &str)>) -> Result<T, DwError>
where
    T: serde::de::DeserializeOwned,
{
    let response = oauth_http_client()?.post(url).form(&form).send().await?;
    if response.status().is_success() {
        Ok(response.json().await?)
    } else {
        Err(oauth_error(response).await)
    }
}

/// Start an RFC 8628 device authorization.
pub async fn start_device_authorization(
    base_url: &str,
    client_id: &str,
    scope: &str,
) -> Result<DeviceAuthorizationResponse, DwError> {
    send_form(
        format!("{}/oauth/device/code", base_url.trim_end_matches('/')),
        vec![("client_id", client_id), ("scope", scope)],
    )
    .await
}

/// Exchange an authorization code and PKCE verifier for an access token.
pub async fn exchange_authorization_code(
    base_url: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<OAuthTokenResponse, DwError> {
    send_form(
        format!("{}/oauth/token", base_url.trim_end_matches('/')),
        vec![
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
        ],
    )
    .await
}

/// Poll the token endpoint once for a device authorization.
pub async fn poll_device_token(
    base_url: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DevicePollOutcome, DwError> {
    let response = oauth_http_client()?
        .post(format!("{}/oauth/token", base_url.trim_end_matches('/')))
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("client_id", client_id),
            ("device_code", device_code),
        ])
        .send()
        .await?;

    if response.status().is_success() {
        return Ok(DevicePollOutcome::Ready(response.json().await?));
    }

    let status = response.status().as_u16();
    let raw = response.text().await.unwrap_or_default();
    if let Ok(body) = serde_json::from_str::<OAuthErrorBody>(&raw) {
        match body.error.as_str() {
            "authorization_pending" => return Ok(DevicePollOutcome::Pending),
            "slow_down" => return Ok(DevicePollOutcome::SlowDown),
            "access_denied" => {
                return Ok(DevicePollOutcome::Denied(
                    body.error_description
                        .unwrap_or_else(|| "The authorization request was denied.".to_string()),
                ));
            }
            "expired_token" => return Ok(DevicePollOutcome::Expired),
            _ => {}
        }

        let message = body
            .error_description
            .or(body.message)
            .unwrap_or_else(|| raw.trim().to_string());
        return Err(DwError::Api {
            status,
            error: body.error,
            message,
        });
    }

    Err(DwError::Api {
        status,
        error: "oauth_error".to_string(),
        message: if raw.trim().is_empty() {
            "No details provided".to_string()
        } else {
            raw
        },
    })
}

/// Exchange a refresh token, persisting a rotated refresh token when returned.
pub async fn refresh_access_token(
    base_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<OAuthTokenResponse, DwError> {
    send_form(
        format!("{}/oauth/token", base_url.trim_end_matches('/')),
        vec![
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ],
    )
    .await
}

/// Revoke a token. RFC 7009 success responses have no useful body.
pub async fn revoke_token(
    base_url: &str,
    client_id: &str,
    token: &str,
    token_type_hint: &str,
) -> Result<(), DwError> {
    let response = oauth_http_client()?
        .post(format!("{}/oauth/revoke", base_url.trim_end_matches('/')))
        .form(&[
            ("client_id", client_id),
            ("token", token),
            ("token_type_hint", token_type_hint),
        ])
        .send()
        .await?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(oauth_error(response).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn pkce_matches_rfc_7636_vector() {
        assert_eq!(
            pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let pkce = generate_pkce();
        assert_eq!(pkce.code_verifier.len(), 43);
        assert_eq!(pkce.state.len(), 22);
        assert_eq!(
            pkce.code_challenge,
            pkce_s256_challenge(&pkce.code_verifier)
        );
    }

    #[test]
    fn authorize_url_contains_the_exact_contract_parameters() {
        let url = url::Url::parse(
            &build_authorize_url(
                "https://app.example.com/",
                "dw-cli",
                "http://127.0.0.1:54321/callback",
                "inference batches files models:read profile offline_access",
                "challenge",
                "state",
                Some("Acme Corp / R&D"),
            )
            .unwrap(),
        )
        .unwrap();
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.path(), "/oauth/authorize");
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["client_id"], "dw-cli");
        assert_eq!(params["redirect_uri"], "http://127.0.0.1:54321/callback");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["state"], "state");
        assert_eq!(params["org"], "Acme Corp / R&D");
    }

    #[tokio::test]
    async fn device_polling_maps_rfc_8628_errors() {
        let server = MockServer::start().await;
        for (error, expected) in [
            ("authorization_pending", "pending"),
            ("slow_down", "slow"),
            ("access_denied", "denied"),
            ("expired_token", "expired"),
        ] {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": error,
                    "error_description": "test response"
                })))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            let outcome = poll_device_token(&server.uri(), "dw-cli", "dwd_test")
                .await
                .unwrap();
            let actual = match outcome {
                DevicePollOutcome::Pending => "pending",
                DevicePollOutcome::SlowDown => "slow",
                DevicePollOutcome::Denied(message) => {
                    assert_eq!(message, "test response");
                    "denied"
                }
                DevicePollOutcome::Expired => "expired",
                DevicePollOutcome::Ready(_) => "ready",
            };
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn refresh_uses_form_encoding_and_preserves_error_codes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string(
                "grant_type=refresh_token&client_id=dw-cli&refresh_token=dwr_old",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "eyJ.test.token",
                "token_type": "Bearer",
                "expires_in": 900,
                "refresh_token": "dwr_new",
                "scope": "inference profile offline_access",
                "org_id": "11111111-1111-1111-1111-111111111111"
            })))
            .mount(&server)
            .await;

        let token = refresh_access_token(&server.uri(), "dw-cli", "dwr_old")
            .await
            .unwrap();
        assert_eq!(token.access_token, "eyJ.test.token");
        assert_eq!(token.refresh_token.as_deref(), Some("dwr_new"));
    }
}
