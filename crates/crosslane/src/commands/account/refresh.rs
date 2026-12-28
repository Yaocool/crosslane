use crosslane_ipc::protocol::{Response, RpcError};
use serde_json::{json, Value};

use super::*;

pub(super) async fn run(
    client: &mut AdminClient,
    ids: Vec<String>,
    all: bool,
    provider: Option<String>,
    status_only: bool,
    concurrency: Option<u8>,
    json: bool,
) -> Result<()> {
    if status_only && provider.as_deref().is_some_and(|p| p != "kiro") {
        anyhow::bail!("--status-only 仅适用于 Kiro 账号");
    }
    if !all && ids.len() == 1 && !status_only && concurrency.is_none() {
        let result: Value = client
            .call(
                method::V2_ACCOUNT_REFRESH,
                json!({"id":ids[0],"provider":provider}),
            )
            .await?;
        if json {
            print_json(&result)?;
        }
        if let Some(reason) = token_failure(&result) {
            anyhow::bail!("账号刷新失败，{reason}");
        }
        if !json {
            println!("账号 Token 已刷新");
            warn_status(&result);
        }
        return Ok(());
    }
    let provider = provider
        .as_deref()
        .unwrap_or(if status_only { "kiro" } else { "all" });
    let method = method::V2_ACCOUNT_REFRESH_BATCH;
    let params = json!({
        "provider": provider,
        "all": all,
        "ids": ids,
        "status_only": status_only,
        "concurrency": concurrency,
    });
    let response = client.call_response(method, params).await?;
    let result = match response {
        Response::Ok { result, .. } => result,
        Response::Err { error, .. }
            if error.code == 404 && error.message == RpcError::unknown_method(method).message =>
        {
            // Never retry a possibly completed rotation, or translate a
            // status-only operation to a forced refresh on an older daemon.
            if !all || status_only || concurrency.is_some() {
                anyhow::bail!("当前 crosslaned 不支持批量刷新参数，请先升级守护进程");
            }
            let mut legacy =
                run_provider_account_batch(client, method::V2_ACCOUNT_REFRESH, provider).await?;
            let failed: Vec<_> = legacy["results"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(token_failure)
                .map(|e| json!(e))
                .collect();
            if !failed.is_empty() {
                legacy["complete"] = json!(false);
                if let Some(errors) = legacy["errors"].as_array_mut() {
                    errors.extend(failed);
                }
            }
            legacy
        }
        Response::Err { error, .. } => {
            anyhow::bail!("服务端返回错误 {}，{}", error.code, error.message)
        }
    };
    if json {
        print_json(&result)?;
    } else {
        let rows = result["results"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let succeeded = result["succeeded"]
            .as_u64()
            .unwrap_or_else(|| rows.iter().filter(|r| token_failure(r).is_none()).count() as u64);
        if status_only {
            let recovered = rows
                .iter()
                .filter(|row| row[0]["recovered"] == true)
                .count();
            println!("已同步 {succeeded} 个 Kiro 账号的状态，解除额度耗尽 {recovered} 个");
        } else {
            println!("已刷新 {succeeded} 个账号的 Token");
            for row in rows {
                warn_status(row);
            }
        }
    }
    fail_provider_account_batch(&result, "刷新")
}

fn token_failure(result: &Value) -> Option<String> {
    let row = result.as_array().and_then(|a| a.first()).unwrap_or(result);
    if row["ok"] == false || row["persisted"] == false {
        let id = row["id"].as_str().unwrap_or("-");
        let reason = row["error"]
            .as_str()
            .or(row["persistence_error"].as_str())
            .unwrap_or("Token 刷新或保存失败");
        Some(format!("{id} {reason}"))
    } else {
        None
    }
}

fn warn_status(result: &Value) {
    if let Some(error) = result[0]["status_error"].as_str() {
        eprintln!(
            "{} 状态同步未完成，{error}",
            result[0]["id"].as_str().unwrap_or("-")
        );
    }
}
