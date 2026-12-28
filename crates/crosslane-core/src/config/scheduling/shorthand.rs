//! Expand the short form at the configuration boundary. Runtime, preview,
//! persistence and reload all consume the same validated policy.
use super::{PartialMode, RotationConfig, UntaggedConfig};
use serde::{de::Error, Deserialize, Deserializer};
use serde_json::{json, Map, Value};

type Table = Map<String, Value>;

/// Canonical paths already set by a scheduling table, including those derived
/// from shorthand. For migrations only. This neither fills unrelated serde
/// defaults nor replaces validation of the complete configuration.
pub fn expanded_scheduling_fields(mut policy: Value) -> Result<Value, String> {
    let fields = policy
        .as_object_mut()
        .ok_or("pool.scheduling must be a table")?;
    expand(fields)?;
    Ok(policy)
}

pub(in crate::config) fn read_policy<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<UntaggedConfig>, D::Error> {
    let Some(mut fields) = Option::<Table>::deserialize(input)? else {
        return Ok(None);
    };
    expand(&mut fields).map_err(D::Error::custom)?;
    serde_json::from_value(Value::Object(fields))
        .map(Some)
        .map_err(D::Error::custom)
}

fn child<'a>(table: &'a mut Table, key: &str) -> Result<&'a mut Table, String> {
    table
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("pool.scheduling.{key} must be a table"))
}

fn set(table: &mut Table, name: &str, value: Value) -> Result<(), String> {
    if table.insert(name.into(), value).is_some() {
        return Err(format!(
            "pool.scheduling: duplicate setting for {name}, use either short or nested form"
        ));
    }
    Ok(())
}

fn expand(fields: &mut Table) -> Result<(), String> {
    if fields.get("mode").and_then(Value::as_str) == Some("auto") {
        fields.insert("mode".into(), json!("enforce"));
    }
    expand_rotation(fields)?;
    expand_claude(fields)?;
    expand_failover(fields)
}

fn expand_rotation(fields: &mut Table) -> Result<(), String> {
    for key in [
        "active_minutes",
        "rest_minutes",
        "batch_interval_minutes",
        "shortage_policy",
        "emergency_active_ratio",
        "emergency_rest_minutes",
    ]
    .into_iter()
    .chain(RotationConfig::CONTINUITY_FIELDS)
    {
        if let Some(value) = fields.remove(key) {
            set(child(fields, "rotation")?, key, value)?;
        }
    }
    let Some(rotation) = fields.get_mut("rotation") else {
        return Ok(());
    };
    let rotation = rotation
        .as_object_mut()
        .ok_or("pool.scheduling.rotation must be a table")?;
    if rotation.get("shortage_policy").and_then(Value::as_str) == Some("strict") {
        // Preserve the non-emergency behavior of explicit strict policies.
        // Explicit switches remain available if the policy is later changed.
        for key in ["prefer_continuity", "allow_shift_extension"] {
            rotation.entry(key).or_insert(Value::Bool(false));
        }
    }
    if !rotation.contains_key("active_minutes") {
        preserve_legacy_shift(rotation);
    }
    let Some(active) = rotation.get("active_minutes") else {
        return Ok(());
    };
    let work = active
        .as_u64()
        .filter(|&n| n > 0)
        .ok_or("pool.scheduling.active_minutes must be a positive integer")?;
    // Keep the preparation and handoff windows inside a short shift.
    if work <= 5 {
        for k in ["prepare_minutes", "near_handoff_minutes"] {
            rotation.entry(k).or_insert_with(|| json!(work / 2));
        }
    }
    // Aim for six batches. Only a divisor is valid in staggered mode.
    rotation.entry("batch_interval_minutes").or_insert_with(|| {
        let batch = (1..=(work / 6).clamp(1, 30))
            .rev()
            .find(|i| work % i == 0)
            .unwrap_or(1);
        json!(batch)
    });
    Ok(())
}

/// A previously valid interval or preparation window can cease to fit when
/// the default shift gets shorter. Only retain the previous duration if it
/// actually satisfies that constraint. Never rewrite an explicit duration.
fn preserve_legacy_shift(rotation: &mut Table) {
    const PREVIOUS: u64 = 180;
    let current = RotationConfig::default().active_minutes;
    let window_needs_previous = ["prepare_minutes", "near_handoff_minutes"]
        .iter()
        .filter_map(|key| rotation.get(*key).and_then(Value::as_u64))
        .any(|minutes| (current..PREVIOUS).contains(&minutes));
    let batch_needs_previous = rotation.get("handoff").and_then(Value::as_str) != Some("batch")
        && rotation
            .get("batch_interval_minutes")
            .and_then(Value::as_u64)
            .is_some_and(|n| n != 0 && !current.is_multiple_of(n) && PREVIOUS.is_multiple_of(n));
    if window_needs_previous || batch_needs_previous {
        rotation.insert("active_minutes".into(), json!(PREVIOUS));
    }
}

fn expand_claude(fields: &mut Table) -> Result<(), String> {
    if let Some(value) = fields.remove("pool_size") {
        let c = child(fields, "claude")?;
        if value.as_u64() == Some(0) {
            set(c, "size_mode", json!("auto"))?;
        } else {
            set(c, "size_mode", json!("fixed"))?;
            set(c, "fixed_size", value)?;
        }
    }
    for key in ["baseline_concurrency", "prewarm_concurrency"] {
        if let Some(value) = fields.remove(key) {
            set(child(fields, "claude")?, key, value)?;
        }
    }
    let target = fields.remove("target_concurrency");
    let max = fields.remove("max_concurrency");
    if target.is_some() || max.is_some() {
        let c = child(fields, "claude")?;
        let target = target.or_else(|| {
            (max.as_ref().and_then(Value::as_u64) == Some(1)
                && !c.contains_key("target_concurrency"))
            .then(|| json!(1))
        });
        let base = target
            .as_ref()
            .or_else(|| c.get("target_concurrency"))
            .and_then(Value::as_u64)
            .unwrap_or(2);
        if let Some(value) = target {
            set(c, "target_concurrency", value)?;
            let a = child(c, "adaptive")?;
            set(a, "min_limit", json!(base))?;
            set(a, "initial_limit", json!(base))?;
            set(a, "manual_limit", json!(base))?;
            set(
                child(c, "burst")?,
                "max_per_account",
                json!(base.saturating_add(1)),
            )?;
        }
        if let Some(value) = max {
            if value.as_u64().is_some_and(|limit| limit < base) {
                return Err("pool.scheduling.max_concurrency must be >= target_concurrency".into());
            }
            set(c, "max_concurrent", value.clone())?;
            set(child(c, "adaptive")?, "max_limit", value)?;
        }
    }
    Ok(())
}

fn expand_failover(fields: &mut Table) -> Result<(), String> {
    if let Some(model) = fields.remove("fallback_model") {
        set(fields, "transfer_target", json!([{"model":model}]))?;
    }
    let Some(mode) = fields.remove("failover") else {
        return Ok(());
    };
    let selected: PartialMode = serde_json::from_value(mode.clone()).map_err(|e| e.to_string())?;
    // A destination and a mode can never authorize a service, key or source.
    let rules = child(fields, "claude")?
        .get_mut("failover")
        .and_then(Value::as_array_mut)
        .filter(|r| !r.is_empty());
    let Some(rules) = rules else {
        fields.insert("failover".into(), mode);
        return Ok(());
    };
    for rule in rules {
        let rule = rule.as_object_mut().ok_or("expected a failover rule")?;
        if selected == PartialMode::Off {
            // The master off switch applies to full-group loss as well.
            rule.insert("enabled".into(), json!(false));
            continue;
        }
        if selected == PartialMode::Observe
            && rule.get("when").and_then(Value::as_str) == Some("claude_group_empty")
        {
            return Err(
                "pool.scheduling.failover = observe conflicts with a live claude_group_empty rule"
                    .into(),
            );
        }
        let partial = child(rule, "partial")?;
        set(partial, "mode", mode.clone())?;
        partial
            .entry("triggers")
            .or_insert_with(|| json!(["member_loss", "sustained_load"]));
    }
    Ok(())
}
