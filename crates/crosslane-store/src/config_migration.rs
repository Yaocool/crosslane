//! Add documented defaults without reserializing user resources or inventing
//! scheduling / failover authority. The preview and commit use the same plan.
use std::collections::HashSet;

use anyhow::{anyhow, ensure, Result};
use crosslane_core::config::{
    expanded_scheduling_fields, Config, FailoverConfig, FailoverQualityConfig, PartialTrigger,
    TransferTargetConfig, UntaggedConfig, CAPACITY_FAILOVER_TEMPLATE, DEFAULT_CONFIG_TOML,
};
use crosslane_core::model_policy::model_key;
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

// Match explicit capacity rules to the shorthand expansion by index. Do not
// create resources or change unrelated failover policies on legacy installs.
// Return true only if all capacity rules can be documented in place.
fn fill_capacity(
    policy: &mut dyn TableLike,
    config: &Config,
    implied: &serde_json::Value,
    prefix: &str,
    added: &mut Vec<String>,
) -> Result<bool> {
    let uses_preset = policy.contains_key("failover");
    let Some(rules) = policy
        .get_mut("claude")
        .and_then(Item::as_table_like_mut)
        .and_then(|c| c.get_mut("failover"))
    else {
        return Ok(false);
    };
    let active = config.pool.untagged.as_ref().unwrap();
    let mut defaults = Table::try_from(FailoverConfig::default())?;
    if uses_preset {
        // Keep the shorthand editable even when it is currently "off".
        defaults["partial"].as_table_mut().unwrap().remove("mode");
    }
    let quality = Table::try_from(FailoverQualityConfig::default())?;
    let mut missing_budgets = HashSet::new();
    let mut complete = true;
    for (i, rule) in active.claude.failover.iter().enumerate() {
        if !rule
            .partial
            .triggers
            .contains(&PartialTrigger::CapacityShortage)
        {
            continue;
        }
        // Validation guarantees one concrete Kiro GPT target per mapping.
        let model = config
            .model_mapping
            .iter()
            .find(|m| m.name == rule.target_mapping)
            .and_then(|m| m.target_models.first())
            .ok_or_else(|| anyhow!("无法定位容量分流目标"))?;
        missing_budgets.insert(model_key(model.strip_prefix("kiro/").unwrap_or(model)));
        // The policy deserializer also accepts positional arrays. They have
        // no field names to edit, so keep them intact and offer the template.
        let Some(existing) = rules.get_mut(i).and_then(Item::as_table_like_mut) else {
            complete = false;
            continue;
        };
        if existing.get("partial").is_some_and(Item::is_array) {
            complete = false;
            continue;
        }
        let path = format!("{prefix}claude.failover.{i}.");
        let expanded = &implied["claude"]["failover"][i];
        fill(existing, &defaults, expanded, &path, added)?;
        // Only the new template includes Claude Code. An omitted list on a
        // deployed rule still means stateless text only.
        if let Some(partial) = existing
            .get_mut("partial")
            .and_then(Item::as_table_like_mut)
        {
            if !partial.contains_key("request_classes") {
                partial.insert(
                    "request_classes",
                    value_to_item(defaults["partial"]["request_classes"].clone())?,
                );
                added.push(format!("{path}partial.request_classes"));
            }
        }
        // An absent quality approval is distinct from an explicit rejection.
        if let Some(q) = existing
            .get_mut("quality")
            .and_then(Item::as_table_like_mut)
        {
            fill(
                q,
                &quality,
                &expanded["quality"],
                &format!("{path}quality."),
                added,
            )?;
        } else {
            complete = false;
        }
    }
    if missing_budgets.is_empty() {
        return Ok(false);
    }
    let defaults = Table::try_from(TransferTargetConfig::default())?;
    for (i, target) in active.transfer_target.iter().enumerate() {
        if !missing_budgets.remove(&model_key(&target.model)) {
            continue;
        }
        // fallback_model already supplies a budget without an explicit row.
        if let Some(targets) = policy.get_mut("transfer_target") {
            let Some(existing) = targets.get_mut(i).and_then(Item::as_table_like_mut) else {
                complete = false;
                continue;
            };
            fill(
                existing,
                &defaults,
                &implied["transfer_target"][i],
                &format!("{prefix}transfer_target.{i}."),
                added,
            )?;
        }
    }
    Ok(complete && missing_budgets.is_empty())
}

fn comment(line: &str) -> Option<&str> {
    Some(line.trim().strip_prefix('#')?.trim())
}

fn scheduling_reference(raw: &str) -> Option<&'static str> {
    let mut offset = 0;
    raw.split_inclusive('\n').find_map(|line| {
        let start = offset;
        offset += line.len();
        let name = match comment(line)?.split('#').next()?.trim() {
            "[pool.scheduling]" => "scheduling",
            "[pool.untagged]" => "untagged",
            _ => return None,
        };
        let has_mode = raw[offset..]
            .lines()
            .map_while(comment)
            .take_while(|s| !s.starts_with('['))
            .any(|s| {
                s.split_once('=')
                    .is_some_and(|(key, _)| matches!(key.trim(), "mode" | "strategy"))
            });
        // A matching fragment can be part of a multiline notice.
        (has_mode && raw[..start].parse::<Table>().is_ok()).then_some(name)
    })
}

// Match the actual table headers and keys, independently of the translated
// heading. Keep the array brackets and table spelling so an invalid mix of
// both aliases or two incomplete examples cannot count as a complete one.
fn capacity_fields(reference: &str) -> HashSet<(&str, &str)> {
    let mut fields = HashSet::new();
    let mut sections = HashSet::new();
    let mut section = "";
    let mut lines = reference
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map_while(comment);
    while let Some(setting) = lines.next() {
        if setting.starts_with('[') {
            section = setting.split('#').next().unwrap().trim();
            if !sections.insert(section) {
                break;
            }
        } else if let Some((key, _)) = setting.split_once('=') {
            let key = key.trim();
            // Older failover examples have the same keys but no capacity trigger.
            if key == "triggers"
                && !has_capacity_trigger(std::iter::once(setting).chain(lines.clone()))
            {
                continue;
            }
            fields.insert((section, key));
        }
    }
    fields
}

// Let TOML distinguish real triggers from inline comments, including in
// lists formatted over multiple lines.
fn has_capacity_trigger<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut assignment = String::new();
    for line in lines {
        assignment.push_str(line);
        assignment.push('\n');
        if line.split('#').next().is_some_and(|s| s.contains(']')) {
            break;
        }
    }
    let Ok(table) = assignment.parse::<Table>() else {
        return false;
    };
    table
        .get("triggers")
        .and_then(Value::as_array)
        .is_some_and(|triggers| {
            triggers
                .iter()
                .any(|v| v.as_str() == Some("capacity_shortage"))
        })
}

/// Preserve the template's table name when enabling scheduling for the first
/// time. An already active policy always takes precedence over comments.
pub fn capacity_reference_name(raw: &str) -> Option<&'static str> {
    let mut offset = 0;
    raw.split_inclusive('\n').find_map(|line| {
        let start = offset;
        offset += line.len();
        let name = match comment(line)?.split('#').next()?.trim() {
            "[[pool.untagged.transfer_target]]" => "untagged",
            "[[pool.scheduling.transfer_target]]" => "scheduling",
            _ => return None,
        };
        let template = capacity_template(name);
        (capacity_fields(&template).is_subset(&capacity_fields(&raw[start..]))
            && raw[..start].parse::<Table>().is_ok())
        .then_some(name)
    })
}

fn capacity_template(name: &str) -> String {
    CAPACITY_FAILOVER_TEMPLATE.replace("pool.untagged.", &format!("pool.{name}."))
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
    let commented = scheduling_reference(raw);
    let reference = original.pool.untagged.is_none() && commented.is_none();
    let capacity = capacity_reference_name(raw);
    let mut name = commented.or(capacity).unwrap_or("scheduling");
    let mut capacity_reference = capacity.is_none();
    if original.pool.untagged.is_some() {
        let pool = root
            .get_mut("pool")
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| anyhow!("无法定位 pool 表"))?;
        name = if pool.contains_key("scheduling") {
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
        let prefix = format!("pool.{name}.");
        fill(
            existing,
            policy.as_table().unwrap(),
            &implied,
            &prefix,
            &mut added,
        )?;
        let has_capacity = fill_capacity(existing, &original, &implied, &prefix, &mut added)?;
        capacity_reference = capacity_reference && !has_capacity;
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
            Value::Table(Table::from_iter([(name.into(), policy)])),
        )]);
        for line in toml::to_string(&document)?.lines() {
            if line.starts_with("[pool.") || (!line.is_empty() && !line.starts_with('[')) {
                text.push_str("# ");
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    if capacity_reference {
        text.push('\n');
        text.push_str(&capacity_template(name));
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
