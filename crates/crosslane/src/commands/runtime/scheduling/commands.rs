use super::{render_accounts, render_summary};
use crate::client::AdminClient;
use crate::output::print_json;
use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use crosslane_ipc::protocol::method;
use serde_json::{json, Value};

#[derive(Debug, Subcommand)]
pub(crate) enum PoolCommand {
    /// 查看 Kiro 调度成员。可按能力、轮休阶段和服务筛选。
    #[command(
        after_help = "示例：\n  crosslane pool list --group claude\n  crosslane pool list --phase resting --service prod\n  crosslane pool list --abnormal"
    )]
    List(Filter),
    /// 管理 Kiro 调度策略。修改会校验配置并热加载。
    #[command(
        after_help = "示例：\n  crosslane pool scheduling status\n  crosslane pool scheduling observe --scope all\n  crosslane pool scheduling enable"
    )]
    Scheduling {
        #[command(subcommand)]
        command: Action,
    },
}

#[derive(Debug, Args)]
pub(crate) struct Filter {
    /// unknown 包含待复核成员，pending 只显示待复核成员。
    #[arg(long, value_enum)]
    group: Option<Group>,
    /// 按当班、备用、排空、轮休或已退出轮换筛选。
    #[arg(long, alias = "state", value_enum)]
    phase: Option<Phase>,
    /// 只列出健康异常、目录未确认或持续高负载的账号。
    #[arg(long)]
    abnormal: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Group {
    Claude,
    #[value(alias = "non_claude")]
    NonClaude,
    Unknown,
    Pending,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Phase {
    #[value(alias = "on_duty")]
    OnDuty,
    Standby,
    Draining,
    Resting,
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
    /// 查看当前模式、能力分组、在途、排队和换班状态。
    #[command(after_help = "示例：\n  crosslane pool scheduling status")]
    Status,
    /// 只观察调度结果，不对新请求执行轮换或分流。
    #[command(after_help = "示例：\n  crosslane pool scheduling observe --scope all")]
    Observe(Membership),
    /// 启用执行模式。首次启用前建议先 observe 核对排班覆盖。
    #[command(
        after_help = "示例：\n  crosslane pool scheduling enable\n  crosslane pool scheduling enable --scope selected --tag prod"
    )]
    Enable(Membership),
    /// 暂停自动调整，保留硬上限和轮休。
    #[command(after_help = "示例：\n  crosslane pool scheduling hold")]
    Hold,
    /// 退出执行模式，保留配置与已有轮休，回到观察模式。
    #[command(after_help = "示例：\n  crosslane pool scheduling disable")]
    Disable,
}

#[derive(Debug, Args)]
pub(crate) struct Membership {
    /// 不指定时保留原范围。首次配置默认只调度无标签账号。
    #[arg(long, value_parser = ["untagged", "all", "selected"])]
    scope: Option<String>,
    /// 选中任一标签即可，可重复或用逗号分隔。隐含 --scope selected。
    #[arg(long, alias = "tags", value_delimiter = ',')]
    tag: Vec<String>,
}

fn set_mode(
    root: &mut toml::Table,
    raw: &str,
    mode: &str,
    scope: Option<&Membership>,
) -> Result<()> {
    let pool = super::super::ensure_table(root, "pool")?;
    // Preserve the spelling, tuning, approvals and comments of an existing file.
    let name = if pool.contains_key("untagged") {
        "untagged"
    } else if pool.contains_key("scheduling") {
        "scheduling"
    } else {
        crosslane_store::config_migration::capacity_reference_name(raw).unwrap_or("scheduling")
    };
    if !pool.contains_key(name) && scope.is_none() {
        bail!("尚未配置调度，请先运行 crosslane pool scheduling observe");
    }
    let policy = super::super::ensure_table(pool, name)?;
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
            command: Action::Status,
        } => None,
        PoolCommand::Scheduling { command } => {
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
            super::super::mutate_config_with(client, false, |root, raw| {
                set_mode(root, raw, mode, scope)
            })
            .await?;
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
            json!({"model":model,"service_id":service,"api_key_id":key}),
        )
        .await?;
    let mut view = response["schedule"].take();
    if response["scheduling_schema"].as_u64().unwrap_or_default() == 0 {
        bail!("当前 daemon 不支持调度状态查询，请升级 crosslaned");
    }
    if view.is_null() {
        if json {
            print_json(&json!({"mode":"disabled","total":0,"accounts":[]}))?;
        } else {
            println!("未配置 Kiro 调度。可运行 crosslane pool scheduling observe 开始观察");
        }
        return Ok(());
    }
    if scoped && view["scoped"] != true {
        bail!("当前 daemon 未返回限定范围的调度状态");
    }
    if let Some(filter) = filter {
        let mut accounts = view["accounts"].take();
        let rows = accounts.as_array_mut().context("调度账号列表无效")?;
        rows.retain(|row| filter.includes(row));
        let result = json!({"mode":view["mode"],"scope":view["scope"],"scoped":scoped,
            "total":rows.len(),"accounts":rows});
        if json {
            print_json(&result)?;
        } else {
            println!(
                "Kiro 调度账号共 {} 个{}",
                rows.len(),
                render_accounts(&result)
            );
        }
    } else if json {
        print_json(&view)?;
    } else {
        print!("{}", render_summary(&view));
    }
    Ok(())
}
