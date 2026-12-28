//! Chromium automation used only by the full SSO build.

use anyhow::{Context, Result};
use chromiumoxide::cdp::browser_protocol::page::{EventLoadEventFired, GetFrameTreeParams};
use chromiumoxide::error::{CdpError, ChannelError};
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures::StreamExt;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{timeout, timeout_at, Instant};

// The SSO callback timer only starts after the page is ready. Bound the
// entire setup separately, including the DevTools connection and navigation.
const SETUP_TIMEOUT: Duration = Duration::from_secs(40);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Owns Chromium and the two background drivers needed during login.
pub struct BrowserSession {
    // Dropping the set aborts both drivers, even when setup is cancelled.
    drivers: JoinSet<()>,
    browser: Browser,
    page: Page,
    injector: Option<AbortHandle>,
    kiro_failure: Option<oneshot::Receiver<LoginFailure>>,
    profile_dir: Option<TempDir>,
}

impl BrowserSession {
    pub async fn launch_kiro(
        authorize_url: &str,
        email: &str,
        password: &str,
        headful: bool,
    ) -> Result<Self> {
        let mut session = Self::launch_page(authorize_url, headful).await?;
        let (failure, receiver) = oneshot::channel();
        session.kiro_failure = Some(receiver);
        session.injector = Some(spawn_kiro_injector(
            &mut session.drivers,
            session.page.clone(),
            email,
            password,
            headful,
            failure,
        )?);
        Ok(session)
    }

    /// Launch an isolated browser for an authorization flow driven by its caller.
    pub async fn launch_page(authorize_url: &str, headful: bool) -> Result<Self> {
        // Chromiumoxide otherwise reuses /tmp/chromiumoxide-runner. A unique
        // profile prevents concurrent or sequential SSO logins from inheriting
        // another account's browser process, cookies, or local storage.
        let profile_dir = isolated_profile_dir()?;
        let mut builder = BrowserConfig::builder()
            .user_data_dir(profile_dir.path())
            .window_size(1100, 800)
            .launch_timeout(Duration::from_secs(20));
        if std::env::var("CROSSLANE_CHROMIUM_NO_SANDBOX").as_deref() == Ok("1") {
            builder = builder.no_sandbox();
        }
        if headful {
            builder = builder.with_head();
        }
        let config = builder
            .build()
            .map_err(|error| anyhow::anyhow!("invalid Chromium configuration: {error}"))?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let (mut browser, mut events) = timeout_at(deadline, Browser::launch(config))
            .await
            .context("Chromium launch timed out")?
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
        let page = open_authorization_page(&mut browser, authorize_url, deadline).await?;
        tracing::info!(headful, "isolated Chromium authorization browser launched");
        Ok(Self {
            drivers,
            browser,
            page,
            injector: None,
            kiro_failure: None,
            profile_dir: Some(profile_dir),
        })
    }

    pub fn page(&self) -> &Page {
        &self.page
    }

    pub(super) fn take_kiro_failure(&mut self) -> Option<oneshot::Receiver<LoginFailure>> {
        self.kiro_failure.take()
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
            self.browser.wait().await?;
            Ok::<_, anyhow::Error>(())
        };
        match timeout(CLOSE_TIMEOUT, close).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "unable to close Chromium cleanly");
                kill_browser(&mut self.browser).await;
            }
            Err(_) => {
                tracing::warn!("Chromium shutdown timed out");
                kill_browser(&mut self.browser).await;
            }
        }
        self.drivers.abort_all();
        if let Some(profile_dir) = self.profile_dir.take() {
            if let Err(error) = profile_dir.close() {
                tracing::warn!(%error, "unable to remove isolated Chromium profile");
            }
        }
    }
}

async fn open_authorization_page(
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
    kill_browser(browser).await;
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

async fn kill_browser(browser: &mut Browser) {
    // Browser::kill sends the signal and waits for the child, independently
    // of the DevTools connection. Chromiumoxide also enables kill_on_drop.
    match timeout(KILL_TIMEOUT, browser.kill()).await {
        Ok(Some(Err(error))) => tracing::warn!(%error, "unable to kill Chromium"),
        Err(_) => tracing::warn!("timed out waiting for killed Chromium"),
        Ok(_) => {}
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
}

impl LoginFailure {
    fn from_action(action: &str) -> Option<Self> {
        match action {
            "blocked:password-update-required" => Some(Self::PasswordUpdateRequired),
            "blocked:invalid-credentials" => Some(Self::InvalidCredentials),
            "blocked:account-locked" => Some(Self::AccountLocked),
            _ => None,
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::PasswordUpdateRequired => "Kiro SSO: the identity provider requires a password update before sign-in can continue; complete that organization sign-in step, then retry with the current login password",
            Self::InvalidCredentials => "Kiro SSO: the identity provider rejected the login credentials",
            Self::AccountLocked => "Kiro SSO: the identity provider locked the account or blocked further login attempts",
        }
    }
}

fn spawn_kiro_injector(
    drivers: &mut JoinSet<()>,
    page: Page,
    email: &str,
    password: &str,
    headful: bool,
    failure: oneshot::Sender<LoginFailure>,
) -> Result<AbortHandle> {
    let email = serde_json::to_string(email)?;
    let password = serde_json::to_string(password)?;
    let script = automation_script(&email, &password);
    Ok(drivers.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(600));
        let mut last_action: Option<String> = None;
        let mut evaluate_error_logged = false;
        let mut navigation_error_logged = false;
        loop {
            interval.tick().await;
            match page.evaluate(script.clone()).await {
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
                        tracing::debug!(%error, "SSO browser navigation replaced the execution context; retrying");
                        navigation_error_logged = true;
                    }
                }
                Err(error) if !evaluate_error_logged => {
                    tracing::warn!(%error, "SSO browser automation step failed");
                    evaluate_error_logged = true;
                }
                Err(_) => {}
            }
        }
    }))
}

fn is_navigation_context_error(error: &str) -> bool {
    error.contains("Cannot find context with specified id")
        || error.contains("Execution context was destroyed")
}

fn automation_script(email: &str, password: &str) -> String {
    let driver = include_str!("kiro_login.js");
    format!("({driver})({email},{password})")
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
        let profile = session.profile_dir.as_ref().unwrap().path().to_owned();
        session.close().await;
        server.await.unwrap();
        assert!(submitted.is_ok());
        assert!(session.browser.try_wait().unwrap().is_some());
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
        session.browser.wait().await.unwrap();
        timeout(Duration::from_secs(3), failure)
            .await
            .expect("the observer should stop before the login timeout")
            .expect_err("browser exit must not be reported as a credentials error");
        session.close().await;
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
        let profile = session.profile_dir.as_ref().unwrap().path().to_owned();
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = timeout(
            Duration::from_secs(8),
            open_authorization_page(&mut session.browser, &url, deadline),
        )
        .await
        .unwrap();
        let error = result.expect_err("authorization must time out");
        assert!(error.to_string().contains("initialization timed out"));
        assert!(!format!("{error:#}").contains("private-fixture"));
        assert!(session.browser.try_wait().unwrap().is_some());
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
        assert!(session.browser.try_wait().unwrap().is_none());
        timeout(CLOSE_TIMEOUT + KILL_TIMEOUT, session.close())
            .await
            .unwrap();
        assert!(session.browser.try_wait().unwrap().is_some());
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
        let script = automation_script(r#""test@example.invalid""#, r#""fixture-password""#);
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
}
