//! Add documented defaults without reserializing user resources or inventing
//! scheduling / failover authority. The preview and commit use the same plan.
use anyhow::{anyhow, ensure, Result};
use crosslane_core::config::{
    expanded_scheduling_fields, Config, FailoverConfig, FailoverQualityConfig,
    TransferTargetConfig, UntaggedConfig,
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
    pub capacity_reference_added: bool,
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

/// Let the same serde defaults as the loader supply all field values. Only
/// required fields are specified here. Each table array describes one row,
/// never a resource to create or a source of values from another user's row.
fn default_fields() -> Result<Table> {
    let config: Config = toml::from_str(
        r#"
        [[provider]]
        [[api_key]]
        name = ""
        key = ""
        [[proxy_service]]
        id = ""
        name = ""
        host = ""
        port = 0
        [[model_mapping]]
        name = ""
        type = ""
        [model_mapping.schedule]
        [[webhook]]
        name = ""
        kind = ""
        url = ""
        [[admin.rest.tokens]]
        id = ""
        name = ""
        token_sha256 = ""
        "#,
    )?;
    let mut defaults = Table::try_from(config)?;
    // The socket follows the installation directory. Do not pin a local path.
    defaults["admin"].as_table_mut().unwrap().remove("socket");
    defaults["model_mapping"][0]
        .as_table_mut()
        .unwrap()
        .insert("excluded_service_ids".into(), Value::Array(Vec::new()));
    Ok(defaults)
}

fn policy_defaults(single_slot: bool) -> Result<Value> {
    let p = if single_slot {
        // Same initial policy as `pool scheduling observe` for a one-slot pool.
        let fields = expanded_scheduling_fields(serde_json::json!({"target_concurrency": 1}))
            .map_err(|_| anyhow!("调度配置无法展开"))?;
        serde_json::from_value(fields)?
    } else {
        UntaggedConfig::default()
    };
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
        if let Some(row) = value
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_table)
        {
            // Both [[arrays.of.tables]] and inline arrays expose indexed items.
            let Some(rows) = current.get_mut(name) else {
                continue;
            };
            let mut i = 0;
            while let Some(item) = rows.get_mut(i) {
                if let Some(table) = item.as_table_like_mut() {
                    fill(
                        table,
                        row,
                        &implied[name][i],
                        &format!("{path}.{i}."),
                        added,
                    )?;
                }
                i += 1;
            }
        } else if let Some(fields) = value.as_table() {
            match current.get_mut(name) {
                Some(entry) => {
                    // The loader also accepts positional arrays. They have
                    // no field names to edit. Leave just that subtree intact.
                    if let Some(table) = entry.as_table_like_mut() {
                        fill(table, fields, &implied[name], &format!("{path}."), added)?;
                    }
                }
                // A missing schedule or quality approval is distinct from
                // an explicitly configured table with its fields defaulted.
                None if matches!(name.as_str(), "schedule" | "quality") => {}
                None => {
                    let mut missing = toml_edit::Table::new();
                    fill(
                        &mut missing,
                        fields,
                        &implied[name],
                        &format!("{path}."),
                        added,
                    )?;
                    if fields.is_empty() {
                        added.push(path);
                    }
                    if fields.is_empty() || !missing.is_empty() {
                        current.insert(name, Item::Table(missing));
                    }
                }
            }
        } else if !current.contains_key(name) && implied.get(name).is_none() {
            current.insert(name, value_to_item(value.clone())?);
            added.push(path);
        }
    }
    Ok(())
}

// Only supply templates for existing rows. Never generate targets or grants
// from fallback_model, a built-in capacity rule or an unrelated mapping.
fn add_rule_defaults(policy: &mut Value, uses_preset: bool) -> Result<()> {
    let mut rule = Table::try_from(FailoverConfig::default())?;
    if uses_preset {
        // Keep the master switch editable, including when currently "off".
        let partial = rule["partial"].as_table_mut().unwrap();
        partial.remove("mode");
        partial.remove("triggers");
    }
    rule.insert(
        "quality".into(),
        Value::try_from(FailoverQualityConfig::default())?,
    );
    policy["claude"]
        .as_table_mut()
        .unwrap()
        .insert("failover".into(), Value::Array(vec![Value::Table(rule)]));
    policy.as_table_mut().unwrap().insert(
        "transfer_target".into(),
        Value::Array(vec![Value::try_from(TransferTargetConfig::default())?]),
    );
    Ok(())
}

mod reference;

/// Compare complete effective settings, including the scheduling policy whose
/// default-valued fields may be absent in serialized form.
pub fn equivalent(left: &Config, right: &Config) -> Result<bool> {
    Ok(left.pool.untagged == right.pool.untagged
        && serde_json::to_value(left)? == serde_json::to_value(right)?)
}

// Only the complete snapshot written by v7 may be widened on enable.
// Filling a hand-written subset can manufacture that exact snapshot. In
// this one ambiguous case keep the subset on disk and use serde defaults.
fn capacity_fields(preset: &Table, upgrade: bool) -> Result<Table> {
    let mut fields = Table::try_from(crosslane_core::config::CapacityFailoverConfig::default())?;
    if preset.contains_key("source_models") {
        let legacy = include_str!("config_migration/legacy-capacity-v7.toml").parse::<Table>()?;
        if preset != &legacy {
            let mut filled = fields.clone();
            filled.extend(preset.clone());
            if filled == legacy {
                return Ok(Table::new());
            }
        } else if upgrade {
            // The v7 migration widens only the original model list. In
            // particular, keep its explicit five-second confirmation gap.
            fields.retain(|key, _| key == "source_models" || !preset.contains_key(key));
            return Ok(fields);
        }
    }
    fields.retain(|key, _| !preset.contains_key(key));
    Ok(fields)
}

pub fn enable_capacity_defaults(preset: &mut Table) -> Result<()> {
    preset.extend(capacity_fields(preset, true)?);
    Ok(())
}

// Inline TOML tables cannot be extended with [pool.scheduling]. Keep the
// original values and comments when making room for the optional example.
fn open_inline_pool(root: &mut toml_edit::Table) -> bool {
    let Some(inline) = root.get("pool").and_then(Item::as_inline_table) else {
        return false;
    };
    let mut table = inline.clone().into_table();
    if let Some(suffix) = inline.decor().suffix() {
        table.decor_mut().set_suffix(suffix.clone());
    }
    if let Some(mut key) = root.key_mut("pool") {
        if let Some(prefix) = key.leaf_decor().prefix() {
            table.decor_mut().set_prefix(prefix.clone());
        }
        key.leaf_decor_mut().clear();
    }
    root["pool"] = Item::Table(table);
    true
}

pub fn plan(raw: &str) -> Result<Migration> {
    let original = checked(raw)?;
    let mut document = raw
        .parse::<DocumentMut>()
        .map_err(|_| anyhow!("配置文件 TOML 无效"))?;
    let mut added = Vec::new();
    let root = document.as_table_mut();
    let mut defaults = default_fields()?;
    let before = raw
        .parse::<Table>()
        .map_err(|_| anyhow!("无法读取配置表"))?;
    if let Some(preset) = before
        .get("pool")
        .and_then(|p| p.get("capacity_failover"))
        .and_then(Value::as_table)
    {
        defaults["pool"]["capacity_failover"] = Value::Table(capacity_fields(preset, false)?);
    }
    let opened_pool = original.pool.untagged.is_none() && open_inline_pool(root);
    fill(root, &defaults, &serde_json::Value::Null, "", &mut added)?;
    if added.iter().any(|path| path == "models.disabled") {
        reference::update_disabled_hint(root);
    }

    let mut policy = policy_defaults(
        original.pool.untagged.is_none() && original.pool.max_concurrent_per_account == 1,
    )?;
    let capacity_reference = added
        .iter()
        .any(|path| path.starts_with("pool.capacity_failover."));
    if original.pool.untagged.is_some() && before["pool"].is_table() {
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
        let implied = expanded_scheduling_fields(serde_json::to_value(&before["pool"][name])?)
            .map_err(|_| anyhow!("调度配置无法展开"))?;
        add_rule_defaults(&mut policy, existing.contains_key("failover"))?;
        let prefix = format!("pool.{name}.");
        fill(
            existing,
            policy.as_table().unwrap(),
            &implied,
            &prefix,
            &mut added,
        )?;
    }
    let mut text = if added.is_empty() && !opened_pool {
        raw.to_owned()
    } else {
        document.to_string()
    };
    let reference = original.pool.untagged.is_none() && reference::complete(&mut text, policy)?;
    if opened_pool && added.is_empty() && !reference {
        text = raw.to_owned();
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
        capacity_reference_added: capacity_reference,
    })
}

#[cfg(test)]
mod tests;
