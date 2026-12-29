//! Kiro device login. The daemon owns the browser, AWS polling and account storage.

use anyhow::{anyhow, Context, Result};
use crosslane_ipc::protocol::{method, AccountSummary};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

use super::{
    kiro_sso, print_json, read_batch_source, read_password_line, AdminClient,
    ProviderLoginCancelled,
};

pub(super) struct Options {
    pub start_url: Option<String>,
    pub region: String,
    pub headless: bool,
    pub json: bool,
}

#[derive(Deserialize)]
struct Started {
    id: String,
    challenge: Option<Challenge>,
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

impl Options {
    pub(super) async fn add(
        self,
        client: &mut AdminClient,
        email: Option<String>,
        batch: Option<String>,
    ) -> Result<()> {
        let rows = match batch {
            Some(file) => Some(kiro_sso::parse_csv(&read_batch_source(&file).await?)?),
            None => None,
        };
        if self.headless {
            // Check once, before sending any row's password to the daemon.
            let capabilities: Value = client.call(method::V2_CAPABILITIES, json!({})).await?;
            if capabilities["kiro_headless_device_flow"] != true {
                return Err(anyhow!("当前 daemon 不支持 Kiro 无头设备登录，请升级到支持 SSO 的版本，或使用 --device-headless false 手动授权"));
            }
        }
        if let Some(rows) = rows {
            return self.batch(client, rows).await;
        }
        let password = if self.headless {
            Some(read_password_line().await?)
        } else {
            None
        };
        let mut interrupted = false;
        let account = self
            .login(
                client,
                email.as_deref(),
                password,
                !self.headless,
                &mut interrupted,
            )
            .await?;
        if self.json {
            print_json(&account)?;
        } else {
            println!("已添加 {}（{}）", account.email, account.id);
        }
        Ok(())
    }

    async fn batch(&self, client: &mut AdminClient, rows: Vec<(String, String)>) -> Result<()> {
        let count = rows.len();
        let mut accounts = Vec::new();
        let mut errors = Vec::new();
        let mut cancelled = false;
        // At most one isolated browser or outstanding manual challenge per batch.
        for (index, (email, password)) in rows.into_iter().enumerate() {
            eprintln!("[{}/{}] 正在添加 Kiro 账号 {email}", index + 1, count);
            let password = self.headless.then_some(password);
            match self
                .login(client, Some(&email), password, false, &mut cancelled)
                .await
            {
                Ok(account) => {
                    if !self.json {
                        println!("已添加 {}（{}）", account.email, account.id);
                    }
                    eprintln!("[{}/{}] Kiro 账号 {email} 添加成功", index + 1, count);
                    accounts.push(account);
                }
                Err(error) => {
                    eprintln!("{email} 登录失败：{error}");
                    errors.push(format!("{email}: {error}"));
                    cancelled |= error.is::<ProviderLoginCancelled>();
                }
            }
            // An in-flight save may complete after Ctrl+C. Report it but never
            // start another row after the operator interrupted the batch.
            if cancelled {
                break;
            }
        }
        if self.json {
            print_json(&json!({
                "accounts": accounts, "errors": errors, "complete": !cancelled && errors.is_empty(),
                "cancelled": cancelled, "skipped": count - accounts.len() - errors.len(),
            }))?;
        }
        if cancelled {
            return Err(ProviderLoginCancelled.into());
        }
        if !errors.is_empty() {
            return Err(anyhow!("{} 个 Kiro 账号登录失败", errors.len()));
        }
        Ok(())
    }

    async fn login(
        &self,
        client: &mut AdminClient,
        email: Option<&str>,
        password: Option<String>,
        interactive: bool,
        interrupted: &mut bool,
    ) -> Result<AccountSummary> {
        let mut params = json!({
            "provider": "kiro", "auth": "device-flow", "start_url": self.start_url,
            "region": self.region, "email": email,
        });
        if let Some(password) = password {
            params["auth"] = json!("device-flow-headless");
            params["browser"] = json!({"password": password});
        }
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);
        let login: Started = {
            // Once sent, the start RPC can create a browser even if the client
            // disconnects. Obtain its ID so an early Ctrl+C can still cancel it.
            let start = client.call(method::V2_LOGIN_START, params);
            tokio::pin!(start);
            tokio::select! {
                biased;
                _ = &mut interrupt => {
                    *interrupted = true;
                    eprintln!("正在取消 Kiro 设备登录…");
                    start.await?
                }
                result = &mut start => result?,
            }
        };
        let task = json!({"provider": "kiro", "task_id": login.id});
        let result = if *interrupted {
            Err(ProviderLoginCancelled.into())
        } else {
            tokio::select! {
                biased;
                _ = interrupt => {
                    *interrupted = true;
                    Err(ProviderLoginCancelled.into())
                }
                result = async {
                    self.show_instructions(login.challenge)?;
                    wait(client, &task, email, interactive).await
                } => result,
            }
        };
        match result {
            Ok(account) => Ok(account),
            Err(error) => {
                // A concurrent commit may already have won the cancellation race.
                match client
                    .call::<Progress>(method::V2_LOGIN_CANCEL, task.clone())
                    .await
                {
                    Ok(Progress::Authorized { account }) => Ok(account),
                    Ok(Progress::Saving) => wait(client, &task, email, interactive).await,
                    _ => Err(error),
                }
            }
        }
    }

    fn show_instructions(&self, challenge: Option<Challenge>) -> Result<()> {
        if self.headless {
            eprintln!("daemon 正在使用无头 Chromium 完成 Kiro 设备授权。");
        } else {
            let challenge = challenge.context("daemon 未返回 Kiro 设备授权信息")?;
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
        }
        eprintln!("等待授权，请保持终端打开。按 Ctrl+C 取消。");
        Ok(())
    }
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

async fn wait(
    client: &mut AdminClient,
    task: &Value,
    email: Option<&str>,
    interactive: bool,
) -> Result<AccountSummary> {
    let mut email_sent = false;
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
            Progress::SelectingProfile { .. } if !interactive => {
                return Err(anyhow!(
                    "需要手动选择 Kiro Profile，请单独使用 --auth device-flow --email <邮箱> 登录"
                ));
            }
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
                if user_id.trim().is_empty() || email_sent {
                    return Err(anyhow!("Kiro 设备登录缺少用户 ID 或重复请求登记邮箱"));
                }
                // Older daemons can still request a local label. Use only
                // the address supplied for this task, never another CSV row.
                answer["email"] = match email {
                    Some(local) => json!(local),
                    None if interactive => {
                        eprintln!("Kiro 未返回完整邮箱。请核对已授权的用户 ID {user_id:?}，输入该账号的本地登记邮箱，留空取消：");
                        json!(read_answer().await?)
                    }
                    None => return Err(anyhow!("Kiro 设备登录缺少本地登记邮箱")),
                };
                email_sent = true;
            }
        }
        client
            .call::<Value>(method::V2_LOGIN_CONFIRM, answer)
            .await?;
    }
}
