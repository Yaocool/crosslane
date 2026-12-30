//! Kiro IAM Identity Center login. CSV and stdin carry one login password.

use anyhow::{anyhow, Result};
use crosslane_ipc::protocol::{method, AccountAddSsoParams, AccountSummary};
use futures::{stream, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::client::{sso_response_timeout, AdminClient};
use crate::output::print_json;

#[derive(Clone, Copy)]
pub(super) struct LoginOptions<'a> {
    pub start_url: &'a str,
    pub region: &'a str,
    pub headful: bool,
    pub tags: &'a [String],
    pub login_timeout_secs: u64,
}

pub(super) struct BatchOptions<'a> {
    pub login: LoginOptions<'a>,
    pub concurrency: usize,
    pub json: bool,
}

/// Both public Kiro commands and CSV rows use this exact RPC contract.
pub(super) async fn add(
    client: &mut AdminClient,
    email: &str,
    password: &str,
    options: LoginOptions<'_>,
    cancel: &CancellationToken,
) -> Result<AccountSummary> {
    let params = AccountAddSsoParams {
        email: email.to_owned(),
        password: password.to_owned(),
        start_url: options.start_url.to_owned(),
        region: options.region.to_owned(),
        headful: options.headful,
        tags: options.tags.to_vec(),
    };
    client
        .login(
            method::ACCOUNT_ADD_SSO,
            serde_json::to_value(params)?,
            sso_response_timeout(options.login_timeout_secs),
            cancel,
        )
        .await
        .map(|(summary, _)| summary)
}

pub(super) async fn run_batch(
    client: &AdminClient,
    rows: Vec<(String, String)>,
    options: BatchOptions<'_>,
    cancel: &CancellationToken,
) -> Result<()> {
    if !(1..=8).contains(&options.concurrency) {
        return Err(anyhow!("并发数必须在 1..=8 之间"));
    }
    let count = rows.len();
    let socket = client.socket_path();
    let login = options.login;
    let mut pending = stream::iter(rows.into_iter().enumerate())
        .take_while(|_| std::future::ready(!cancel.is_cancelled()))
        .map(|(index, (email, password))| {
            let socket = socket.clone();
            async move {
                eprintln!("[{}/{}] 正在添加 Kiro 账号 {email}", index + 1, count);
                let mut client = AdminClient::connect(socket);
                let result = add(&mut client, &email, &password, login, cancel).await;
                (index + 1, email, result)
            }
        })
        .buffer_unordered(options.concurrency);

    let mut failures = Vec::new();
    let mut successes = Vec::new();
    let mut attempted = 0;
    while let Some((index, email, result)) = pending.next().await {
        attempted += 1;
        match result {
            Ok(summary) => {
                if !options.json {
                    println!("已添加 {}（{}）", summary.email, summary.id);
                }
                eprintln!("[{index}/{count}] Kiro 账号 {email} 添加成功");
                successes.push(summary);
            }
            Err(error) if error.is::<super::ProviderLoginCancelled>() => {
                eprintln!("[{index}/{count}] Kiro 账号 {email} 登录已取消");
                cancel.cancel();
            }
            Err(error) => {
                eprintln!("[{index}/{count}] Kiro 账号 {email} 添加失败：{error}");
                failures.push(format!("{email}: {error}"));
            }
        }
    }
    if options.json {
        print_json(&serde_json::json!({
            "accounts": successes,
            "errors": failures,
            "complete": !cancel.is_cancelled() && failures.is_empty(),
            "cancelled": cancel.is_cancelled(),
            "skipped": count - attempted
        }))?;
    }
    if cancel.is_cancelled() {
        return Err(anyhow!("Kiro 批量添加已停止"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} 个账号登录失败：\n{}",
            failures.len(),
            failures.join("\n")
        ))
    }
}

pub(super) fn parse_csv(raw: &str) -> Result<Vec<(String, String)>> {
    crosslane_core::account_csv::parse_kiro_sso_csv(raw).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiro_csv_preserves_the_login_password_and_accepts_bom_crlf_and_quotes() {
        for raw in [
            "email,password\n\"Example@example.com\",\" p,\"\"w \"\n",
            "\u{feff}email,password\r\n\"Example@example.com\",\" p,\"\"w \"\r\n",
            "\nemail,password\n\"Example@example.com\",\" p,\"\"w \"\n",
        ] {
            assert_eq!(
                parse_csv(raw).unwrap(),
                [("example@example.com".into(), " p,\"w ".into())]
            );
        }
        assert_eq!(parse_csv("example@example.com,password").unwrap().len(), 1);
    }

    #[test]
    fn kiro_csv_rejects_copilot_columns_and_invalid_rows_before_login() {
        for raw in [
            "github_username,github_password\nexample,password",
            "username,password\nexample,password",
            "email,new_password\nexample@example.com,password",
            "email,password\nexample@example.com,password,extra",
            "email,password\nexample@example.com,\"unterminated",
        ] {
            assert!(parse_csv(raw).is_err());
        }
    }
}
