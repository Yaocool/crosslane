//! Kiro device authorization, with optional daemon-side Chromium sign-in.

use std::sync::Arc;
use std::time::Duration;

use crosslane_core::account::Account;
use crosslane_ipc::protocol::RpcError;
use crosslane_kiro::UsageLimits;
use serde::Deserialize;
use serde_json::{json, Value};

use super::super::{accounts, Handled};
use crate::providers::kiro_login::{Login, Phase};
use crate::sso::device::{self, Failure, Grant, Mode};
use crate::state::AppState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    provider: String,
    auth: String,
    start_url: Option<String>,
    region: String,
    email: Option<String>,
    browser: Option<BrowserCredentials>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserCredentials {
    password: String,
}

fn email(value: &str) -> Result<String, RpcError> {
    let value = value.trim();
    if value.len() > 254
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
        || !matches!(value.split_once('@'), Some((name, domain))
            if !name.is_empty() && !domain.is_empty() && !domain.contains('@'))
    {
        return Err(RpcError::bad_params("invalid Kiro email address"));
    }
    Ok(value.to_ascii_lowercase())
}

pub(crate) async fn start(
    state: &Arc<AppState>,
    params: Value,
) -> Result<(Value, Arc<Login>), RpcError> {
    let input: Start = serde_json::from_value(params)
        .map_err(|_| RpcError::bad_params("invalid Kiro device login parameters"))?;
    if input.provider != "kiro" {
        return Err(RpcError::bad_params("expected Kiro device-flow login"));
    }
    let expected = input.email.as_deref().map(email).transpose()?;
    match (input.auth.as_str(), &input.browser) {
        ("device-flow", None) => {}
        ("device-flow-headless", Some(browser)) if expected.is_some() && !browser.password.is_empty() => {
            if !cfg!(feature = "sso") {
                return Err(RpcError::bad_params("Kiro headless device login requires a daemon built with SSO browser support"));
            }
        }
        _ => return Err(RpcError::bad_params("Kiro device-flow-headless requires an email and browser password; manual device-flow does not accept a password")),
    }
    let reservation = expected
        .as_deref()
        .map(|email| state.providers.kiro_logins.reserve(email))
        .transpose()?;
    if let Some(address) = &expected {
        if state.with_accounts(|store| store.find(address).is_some()) {
            return Err(RpcError::bad_params(format!(
                "account already exists: {address}"
            )));
        }
    }
    let start_url = input
        .start_url
        .unwrap_or_else(|| state.config.current().sso.start_url.clone());
    if start_url.trim().is_empty() {
        return Err(RpcError::bad_params(
            "请提供 --start-url 或设置 [sso].start_url",
        ));
    }
    let endpoint = device::endpoint(&input.region).map_err(RpcError::bad_params)?;
    #[cfg(test)]
    let endpoint = state
        .providers
        .kiro_logins
        .test_endpoint
        .get()
        .cloned()
        .unwrap_or(endpoint);
    let (grant, challenge) = device::start(endpoint, input.region, start_url.trim())
        .await
        .map_err(RpcError::bad_params)?;
    let login = state.providers.kiro_logins.create(&state.shutdown)?;
    let mut result = login.status();
    let mode = match input.browser {
        #[cfg(feature = "sso")]
        Some(browser) => Mode::Headless {
            challenge,
            email: expected.clone().expect("validated browser email"),
            password: browser.password,
            timeout: Duration::from_secs(state.config.current().sso.login_timeout_secs),
        },
        #[cfg(not(feature = "sso"))]
        Some(_) => unreachable!("browser support checked before starting OIDC"),
        None => {
            result["challenge"] = json!(challenge);
            Mode::Manual
        }
    };
    let state = Arc::clone(state);
    let owner = Arc::clone(&login);
    let finished = login.finished.clone().drop_guard();
    tokio::spawn(async move {
        let phase = crate::sso::with_cleanup(run(&state, &login, grant, mode, expected))
            .await
            .unwrap_or_else(|error| Phase::Failed {
                error: error.message,
            });
        drop(reservation);
        login.set(phase);
        drop(finished);
        // Retain a terminal snapshot briefly for late status requests.
        let weak = Arc::downgrade(&state);
        drop(state);
        tokio::time::sleep(Duration::from_secs(60)).await;
        if let Some(state) = weak.upgrade() {
            state.providers.kiro_logins.remove(&login.id);
        }
    });
    Ok((result, owner))
}

async fn run(
    state: &Arc<AppState>,
    login: &Login,
    grant: Grant,
    mode: Mode,
    expected: Option<String>,
) -> Result<Phase, RpcError> {
    let builder_id = grant.builder_id;
    let credentials = match grant.authorize(mode, &login.cancelled).await {
        Ok(credentials) => credentials,
        Err(Failure::Cancelled) => return Ok(Phase::Cancelled),
        Err(Failure::Expired) => return Ok(Phase::Expired),
        Err(Failure::Denied) => return Ok(Phase::Denied),
        Err(Failure::InvalidClient) => {
            return Err(RpcError::internal(
                "AWS device login client expired or is invalid",
            ))
        }
        Err(Failure::Failed) => return Err(RpcError::internal("AWS device token exchange failed")),
        #[cfg(feature = "sso")]
        Err(Failure::Browser(message)) => return Err(RpcError::internal(message)),
    };
    // The device code is consumed. Keep the credentials only in this future
    // while discovering profiles and (if necessary) waiting for a choice.
    let account = accounts::new_sso_account(String::new(), credentials, vec![]);
    let timeout = Duration::from_secs(
        600.min(
            account
                .credentials
                .expires_at
                .saturating_sub(super::super::now_secs())
                .max(0) as u64,
        ),
    );
    let (account, limits) = tokio::select! {
        _ = login.cancelled.cancelled() => return Ok(Phase::Cancelled),
        _ = tokio::time::sleep(timeout) => return Ok(Phase::Expired),
        result = validate(state, login, account, builder_id, expected) => result?,
    };
    let write = accounts::AccountWrite::for_login(state, login.cancelled.cancelled()).await?;
    if !login.set(Phase::Saving) {
        return Ok(Phase::Cancelled);
    }
    let account = accounts::save_sso_account(write, account, limits).await?;
    Ok(Phase::Authorized { account })
}

async fn validate(
    state: &Arc<AppState>,
    login: &Login,
    mut account: Account,
    builder_id: bool,
    expected: Option<String>,
) -> Result<(Account, UsageLimits), RpcError> {
    let client = state.kiro();
    let profiles = client
        .device_login_profiles(&account, builder_id)
        .await
        .map_err(|_| {
            RpcError::internal(
                "Kiro profile discovery failed; check organization access and device flow settings",
            )
        })?;
    account.profile_arn = Some(match profiles.as_slice() {
        [] => {
            return Err(RpcError::bad_params(
                "no Kiro profile available for device login",
            ))
        }
        [only] => only.clone(),
        _ => {
            login
                .ask(|reply| Phase::SelectingProfile { profiles, reply })
                .await?
        }
    });
    let limits = client.get_usage_limits(&account).await.map_err(|_| {
        RpcError::internal(
            "Kiro account validation failed during usage limits; account was not saved",
        )
    })?;
    let user_id = accounts::authenticated_sso_user_id(&limits)?;
    // Some directories put a display name in the email field. In that case
    // the address from this login is a local label for the stable Kiro ID.
    // Never discard a conflicting or malformed address in favour of a label.
    let actual = limits
        .user_info
        .as_ref()
        .filter(|user| user.email.contains('@'))
        .map(|user| email(&user.email))
        .transpose()?;
    account.email = match (expected, actual) {
        (Some(expected), Some(actual)) if expected != actual => {
            return Err(RpcError::bad_params(
                "Kiro 登录邮箱与指定邮箱不符，未保存账号",
            ))
        }
        (_, Some(actual)) => actual,
        (Some(local), None) => local,
        (None, None) => {
            login
                .ask(|reply| Phase::ConfirmEmail {
                    user_id: user_id.clone(),
                    reply,
                })
                .await?
        }
    };
    account.upstream_user_id = Some(user_id);
    accounts::validate_account_input(&account)?;
    Ok((account, limits))
}

pub(crate) fn confirm(state: &Arc<AppState>, params: Value) -> Handled {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Confirm {
        provider: String,
        task_id: String,
        profile_arn: Option<String>,
        email: Option<String>,
    }
    let input: Confirm = serde_json::from_value(params)
        .map_err(|_| RpcError::bad_params("invalid Kiro device confirmation"))?;
    if input.provider != "kiro" {
        return Err(RpcError::bad_params(
            "only Kiro device logins accept confirmation",
        ));
    }
    state.providers.kiro_logins.get(&input.task_id)?.confirm(
        input.profile_arn,
        input.email.as_deref().map(email).transpose()?,
    )?;
    Ok(json!({"confirmed": true}))
}
