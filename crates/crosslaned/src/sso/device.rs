//! AWS SSO OIDC device authorization. Only the public challenge goes over IPC.

use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::{sleep, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

use super::{now_secs, AuthMethod, Credentials, Duration, Registration, TokenResponse, Url};

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const BUILDER_START: &str = "https://view.awsapps.com/start";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: u64,
    interval: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct Challenge {
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_at: i64,
    interval_secs: u64,
}

pub(crate) enum Mode {
    Manual,
    #[cfg(feature = "sso")]
    Headless {
        challenge: Challenge,
        email: String,
        password: String,
        timeout: Duration,
    },
}

// Owned by a single polling future. No Debug / Serialize for private grant data.
pub(crate) struct Grant {
    client: Client,
    endpoint: String,
    region: String,
    registration: Registration,
    device_code: String,
    deadline: Instant,
    interval: Duration,
    pub builder_id: bool,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Failure {
    Cancelled,
    #[cfg(feature = "sso")]
    Browser(&'static str),
    Denied,
    Expired,
    InvalidClient,
    Failed,
}

fn https_url(raw: &str) -> bool {
    !raw.chars().any(|c| c.is_control() || c.is_whitespace())
        && Url::parse(raw).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

pub(crate) fn endpoint(region: &str) -> Result<String, &'static str> {
    // The region is interpolated into the host that receives OIDC credentials.
    if region.is_empty()
        || region.len() > 63
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || !region.ends_with(|c: char| c.is_ascii_digit())
        || region.split('-').count() < 3
        || region.split('-').any(str::is_empty)
    {
        return Err("invalid AWS SSO region");
    }
    Ok(format!("https://oidc.{region}.amazonaws.com"))
}

async fn post<T: DeserializeOwned>(
    client: &Client,
    url: String,
    body: Value,
) -> Result<T, &'static str> {
    let response = client
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|_| "unable to reach AWS SSO OIDC")?;
    // Raw OIDC error bodies can contain the submitted credentials.
    if !response.status().is_success() {
        return Err(
            "AWS rejected device login; check the SSO start URL, region and device flow policy",
        );
    }
    response
        .json()
        .await
        .map_err(|_| "invalid AWS SSO OIDC response")
}

pub(crate) async fn start(
    endpoint: String,
    region: String,
    start_url: &str,
) -> Result<(Grant, Challenge), &'static str> {
    if !https_url(start_url) || start_url.contains(['?', '#']) {
        return Err(
            "Kiro device login requires an HTTPS start URL without credentials, query or fragment",
        );
    }
    let builder_id = start_url.trim_end_matches('/') == BUILDER_START;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|_| "unable to create AWS SSO OIDC client")?;
    let mut body = json!({
        "clientName": "crosslane",
        "clientType": "public",
        "scopes": ["codewhisperer:completions", "codewhisperer:analysis", "codewhisperer:conversations"]
    });
    if !builder_id {
        body["issuerUrl"] = json!(start_url);
        body["grantTypes"] = json!([DEVICE_GRANT, "refresh_token"]);
    }
    let registration: Registration =
        post(&client, format!("{endpoint}/client/register"), body).await?;
    if registration.client_id.trim().is_empty() || registration.client_secret.trim().is_empty() {
        return Err("incomplete AWS SSO OIDC client registration");
    }
    let auth: DeviceAuthorization = post(
        &client,
        format!("{endpoint}/device_authorization"),
        json!({
            "clientId": registration.client_id,
            "clientSecret": registration.client_secret,
            "startUrl": start_url,
        }),
    )
    .await?;
    if auth.device_code.trim().is_empty()
        || auth.user_code.is_empty()
        || auth.user_code.len() > 128
        || auth.user_code.chars().any(char::is_control)
        || !https_url(&auth.verification_uri)
        || !(1..=3600).contains(&auth.expires_in)
    {
        return Err("invalid AWS device authorization challenge");
    }
    let interval_secs = auth.interval.filter(|v| *v > 0).unwrap_or(5);
    let challenge = Challenge {
        user_code: auth.user_code,
        verification_uri: auth.verification_uri,
        verification_uri_complete: auth.verification_uri_complete.filter(|url| https_url(url)),
        expires_at: now_secs() + auth.expires_in as i64,
        interval_secs,
    };
    let grant = Grant {
        client,
        endpoint,
        region,
        registration,
        device_code: auth.device_code,
        deadline: Instant::now() + Duration::from_secs(auth.expires_in),
        interval: Duration::from_secs(interval_secs.min(auth.expires_in)),
        builder_id,
    };
    Ok((grant, challenge))
}

impl Grant {
    pub async fn authorize(
        self,
        mode: Mode,
        cancel: &CancellationToken,
    ) -> Result<Credentials, Failure> {
        let poll = async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(Failure::Cancelled),
                result = timeout_at(self.deadline, self.poll()) => result.unwrap_or(Err(Failure::Expired)),
            }
        };
        match mode {
            Mode::Manual => poll.await,
            #[cfg(feature = "sso")]
            Mode::Headless {
                challenge,
                email,
                password,
                timeout,
            } => {
                challenge
                    .authorize_in_browser(email, password, timeout, poll)
                    .await
            }
        }
    }

    async fn poll(mut self) -> Result<Credentials, Failure> {
        let request = self
            .client
            .post(format!("{}/token", self.endpoint))
            .json(&json!({
                "clientId": self.registration.client_id,
                "clientSecret": self.registration.client_secret,
                "grantType": DEVICE_GRANT,
                "deviceCode": self.device_code,
            }));
        loop {
            // RFC 8628: also wait before the first poll. CLI status calls never
            // trigger extra token exchanges.
            sleep(self.interval).await;
            if Instant::now() >= self.deadline {
                return Err(Failure::Expired);
            }
            let response = match request.try_clone().ok_or(Failure::Failed)?.send().await {
                Ok(response) => response,
                Err(error) if error.is_timeout() || error.is_connect() => {
                    self.interval = self.interval.saturating_mul(2);
                    continue;
                }
                Err(_) => return Err(Failure::Failed),
            };
            if response.status().is_success() {
                let tokens: TokenResponse = response.json().await.map_err(|_| Failure::Failed)?;
                if tokens.access_token.trim().is_empty()
                    || tokens.refresh_token.trim().is_empty()
                    || tokens.expires_in <= 0
                {
                    return Err(Failure::Failed);
                }
                return Ok(Credentials {
                    access_token: tokens.access_token,
                    refresh_token: Some(tokens.refresh_token),
                    client_id: Some(self.registration.client_id),
                    client_secret: Some(self.registration.client_secret),
                    region: self.region,
                    expires_at: now_secs()
                        .checked_add(tokens.expires_in)
                        .ok_or(Failure::Failed)?,
                    auth_method: AuthMethod::Idc,
                });
            }
            let error: Value = response.json().await.map_err(|_| Failure::Failed)?;
            match error["error"]
                .as_str()
                .or_else(|| error["__type"].as_str())
                .and_then(|s| s.rsplit('#').next())
            {
                Some("authorization_pending" | "AuthorizationPendingException") => {}
                Some("slow_down" | "SlowDownException") => self.interval += Duration::from_secs(5),
                Some("expired_token" | "ExpiredTokenException") => return Err(Failure::Expired),
                Some("access_denied" | "AccessDeniedException") => return Err(Failure::Denied),
                Some("invalid_client" | "InvalidClientException") => {
                    return Err(Failure::InvalidClient)
                }
                _ => return Err(Failure::Failed),
            }
        }
    }
}

#[cfg(feature = "sso")]
impl Challenge {
    async fn authorize_in_browser(
        self,
        email: String,
        password: String,
        timeout: Duration,
        poll: impl std::future::Future<Output = Result<Credentials, Failure>>,
    ) -> Result<Credentials, Failure> {
        use super::browser::BrowserSession;

        let url = self
            .verification_uri_complete
            .as_deref()
            .unwrap_or(&self.verification_uri);
        // One polling future covers setup, redirects and consent. The token endpoint
        // alone decides success, even if the page says authorization is complete.
        tokio::pin!(poll);
        let mut session = tokio::select! {
            biased;
            result = &mut poll => return result,
            result = BrowserSession::launch_kiro_device(url, &email, &password, &self.user_code) =>
                result.map_err(|_| Failure::Browser("无法启动 Chromium 或打开 Kiro 设备授权页，请检查浏览器安装或使用 --device-headless false"))?,
        };
        let result = tokio::select! {
            biased;
            result = poll => result,
            _ = sleep(timeout) => Err(Failure::Browser("Kiro 无头设备登录超时，可使用 --device-headless false 手动授权")),
            reason = session.take_kiro_failure().expect("Kiro device observer") => {
                Err(Failure::Browser(match reason {
                    Ok(reason) => reason.message(),
                    Err(_) => "Kiro 无头设备登录浏览器已断开",
                }))
            }
        };
        if matches!(result, Err(Failure::Cancelled)) {
            session.abort().await;
        } else {
            session.close().await;
        }
        result
    }
}
