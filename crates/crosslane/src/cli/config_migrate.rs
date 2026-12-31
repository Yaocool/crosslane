//! Keep migration and backup ownership with the daemon holding the config lock.

use anyhow::{anyhow, bail, Result};
use crosslane_ipc::protocol::{method, ConfigMigrateParams, ConfigMigrateResult, Response};

use crate::{client::AdminClient, output::print_json};

pub(crate) async fn run(client: &mut AdminClient, dry_run: bool, json: bool) -> Result<()> {
    let params = serde_json::to_value(ConfigMigrateParams { dry_run })?;
    let result: ConfigMigrateResult =
        match client.call_response(method::CONFIG_MIGRATE, params).await? {
            // Re-serialize only the known summary fields. Never echo a raw
            // config, unknown response fields or malformed values to the terminal.
            Response::Ok { result, .. } => serde_json::from_value(result).map_err(|_| {
                anyhow!("无法解析 crosslaned 的配置迁移结果，请核对配置文件和服务版本")
            })?,
            Response::Err { error, .. }
                if (error.code == 404 && error.message.starts_with("unknown method:"))
                    || error.code == -32601 =>
            {
                bail!("当前服务不支持 config migrate，请先升级 crosslaned")
            }
            Response::Err { error, .. } => {
                bail!("配置迁移失败（{}）{}", error.code, error.message)
            }
        };
    if result.dry_run != dry_run {
        bail!("crosslaned 返回的迁移模式与请求不一致，请核对配置文件和服务版本");
    }
    if json {
        return print_json(&result);
    }
    println!("配置文件    {}", result.config_file);
    match (dry_run, result.changed) {
        (true, true) => println!("迁移预览，有待补齐的内容，未写入文件"),
        (true, false) => println!("迁移预览，无需变更"),
        (false, true) => println!("配置已迁移，运行参数保持不变"),
        (false, false) => println!("无需迁移，配置文件未改动"),
    }
    if !result.added.is_empty() {
        let action = if dry_run { "将补齐" } else { "已补齐" };
        println!("{action} {} 个字段", result.added.len());
        for field in &result.added {
            println!("  {field}");
        }
    }
    for notice in &result.routing_notices {
        println!("model_mapping.{}  {}", notice.index, notice.message());
    }
    let append = if dry_run { "将追加" } else { "已追加" };
    if result.scheduling_reference_added {
        let action = if dry_run { "将更新" } else { "已更新" };
        println!("{action}账号调度示例，仅为注释，不启用调度");
    }
    if result.capacity_reference_added {
        // v2.7.0 and v2.7.1 set the same flag for a commented template.
        if result
            .added
            .iter()
            .any(|path| path.starts_with("pool.capacity_failover."))
        {
            println!("{append}容量分流默认配置，仅在动态调度执行时生效");
        } else {
            println!(
                "{append}容量分流模板，仅为注释。请升级 crosslaned 并启动新版本后重新预览迁移。"
            );
        }
    }
    if let Some(path) = &result.backup_file {
        println!("原配置备份  {path}");
    }
    for field in &result.needs_restart {
        println!("{field} 需重启 crosslaned 才能生效");
    }
    Ok(())
}
