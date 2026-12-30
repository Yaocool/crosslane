//! 管理面 Unix socket 客户端。

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use crosslane_core::config::SsoConfig;
use crosslane_ipc::protocol::{decode_line, encode_line, method, Request, Response, RpcError};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{unix::OwnedWriteHalf, UnixStream};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) struct ProviderLoginCancelled;

impl std::fmt::Display for ProviderLoginCancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("登录已取消")
    }
}

impl std::error::Error for ProviderLoginCancelled {}

/// 管理面客户端。
pub struct AdminClient {
    socket: PathBuf,
    next_id: u64,
}

impl AdminClient {
    /// 指定 socket 路径构造客户端。
    pub fn connect(socket: PathBuf) -> Self {
        Self { socket, next_id: 1 }
    }

    /// 返回当前管理 socket，供受限并发的批量命令创建独立连接。
    pub fn socket_path(&self) -> PathBuf {
        self.socket.clone()
    }

    /// 调用一个方法并反序列化结果。
    pub async fn call<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<T> {
        // A forced account catalog refresh runs the same batch as the
        // model_cache_refresh task. Keep cached list calls on the normal budget.
        let timeout = if method == method::V2_ACCOUNT_LIST && params["refresh_models"] == true {
            response_timeout(method::TASK_RUN)
        } else {
            response_timeout(method)
        };
        self.call_with_response_timeout(method, params, timeout)
            .await
    }

    /// Preserve structured domain errors for commands with a JSON error format.
    pub async fn call_response(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<Response> {
        self.response_with_timeout(method, params, response_timeout(method))
            .await
    }

    pub(crate) async fn call_with_response_timeout<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: serde_json::Value,
        response_timeout: Duration,
    ) -> Result<T> {
        let response = self
            .response_with_timeout(method, params, response_timeout)
            .await?;
        Self::decode_result(response)
    }

    fn decode_result<T: DeserializeOwned>(response: Response) -> Result<T> {
        match response {
            Response::Ok { result, .. } => {
                serde_json::from_value(result).context("解析响应结果失败")
            }
            Response::Err { error, .. } if error.code == RpcError::LOGIN_CANCELLED => {
                Err(ProviderLoginCancelled.into())
            }
            Response::Err { error, .. } => {
                Err(anyhow!("服务端返回错误 {}: {}", error.code, error.message))
            }
        }
    }

    async fn response_with_timeout(
        &mut self,
        method: &str,
        params: serde_json::Value,
        response_timeout: Duration,
    ) -> Result<Response> {
        Ok(self
            .request(method, params, response_timeout, None)
            .await?
            .0)
    }

    /// A Kiro login owns a dedicated socket. Keep the write end alive while
    /// polling a device grant, so process death also cancels the remote work.
    pub(crate) async fn login<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<(T, OwnedWriteHalf)> {
        let (response, owner) = self.request(method, params, timeout, Some(cancel)).await?;
        Ok((Self::decode_result(response)?, owner))
    }

    async fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        response_timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<(Response, OwnedWriteHalf)> {
        let id = self.next_id;
        self.next_id += 1;
        let connected =
            tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&self.socket))
                .await
                .context("连接管理 socket 超时（5 秒）")?;
        let stream = connected.with_context(|| {
            format!(
                "无法连接 {}。crosslaned 未运行？可用 `systemctl status crosslaned` 检查服务",
                self.socket.display()
            )
        })?;
        let (read_half, mut write_half) = stream.into_split();
        let mut request = Request::new(id, method, params);
        request.cancel_on_disconnect = cancel.is_some();
        let line = encode_line(&request)?;
        drop(request);
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ProviderLoginCancelled.into());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            write_half.write_all(line.as_bytes()).await?;
            write_half.flush().await
        })
        .await
        .context("发送管理请求超时（5 秒）")?
        .context("发送请求失败")?;

        drop(line);
        let mut lines = BufReader::new(read_half).lines();
        let receive = lines.next_line();
        tokio::pin!(receive);
        let timed_out = || {
            format!(
                "等待 {method} 响应超时（{} 秒）",
                response_timeout.as_secs()
            )
        };
        let raw = if let Some(cancel) = cancel {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // The peer may already have committed, replied and closed.
                    // Always drain the reply, with its own cleanup deadline.
                    let _ = write_half.shutdown().await;
                    tokio::time::timeout(Duration::from_secs(20), receive)
                        .await.context("未能确认 daemon 已完成登录清理")?
                }
                result = tokio::time::timeout(response_timeout, &mut receive) =>
                    result.with_context(timed_out)?,
            }
        } else {
            tokio::time::timeout(response_timeout, receive)
                .await
                .with_context(timed_out)?
        }
        .context("读取响应失败")?
        .ok_or_else(|| anyhow!("服务端在响应前关闭了连接"))?;
        Ok((decode_line::<Response>(&raw)?, write_half))
    }
}

fn response_timeout(method_name: &str) -> Duration {
    match method_name {
        method::STATUS | method::POOL => Duration::from_secs(15),
        method::LOGS => Duration::from_secs(45),
        method::ACCOUNT_ADD_SSO => Duration::from_secs(300),
        method::ADMIN_KIRO_SUBSCRIPTION_PLANS
        | method::ADMIN_KIRO_SUBSCRIPTION_PROFILES
        | method::ADMIN_KIRO_SUBSCRIPTION_SCOPE
        | method::ADMIN_KIRO_SUBSCRIPTION_USERS
        | method::ADMIN_KIRO_SUBSCRIPTION_SUMMARY
        | method::ADMIN_KIRO_SUBSCRIPTION_LIST
        | method::ADMIN_KIRO_SUBSCRIPTION_SHOW
        | method::ADMIN_KIRO_SUBSCRIPTION_ADD
        | method::ADMIN_KIRO_SUBSCRIPTION_UPGRADE
        | method::ADMIN_KIRO_SUBSCRIPTION_DOWNGRADE
        | method::ADMIN_KIRO_SUBSCRIPTION_CANCEL => Duration::from_secs(180),
        method::DIAGNOSE_ACCOUNT
        | method::DIAGNOSE_ENDPOINTS
        | method::ACCOUNT_REFRESH
        | method::V2_ACCOUNT_REFRESH
        | method::V2_ACCOUNT_REFRESH_BATCH
        | method::ACCOUNT_PROBE
        | method::V2_ACCOUNT_PROBE
        | method::TASK_RUN => Duration::from_secs(600),
        _ => Duration::from_secs(120),
    }
}

pub(crate) fn sso_response_timeout(login_timeout_secs: u64) -> Duration {
    // Preserve the IPC budget for browser setup and account validation.
    let extra_secs = login_timeout_secs.saturating_sub(SsoConfig::default().login_timeout_secs);
    response_timeout(method::ACCOUNT_ADD_SSO).saturating_add(Duration::from_secs(extra_secs))
}

/// 解析 socket 路径：命令行参数、配置文件、默认值。
pub async fn resolve_socket(explicit: Option<String>) -> PathBuf {
    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    let paths = crosslane_core::paths::Paths::from_env();
    match crosslane_store::config_loader::load_config(&paths.config_file).await {
        Ok(config) => PathBuf::from(config.admin.socket),
        Err(_) => PathBuf::from(crosslane_core::config::Config::default().admin.socket),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;
    use tokio::net::UnixListener;

    #[test]
    fn interactive_login_and_batch_probes_get_longer_response_windows() {
        assert!(response_timeout(method::ACCOUNT_REFRESH) > Duration::from_secs(120));
        assert!(response_timeout(method::DIAGNOSE_ACCOUNT) > Duration::from_secs(300));
        // Kiro Enterprise operations have a 120-second daemon deadline.
        for method in [
            method::ADMIN_KIRO_SUBSCRIPTION_PROFILES,
            method::ADMIN_KIRO_SUBSCRIPTION_SCOPE,
            method::ADMIN_KIRO_SUBSCRIPTION_USERS,
            method::ADMIN_KIRO_SUBSCRIPTION_SUMMARY,
            method::ADMIN_KIRO_SUBSCRIPTION_LIST,
            method::ADMIN_KIRO_SUBSCRIPTION_SHOW,
            method::ADMIN_KIRO_SUBSCRIPTION_ADD,
            method::ADMIN_KIRO_SUBSCRIPTION_UPGRADE,
            method::ADMIN_KIRO_SUBSCRIPTION_DOWNGRADE,
            method::ADMIN_KIRO_SUBSCRIPTION_CANCEL,
        ] {
            assert!(response_timeout(method) > Duration::from_secs(120));
        }
    }

    #[test]
    fn sso_response_window_extends_with_the_login_timeout() {
        assert_eq!(sso_response_timeout(60), Duration::from_secs(300));
        assert_eq!(sso_response_timeout(120), Duration::from_secs(300));
        assert_eq!(sso_response_timeout(600), Duration::from_secs(780));
    }

    #[tokio::test]
    async fn silent_admin_socket_times_out() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("admin.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, _write) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            lines.next_line().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let mut client = AdminClient::connect(socket);
        let error = client
            .call_with_response_timeout::<serde_json::Value>(
                method::STATUS,
                serde_json::json!({}),
                Duration::from_millis(25),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("响应超时"), "{error:?}");
        server.abort();
    }
}
