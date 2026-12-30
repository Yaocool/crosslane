use super::{render_accounts, render_summary};
use crate::client::AdminClient;
use crate::output::print_json;
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use crosslane_ipc::protocol::method;
use serde_json::{json, Value};

#[derive(Debug, Subcommand)]
pub(crate) enum PoolCommand {
    /// 列出 Kiro 调度账号的名称、ID、轮换阶段、负载和异常原因。
    #[command(
        after_help = r#"仅列出调度成员及仍受轮休约束的账号。全部账号见 crosslane account list --provider kiro。
账号名称优先使用自定义名称，未设置时显示邮箱。同名账号用完整 ID 区分。
在途包含预约，已发是其中已发往上游的请求，常规名额包含已占用的名额。时间为 UTC。

多个筛选条件须同时满足。--model 用于查看对应模型的调度状态，不按模型剔除成员。
按服务查询时，只有一把绑定的 Key 才会自动选中。其他情况请用 --api-key 指定 ID 或名称。
只指定 Key 时显示各关联服务的账号并集。旧版 daemon 无法确认范围时，请补传 --service 或升级 crosslaned。

示例：
  crosslane pool list
  crosslane pool list --group claude --phase on-duty
  crosslane pool list --phase resting --service prod --api-key team
  crosslane pool list --abnormal
  crosslane --json pool list --group pending"#
    )]
    List(Filter),
    /// 查看或切换 Kiro 动态调度模式，设置参与轮换的账号范围。
    #[command(
        after_help = r#"status 只读。其他操作会校验配置并热加载，影响整个 Kiro 实例。
首次开启用 enable。只想模拟时用 observe。执行中可用 hold 暂停自动调整，用 enable 恢复。
disable 退回观察模式并保留配置。用 crosslane pool list 查看每个账号的实际阶段。

示例：
  crosslane pool scheduling status
  crosslane pool scheduling enable
  crosslane pool scheduling observe --scope all
  crosslane pool scheduling hold
  crosslane pool scheduling disable"#
    )]
    Scheduling {
        #[command(subcommand)]
        command: Option<Action>,
    },
}

#[derive(Debug, Args)]
pub(crate) struct Filter {
    /// 按已确认的模型能力或目录复核状态筛选。
    #[arg(long, value_enum)]
    group: Option<Group>,
    /// 按轮换阶段筛选。也可用 --state。
    #[arg(long, alias = "state", value_enum)]
    phase: Option<Phase>,
    /// 只看健康异常、未分组、高负载或处于冻结状态的账号。
    #[arg(long)]
    abnormal: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Group {
    /// 目录中有 Claude 模型。
    Claude,
    /// 已确认只有非 Claude 模型。
    #[value(alias = "non_claude")]
    NonClaude,
    /// 尚未分组，包含待复核的账号。
    Unknown,
    /// 仅查看正在等待目录复核的账号。
    Pending,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Phase {
    /// 在岗，包含延期交班。
    #[value(alias = "on_duty")]
    OnDuty,
    /// 待命。非 Claude 组不参与 Claude 轮换，仍可接收授权请求。
    Standby,
    /// 排空，等待已有请求结束。
    Draining,
    /// 轮休，暂不接收新请求。
    Resting,
    /// 已退出轮换，使用常规调度。
    Legacy,
}

impl Filter {
    fn includes(&self, row: &Value) -> bool {
        let group = match self.group {
            None => true,
            Some(Group::Claude) => row["group"] == "claude",
            Some(Group::NonClaude) => row["group"] == "non_claude",
            Some(Group::Unknown) => row["group"].is_null(),
            Some(Group::Pending) => row["catalog"] == "pending",
        };
        let phase = self.phase.is_none_or(|p| {
            row["phase"]
                == match p {
                    Phase::OnDuty => "on_duty",
                    Phase::Standby => "standby",
                    Phase::Draining => "draining",
                    Phase::Resting => "resting",
                    Phase::Legacy => "legacy",
                }
        });
        group
            && phase
            && (!self.abnormal
                || row["health"] != "available"
                || row["group"].is_null()
                || row["hot"] == true
                || row["frozen"] == true)
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// 只读查看调度模式、容量、排队、换班和分流情况。
    #[command(
        after_help = r#"不带筛选条件时显示实例汇总。按服务或 Key 查询时只显示相应范围的模式和路由诊断。
要核对某条请求，请同时指定客户端模型、服务和 Key。要看账号明细，请用 crosslane pool list。

示例：
  crosslane pool scheduling status
  crosslane pool scheduling status --model claude-opus-5 --service prod --api-key team
  crosslane --json pool scheduling status"#
    )]
    Status,
    /// 观察模拟结果，不对新请求执行动态轮换或容量分流。
    #[command(
        after_help = r#"这会修改配置。正在执行的策略也会退回观察模式。仅查看当前状态请用 status。
用 pool list 核对分组和待复核账号后，可用 enable 沿用同一范围开始执行。

示例：
  crosslane pool scheduling observe
  crosslane pool scheduling observe --scope all
  crosslane pool scheduling observe --tag prod --tag team-a"#
    )]
    Observe(Membership),
    /// 启用或恢复动态调度。默认优先 Claude，容量不足或整组缺失时转入 gpt-5.6-terra，恢复后自动回切。
    #[command(
        after_help = r#"首次默认只调度无标签账号，已有策略沿用原范围。范围调整不会扩大服务或 Key 的授权。
保留已有 model-map 和显式分流设置。首次启用可能先观察并等待目录确认，超时后用 status 检查。
执行后用 crosslane pool list --group claude 查看参与的账号。

示例：
  crosslane pool scheduling enable
  crosslane pool scheduling enable --scope all
  crosslane pool scheduling enable --scope selected --tag prod"#
    )]
    Enable(Membership),
    /// 暂停自动调整，保留调度约束和轮休。
    #[command(
        after_help = r#"只适用于已启用的调度。硬上限和既有轮休仍生效。用 enable 恢复自动调整，或用 disable 退出执行。

示例：
  crosslane pool scheduling hold
  crosslane pool scheduling status"#
    )]
    Hold,
    /// 退出执行并退回观察模式，保留配置和已有轮休。
    #[command(
        after_help = r#"新请求退出动态调度。已有请求仍需排空，轮休约束继续生效，期间 status 可能显示退出中。
用 enable 可按保留的范围和策略重新开启。

示例：
  crosslane pool scheduling disable
  crosslane pool scheduling status"#
    )]
    Disable,
}

#[derive(Debug, Args)]
pub(crate) struct Membership {
    /// untagged 仅无标签账号（首次默认），all 包含全部账号，selected 按标签选择。省略则沿用原范围。
    #[arg(long, value_parser = ["untagged", "all", "selected"])]
    scope: Option<String>,
    /// 替换参与调度的标签，命中任一即可。可重复或逗号分隔，隐含 --scope selected。
    #[arg(long, alias = "tags", value_delimiter = ',')]
    tag: Vec<String>,
}

fn set_enable_mode(root: &mut toml::Table, mode: &str, scope: &Membership) -> Result<()> {
    let pool = super::super::ensure_table(root, "pool")?;
    // Upgrades need no separate migration. Preserve every explicit
    // setting, including opt-outs, as well as the original model maps.
    let preset = super::super::ensure_table(pool, "capacity_failover")?;
    crosslane_store::config_migration::enable_capacity_defaults(preset)?;
    set_mode(root, mode, Some(scope))
}

fn set_mode(root: &mut toml::Table, mode: &str, scope: Option<&Membership>) -> Result<()> {
    let pool = super::super::ensure_table(root, "pool")?;
    // Preserve the spelling, tuning, approvals and comments of an existing file.
    let name = if pool.contains_key("untagged") {
        "untagged"
    } else {
        "scheduling"
    };
    if !pool.contains_key(name) && scope.is_none() {
        bail!("尚未配置调度，请先运行 crosslane pool scheduling observe");
    }
    // The default target and adaptive minimum are two. Honor an existing
    // one-slot pool on first setup without changing an operator's policy.
    let single_slot = !pool.contains_key(name)
        && pool
            .get("max_concurrent_per_account")
            .and_then(toml::Value::as_integer)
            == Some(1);
    let policy = super::super::ensure_table(pool, name)?;
    if single_slot {
        policy.insert("target_concurrency".into(), 1.into());
    }
    if mode == "hold"
        && !matches!(
            policy.get("mode").and_then(toml::Value::as_str),
            Some("auto" | "enforce" | "hold")
        )
    {
        bail!("仅已启用的调度可以 hold");
    }
    if let Some(scope) = scope {
        let selected = !scope.tag.is_empty();
        let value = scope.scope.as_deref().or(selected.then_some("selected"));
        if let Some(value) = value {
            if value != "selected" {
                if selected {
                    bail!("--tag 只能与 --scope selected 一起使用");
                }
                policy.remove("tags");
            } else if selected {
                policy.insert("tags".into(), super::super::string_array_value(&scope.tag));
            }
            policy.insert("scope".into(), value.into());
        }
    }
    policy.insert("mode".into(), mode.into());
    Ok(())
}

async fn enable(client: &mut AdminClient, scope: &Membership, json: bool) -> Result<()> {
    use super::super::{
        mutate_config_guarded, mutate_config_with, ConfigRevision, RolledBackReload,
    };
    use crosslane_core::config::{Config, ShortagePolicy};
    use std::time::{Duration, Instant};

    let mut initial = None;
    let result = mutate_config_with(client, false, |root, raw| {
        set_enable_mode(root, "enforce", scope)?;
        let candidate: Config = root.clone().try_into()?;
        if candidate.uses_capacity_defaults()
            && candidate
                .pool
                .untagged
                .as_ref()
                .is_some_and(|p| p.rotation.shortage_policy == ShortagePolicy::Adaptive)
        {
            initial = Some(raw.to_owned());
        }
        Ok(())
    })
    .await;
    let (Err(error), Some(original)) = (&result, initial) else {
        return result;
    };
    if !error
        .downcast_ref::<RolledBackReload>()
        .is_some_and(|e| e.0.contains("activation_not_ready"))
    {
        return result;
    }

    // A legacy instance has no managed catalog yet. Let the existing paced
    // scanner gather evidence. Never hold the config lock while waiting.
    let mut revision = ConfigRevision::default();
    mutate_config_guarded(client, false, Some(&mut revision), |root, raw| {
        if raw != original {
            bail!("配置已被其他进程修改，停止开启调度");
        }
        // Activation checks read the observing document. Keep the exact
        // upgraded preset from the failed attempt dormant while warming up.
        set_enable_mode(root, "observe", scope)
    })
    .await?;
    if !json {
        eprintln!("正在观察 Kiro 账号并确认模型目录，就绪后将自动开启动态调度…");
    }
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let state: Value = client
            .call(method::POOL, json!({"check_activation":true}))
            .await?;
        if state["observing"] != true {
            bail!("调度模式已改变，停止开启调度");
        }
        if state["activation_ready"] == true {
            break;
        }
        if Instant::now() >= deadline {
            bail!("模型目录或可用容量仍未满足开启条件，保留观察模式。请用 crosslane pool scheduling status 查看账号状态");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    mutate_config_guarded(client, false, Some(&mut revision), |root, _| {
        set_enable_mode(root, "enforce", scope)
    })
    .await
}

pub(crate) async fn run(
    client: &mut AdminClient,
    command: PoolCommand,
    model: &str,
    service: Option<&str>,
    key: Option<&str>,
    json: bool,
) -> Result<()> {
    let scoped = service.is_some() || key.is_some();
    let filter = match command {
        PoolCommand::List(filter) => Some(filter),
        PoolCommand::Scheduling {
            command: Some(Action::Status),
        } => None,
        PoolCommand::Scheduling { command: None } => {
            unreachable!("empty scheduling group returned before runtime setup")
        }
        PoolCommand::Scheduling {
            command: Some(command),
        } => {
            if scoped || !model.is_empty() {
                bail!("调度模式为实例级，修改时不可指定 --service、--api-key 或 --model");
            }
            let (mode, scope) = match &command {
                Action::Enable(s) => ("enforce", Some(s)),
                Action::Observe(s) => ("observe", Some(s)),
                Action::Disable => ("observe", None),
                Action::Hold => ("hold", None),
                Action::Status => unreachable!(),
            };
            if let Action::Enable(scope) = &command {
                enable(client, scope, json).await?;
            } else {
                super::super::mutate_config(client, |root| set_mode(root, mode, scope)).await?;
            }
            if json {
                print_json(&json!({"applied":true,"mode":mode}))?;
            } else {
                println!("已更新 Kiro 调度配置为 {mode}，使用 crosslane pool scheduling status 查看生效状态");
            }
            return Ok(());
        }
    };
    let model = if model.is_empty() {
        "claude-opus-5"
    } else {
        model
    };
    let mut response: Value = client
        .call(
            method::POOL,
            json!({
                "model":model, "service_id":service, "api_key_id":key,
                "explain":scoped && filter.is_none(), "include_account_names":!json && filter.is_some(),
            }),
        )
        .await?;
    super::check_key_scope(&mut response, service, key)?;
    let mut view = response["schedule"].take();
    if response["scheduling_schema"].as_u64().unwrap_or_default() == 0 {
        bail!("当前 daemon 不支持调度状态查询，请升级 crosslaned");
    }
    if view.is_null() {
        let mut disabled = json!({"mode":"disabled","total":0,"accounts":[]});
        if scoped && filter.is_none() && response["route_diagnostics"] == true {
            disabled["diagnostics"] = response["diagnostics"].take();
        }
        if json {
            print_json(&disabled)?;
        } else {
            println!("未配置 Kiro 调度。用 crosslane account list --provider kiro 查看全部账号，或用 crosslane pool scheduling observe 开始观察。");
            print!(
                "{}",
                super::render_routing(&disabled["diagnostics"]["routing"])
            );
        }
        return Ok(());
    }
    if scoped && filter.is_none() && response["route_diagnostics"] == true {
        view["diagnostics"] = response["diagnostics"].take();
    }
    if scoped && view["scoped"] != true {
        bail!("当前 daemon 未返回限定范围的调度状态");
    }
    if let Some(filter) = filter {
        let mut accounts = view["accounts"].take();
        let rows = accounts.as_array_mut().context("调度账号列表无效")?;
        let total = rows.len();
        rows.retain(|row| filter.includes(row));
        let result = json!({"mode":view["mode"],"scope":view["scope"],"scoped":scoped,
            "total":rows.len(),"accounts":rows});
        if json {
            print_json(&result)?;
        } else {
            println!(
                "Kiro 调度{}  {}  模型 {}  匹配 {}/{} 个账号",
                super::mode_name(&view),
                if scoped {
                    super::request_scope(&response)
                } else {
                    super::scope_name(&view)
                },
                super::preview_model_label(model, &response["preview"]),
                rows.len(),
                total,
            );
            print!(
                "{}",
                super::preview_scope_hint(&response["diagnostics"]["routing"])
            );
            if rows.is_empty() {
                println!("没有匹配的调度成员。可放宽筛选条件，或用 crosslane account list --provider kiro 核对账号和标签。");
            } else {
                print!("{}", render_accounts(&result));
            }
        }
    } else if json {
        print_json(&view)?;
    } else {
        print!("{}", render_summary(&view));
        if scoped {
            println!(
                "用 crosslane pool list 加上相同的 --service 或 --api-key 查看账号名称和轮换阶段。"
            );
        } else {
            println!(
                "用 crosslane pool list 查看账号名称和轮换阶段，追加 --abnormal 只看异常账号。"
            );
        }
    }
    Ok(())
}
