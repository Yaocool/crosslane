use anyhow::{bail, Context, Result};
use clap::Subcommand;
use crosslane_core::config::AutoModeConfig;
use crosslane_ipc::protocol::method;
use serde_json::{json, Value};

use super::{effective_config, mutate_config, print_json, AdminClient};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 管理 Kiro Messages 的服务端工具审核，不修改 model-map。
    #[command(
        after_help = "示例：\n  crosslane claude-code auto-mode show\n  crosslane claude-code auto-mode set --classifier-model gpt-5.6-terra --timeout-secs 10 --max-concurrency 10\n  crosslane claude-code auto-mode disable\n  crosslane claude-code auto-mode enable"
    )]
    AutoMode {
        #[command(subcommand)]
        action: Option<Action>,
    },
}

#[derive(Debug, Subcommand)]
pub enum Action {
    /// 查看生效的审核开关、模型、超时时间和并发上限。
    #[command(
        visible_alias = "status",
        after_help = "示例：\n  crosslane claude-code auto-mode show"
    )]
    Show,
    /// 按当前配置启用 Kiro 工具审核。可用 auto-mode show 核对生效参数。
    #[command(after_help = "示例：\n  crosslane claude-code auto-mode enable")]
    Enable,
    /// 停止返回工具审核结果，保留审核参数和客户端权限设置。
    #[command(after_help = "示例：\n  crosslane claude-code auto-mode disable")]
    Disable,
    /// 更新指定字段并热重载。审核失败时始终不自动放行。
    #[command(
        arg_required_else_help = true,
        group(clap::ArgGroup::new("settings").required(true).multiple(true)
            .args(["classifier_model", "timeout_secs", "max_concurrency", "enabled"])),
        after_help = "至少指定一项。未指定的字段保持原值。保存后会输出生效配置。\n\n示例：\n  crosslane claude-code auto-mode set --timeout-secs 15\n  crosslane claude-code auto-mode set --classifier-model gpt-5.6-terra --timeout-secs 10 --max-concurrency 10"
    )]
    Set {
        /// Kiro 审核模型，默认 gpt-5.6-terra。填写具体 ID，不含提供源前缀或通配符。
        #[arg(long, alias = "model")]
        classifier_model: Option<String>,
        /// 每轮审核的总时限，1 到 120 秒，默认 10 秒。
        #[arg(long)]
        timeout_secs: Option<u64>,
        /// 全局并发审核上限，1 到 1024，默认 10。
        #[arg(long)]
        max_concurrency: Option<usize>,
        /// 是否启用服务端审核。
        #[arg(long)]
        enabled: Option<bool>,
    },
}

pub(super) async fn ensure_supported(client: &mut AdminClient) -> Result<()> {
    let capabilities: Value = client.call(method::V2_CAPABILITIES, json!({})).await?;
    if capabilities["claude_code_auto_mode"] != true {
        bail!("当前 crosslaned 未编译 Claude Code 自动审核功能，请升级或启用 claude-code-auto-mode feature");
    }
    Ok(())
}

pub async fn run(client: &mut AdminClient, command: Command, json: bool) -> Result<()> {
    let Command::AutoMode {
        action: Some(action),
    } = command
    else {
        unreachable!("empty auto-mode group returned before runtime setup")
    };
    ensure_supported(client).await?;
    if !matches!(action, Action::Show) {
        mutate_config(client, |root| {
            let table = root
                .entry("claude_code")
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .context("claude_code 必须是 TOML 表")?;
            let mut settings: AutoModeConfig = table
                .get("auto_mode")
                .cloned()
                .map(toml::Value::try_into)
                .transpose()?
                .unwrap_or_default();
            match action {
                Action::Enable => settings.enabled = true,
                Action::Disable => settings.enabled = false,
                Action::Set {
                    classifier_model,
                    timeout_secs,
                    max_concurrency,
                    enabled,
                } => {
                    if let Some(value) = classifier_model {
                        settings.classifier_model = value;
                    }
                    if let Some(value) = timeout_secs {
                        settings.timeout_secs = value;
                    }
                    if let Some(value) = max_concurrency {
                        settings.max_concurrency = value;
                    }
                    if let Some(value) = enabled {
                        settings.enabled = value;
                    }
                }
                Action::Show => unreachable!(),
            }
            table.insert("auto_mode".into(), toml::Value::try_from(settings)?);
            Ok(())
        })
        .await?;
    }
    let cfg = effective_config(client).await?.claude_code.auto_mode;
    if json {
        print_json(&cfg)?;
    } else {
        println!(
            "Claude Code Auto Mode  {}",
            if cfg.enabled {
                "已开启"
            } else {
                "已关闭"
            }
        );
        println!("审核模型  {}/{}", cfg.provider, cfg.classifier_model);
        println!("超时      {} 秒", cfg.timeout_secs);
        println!("最大并发  {}", cfg.max_concurrency);
        println!("审核失败  不自动放行");
    }
    Ok(())
}
