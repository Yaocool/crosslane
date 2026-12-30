//! Operational Kiro scheduling alerts. Persistent destination suppression
//! lives in the same notifier as quota alerts. Polling never holds a pool
//! decision lock while it touches a webhook or its on-disk incident state.
use super::{markdown_code, AppState, WebhookEvent, WebhookEventKind};
use crosslane_notify::Notifier;
use crosslane_pool::{
    catalog::{is_claude, is_claude_or_auto, ProofStatus},
    ScheduleHealth,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

mod quota;

const KIND: WebhookEventKind = WebhookEventKind::PoolScheduling;

pub(crate) fn spawn(state: Arc<AppState>, shutdown: CancellationToken) {
    crate::tasks::spawn_supervised(
        "pool_alerts",
        state,
        shutdown,
        |state, shutdown| async move {
            let mut monitor = Monitor::default();
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled()=>break,
                    _ = tick.tick()=>{
                        let notifier=state.notifier();
                        if !notifier.listens_for(KIND){continue;}
                        let snapshot=state.pool().schedule_health();
                        monitor.quota.update(&state, snapshot.as_ref());
                        let mut work=std::mem::take(&mut monitor);
                        // Notifier incident updates use synchronous file locking.
                        monitor=tokio::task::spawn_blocking(move ||{
                            work.sync(&notifier, snapshot.as_ref());
                            work
                        }).await.unwrap_or_default();
                    }
                }
            }
        },
    );
}

#[derive(Default)]
struct Monitor {
    quota: quota::Forecast,
    consecutive: BTreeMap<String, u8>,
    missing: BTreeSet<String>,
    last: BTreeMap<String, String>,
    incidents: BTreeSet<String>,
}

struct Risk {
    id: String,
    label: String,
    message: String,
    immediate: bool,
}

fn escalation(id: &str) -> Option<String> {
    if id == "handoff-forecast" {
        return Some("handoff-imminent".into());
    }
    id.strip_prefix("target/")
        .map(|model| format!("target-paused/{model}"))
}

impl Monitor {
    fn assess(&mut self, health: Option<&ScheduleHealth>) -> Vec<Risk> {
        self.incidents.clear();
        let mut risks = Vec::new();
        let mut add = |id: String, label: &str, detail: String, immediate: bool| {
            risks.push(Risk {
                id,
                label: label.to_owned(),
                message: detail,
                immediate,
            });
        };
        let Some(h) = health else {
            return risks;
        };
        if let Some(error) = &h.storage_error {
            add(
                "state".into(),
                "调度状态异常",
                format!("状态码 `{error}`。检查存储、时钟及调度实例独占情况。"),
                true,
            );
        }
        if !h.enforcing || h.storage_error.is_some() {
            return risks;
        }
        let r = &h.rotation;
        let current = || {
            format!("Claude 当班 {} 人，可接单资格 {} 人，常规名额 {}，在途 {}，排空 {} 人，轮休 {} 人。",r.on_duty,r.available,r.ordinary,r.sent,r.draining,r.resting)
        };
        // A previously staffed emergency rotation can lose its final
        // directory row. Deletion is neither recovery nor a GPT-only boot.
        let known_claude = h.known_claude || r.emergency;
        if known_claude && r.available == 0 {
            add(
                "no-on-duty".into(),
                "Claude 当班可用人数归零",
                current(),
                true,
            );
        }
        if r.emergency {
            add(
                "emergency".into(),
                "Claude 库存不足，已进入应急轮换",
                format!(
                    "{} 可轮换 {} 人，常规轮换上限 {} 人，应急计划 {} 人，新轮休 {} 分钟。",
                    current(),
                    r.inventory,
                    r.strict_ceiling,
                    r.target,
                    r.effective_rest_minutes
                ),
                true,
            );
        }
        if let Some(end) = r.earliest_extension_end_ms {
            add("shift-extension".into(), "Claude 暂无合适替补，已延期交班",
                format!("{} {} 人延期，最早将在 {} 秒后停止接单。请补充同服务且模型可用的账号，或核对分流授权和目标容量。",current(),r.extended,end.saturating_sub(h.at_ms).div_ceil(1000)),true);
        }
        if let Some(remaining) = r
            .last_holder_at_risk_ms
            .map(|t| t.saturating_sub(h.at_ms))
            .filter(|remaining| *remaining <= h.preparation_ms.max(60_000))
        {
            add(
                "last-holder".into(),
                "最后一个可接单的 Claude 账号临近交班，暂无合适替补",
                format!(
                    "{} 距当前截止时间约 {} 秒，轮休期间可能出现空档。请检查服务授权和备用容量。",
                    current(),
                    remaining.div_ceil(1000)
                ),
                true,
            );
        }
        if let Some(hours) = self.quota.hours().filter(|hours| *hours < 6.) {
            add("credit-forecast".into(), "Claude 预计可用额度不足 6 小时",
                format!("按近期上游额度变化估算，当前 {} 个可轮换账号合计还可使用约 {hours:.1} 小时。请提前补充账号并确认服务授权和模型目录。", h.quota_accounts.len()), false);
        }
        if h.unverified > 0 {
            add(
                "catalog".into(),
                "账号目录尚未核实",
                format!(
                    "{} 个账号尚无可信目录。无法据此确认 Claude 已下线。",
                    h.unverified
                ),
                false,
            );
        }
        if known_claude && r.ordinary < r.required {
            add(
                "capacity".into(),
                "常规名额不足",
                format!("{} 压力目标需要 {} 路。", current(), r.required),
                false,
            );
        }
        if let Some(at) = r.first_gap_ms {
            let remaining = at.saturating_sub(h.at_ms);
            let imminent = remaining <= h.preparation_ms;
            add(
                if imminent {
                    "handoff-imminent"
                } else {
                    "handoff-forecast"
                }
                .into(),
                if imminent {
                    "即将交班，替补仍不足"
                } else {
                    "预计交班替补不足"
                },
                format!(
                    "{} 预计 {} 秒后缺 {} 人，已预订 {} 人。",
                    current(),
                    remaining / 1_000,
                    r.first_gap,
                    r.prebooked
                ),
                imminent,
            );
        }
        if r.reserve > r.forecast_reserve && known_claude {
            add(
                "standby".into(),
                "预计应急余量不足",
                format!(
                    "{} 预测最低余量 {} 人，期望保留 {} 人。",
                    current(),
                    r.forecast_reserve,
                    r.reserve
                ),
                false,
            );
        }
        if r.over_budget_drains + r.overdue_bursts > 0 {
            add(
                "overruns".into(),
                "排空或临时借用超时",
                format!(
                    "排空超时 {} 人，临时借用超时 {} 路。已有生成继续收尾。",
                    r.over_budget_drains, r.overdue_bursts
                ),
                true,
            );
        }
        for i in &r.incidents {
            if i.continuous || i.overload {
                // A rotation can lose access to all of an account's seats
                // while a catalog change is pending. This is not evidence
                // that the upstream removed a sibling GPT model.
                let (label, subject) = if is_claude(&i.model) {
                    ("Claude 连续失效或过载", "型号")
                } else if is_claude_or_auto(&i.model) {
                    ("Kiro 自动选模入口受限", "自动选模入口")
                } else if i.overload {
                    ("轮换账号上的模型过载", "型号")
                } else {
                    ("轮换账号的模型可用名额波动", "型号")
                };
                add(
                    format!("loss/{}", i.model),
                    label,
                    format!(
                        "{subject} `{}`，原有 {} 个名额，已验证 {} 个，正在恢复 {} 个。",
                        markdown_code(&i.model),
                        i.baseline,
                        i.stable,
                        i.recovering
                    ),
                    true,
                );
            }
        }
        for (model, ids) in &h.denied {
            let subset = ids.iter().take(12).cloned().collect::<Vec<_>>().join(", ");
            let (label, subject) = if model.eq_ignore_ascii_case("auto") {
                ("Kiro 自动选模请求被上游拒绝", "自动选模入口")
            } else {
                ("模型访问被上游拒绝", "型号")
            };
            add(
                format!("access/{model}"),
                label,
                format!(
                    "{subject} `{}`，涉及 {} 个账号。账号 ID（最多 12 个） `{}`。",
                    markdown_code(model),
                    ids.len(),
                    markdown_code(&subset)
                ),
                true,
            );
        }
        for (what, items) in [("区域", &h.regions), ("模型", &h.models)] {
            for name in items {
                let subject = if what == "模型" && name.eq_ignore_ascii_case("auto") {
                    "Kiro 自动选模入口"
                } else {
                    what
                };
                add(
                    format!("shared/{what}/{name}"),
                    "上游共享资源暂停",
                    format!(
                        "{subject} `{}` 证实有共享限制，暂停该范围内的新派单。",
                        markdown_code(name)
                    ),
                    true,
                );
            }
        }
        for target in &h.failover.targets {
            if matches!(target.status, "paused" | "warning" | "recovering" | "trial") {
                let paused = target.status == "paused";
                let prefix = if paused { "target-paused" } else { "target" };
                add(
                    format!("{prefix}/{}", target.model),
                    if paused {
                        "备用目标已暂停"
                    } else {
                        "备用目标受限"
                    },
                    format!(
                        "目标 `{}`，状态 `{}`，转入占用 {} 路，可用上限 {} 路，近窗失败 {} 次。",
                        target.model,
                        target.status,
                        target.inflight,
                        target.limit,
                        target.failure_count
                    ),
                    paused,
                );
            }
        }
        for scope in &h.failover.scopes {
            // The facility may assign arbitrary names to keys. Keep raw
            // key IDs out of webhooks and use the stable outage generation
            // instead of a request, alias or fluctuating slot count.
            let mut hash = Sha256::new();
            for key in [&scope.service, &scope.key, &scope.rule, &scope.model] {
                hash.update((key.len() as u64).to_le_bytes());
                hash.update(key.as_bytes());
            }
            let hash = format!("{:x}", hash.finalize());
            let id = format!(
                "{}/{}",
                &hash[..16],
                scope.incident_ms.or(scope.opened_ms).unwrap_or(0)
            );
            if scope.incident_ms.is_some() || scope.opened_ms.is_some() {
                self.incidents.insert(id.clone());
            }
            let detail = || {
                format!(
                "服务 `{}`，规则 `{}`，`{}` → `{}`。已核实 {}/{} 个账号，需求 {} 路，常规名额 {} 路，已转入 {} 路，备用身份 {} 个。授权状态 `{}`，最近决定 `{}`。事件 `{}`。",
                scope.service, scope.rule, scope.model, scope.target, scope.confirmed, scope.scope_size,
                scope.demand, scope.capacity, scope.transferred, scope.available_targets, scope.approval, scope.reason, id
            )
            };
            let full = scope.opened_ms.is_some() && scope.restored_ms.is_none();
            let blocked = scope.gap > scope.transferred && scope.free == 0 && scope.demand > 0;
            if scope.proof_status == ProofStatus::Pending && !full {
                add(
                    format!("phase/confirm/{id}"),
                    if scope.group_status == ProofStatus::Present {
                        "Claude 型号缺失待确认"
                    } else {
                        "Claude 组缺失待确认"
                    },
                    detail(),
                    false,
                );
            }
            if full {
                add(
                    format!("full/{id}"),
                    if scope.group_status == ProofStatus::Present {
                        "Claude 型号缺失，正在处理备用路由"
                    } else {
                        "Claude 组缺失，正在处理备用路由"
                    },
                    detail(),
                    true,
                );
                if scope.approved {
                    add(
                        format!("phase/allowed/{id}"),
                        "备用路由已获准，仍需逐请求验证",
                        detail(),
                        true,
                    );
                }
                if let Some(end) = scope
                    .grace_until_ms
                    .filter(|end| *end <= h.at_ms.saturating_add(60_000) && !scope.current_verified)
                {
                    let expired = end <= h.at_ms;
                    let phase = if expired { "expired" } else { "grace" };
                    add(
                        format!("phase/{phase}/{id}"),
                        if expired {
                            "恢复过渡已到期"
                        } else {
                            "恢复过渡即将到期"
                        },
                        format!(
                            "{} 剩余 {} 秒。",
                            detail(),
                            end.saturating_sub(h.at_ms) / 1000
                        ),
                        true,
                    );
                }
            }
            if scope.incident_ms.is_some() && !full && scope.reason == "capacity_shortage" {
                add(
                    format!("phase/shortage/{id}"),
                    "Claude 容量不足，备用路由已获准",
                    detail(),
                    true,
                );
            }
            if scope.incident_ms.is_some() && scope.first_return_success_ms.is_some() {
                add(
                    format!("phase/return/{id}"),
                    "主模型回切后首次生成成功",
                    detail(),
                    true,
                );
            }
            if scope.incident_ms.is_some() && scope.first_success_ms.is_some() {
                add(
                    format!("phase/success/{id}"),
                    "备用路由首次生成成功",
                    detail(),
                    true,
                );
            }
            if full || blocked {
                if scope.available_targets == 0 {
                    add(
                        format!("no-target/{id}"),
                        "没有可用的备用账号",
                        detail(),
                        true,
                    );
                } else if !scope.approved
                    && !matches!(scope.approval.as_str(), "partial_observe" | "observe")
                {
                    add(
                        format!("not-approved/{id}"),
                        "备用路由暂不可用",
                        detail(),
                        true,
                    );
                } else if scope.available_targets == 1 && scope.approved {
                    add(
                        format!("single-target/{id}"),
                        "备用路由只剩一个账号",
                        detail(),
                        false,
                    );
                }
            }
            if blocked {
                add(format!("short/{id}"), "主备容量均不足", detail(), false);
            }
        }
        risks
    }

    fn sync(&mut self, notifier: &Notifier, health: Option<&ScheduleHealth>) {
        let mut risks = self.assess(health);
        let old = notifier.scheduling_incidents();
        // A forecast can move back outside the handoff window. A paused
        // target can go through several recovery trials. Keep the highest
        // notified severity until a clean recovery, even across restarts.
        for risk in &mut risks {
            if let Some(higher) = escalation(&risk.id).filter(|id| old.contains(id)) {
                risk.id = higher;
            }
        }
        let mut current = risks.iter().map(|r| r.id.clone()).collect::<BTreeSet<_>>();
        // A phase is a milestone, not a condition. Losing approval while
        // the target pauses must not rearm an already delivered milestone.
        // This also works after a restart with only persisted receipts.
        current.extend(
            old.iter()
                .filter(|id| {
                    id.strip_prefix("phase/")
                        .and_then(|rest| rest.split_once('/'))
                        .is_some_and(|(_, incident)| self.incidents.contains(incident))
                })
                .cloned(),
        );
        self.last
            .retain(|k, _| current.contains(k) || old.contains(k));
        self.consecutive.retain(|k, _| current.contains(k));
        self.missing
            .retain(|k| !current.contains(k) && old.contains(k));
        for risk in risks {
            let count = self.consecutive.entry(risk.id.clone()).or_default();
            *count = count.saturating_add(1);
            if !risk.immediate && *count < 2 {
                continue;
            }
            self.last.insert(risk.id.clone(), risk.label.clone());
            let mut event =
                WebhookEvent::new(KIND, format!("Crosslane · {}", risk.label), risk.message);
            event.account_id = Some(risk.id);
            notifier.emit(event);
        }
        // Lost evidence is not a recovery signal. Two independent clean
        // snapshots are required before re-arming notifications.
        if health.is_some_and(|h| h.storage_error.is_some()) {
            self.missing.clear();
            return;
        }
        let uncertain = health.is_some_and(|h| h.enforcing && !h.ready && h.unverified > 0);
        for id in old.difference(&current) {
            if id == "credit-forecast"
                && health.is_some_and(|h| h.enforcing)
                && self.quota.hours().is_none()
            {
                self.missing.remove(id);
                continue;
            }
            // Storage health and an explicit policy deactivation are known
            // independently of whether management discovery is available.
            if uncertain && id != "state" {
                self.missing.remove(id);
                continue;
            }
            if self.missing.insert(id.clone()) {
                continue;
            }
            let escalated = escalation(id)
                .is_some_and(|higher| current.contains(&higher) || old.contains(&higher));
            if !escalated && !id.starts_with("phase/") {
                let label = self.last.get(id).map_or(id.as_str(), String::as_str);
                let state = if health.is_some_and(|h| h.enforcing) {
                    "已解除"
                } else {
                    "调度已停用"
                };
                let event = WebhookEvent::new(
                    KIND,
                    format!("Crosslane · 调度事件{state}"),
                    format!("此前事件「{label}」{state}。事件标识 `{id}`。"),
                );
                if !notifier.resolve_schedule_event(id, event) {
                    continue;
                }
            } else {
                notifier.resolve_incident(KIND, Some(id));
            }
            self.last.remove(id);
            self.missing.remove(id);
        }
    }
}

#[cfg(test)]
mod tests;
