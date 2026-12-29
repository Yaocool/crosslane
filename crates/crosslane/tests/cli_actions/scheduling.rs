use super::*;
use crosslane_core::config::{AccountGroup, Config};

const POLICY: &str = include_str!("../fixtures/scheduling.toml");

fn config_path(file: &Path) -> Value {
    json!({"config_file": file, "accounts_file":"","daily_file":"","stats_file":"","admin_socket":""})
}

fn policy() -> Value {
    let c: Config = toml::from_str(POLICY).unwrap();
    json!({"path":"", "raw":"", "effective_json":c})
}

#[tokio::test]
async fn a_listed_auto_is_not_a_mapping_to_the_kiro_default() {
    let mut config = Config::default();
    config.features.default_model_id = "gpt-5.6-sol".into();
    config.provider = config.effective_providers();
    config.provider[0].routing.default_model_id = "gpt-5.6-sol".into();
    let show = json!({"path":"","raw":"","effective_json":config});
    for provider in ["kiro", "all"] {
        let catalog = if provider == "kiro" {
            json!([{"modelId":"auto","modelName":"Auto"}])
        } else {
            json!({"schema_version":2,"scope":{"provider":"all"},"complete":true,
               "models":[{"provider_id":"kiro","id":"auto","display_name":"Auto"}]})
        };
        let (output, _) = run(
            &["models", "list", "--provider", provider, "--mapped"],
            vec![catalog, show.clone()],
        )
        .await;
        assert_success(&output);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        if provider == "kiro" {
            assert_eq!(result[0]["mapped"], "auto");
        } else {
            assert_eq!(result["models"][0]["mapped_model"], "auto");
        }
    }
}

fn reload_results(file: &Path) -> Vec<Value> {
    vec![
        config_path(file),
        json!({"scheduling_schema":1}),
        json!({"applied":true,"needs_restart":[]}),
    ]
}

fn methods(requests: &[Request]) -> Vec<&str> {
    requests
        .iter()
        .map(|request| request.method.as_str())
        .collect()
}

#[tokio::test]
async fn scheduling_actions_preserve_the_existing_dialect_and_check_the_daemon_before_writing() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    fs::write(&file, "# keep\n[pool]\nmax_queue_size = 13\n").unwrap();
    let original = fs::read(&file).unwrap();
    let args = ["pool", "scheduling", "observe", "--tag", "prod,team-a"];
    let (output, _) = run(
        &args,
        vec![config_path(&file), json!({"scheduling_schema":1})],
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(fs::read(&file).unwrap(), original);
    for (args, expected) in [
        (args.to_vec(), "observe"),
        (vec!["pool", "scheduling", "enable"], "enforce"),
        (vec!["pool", "scheduling", "hold"], "hold"),
        (vec!["pool", "scheduling", "disable"], "observe"),
    ] {
        let mut replies = reload_results(&file);
        replies[1] = json!({"scheduling_schema":2});
        let (output, requests) = run(&args, replies).await;
        assert_success(&output);
        assert_eq!(
            methods(&requests),
            [method::CONFIG_PATH, method::POOL, method::CONFIG_RELOAD]
        );
        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.contains("# keep") && raw.contains("[pool.scheduling]"));
        let cfg: Config = toml::from_str(&raw).unwrap();
        assert_eq!(cfg.pool.max_queue_size, 13);
        let policy = cfg.pool.untagged.as_ref().unwrap();
        assert_eq!(policy.tags, ["prod", "team-a"]);
        assert_eq!(json!(policy.mode), expected);
    }
    fs::write(&file, POLICY).unwrap();
    let (output, _) = run(&["pool", "scheduling", "enable"], reload_results(&file)).await;
    assert_success(&output);
    let raw = fs::read_to_string(&file).unwrap();
    assert!(raw.contains("[pool.untagged]") && !raw.contains("[pool.scheduling]"));
    let cfg: Config = toml::from_str(&raw).unwrap();
    assert_eq!(cfg.pool.untagged.unwrap().claude.failover.len(), 2);
}

#[tokio::test]
async fn first_observe_uses_the_capacity_template_spelling_without_activating_it() {
    use crosslane_core::config::{CAPACITY_FAILOVER_TEMPLATE, DEFAULT_CONFIG_TOML};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    for (raw, name) in [
        (DEFAULT_CONFIG_TOML.to_owned(), "untagged"),
        (
            CAPACITY_FAILOVER_TEMPLATE.replace("pool.untagged.", "pool.scheduling."),
            "scheduling",
        ),
        (
            format!("[pool.scheduling]\nmode = 'hold'\n{CAPACITY_FAILOVER_TEMPLATE}"),
            "scheduling",
        ),
    ] {
        fs::write(&file, raw).unwrap();
        let mut replies = reload_results(&file);
        replies[1] = json!({"scheduling_schema":2});
        let (output, _) = run(&["pool", "scheduling", "observe"], replies).await;
        assert_success(&output);
        let saved = fs::read_to_string(&file).unwrap();
        let doc: toml::Value = toml::from_str(&saved).unwrap();
        assert_eq!(doc["pool"][name]["mode"].as_str(), Some("observe"));
        let config: Config = toml::from_str(&saved).unwrap();
        assert!(config.pool.untagged.unwrap().claude.failover.is_empty());
        assert!(config.model_mapping.is_empty());
    }
}

#[tokio::test]
async fn scheduling_list_filters_scoped_rows_and_rejects_an_unscoped_response() {
    let mut response = json!({"scheduling_schema":2, "schedule":{
        "mode":"enforce", "scoped":true,"accounts":[
            {"account_id":"c","group":"claude","phase":"on_duty","health":"available"},
            {"account_id":"g","group":"non_claude","phase":"standby","health":"available"},
            {"account_id":"p","group":null,"catalog":"pending","health":"available"}
        ]
    }});
    for (flag, value, id) in [
        ("--group", "non-claude", "g"),
        ("--group", "unknown", "p"),
        ("--group", "pending", "p"),
        ("--phase", "on-duty", "c"),
    ] {
        let (output, requests) = run(
            &[
                "pool",
                "list",
                "--service",
                "prod",
                flag,
                value,
                "-p",
                "kiro",
            ],
            vec![response.clone()],
        )
        .await;
        assert_success(&output);
        assert_eq!(requests[0].params["service_id"], "prod");
        let list: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(list["total"], 1);
        assert_eq!(list["accounts"][0]["account_id"], id);
    }
    response["schedule"]["scoped"] = json!(false);
    let (output, _) = run(&["pool", "list", "--service", "prod"], vec![response]).await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn model_map_round_trips_group_only_after_capability_check() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    fs::write(&file, POLICY).unwrap();
    for (args, expected) in [
        (
            vec![
                "model-map",
                "add",
                "--name",
                "alt",
                "--kind",
                "alias",
                "--source",
                "alt-source",
                "--target",
                "glm-5",
                "--target-account-group",
                "non_claude",
            ],
            Some(AccountGroup::NonClaude),
        ),
        (
            vec![
                "model-map",
                "edit",
                "alt",
                "--target-account-group",
                "claude",
            ],
            Some(AccountGroup::Claude),
        ),
        (
            vec!["model-map", "edit", "alt", "--priority", "10"],
            Some(AccountGroup::Claude),
        ),
        (
            vec!["model-map", "edit", "alt", "--clear-target-account-group"],
            None,
        ),
    ] {
        let (output, requests) = run(&args, reload_results(&file)).await;
        assert_success(&output);
        assert_eq!(
            methods(&requests),
            [method::CONFIG_PATH, method::POOL, method::CONFIG_RELOAD]
        );
        let raw = fs::read_to_string(&file).unwrap();
        let config: Config = toml::from_str(&raw).unwrap();
        config.validate().unwrap();
        assert_eq!(config.model_mapping[1].target_account_group, expected);
        assert_eq!(
            config.model_mapping[0].target_account_group,
            Some(AccountGroup::NonClaude)
        );
        let p = config.pool.untagged.unwrap();
        assert_eq!(p.claude.failover.len(), 2);
        assert_eq!(p.claude.failover[0].partial.max_share, 0.25);
        assert!(p.claude.failover[1].approved_quality().is_some());
        assert!(raw.contains("# Preserve this deployment setting."));
    }
    let (output, requests) = run(
        &[
            "model-map",
            "edit",
            "alt",
            "--target-account-group",
            "claude",
            "--clear-target-account-group",
        ],
        vec![],
    )
    .await;
    assert!(!output.status.success());
    assert!(requests.is_empty());
}

#[tokio::test]
async fn unsupported_daemon_cannot_publish_group_alias_even_with_force() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    fs::write(&file, POLICY).unwrap();
    for args in [
        vec!["model-map", "edit", "to-sol", "--priority", "2"],
        vec!["config", "reload", "--force"],
    ] {
        let (output, requests) = run(&args, vec![config_path(&file), json!({"accounts":[]})]).await;
        assert!(!output.status.success());
        assert!(stderr(&output).contains("升级"), "{}", stderr(&output));
        assert_eq!(methods(&requests), [method::CONFIG_PATH, method::POOL]);
        assert_eq!(fs::read_to_string(&file).unwrap(), POLICY);
    }
}

#[tokio::test]
async fn full_and_module_edit_validate_in_private_copy_before_publishing() {
    for (args, supported) in [
        (vec!["config", "edit"], false),
        (vec!["config", "edit", "pool"], true),
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("config.toml");
        fs::write(&file, POLICY).unwrap();
        let script = workspace.path().join("edit.sh");
        fs::write(
            &script,
            r#"
set -eu
test "$1" != "$PWD/config.toml"
sed -i.bak 's/max_share = 0.25/max_share = 0.55/' "$1"
grep -q 'max_share = 0.25' "$PWD/config.toml"
"#,
        )
        .unwrap();
        let results = if supported {
            reload_results(&file)
        } else {
            vec![config_path(&file), json!({})]
        };
        let editor = format!("/bin/sh '{}'", script.display());
        let (output, requests) =
            run_configured_cli(workspace.path(), &args, results, true, None, Some(&editor)).await;
        let raw = fs::read_to_string(&file).unwrap();
        if supported {
            assert_success(&output);
            assert_eq!(
                methods(&requests),
                [method::CONFIG_PATH, method::POOL, method::CONFIG_RELOAD]
            );
            let config: Config = toml::from_str(&raw).unwrap();
            config.validate().unwrap();
            let rules = config.pool.untagged.unwrap().claude.failover;
            assert_eq!(rules[0].partial.max_share, 0.55);
            assert_eq!(rules[1].partial.max_share, 0.75);
            assert!(rules[1].approved_quality().is_some());
        } else {
            assert!(!output.status.success());
            assert!(stderr(&output).contains("升级"));
            assert_eq!(methods(&requests), [method::CONFIG_PATH, method::POOL]);
            assert_eq!(raw, POLICY);
        }
    }
}

#[tokio::test]
async fn scoped_mapping_test_is_a_read_only_candidate_preview() {
    let (output, _) = run_human(&["model-map", "list"], vec![policy()]).await;
    assert_success(&output);
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("group=non_claude"));
    let (output, _) = run(&["model-map", "list"], vec![policy()]).await;
    assert_success(&output);
    let rules: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rules[0]["target_account_group"], "non_claude");

    for (source, mapping, failover, group, target) in [
        (
            "kiro/fast",
            Some("to-sol"),
            None,
            Some("non_claude"),
            "gpt-5.6-sol",
        ),
        (
            "anthropic.claude-opus-5",
            None,
            Some("transfer-opus"),
            None,
            "claude-opus-5",
        ),
    ] {
        let args = [
            "model-map",
            "test",
            source,
            "--service",
            "svc",
            "--api-key",
            "ak",
        ];
        let response = json!({
            "scheduling_schema":1,"ready_accounts":1, "preview":{
                "model":target, "absent":false, "capacity":4, "active":3, "eligible":2,
                "reason":"available", "visible":true, "transferred":false
            },
            "accounts":[
                {"eligible":false,"reason":"resting"},
                {"eligible":false,"reason":"resting"},
                {"eligible":true,"ready":false,"reason":"at_capacity"},
                {"eligible":true,"reason":"available"}
            ]
        });
        let (output, requests) = run(&args, vec![policy(), response.clone()]).await;
        assert_success(&output);
        assert_eq!(methods(&requests), [method::CONFIG_SHOW, method::POOL]);
        let params = &requests[1].params;
        assert_eq!(params["model"], target);
        assert_eq!(
            params["input_model"],
            source.strip_prefix("kiro/").unwrap_or(source)
        );
        assert_eq!(params["service_id"], "svc");
        assert_eq!(params["api_key_id"], "ak");
        assert_eq!(params["target_account_group"], json!(group));
        assert_eq!(params["mapping"], json!(mapping));
        assert_eq!(params["failover"], json!(failover));
        let preview: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(preview["input"], source);
        assert_eq!(preview["matched_rule"], json!(mapping));
        assert_eq!(preview["result"], target);
        assert_eq!(preview["preview"]["eligible"], 2);
        assert_eq!(preview["preview"]["ready_accounts"], 1);
        assert_eq!(preview["preview"]["at_capacity_accounts"], 1);
        assert_eq!(
            preview["preview"]["excluded_by_reason"],
            json!({"resting":2})
        );
        assert!(!preview.to_string().contains("sk-test"));
        let (output, _) = run_human(&args, vec![policy(), response]).await;
        assert_success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("候选账号"));
        assert!(text.contains("其中就绪 1  已满 1"));
        assert!(text.contains("resting 2"));
        assert!(text.contains("不发起推理"));
    }
}

#[tokio::test]
async fn config_validate_explains_observation_only_and_emits_no_secrets() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    fs::write(&file, POLICY).unwrap();
    let (output, requests) = run(&["config", "validate", file.to_str().unwrap()], vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["valid"], true);
    assert_eq!(result["schedule"]["mode"], "enforce");
    assert_eq!(result["schedule"]["initial_requested"], 32);
    assert_eq!(result["schedule"]["effective_target"], 2);
    assert_eq!(result["schedule"]["rotation_groups"], 2);
    assert_eq!(result["schedule"]["minimum_inventory"], 72);
    assert_eq!(result["schedule"]["required_slots"], 63);
    assert_eq!(result["schedule"]["initial_slots"], 64);
    assert_eq!(result["schedule"]["initial_burst_ceiling"], 16);
    assert_eq!(result["schedule"]["warnings"], json!([]));
    assert_eq!(
        result["schedule"]["failover"][0]["state"],
        "missing_quality_or_cost_approval"
    );
    assert_eq!(
        result["schedule"]["failover"][1]["state"],
        "requires_runtime_checks"
    );
    assert!(!result.to_string().contains("sk-test"));
}

#[tokio::test]
async fn validate_distinguishes_inactive_or_forbidden_failover_scope_from_runtime_readiness() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let args = ["config", "validate", file.to_str().unwrap()];
    for (service, key, allowed, expected) in [
        (
            true,
            true,
            vec!["kiro/claude-*", "gpt-*"],
            "requires_runtime_checks",
        ),
        (false, true, vec![], "no_authorized_scope"),
        (true, false, vec![], "no_authorized_scope"),
        (true, true, vec!["gpt-*"], "no_authorized_scope"),
        (true, true, vec!["claude-*"], "no_authorized_scope"),
    ] {
        let mut config: Config = toml::from_str(POLICY).unwrap();
        config.proxy_service[0].enabled = service;
        config.api_key[0].enabled = key;
        config.api_key[0].allowed_models = allowed.into_iter().map(String::from).collect();
        fs::write(&file, toml::to_string(&config).unwrap()).unwrap();
        let (output, requests) = run(&args, vec![]).await;
        assert_success(&output);
        assert!(requests.is_empty());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["schedule"]["failover"][1]["state"], expected);
        assert!(!result.to_string().contains("sk-test"));
    }
    let (output, _) = run_human(&args, vec![]).await;
    assert_success(&output);
    let display = String::from_utf8(output.stdout).unwrap();
    assert!(display.contains("当前无可转入范围"));
    assert!(!display.contains("sk-test"));
}

#[tokio::test]
async fn validate_explains_shorter_shifts_and_capacity_clipping_without_daemon_access() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let args = ["config", "validate", file.to_str().unwrap()];
    let raw = r#"[pool]
max_concurrent_per_account = 0
[pool.untagged.rotation]
active_minutes = 30
rest_minutes = 30
batch_interval_minutes = 10
"#;
    fs::write(&file, raw).unwrap();
    let (output, requests) = run(&args, vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let plan = &result["schedule"];
    assert_eq!(plan["rotation_groups"], 3);
    assert_eq!(plan["minimum_inventory"], 107);
    assert_eq!(plan["initial_size"], 32);
    assert_eq!(plan["handoff_interval_minutes"], 10);

    fs::write(
        &file,
        format!("{raw}[pool.untagged.claude.adaptive]\nmode = 'manual'\nmanual_limit = 1\n"),
    )
    .unwrap();
    let (output, requests) = run(&args, vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let plan = &result["schedule"];
    assert_eq!(plan["initial_requested"], 63);
    assert_eq!(plan["initial_size"], 60);
    assert_eq!(plan["minimum_inventory"], 200);
    assert_eq!(plan["initial_slots"], 60);
    assert_eq!(plan["initial_burst_ceiling"], 0);
    assert_eq!(plan["effective_target"], 1);
    assert_eq!(
        plan["warnings"],
        json!([
            "max_size_clipped",
            "insufficient_initial_slots",
            "target_clipped"
        ])
    );
    let (output, requests) = run_human(&args, vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let display = String::from_utf8(output.stdout).unwrap();
    assert!(display.contains("单号并发 手动"));
    assert!(display.contains("原上限 不限"));
    assert!(display.contains("起步常规名额不足"));
    assert!(display.contains("至少需要 200 个"));
}

#[tokio::test]
async fn validate_omits_initial_handoff_seats_from_the_burst_ceiling() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let args = ["config", "validate", file.to_str().unwrap()];
    for (mode, count, interval, near, extra) in [
        ("staggered", 1, 5, 1, 0),
        ("staggered", 4, 5, 2, 2),
        ("batch", 4, 15, 0, 4),
    ] {
        fs::write(
            &file,
            format!(
                r#"
[pool.untagged.rotation]
active_minutes = 15
rest_minutes = 10
handoff = "{mode}"
batch_interval_minutes = 5
near_handoff_minutes = 5
[pool.untagged.claude]
size_mode = "fixed"
fixed_size = {count}
"#
            ),
        )
        .unwrap();
        let (output, requests) = run(&args, vec![]).await;
        assert_success(&output);
        assert!(requests.is_empty());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let plan = &result["schedule"];
        assert_eq!(plan["handoff_interval_minutes"], interval);
        assert_eq!(plan["initial_near_handoff"], near);
        assert_eq!(plan["initial_burst_ceiling"], extra);
    }
}

#[tokio::test]
async fn validate_distinguishes_fixed_ratio_prewarm_and_hold() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let args = ["config", "validate", file.to_str().unwrap()];
    for (raw, size, inventory, required, extra) in [
        (
            "[pool.untagged.claude]\nsize_mode = 'fixed'\nfixed_size = 1\nprewarm_concurrency = 80",
            Some(1),
            Some(2),
            None,
            Some(1),
        ),
        (
            "[pool.untagged.claude]\nsize_mode = 'ratio'\nactive_ratio = 0.8",
            None,
            None,
            None,
            None,
        ),
        (
            "[pool.untagged.claude]\nprewarm_concurrency = 80\nmax_size = 0",
            Some(40),
            Some(89),
            Some(80),
            Some(0),
        ),
        ("[pool.untagged]\nmode = 'hold'", None, None, None, Some(0)),
    ] {
        fs::write(&file, raw).unwrap();
        let (output, requests) = run(&args, vec![]).await;
        assert_success(&output);
        assert!(requests.is_empty());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let plan = &result["schedule"];
        assert_eq!(plan["initial_size"], json!(size));
        assert_eq!(plan["minimum_inventory"], json!(inventory));
        assert_eq!(plan["required_slots"], json!(required));
        assert_eq!(plan["initial_burst_ceiling"], json!(extra));
        if plan["size_mode"] == "ratio" {
            assert_eq!(plan["warnings"], json!(["ratio_exceeds_rotation_share"]));
        }
    }
}

#[tokio::test]
async fn pool_json_preserves_rotations_and_human_output_limits_legacy_scoring() {
    let reply = json!({
        "model":"claude-opus-5","accounts":[],"scheduling_schema":1,
        "schedule":{"mode":"hold","claude_accounts":1,"on_duty":1,
            "refresh_seconds":30,"confirmation_interval_seconds":20,"absence_confirmations":2,"pending_accounts":0,
            "max_requests_per_second":12,"current_requests_per_second_limit":6,
            "ordinary_slots":1,"active":1,"queued":0,"transfers":1,
            "managed_inflight":{"total":3,"claude":1,"non_claude":2,"ungrouped":0,"transferred":1,"reserved":1},
            "rotation":{"paused":true,"groups":3,"inventory":5,"target":1,"requested":4,"available":1,
                "pressure":50,"slow_p95":2,"required":63,"burst":0,"covered":false,"traffic_truncated":true,
                "occupancy_window_seconds":300,"occupancy_samples":32768,"occupancy_mean_ms":18000,
                "occupancy_p95_ms":24500,"occupancy_truncated":true},
            "qps":{"gateway_5s":100.0,"gateway_60s":95.0,"claude_5s":null,"claude_60s":null},
            "failover":{"blocked":"insufficient_samples"},
            "accounts":[{"account_id":"acc_primary","group":"claude","phase":"active"}]}
    });
    let args = [
        "pool",
        "--provider",
        "kiro",
        "--model",
        "claude-opus-5",
        "--explain",
    ];
    let (output, requests) = run(&args, vec![reply.clone()]).await;
    assert_success(&output);
    assert_eq!(methods(&requests), [method::POOL]);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        reply
    );
    let (output, _) = run_human(&args, vec![reply.clone()]).await;
    assert_success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("冻结调整"));
    assert!(text.contains("目录刷新间隔 30 秒  转组需 2 次可信目录，最短间隔 20 秒  待确认 0"));
    assert!(text.contains("目录请求限速 每秒 6 次  配置上限 每秒 12 次"));
    assert!(text.contains("保护组占用 1"));
    assert!(text.contains("托管在途 3  Claude 组 1  非 Claude 组 2（其中转入 1）"));
    assert!(text.contains("待发送预约 1"));
    assert!(text.contains("acc_primary"));
    assert!(text.contains("轮换组数 3"));
    assert!(text.contains("排班覆盖 否"));
    assert!(text.contains("慢窗在途 P95 2"));
    assert!(
        text.contains("近 300 秒）  样本 32768  名额占用平均/P95 18000 / 24500 毫秒（样本截断）")
    );
    assert!(text.contains("网关 100.00/95.00"));
    assert!(text.contains("Claude 去重 QPS 暂不可用"));
    assert!(!text.contains("评分 = 并发"));
    assert!(!text.contains("不足以排出一席"));
    let mut one = reply;
    one["schedule"]
        .as_object_mut()
        .unwrap()
        .remove("refresh_seconds");
    one["schedule"]["pending_accounts"] = json!(1);
    one["schedule"]["rotation"]["inventory"] = json!(1);
    one["schedule"]["rotation"]["reserve"] = json!(0);
    let (out, _) = run_human(&args, vec![one.clone()]).await;
    assert_success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("不足以排出一席"));
    assert!(text.contains("未分组中有 1 个待确认"));
    one["schedule"]["mode"] = json!("enforce");
    one["schedule"]["rotation"]["emergency"] = json!(true);
    one["schedule"]["rotation"]["extended"] = json!(1);
    one["schedule"]["rotation"]["earliest_extension_end_ms"] = json!(1234567000);
    let (out, _) = run_human(&args, vec![one]).await;
    assert_success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("轮休期间没有替补"));
    assert!(text.contains("延期交班 1 人"));
    assert!(!text.contains("不足以排出一席"));
}

#[tokio::test]
async fn scheduling_webhook_event_round_trips_with_model_alerts_without_enabling_rotation() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    fs::write(&file, "").unwrap();
    let (output, requests) = run(
        &[
            "alert",
            "add",
            "--name",
            "ops",
            "--platform",
            "feishu",
            "--webhook-url",
            "https://example.invalid/hook",
            "--event",
            "account-model-unavailable,pool-scheduling",
        ],
        vec![
            config_path(&file),
            json!({"applied": true,"needs_restart":[]}),
        ],
    )
    .await;
    assert_success(&output);
    assert_eq!(
        methods(&requests),
        [method::CONFIG_PATH, method::CONFIG_RELOAD]
    );
    let c: Config = toml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    c.validate().unwrap();
    assert_eq!(
        c.webhook[0].events,
        ["account-model-unavailable", "pool-scheduling"]
    );
    assert!(c.pool.untagged.is_none());
}

#[tokio::test]
async fn weighted_group_filters_before_drawing_without_default_fallback() {
    let mut c: Config = toml::from_str(POLICY).unwrap();
    c.pool.untagged.as_mut().unwrap().claude.failover.clear();
    let rule = &mut c.model_mapping[0];
    rule.kind = "loadbalance".into();
    rule.target_models = vec![
        "kiro/gpt-5.6-sol".into(),
        "glm-5".into(),
        "gpt-5.6-terra".into(),
    ];
    rule.weights = Some(vec![u32::MAX, 1, 0]);
    c.validate().unwrap();
    let show = json!({"path":"","raw":"","effective_json":c});
    let target = |name: &str, reason: &str| {
        json!({"scheduling_schema":1,"preview":{
       "model":name,"eligible":1,"visible":true,"reason":reason,"capacity":1,
    },"accounts":[]})
    };
    let busy = target("gpt-5.6-sol", "at_capacity");
    let available = target("glm-5", "available");
    let args = ["model-map", "test", "fast"];
    let (output, requests) = run(&args, vec![show.clone(), busy.clone(), available.clone()]).await;
    assert_success(&output);
    assert_eq!(
        methods(&requests),
        [method::CONFIG_SHOW, method::POOL, method::POOL]
    );
    assert_eq!(requests[1].params["model"], "gpt-5.6-sol");
    assert_eq!(requests[2].params["model"], "glm-5");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["result"], "glm-5");
    assert_eq!(result["preview"]["targets"][0]["ready"], false);
    assert_eq!(result["preview"]["targets"][1]["ready"], true);
    let (output, _) = run(
        &args,
        vec![
            show.clone(),
            busy.clone(),
            target("glm-5", "model_unavailable"),
        ],
    )
    .await;
    assert_success(&output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["matched_rule"], "to-sol");
    assert!(result["result"].is_null());
    assert_eq!(result["preview"]["reason"], "no_group_target");

    let catalog = json!({"schema_version":2,"scope":{"provider":"kiro"},"complete":true,
       "models":[{"provider_id":"kiro","id":"glm-5","display_name":"GLM"}]});
    let (output, requests) = run(
        &["models", "resolve", "fast", "--provider", "kiro"],
        vec![show, catalog, busy, available],
    )
    .await;
    assert_success(&output);
    assert_eq!(
        methods(&requests),
        [
            method::CONFIG_SHOW,
            method::V2_MODELS,
            method::POOL,
            method::POOL
        ]
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["resolved_model"], "glm-5");
    assert_eq!(result["target_account_group"], "non_claude");
    assert_eq!(result["available"], true);
}

#[tokio::test]
async fn short_shift_examples_report_their_actual_capacity_offline() {
    for (file, active, rest, slots, inventory) in [
        ("kiro-scheduling-small.toml", 30, 10, 10, 12),
        ("kiro-scheduling-short.toml", 60, 30, 64, 72),
        ("kiro-scheduling-peak.toml", 60, 30, 100, 112),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/examples")
            .join(file);
        let (out, requests) = run(&["config", "validate", path.to_str().unwrap()], vec![]).await;
        assert_success(&out);
        assert!(requests.is_empty());
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        let p = &result["schedule"];
        assert_eq!(p["mode"], "observe");
        assert_eq!(p["active_minutes"], active);
        assert_eq!(p["rest_minutes"], rest);
        assert_eq!(p["rotation_groups"], 2);
        assert_eq!(p["initial_slots"], slots);
        assert_eq!(p["minimum_inventory"], inventory);
        assert_eq!(p["warnings"], json!([]));
        assert_eq!(p["failover"], json!([]));
    }
}

#[tokio::test]
async fn operating_guide_example_validates_locally_and_requires_explicit_opt_in() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/kiro-scheduling.toml");
    let (output, requests) = run(&["config", "validate", path.to_str().unwrap()], vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let p = &result["schedule"];
    assert_eq!(p["mode"], "observe");
    assert_eq!(p["initial_requested"], 32);
    assert_eq!(p["effective_hard_limit"], 3);
    assert_eq!(p["failover"][0]["state"], "disabled");
    let mut config: Config = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert!(!config.api_key[0].enabled);
    assert!(!config.proxy_service[0].enabled);
    assert!(!config.webhook[0].enabled);
    let policy = config.pool.untagged.as_mut().unwrap();
    policy.mode = crosslane_core::config::UntaggedMode::Enforce;
    let rule = &mut policy.claude.failover[0];
    assert!(rule.approved_quality().is_none());
    rule.enabled = true;
    rule.when = crosslane_core::config::FailoverWhen::ClaudeGroupEmpty;
    rule.partial.mode = crosslane_core::config::PartialMode::Overflow;
    rule.quality.as_mut().unwrap().accepted = true;
    assert!(rule.approved_quality().is_some());
    config.api_key[0].enabled = true;
    config.proxy_service[0].enabled = true;
    config.validate().unwrap();
}

#[tokio::test]
async fn inspection_commands_preserve_scope_and_refuse_to_guess_from_global_models() {
    let preview = json!({
        "model":"gpt-5.6-sol", "group":"non_claude","transferred":true,
        "reason":"claude_group_empty","visible":true,"eligible":1,"capacity":7,"active":0
    });
    let reply = json!({
        "model":"sonnet5","accounts":[],"service_id":"svc","api_key_id":"ak",
        "input_model":"sonnet5","mapped_model":"claude-sonnet-5","resolved_model":"gpt-5.6-sol",
        "matched_accounts":1,"total_accounts":1,
        "scheduling_schema":1,"preview":preview,"ready_accounts":1
    });
    for (args, method) in [
        (
            vec!["pool", "--model", "sonnet5", "--explain"],
            method::POOL,
        ),
        (vec!["models", "resolve", "sonnet5"], method::MODEL_RESOLVE),
    ] {
        let mut args = args;
        args.extend(["--service-id", "svc", "--api-key-id", "ak"]);
        let (output, requests) = run(&args, vec![reply.clone()]).await;
        assert_success(&output);
        assert_eq!(methods(&requests), [method]);
        assert_eq!(requests[0].params["service_id"], "svc");
        assert_eq!(
            requests[0].params["api_key_id"]
                .as_str()
                .or_else(|| requests[0].params["api_key"].as_str()),
            Some("ak")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            reply
        );
        let (output, _) = run_human(&args, vec![reply.clone()]).await;
        assert_success(&output);
        let display = String::from_utf8(output.stdout).unwrap();
        assert!(display.contains("当前就绪账号 1"));
        assert!(display.contains("剩余转入名额 7"));
        assert!(!display.contains("在途 0"));
    }
    let catalog = json!({"schema_version":2,"scope":{"provider":"kiro"},"complete":false,
        "models":[],"errors":{"kiro":"sk-failure-detail"}});
    let (output, requests) = run(
        &[
            "models",
            "resolve",
            "kiro/sonnet5",
            "--provider",
            "kiro",
            "--service",
            "test",
            "--api-key",
            "test",
        ],
        vec![policy(), catalog, reply],
    )
    .await;
    assert_success(&output);
    assert_eq!(
        methods(&requests),
        [method::CONFIG_SHOW, method::V2_MODELS, method::POOL]
    );
    assert_eq!(requests[2].params["service_id"], "svc");
    assert_eq!(requests[2].params["api_key_id"], "ak");
    assert_eq!(requests[2].params["input_model"], "kiro/sonnet5");
    assert_eq!(requests[2].params["failover"], "transfer-sonnet");
    assert_eq!(requests[2].params["model"], "claude-sonnet-5");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["available"], true);
    assert_eq!(value["resolved_model"], "gpt-5.6-sol");
    assert_eq!(value["mapping_rule"], "transfer-sonnet");
    assert_eq!(value["target_account_group"], "non_claude");
    assert!(!value.to_string().contains("sk-"));
}

#[tokio::test]
async fn inspection_rejects_unknown_keys_and_does_not_return_a_busy_target() {
    for args in [
        vec!["model-map", "test", "fast", "--api-key", "sk-accidental"],
        vec![
            "models",
            "resolve",
            "fast",
            "--provider",
            "kiro",
            "--api-key",
            "sk-accidental",
        ],
        vec!["model-map", "test", "kiro/kiro/fast"],
    ] {
        let (output, requests) = run(&args, vec![policy()]).await;
        assert!(!output.status.success());
        assert_eq!(methods(&requests), [method::CONFIG_SHOW]);
        assert!(!stderr(&output).contains("sk-accidental"));
    }
    let response = json!({"scheduling_schema":1,"preview":{
        "model":"gpt-5.6-sol","eligible":1,"visible":true,"reason":"at_capacity"
    },"ready_accounts":0,"accounts":[{"eligible":true,"reason":"at_capacity"}]});
    let (output, requests) = run(
        &["model-map", "test", "fast", "--service", "test"],
        vec![policy(), response],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[1].params["api_key_id"], "ak");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value["result"].is_null());
    assert_eq!(value["preview"]["reason"], "at_capacity");
    assert_eq!(value["preview"]["ready_accounts"], 0);
    assert_eq!(value["preview"]["at_capacity_accounts"], 1);
    assert_eq!(value["preview"]["excluded_by_reason"], json!({}));
}

#[tokio::test]
async fn estimated_large_demand_reports_both_shared_limits_and_unclipped_stock() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    fs::write(
        &file,
        "[pool.untagged.claude]\nbaseline_concurrency = 1800\n",
    )
    .unwrap();
    let args = ["config", "validate", file.to_str().unwrap()];
    let (output, requests) = run(&args, vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let plan = &result["schedule"];
    assert_eq!(plan["required_slots"], 2250);
    assert_eq!(plan["initial_requested"], 1125);
    assert_eq!(plan["requested_minimum_inventory"], 2500);
    assert_eq!(plan["minimum_inventory"], 134);
    assert_eq!(plan["stream_limit"], 256);
    assert_eq!(plan["request_limit"], 500);
    assert_eq!(
        plan["warnings"],
        json!([
            "max_size_clipped",
            "insufficient_initial_slots",
            "stream_limit_below_plan",
            "request_limit_below_plan"
        ])
    );
    let (out, requests) = run_human(&args, vec![]).await;
    assert_success(&out);
    assert!(requests.is_empty());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("至少需要 2500 个"));
    assert!(text.contains("stream_max_connections"));
    assert!(text.contains("max_concurrent_requests"));
}

#[tokio::test]
async fn claude_code_request_class_requires_schema_six_before_writing() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let raw = POLICY.replace(
        r#"triggers = ["member_loss"]"#,
        "triggers = ['capacity_shortage']\nrequest_classes = ['stateless_text', 'claude_code']",
    );
    fs::write(&file, &raw).unwrap();
    let (out, _) = run_human(&["config", "validate", file.to_str().unwrap()], vec![]).await;
    assert_success(&out);
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains("stateless_text, claude_code"));
    let args = ["pool", "scheduling", "observe"];
    let (out, requests) = run(
        &args,
        vec![config_path(&file), json!({"scheduling_schema":5})],
    )
    .await;
    assert!(!out.status.success());
    assert_eq!(methods(&requests), [method::CONFIG_PATH, method::POOL]);
    assert_eq!(fs::read_to_string(&file).unwrap(), raw);
    let mut replies = reload_results(&file);
    replies[1] = json!({"scheduling_schema":6});
    let (out, _) = run(&args, replies).await;
    assert_success(&out);
    let saved: Config = toml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        saved.pool.untagged.unwrap().claude.failover[1]
            .partial
            .request_classes,
        ["stateless_text", "claude_code"]
    );
}

#[tokio::test]
async fn catalog_pacing_requires_v5_before_writing_either_policy_format() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    for section in ["scheduling", "untagged"] {
        let raw = format!("[pool.{section}.catalog]\nmax_requests_per_second = 6\n");
        fs::write(&file, &raw).unwrap();
        let args = ["pool", "scheduling", "observe"];
        let (out, requests) = run(
            &args,
            vec![config_path(&file), json!({"scheduling_schema":4})],
        )
        .await;
        assert!(!out.status.success());
        assert_eq!(methods(&requests), [method::CONFIG_PATH, method::POOL]);
        assert_eq!(fs::read_to_string(&file).unwrap(), raw);
        let mut replies = reload_results(&file);
        replies[1] = json!({"scheduling_schema":5});
        let (out, _) = run(&args, replies).await;
        assert_success(&out);
        let saved: Config = toml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            saved.pool.untagged.unwrap().catalog.max_requests_per_second,
            6
        );
    }
}

#[tokio::test]
async fn continuity_settings_require_v4_even_for_explicit_defaults() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    for original in [
        "[pool.scheduling]\nshortage_policy='adaptive'\nprefer_continuity=true\nallow_shift_extension=true\n",
        "[pool.untagged.rotation]\nmax_shift_extension_minutes=30\n",
        "[pool.scheduling.rotation]\nprefer_continuity=false\n",
    ] {
        fs::write(&file, original).unwrap();
        if original.contains("adaptive") {
            let (out, _) = run_human(&["config", "validate", file.to_str().unwrap()], vec![]).await;
            assert_success(&out);
            let text = String::from_utf8(out.stdout).unwrap();
            assert!(text.contains("新轮休最短 5 分钟"));
            assert!(text.contains("有效上限 15 分钟"));
        }
        let args = ["pool", "scheduling", "observe"];
        let (out, requests) = run(&args,vec![config_path(&file),json!({"scheduling_schema":3})]).await;
        assert!(!out.status.success());
        assert_eq!(methods(&requests), [method::CONFIG_PATH, method::POOL]);
        assert_eq!(fs::read_to_string(&file).unwrap(),original);
        let mut replies = reload_results(&file);
        replies[1] = json!({"scheduling_schema":4});
        let (out, _) = run(&args,replies).await;
        assert_success(&out);
    }
}

#[tokio::test]
async fn shortage_settings_require_v3_before_any_config_write() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    for original in [
        "[pool.scheduling]\nshortage_policy='adaptive'\n",
        "[pool.scheduling.rotation]\nshortage_policy='adaptive'\n",
        "[pool.untagged.rotation]\nshortage_policy='strict'\n",
        "[pool.untagged.rotation]\nemergency_rest_minutes=10\n",
    ] {
        fs::write(&file, original).unwrap();
        if original.contains("adaptive") {
            let (out, _) = run_human(&["config", "validate", file.to_str().unwrap()], vec![]).await;
            assert_success(&out);
            let text = String::from_utf8(out.stdout).unwrap();
            assert!(text.contains("预留比例 0.1"));
            assert!(text.contains("应急上岗比例 0.8  应急轮休 15 分钟"));
        }
        let args = ["pool", "scheduling", "observe"];
        let (output, requests) = run(
            &args,
            vec![config_path(&file), json!({"scheduling_schema":2})],
        )
        .await;
        assert!(!output.status.success());
        assert_eq!(methods(&requests), [method::CONFIG_PATH, method::POOL]);
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        let mut replies = reload_results(&file);
        replies[1] = json!({"scheduling_schema":3});
        let (output, _) = run(&args, replies).await;
        assert_success(&output);
    }
}
