//! Chromium automation used only by the full SSO build.

use anyhow::{Context, Result};
use chromiumoxide::cdp::browser_protocol::page::{EventLoadEventFired, GetFrameTreeParams};
use chromiumoxide::error::{CdpError, ChannelError};
use chromiumoxide::{Browser, Page};
use futures::StreamExt;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{timeout, timeout_at, Instant};

mod process;
use process::BrowserProcess;

// The SSO callback timer only starts after the page is ready. Bound the
// entire setup separately, including the DevTools connection and navigation.
const SETUP_TIMEOUT: Duration = Duration::from_secs(40);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Owns Chromium and the two background drivers needed during login.
pub struct BrowserSession {
    // Dropping the set aborts both drivers, even when setup is cancelled.
    drivers: JoinSet<()>,
    browser: Browser,
    page: Page,
    injector: Option<AbortHandle>,
    kiro_failure: Option<oneshot::Receiver<LoginFailure>>,
    process: BrowserProcess,
}

impl BrowserSession {
    pub async fn launch_kiro(
        authorize_url: &str,
        email: &str,
        password: &str,
        headful: bool,
    ) -> Result<Self> {
        Self::launch_with_script(
            authorize_url,
            headful,
            LoginScript::new(email, password, None),
        )
        .await
    }

    pub(super) async fn launch_kiro_device(
        url: &str,
        email: &str,
        password: &str,
        user_code: &str,
    ) -> Result<Self> {
        Self::launch_with_script(
            url,
            false,
            LoginScript::new(email, password, Some(user_code)),
        )
        .await
    }

    async fn launch_with_script(
        authorize_url: &str,
        headful: bool,
        script: LoginScript,
    ) -> Result<Self> {
        let mut session = Self::launch_page(authorize_url, headful).await?;
        let (failure, receiver) = oneshot::channel();
        session.kiro_failure = Some(receiver);
        session.injector = Some(spawn_kiro_injector(
            &mut session.drivers,
            session.page.clone(),
            script,
            headful,
            failure,
        ));
        Ok(session)
    }

    /// Launch an isolated browser for an authorization flow driven by its caller.
    pub async fn launch_page(authorize_url: &str, headful: bool) -> Result<Self> {
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let (mut process, mut browser, mut events) = BrowserProcess::launch(headful)
            .await
            .context("unable to launch Chromium; install Chrome/Chromium or use a full image")?;
        let mut drivers = JoinSet::new();
        drivers.spawn(async move {
            while let Some(event) = events.next().await {
                if let Err(error) = event {
                    tracing::warn!(%error, "Chromium event stream stopped");
                    return;
                }
            }
            tracing::debug!("Chromium event stream closed");
        });
        let page =
            open_authorization_page(&mut process, &mut browser, authorize_url, deadline).await?;
        tracing::info!(headful, "isolated Chromium authorization browser launched");
        Ok(Self {
            drivers,
            browser,
            page,
            injector: None,
            kiro_failure: None,
            process,
        })
    }

    pub fn page(&self) -> &Page {
        &self.page
    }

    pub(super) fn take_kiro_failure(&mut self) -> Option<oneshot::Receiver<LoginFailure>> {
        self.kiro_failure.take()
    }

    pub(super) async fn abort(&mut self) {
        self.drivers.abort_all();
        self.process.kill().await;
        self.process.remove_profile();
    }

    pub async fn close(&mut self) {
        if let Some(injector) = self.injector.take() {
            injector.abort();
        }
        // The DevTools handler must stay live for graceful shutdown, but
        // a stuck dispose or close must not prevent process-level cleanup.
        let close = async {
            if let Err(error) = self.browser.quit_incognito_context().await {
                tracing::warn!(%error, "unable to dispose Chromium incognito context");
            }
            self.browser.close().await?;
            self.process.child().wait().await?;
            Ok::<_, anyhow::Error>(())
        };
        match timeout(CLOSE_TIMEOUT, close).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "unable to close Chromium cleanly");
                self.process.kill().await;
            }
            Err(_) => {
                tracing::warn!("Chromium shutdown timed out");
                self.process.kill().await;
            }
        }
        self.drivers.abort_all();
        self.process.remove_profile();
    }
}

async fn open_authorization_page(
    process: &mut BrowserProcess,
    browser: &mut Browser,
    authorize_url: &str,
    deadline: Instant,
) -> Result<Page> {
    let setup = async {
        // A real incognito context isolates cookies and cache. Setting the
        // builder's incognito flag would skip creation of this context.
        browser
            .start_incognito_context()
            .await
            .context("unable to create Chromium incognito context")?;
        // Attach the driver and install the load observer before any redirects.
        let page = browser
            .new_page("about:blank")
            .await
            .context("unable to create an incognito Chromium page")?;
        if authorize_url != "about:blank" {
            navigate_to_authorization(&page, authorize_url).await?;
        }
        Ok(page)
    };
    let error = match timeout_at(deadline, setup).await {
        Ok(Ok(page)) => return Ok(page),
        Ok(Err(error)) => error,
        Err(_) => anyhow::anyhow!("Chromium authorization page initialization timed out"),
    };
    process.kill().await;
    Err(error)
}

async fn navigate_to_authorization(page: &Page, url: &str) -> Result<()> {
    // A hash change can clear chromiumoxide's cached load state before goto
    // observes it, especially when the handler processes a backlog. Also
    // listen for the actual main-document load, excluding blank/error pages.
    // CDP errors can contain the OAuth URL, so keep them out of diagnostics.
    let failed = || anyhow::anyhow!("unable to open the Chromium authorization page");
    let mut loaded = page
        .event_listener::<EventLoadEventFired>()
        .await
        .map_err(|_| failed())?;
    let main_document = async {
        while loaded.next().await.is_some() {
            let tree = page
                .execute(GetFrameTreeParams::default())
                .await
                .map_err(|_| failed())?;
            let frame = tree.result.frame_tree.frame;
            if frame.unreachable_url.is_some() {
                return Err(failed());
            }
            if frame.url.starts_with("https://") || frame.url.starts_with("http://") {
                return Ok(());
            }
        }
        Err(failed())
    };
    tokio::select! {
        biased;
        result = page.goto(url) => result.map(|_| ()).map_err(|_| failed()),
        result = main_document => result,
    }
}

fn isolated_profile_dir() -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix("crosslane-sso-")
        .tempdir()
        .context("unable to create an isolated Chromium profile")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoginFailure {
    PasswordUpdateRequired,
    InvalidCredentials,
    AccountLocked,
    AccountMismatch,
    UntrustedOrigin,
    DeviceCodeMismatch,
    UnexpectedConsent,
    InteractiveVerification,
}

impl LoginFailure {
    fn from_action(action: &str) -> Option<Self> {
        match action {
            "blocked:password-update-required" => Some(Self::PasswordUpdateRequired),
            "blocked:invalid-credentials" => Some(Self::InvalidCredentials),
            "blocked:account-locked" => Some(Self::AccountLocked),
            "blocked:account-mismatch" => Some(Self::AccountMismatch),
            "blocked:untrusted-origin" => Some(Self::UntrustedOrigin),
            "blocked:device-code-mismatch" => Some(Self::DeviceCodeMismatch),
            "blocked:unexpected-consent" => Some(Self::UnexpectedConsent),
            "blocked:interactive-verification" => Some(Self::InteractiveVerification),
            _ => None,
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::PasswordUpdateRequired => "Kiro SSO: the identity provider requires a password update before sign-in can continue; complete that organization sign-in step, then retry with the current login password",
            Self::InvalidCredentials => "Kiro SSO: the identity provider rejected the login credentials",
            Self::AccountLocked => "Kiro SSO: the identity provider locked the account or blocked further login attempts",
            Self::AccountMismatch => "登录页显示的账号与指定邮箱不符，已停止登录",
            Self::UntrustedOrigin => "Kiro 登录跳转到不支持的身份提供商，未填写凭据。请使用 --device-headless false 手动授权",
            Self::DeviceCodeMismatch => "Kiro 授权页设备码与本次登录不符，已停止授权",
            Self::UnexpectedConsent => "AWS 授权页的应用或服务与 crosslane 的 Kiro 登录不符，已停止授权",
            Self::InteractiveVerification => "Kiro 登录需要 MFA、验证码或其他人工验证，请使用 --device-headless false 手动授权",
        }
    }
}

fn spawn_kiro_injector(
    drivers: &mut JoinSet<()>,
    page: Page,
    script: LoginScript,
    headful: bool,
    failure: oneshot::Sender<LoginFailure>,
) -> AbortHandle {
    drivers.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(600));
        let mut last_action: Option<String> = None;
        let mut evaluate_error_logged = false;
        let mut navigation_error_logged = false;
        loop {
            interval.tick().await;
            let expression = if script.device {
                match page.url().await {
                    Ok(Some(url)) if url != "about:blank" => script.expression(&url),
                    Ok(_) => continue,
                    Err(_) => return,
                }
            } else {
                script.expression("")
            };
            match page.evaluate(expression).await {
                Ok(result) => {
                    evaluate_error_logged = false;
                    navigation_error_logged = false;
                    if let Ok(action) = result.into_value::<String>() {
                        if let Some(reason) = LoginFailure::from_action(&action) {
                            if !headful {
                                tracing::info!(reason = %action, "Kiro SSO requires operator action");
                                let _ = failure.send(reason);
                                return;
                            }
                        }
                        if last_action.as_deref() != Some(action.as_str()) {
                            if let Some(stage) = action.strip_prefix("waiting:") {
                                tracing::info!(%stage, "SSO browser automation waiting");
                            } else {
                                tracing::info!(%action, "SSO browser automation advanced");
                            }
                            last_action = Some(action);
                        }
                    }
                }
                // A disconnected target cannot accept another command. Drop
                // the failure sender to wake the OAuth callback waiter.
                Err(CdpError::ChannelSendError(ChannelError::Send(_))) => return,
                Err(error) if is_navigation_context_error(&error.to_string()) => {
                    // A navigation can briefly invalidate the execution context. Log the
                    // first failure and keep polling so the next page can continue login.
                    if !navigation_error_logged {
                        tracing::debug!("SSO browser navigation replaced the execution context; retrying");
                        navigation_error_logged = true;
                    }
                }
                Err(_) if !evaluate_error_logged => {
                    // CDP errors can include the evaluated expression and credentials.
                    tracing::warn!("SSO browser automation step failed");
                    evaluate_error_logged = true;
                }
                Err(_) => {}
            }
        }
    })
}

fn is_navigation_context_error(error: &str) -> bool {
    error.contains("Cannot find context with specified id")
        || error.contains("Execution context was destroyed")
}

struct LoginScript {
    args: String,
    device: bool,
}

impl LoginScript {
    fn new(email: &str, password: &str, user_code: Option<&str>) -> Self {
        Self {
            args: serde_json::json!([email, password, user_code]).to_string(),
            device: user_code.is_some(),
        }
    }

    fn expression(&self, url: &str) -> String {
        let driver = include_str!("kiro_login.js");
        let args = &self.args;
        if !self.device {
            return format!("({driver})(...{args})");
        }
        // Do not send the credential expression to an unknown redirect. Recheck
        // the origin inside the page in case navigation raced the CDP URL read.
        let Some((origin, aws)) = device_origin(url) else {
            return "'blocked:untrusted-origin'".into();
        };
        let origin = serde_json::json!(origin);
        format!("location.origin === {origin} ? ({driver})(...{args},{aws}) : 'waiting:page'")
    }
}

fn device_origin(url: &str) -> Option<(String, bool)> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let aws = match url.domain()?.split('.').collect::<Vec<_>>().as_slice() {
        [_, "awsapps", "com"]
        | [_, "signin", "aws"]
        | [_, "sso", "signin", "aws"]
        | ["signin", "aws", "amazon", "com"]
        | [_, "signin", "aws", "amazon", "com"]
        | ["device", "sso", _, "amazonaws", "com"]
        | ["device", "sso", _, "api", "aws"]
        | ["oidc", _, "amazonaws", "com"]
        | ["oidc", _, "api", "aws"]
        | [_, _, "portal", "amazonaws", "com"]
        | [_, "portal", _, "app", "aws"] => true,
        // Entra can handle organization sign-in, never AWS device consent.
        ["login", "microsoftonline" | "microsoft", "com"] | ["login", "windows", "net"] => false,
        _ => return None,
    };
    Some((url.origin().ascii_serialization(), aws))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::task::JoinHandle;

    async fn fixture_page(html: &'static str) -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move || async move { axum::response::Html(html) }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{address}/"), server)
    }

    #[test]
    fn device_credentials_are_limited_to_https_sign_in_origins() {
        let driver = LoginScript::new("test@example.com", "browser-private", Some("ABCD-EFGH"));
        for url in [
            "https://login.microsoftonline.com.invalid/",
            "http://example.awsapps.com/",
            "https://user@example.awsapps.com/",
            "https://example.awsapps.com:8443/",
            "https://other.amazonaws.com/",
            "data:text/html,hello",
        ] {
            assert_eq!(driver.expression(url), "'blocked:untrusted-origin'");
        }
        for (origin, aws) in [
            ("https://device.sso.us-east-1.amazonaws.com", true),
            ("https://view.awsapps.com", true),
            ("https://us-east-1.signin.aws", true),
            ("https://login.microsoftonline.com", false),
        ] {
            let url = format!("{origin}/start/#/device?user_code=ABCD-EFGH");
            assert_eq!(device_origin(&url), Some((origin.to_string(), aws)));
        }
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_device_browser_handles_code_sign_in_and_consent_in_isolation() {
        let (url, server) = fixture_page("<!doctype html><body></body>").await;
        let mut browser = BrowserSession::launch_page(&url, false).await.unwrap();
        let driver = LoginScript::new("test@example.com", " pass,\"word ", Some("ABCD-EFGH"));
        let aws = "https://example.awsapps.com/start/#/device?user_code=ABCD-EFGH";
        let sign_in = "https://us-east-1.signin.aws/platform/d-example/login";
        let entra = "https://login.microsoftonline.com/tenant/login";
        for (origin, html, stage, submitted) in [
            (
                "https://device.sso.us-east-1.amazonaws.com/",
                r#"<input name="user_code"><button>Continue</button>"#,
                "device-code",
                "ABCD-EFGH",
            ),
            (
                aws,
                "<strong>ABCD-EFGH</strong><button>Confirm and continue</button>",
                "allow-text",
                "clicked",
            ),
            (
                aws,
                "<strong>WXYZ-1234</strong><button>Confirm and continue</button>",
                "blocked:device-code-mismatch",
                "",
            ),
            (
                aws,
                "<button>Confirm and continue</button>",
                "waiting:page",
                "",
            ),
            (
                sign_in,
                r#"<div data-testid="query-param-user-code"><div class="device-verification-user-code">ABCD-EFGH</div></div>
                    <awsui-button data-testid="test-cancel-button"><button type="button" onclick="window.didCancel=true">Cancel</button></awsui-button>
                    <awsui-button data-testid="test-primary-button"><button type="submit">Confirm and continue</button></awsui-button>"#,
                "device-confirm",
                "clicked",
            ),
            (
                sign_in,
                r#"<div data-testid="query-param-user-code"><div class="device-verification-user-code">WXYZ 1234</div></div>
                    <awsui-button data-testid="test-primary-button"><button type="submit">Confirm and continue</button></awsui-button>"#,
                "blocked:device-code-mismatch",
                "",
            ),
            (
                sign_in,
                r#"<div data-testid="query-param-user-code"></div>
                    <awsui-button data-testid="test-primary-button"><button type="submit">Confirm and continue</button></awsui-button>"#,
                "waiting:page",
                "",
            ),
            (
                entra,
                r#"<input name="loginfmt"><button type="submit">Next</button>"#,
                "username",
                "test@example.com",
            ),
            (
                entra,
                r#"<input type="password" name="passwd"><button type="submit">Sign in</button>"#,
                "password",
                " pass,\"word ",
            ),
            (
                aws,
                r#"<awsui-button data-testid="allow-access-button"><button type="submit">Allow access</button></awsui-button>"#,
                "waiting:page",
                "",
            ),
            (
                aws,
                r#"<span data-testid="user-code">AAAA-BBBB</span><button>Confirm and continue</button>"#,
                "blocked:device-code-mismatch",
                "",
            ),
            (
                aws,
                r#"<input name="user_code" value="AAAA-BBBB"><button>Continue</button>"#,
                "blocked:device-code-mismatch",
                "",
            ),
            (
                aws,
                r#"<input name="otp"><button>Continue</button>"#,
                "blocked:interactive-verification",
                "",
            ),
            (
                entra,
                r#"<input type="password" autocomplete="new-password"><button>Confirm</button>"#,
                "blocked:password-update-required",
                "",
            ),
            (
                "https://example.awsapps.com.invalid/",
                r#"<input type="password"><button type="submit">Sign in</button>"#,
                "blocked:untrusted-origin",
                "",
            ),
            (
                "http://login.microsoftonline.com/",
                r#"<input type="password"><button type="submit">Sign in</button>"#,
                "blocked:untrusted-origin",
                "",
            ),
        ] {
            // Simulate the redirect origin without ever navigating outside loopback.
            let driver = driver.expression(origin);
            let script = format!(
                r#"(() => {{
                const location = new URL({});
                document.body.innerHTML = '<form>' + {} + '</form>';
                let submitted = '';
                document.forms[0].onsubmit = e => {{
                    e.preventDefault();
                    submitted = document.querySelector('input')?.value || 'clicked';
                }};
                const action = {driver};
                return [action, window.didCancel ? 'cancelled' : submitted, document.querySelector('input')?.value || ''];
            }})()"#,
                serde_json::json!(origin),
                serde_json::json!(html)
            );
            let [action, value, field] = browser
                .page()
                .evaluate(script)
                .await
                .unwrap()
                .into_value::<[String; 3]>()
                .unwrap();
            assert_eq!(action, stage, "{html}");
            assert_eq!(value, submitted, "{html}");
            if stage.starts_with("blocked:") {
                assert!(field.is_empty() || field == "AAAA-BBBB");
            }
        }
        browser.close().await;
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_device_browser_confirms_code_and_allows_only_crosslane_kiro_access() {
        let (url, server) = fixture_page(
            r#"<!doctype html><form><div class="device-verification-contents">
                <div data-testid="query-param-user-code"><div class="device-verification-user-code">ABCD-EFGH</div></div>
                <awsui-button data-testid="test-cancel-button"><button type="button">Cancel</button></awsui-button>
                <awsui-button data-testid="test-primary-button"><button type="submit">Confirm and continue</button></awsui-button>
            </div></form>"#,
        )
        .await;
        let mut browser = BrowserSession::launch_page(&url, false).await.unwrap();
        let aws = "https://us-east-1.signin.aws/platform/d-example/login";
        let driver =
            LoginScript::new("test@example.invalid", "fixture", Some("ABCD-EFGH")).expression(aws);
        let script = format!(
            r#"(() => {{
                const location = new URL('{aws}');
                const poll = () => ({driver});
                const form = document.forms[0];
                const clicks = [], submits = [];
                form.onclick = event => clicks.push(event.target.innerText);
                form.onsubmit = event => {{
                    event.preventDefault();
                    submits.push(event.submitter.innerText);
                    if (event.submitter.closest('.device-consent-contents')) event.submitter.disabled = true;
                }};
                const consent = (app, ...scopes) => {{
                    form.innerHTML = `<div class="device-consent-contents">
                        <h2>Allow ${{app}} to access your data?</h2>
                        ${{scopes.map(scope => `<div data-testid="scope-expandable-header">
                            <strong>${{scope}}</strong><button type="button" aria-expanded="false">Show details</button>
                        </div>`).join('')}}
                        <awsui-button data-testid="deny-access-button"><button type="button">Deny access</button></awsui-button>
                        <awsui-button data-testid="allow-access-button"><button type="submit">Allow access</button></awsui-button>
                    </div>`;
                    return form.querySelector('button[type="submit"]');
                }};
                const confirm = [poll(), poll()];
                const allow = consent('crosslane', 'Kiro');
                const access = [poll(), poll()];
                allow.disabled = false;
                access.push(poll());
                form.innerHTML = `<div data-testid="consent-success-component" class="device-success-contents">
                    <h2>Request Approved</h2><p>crosslane can now access your data in Kiro.</p></div>`;
                const success = poll();
                consent('crosslane-other', 'Kiro');
                const otherApp = poll();
                consent('crosslane', 'Kiro', 'Other');
                const extraScope = poll();
                consent('crosslane', 'Kiro').disabled = true;
                const disabled = poll();
                return {{ confirm, access, success, otherApp, extraScope, disabled, clicks, submits }};
            }})()"#
        );
        let result = browser
            .page()
            .evaluate(script)
            .await
            .unwrap()
            .into_value::<serde_json::Value>()
            .unwrap();
        browser.close().await;
        server.abort();
        assert_eq!(
            result,
            serde_json::json!({
                "confirm": ["device-confirm", "waiting:page"],
                "access": ["allow", "waiting:page", "waiting:page"],
                "success": "approved",
                "otherApp": "blocked:unexpected-consent",
                "extraScope": "blocked:unexpected-consent",
                "disabled": "waiting:page",
                "clicks": ["Confirm and continue", "Allow access"],
                "submits": ["Confirm and continue", "Allow access"]
            })
        );
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_device_browser_handles_chinese_entra_sign_in_and_checks_identity() {
        let (url, server) = fixture_page(
            r#"<!doctype html><html lang="zh-CN">
            <style>.moveOffScreen { position: absolute; left: -10000px; opacity: 0 }</style>
            <form></form></html>"#,
        )
        .await;
        let mut browser = BrowserSession::launch_page(&url, false).await.unwrap();
        let entra = "https://login.microsoftonline.com/tenant/login";
        let driver = LoginScript::new(
            "test@example.invalid",
            "fixture-password",
            Some("ABCD-EFGH"),
        )
        .expression(entra);
        let pkce = LoginScript::new("test@example.invalid", "fixture", None).expression("");
        let script = format!(
            r#"(() => {{
                const location = new URL('{entra}');
                const poll = () => ({driver});
                const form = document.forms[0];
                const hidden = 'class="moveOffScreen" aria-hidden="true" tabindex="-1"';
                const twice = (drive = poll) => {{
                    const action = drive();
                    drive(); // The same controls can persist while the next page loads.
                    return action;
                }};
                const step = (html, run = twice) => {{
                    form.innerHTML = html;
                    const clicks = [];
                    let submits = 0;
                    form.onclick = event => clicks.push(event.target.value);
                    form.onsubmit = event => {{ event.preventDefault(); submits++; }};
                    const action = run();
                    const fields = [...form.querySelectorAll('input[name]')];
                    return [action, clicks, submits, ...fields.map(el => el.type === 'checkbox' ? el.checked : el.value)];
                }};
                const passwordPage = email => `
                    <div class="identityBanner"><span id="displayName">${{email}}</span></div>
                    <button id="idBtn_Back" type="button" value="后退">后退</button>
                    <input id="i0116" name="loginfmt" type="text" ${{hidden}}>
                    <input id="i0118" name="passwd" type="password" autocomplete="current-password">
                    <input id="idSIButton9" type="submit" value="登录">`;
                const kmsi = `<h1>保持登录状态?</h1>
                    <input id="KmsiCheckboxField" name="DontShowAgain" type="checkbox">
                    <input id="idBtn_Back" type="button" value="否">`;
                const yes = '<input id="idSIButton9" type="submit" value="是">';
                return [
                    step(`<input id="i0116" name="loginfmt" type="email">
                          <input id="i0118" name="passwd" type="password" ${{hidden}}>
                          <input id="idSIButton9" type="submit" value="下一步">`),
                    step(passwordPage('test@example.invalid')),
                    step(kmsi, () => {{
                        const missing = poll();
                        form.insertAdjacentHTML('beforeend', yes);
                        const button = form.querySelector('#idSIButton9');
                        button.disabled = true;
                        const disabled = poll();
                        button.disabled = false;
                        return [missing, disabled, poll(), poll()];
                    }}),
                    step(passwordPage('other@example.invalid')),
                    step('<h1>是否继续?</h1>' + yes),
                    step(kmsi + '<input id="idSIButton9" type="submit" value="登录">'),
                    step('<h1>Stay signed in?</h1><input id="idSIButton9" type="submit" value="Yes">'),
                    step(kmsi + yes, () => twice(() => ({pkce})))
                ];
            }})()"#
        );
        let steps = browser
            .page()
            .evaluate(script)
            .await
            .unwrap()
            .into_value::<serde_json::Value>()
            .unwrap();
        browser.close().await;
        server.abort();
        assert_eq!(
            steps,
            serde_json::json!([
                ["username", ["下一步"], 1, "test@example.invalid", ""],
                ["password", ["登录"], 1, "", "fixture-password"],
                [
                    ["waiting:page", "waiting:page", "kmsi", "waiting:page"],
                    ["是"],
                    1,
                    false
                ],
                ["blocked:account-mismatch", [], 0, "", ""],
                ["waiting:page", [], 0],
                ["waiting:page", [], 0, false],
                ["kmsi", ["Yes"], 1],
                ["kmsi", ["否"], 0, false]
            ])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_observes_a_login_form_after_delayed_in_page_navigation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            let html = r#"<!doctype html><body><script>
            window.addEventListener('hashchange', () => {
                document.body.innerHTML = '<form><input name="loginfmt"><button type="submit">Next</button></form>';
                document.forms[0].onsubmit = event => {
                    event.preventDefault();
                    window.submitted = document.querySelector('input').value;
                };
            });
            window.addEventListener('load', () => setTimeout(() => location.hash = 'sign-in', 20));
            </script>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            drop(stream);
            // Deliberately starve the single-threaded CDP handler while the
            // external browser loads the document and changes its fragment.
            std::thread::sleep(Duration::from_millis(400));
        });
        let mut session = timeout(
            Duration::from_secs(10),
            BrowserSession::launch_kiro(&url, "test@example.invalid", "fixture", false),
        )
        .await
        .unwrap()
        .unwrap();
        let submitted = timeout(Duration::from_secs(5), async {
            loop {
                if session
                    .page()
                    .evaluate("window.submitted === 'test@example.invalid'")
                    .await
                    .unwrap()
                    .into_value::<bool>()
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        let profile = session.process.profile_path();
        session.close().await;
        server.await.unwrap();
        assert!(submitted.is_ok());
        assert!(session.process.child().try_wait().unwrap().is_some());
        assert!(!profile.exists());
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn unreachable_authorization_page_is_not_a_successful_load() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/?state=private-fixture",
            listener.local_addr().unwrap()
        );
        drop(listener);
        let result = timeout(
            Duration::from_secs(10),
            BrowserSession::launch_page(&url, false),
        )
        .await
        .unwrap();
        let error = result.err().expect("a Chromium error page must fail setup");
        assert!(error.to_string().contains("unable to open"));
        assert!(!format!("{error:#}").contains("private-fixture"));
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn exiting_chromium_stops_the_kiro_login_observer() {
        let mut session =
            BrowserSession::launch_kiro("about:blank", "test@example.invalid", "fixture", false)
                .await
                .unwrap();
        let failure = session.take_kiro_failure().unwrap();
        session.browser.close().await.unwrap();
        session.process.child().wait().await.unwrap();
        timeout(Duration::from_secs(3), failure)
            .await
            .expect("the observer should stop before the login timeout")
            .expect_err("browser exit must not be reported as a credentials error");
        session.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn aborted_kiro_login_reaps_only_its_browser_group_and_profile() {
        let mut other = BrowserSession::launch_page("about:blank", false)
            .await
            .unwrap();
        for device in [false, true] {
            let mut session = if device {
                BrowserSession::launch_kiro_device(
                    "about:blank",
                    "test@example.invalid",
                    "fixture",
                    "ABCD-EFGH",
                )
                .await
                .unwrap()
            } else {
                BrowserSession::launch_kiro("about:blank", "test@example.invalid", "fixture", false)
                    .await
                    .unwrap()
            };
            let id = session.process.child().id().unwrap() as libc::pid_t;
            let profile = session.process.profile_path();
            // SAFETY: signal 0 checks for a process group without sending a signal.
            assert_eq!(unsafe { libc::killpg(id, 0) }, 0);
            if device {
                session.abort().await;
                assert!(session.process.child().try_wait().unwrap().is_some());
            } else {
                let task = tokio::spawn(async move {
                    let _session = session;
                    std::future::pending::<()>().await;
                });
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            }
            timeout(Duration::from_secs(5), async {
                loop {
                    // SAFETY: as above, probes only this browser's group.
                    if !profile.exists() && unsafe { libc::killpg(id, 0) } != 0 {
                        assert_eq!(
                            std::io::Error::last_os_error().raw_os_error(),
                            Some(libc::ESRCH)
                        );
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("cancelled Chromium and its profile should be gone");
            assert!(other.process.child().try_wait().unwrap().is_none());
            other.page().evaluate("1 + 1").await.unwrap();
        }
        other.close().await;
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn stalled_authorization_page_times_out_and_reaps_chromium() {
        // Accept TCP but never return the authorization document.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/?state=private-fixture",
            listener.local_addr().unwrap()
        );
        let mut session = BrowserSession::launch_page("about:blank", false)
            .await
            .unwrap();
        let profile = session.process.profile_path();
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = timeout(
            Duration::from_secs(8),
            open_authorization_page(&mut session.process, &mut session.browser, &url, deadline),
        )
        .await
        .unwrap();
        let error = result.expect_err("authorization must time out");
        assert!(error.to_string().contains("initialization timed out"));
        assert!(!format!("{error:#}").contains("private-fixture"));
        assert!(session.process.child().try_wait().unwrap().is_some());
        drop(session);
        assert!(!profile.exists());
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn shutdown_reaps_chromium_even_after_losing_the_driver() {
        let mut session = BrowserSession::launch_page("about:blank", false)
            .await
            .unwrap();
        session.drivers.shutdown().await;
        assert!(session.process.child().try_wait().unwrap().is_none());
        timeout(CLOSE_TIMEOUT + process::KILL_TIMEOUT, session.close())
            .await
            .unwrap();
        assert!(session.process.child().try_wait().unwrap().is_some());
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_password_update_page_fails_without_filling_or_submitting_fields() {
        let (url, server) = fixture_page(
            r#"<form onsubmit="event.preventDefault();window.submitted=true">
            <input type="password" id="currentPassword" name="currentpasswd">
            <input type="password" id="newPassword" name="newpasswd">
            <input type="password" id="confirmNewPassword" name="confirmnewpasswd">
            <input type="submit" id="idSIButton9"></form>"#,
        )
        .await;
        let mut browser =
            BrowserSession::launch_kiro(&url, "test@example.invalid", "fixture-secret", false)
                .await
                .unwrap();
        let reason = tokio::time::timeout(
            Duration::from_secs(10),
            browser.take_kiro_failure().unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reason, LoginFailure::PasswordUpdateRequired);
        let untouched = browser
            .page()
            .evaluate("!window.submitted && [...document.querySelectorAll('input[type=password]')].every(x => !x.value)")
            .await
            .unwrap()
            .into_value::<bool>()
            .unwrap();
        browser.close().await;
        server.abort();
        assert!(untouched);
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_normal_password_page_submits_the_same_single_login_password() {
        let (url, server) = fixture_page(
            r#"<form onsubmit="event.preventDefault();window.submitted=true">
            <input type="password" id="i0118" name="passwd">
            <input type="submit" id="idSIButton9"></form>"#,
        )
        .await;
        let password = "  fixture,\"中文🙂  ";
        let mut browser =
            BrowserSession::launch_kiro(&url, "test@example.invalid", password, false)
                .await
                .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let result = browser
                    .page()
                    .evaluate("window.submitted ? document.querySelector('#i0118').value : null")
                    .await
                    .unwrap();
                if let Ok(value) = result.into_value::<String>() {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        browser.close().await;
        server.abort();
        assert_eq!(received.unwrap(), password);
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_allow_clicks_the_form_button_on_wrapped_and_legacy_pages() {
        let (url, server) = fixture_page("<!doctype html><body></body>").await;
        let mut browser = BrowserSession::launch_page(&url, false).await.unwrap();
        let script =
            LoginScript::new("test@example.invalid", "fixture-password", None).expression("");
        for (control, expected_action, expected_submitter) in [
            (
                r#"<awsui-button data-testid="allow-access-button">
                    <button type="button" onclick="window.submittedBy='cancel'">Cancel</button>
                    <button id="allow" type="submit">Allow access</button>
                </awsui-button>"#,
                "allow",
                Some("allow"),
            ),
            (
                r#"<button data-testid="allow-access-button" id="legacy" type="submit">Allow access</button>"#,
                "allow",
                Some("legacy"),
            ),
            (
                r#"<input id="cli_login_button" type="submit" value="Allow access">"#,
                "allow",
                Some("cli_login_button"),
            ),
            (
                r#"<button id="text-only" type="submit">Allow access</button>"#,
                "allow-text",
                Some("text-only"),
            ),
            (
                r#"<awsui-button data-testid="allow-access-button" aria-disabled="true">
                    <button id="disabled" type="submit">Allow access</button>
                </awsui-button>"#,
                "waiting:page",
                None,
            ),
        ] {
            let form = format!(
                r#"<form onsubmit="event.preventDefault(); window.submittedBy=event.submitter.id">{control}</form>"#
            );
            browser
                .page()
                .evaluate(format!(
                    "window.submittedBy = null; document.body.innerHTML = {}",
                    serde_json::to_string(&form).unwrap()
                ))
                .await
                .unwrap();
            let action = browser
                .page()
                .evaluate(script.clone())
                .await
                .unwrap()
                .into_value::<String>()
                .unwrap();
            let submitter = browser
                .page()
                .evaluate("window.submittedBy || ''")
                .await
                .unwrap()
                .into_value::<String>()
                .unwrap();
            assert_eq!(action, expected_action, "{control}");
            assert_eq!(
                submitter,
                expected_submitter.unwrap_or_default(),
                "{control}"
            );
        }
        browser.close().await;
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn kiro_invalid_credentials_page_returns_a_specific_failure() {
        let (url, server) = fixture_page(
            r#"<div id="passwordError" role="alert">Your account or password is incorrect.</div>
            <input type="password" name="passwd" value="already-submitted">"#,
        )
        .await;
        let mut browser =
            BrowserSession::launch_kiro(&url, "test@example.invalid", "fixture-secret", false)
                .await
                .unwrap();
        let reason = tokio::time::timeout(
            Duration::from_secs(10),
            browser.take_kiro_failure().unwrap(),
        )
        .await;
        browser.close().await;
        server.abort();
        assert_eq!(reason.unwrap().unwrap(), LoginFailure::InvalidCredentials);
    }

    #[test]
    fn navigation_errors_are_distinct_from_real_browser_failures() {
        assert!(is_navigation_context_error(
            "Error -32000: Cannot find context with specified id"
        ));
        assert!(is_navigation_context_error(
            "Execution context was destroyed, most likely because of a navigation"
        ));
        for error in [
            "Browser connection closed",
            "Evaluation timed out",
            "Error -32000: Permission denied",
        ] {
            assert!(!is_navigation_context_error(error));
        }
    }

    #[test]
    fn chromium_profiles_are_unique_and_removed_after_close() {
        let first = isolated_profile_dir().expect("first profile");
        let second = isolated_profile_dir().expect("second profile");
        assert_ne!(first.path(), second.path());

        let first_path = first.path().to_path_buf();
        first.close().expect("remove first profile");
        assert!(!first_path.exists());
    }

    #[tokio::test]
    #[ignore = "requires a local Chromium executable"]
    async fn chromium_sessions_isolate_accounts_on_the_same_origin() {
        let (url, server) = fixture_page("<!doctype html><body></body>").await;
        let mut previous_profile = None;
        for account in ["first", "second"] {
            let mut session = BrowserSession::launch_page(&url, false).await.unwrap();
            let profile = session.process.profile_path();
            let state = session
                .page()
                .evaluate(format!(
                    r#"(() => {{
                        const read = () => [document.cookie, localStorage.getItem('account'), sessionStorage.getItem('account')];
                        const before = read();
                        document.cookie = 'account={account}; Path=/; Max-Age=3600';
                        localStorage.setItem('account', '{account}');
                        sessionStorage.setItem('account', '{account}');
                        return [before, read()];
                    }})()"#
                ))
                .await;
            session.close().await;
            assert!(session.process.child().try_wait().unwrap().is_some());
            assert!(!profile.exists());
            assert_ne!(previous_profile.as_ref(), Some(&profile));
            previous_profile = Some(profile);
            assert_eq!(
                state.unwrap().into_value::<serde_json::Value>().unwrap(),
                serde_json::json!([
                    ["", null, null],
                    [format!("account={account}"), account, account]
                ])
            );
        }
        server.abort();
    }
}
