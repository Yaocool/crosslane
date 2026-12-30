//! IAM Identity Center login. Manual device authorization works without Chromium.

pub(crate) mod device;

#[cfg(feature = "sso")]
pub(crate) mod browser;

#[cfg(feature = "sso")]
tokio::task_local! {
    static REAPERS: tokio_util::task::TaskTracker;
}

/// A dropped browser future can interrupt even the initial DevTools handshake.
/// Wait for just this login's asynchronous child reapers before acknowledging it.
pub(crate) async fn with_cleanup<F: std::future::Future>(login: F) -> F::Output {
    #[cfg(feature = "sso")]
    {
        let reapers = tokio_util::task::TaskTracker::new();
        let result = REAPERS.scope(reapers.clone(), login).await;
        reapers.close();
        reapers.wait().await;
        result
    }
    #[cfg(not(feature = "sso"))]
    login.await
}

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "sso")]
use anyhow::Context;
use anyhow::{anyhow, Result};
#[cfg(any(feature = "sso", test))]
use base64::Engine;
use crosslane_core::account::AuthMethod;
use crosslane_core::account::Credentials;
#[cfg(any(feature = "sso", test))]
use rand::RngCore;
use serde::Deserialize;
#[cfg(feature = "sso")]
use serde::Serialize;
#[cfg(any(feature = "sso", test))]
use sha2::{Digest, Sha256};
#[cfg(feature = "sso")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "sso")]
use tokio::net::TcpListener;
use url::Url;

#[cfg(feature = "sso")]
const SCOPES: &[&str] = &[
    "codewhisperer:completions",
    "codewhisperer:analysis",
    "codewhisperer:conversations",
    "codewhisperer:transformations",
    "codewhisperer:taskassist",
];

#[derive(Clone)]
pub struct SsoLoginRequest {
    pub email: String,
    pub password: String,
    pub start_url: String,
    pub region: String,
    pub headful: bool,
    pub login_timeout_secs: u64,
}

impl std::fmt::Debug for SsoLoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SsoLoginRequest")
            .field("email", &self.email)
            .field("password", &"<redacted>")
            .field("start_url", &self.start_url)
            .field("region", &self.region)
            .field("headful", &self.headful)
            .field("login_timeout_secs", &self.login_timeout_secs)
            .finish()
    }
}

pub async fn login(request: SsoLoginRequest) -> Result<Credentials> {
    if !request.start_url.starts_with("https://") {
        return Err(anyhow!("SSO start URL must use https://"));
    }
    if request.email.trim().is_empty() || request.password.is_empty() {
        return Err(anyhow!("email and password are required"));
    }
    #[cfg(not(feature = "sso"))]
    {
        tracing::warn!(
            region = %request.region,
            headful = request.headful,
            "SSO login requested but browser support is not compiled in"
        );
        Err(anyhow!(
            "crosslaned was built without SSO browser support; rebuild with `--features sso` or import credentials"
        ))
    }
    #[cfg(feature = "sso")]
    login_full(request).await
}

#[cfg(feature = "sso")]
async fn login_full(request: SsoLoginRequest) -> Result<Credentials> {
    tracing::info!(region = %request.region, headful = request.headful, "starting SSO login");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/oauth/callback");
    let oidc = format!("https://oidc.{}.amazonaws.com", request.region);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()?;
    let registered = register_client(&client, &oidc, &redirect_uri, &request.start_url).await?;
    tracing::info!(region = %request.region, "SSO OIDC client registered");
    let verifier = random_urlsafe(32);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    let state = uuid::Uuid::new_v4().to_string();
    let mut authorize = Url::parse(&format!("{oidc}/authorize"))?;
    authorize
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &registered.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scopes", &SCOPES.join(","))
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    let callback = browser_login(listener, &state, authorize.as_str(), &request).await?;
    tracing::info!(region = %request.region, "SSO authorization callback received");
    let tokens = exchange_code(
        &client,
        &oidc,
        &registered,
        &redirect_uri,
        &callback,
        &verifier,
    )
    .await?;
    tracing::info!(region = %request.region, "SSO authorization-code exchange completed");
    Ok(Credentials {
        access_token: tokens.access_token,
        refresh_token: Some(tokens.refresh_token),
        client_id: Some(registered.client_id),
        client_secret: Some(registered.client_secret),
        region: request.region,
        expires_at: now_secs() + tokens.expires_in,
        auth_method: AuthMethod::Idc,
    })
}

#[cfg(feature = "sso")]
async fn browser_login(
    listener: TcpListener,
    state: &str,
    authorize_url: &str,
    request: &SsoLoginRequest,
) -> Result<String> {
    // The provider can redirect straight to loopback, including on rejection.
    // Serve that request while Chromium is still waiting for the first load.
    let callback = wait_for_callback(listener, state);
    let launch = browser::BrowserSession::launch_kiro(
        authorize_url,
        &request.email,
        &request.password,
        request.headful,
    );
    tokio::pin!(callback, launch);
    let mut session = tokio::select! {
        result = &mut launch => result?,
        result = &mut callback => {
            // The response unblocks navigation. Finish the bounded setup so
            // we can close and reap Chromium before returning the outcome.
            if let Ok(mut session) = launch.await {
                session.close().await;
            }
            return result;
        }
    };
    let result = match session.take_kiro_failure() {
        Some(failure) => {
            wait_for_login_outcome(callback, failure, request.login_timeout_secs).await
        }
        None => Err(anyhow!(
            "Kiro SSO browser did not initialize its login observer"
        )),
    };
    session.close().await;
    result
}

#[cfg(feature = "sso")]
async fn wait_for_login_outcome(
    callback: impl std::future::Future<Output = Result<String>>,
    failure: tokio::sync::oneshot::Receiver<browser::LoginFailure>,
    timeout_secs: u64,
) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        tokio::select! {
            result = callback => result,
            failure = failure => match failure {
                Ok(reason) => Err(anyhow!(reason.message())),
                Err(_) => Err(anyhow!("Kiro SSO browser automation stopped before sign-in completed")),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("SSO login timed out after {timeout_secs} seconds"))?
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    client_id: String,
    client_secret: String,
}

#[cfg(feature = "sso")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RegistrationRequest<'a> {
    client_name: &'a str,
    client_type: &'a str,
    scopes: &'a [&'a str],
    grant_types: [&'a str; 2],
    redirect_uris: [&'a str; 1],
    issuer_url: &'a str,
}

#[cfg(feature = "sso")]
async fn register_client(
    client: &reqwest::Client,
    oidc: &str,
    redirect_uri: &str,
    issuer_url: &str,
) -> Result<Registration> {
    let response = client
        .post(format!("{oidc}/client/register"))
        .header(reqwest::header::USER_AGENT, "KiroIDE")
        .json(&RegistrationRequest {
            client_name: "crosslane",
            client_type: "public",
            scopes: SCOPES,
            grant_types: ["authorization_code", "refresh_token"],
            redirect_uris: [redirect_uri],
            issuer_url,
        })
        .send()
        .await?;
    decode_response(response, "client registration").await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
}

#[cfg(feature = "sso")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TokenRequest<'a> {
    client_id: &'a str,
    client_secret: &'a str,
    grant_type: &'a str,
    code: &'a str,
    redirect_uri: &'a str,
    code_verifier: &'a str,
}

#[cfg(feature = "sso")]
async fn exchange_code(
    client: &reqwest::Client,
    oidc: &str,
    registration: &Registration,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<TokenResponse> {
    let response = client
        .post(format!("{oidc}/token"))
        .header(reqwest::header::USER_AGENT, "KiroIDE")
        .json(&TokenRequest {
            client_id: &registration.client_id,
            client_secret: &registration.client_secret,
            grant_type: "authorization_code",
            code,
            redirect_uri,
            code_verifier: verifier,
        })
        .send()
        .await?;
    decode_response(response, "authorization-code exchange").await
}

#[cfg(feature = "sso")]
async fn decode_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    operation: &str,
) -> Result<T> {
    let status = response.status();
    let bytes = response.bytes().await?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&bytes);
        let detail = detail.chars().take(512).collect::<String>();
        return Err(anyhow!("SSO {operation} failed ({status}): {detail}"));
    }
    serde_json::from_slice(&bytes).with_context(|| format!("invalid SSO {operation} response"))
}

#[cfg(feature = "sso")]
async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buffer = vec![0_u8; 16 * 1024];
        let read = stream.read(&mut buffer).await?;
        let request = String::from_utf8_lossy(&buffer[..read]);
        let target = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1));
        let Some(target) = target else {
            write_callback_response(&mut stream, 400, "Invalid callback request").await?;
            continue;
        };
        let url = Url::parse(&format!("http://127.0.0.1{target}"))?;
        if url.path() != "/oauth/callback" {
            write_callback_response(&mut stream, 404, "Not found").await?;
            continue;
        }
        let query = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        if let Some(error) = query.get("error") {
            let detail = query
                .get("error_description")
                .map(|value| value.as_ref())
                .unwrap_or_else(|| error.as_ref());
            write_callback_response(&mut stream, 400, "Login was rejected").await?;
            return Err(anyhow!("SSO provider rejected login: {detail}"));
        }
        if query.get("state").map(|value| value.as_ref()) != Some(expected_state) {
            write_callback_response(&mut stream, 400, "Invalid OAuth state").await?;
            return Err(anyhow!("SSO callback state mismatch"));
        }
        let code = query
            .get("code")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("SSO callback did not contain an authorization code"))?
            .to_string();
        write_callback_response(
            &mut stream,
            200,
            "Login complete. You can close this window and return to the terminal.",
        )
        .await?;
        return Ok(code);
    }
}

#[cfg(feature = "sso")]
async fn write_callback_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    message: &str,
) -> Result<()> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>crosslane login</title><style>body{{font:16px system-ui;max-width:680px;margin:15vh auto;padding:2rem}}</style><h1>crosslane</h1><p>{message}</p>"
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

#[cfg(any(feature = "sso", test))]
fn random_urlsafe(bytes: usize) -> String {
    let mut random = vec![0_u8; bytes];
    rand::thread_rng().fill_bytes(&mut random);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_request() -> SsoLoginRequest {
        SsoLoginRequest {
            email: "fixture@example.com".into(),
            password: "fixture-private-login-password".into(),
            start_url: "https://example.awsapps.com/start".into(),
            region: "us-east-1".into(),
            headful: false,
            login_timeout_secs: 120,
        }
    }

    #[test]
    fn login_request_debug_does_not_expose_the_password() {
        let request = fixture_request();
        let debug = format!("{request:?}");
        assert!(!debug.contains(&request.password));
        assert!(debug.contains("<redacted>"));
    }

    #[cfg(feature = "sso")]
    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_handles_an_immediate_redirect_during_browser_setup() {
        for outcome in ["code=fixture-code", "error=access_denied"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/authorize", provider.local_addr().unwrap());
            let redirect = axum::response::Redirect::temporary(&format!(
                "http://{}/oauth/callback?state=fixture-state&{outcome}",
                listener.local_addr().unwrap()
            ));
            let app = axum::Router::new().route(
                "/authorize",
                axum::routing::get(move || async move { redirect }),
            );
            let server = tokio::spawn(async move { axum::serve(provider, app).await.unwrap() });
            let result = tokio::time::timeout(
                Duration::from_secs(10),
                browser_login(listener, "fixture-state", &url, &fixture_request()),
            )
            .await;
            server.abort();
            let result = result.expect("initial navigation must not wait on its own callback");
            if outcome.starts_with("code=") {
                assert_eq!(result.unwrap(), "fixture-code");
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "SSO provider rejected login: access_denied"
                );
            }
        }
    }

    #[cfg(feature = "sso")]
    #[tokio::test]
    async fn kiro_callback_wait_uses_the_configured_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_sender, receiver) = tokio::sync::oneshot::channel();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_login_outcome(wait_for_callback(listener, "state"), receiver, 1),
        )
        .await
        .expect("configured callback timeout must expire")
        .unwrap_err();
        assert_eq!(error.to_string(), "SSO login timed out after 1 seconds");
    }

    #[cfg(feature = "sso")]
    #[tokio::test]
    async fn kiro_terminal_browser_failure_does_not_wait_for_the_callback_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender
            .send(browser::LoginFailure::InvalidCredentials)
            .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_login_outcome(wait_for_callback(listener, "state"), receiver, 120),
        )
        .await
        .expect("terminal login errors must not wait for an OAuth callback");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("rejected the login credentials"));
    }

    #[cfg(feature = "sso")]
    #[tokio::test]
    async fn kiro_successful_callback_still_returns_the_authorization_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (_sender, receiver) = tokio::sync::oneshot::channel();
        let outcome = tokio::spawn(wait_for_login_outcome(
            wait_for_callback(listener, "fixture-state"),
            receiver,
            120,
        ));
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(b"GET /oauth/callback?state=fixture-state&code=fixture-code HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert_eq!(outcome.await.unwrap().unwrap(), "fixture-code");
    }

    #[test]
    fn pkce_values_are_urlsafe_and_unique() {
        let first = random_urlsafe(32);
        let second = random_urlsafe(32);
        assert_ne!(first, second);
        assert!(!first.contains(['+', '/', '=']));
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(first.as_bytes()));
        assert!(!challenge.contains(['+', '/', '=']));
    }
}
