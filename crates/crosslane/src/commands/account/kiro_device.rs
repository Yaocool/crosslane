//! Interactive Kiro login. The daemon handles AWS polling and account storage.

use anyhow::{anyhow, Context, Result};
use crosslane_ipc::protocol::{method, AccountSummary};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

use super::{print_json, AdminClient, ProviderLoginCancelled};

#[derive(Deserialize)]
struct Started {
    id: String,
    challenge: Challenge,
}

#[derive(Deserialize)]
struct Challenge {
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_at: i64,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Progress {
    Pending,
    Saving,
    SelectingProfile { profiles: Vec<String> },
    ConfirmEmail { user_id: String },
    Authorized { account: AccountSummary },
    Expired,
    Denied,
    Failed { error: String },
    Cancelled,
}

pub(super) async fn add(
    client: &mut AdminClient,
    start_url: Option<String>,
    region: String,
    email: Option<String>,
    json: bool,
) -> Result<()> {
    let login: Started = client
        .call(
            method::V2_LOGIN_START,
            json!({
                "provider": "kiro", "auth": "device-flow", "start_url": start_url,
                "region": region, "email": email,
            }),
        )
        .await?;
    let challenge = login.challenge;
    let url = challenge
        .verification_uri_complete
        .as_ref()
        .unwrap_or(&challenge.verification_uri);
    eprintln!("请在任意设备的浏览器打开 {url}");
    eprintln!(
        "核对 Kiro 登录账号和设备码 {} 后授权，过期时间 {}。",
        challenge.user_code,
        crate::output::format_timestamp(challenge.expires_at)
    );
    eprintln!("等待授权，请保持终端打开。按 Ctrl+C 取消。");

    let task = json!({"provider": "kiro", "task_id": login.id});
    let result = tokio::select! {
        result = wait(client, &task) => result,
        _ = tokio::signal::ctrl_c() => Err(ProviderLoginCancelled.into()),
    };
    let account = match result {
        Ok(account) => account,
        Err(error) => {
            // A concurrent commit may already have won the cancellation race.
            match client
                .call::<Progress>(method::V2_LOGIN_CANCEL, task.clone())
                .await
            {
                Ok(Progress::Authorized { account }) => account,
                Ok(Progress::Saving) => wait(client, &task).await?,
                _ => return Err(error),
            }
        }
    };
    if json {
        print_json(&account)?;
    } else {
        println!("已添加 {}（{}）", account.email, account.id);
    }
    Ok(())
}

// Tokio's blocking stdin reader keeps the runtime alive until Enter is pressed.
// A CLI prompt must also let Ctrl+C and the login deadline end the process.
async fn read_answer() -> Result<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let mut line = String::new();
        let result = std::io::stdin().read_line(&mut line).map(|_| line);
        let _ = tx.send(result);
    })?;
    let result = tokio::time::timeout(Duration::from_secs(600), rx)
        .await
        .context("Kiro 设备登录已过期，请重新发起登录")?;
    let line = result.context("读取登录输入失败")??;
    if line.trim().is_empty() {
        return Err(ProviderLoginCancelled.into());
    }
    Ok(line.trim().to_owned())
}

async fn wait(client: &mut AdminClient, task: &Value) -> Result<AccountSummary> {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let progress: Progress = client.call(method::V2_LOGIN_STATUS, task.clone()).await?;
        let mut answer = task.clone();
        match progress {
            Progress::Pending | Progress::Saving => continue,
            Progress::Authorized { account } => return Ok(account),
            Progress::Denied => return Err(anyhow!("用户拒绝了 Kiro 设备授权")),
            Progress::Expired => return Err(anyhow!("Kiro 设备登录已过期，请重新发起登录")),
            Progress::Cancelled => return Err(ProviderLoginCancelled.into()),
            Progress::Failed { error } => return Err(anyhow!("Kiro 设备登录失败：{error}")),
            Progress::SelectingProfile { profiles } => {
                for (index, profile) in profiles.iter().enumerate() {
                    eprintln!("  {}. {profile}", index + 1);
                }
                eprintln!("请选择 Kiro Profile 序号：");
                let index: usize = read_answer()
                    .await?
                    .parse()
                    .context("请输入 Profile 序号")?;
                let profile = index
                    .checked_sub(1)
                    .and_then(|i| profiles.get(i))
                    .context("Profile 序号超出范围")?;
                answer["profile_arn"] = json!(profile);
            }
            Progress::ConfirmEmail { user_id } => {
                eprintln!("Kiro 未返回完整邮箱。请核对已授权的用户 ID {user_id:?}，输入该账号的本地登记邮箱，留空取消：");
                answer["email"] = json!(read_answer().await?);
            }
        }
        client
            .call::<Value>(method::V2_LOGIN_CONFIRM, answer)
            .await?;
    }
}
