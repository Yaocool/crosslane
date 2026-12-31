//! Exercise the installed CLI against a local socket, without touching live config.
#![cfg(unix)]

use std::{fs, process::Output, time::Duration};

use crosslane_ipc::protocol::{decode_line, encode_line, method, Request, Response, RpcError};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;

const PRIVATE: &str = "test-only-config-value";

async fn invoke(args: &[&str], dry_run: bool, response: Response) -> Output {
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join("admin.sock");
    let file = home.path().join("config.toml");
    let original = format!("# {PRIVATE}\n");
    fs::write(&file, &original).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_crosslane"));
    command
        .current_dir(home.path())
        .env("CROSSLANE_HOME", home.path())
        .env("CROSSLANE_PROVIDER", "copilot")
        .env_remove("CROSSLANE_WRAPPER_LOCAL_ONLY")
        .kill_on_drop(true)
        .arg("--socket")
        .arg(&socket)
        .args(args);
    let output = tokio::time::timeout(Duration::from_secs(5), async {
        let child = command.output();
        tokio::pin!(child);
        let mut received = false;
        loop {
            tokio::select! {
                output = &mut child => {
                    let output = output.unwrap();
                    assert!(received, "CLI skipped config.migrate: {output:?}");
                    break output;
                }
                connection = listener.accept() => {
                    assert!(!received, "expected only the migration RPC");
                    let (stream, _) = connection.unwrap();
                    let (read, mut write) = stream.into_split();
                    let line = BufReader::new(read).lines().next_line().await.unwrap().unwrap();
                    let request: Request = decode_line(&line).unwrap();
                    assert_eq!(request.id, 1);
                    assert_eq!(request.method, method::CONFIG_MIGRATE);
                    assert_eq!(request.params, json!({"dry_run":dry_run}));
                    received = true;
                    write.write_all(encode_line(&response).unwrap().as_bytes()).await.unwrap();
                }
            }
        }
    })
    .await
    .expect("config migrate timed out");
    assert_eq!(fs::read_to_string(file).unwrap(), original);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(PRIVATE));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(PRIVATE));
    output
}

fn summary(dry_run: bool, changed: bool) -> Value {
    json!({
        "config_file":"/daemon/config.toml",
        "dry_run":dry_run,
        "changed":changed,
        "backup_file":null,
        "added":[],
        "scheduling_reference_added":false,
        "needs_restart":[]
    })
}

#[tokio::test]
async fn migrate_json_exposes_only_the_typed_summary_and_sends_an_explicit_mode() {
    for dry_run in [true, false] {
        let mut args = vec!["--json", "config", "migrate"];
        let mut expected = summary(dry_run, true);
        if dry_run {
            args.push("--dry-run");
            expected["capacity_reference_added"] = json!(true);
        } else {
            expected["backup_file"] = json!("/daemon/config.toml.bak");
        }
        expected["added"] = json!([
            "sso.login_timeout_secs",
            "pool.scheduling.rotation.active_minutes"
        ]);
        expected["needs_restart"] = json!(["admin.socket"]);
        let mut reply = expected.clone();
        reply["raw"] = json!(PRIVATE);
        reply["effective_json"] = json!({"secret":PRIVATE});
        let output = invoke(&args, dry_run, Response::ok(1, reply)).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn migrate_distinguishes_comment_only_preview_applied_fields_and_no_change() {
    let mut preview = summary(true, true);
    preview["scheduling_reference_added"] = json!(true);
    let output = invoke(
        &["config", "migrate", "--dry-run"],
        true,
        Response::ok(1, preview),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    for hint in [
        "迁移预览",
        "未写入",
        "将更新账号调度示例，仅为注释，不启用调度",
    ] {
        assert!(text.contains(hint), "{text}");
    }
    assert!(!text.contains("个字段"));
    assert!(!text.contains("已迁移"));
    assert!(!text.contains("备份"));

    let mut applied = summary(false, true);
    applied["capacity_reference_added"] = json!(true);
    applied["added"] = json!([
        "sso.login_timeout_secs",
        "pool.scheduling.rotation.shortage_policy",
        "pool.capacity_failover.source_models"
    ]);
    applied["backup_file"] = json!("/daemon/config.toml.bak");
    applied["needs_restart"] = json!(["admin.socket"]);
    applied["raw"] = json!(PRIVATE);
    let output = invoke(&["config", "migrate"], false, Response::ok(1, applied)).await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    for hint in [
        "配置已迁移",
        "已追加容量分流默认配置，仅在动态调度执行时生效",
        "已补齐 3 个字段",
        "sso.login_timeout_secs",
        "pool.scheduling.rotation.shortage_policy",
        "pool.capacity_failover.source_models",
        "/daemon/config.toml.bak",
        "admin.socket 需重启",
    ] {
        assert!(text.contains(hint), "{text}");
    }
    assert!(!text.contains("账号调度示例"));
    assert!(!text.contains("升级 crosslaned"));

    let output = invoke(
        &["config", "migrate"],
        false,
        Response::ok(1, summary(false, false)),
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("无需迁移"));
    assert!(!text.contains("容量分流"));
    assert!(!text.contains("备份"));
    assert!(!text.contains("重载"));
}

#[tokio::test]
async fn legacy_capacity_comments_are_not_reported_as_active_settings() {
    for dry_run in [true, false] {
        let mut args = vec!["config", "migrate"];
        let mut reply = summary(dry_run, true);
        reply["capacity_reference_added"] = json!(true);
        if dry_run {
            args.push("--dry-run");
        } else {
            reply["backup_file"] = json!("/daemon/config.toml.bak");
            reply["added"] = json!(["pool.scheduling.claude.failover.0.partial.max_share"]);
        }
        let output = invoke(&args, dry_run, Response::ok(1, reply)).await;
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let append = if dry_run { "将追加" } else { "已追加" };
        assert!(
            text.contains(&format!("{append}容量分流模板，仅为注释")),
            "{text}"
        );
        assert!(text.contains("升级 crosslaned"), "{text}");
        assert!(!text.contains("容量分流默认配置"), "{text}");
    }
}

#[tokio::test]
async fn old_daemon_gets_an_upgrade_hint_without_falling_back_to_local_writes() {
    let output = invoke(
        &["--json", "config", "migrate"],
        false,
        Response::err(1, RpcError::unknown_method(method::CONFIG_MIGRATE)),
    )
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("请先升级 crosslaned"));

    let output = invoke(
        &["config", "migrate"],
        false,
        Response::err(
            1,
            RpcError {
                code: 404,
                message: "配置文件不存在".into(),
            },
        ),
    )
    .await;
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("配置文件不存在"));
    assert!(!error.contains("升级"));
}

#[tokio::test]
async fn migrate_rejects_unexpected_mode_and_never_echoes_malformed_payloads() {
    let mut malformed = summary(true, true);
    malformed["added"] = json!(PRIVATE);
    for response in [malformed, summary(false, true)] {
        let output = invoke(
            &["config", "migrate", "--dry-run", "--json"],
            true,
            Response::ok(1, response),
        )
        .await;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}
