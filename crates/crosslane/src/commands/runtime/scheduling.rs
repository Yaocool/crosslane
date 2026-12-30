//! Scheduling operations, diagnostics and daemon compatibility checks.
mod commands;
use anyhow::{bail, Context, Result};
pub(crate) use commands::{run, PoolCommand};
use crosslane_core::config::{
    AccountGroup, AdaptiveMode, ClaudeConfig, Config, FailoverConfig, FailoverWhen,
    ModelMappingRule, PartialTrigger, RotationConfig, SizeMode, UntaggedConfig, UntaggedMode,
};
use crosslane_core::model_policy::model_key;
use crosslane_ipc::protocol::{method, CLAUDE_WILDCARD_SCHEMA};
use crosslane_translate::model::{
    first_routing_mapping, map_model_with_groups, map_routing_model, ModelMappingContext,
    ModelRoute,
};
use rand::distributions::{Distribution, WeightedIndex};
use serde_json::{json, Value};

use crate::client::AdminClient;
use crate::output::{format_timestamp, render_table};

/// Old daemons can silently drop mapping restrictions. Confirm support while
/// the writer lock is held, before publishing the edited document.
pub(super) async fn ensure_supported(
    client: &mut AdminClient,
    config: &Config,
    doc: &toml::Value,
    before: Option<&toml::Value>,
) -> Result<()> {
    super::ensure_mapping_exclusions_supported(client, config).await?;
    if let Some(old) = before.and_then(|v| v.clone().try_into::<Config>().ok()) {
        config
            .validate_capacity_transition(&old)
            .map_err(anyhow::Error::msg)?;
    }
    let new_types = config
        .model_mapping
        .iter()
        .any(|m| matches!(m.kind.as_str(), "direct" | "fallback"));
    let scheduling = new_types
        || config.pool.untagged.is_some()
        || config
            .model_mapping
            .iter()
            .any(|m| m.target_account_group.is_some());
    // Version 7 validates even dormant capacity settings as concrete IDs.
    // Do not reject an older file merely because serde supplied a new default.
    let explicit_wildcard = config.pool.capacity_failover.source_models == ["claude*"]
        && doc
            .get("pool")
            .and_then(|p| p.get("capacity_failover"))
            .and_then(|p| p.get("source_models"))
            .is_some();
    // An unrelated edit to an already loaded file needs no extra pool RPC.
    if !scheduling
        && (!explicit_wildcard || before.is_some_and(|old| old.get("pool") == doc.get("pool")))
    {
        return Ok(());
    }
    let reply: Value = client
        .call(method::POOL, json!({"model": "claude-opus-5"}))
        .await
        .context("无法核实 daemon 的无标签调度能力，已阻止发布")?;
    let schema = reply["scheduling_schema"].as_u64().unwrap_or_default();
    if new_types && schema < crosslane_ipc::protocol::MAPPED_SCHEDULING_SCHEMA {
        bail!("direct 和 fallback 需要 scheduling_schema >= 9，当前为 {schema}，请先升级 crosslaned，未修改配置");
    }
    // Schema 8 understands the wildcard but terminates ordinary mappings
    // before scheduling. Never report a successful activation in that case.
    let unrelated = before.is_some_and(|old| {
        old != doc
            && old.get("pool") == doc.get("pool")
            && old.get("model_mapping") == doc.get("model_mapping")
    });
    if schema < crosslane_ipc::protocol::MAPPED_SCHEDULING_SCHEMA
        && !unrelated
        && config.uses_capacity_defaults()
        && config
            .model_mapping
            .iter()
            .any(crosslane_translate::model::can_map_claude)
    {
        bail!("Claude 映射后调度需要 scheduling_schema >= 9，当前为 {schema}，请先升级 crosslaned，未修改配置");
    }
    // Earlier schemas ignore the whole table, which is safe only when
    // routing does not depend on the automatic policy.
    if explicit_wildcard
        && schema < CLAUDE_WILDCARD_SCHEMA
        && (schema >= 7 || config.uses_capacity_defaults())
    {
        bail!("当前 daemon 不支持 Claude 容量分流通配符 claude*，请先升级 crosslaned（scheduling_schema >= {CLAUDE_WILDCARD_SCHEMA}），未修改配置");
    }
    if !scheduling {
        return Ok(());
    }
    if schema < 1 {
        bail!("当前 daemon 不支持无标签轮换与目标组映射。请先升级 crosslaned 再发布配置");
    }
    if schema < 7 && config.uses_capacity_defaults() {
        bail!(
            "当前 daemon 不支持默认 Claude 容量分流，请先升级 crosslaned（scheduling_schema >= 7）"
        );
    }
    if schema < 6
        && config.pool.untagged.as_ref().is_some_and(|p| {
            p.claude
                .failover
                .iter()
                .any(|rule| rule.partial.includes_claude_code())
        })
    {
        bail!("当前 daemon 不支持 Claude Code 工具和历史消息分流，请先升级 crosslaned");
    }
    // Check what will be written. An older daemon supplies its own
    // defaults for omitted settings, independently of the CLI version.
    let policy = doc
        .get("pool")
        .and_then(|pool| pool.get("scheduling").or_else(|| pool.get("untagged")));
    let has_rotation_field = |key: &str| {
        policy.is_some_and(|p| {
            p.get(key).is_some() || p.get("rotation").and_then(|r| r.get(key)).is_some()
        })
    };
    if schema < 5
        && policy
            .and_then(|p| p.get("catalog"))
            .is_some_and(|p| p.get("max_requests_per_second").is_some())
    {
        bail!("当前 daemon 不支持目录请求速率配置，请先升级 crosslaned");
    }
    if schema < 4
        && RotationConfig::CONTINUITY_FIELDS
            .into_iter()
            .any(has_rotation_field)
    {
        bail!("当前 daemon 不支持延期交班或动态应急轮休，请先升级 crosslaned");
    }
    if schema < 3
        && config.pool.untagged.as_ref().is_some_and(|p| {
            p.claude.failover.iter().any(|rule| {
                rule.partial
                    .triggers
                    .contains(&PartialTrigger::CapacityShortage)
            })
        })
    {
        bail!("当前 daemon 不支持应急轮换或容量不足分流，请先升级 crosslaned");
    }
    if schema < 3
        && [
            "shortage_policy",
            "emergency_active_ratio",
            "emergency_rest_minutes",
        ]
        .into_iter()
        .any(has_rotation_field)
    {
        bail!("当前 daemon 不支持应急轮换参数，请先升级 crosslaned");
    }
    if schema < 2
        && doc.get("pool").is_some_and(|pool| {
            pool.get("scheduling").is_some()
                || pool.get("untagged").is_some_and(|policy| {
                    // Direct deserialization bypasses the short-form expander.
                    policy.get("scope").is_some()
                        || policy.get("tags").is_some()
                        || policy.get("failover").is_some()
                        || policy.clone().try_into::<UntaggedConfig>().is_err()
                })
        })
    {
        bail!("当前 daemon 不支持 pool.scheduling 或 Tag 调度，请先升级 crosslaned");
    }
    Ok(())
}

pub(super) async fn check_document(
    client: &mut AdminClient,
    raw: &str,
    original: &str,
) -> Result<()> {
    let config: Config = toml::from_str(raw).context("解析调度配置失败")?;
    let before = original.parse().ok();
    ensure_supported(client, &config, &raw.parse()?, before.as_ref()).await
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) if !s.is_empty() => s.to_owned(),
        Value::Number(n) => n.to_string(),
        Value::Bool(true) => "是".into(),
        Value::Bool(false) => "否".into(),
        _ => "-".into(),
    }
}

fn scope_name(v: &Value) -> String {
    match v["scope"].as_str() {
        Some("all") => "全部账号".into(),
        Some("selected") => format!(
            "指定标签（{}）",
            v["tags"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        ),
        _ => "无标签".into(),
    }
}

const NO_ROUTES: &str = "尚未配置分流授权规则，只有预设模式和目标不会自动改模。\n";

fn timestamp(ms: &Value) -> String {
    format_timestamp(ms.as_i64().unwrap_or(0) / 1_000)
}

pub(super) fn preview_model_label(input: &str, preview: &Value) -> String {
    match preview["model"].as_str() {
        Some(target) if !target.is_empty() && target != input => {
            format!("{input} → 预览模型 {target}")
        }
        _ => input.to_owned(),
    }
}

// A key ID in the response is insufficient on older daemons. Only
// consume key-only previews when the daemon confirms account filtering.
pub(crate) fn check_key_scope(
    response: &mut Value,
    service: Option<&str>,
    key: Option<&str>,
) -> Result<()> {
    if key.is_some() && service.is_none() {
        let filtered = response
            .as_object_mut()
            .and_then(|o| o.remove("key_scope_filtered"));
        if filtered != Some(Value::Bool(true))
            || response["api_key_id"].as_str().is_none_or(str::is_empty)
        {
            bail!("当前 daemon 无法确认仅按 Key 筛选的账号范围，请同时指定 --service 或升级 crosslaned");
        }
    }
    Ok(())
}

const MISSING_SCOPE_HINT: &str =
    "当前预览缺少完整的请求范围。请同时指定 --service 和 --api-key 核对实际路由。\n";

pub(super) fn preview_scope_hint(routing: &Value) -> &'static str {
    if routing["scope"] == "missing_scope" {
        MISSING_SCOPE_HINT
    } else {
        ""
    }
}

fn mode_name(v: &Value) -> &str {
    match v["mode"].as_str() {
        Some("observe") => "观察（模拟）",
        Some("enforce") => "执行",
        Some("hold") => "冻结调整",
        Some("retiring") => "退出中",
        Some("isolated") => "已隔离",
        Some(mode) => mode,
        None => "未知",
    }
}

pub(super) fn render_summary(v: &Value) -> String {
    if v["scoped"] == true {
        return format!(
            "Kiro 调度 {}  已按服务与 Key 范围筛选\n{}",
            mode_name(v),
            render_routing(&v["diagnostics"]["routing"])
        );
    }
    let mut out = format!(
        "Kiro {}调度 {}  Claude {}  非 Claude {}  未分组 {}\n\
         在岗 {}  轮休 {}  排空 {}  常规名额 {}  保护组占用 {}  排队 {}  转入占用 {}\n",
        scope_name(v),
        mode_name(v),
        text(&v["claude_accounts"]),
        text(&v["non_claude_accounts"]),
        text(&v["unknown_accounts"]),
        text(&v["on_duty"]),
        text(&v["resting"]),
        text(&v["draining"]),
        text(&v["ordinary_slots"]),
        text(&v["active"]),
        text(&v["queued"]),
        text(&v["transfers"])
    );
    if let Some(model) = v["capacity_fallback_model"].as_str() {
        let mut conditions = v["capacity_fallback_triggers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|trigger| match trigger.as_str()? {
                "capacity_shortage" => Some("容量不足"),
                "member_loss" => Some("成员减少"),
                "sustained_load" => Some("持续高负载"),
                "demand_spike" => Some("需求突增"),
                _ => None,
            })
            .collect::<Vec<_>>();
        if v["capacity_fallback_when"] == "claude_group_empty" {
            conditions.push("整组缺失");
        }
        if conditions.is_empty() {
            conditions.push("满足分流条件");
        }
        out.push_str(&format!(
            "Claude 优先，{}时按策略转入 {model}，恢复后优先使用 Claude\n",
            conditions.join("或")
        ));
    }
    if let Some(interval) = v["refresh_seconds"].as_u64() {
        out.push_str(&format!(
            "目录刷新间隔 {interval} 秒  转组需 {} 次可信目录，最短间隔 {} 秒  待确认 {}\n",
            text(&v["absence_confirmations"]),
            text(&v["confirmation_interval_seconds"]),
            text(&v["pending_accounts"])
        ));
    } else if let Some(pending) = v["pending_accounts"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!(
            "未分组中有 {pending} 个待确认，需 {} 次可信目录，最短间隔 {} 秒\n",
            text(&v["absence_confirmations"]),
            text(&v["confirmation_interval_seconds"])
        ));
    }
    if let Some(limit) = v["current_requests_per_second_limit"].as_u64() {
        out.push_str(&format!(
            "目录请求限速 每秒 {limit} 次  配置上限 每秒 {} 次\n",
            text(&v["max_requests_per_second"])
        ));
    }
    if v["failover_preset"].is_string() && v["failover_preset"] != "off" {
        out.push_str(NO_ROUTES);
    }
    let sent = &v["managed_inflight"];
    if sent["total"].is_number() {
        out.push_str(&format!(
            "托管在途 {}  Claude 组 {}  非 Claude 组 {}（其中转入 {}）  未分组 {}  另有待发送预约 {}\n",
            text(&sent["total"]),
            text(&sent["claude"]),
            text(&sent["non_claude"]),
            text(&sent["transferred"]),
            text(&sent["ungrouped"]),
            text(&sent["reserved"])
        ));
    }
    if let Some(error) = v["storage_error"].as_str().filter(|e| !e.is_empty()) {
        out.push_str(&format!("调度持久化异常  {error}\n"));
    }
    let plan = &v["rotation"];
    if plan["emergency"] == true {
        out.push_str(&format!(
            "Claude 应急轮换{}  常规上限 {} 人  新轮休 {} 分钟\n",
            if plan["inventory_recovering"] == true {
                "（恢复观察中）"
            } else {
                ""
            },
            text(&plan["strict_ceiling"]),
            text(&plan["effective_rest_minutes"])
        ));
    }
    if plan["extended"].as_u64().unwrap_or_default() > 0 {
        out.push_str(&format!(
            "Claude 延期交班 {} 人  最早截止 {}（UTC）  延期期间不升并发、不借用\n",
            text(&plan["extended"]),
            timestamp(&plan["earliest_extension_end_ms"])
        ));
    }
    if plan["last_holder_at_risk_ms"].is_number() {
        out.push_str(&format!(
            "仅剩一人可接单且暂无合适替补，当前截止 {}（UTC）\n",
            timestamp(&plan["last_holder_at_risk_ms"])
        ));
    }
    if plan["target"].is_number() {
        out.push_str(&format!(
            "Claude 计划人数 {}  可排上限 {}  应急预留 {}  单号上限 {}  借用 {}  换班缺口 {}\n",
            text(&plan["target"]),
            text(&plan["ceiling"]),
            text(&plan["reserve"]),
            text(&plan["hard_limit"]),
            text(&plan["borrowed"]),
            text(&plan["first_gap"])
        ));
    }
    if plan["groups"].is_number() {
        out.push_str(&format!(
            "轮换库存 {}  轮换组数 {}  需求人数 {}  可用人数 {}  排班覆盖 {}\n\
             并发需求 {}  慢窗在途 P95 {}  需求名额 {}  当前可借上限 {}\n",
            text(&plan["inventory"]),
            text(&plan["groups"]),
            text(&plan["requested"]),
            text(&plan["available"]),
            text(&plan["covered"]),
            text(&plan["pressure"]),
            text(&plan["slow_p95"]),
            text(&plan["required"]),
            text(&plan["burst"]),
        ));
    }
    if plan["occupancy_samples"].as_u64().is_some_and(|n| n > 0) {
        out.push_str(&format!(
            "Claude 组已结束调用（近 {} 秒）  样本 {}  名额占用平均/P95 {} / {} 毫秒{}\n",
            text(&plan["occupancy_window_seconds"]),
            text(&plan["occupancy_samples"]),
            text(&plan["occupancy_mean_ms"]),
            text(&plan["occupancy_p95_ms"]),
            if plan["occupancy_truncated"] == true {
                "（样本截断）"
            } else {
                ""
            }
        ));
    }
    if let (Some(inventory), Some(groups), Some(reserve)) = (
        plan["inventory"].as_u64(),
        plan["groups"].as_u64(),
        plan["reserve"].as_u64(),
    ) {
        if plan["emergency"] == true && inventory == 1 {
            out.push_str("仅剩一个 Claude 身份，轮休期间没有替补。请核对分流授权及目标容量。\n");
        } else if plan["emergency"] != true
            && inventory > 0
            && inventory.saturating_sub(reserve) < groups
        {
            out.push_str(
                "可轮换的 Claude 身份不足以排出一席。请检查轮休、排空与提前准备所需的组数。\n",
            );
        }
    }
    let qps = &v["qps"];
    if qps.is_object() {
        let rate = |key: &str| {
            qps[key]
                .as_f64()
                .map_or_else(|| "-".to_owned(), |r| format!("{r:.2}"))
        };
        out.push_str(&format!(
            "QPS（5 秒/60 秒）  网关 {}/{}  Claude 去重发送 {}/{}  当前最长等待（毫秒） {}\n",
            rate("gateway_5s"),
            rate("gateway_60s"),
            rate("claude_5s"),
            rate("claude_60s"),
            text(&v["oldest_wait_ms"])
        ));
        if plan["traffic_truncated"] == true {
            out.push_str("发送样本已截断，Claude 去重 QPS 暂不可用。\n");
        }
    }
    let overall = &v["metrics"]["overall"];
    let counts = &overall["counts"];
    if counts["arrivals"].as_u64().is_some_and(|n| n > 0) {
        let latency = |key: &str| {
            let samples = &overall[key];
            format!(
                "{}/{}{}",
                text(&samples["p95_ms"]),
                text(&samples["p99_ms"]),
                if samples["truncated"] == true {
                    "（样本截断）"
                } else {
                    ""
                }
            )
        };
        out.push_str(&format!(
            "本进程累计  首次申请 {}  首次拒绝 {}  发送 {}  重试 {}  上游 429 {}\n\
             近 60 秒 P95/P99（毫秒）  本地等待 {}  仅排队 {}  发送到首字 {}\n",
            text(&counts["arrivals"]),
            text(&counts["denied_on_arrival"]),
            text(&counts["sent"]),
            text(&counts["retries"]),
            text(&counts["upstream_429"]),
            latency("admission_wait"),
            latency("queued_wait"),
            latency("ttft")
        ));
    }
    out
}

pub(super) fn render_accounts(v: &Value) -> String {
    let mut out = String::new();
    let targets: Vec<Vec<_>> = v["failover"]["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            vec![
                text(&t["model"]),
                text(&t["status"]),
                text(&t["inflight"]),
                text(&t["limit"]),
                text(&t["tokens"]),
                timestamp(&t["retry_at_ms"]),
            ]
        })
        .collect();
    if !targets.is_empty() {
        out.push_str("\nClaude 转入共享预算（UTC）\n");
        out.push_str(&render_table(
            &[
                "目标模型",
                "状态",
                "转入中",
                "上限",
                "剩余启动令牌",
                "下次复核",
            ],
            &targets,
        ));
    }
    let scopes: Vec<Vec<_>> = v["failover"]["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            vec![
                text(&s["rule"]),
                text(&s["service"]),
                text(&s["key"]),
                text(&s["model"]),
                text(&s["target"]),
                text(&s["gap"]),
                text(&s["transferred"]),
                text(&s["path"]),
                text(&s["reason"]),
            ]
        })
        .collect();
    if !scopes.is_empty() {
        out.push_str("\nClaude 分流范围\n");
        out.push_str(&render_table(
            &[
                "规则",
                "服务",
                "Key ID",
                "原模型",
                "目标",
                "缺口",
                "已转",
                "路径",
                "原因",
            ],
            &scopes,
        ));
    }
    let rows: Vec<Vec<_>> = v["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            vec![
                super::pool_account_name(a["account_name"].as_str().unwrap_or_default()),
                text(&a["account_id"]),
                match a["group"].as_str() {
                    Some("claude") => "Claude".into(),
                    Some("non_claude") => "非 Claude".into(),
                    None => "未分组".into(),
                    _ => text(&a["group"]),
                },
                match a["catalog"].as_str() {
                    Some("claude" | "non_claude") => "已确认".into(),
                    Some("pending") => "待复核".into(),
                    Some("unknown") => "未知".into(),
                    Some("empty") => "空目录".into(),
                    Some("static") => "静态".into(),
                    Some("stale") => "已过期".into(),
                    Some("unauthorized") => "未授权".into(),
                    Some("ambiguous") => "不明确".into(),
                    _ => text(&a["catalog"]),
                },
                match a["phase"].as_str() {
                    Some("on_duty") if a["extended"] == true => "延期交班".into(),
                    Some("on_duty") => "在岗".into(),
                    Some("standby") => "待命".into(),
                    Some("draining") => "排空".into(),
                    Some("resting") => "轮休".into(),
                    Some("legacy") => "退出轮换".into(),
                    _ => text(&a["phase"]),
                },
                text(&a["active"]),
                text(&a["sent"]),
                if a["unlimited"] == true {
                    "不限".into()
                } else {
                    text(&a["ordinary"])
                },
                match (a["hot"].as_bool(), a["frozen"].as_bool()) {
                    (Some(true), Some(true)) => "高负载、冻结".into(),
                    (_, Some(true)) => "冻结".into(),
                    (Some(true), _) => "高负载".into(),
                    _ => "-".into(),
                },
                timestamp(&a["deadline_ms"]),
                timestamp(&a["rest_until_ms"]),
                match a["reason"].as_str() {
                    Some("available") => "可用".into(),
                    Some(reason) => super::pool_reason_label(reason).into(),
                    None => "-".into(),
                },
            ]
        })
        .collect();
    if rows.is_empty() {
        return out;
    }
    out.push_str("\n账号轮换与负载（UTC）\n");
    out.push_str(&render_table(
        &[
            "账号名称",
            "账号 ID",
            "能力组",
            "模型目录",
            "阶段",
            "在途",
            "已发",
            "常规名额",
            "负载",
            "班次截止",
            "轮休截止",
            "原因",
        ],
        &rows,
    ));
    out
}

/// Find the first inventory satisfying the same rounded reserve used by
/// the live calendar, including the two-account exception. Beyond exact
/// integer representation the file cannot provide a reliable estimate.
fn minimum_inventory(rotation: &RotationConfig, size: usize) -> Option<usize> {
    let seats = rotation.groups().checked_mul(size)?;
    let enough = |count| count - rotation.reserve(count) >= seats;
    let mut low = seats;
    let mut high = usize::try_from(1u64 << f64::MANTISSA_DIGITS).unwrap_or(usize::MAX);
    if low > high || !enough(high) {
        return None;
    }
    while low < high {
        let mid = low + (high - low) / 2;
        if enough(mid) {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    Some(low)
}

/// Cold-start seats are assigned to successive handoff batches, wrapping
/// after a full shift. Count seats inside the no-loan window without
/// iterating over a potentially very large configured roster.
fn initially_near_handoff(rotation: &RotationConfig, size: usize) -> usize {
    let interval = rotation.handoff_interval_minutes().max(1);
    let batches = usize::try_from(rotation.active_minutes.div_ceil(interval))
        .unwrap_or(usize::MAX)
        .max(1);
    let near = usize::try_from(rotation.near_handoff_minutes / interval)
        .unwrap_or(usize::MAX)
        .min(batches);
    size / batches * near + (size % batches).min(near)
}

fn preview_capacity(policy: &UntaggedConfig, config: &Config) -> Value {
    let global_max = config.pool.max_concurrent_per_account;
    let streams = config.upstream.pool.stream_max_connections;
    let requests = config.server.max_concurrent_requests;
    let claude = &policy.claude;
    let rotation = &policy.rotation;
    let groups = rotation.groups();
    let adaptive = &claude.adaptive;
    let manual = policy.mode == UntaggedMode::Hold || adaptive.mode == AdaptiveMode::Manual;
    let hard = policy.effective_hard_limit(global_max);
    let target = claude.target_concurrency.min(hard).max(1);
    let initial = if manual {
        hard
    } else {
        adaptive.initial_limit.min(hard)
    };
    // Only automatic staffing applies the baseline and prewarm floor.
    // First activation still needs the actual verified roster and handoffs.
    let demand = (policy.mode != UntaggedMode::Hold && claude.size_mode == SizeMode::Auto)
        .then(|| adaptive.required(claude.baseline_concurrency));
    let required = demand.map(|n| n.max(claude.prewarm_concurrency));
    let requested = match (policy.mode, claude.size_mode) {
        (UntaggedMode::Hold, _) | (_, SizeMode::Ratio) => None,
        (_, SizeMode::Fixed) => claude.fixed_size,
        (_, SizeMode::Auto) => demand.map(|slots| {
            ClaudeConfig::auto_size(slots, claude.prewarm_concurrency, target, claude.min_size)
        }),
    };
    let size = requested.map(|n| {
        if claude.max_size == 0 {
            n
        } else {
            n.min(claude.max_size)
        }
    });
    let inventory = size.and_then(|n| minimum_inventory(rotation, n));
    let requested_inventory = requested.and_then(|n| minimum_inventory(rotation, n));
    let slots = size.and_then(|n| n.checked_mul(initial));
    let near = size.map(|n| initially_near_handoff(rotation, n));
    let burst = &claude.burst;
    let extra = if manual
        || !burst.enabled
        || initial != target
        || hard.min(burst.max_per_account) <= target
    {
        Some(0)
    } else {
        size.zip(slots).map(|(n, ordinary)| {
            burst
                .max_extra_slots
                .min(n.saturating_sub(near.unwrap_or_default()))
                .min(burst.target_total.saturating_sub(ordinary))
        })
    };
    let mut warnings = Vec::new();
    if policy
        .failover_preset
        .is_some_and(|m| m != crosslane_core::config::PartialMode::Off)
    {
        warnings.push("no_failover_rules");
    }
    if requested != size {
        warnings.push("max_size_clipped");
    }
    if required
        .zip(slots)
        .is_some_and(|(need, available)| need > available)
    {
        warnings.push("insufficient_initial_slots");
    }
    if required.or(slots).is_some_and(|n| n > streams) {
        warnings.push("stream_limit_below_plan");
    }
    if required.or(slots).is_some_and(|n| n > requests) {
        warnings.push("request_limit_below_plan");
    }
    if size.is_some() && (inventory.is_none() || slots.is_none() || requested_inventory.is_none()) {
        warnings.push("capacity_out_of_range");
    }
    if policy.mode != UntaggedMode::Hold
        && claude
            .active_ratio
            .is_some_and(|r| r > (1.0 - rotation.reserve_ratio) / groups as f64)
    {
        warnings.push("ratio_exceeds_rotation_share");
    }
    if target < claude.target_concurrency {
        warnings.push("target_clipped");
    }
    let mut preview = json!({
        "scope":policy.scope, "tags":policy.tags, "mode":policy.mode, "size_mode":claude.size_mode, "adaptive_mode":adaptive.mode,
        "active_minutes":rotation.active_minutes, "rest_minutes":rotation.rest_minutes,
        "handoff":rotation.handoff, "handoff_interval_minutes":rotation.handoff_interval_minutes(),
        "near_handoff_minutes":rotation.near_handoff_minutes, "initial_near_handoff":near,
        "drain_budget_minutes":rotation.drain_budget_minutes,"prepare_minutes":rotation.prepare_minutes,
        "reserve_ratio":rotation.reserve_ratio,"rotation_groups":groups,
        "fixed_size":claude.fixed_size, "active_ratio":claude.active_ratio,
        "initial_requested":requested, "max_size":claude.max_size,
        "initial_size":size, "minimum_inventory":inventory, "requested_minimum_inventory":requested_inventory,
        "required_slots":required, "request_limit":requests, "stream_limit":streams,
        "initial_slots":slots, "initial_burst_ceiling":extra,
        "effective_hard_limit":hard, "effective_target":target, "effective_initial_limit":initial,
        "manual_limit":adaptive.manual_limit, "min_limit":adaptive.min_limit, "max_limit":adaptive.max_limit,
        "initial_limit":adaptive.initial_limit, "target_utilization":adaptive.target_utilization,
        "baseline_concurrency":claude.baseline_concurrency, "prewarm_concurrency":claude.prewarm_concurrency,
        "target_concurrency":claude.target_concurrency, "claude_max_concurrent":claude.max_concurrent,
        "legacy_max_concurrent":global_max, "warnings":warnings,
    });
    preview["shortage_policy"] = json!(rotation.shortage_policy);
    preview["emergency_active_ratio"] = json!(rotation.emergency_active_ratio);
    preview["emergency_rest_minutes"] =
        json!(rotation.emergency_rest_minutes.min(rotation.rest_minutes));
    preview["prefer_continuity"] = json!(rotation.prefer_continuity);
    preview["min_emergency_rest_minutes"] = json!(rotation
        .min_emergency_rest_minutes
        .min(rotation.emergency_rest_minutes)
        .min(rotation.rest_minutes));
    preview["allow_shift_extension"] = json!(rotation.allow_shift_extension);
    preview["max_shift_extension_minutes"] = json!(rotation.max_shift_extension_minutes);
    preview["effective_extension_minutes"] = json!(if policy.mode == UntaggedMode::Hold {
        0
    } else {
        rotation.extension_minutes()
    });
    preview
}

// A disabled key or disjoint source/target allowlists cannot authorize a
// transfer. A time window may reopen later, so leave it to runtime checks.
fn has_authorized_scope(
    config: &Config,
    rule: &FailoverConfig,
    mapping: &ModelMappingRule,
) -> bool {
    if !config.provider.is_empty() && !config.provider.iter().any(|p| p.id == "kiro" && p.enabled) {
        return false;
    }
    let Some(target) = mapping.target_models.first() else {
        return false;
    };
    let target = config.unqualified_model(target);
    let mut scope = mapping.clone();
    scope.schedule = None;
    rule.service_ids.iter().any(|service| {
        rule.api_key_ids.iter().any(|key| {
            let Ok(context) =
                inspection_context(config, "kiro", Some(service), Some(key), None, false)
            else {
                return false;
            };
            crosslane_translate::model::mapping_scope_matches(&scope, context)
                && authorized(config, context, "kiro", target)
                && config
                    .api_key
                    .iter()
                    .find(|k| k.id.as_ref() == Some(key))
                    .is_some_and(|k| {
                        crosslane_kiro::catalog::activation_candidates(
                            config,
                            rule,
                            &k.allowed_models,
                            context,
                        )
                        .any(|source| authorized(config, context, "kiro", source))
                    })
        })
    })
}

pub(super) fn preview_config(config: &Config) -> Option<Value> {
    let expanded = config
        .uses_capacity_defaults()
        .then(|| config.clone().into_kiro_routing());
    let config = expanded.as_ref().unwrap_or(config);
    let policy = config.pool.untagged.as_ref()?;
    let claude = &policy.claude;
    let transfers = claude.failover.iter().map(|f| {
        let mapping = config.model_mapping.iter().find(|r| r.name == f.target_mapping);
        let target = mapping.and_then(|r| r.target_models.first()).map(|id| config.unqualified_model(id));
        let has_budget = target.is_some_and(|id| policy.transfer_target.iter()
            .any(|t| t.provider == "kiro" && model_key(&t.model) == model_key(id)));
        let state = if !f.enabled {
            "disabled"
        } else if !policy.executing() {
            "observe"
        } else if !has_budget {
            "missing_target_budget"
        } else if f.approved_quality().is_none() {
            "missing_quality_or_cost_approval"
        } else if f.when == FailoverWhen::Never && !(f.partial.mode.executing()
                    && (policy.mode != UntaggedMode::Hold || f.partial.safe_on_hold)) {
            "observe"
        } else if !mapping.is_some_and(|m| has_authorized_scope(config, f, m)) {
            "no_authorized_scope"
        } else {
            "requires_runtime_checks"
        };
        json!({
            "name": f.name, "service_ids": f.service_ids, "api_key_ids": f.api_key_ids,
            "source_models": f.source_models, "target": target, "state":state,
            "when": f.when, "partial":f.partial.mode,
            "request_classes":f.partial.request_classes,
            "triggers":f.partial.triggers, "allow_zero_on_duty":f.partial.allow_zero_on_duty,
            "max_share": f.partial.max_share, "max_inflight":f.partial.max_inflight,
            "approved_cost_ratio":f.approved_quality().map(|q|q.cost_ratio),
            "resume_after_full":f.partial.resume_after_full, "safe_on_hold":f.partial.safe_on_hold,
            "grace_shorter_than_stabilization": f.recovery_grace_seconds != 0 && f.recovery_grace_seconds < f.recovery_stable_seconds
        })
    }).collect::<Vec<_>>();
    let mut preview = preview_capacity(policy, config);
    preview["failover"] = Value::Array(transfers);
    Some(preview)
}

pub(super) fn render_preview_config(preview: &Value) -> String {
    let limit = |key: &str| {
        if preview[key] == 0 {
            "不限".to_owned()
        } else {
            text(&preview[key])
        }
    };
    let mut out = format!(
        "{}调度 {}  人数策略 {}  当班 {} 分钟  轮休 {} 分钟\n\
         交接 {}  间隔 {} 分钟  排空预算 {} 分钟  准备 {} 分钟  轮换组数 {}  预留比例 {}\n",
        scope_name(preview),
        text(&preview["mode"]),
        text(&preview["size_mode"]),
        text(&preview["active_minutes"]),
        text(&preview["rest_minutes"]),
        text(&preview["handoff"]),
        text(&preview["handoff_interval_minutes"]),
        text(&preview["drain_budget_minutes"]),
        text(&preview["prepare_minutes"]),
        text(&preview["rotation_groups"]),
        text(&preview["reserve_ratio"]),
    );
    if preview["shortage_policy"] == "adaptive" {
        out.push_str(&format!(
            "库存不足策略 adaptive  应急上岗比例 {}  应急轮休 {} 分钟{}\n",
            text(&preview["emergency_active_ratio"]),
            text(&preview["emergency_rest_minutes"]),
            if preview["mode"] == "hold" {
                "（冻结期间暂停）"
            } else {
                ""
            },
        ));
        if preview["prefer_continuity"] == true {
            out.push_str(&format!(
                "优先连续服务  应急可增至九成（向下取整）  新轮休最短 {} 分钟\n",
                text(&preview["min_emergency_rest_minutes"])
            ));
        }
        if preview["allow_shift_extension"] == true {
            out.push_str(&format!(
                "无替补时允许延期交班  有效上限 {} 分钟  延期期间不升并发、不借用\n",
                text(&preview["effective_extension_minutes"])
            ));
        }
    }
    out.push_str(&format!(
        "单号并发 {}  手动上限 {}  自动下限/初始/上限 {}/{}/{}\n\
         单号日常目标 {}  起步常规 {}  有效硬上限 {}（原上限 {}，Claude 上限 {}）\n",
        if preview["mode"] == "hold" || preview["adaptive_mode"] == "manual" {
            "手动"
        } else {
            "自动"
        },
        text(&preview["manual_limit"]),
        text(&preview["min_limit"]),
        text(&preview["initial_limit"]),
        text(&preview["max_limit"]),
        text(&preview["effective_target"]),
        text(&preview["effective_initial_limit"]),
        text(&preview["effective_hard_limit"]),
        limit("legacy_max_concurrent"),
        text(&preview["claude_max_concurrent"])
    ));
    if preview["mode"] == "hold" {
        out.push_str("冻结已核准的排班人数，停用新增突发借用。实际人数依赖现有班表。\n");
    } else if preview["size_mode"] == "ratio" {
        out.push_str(&format!(
            "轮换库存比例 {}  人数上限 {}  需求人数依赖实时库存，不使用保底和预热。\n",
            text(&preview["active_ratio"]),
            limit("max_size")
        ));
    } else {
        if preview["size_mode"] == "auto" {
            out.push_str(&format!(
                "保底在途 {}  目标利用率 {}  预热名额 {}  起步需求名额 {}\n",
                text(&preview["baseline_concurrency"]),
                text(&preview["target_utilization"]),
                text(&preview["prewarm_concurrency"]),
                text(&preview["required_slots"])
            ));
        } else {
            out.push_str("固定人数不使用保底和预热。\n");
        }
        out.push_str(&format!(
            "初始需求人数 {}  人数上限 {}  起步人数 {}  常规名额 {}  突发额外上限 {}\n\
             按同型号账号可互换估算，维持起步人数至少需要 {} 个可轮换 Claude 身份。\n",
            text(&preview["initial_requested"]),
            limit("max_size"),
            text(&preview["initial_size"]),
            text(&preview["initial_slots"]),
            text(&preview["initial_burst_ceiling"]),
            text(&preview["minimum_inventory"])
        ));
    }
    if preview["initial_requested"] != preview["initial_size"]
        && preview["requested_minimum_inventory"].is_number()
    {
        out.push_str(&format!(
            "按未裁剪的需求人数估算，至少需要 {} 个可轮换 Claude 身份。\n",
            text(&preview["requested_minimum_inventory"])
        ));
    }
    out.push_str(&format!(
        "实例共享上限  网关请求 {}  Kiro 生成连接 {}  其它流量也会占用。\n",
        text(&preview["request_limit"]),
        text(&preview["stream_limit"])
    ));
    if let Some(count) = preview["initial_near_handoff"]
        .as_u64()
        .filter(|count| *count > 0)
    {
        out.push_str(&format!(
            "按新班表起步，{count} 人已在交接前 {} 分钟内，不能借用突发名额。\n",
            text(&preview["near_handoff_minutes"])
        ));
    }
    for warning in preview["warnings"].as_array().into_iter().flatten() {
        out.push_str(match warning.as_str() {
            Some("no_failover_rules") => NO_ROUTES,
            Some("max_size_clipped") => "注意，max_size 限制了起步人数。\n",
            Some("insufficient_initial_slots") => {
                "注意，起步常规名额不足以覆盖保底或预热，首次切换执行模式可能被拒绝。\n"
            }
            Some("stream_limit_below_plan") => {
                "注意，upstream.pool.stream_max_connections 低于起步需求名额。\n"
            }
            Some("request_limit_below_plan") => {
                "注意，server.max_concurrent_requests 低于起步需求名额。\n"
            }
            Some("ratio_exceeds_rotation_share") => {
                "注意，当班比例超过扣除应急余量后的可持续比例，实际人数可能下调。\n"
            }
            Some("target_clipped") => "注意，日常目标已按有效硬上限下调。\n",
            Some("capacity_out_of_range") => {
                "注意，容量估算超出可表示范围，请检查人数、并发和班次。\n"
            }
            _ => continue,
        });
    }
    out.push_str("实际名额还受轮换、库存与健康约束。非 Claude 组无单账号并发限制。\n");
    for rule in preview["failover"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  {} → {}  {}{}\n",
            text(&rule["name"]),
            text(&rule["target"]),
            match rule["state"].as_str() {
                Some("disabled") => "已停用",
                Some("missing_target_budget") => "只观察，缺少目标共享预算",
                Some("missing_quality_or_cost_approval") => "只观察，缺少质量验收或费用批准",
                Some("no_authorized_scope") =>
                    "当前无可转入范围，请核对 Kiro、服务、Key 的启用状态和源模型、目标模型权限",
                Some("requires_runtime_checks") => "需运行时核实权限、容量及健康状态",
                _ => "只观察",
            },
            if rule["grace_shorter_than_stabilization"] == true {
                "  注意，过渡期短于稳定观察期"
            } else {
                ""
            }
        ));
        let list = |key: &str| {
            rule[key]
                .as_array()
                .into_iter()
                .flatten()
                .map(text)
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "    服务 {}  Key ID {}  源模型 {}\n\
             全组 {}  已核准费用比 {}\n\
             部分分流 {}  部分转入比例上限 {}  部分转入并发上限 {}\n\
             触发条件 {}  允许零名额分流 {}  请求类型 {}\n",
            list("service_ids"),
            list("api_key_ids"),
            list("source_models"),
            text(&rule["when"]),
            text(&rule["approved_cost_ratio"]),
            text(&rule["partial"]),
            text(&rule["max_share"]),
            text(&rule["max_inflight"]),
            list("triggers"),
            text(&rule["allow_zero_on_duty"]),
            list("request_classes"),
        ));
    }
    out.push_str("用 crosslane pool --provider kiro --model <模型> --explain 核对当前可用容量。\n");
    out
}

/// Only IDs cross the rule-matching boundary. A mistyped selector can be a
/// secret, so neither diagnostics nor successful output may echo it.
pub(crate) fn inspection_context<'a>(
    config: &'a Config,
    provider: &'a str,
    service: Option<&str>,
    api_key: Option<&str>,
    remaining_percent: Option<f64>,
    partial: bool,
) -> Result<ModelMappingContext<'a>> {
    use crosslane_core::ids::index_by_id_or_name;
    let service = service
        .map(|selector| {
            index_by_id_or_name(&config.proxy_service, selector, |s| {
                (Some(&s.id), Some(&s.name))
            })
            .map(|i| &config.proxy_service[i])
            .filter(|s| s.enabled && config.allowed_providers_for_service(s).contains(&provider))
            .context("代理服务不存在、已停用或不允许该提供源")
        })
        .transpose()?;
    let key = match (api_key, service) {
        (Some(selector), _) => Some(selector),
        (None, Some(service)) => match service.api_key_ids.as_slice() {
            [only] => Some(only.as_str()),
            _ if partial => None,
            _ => bail!("该服务需要指定 --api-key"),
        },
        _ => None,
    };
    let api_key_id = key
        .map(|selector| {
            index_by_id_or_name(&config.api_key, selector, |key| {
                (key.id.as_deref(), Some(&key.name))
            })
            .map(|i| &config.api_key[i])
            .filter(|k| k.enabled && config.allowed_providers_for_key(k).contains(&provider))
            .and_then(|k| k.id.as_deref())
            .filter(|id| service.is_none_or(|s| s.api_key_ids.iter().any(|v| v == id)))
            .context("API Key 不存在、已停用或未获授权")
        })
        .transpose()?;
    Ok(ModelMappingContext {
        provider_id: provider,
        service_id: service.map(|s| s.id.as_str()),
        api_key_id,
        remaining_percent,
    })
}

pub(crate) fn local_model<'a>(config: &Config, provider: &str, input: &'a str) -> Result<&'a str> {
    let model = input.strip_prefix(&format!("{provider}/")).unwrap_or(input);
    if model.trim().is_empty() || config.unqualified_model(model) != model {
        bail!("请指定单个模型 ID，前缀必须与提供源一致");
    }
    Ok(model)
}

/// Match the gateway checks even for static previews with no pool RPC.
pub(crate) fn mapping_allowed(
    config: &Config,
    context: ModelMappingContext<'_>,
    providers: &[crosslane_core::config::ProviderConfig],
    input: &str,
    route: &ModelRoute,
) -> bool {
    let origin = context.provider_id;
    let (destination, target) = crate::mapped_provider_target(providers, origin, &route.mapped);
    let direct = route
        .rule_index
        .is_some_and(|i| config.model_mapping[i].kind == "direct");
    let source = input
        .strip_prefix(origin)
        .and_then(|s| s.strip_prefix('/'))
        .unwrap_or(input);
    // A cross-provider selection leaves the Kiro executor early. Only
    // direct mappings and the automatic capacity path check both ACLs there.
    let policy = config.pool.untagged.as_ref().filter(|p| p.executing());
    let capacity = input.starts_with("kiro/")
        && policy.is_some_and(|p| {
            p.claude.failover.iter().any(|rule| {
                rule.automatic
                    && rule
                        .service_ids
                        .iter()
                        .any(|s| Some(s.as_str()) == context.service_id)
            })
        });
    let check_source =
        direct || (origin == "kiro" && policy.is_some() && (destination == origin || capacity));
    providers.iter().any(|p| {
        p.id == origin
            && p.enabled
            && (origin == destination || p.routing.allow_cross_provider_fallback)
    }) && providers.iter().any(|p| p.id == destination && p.enabled)
        && (!check_source
            || authorized(
                config,
                context,
                origin,
                crosslane_translate::model::strip_discovery_prefix(source),
            ))
        && (!direct || authorized(config, context, destination, target))
}

pub(crate) fn authorized(
    config: &Config,
    context: ModelMappingContext<'_>,
    provider: &str,
    model: &str,
) -> bool {
    use crosslane_translate::model::model_glob_matches;
    let qualified = format!("{provider}/{model}");
    !config.is_model_disabled(model)
        && !config.is_model_disabled(&qualified)
        && context.service_id.is_none_or(|id| {
            config
                .proxy_service
                .iter()
                .any(|s| s.id == id && config.allowed_providers_for_service(s).contains(&provider))
        })
        && context.api_key_id.is_none_or(|id| {
            config.api_key.iter().any(|key| {
                key.id.as_deref() == Some(id)
                    && config.allowed_providers_for_key(key).contains(&provider)
                    && (key.allowed_models.is_empty()
                        || key.allowed_models.iter().any(|pattern| {
                            model_glob_matches(pattern, model)
                                || model_glob_matches(pattern, &qualified)
                        }))
            })
        })
}

/// A daemon predating the built-in policy omits this table from its
/// effective snapshot. Do not predict routes it cannot actually serve.
pub(crate) async fn inspection_config(client: &mut AdminClient) -> Result<Config> {
    let show: crosslane_ipc::protocol::ConfigShowResult = client
        .call(method::CONFIG_SHOW, json!({"include_capacity_scope":true}))
        .await?;
    let supports_capacity = show.effective_json["pool"]["capacity_failover"].is_object();
    let config: Config =
        serde_json::from_value(show.effective_json).context("daemon 返回的生效配置无效")?;
    if !supports_capacity {
        return Ok(config);
    }
    let mut config = config.into_kiro_routing();
    if let (Some(ids), Some(policy)) = (show.capacity_service_ids, config.pool.untagged.as_mut()) {
        for rule in policy.claude.failover.iter_mut().filter(|r| r.automatic) {
            rule.service_ids.retain(|id| ids.contains(id));
        }
    }
    Ok(config)
}

pub(crate) fn route_condition<'a>(
    config: &'a Config,
    input: &str,
    ctx: ModelMappingContext<'_>,
    route: &mut ModelRoute,
) -> Option<&'a FailoverConfig> {
    if ctx.provider_id != "kiro" {
        return None;
    }
    let primary = if let Some(index) = route.rule_index {
        if !crosslane_translate::model::maps_claude(&config.model_mapping[index], input) {
            return None;
        }
        let local = route.mapped.strip_prefix("kiro/").unwrap_or(&route.mapped);
        if input.starts_with("kiro/") {
            format!("kiro/{local}")
        } else {
            local.to_owned()
        }
    } else {
        input.to_owned()
    };
    let (rule, canonical) = conditional(config, &primary, ctx.service_id, ctx.api_key_id)?;
    if route.rule_index.is_some() && !rule.automatic {
        return None;
    }
    route.mapped = canonical;
    Some(rule)
}

/// Resolve only the named condition. Runtime availability and permissions
/// remain the daemon's responsibility, even for this read-only preview.
pub(crate) fn conditional<'a>(
    config: &'a Config,
    model: &str,
    service_id: Option<&str>,
    key_id: Option<&str>,
) -> Option<(&'a FailoverConfig, String)> {
    let service = config
        .proxy_service
        .iter()
        .find(|s| Some(s.id.as_str()) == service_id)?;
    if !model.starts_with("kiro/") && config.allowed_providers_for_service(service) != ["kiro"] {
        return None;
    }
    let local = model.strip_prefix("kiro/").unwrap_or(model);
    crosslane_kiro::catalog::selected_failover(
        config.pool.untagged.as_ref()?,
        local,
        ModelMappingContext {
            provider_id: "kiro",
            service_id,
            api_key_id: key_id,
            remaining_percent: None,
        },
    )
}

/// Keep the winning group fixed. Its targets must be checked for current
/// availability and permissions before performing the single weighted draw.
pub(crate) fn inspection_route(
    config: &Config,
    model: &str,
    context: ModelMappingContext<'_>,
    default: &str,
    include_groups: bool,
    input: &str,
) -> ModelRoute {
    let capacity = context.provider_id == "kiro"
        && (input.starts_with("kiro/")
            || config.proxy_service.iter().any(|s| {
                Some(s.id.as_str()) == context.service_id
                    && config.allowed_providers_for_service(s) == ["kiro"]
            }));
    if include_groups {
        if let Some(index) = first_routing_mapping(model, config, context, true, capacity)
            .filter(|i| config.model_mapping[*i].target_account_group.is_some())
        {
            let rule = &config.model_mapping[index];
            return ModelRoute {
                original: input.into(),
                mapped: rule
                    .target_models
                    .first()
                    .map(|s| config.unqualified_model(s).into())
                    .unwrap_or_default(),
                rule: Some(rule.name.clone()),
                rule_index: Some(index),
            };
        }
    }
    // Only the daemon can establish that the primary is genuinely absent.
    if context.provider_id == "kiro" {
        let mut route = map_routing_model(model, config, context, capacity);
        // The explicit provider prefix determines whether a multi-provider
        // service may skip the old blanket map during the daemon preview.
        route.original = input.into();
        route
    } else {
        map_model_with_groups(model, &config.model_mapping, context, default, false)
    }
}

pub(crate) fn ready(preview: &Value) -> bool {
    preview["visible"] == true
        && preview["eligible"].as_u64().is_some_and(|n| n > 0)
        && (preview["reason"] == "available" || preview["transferred"] == true)
}

/// A weighted primary is selected by the daemon. Its fallback and the
/// locally sampled branch can differ. Preserve explicit nulls in diagnostics.
pub(crate) fn preview_rules(
    route: &ModelRoute,
    failover: Option<&FailoverConfig>,
    preview: Option<&Value>,
) -> (Option<String>, Option<String>) {
    if let Some(routing) = preview.map(|p| &p["routing"]).filter(|r| r.is_object()) {
        return (
            routing["mapping_rule"].as_str().map(str::to_owned),
            routing["fallback_rule"].as_str().map(str::to_owned),
        );
    }
    // Older daemons returned only the candidate summary.
    (
        route.rule.clone(),
        failover
            .filter(|_| preview.is_none_or(|p| p["legacy_mapping"] != true))
            .map(|r| r.name.clone()),
    )
}

pub(crate) async fn preview_route(
    client: &mut AdminClient,
    route: &ModelRoute,
    context: ModelMappingContext<'_>,
    rule: Option<&ModelMappingRule>,
    failover: Option<&FailoverConfig>,
    ordinary: bool,
) -> Result<Option<Value>> {
    let group = rule.and_then(|r| r.target_account_group);
    if !ordinary && group.is_none() && failover.is_none() {
        return Ok(None);
    }
    let Some(rule) = rule.filter(|r| group.is_some() && r.target_models.len() > 1) else {
        return target_preview(client, route, context, group, failover)
            .await
            .map(Some);
    };
    let mut targets = Vec::new();
    let mut candidates = Vec::new();
    for (i, target) in rule.target_models.iter().enumerate() {
        let weight = rule
            .weights
            .as_ref()
            .and_then(|w| w.get(i))
            .copied()
            .unwrap_or(1);
        if weight == 0 {
            continue;
        }
        let mut selected = route.clone();
        selected.mapped = target.strip_prefix("kiro/").unwrap_or(target).into();
        let preview = target_preview(client, &selected, context, group, None).await?;
        let ready = ready(&preview);
        targets.push(
            json!({"model":selected.mapped, "weight":weight, "ready":ready,
            "eligible":preview["eligible"],"ready_accounts":preview["ready_accounts"],
            "at_capacity_accounts":preview["at_capacity_accounts"],"reason":preview["reason"]}),
        );
        if ready {
            candidates.push((u64::from(weight), preview));
        }
    }
    let mut chosen = if candidates.is_empty() {
        json!({"model":null,"visible":false,"eligible":0,"reason":"no_group_target"})
    } else {
        let draw = WeightedIndex::new(candidates.iter().map(|(weight, _)| *weight))?;
        candidates
            .swap_remove(draw.sample(&mut rand::thread_rng()))
            .1
    };
    chosen["targets"] = Value::Array(targets);
    Ok(Some(chosen))
}

async fn target_preview(
    client: &mut AdminClient,
    route: &ModelRoute,
    context: ModelMappingContext<'_>,
    group: Option<AccountGroup>,
    failover: Option<&FailoverConfig>,
) -> Result<Value> {
    let mut result: Value = client.call(method::POOL, json!({
        "model":route.mapped, "service_id":context.service_id, "api_key_id":context.api_key_id,
        "target_account_group":group, "input_model":route.original, "mapping":group.and(route.rule.as_deref()),
        "failover":failover.filter(|_|route.rule_index.is_none()).map(|f| &f.name),
    })).await?;
    check_key_scope(&mut result, context.service_id, context.api_key_id)?;
    let preview = result["preview"]
        .as_object()
        .context("当前 daemon 不支持目标组候选预览，请升级 crosslaned")?;
    let mut preview = preview.clone();
    if route.rule_index.is_some()
        && failover.is_some()
        && result["scheduling_schema"]
            .as_u64()
            .is_some_and(|v| v < crosslane_ipc::protocol::MAPPED_SCHEDULING_SCHEMA)
    {
        preview.insert("legacy_mapping".into(), true.into());
    }
    if result["route_diagnostics"] == true && result["diagnostics"]["routing"].is_object() {
        preview.insert("routing".into(), result["diagnostics"]["routing"].clone());
    }
    if let Some(ready) = result["ready_accounts"].as_u64() {
        preview.insert("ready_accounts".into(), ready.into());
    }
    let mut excluded = std::collections::BTreeMap::new();
    let mut full = 0usize;
    for a in result["accounts"].as_array().into_iter().flatten() {
        let reason = a["reason"].as_str().unwrap_or("unknown");
        if a["eligible"] == false {
            *excluded.entry(reason).or_insert(0_usize) += 1;
        } else if a["eligible"] == true && reason == "at_capacity" {
            // A full account remains a compatible candidate. Keep it out
            // of the incompatible-account total to avoid double counting.
            full += 1;
        }
    }
    if full > 0 {
        preview.insert("at_capacity_accounts".into(), full.into());
    }
    preview.insert("excluded_by_reason".into(), json!(excluded));
    Ok(Value::Object(preview))
}

pub(crate) fn render_preview_route(v: &Value) -> String {
    let readiness = |row: &Value| {
        let mut status = String::new();
        if let Some(ready) = row["ready_accounts"].as_u64() {
            status.push_str(&format!("  其中就绪 {ready}"));
        }
        if let Some(full) = row["at_capacity_accounts"].as_u64() {
            status.push_str(&format!("  已满 {full}"));
        }
        status
    };
    // For a selected transfer the daemon exposes the remaining transfer
    // allowance and sets the synthetic primary active count to zero.
    let slots = if v["transferred"] == true {
        format!("剩余转入名额 {}", text(&v["capacity"]))
    } else {
        format!("名额 {}  在途 {}", text(&v["capacity"]), text(&v["active"]))
    };
    let mut out = format!(
        "预览模型  {}  账号组 {}\n候选账号  {}{}  {slots}  原因 {}\n",
        text(&v["model"]),
        text(&v["group"]),
        text(&v["eligible"]),
        readiness(v),
        text(&v["reason"])
    );
    for t in v["targets"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "    {}  权重 {}  候选 {}{}  {}\n",
            text(&t["model"]),
            text(&t["weight"]),
            text(&t["eligible"]),
            readiness(t),
            text(&t["reason"])
        ));
    }
    if let Some(counts) = v["excluded_by_reason"]
        .as_object()
        .filter(|m| !m.is_empty())
    {
        out.push_str(&format!(
            "排除原因  {}\n",
            counts
                .iter()
                .map(|(key, n)| format!("{key} {n}"))
                .collect::<Vec<_>>()
                .join("，")
        ));
    }
    out.push_str("仅预览当前候选，不发起推理，不占用名额。\n");
    out
}

fn request_scope(v: &Value) -> String {
    let service = v["service_id"].as_str().filter(|s| !s.is_empty());
    let key = v["api_key_id"].as_str().filter(|s| !s.is_empty());
    match (service, key) {
        (Some(service), Some(key)) => format!("服务 {service}  Key ID {key}"),
        (None, Some(key)) => format!("Key ID {key}  关联服务的账号并集"),
        (Some(service), None) => format!("服务 {service}  Key 未指定"),
        (None, None) if v["schedule"]["scoped"] == true => "服务或 Key 范围".into(),
        (None, None) => "全局预览".into(),
    }
}

pub(crate) fn render_route_scope(v: &Value) -> String {
    let selected = |field: &str, fallback: &str| {
        v[field]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
            .to_owned()
    };
    let mut out = format!(
        "{}  映射规则 {}  条件规则 {}\n",
        request_scope(v),
        if v["diagnostics"]["routing"].is_object() {
            v["diagnostics"]["routing"]["mapping_rule"]
                .as_str()
                .unwrap_or("无")
                .to_owned()
        } else {
            selected("mapping_rule", "无")
        },
        selected("failover", "无")
    );
    if v["simulated"] == true {
        out.push_str("观察模式的容量为模拟值。\n");
    }
    if v["failover"].is_string() {
        out.push_str("按无历史、无工具的简短流式消息预览。\n");
    }
    if let Some(ready) = v["ready_accounts"]
        .as_u64()
        .filter(|_| v["preview"]["ready_accounts"].is_null())
    {
        out.push_str(&format!("当前就绪账号 {ready}\n"));
    }
    // models.resolve may only provide the selected IDs, without routing diagnostics.
    if v["diagnostics"]["routing"].is_null()
        && ["service_id", "api_key_id"]
            .iter()
            .any(|id| v[*id].as_str().is_none_or(str::is_empty))
    {
        out.push_str(MISSING_SCOPE_HINT);
    } else {
        out.push_str(preview_scope_hint(&v["diagnostics"]["routing"]));
    }
    out.push_str(&render_preview_route(&v["preview"]));
    out
}

pub(super) async fn explain_mapping(
    client: &mut AdminClient,
    config: &Config,
    input: &str,
    ctx: ModelMappingContext<'_>,
    scenario: &str,
    route: &ModelRoute,
) -> Result<Value> {
    let mut response: Value = client
        .call(
            method::POOL,
            json!({"model":input,"input_model":input,"service_id":ctx.service_id,
        "api_key_id":ctx.api_key_id,"explain":true,"scenario":scenario}),
        )
        .await?;
    check_key_scope(&mut response, ctx.service_id, ctx.api_key_id)?;
    if response["route_diagnostics"] != true || !response["diagnostics"]["routing"].is_object() {
        bail!("当前 daemon 不支持路由诊断，请先升级 crosslaned")
    }
    let mut diag = response["diagnostics"]["routing"].take();
    let mut preview = response["preview"].take();
    if ctx.remaining_percent.is_some()
        && ctx.service_id.is_some()
        && ctx.api_key_id.is_some()
        && route.rule_index.is_some_and(|i| {
            config.model_mapping[i]
                .max_remaining_credit_percent
                .is_some()
        })
        && authorized(
            config,
            ctx,
            "kiro",
            crosslane_translate::model::strip_discovery_prefix(
                input.strip_prefix("kiro/").unwrap_or(input),
            ),
        )
        && authorized(config, ctx, "kiro", &route.mapped)
        && !matches!(
            diag["scope"].as_str(),
            Some("model_unauthorized" | "model_disabled" | "cross_provider")
        )
    {
        // A credit condition cannot be committed before account selection.
        diag["credit_assumption"] = json!(ctx.remaining_percent);
        diag["conditional_rule"] = json!(route.rule);
        diag["conditional_model"] = json!(route.mapped);
        diag["decision"] = "credit_pending".into();
        diag["predicted_model"] = Value::Null;
    }
    if matches!(
        diag["decision"].as_str(),
        Some("weighted" | "undetermined" | "credit_pending")
    ) {
        preview = Value::Null;
    } else {
        preview["ready_accounts"] = response["ready_accounts"].take();
    }
    Ok(
        json!({"provider":"kiro","service":ctx.service_id,"api_key_id":ctx.api_key_id,"input":input,
        "matched_rule":diag["mapping_rule"],"result":diag["predicted_model"],"preview":preview,"mode":diag["mode"],
        "target_account_group":preview["group"],"failover":diag["fallback_rule"],"simulated":scenario!="current"||diag["mode"]!="enforce",
        "diagnostics":{"routing":diag}}),
    )
}

pub(super) fn render_routing(v: &Value) -> String {
    use std::fmt::Write;
    if !v.is_object() {
        return String::new();
    }
    let mut out = format!(
        "只读预览  {}  {}  {}  无状态短文本，未要求原型号\n",
        text(&v["scenario"]),
        text(&v["mode"]),
        text(&v["scope"])
    );
    let _ = writeln!(
        out,
        "请求 {}  普通映射 {}  调度型号 {}  预计结果 {}  {}",
        text(&v["input_model"]),
        text(&v["mapping_rule"]),
        text(&v["scheduled_model"]),
        text(&v["predicted_model"]),
        text(&v["decision"])
    );
    let _ = writeln!(
        out,
        "采样 {}  策略版本 {}",
        timestamp(&v["sampled_at_ms"]),
        text(&v["policy_generation"])
    );
    if v["scenario"] != "current" && v["decision"] != "weighted" && v["scenario_applied"] != true {
        out.push_str("当前路径无法应用该假设，保留原条件。\n");
    }
    for row in v["candidates"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "  {}  {}  priority {}  {}",
            text(&row["rule"]),
            text(&row["type"]),
            text(&row["priority"]),
            text(&row["reason"])
        );
    }
    if v["credit_assumption"].is_number() {
        let _ = writeln!(
            out,
            "额度假设 {}%  {} → {}，待选定账号后确认",
            text(&v["credit_assumption"]),
            text(&v["conditional_rule"]),
            text(&v["conditional_model"])
        );
    }
    for path in v["paths"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "  {}  权重 {}  {}  备用规则 {}  触发 {}  预计 {}  受限 {}",
            text(&path["model"]),
            text(&path["weight"]),
            text(&path["routing"]["decision"]),
            text(&path["routing"]["fallback_rule"]),
            text(&path["routing"]["trigger"]),
            text(&path["routing"]["predicted_model"]),
            text(&path["routing"]["blocked_by"])
        );
    }
    if v["truncated"] == true {
        out.push_str("候选列表已截断\n");
    }
    let e = &v["evidence"];
    let c = &v["capacity"];
    if e.is_object() {
        let proof = &e["proof"];
        let _ = writeln!(
            out,
            "目录  型号 {}  整组 {}  已核实 {}/{}  缺失确认 {} 轮  有效至 {}  复核 {}",
            text(&e["model_status"]),
            text(&e["group_status"]),
            text(&proof["confirmed"]),
            text(&proof["scope_size"]),
            text(&e["rounds"]),
            timestamp(if proof["valid_until_ms"].is_number() {
                &proof["valid_until_ms"]
            } else {
                &e["catalog_valid_until_ms"]
            }),
            timestamp(&e["next_check_ms"])
        );
        let _ = writeln!(
            out,
            "容量  常规 {}  空闲 {}  可借 {}  在途 {}  预约 {}  排队 {}  缺口 {}  分流在途 {}  可转入 {}",
            text(&c["ordinary"]),
            text(&c["free"]),
            text(&c["burst_slots"]),
            text(&c["active"]),text(&c["reserved"]),
            text(&c["queued"]),
            text(&c["gap"]),
            text(&c["transfer_sent"]),
            text(&c["remaining"])
        );
    }
    if v["fallback_rule"].is_string() || v["blocked_by"].is_string() {
        let _ = writeln!(
            out,
            "备用 {}  {}  {}  触发 {}  阻止 {}  下次复核 {}",
            text(&v["fallback_source"]),
            text(&v["fallback_rule"]),
            text(&v["fallback_model"]),
            text(&v["trigger"]),
            text(&v["blocked_by"]),
            timestamp(&c["next_start_ms"])
        );
    }
    let h = &v["history"];
    if h.is_object() {
        let _ = writeln!(
            out,
            "最近决定 {} @ {}  主模型最近发送 {}  最近成功 {}  首次转入成功 {}",
            text(&h["last_decision"]),
            timestamp(&h["last_decision_ms"]),
            timestamp(&h["last_primary_send_ms"]),
            timestamp(&h["last_primary_success_ms"]),
            timestamp(&h["first_transfer_success_ms"])
        );
        if h["first_available_ms"].is_number()
            && h["first_return_send_ms"].is_null()
            && c["free"].as_u64().is_some_and(|n| n > 0)
        {
            out.push_str("已具备回切条件，尚无新请求\n");
        }
        if h["first_return_send_ms"].is_number() {
            let _ = writeln!(
                out,
                "回切首次发送 {}  首次成功 {}",
                timestamp(&h["first_return_send_ms"]),
                timestamp(&h["first_return_success_ms"])
            );
        }
    }
    if let Some(hint) = v["next_step"].as_str() {
        let _ = writeln!(out, "建议  {hint}");
    }
    out
}
