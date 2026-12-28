//! Add documented defaults without reserializing user resources or inventing
//! scheduling / failover authority. The preview and commit use the same plan.
use anyhow::{anyhow, ensure, Result};
use crosslane_core::config::{
    expanded_scheduling_fields, Config, UntaggedConfig, DEFAULT_CONFIG_TOML,
};
use toml::{Table, Value};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::config_update::value_to_item;

/// Contains the whole private document. Only expose the added paths to IPC.
pub struct Migration {
    pub text: String,
    pub config: Config,
    pub added: Vec<String>,
    pub scheduling_reference_added: bool,
}

fn checked(raw: &str) -> Result<Config> {
    // Serde diagnostics can include entire lines (including credentials).
    let config: Config = toml::from_str(raw).map_err(|e| {
        let line = e.span().map(|s| {
            raw.as_bytes()[..s.start.min(raw.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        anyhow!(
            "配置解析失败{}，请检查 TOML 格式与调度字段",
            line.map(|n| format!("（第 {n} 行）")).unwrap_or_default()
        )
    })?;
    config
        .validate()
        .map_err(|_| anyhow!("配置校验失败，请先检查配置"))?;
    Ok(config)
}

/// Only use default objects here. A user's routes, tags, budgets, array items
/// and service-specific keys must never become a source of migration fields.
fn policy_defaults() -> Result<Value> {
    let p = UntaggedConfig::default();
    let mut settings = Value::try_from(&p)?;
    // These scalar settings are omitted from IPC serialization for older
    // consumers. The on-disk migration should still make them visible.
    settings
        .as_table_mut()
        .unwrap()
        .insert("scope".into(), Value::try_from(p.scope)?);
    let rotation = settings["rotation"].as_table_mut().unwrap();
    rotation.insert(
        "emergency_active_ratio".into(),
        Value::Float(p.rotation.emergency_active_ratio),
    );
    rotation.insert(
        "emergency_rest_minutes".into(),
        Value::try_from(p.rotation.emergency_rest_minutes)?,
    );
    rotation.insert(
        "min_emergency_rest_minutes".into(),
        Value::try_from(p.rotation.min_emergency_rest_minutes)?,
    );
    settings["catalog"].as_table_mut().unwrap().insert(
        "max_requests_per_second".into(),
        Value::try_from(p.catalog.max_requests_per_second)?,
    );
    Ok(settings)
}

// Insert only. Comparing and reserializing existing values could lose comments
// in arrays and can even treat an unchanged unknown NaN as a modification.
fn fill(
    current: &mut dyn TableLike,
    defaults: &Table,
    implied: &serde_json::Value,
    prefix: &str,
    added: &mut Vec<String>,
) -> Result<()> {
    for (name, value) in defaults {
        let path = format!("{prefix}{name}");
        if let Some(fields) = value.as_table() {
            if fields.is_empty() {
                continue;
            }
            let mut missing = toml_edit::Table::new();
            let table = match current.get_mut(name) {
                Some(entry) => entry
                    .as_table_like_mut()
                    .ok_or_else(|| anyhow!("配置表 {path} 的类型不正确"))?,
                None => &mut missing,
            };
            fill(table, fields, &implied[name], &format!("{path}."), added)?;
            if !missing.is_empty() {
                current.insert(name, Item::Table(missing));
            }
        } else if !value.is_array() && !current.contains_key(name) && implied.get(name).is_none() {
            current.insert(name, value_to_item(value.clone())?);
            added.push(path);
        }
    }
    Ok(())
}

fn has_reference(raw: &str) -> bool {
    fn comment(line: &str) -> Option<&str> {
        Some(line.trim().strip_prefix('#')?.trim())
    }
    let mut offset = 0;
    raw.split_inclusive('\n').any(|line| {
        let start = offset;
        offset += line.len();
        matches!(comment(line), Some("[pool.scheduling]" | "[pool.untagged]"))
            && raw[offset..].lines().map_while(comment).any(|s| {
                s.split_once('=').is_some_and(|(key, _)| matches!(key.trim(), "mode" | "strategy"))
            })
            // A matching fragment can be part of a multiline notice.
            && raw[..start].parse::<Table>().is_ok()
    })
}

/// Compare complete effective settings, including the scheduling policy whose
/// default-valued fields may be absent in serialized form.
pub fn equivalent(left: &Config, right: &Config) -> Result<bool> {
    Ok(left.pool.untagged == right.pool.untagged
        && serde_json::to_value(left)? == serde_json::to_value(right)?)
}

pub fn plan(raw: &str) -> Result<Migration> {
    let original = checked(raw)?;
    let mut document = raw
        .parse::<DocumentMut>()
        .map_err(|_| anyhow!("配置文件 TOML 无效"))?;
    let mut added = Vec::new();
    let root = document.as_table_mut();
    let mut defaults = DEFAULT_CONFIG_TOML.parse::<Table>()?;
    // An omitted socket follows the installation directory at runtime.
    // Never freeze a machine-specific path in a portable config.
    if let Some(admin) = defaults.get_mut("admin").and_then(Value::as_table_mut) {
        admin.remove("socket");
    }
    fill(root, &defaults, &serde_json::Value::Null, "", &mut added)?;

    let policy = policy_defaults()?;
    let reference = original.pool.untagged.is_none() && !has_reference(raw);
    if original.pool.untagged.is_some() {
        let pool = root
            .get_mut("pool")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| anyhow!("无法定位 pool 表"))?;
        let name = if pool.contains_key("scheduling") {
            "scheduling"
        } else {
            "untagged"
        };
        let existing = pool
            .get_mut(name)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| anyhow!("无法定位调度表"))?;
        let before = raw
            .parse::<Table>()
            .map_err(|_| anyhow!("无法读取调度配置"))?;
        let implied = expanded_scheduling_fields(serde_json::to_value(&before["pool"][name])?)
            .map_err(|_| anyhow!("调度配置无法展开"))?;
        fill(
            existing,
            policy.as_table().unwrap(),
            &implied,
            &format!("pool.{name}."),
            &mut added,
        )?;
    }
    let mut text = if added.is_empty() {
        raw.to_owned()
    } else {
        document.to_string()
    };
    if reference {
        text.push_str(
            "\n# 可选 Kiro 调度，以下均为注释。使用 crosslane pool scheduling observe 开始观察。\n",
        );
        let document = Table::from_iter([(
            "pool".into(),
            Value::Table(Table::from_iter([("scheduling".into(), policy)])),
        )]);
        for line in toml::to_string(&document)?.lines() {
            if line.starts_with("[pool.") || (!line.is_empty() && !line.starts_with('[')) {
                text.push_str("# ");
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    if raw.contains("\r\n") && !raw.replace("\r\n", "").contains('\n') {
        text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    let config = checked(&text)?;
    ensure!(
        equivalent(&original, &config)?,
        "补齐默认值将改变有效配置，已停止迁移"
    );
    Ok(Migration {
        text,
        config,
        added,
        scheduling_reference_added: reference,
    })
}

#[cfg(test)]
mod tests;
