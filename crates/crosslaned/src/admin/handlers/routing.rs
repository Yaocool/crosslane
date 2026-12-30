//! Admin route explanations are projections of the ordinary resolver and
//! admission plan. Never re-evaluate a historical trace using live config.
use super::{
    inspect_kiro, inspection_scope, AppState, Config, KiroInspection, PoolParams, RpcError,
};
use crosslane_translate::model::{
    capacity_replaces_mapping, mapping_matches, mapping_scope_matches, ModelMappingContext,
};
use serde_json::{json, Value};
use std::sync::Arc;

fn describe(
    config: &Config,
    p: &PoolParams,
    inspection: &KiroInspection,
) -> Result<Value, RpcError> {
    let KiroInspection {
        route,
        mapping,
        preview,
        ..
    } = inspection;
    let (service, key) = inspection_scope(config, p)?;
    let policy = config.pool.untagged.as_ref();
    let active = policy.is_some_and(|v| v.executing());
    let input = p.input_model.as_ref().unwrap_or(&p.model);
    let local = input.strip_prefix("kiro/").unwrap_or(input);
    let ctx = ModelMappingContext {
        provider_id: "kiro",
        service_id: service.map(|s| s.id.as_str()),
        api_key_id: key.and_then(|k| k.id.as_deref()),
        remaining_percent: None,
    };
    let rule = mapping.rule_index.and_then(|i| config.model_mapping.get(i));
    let direct = rule.is_some_and(|m| m.kind == "direct");
    let fallback = policy.and_then(|v| {
        v.claude
            .failover
            .iter()
            .find(|f| Some(&f.name) == route.failover.as_ref())
    });
    let eligible = preview.visible
        && preview.eligible > 0
        && (preview.transferred || preview.reason == "available");
    let mut out = preview.diagnostics.clone().unwrap_or_else(|| json!({
        "sampled_at_ms":crosslane_pool::scheduling_time_ms(), "policy_generation":null,
        "reason":preview.reason,"trigger":null,"blocked_by":(!eligible).then_some(&preview.reason)
    }));
    let unresolved = mapping.rule_index.is_none()
        && matches!(
            preview.reason.as_str(),
            "no_group_target" | "model_unavailable"
        );
    let scope = if service.is_none() || key.is_none() {
        "missing_scope"
    } else if unresolved
        || matches!(
            preview.reason.as_str(),
            "model_unauthorized" | "model_disabled" | "policy_changed" | "cross_provider"
        )
    {
        &preview.reason
    } else if !active {
        "inactive"
    } else if direct {
        "direct"
    } else if !input.starts_with("kiro/")
        && service.is_some_and(|s| config.allowed_providers_for_service(s) != ["kiro"])
    {
        "kiro_prefix_required"
    } else if !route.capacity_routing {
        "partially_managed"
    } else if fallback.is_some() {
        "managed"
    } else if policy.is_some_and(|v| v.mode == crosslane_core::config::UntaggedMode::Hold) {
        "hold"
    } else if mapping.rule.is_some() {
        "ordinary_mapping"
    } else {
        "no_policy"
    };
    let complete = scope != "missing_scope";
    if !complete {
        for key in ["capacity", "history", "evidence"] {
            out[key] = Value::Null;
        }
    }
    let mut decision = if !complete {
        "undetermined"
    } else if !eligible {
        "blocked"
    } else if preview.transferred {
        "transfer"
    } else if direct {
        "direct"
    } else {
        "primary"
    };
    if let Some(blocked) = route.transfer_blocked.filter(|_| !eligible) {
        out["blocked_by"] = blocked.into();
    }
    if !complete {
        out["blocked_by"] = "missing_scope".into();
    }
    if !active
        && complete
        && !matches!(
            scope,
            "model_unauthorized" | "model_disabled" | "cross_provider"
        )
    {
        decision = "static";
    }
    let predicted = if !complete {
        None
    } else if decision == "static" {
        Some(&mapping.mapped)
    } else {
        eligible.then_some(&preview.model)
    };
    let details = json!({"kind":"preview", "scenario":p.scenario,"assumption":"stateless_short_text",
        "input_model":input,"mapping_rule":mapping.rule,"scheduled_model":mapping.mapped,"mode":policy.map(|v|v.mode),
        "fallback_rule":route.failover,"fallback_model":route.target,
        "fallback_source":fallback.map(|f|if f.selector.is_some() {"fallback"} else if f.automatic {"default"} else {"manual"}),
        "scope":scope,"decision":decision,"predicted_model":predicted,"sent_model":null});
    out.as_object_mut()
        .unwrap()
        .extend(details.as_object().unwrap().clone());
    if p.explain
        && !matches!(
            scope,
            "model_unauthorized" | "model_disabled" | "cross_provider"
        )
    {
        // Ordinary precedence is shared. Backup precedence is evaluated
        // against each scheduled primary, never the initial random draw.
        let weighted = rule.is_some_and(|m| m.kind == "loadbalance" && m.target_models.len() > 1);
        let mut candidates = Vec::new();
        let mut rules = config
            .model_mapping
            .iter()
            .filter(|r| !r.source_models.is_empty())
            .filter(|r| !weighted || (r.kind == "fallback") == p.mapping.is_some())
            .collect::<Vec<_>>();
        rules.sort_by_key(|m| (m.kind == "fallback", m.priority));
        for m in rules {
            let pending = m.max_remaining_credit_percent.is_some();
            // Show in-scope rules even when a time window or a credit
            // threshold is not active. Never loosen the provider or key ACL.
            let mut visible = m.clone();
            visible.max_remaining_credit_percent = None;
            visible.enabled = true;
            visible.schedule = None;
            let backup = m.kind == "fallback";
            if !(if backup {
                mapping_scope_matches(&visible, ctx)
                    && visible.source_models.iter().any(|s| {
                        crosslane_translate::model::fallback_pattern_matches(s, &mapping.mapped)
                    })
            } else {
                mapping_matches(&visible, local, ctx)
            }) {
                continue;
            }
            if !m.target_models.iter().any(|t| {
                let target = t.strip_prefix("kiro/").unwrap_or(t);
                !config.is_model_disabled(target)
                    && key.is_none_or(|k| {
                        crate::http::model_is_allowed(&k.allowed_models, "kiro", target)
                    })
            }) {
                continue;
            }
            let reason = if !m.enabled {
                "disabled"
            } else if !crosslane_translate::model::schedule_active(m.schedule.as_ref()) {
                "outside_window"
            } else if pending {
                "credit_pending"
            } else if backup && fallback.is_none() {
                "dormant"
            } else if rule.is_some_and(|winner| std::ptr::eq(winner, m))
                || backup && Some(&m.name) == route.failover.as_ref()
            {
                "matched"
            } else if route.capacity_routing && capacity_replaces_mapping(config, ctx, local, m) {
                "capacity_override"
            } else if !active && m.target_account_group.is_some() {
                "dormant"
            } else {
                "lower_priority"
            };
            candidates
                .push(json!({"rule":m.name,"type":m.kind,"priority":m.priority,"reason":reason}));
            if candidates.len() > 32 {
                break;
            }
        }
        out["truncated"] = (candidates.len() > 32).into();
        candidates.truncate(32);
        out["candidates"] = Value::Array(candidates);
    }
    out["next_step"] = match out["blocked_by"].as_str() {
        Some("target_rate" | "target_full" | "earlier_waiter") => {
            "等待共享目标名额或启动令牌，保留原队列顺序"
        }
        Some("target_paused" | "target_unavailable") => "检查备用目标的可信目录、健康和暂停时间",
        Some("model_unauthorized" | "target_unauthorized" | "target_disabled") => {
            "检查服务、Key 的模型权限及禁用列表"
        }
        Some("cost_ratio") => "核对实际调度型号和目标的费用倍率",
        Some("missing_scope") => "补充 --service 和 --api-key ID",
        Some("request_not_transferable") => "检查严格原型号、请求类型、工具及上下文限制",
        _ if scope == "kiro_prefix_required" => "多提供源服务需明确选择 kiro/ 前缀",
        _ if scope == "partially_managed" => "检查服务授权范围内是否有未纳管账号",
        _ if scope == "hold" || scope == "inactive" => "检查调度模式及已恢复的普通映射",
        _ if preview.transferred => "主模型有可用名额后，新请求优先使用主模型",
        _ if !eligible => "检查目录新鲜度、缺失确认轮次和当班容量",
        _ => "以真实请求的发送和完成记录确认结果",
    }
    .into();
    Ok(out)
}

pub(super) async fn explain(
    state: &Arc<AppState>,
    config: &Config,
    params: &PoolParams,
    inspection: &KiroInspection,
) -> Result<Value, RpcError> {
    let mut out = describe(config, params, inspection)?;
    if !params.explain || params.mapping.is_some() {
        return Ok(out);
    }
    let Some(m) = inspection
        .mapping
        .rule_index
        .and_then(|i| config.model_mapping.get(i))
        .filter(|m| m.kind == "loadbalance" && m.target_models.len() > 1)
    else {
        return Ok(out);
    };
    // A sample of one branch is never a prediction for the whole rule,
    // including when service or key information is still missing.
    for field in [
        "scenario_applied",
        "predicted_model",
        "scheduled_model",
        "fallback_model",
        "fallback_rule",
        "fallback_source",
        "trigger",
        "reason",
        "capacity",
        "history",
        "evidence",
    ] {
        out[field] = Value::Null;
    }
    if out["scope"] == "missing_scope" {
        return Ok(out);
    }
    out["blocked_by"] = Value::Null;
    let mut paths = Vec::new();
    let mut pinned = params.clone();
    pinned.mapping = Some(m.name.clone());
    pinned.input_model = Some(
        params
            .input_model
            .clone()
            .unwrap_or_else(|| params.model.clone()),
    );
    // Keep partial-scope handling identical for each branch.
    pinned.explain = true;
    for (index, target) in m.target_models.iter().enumerate() {
        let weight = m
            .weights
            .as_ref()
            .and_then(|w| w.get(index))
            .copied()
            .unwrap_or(1);
        if weight == 0 {
            continue;
        }
        pinned.model = target.strip_prefix("kiro/").unwrap_or(target).to_owned();
        let selected = inspect_kiro(state, config, &pinned).await?;
        if selected.mapping.rule_index != inspection.mapping.rule_index
            || matches!(
                selected.preview.reason.as_str(),
                "model_unauthorized" | "model_disabled" | "cross_provider" | "policy_changed"
            )
        {
            continue;
        }
        paths.push(json!({"model":pinned.model,"weight":weight,"routing":describe(config,&pinned,&selected)?}));
        if paths.len() > 32 {
            out["truncated"] = true.into();
            paths.truncate(32);
            break;
        }
    }
    if paths.iter().any(|p| p["routing"]["scope"] != out["scope"]) {
        out["scope"] = "weighted".into();
    }
    out["decision"] = "weighted".into();
    out["next_step"] = "各目标按权重择一，以实际发送记录为准".into();
    out["paths"] = Value::Array(paths);
    Ok(out)
}

pub(super) fn recent_counts(rows: &std::collections::VecDeque<crate::stats::RequestLog>) -> Value {
    let mut totals =
        json!({"unsent":0,"primary":0,"direct":0,"transfer":0,"attempts":0,"blocked_by":{}});
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let Some(r) = &row.diagnostics.routing else {
            continue;
        };
        let Some(kind @ ("unsent" | "primary" | "direct" | "transfer")) = r["decision"].as_str()
        else {
            continue;
        };
        if !row.trace_id.is_empty() && !seen.insert(&row.trace_id) {
            continue;
        }
        totals["attempts"] = totals["attempts"]
            .as_u64()
            .unwrap_or_default()
            .saturating_add(r["attempts"].as_u64().unwrap_or_default())
            .into();
        totals[kind] = (totals[kind].as_u64().unwrap_or_default() + 1).into();
        if let Some(reason) = r["blocked_by"]
            .as_str()
            .filter(|s| s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        {
            let map = &mut totals["blocked_by"];
            let reason =
                if map.get(reason).is_none() && map.as_object().is_some_and(|m| m.len() >= 32) {
                    "other"
                } else {
                    reason
                };
            map[reason] = (map[reason].as_u64().unwrap_or_default() + 1).into();
        }
    }
    totals
}
