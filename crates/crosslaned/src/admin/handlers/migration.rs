//! Run the entire migration against the daemon's own file. A client cannot
//! supply a path or cause a fallback write against a different installation.
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use crosslane_ipc::protocol::{ConfigMigrateParams, ConfigMigrateResult};
use crosslane_store::atomic::{lock_file_exclusive, replace_config_if_unchanged};
use crosslane_store::config_migration::{equivalent, plan};
use crosslane_store::config_update::write_config_backup;

use super::{merge_hot_reload, now_secs, parse_params, to_value, AppState, Arc, Handled, RpcError};

pub(super) async fn handle(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    if !params.is_object() {
        return Err(RpcError::bad_params("config.migrate requires dry_run"));
    }
    let ConfigMigrateParams { dry_run } = parse_params(params)?;
    let result = migrate(state, dry_run)
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?;
    to_value(result)
}

async fn migrate(state: &AppState, dry_run: bool) -> Result<ConfigMigrateResult> {
    let path = std::path::absolute(&state.paths.config_file)?;
    // The watcher and all cooperating writers acquire the same locks in
    // this order. A preview must not create even a lock file.
    let (_file, _pool, _mutation) = tokio::time::timeout(Duration::from_secs(30), async {
        let file = if dry_run {
            None
        } else {
            Some(lock_file_exclusive(&path).await?)
        };
        Ok::<_, anyhow::Error>((
            file,
            state.lock_pool_change().await,
            state.lock_config_mutation().await,
        ))
    })
    .await
    .map_err(|_| anyhow!("等待配置锁超时，未执行迁移"))??;
    ensure!(
        tokio::fs::symlink_metadata(&path).await?.is_file(),
        "配置路径必须为普通文件，迁移不会替换符号链接"
    );
    let raw = tokio::fs::read_to_string(&path)
        .await
        .context("读取配置文件失败")?;
    let migration = plan(&raw)?;
    let running = state.runtime_config_snapshot();
    let (next, restart) = merge_hot_reload(&running, migration.config);
    let mut result = ConfigMigrateResult {
        routing_notices: next.routing_notices(),
        config_file: path.display().to_string(),
        dry_run,
        changed: migration.text != raw,
        backup_file: None,
        added: migration.added,
        scheduling_reference_added: migration.scheduling_reference_added,
        capacity_reference_added: migration.capacity_reference_added,
        needs_restart: restart.into_iter().map(String::from).collect(),
    };
    // Migration adds only redundant defaults and comments. Never apply pending
    // edits or force an unapproved tag, provider or route change during a rollback.
    ensure!(
        equivalent(&running, &next)?,
        "磁盘存在尚未生效的配置，请先核对并重载，迁移不会代为启用这些改动"
    );
    if dry_run || !result.changed {
        return Ok(result);
    }
    let backup = write_config_backup(&path, raw.as_bytes()).await?;
    replace_config_if_unchanged(&path, raw.as_bytes(), migration.text.as_bytes())
        .await
        .map_err(|e| anyhow!("{e}。原文件备份位于 {}", backup.display()))?;
    // The live hot configuration is identical. Advance the rollback snapshot
    // without restarting providers, invalidating catalogs or resetting shifts.
    state.mark_config_snapshot_applied(now_secs(), migration.text);
    result.backup_file = Some(backup.display().to_string());
    Ok(result)
}
