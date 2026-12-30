//! Verify that the new explicit actions preserve their intended RPC contracts.
#![cfg(unix)]

use std::time::Duration;
use std::{fs, path::Path};

use crosslane_ipc::protocol::{decode_line, encode_line, method, Request, Response};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;

const KIRO_SSO_START_URL: &str = "https://configured.awsapps.com/start";

#[tokio::test]
async fn claude_code_module_checks_daemon_support() {
    for args in [
        &["config", "show", "claude-code", "--effective"][..],
        &["config", "edit", "claude-code"][..],
        &["config", "reset", "claude_code", "--yes"][..],
    ] {
        let (output, requests) = run(args, vec![json!({"claude_code_auto_mode":false})]).await;
        assert!(!output.status.success());
        assert_eq!(requests[0].method, method::V2_CAPABILITIES);
        assert!(String::from_utf8_lossy(&output.stderr).contains("claude-code-auto-mode"));
    }
}

#[tokio::test]
async fn full_editor_cannot_publish_unsupported_auto_mode_settings() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let original = "[features]\nenable_request_redaction = true\n";
    fs::write(&file, original).unwrap();
    let editor = workspace.path().join("edit.sh");
    fs::write(
        &editor,
        "printf '%s\\n' '[claude_code.auto_mode]' 'enabled = true' >> \"$1\"\n",
    )
    .unwrap();
    let script = format!("/bin/sh '{}'", editor.display());
    let (output, requests) = run_configured_cli(
        workspace.path(),
        &["config", "edit"],
        vec![
            json!({
                "config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""
            }),
            json!({}),
        ],
        true,
        None,
        Some(&script),
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(requests[1].method, method::V2_CAPABILITIES);
    assert!(String::from_utf8_lossy(&output.stderr).contains("claude-code-auto-mode"));
    assert_eq!(fs::read_to_string(file).unwrap(), original);
}

#[tokio::test]
async fn claude_code_auto_mode_edits_only_review_settings_and_checks_capability() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let raw = r#"# keep the production map
[[model_mapping]]
name = "all"
type = "replace"
source_models = ["claude*"]
target_models = ["gpt-5.6-terra"]
"#;
    fs::write(&file, raw).unwrap();
    let settings = json!({"enabled":true,"classifier_model":"review-model","timeout_secs":15,"max_concurrency":3});
    let path = json!({"config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""});
    let (output, requests) = run(
        &[
            "claude-code",
            "auto-mode",
            "set",
            "--classifier-model",
            "review-model",
            "--timeout-secs",
            "15",
            "--max-concurrency",
            "3",
        ],
        vec![
            json!({"claude_code_auto_mode":true}),
            path.clone(),
            json!({"applied":true,"needs_restart":[]}),
            json!({"path":file,"raw":"","effective_json":{"claude_code":{"auto_mode":settings}}}),
        ],
    )
    .await;
    assert_success(&output);
    assert_eq!(
        requests
            .iter()
            .map(|req| req.method.as_str())
            .collect::<Vec<_>>(),
        [
            method::V2_CAPABILITIES,
            method::CONFIG_PATH,
            method::CONFIG_RELOAD,
            method::CONFIG_SHOW
        ]
    );
    let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
    let updated = fs::read_to_string(&file).unwrap();
    assert!(updated.contains("# keep the production map"));
    let config: crosslane_core::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(
        shown,
        serde_json::to_value(&config.claude_code.auto_mode).unwrap()
    );
    assert_eq!(shown["classifier_model"], "review-model");
    assert_eq!(config.model_mapping[0].source_models, ["claude*"]);
    assert_eq!(config.model_mapping[0].target_models, ["gpt-5.6-terra"]);
    for replies in [
        vec![json!({})],
        vec![json!({"claude_code_auto_mode":true}), path],
    ] {
        let (output, _) = run(
            &["claude-code", "auto-mode", "set", "--timeout-secs", "0"],
            replies,
        )
        .await;
        assert!(!output.status.success());
        assert_eq!(fs::read_to_string(&file).unwrap(), updated);
    }
}

#[tokio::test]
async fn kiro_device_login_needs_no_password_and_keeps_codes_out_of_json() {
    let (output, requests) = run(
        &[
            "account", "add", "--provider", "kiro", "--auth", "device-flow",
            "--start-url", KIRO_SSO_START_URL, "--region", "eu-west-1",
        ],
        vec![
            json!({"id":"device-1","status":"pending","challenge":{
                "user_code":"ABCD-EFGH","expires_at":2_000_000_000,
                "verification_uri":"https://example.awsapps.com/start/#/device",
                "verification_uri_complete":"https://example.awsapps.com/start/#/device?user_code=ABCD-EFGH"
            }}),
            json!({"status":"authorized","account":kiro_login_summary("user@example.com")}),
        ],
    ).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(requests[0].method, method::V2_LOGIN_START);
    assert_eq!(
        requests[0].params,
        json!({
            "provider":"kiro","auth":"device-flow","start_url":KIRO_SSO_START_URL,
            "region":"eu-west-1","email":null
        })
    );
    assert_eq!(requests[1].method, method::V2_LOGIN_STATUS);
    assert_eq!(
        requests[1].params,
        json!({"provider":"kiro","task_id":"device-1"})
    );
    let stdout: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["email"], "user@example.com");
    assert!(!stdout.to_string().contains("ABCD-EFGH"));
    let prompt = String::from_utf8_lossy(&output.stderr);
    assert!(prompt.contains("/device?user_code=ABCD-EFGH"));
    assert!(!prompt.contains("GitHub"));
}

#[tokio::test]
async fn kiro_device_login_uses_daemon_defaults_and_only_confirms_the_chosen_profile() {
    let dir = tempfile::tempdir().unwrap();
    let (output, requests) = run_with_secret_input_in_workspace(
        dir.path(),
        &[
            "-p",
            "kiro",
            "account",
            "add",
            "--auth",
            "device-flow",
            "--email",
            "user@example.com",
        ],
        "2\n",
        vec![
            json!({"id":"device-2","challenge":{"user_code":"ABCD-EFGH","expires_at":2_000_000_000,
                "verification_uri":"https://example.awsapps.com/start/#/device"}}),
            json!({"status":"selecting_profile","profiles":["arn:a","arn:b"]}),
            json!({"confirmed":true}),
            json!({"status":"authorized","account":kiro_login_summary("user@example.com")}),
        ],
        None,
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(requests[0].params["email"], "user@example.com");
    assert!(requests[0].params["start_url"].is_null());
    assert_eq!(requests[2].method, method::V2_LOGIN_CONFIRM);
    assert_eq!(
        requests[2].params,
        json!({"provider":"kiro","task_id":"device-2","profile_arn":"arn:b"})
    );
}

fn kiro_sso_config() -> Value {
    json!({"path":"", "raw":"", "effective_json":{"sso":{"start_url":KIRO_SSO_START_URL}}})
}

fn kiro_login_summary(email: &str) -> Value {
    json!({
        "id":"acc_fixture", "email":email, "enabled":true,
        "token_expires_at":2_000_000_000_i64, "credit_exhausted":false
    })
}

#[tokio::test]
async fn kiro_device_batch_defaults_to_headless_and_pins_each_csv_email() {
    let workspace = tempfile::tempdir().unwrap();
    let (output, requests) = run_with_secret_input_in_workspace(
        workspace.path(),
        &["account", "add", "-p", "kiro", "--auth", "device-flow", "--batch", "-",
          "--region", "eu-west-1", "--start-url", KIRO_SSO_START_URL],
        "\u{feff}email,password\r\nONE@example.com,\" secret,\"\"one \"\r\ntwo@example.com,secret-two\r\n",
        vec![
            json!({"kiro_headless_device_flow": true}),
            json!({"id":"device-1","status":"pending"}),
            json!({"status":"confirm_email","user_id":"directory.user-1"}),
            json!({"confirmed":true}),
            json!({"status":"authorized","account":kiro_login_summary("one@example.com")}),
            json!({"id":"device-2","status":"pending"}),
            json!({"status":"confirm_email","user_id":"directory.user-2"}),
            json!({"confirmed":true}),
            json!({"status":"authorized","account":kiro_login_summary("two@example.com")}),
        ],
        None,
    ).await;
    assert_eq!(requests[0].method, method::V2_CAPABILITIES);
    for (i, email, password) in [
        (1, "one@example.com", " secret,\"one "),
        (2, "two@example.com", "secret-two"),
    ] {
        let row = &requests[(i - 1) * 4 + 1..=i * 4];
        let start = &row[0];
        assert_eq!(start.method, method::V2_LOGIN_START);
        assert_eq!(
            start.params,
            json!({
                "provider":"kiro","auth":"device-flow-headless","region":"eu-west-1",
                "start_url":KIRO_SSO_START_URL,"email":email,"browser":{"password":password}
            })
        );
        let task = json!({"provider":"kiro","task_id":format!("device-{i}")});
        for status in [&row[1], &row[3]] {
            assert_eq!(status.method, method::V2_LOGIN_STATUS);
            assert_eq!(status.params, task);
        }
        assert_eq!(row[2].method, method::V2_LOGIN_CONFIRM);
        let mut label = task;
        label["email"] = json!(email);
        assert_eq!(row[2].params, label);
    }
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["complete"], true);
    assert_eq!(result["accounts"].as_array().unwrap().len(), 2);
    assert!(!result.to_string().contains("secret"));
    let progress = String::from_utf8_lossy(&output.stderr);
    assert!(!progress.contains("secret"));
    assert!(!progress.contains("请在任意设备"));
    assert!(!progress.contains("输入该账号的本地登记邮箱"));
}

#[tokio::test]
async fn kiro_device_batch_manual_sends_no_browser_credentials() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(
        workspace.path().join("accounts.csv"),
        "Test@example.com,fixture-secret\n",
    )
    .unwrap();
    let (output, requests) = run_configured_cli(
        workspace.path(),
        &[
            "account",
            "add",
            "-p",
            "kiro",
            "--auth",
            "device-flow",
            "--batch",
            "accounts.csv",
            "--device-headless",
            "false",
        ],
        vec![
            json!({"id":"device-1","challenge":{"user_code":"ABCD-EFGH","expires_at":2_000_000_000,
                "verification_uri":"https://example.awsapps.com/start/#/device"}}),
            json!({"status":"authorized","account":kiro_login_summary("test@example.com")}),
        ],
        true,
        None,
        None,
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].method, method::V2_LOGIN_START);
    assert_eq!(
        requests[0].params,
        json!({
            "provider":"kiro","auth":"device-flow","region":"us-east-1",
            "start_url":null,"email":"test@example.com"
        })
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("ABCD-EFGH"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("ABCD-EFGH"));
    assert!(!format!("{output:?}").contains("fixture-secret"));
}

#[tokio::test]
async fn kiro_device_single_supports_password_stdin_and_checks_daemon_support_first() {
    let args = [
        "account",
        "add",
        "-p",
        "kiro",
        "--auth",
        "device-flow",
        "--email",
        "test@example.com",
        "--password-stdin",
        "--device-headless",
        "true",
    ];
    let (output, requests) = run(&args, vec![json!({})]).await;
    assert!(!output.status.success());
    assert_eq!(requests[0].method, method::V2_CAPABILITIES);
    assert!(String::from_utf8_lossy(&output.stderr).contains("--device-headless false"));
    let workspace = tempfile::tempdir().unwrap();
    let (output, requests) = run_with_secret_input_in_workspace(
        workspace.path(),
        &args,
        " fixture-secret \r\n",
        vec![
            json!({"kiro_headless_device_flow": true}),
            json!({"id":"device-1","status":"pending"}),
            json!({"status":"authorized","account":kiro_login_summary("test@example.com")}),
        ],
        None,
    )
    .await;
    assert_eq!(
        requests[1].params["browser"]["password"],
        " fixture-secret "
    );
    assert_eq!(requests[1].params["auth"], "device-flow-headless");
    assert!(!format!("{output:?}").contains("fixture-secret"));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["email"],
        "test@example.com"
    );
}

#[tokio::test]
async fn kiro_device_batch_cancels_profile_prompt_and_continues_without_guessing() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(
        workspace.path().join("accounts.csv"),
        "a@example.com,first-secret\nb@example.com,second-secret\n",
    )
    .unwrap();
    let (output, requests) = run_configured_cli(
        workspace.path(),
        &[
            "account",
            "add",
            "-p",
            "kiro",
            "--auth",
            "device-flow",
            "--batch",
            "accounts.csv",
        ],
        vec![
            json!({"kiro_headless_device_flow": true}),
            json!({"id":"device-1","status":"pending"}),
            json!({"status":"selecting_profile","profiles":["arn:a","arn:b"]}),
            json!({"status":"cancelled"}),
            json!({"id":"device-2","status":"pending"}),
            json!({"status":"authorized","account":kiro_login_summary("b@example.com")}),
        ],
        true,
        None,
        None,
    )
    .await;
    assert!(!output.status.success());
    assert_eq!(requests[3].method, method::V2_LOGIN_CANCEL);
    assert_eq!(
        requests[3].params,
        json!({"provider":"kiro","task_id":"device-1"})
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["complete"], false);
    assert_eq!(result["cancelled"], false);
    assert_eq!(result["errors"].as_array().unwrap().len(), 1);
    assert_eq!(result["accounts"][0]["email"], "b@example.com");
    assert!(!format!("{output:?}").contains("secret"));
}

#[tokio::test]
async fn kiro_single_legacy_and_csv_inputs_use_the_same_single_password_rpc() {
    let password = "  fixture,\"中文🙂  ";
    let cases = [
        (
            vec![
                "account",
                "add",
                "--provider",
                "kiro",
                "--auth",
                "sso",
                "--email",
                "test@example.invalid",
                "--password-stdin",
            ],
            format!("{password}\n"),
        ),
        (
            vec![
                "account",
                "add-sso",
                "--email",
                "test@example.invalid",
                "--password-stdin",
            ],
            format!("{password}\n"),
        ),
        (
            vec![
                "account",
                "add",
                "--provider",
                "kiro",
                "--auth",
                "sso",
                "--batch",
                "-",
            ],
            "\u{feff}email,password\r\n\"test@example.invalid\",\"  fixture,\"\"中文🙂  \"\r\n"
                .to_owned(),
        ),
    ];
    for (index, (mut args, input)) in cases.into_iter().enumerate() {
        let start_url = if index == 0 {
            KIRO_SSO_START_URL
        } else {
            args.extend(["--start-url", "https://example.awsapps.com/start"]);
            "https://example.awsapps.com/start"
        };
        let workspace = tempfile::tempdir().unwrap();
        let (output, requests) = run_with_secret_input_in_workspace(
            workspace.path(),
            &args,
            &input,
            vec![
                kiro_sso_config(),
                kiro_login_summary("test@example.invalid"),
            ],
            None,
        )
        .await;
        assert_eq!(requests[0].method, method::CONFIG_SHOW);
        let request = &requests[1];
        assert_eq!(request.method, method::ACCOUNT_ADD_SSO);
        assert_eq!(
            request.params,
            json!({
                "email":"test@example.invalid", "password":password,
                "start_url":start_url, "region":"us-east-1",
                "headful":false, "tags":[]
            })
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains(password));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(password));
    }
}

#[tokio::test]
async fn kiro_batch_file_stays_separate_from_copilot_credentials() {
    let workspace = tempfile::tempdir().unwrap();
    let csv = workspace.path().join("accounts.csv");
    fs::write(
        &csv,
        "email,password\n\"test@example.invalid\",\"fixture-secret\"\n",
    )
    .unwrap();
    let args = [
        "account",
        "add",
        "--provider",
        "kiro",
        "--auth",
        "sso",
        "--batch",
        csv.to_str().unwrap(),
        "--start-url",
        "https://example.awsapps.com/start",
    ];
    let (output, requests) = run_in_workspace(
        workspace.path(),
        &args,
        vec![
            kiro_sso_config(),
            kiro_login_summary("test@example.invalid"),
        ],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, method::CONFIG_SHOW);
    assert_eq!(requests[1].method, method::ACCOUNT_ADD_SSO);
    assert_eq!(requests[1].params["password"], "fixture-secret");
    assert!(requests[1].params.get("browser").is_none());

    fs::remove_file(workspace.path().join("admin.sock")).unwrap();
    fs::write(
        &csv,
        "github_username,github_password\nexample,fixture-secret\n",
    )
    .unwrap();
    let (output, requests) = run_in_workspace(workspace.path(), &args, vec![]).await;
    assert!(!output.status.success());
    assert!(requests.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Kiro CSV"));
}

#[tokio::test]
async fn kiro_batch_reports_a_failure_before_later_rows_finish_and_keeps_json_atomic() {
    let workspace = tempfile::tempdir().unwrap();
    let socket = workspace.path().join("admin.sock");
    let csv = workspace.path().join("accounts.csv");
    fs::write(
        &csv,
        "email,password\nfirst@example.invalid,fixture-one\nsecond@example.invalid,fixture-two\n",
    )
    .unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let (second_seen, wait_second) = tokio::sync::oneshot::channel();
    let (release, wait_release) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut second_seen = Some(second_seen);
        let mut wait_release = Some(wait_release);
        for index in 0..3 {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let raw = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let request: Request = decode_line(&raw).unwrap();
            let response = match index {
                0 => {
                    assert_eq!(request.method, method::CONFIG_SHOW);
                    Response::ok(request.id, kiro_sso_config())
                }
                1 => {
                    assert_eq!(request.method, method::ACCOUNT_ADD_SSO);
                    Response::err(
                        request.id,
                        crosslane_ipc::protocol::RpcError::internal("fixture login rejected"),
                    )
                }
                _ => {
                    assert_eq!(request.method, method::ACCOUNT_ADD_SSO);
                    second_seen.take().unwrap().send(()).unwrap();
                    wait_release.take().unwrap().await.unwrap();
                    Response::ok(request.id, kiro_login_summary("second@example.invalid"))
                }
            };
            write
                .write_all(encode_line(&response).unwrap().as_bytes())
                .await
                .unwrap();
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_crosslane"))
        .current_dir(workspace.path())
        .args(["--json", "--socket"])
        .arg(&socket)
        .args([
            "account",
            "add",
            "--provider",
            "kiro",
            "--auth",
            "sso",
            "--batch",
        ])
        .arg(&csv)
        .args(["--start-url", "https://example.awsapps.com/start"])
        .env_remove("CROSSLANE_PROVIDER")
        .env_remove("CROSSLANE_WRAPPER_BATCH_STDIN")
        .env_remove("CROSSLANE_WRAPPER_LOCAL_ONLY")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let early = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = stderr
                .next_line()
                .await
                .unwrap()
                .expect("early batch progress");
            if line.contains("添加失败") {
                break line;
            }
        }
    })
    .await
    .expect("first failure must be visible before the second row completes");
    assert!(early.contains("first@example.invalid"));
    assert!(!early.contains("fixture-one"));
    tokio::time::timeout(Duration::from_secs(5), wait_second)
        .await
        .unwrap()
        .unwrap();
    assert!(child.try_wait().unwrap().is_none());
    release.send(()).unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
    assert!(!output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(result["errors"].as_array().unwrap().len(), 1);
    assert_eq!(result["complete"], false);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture-two"));
}

async fn run(args: &[&str], results: Vec<Value>) -> (std::process::Output, Vec<Request>) {
    let workspace = tempfile::tempdir().expect("tempdir");
    run_in_workspace(workspace.path(), args, results).await
}

#[tokio::test]
async fn short_provider_selector_reaches_rpc_at_every_depth_and_overrides_environment() {
    for args in [
        &[
            "-p", "work-cp", "account", "tag", "acc_test", "--add", "prod",
        ][..],
        &[
            "account", "-p", "work-cp", "tag", "acc_test", "--add", "prod",
        ][..],
        &[
            "account", "tag", "acc_test", "--add", "prod", "-p", "work-cp",
        ][..],
        &[
            "-p", "kiro", "account", "tag", "acc_test", "--add", "prod", "-p", "work-cp",
        ][..],
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let (output, requests) = run_in_workspace_scoped(
            workspace.path(),
            args,
            vec![json!({"id":"acc_test","tags":["prod"],"changed":true})],
            true,
            Some("wrong-id"),
        )
        .await;
        assert_success(&output);
        assert_eq!(requests[0].method, method::V2_ACCOUNT_TAG);
        assert_eq!(requests[0].params["provider"], "work-cp");
    }
}

#[tokio::test]
async fn service_apikey_defaults_to_redacted_and_reveals_only_when_requested() {
    for json_output in [true, false] {
        for (args, reveal) in [
            (&["service", "apikey", "main"][..], false),
            (&["service", "apikeys", "main"][..], false),
            (&["service", "apikey", "main", "--show-secret"][..], true),
            (&["service", "apikey", "main", "--show-secrets"][..], true),
            (&["service", "apikey", "main", "--redact"][..], false),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let result = json!({"service_id":"svc_test","service_name":"main","api_keys":[{
                "id":"ak_test","name":"test","format":"sk","enabled":true,
                "key":if reveal {Some("sk-local-fixture-only")} else {None}
            }]});
            let (output, requests) = run_in_workspace_scoped(
                workspace.path(),
                args,
                vec![result],
                json_output,
                Some("work-cp"),
            )
            .await;
            assert_success(&output);
            assert_eq!(requests[0].method, method::SERVICE_APIKEYS);
            assert_eq!(
                requests[0].params,
                json!({"service":"main","show_secret":reveal})
            );
            let text = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                text.contains("sk-local-fixture-only"),
                reveal,
                "{args:?}: {text}"
            );
            assert!(!text.contains("--show-secret"));
        }
    }
}

#[tokio::test]
async fn account_export_redacts_by_default_and_requires_an_explicit_secret_flag() {
    for (args, reveal) in [
        (&["account", "export"][..], false),
        (&["account", "export", "--provider", "all"][..], false),
        (&["account", "export", "--redact"][..], false),
        (&["account", "export", "--include-secrets"][..], true),
    ] {
        let (output, requests) = run(args, vec![json!({"accounts":[]})]).await;
        assert_success(&output);
        assert_eq!(requests[0].params["redact"], !reveal, "{args:?}");
    }
}

#[tokio::test]
async fn config_show_redacts_raw_and_effective_config_by_default() {
    let fixture = json!({
        "path":"/tmp/config.toml",
        "raw":"[[api_key]]\nkey = \"sk-fixture-secret\"\n",
        "effective_json":{"api_key":[{"key":"sk-fixture-secret"}]}
    });
    for (args, reveal) in [
        (&["config", "show"][..], false),
        (&["config", "show", "--effective"][..], false),
        (&["config", "show", "--show-secrets"][..], true),
    ] {
        let (output, requests) = run(args, vec![fixture.clone()]).await;
        assert_success(&output);
        assert_eq!(requests[0].method, method::CONFIG_SHOW);
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("sk-fixture-secret"),
            reveal,
            "{args:?}"
        );
    }
}

#[tokio::test]
async fn effective_config_works_when_the_on_disk_toml_is_invalid() {
    let fixture = json!({
        "path":"/tmp/config.toml",
        "raw":"invalid = [ # unclosed and secret=do-not-print",
        "effective_json":{"api_key":[{"key":"sk-fixture-secret"}],"server":{"port":5580}}
    });
    for json_output in [true, false] {
        let workspace = tempfile::tempdir().unwrap();
        let (output, _) = run_in_workspace_mode(
            workspace.path(),
            &["config", "show", "--effective"],
            vec![fixture.clone()],
            json_output,
        )
        .await;
        assert_success(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("do-not-print"), "{text}");
        assert!(!text.contains("sk-fixture-secret"), "{text}");
        if json_output {
            let value: Value = serde_json::from_str(&text).unwrap();
            assert!(value.get("raw").is_none());
            assert_eq!(value["effective_json"]["server"]["port"], 5580);
        }
    }
}

#[tokio::test]
async fn service_create_reports_a_disabled_listener_accurately() {
    let result = json!({
        "service":{
            "id":"svc_fixture","name":"fixture","host":"127.0.0.1",
            "port":5580,"enabled":true,"running":false,"created_at":0
        },
        "api_key":{"id":"ak_fixture","name":"fixture-default","key":"sk-fixture"}
    });
    let (output, _) = run_human(&["service", "create", "--name", "fixture"], vec![result]).await;
    assert_success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("业务监听未启动"), "{text}");
    assert!(!text.contains("已创建并启动"), "{text}");
    assert!(!text.contains("，监听 "), "{text}");
}

#[tokio::test]
async fn watched_json_snapshots_are_one_value_per_line() {
    let status = json!({
        "version":"test","pid":1,"uptime_secs":1,"listen":"127.0.0.1:5580",
        "admin_socket":"/tmp/admin.sock","account_total":0,"account_enabled":0,
        "config_path":"/tmp/config.toml"
    });
    for (args, snapshot, expected_method) in [
        (&["status", "--watch"][..], status, method::STATUS),
        (
            &["pool", "--provider", "all", "--watch"][..],
            json!({"accounts":[],"complete":true}),
            method::V2_ACCOUNT_LIST,
        ),
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let socket = workspace.path().join("admin.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let request: Request =
                    decode_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.method, expected_method);
                write
                    .write_all(
                        encode_line(&Response::ok(request.id, snapshot.clone()))
                            .unwrap()
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_crosslane"))
            .current_dir(workspace.path())
            .arg("--json")
            .arg("--socket")
            .arg(&socket)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        for _ in 0..2 {
            let line = tokio::time::timeout(Duration::from_secs(6), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(!line.is_empty());
            let value: Value = serde_json::from_str(&line).expect("one compact JSON snapshot");
            assert!(value.is_object());
        }
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn config_edit_json_emits_only_a_result_object() {
    let workspace = tempfile::tempdir().unwrap();
    let config_file = workspace.path().join("config.toml");
    fs::write(&config_file, "[server]\nport = 5580\n").unwrap();
    let socket = workspace.path().join("admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server_path = config_file.clone();
    let server = tokio::spawn(async move {
        for result in [
            json!({"config_file":server_path,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":"","log_base_path":"","log_directory":""}),
            json!({"applied":true,"needs_restart":[]}),
        ] {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: Request = decode_line(&lines.next_line().await.unwrap().unwrap()).unwrap();
            write
                .write_all(
                    encode_line(&Response::ok(request.id, result))
                        .unwrap()
                        .as_bytes(),
                )
                .await
                .unwrap();
        }
    });
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(env!("CARGO_BIN_EXE_crosslane"))
            .current_dir(workspace.path())
            .arg("--json")
            .arg("--socket")
            .arg(&socket)
            .args(["config", "edit"])
            .env("VISUAL", "/bin/echo editor-output")
            .env("EDITOR", "/usr/bin/true")
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_success(&output);
    let value: Value = serde_json::from_slice(&output.stdout).expect("one JSON result");
    assert_eq!(value["saved"], true);
    assert_eq!(value["changed"], false);
    assert_eq!(value["config_file"], config_file.to_string_lossy().as_ref());
    assert!(String::from_utf8_lossy(&output.stderr).contains("editor-output"));
    server.await.unwrap();
}

#[tokio::test]
async fn admin_editor_noop_preserves_legacy_files_and_reports_pending_restarts() {
    for (original, expected_restart) in [
        ("", json!(["admin.socket"])),
        ("[admin]\nsocket = '/tmp/running-admin.sock'\n", json!([])),
        ("[admin]\nsocket = '/tmp/running-admin.sock'\n[status_http]\nenabled = true\n[admin.rest]\nenabled = true\ntoken_sha256 = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n", json!(["status_http.enabled"])),
    ] {
        for (module, hot_reload) in [
            ("admin", false),
            ("admin", true),
            ("status-http", false),
            ("status-http", true),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let config_file = workspace.path().join("config.toml");
            fs::write(&config_file, original).unwrap();
            let socket = workspace.path().join("admin.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let mut effective = crosslane_core::config::Config::default();
            effective.admin.socket = "/tmp/running-admin.sock".into();
            let server_path = config_file.clone();
            let server = tokio::spawn(async move {
                for (expected_method, result) in [
                    (method::CONFIG_PATH, json!({"config_file":server_path,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":"/tmp/running-admin.sock","default_admin_socket":"/tmp/daemon-default.sock","status_http_hot_reload":hot_reload})),
                    (method::CONFIG_SHOW, json!({"path":server_path,"raw":original,"effective_json":effective})),
                ] {
                    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
                    let (read, mut write) = stream.into_split();
                    let request: Request = decode_line(&BufReader::new(read).lines().next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(request.method, expected_method);
                    write.write_all(encode_line(&Response::ok(request.id, result)).unwrap().as_bytes()).await.unwrap();
                }
            });
            let output = Command::new(env!("CARGO_BIN_EXE_crosslane"))
                .current_dir(workspace.path())
                .args(["--json", "--socket"]).arg(&socket)
                .args(["config", "edit", module])
                .env("VISUAL", "/usr/bin/true")
                .output().await.unwrap();
            assert_success(&output);
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["saved"], false);
            assert_eq!(result["changed"], false);
            let expected = if hot_reload {
                Value::Array(
                    expected_restart
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|field| !field.as_str().unwrap().starts_with("status_http."))
                        .cloned()
                        .collect(),
                )
            } else {
                expected_restart.clone()
            };
            assert_eq!(result["needs_restart"], expected);
            assert_eq!(fs::read_to_string(&config_file).unwrap(), original);
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn admin_config_reset_uses_daemon_defaults_and_preserves_socket_with_older_daemons() {
    for module in [Some("admin"), None] {
        for default_socket in [Some("/tmp/daemon-default.sock"), None] {
            let workspace = tempfile::tempdir().unwrap();
            let config_file = workspace.path().join("config.toml");
            fs::write(&config_file, "[admin]\nsocket = '/tmp/running-admin.sock'\n[admin.rest]\ntoken_sha256 = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n").unwrap();
            let mut paths = json!({"config_file":config_file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":"/tmp/running-admin.sock"});
            if let Some(default_socket) = default_socket {
                paths["default_admin_socket"] = json!(default_socket);
            }
            let mut args = vec!["config", "reset"];
            args.extend(module);
            args.push("--yes");
            let mut replies = vec![paths];
            if module.is_none() {
                // A full reset also writes the dormant capacity preset.
                replies.push(json!({"scheduling_schema":6}));
            }
            replies.push(json!({"applied":true,"needs_restart":[]}));
            let (output, _) = run_in_workspace(workspace.path(), &args, replies).await;
            assert_success(&output);
            let config: crosslane_core::config::Config =
                toml::from_str(&fs::read_to_string(&config_file).unwrap()).unwrap();
            assert_eq!(
                config.admin.socket,
                default_socket.unwrap_or("/tmp/running-admin.sock")
            );
            assert!(config.admin.rest.token_sha256.is_empty());
        }
    }
}

#[tokio::test]
async fn failed_full_config_editor_restores_the_original_file() {
    let workspace = tempfile::tempdir().unwrap();
    let config_file = workspace.path().join("config.toml");
    let original = "[admin]\nsocket = '/tmp/running-admin.sock'\n";
    fs::write(&config_file, original).unwrap();
    let editor = workspace.path().join("failing-editor.sh");
    fs::write(
        &editor,
        "printf '%s\\n' '[admin.rest]' 'enabled = true' > \"$1\"\nexit 7\n",
    )
    .unwrap();
    let socket = workspace.path().join("admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server_path = config_file.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let request: Request = decode_line(
            &BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(request.method, method::CONFIG_PATH);
        write.write_all(encode_line(&Response::ok(request.id, json!({"config_file":server_path,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":"/tmp/running-admin.sock"}))).unwrap().as_bytes()).await.unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_crosslane"))
        .current_dir(workspace.path())
        .args(["--socket"])
        .arg(&socket)
        .args(["config", "edit"])
        .env("VISUAL", format!("/bin/sh '{}'", editor.display()))
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("编辑器"));
    assert!(stderr(&output).contains("回滚"));
    assert_eq!(fs::read_to_string(&config_file).unwrap(), original);
    server.await.unwrap();
}

#[tokio::test]
async fn status_http_reset_explains_its_effect_on_rest_in_the_success_message() {
    let workspace = tempfile::tempdir().unwrap();
    let config_file = workspace.path().join("config.toml");
    fs::write(&config_file, "[admin.rest]\nenabled = true\ntoken_sha256 = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n[status_http]\nenabled = true\n").unwrap();
    let (output, _) = run_in_workspace_mode(workspace.path(), &["config", "reset", "status-http", "--yes"], vec![json!({"config_file":config_file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":"/tmp/running-admin.sock"}),json!({"applied":true,"needs_restart":["status_http.enabled"]})], false).await;
    assert_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Admin REST"));
    assert!(stdout.contains("令牌"));
    assert!(!stdout.contains("其他配置未改动"));
}

#[tokio::test]
async fn config_admin_edit_saves_listener_and_authentication_together_and_reports_restart() {
    for module in ["admin", "status-http"] {
        let workspace = tempfile::tempdir().unwrap();
        let config_file = workspace.path().join("config.toml");
        let original = r#"# business configuration
[server]
port = 6200
[admin]
socket = "/tmp/keep-admin.sock"
[admin.rest]
token_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;
        fs::write(&config_file, original).unwrap();
        let editor = workspace.path().join("editor.sh");
        fs::write(
            &editor,
            "exec /usr/bin/sed -i.bak 's/^enabled = false$/enabled = true/' \"$1\"\n",
        )
        .unwrap();
        let socket = workspace.path().join("admin.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server_path = config_file.clone();
        let server = tokio::spawn(async move {
            for (expected_method, result) in [
                (
                    method::CONFIG_PATH,
                    json!({"config_file":server_path,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""}),
                ),
                (
                    method::CONFIG_RELOAD,
                    json!({"applied":true,"needs_restart":["status_http.enabled"]}),
                ),
            ] {
                let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let (read, mut write) = stream.into_split();
                let line = BufReader::new(read)
                    .lines()
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap();
                let request: Request = decode_line(&line).unwrap();
                assert_eq!(request.method, expected_method);
                write
                    .write_all(
                        encode_line(&Response::ok(request.id, result))
                            .unwrap()
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new(env!("CARGO_BIN_EXE_crosslane"))
                .current_dir(workspace.path())
                .args(["--json", "--socket"])
                .arg(&socket)
                .args(["config", "edit", module])
                .env("VISUAL", format!("/bin/sh '{}'", editor.display()))
                .env_remove("CROSSLANE_PROVIDER")
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_success(&output);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["saved"], true);
        assert_eq!(result["changed"], true);
        assert_eq!(result["module"], module);
        assert_eq!(result["needs_restart"], json!(["status_http.enabled"]));
        let raw = fs::read_to_string(&config_file).unwrap();
        let config: crosslane_core::config::Config = toml::from_str(&raw).unwrap();
        config.validate().unwrap();
        assert!(config.status_http.enabled);
        assert!(config.admin.rest.enabled);
        assert_eq!(config.status_http.port, 7651);
        assert_eq!(config.admin.socket, "/tmp/keep-admin.sock");
        assert_eq!(config.server.port, 6200);
        assert!(raw.contains("# business configuration"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn config_reload_reports_an_unapplied_result_as_failure() {
    for json_output in [true, false] {
        let workspace = tempfile::tempdir().unwrap();
        let config_file = workspace.path().join("config.toml");
        fs::write(&config_file, "[server]\nport = 5580\n").unwrap();
        let (output, requests) = run_in_workspace_mode(
            workspace.path(),
            &["config", "reload"],
            vec![
                json!({"config_file":config_file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":"","log_base_path":"","log_directory":""}),
                json!({"applied":false,"error":"invalid config","needs_restart":[]}),
            ],
            json_output,
        )
        .await;
        assert!(!output.status.success());
        assert_eq!(requests[0].method, method::CONFIG_PATH);
        assert_eq!(requests[1].method, method::CONFIG_RELOAD);
        assert!(stderr(&output).contains("invalid config"));
        if json_output {
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap()["applied"],
                false
            );
        }
    }
}

#[tokio::test]
async fn provider_list_scopes_and_next_steps_keep_custom_ids() {
    let provider = json!({"id":"work-cp","kind":"copilot","enabled":true,
        "status":"ready","capabilities":{"protocols":[],"device_flow":true,"token_import":true}});
    let (output, requests) = run_human(
        &["provider", "list", "-p", "work-cp"],
        vec![json!({"providers":[provider.clone()]})],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].method, method::V2_PROVIDER_LIST);
    assert_eq!(requests[0].params["provider"], "work-cp");
    let list = String::from_utf8(output.stdout).unwrap();
    assert!(list.contains("实例 ID (--provider)"));
    assert!(list.contains("GitHub Copilot (copilot)"));
    let (output, _) = run_human(&["provider", "show", "work-cp"], vec![provider]).await;
    assert_success(&output);
    let detail = String::from_utf8(output.stdout).unwrap();
    assert!(detail.contains("account add --provider work-cp --auth device-flow"));
    assert!(detail.contains("model list --provider work-cp"));
    assert!(!detail.contains("--provider copilot"));
    assert!(!detail.contains("--provider github-copilot"));
}

#[tokio::test]
async fn task_scope_is_enforced_and_shown_without_changing_json_contracts() {
    for (task, selected, expected) in [
        ("status_check", "kiro", Value::Null),
        ("stats_persist", "work-cp", Value::Null),
        ("model_cache_refresh", "work-cp", json!("work-cp")),
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let (output, requests) = run_in_workspace_scoped(
            workspace.path(),
            &["tasks", "run", task],
            vec![json!({"ok":true})],
            true,
            Some(selected),
        )
        .await;
        assert_success(&output);
        assert_eq!(requests[0].params["provider"], expected);
    }
    let (output, requests) = run(&["tasks", "run", "status_check", "-p", "work-cp"], vec![]).await;
    assert_eq!(output.status.code(), Some(2));
    assert!(requests.is_empty());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("Kiro 任务只接受 --provider kiro"));
    let tasks = json!({
        "token_refresh":{"interval_ms":30000,"run":null},
        "model_cache_refresh":{"interval_ms":60000,"run":null},
        "stats_persist":{"interval_ms":10000,"run":null}
    });
    let (output, _) = run_human(&["tasks", "list"], vec![tasks.clone()]).await;
    assert_success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    for label in [
        "适用范围",
        "可手工运行",
        "仅 Kiro",
        "Kiro / GitHub Copilot",
        "全局",
    ] {
        assert!(text.contains(label), "{text}");
    }
    let (output, _) = run(&["tasks", "list"], vec![tasks.clone()]).await;
    assert_success(&output);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        tasks
    );
}

#[tokio::test]
async fn model_mapping_all_scope_preserves_every_rule() {
    let rules = json!([
        {"name":"legacy","type":"alias","source_models":["fast"],"target_models":["claude-test"]},
        {"name":"copilot-fast","type":"alias","source_models":["fast"],"target_models":["gpt-test"],"providers":["copilot"]}
    ]);
    let result =
        json!({"path":"/tmp/config.toml","raw":"","effective_json":{"model_mapping":rules}});
    for (scope, expected) in [
        (None, 2),
        (Some("all"), 2),
        (Some("kiro"), 1),
        (Some("copilot"), 1),
    ] {
        let mut args = vec!["model-map", "list"];
        if let Some(scope) = scope {
            args.extend(["--provider", scope]);
        }
        let (output, requests) = run(&args, vec![result.clone()]).await;
        assert_success(&output);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, method::CONFIG_SHOW);
        let rules: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rules.as_array().unwrap().len(), expected, "{scope:?}");
    }
}

#[tokio::test]
async fn model_map_manages_service_exclusions_independently_of_the_allowlist() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let mut initial = "[[api_key]]\nid='ak'\nname='test'\nkey='sk-test'\n".to_owned();
    for (id, name, port) in [
        ("svc_c", "svc_a", 6203),
        ("svc_a", "研发组", 6201),
        ("svc_b", "team B", 6202),
    ] {
        initial.push_str(&format!(
            "[[proxy_service]]\nid='{id}'\nname='{name}'\nhost='127.0.0.1'\nport={port}\napi_key_ids=['ak']\n"
        ));
    }
    fs::write(&file, &initial).unwrap();
    let path = json!({"config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""});
    let supported =
        json!({"features":[crosslane_ipc::protocol::MODEL_MAPPING_SERVICE_EXCLUSIONS_FEATURE]});
    let reload = json!({"applied":true,"needs_restart":[]});
    let add = [
        "model-map",
        "add",
        "--name",
        "fast",
        "--source",
        "*",
        "--target",
        "target",
        "--service",
        "研发组,svc_b,team B",
        "--exclude-service",
        "svc_a,team B",
        "--exclude-service",
        "svc_c",
    ];
    let (output, requests) = run(&add, vec![path.clone(), json!({"features":[]})]).await;
    assert!(!output.status.success());
    assert!(stderr(&output).contains("升级 crosslaned"));
    assert_eq!(requests[1].method, method::V2_CAPABILITIES);
    assert_eq!(fs::read_to_string(&file).unwrap(), initial);

    for (args, allowed, excluded) in [
        (
            &add[..],
            &["svc_a", "svc_b"][..],
            &["svc_a", "svc_b", "svc_c"][..],
        ),
        (
            &["model-map", "edit", "fast", "--exclude-service", "研发组"],
            &["svc_a", "svc_b"],
            &["svc_a"],
        ),
        (
            &["model-map", "edit", "fast", "--clear-services"],
            &[],
            &["svc_a"],
        ),
        (
            &["model-map", "edit", "fast", "--service", "team B"],
            &["svc_b"],
            &["svc_a"],
        ),
        (
            &["model-map", "edit", "fast", "--clear-excluded-services"],
            &["svc_b"],
            &[],
        ),
    ] {
        let mut replies = vec![path.clone()];
        if !excluded.is_empty() {
            replies.push(supported.clone());
        }
        replies.push(reload.clone());
        let (output, requests) = run(args, replies).await;
        assert_success(&output);
        assert_eq!(requests.last().unwrap().method, method::CONFIG_RELOAD);
        let config: crosslane_core::config::Config =
            toml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(config.model_mapping[0].service_ids, allowed);
        assert_eq!(config.model_mapping[0].excluded_service_ids, excluded);
        if args == add {
            let (output, requests) = run(
                &["config", "reload"],
                vec![path.clone(), json!({"features":[]})],
            )
            .await;
            assert!(!output.status.success());
            assert!(stderr(&output).contains("升级 crosslaned"));
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1].method, method::V2_CAPABILITIES);
        }
    }
    let before = fs::read_to_string(&file).unwrap();
    for flag in ["--service", "--exclude-service"] {
        let (output, requests) = run(
            &["model-map", "edit", "fast", flag, "研发组,unknown-input"],
            vec![path.clone()],
        )
        .await;
        assert!(!output.status.success());
        assert!(stderr(&output).contains(flag));
        assert!(!stderr(&output).contains("unknown-input"));
        assert_eq!(requests.len(), 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }
}

#[tokio::test]
async fn model_map_list_and_test_show_service_exclusions() {
    let config = json!({"path":"", "raw":"", "effective_json":{
        "api_key":[{"id":"ak","name":"test","key":"sk-test"}],
        "proxy_service":[
            {"id":"svc_a","name":"primary","host":"127.0.0.1","port":6201,"api_key_ids":["ak"]},
            {"id":"svc_b","name":"other","host":"127.0.0.1","port":6202,"api_key_ids":["ak"]}
        ],
        "model_mapping":[
            {"name":"fast","type":"replace","source_models":["*"],"target_models":["target"],
             "excluded_service_ids":["svc_a"]},
            {"name":"team","type":"alias","source_models":["alias"],"target_models":["other"],
             "service_ids":["svc_a"]},
            {"name":"global","type":"alias","source_models":["general"],"target_models":["other"]},
            {"name":"copilot-only","type":"alias","source_models":["other"],"target_models":["other"],
             "providers":["copilot"]}
        ]
    }});
    let (output, _) = run_human(&["model-map", "list"], vec![config.clone()]).await;
    assert_success(&output);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("exclude-service=primary"));
    assert!(text.contains("provider=kiro service=primary"));
    assert!(!text.contains("svc_a"));
    let (output, _) = run(&["model-map", "list"], vec![config.clone()]).await;
    assert_success(&output);
    let rules: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rules[0]["excluded_service_ids"], json!(["svc_a"]));
    assert_eq!(rules[0]["excluded_service_names"], json!(["primary"]));
    assert_eq!(rules[1]["service_ids"], json!(["svc_a"]));
    assert_eq!(rules[1]["service_names"], json!(["primary"]));
    for (args, expected) in [
        (vec!["--service", "primary"], vec!["team", "global"]),
        (vec!["--service", "svc_a"], vec!["team", "global"]),
        (vec!["--service", "other"], vec!["fast", "global"]),
        (vec!["--exclude-service", "primary"], vec!["fast"]),
        (
            vec!["--service", "primary", "--provider", "copilot"],
            vec![],
        ),
    ] {
        let mut command = vec!["model-map", "list"];
        command.extend(args);
        let (output, _) = run(&command, vec![config.clone()]).await;
        assert_success(&output);
        let rules: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            rules
                .iter()
                .map(|r| r["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected,
            "{command:?}"
        );
    }
    for args in [
        &["model-map", "list", "--service", "unknown-input"][..],
        &["model-map", "test", "source", "--service", "unknown-input"],
        &[
            "model-map",
            "test",
            "source",
            "--service",
            "primary",
            "--provider",
            "copilot",
        ],
    ] {
        let (output, _) = run(args, vec![config.clone()]).await;
        assert!(!output.status.success(), "{args:?}");
        assert!(!stderr(&output).contains("unknown-input"));
    }
    let (output, _) = run_human(
        &["model-map", "test", "source", "--service", "svc_a"],
        vec![config.clone()],
    )
    .await;
    assert_success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("primary (svc_a)"));
    for (service, id, name, expected) in [
        ("primary", "svc_a", "primary", None),
        ("svc_b", "svc_b", "other", Some("fast")),
    ] {
        let (output, _) = run(
            &["model-map", "test", "source", "--service", service],
            vec![config.clone()],
        )
        .await;
        assert_success(&output);
        let route: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(route["matched_rule"], json!(expected));
        assert_eq!(route["service"], id);
        assert_eq!(route["service_name"], name);
    }
}

#[tokio::test]
async fn editing_resources_does_not_take_permission_changes_from_shell_defaults() {
    let initial = r#"
[[provider]]
id = "kiro"
kind = "kiro"
[[provider]]
id = "copilot"
kind = "copilot"
[[api_key]]
id = "ak_team"
name = "team"
key = "sk-test"
allowed_providers = ["kiro", "copilot"]
[[proxy_service]]
id = "svc_team"
name = "team"
host = "127.0.0.1"
port = 6201
api_key_ids = ["ak_team"]
allowed_providers = ["kiro", "copilot"]
default_provider = "kiro"
[[model_mapping]]
name = "team"
type = "alias"
source_models = ["fast"]
target_models = ["gpt-test"]
providers = ["kiro", "copilot"]
"#;
    for args in [
        &["service", "edit", "team", "--rename", "renamed"][..],
        &["apikey", "edit", "team", "--skip-user-agent-check", "true"][..],
        &["model-map", "edit", "team", "--priority", "10"][..],
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("config.toml");
        fs::write(&file, initial).unwrap();
        let (output, requests) = run_in_workspace_scoped(
            workspace.path(), args,
            vec![json!({"config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""}),
                 json!({"applied":true,"needs_restart":[]})],
            false, Some("copilot"),
        ).await;
        assert_success(&output);
        assert_eq!(requests.len(), 2);
        let config: Value = serde_json::to_value(
            toml::from_str::<toml::Value>(&fs::read_to_string(&file).unwrap()).unwrap(),
        )
        .unwrap();
        for (section, field) in [
            ("api_key", "allowed_providers"),
            ("proxy_service", "allowed_providers"),
            ("model_mapping", "providers"),
        ] {
            assert_eq!(
                config[section][0][field],
                json!(["kiro", "copilot"]),
                "{args:?}: {section}"
            );
        }
        assert_eq!(config["proxy_service"][0]["default_provider"], "kiro");
    }
}

#[tokio::test]
async fn management_id_collision_never_changes_or_removes_a_named_neighbor_in_cli() {
    use crosslane_core::config::{ApiKeyConfig, Config, ProxyServiceConfig};

    let initial = Config {
        api_key: [
            ("ak_shadow", "ak_target", 99.0),
            ("ak_target", "target-key", 12.0),
        ]
        .map(|(id, name, limit)| ApiKeyConfig {
            id: Some(id.into()),
            name: name.into(),
            key: format!("fixture-{id}"),
            credits_limit: Some(limit),
            ..ApiKeyConfig::default()
        })
        .to_vec(),
        proxy_service: [
            ("svc_shadow", "svc_target", 6201),
            ("svc_target", "target-service", 6202),
        ]
        .map(|(id, name, port)| ProxyServiceConfig {
            id: id.into(),
            name: name.into(),
            host: "127.0.0.1".into(),
            port,
            api_key_ids: vec!["ak_shadow".into()],
            ..ProxyServiceConfig::default()
        })
        .to_vec(),
        ..Config::default()
    };
    initial.validate().unwrap();
    for (operation, args) in [
        (
            "service-edit",
            vec![
                "service",
                "edit",
                "svc_target",
                "--skip-user-agent-check",
                "true",
            ],
        ),
        (
            "key-edit",
            vec![
                "apikey",
                "edit",
                "ak_target",
                "--skip-user-agent-check",
                "true",
            ],
        ),
        ("key-disable", vec!["apikey", "disable", "ak_target"]),
        (
            "key-limit",
            vec!["apikey", "limit", "ak_target", "--credits", "7"],
        ),
        (
            "key-clear-limit",
            vec!["apikey", "limit", "ak_target", "--clear"],
        ),
        ("key-remove", vec!["apikey", "rm", "ak_target", "--yes"]),
        (
            "service-bind-key",
            vec![
                "service",
                "edit",
                "svc_target",
                "--add-api-key",
                "ak_target",
            ],
        ),
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("config.toml");
        let mut before = initial.clone();
        if operation == "key-remove" {
            // Both keys are unbound, so validation cannot mask the old bug
            // where one deletion removed the ID owner and its named neighbor.
            before.proxy_service.clear();
        }
        fs::write(&file, toml::to_string(&before).unwrap()).unwrap();
        let (output, requests) = run_in_workspace_mode(workspace.path(), &args, vec![
            json!({"config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""}),
            json!({"applied":true,"needs_restart":[]}),
        ], false).await;
        assert_success(&output);
        assert_eq!(requests.len(), 2);
        let changed: Config = toml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(changed.api_key[0].id.as_deref(), Some("ak_shadow"));
        assert_eq!(changed.api_key[0].name, "ak_target");
        assert!(changed.api_key[0].enabled && !changed.api_key[0].skip_user_agent_check);
        assert_eq!(changed.api_key[0].credits_limit, Some(99.0));
        assert_eq!(changed.proxy_service.len(), before.proxy_service.len());
        if let Some(neighbor) = before.proxy_service.first() {
            assert_eq!(&changed.proxy_service[0], neighbor);
        }
        match operation {
            "service-edit" => assert!(changed.proxy_service[1].skip_user_agent_check),
            "key-edit" => assert!(changed.api_key[1].skip_user_agent_check),
            "key-disable" => assert!(!changed.api_key[1].enabled),
            "key-limit" => assert_eq!(changed.api_key[1].credits_limit, Some(7.0)),
            "key-clear-limit" => assert!(changed.api_key[1].credits_limit.is_none()),
            "key-remove" => assert_eq!(
                changed.api_key.len(),
                1,
                "deletion must remove exactly one selected key"
            ),
            _ => assert_eq!(
                changed.proxy_service[1].api_key_ids,
                ["ak_shadow", "ak_target"]
            ),
        }
    }
}

#[tokio::test]
async fn management_id_collision_keeps_cli_show_on_the_requested_id_and_preserves_name_aliases() {
    let keys =
        json!([{"id":"ak_shadow","name":"ak_target"},{"id":"ak_target","name":"target-key"}]);
    let services = json!({"services":[
        {"id":"svc_shadow","name":"svc_target","host":"127.0.0.1","port":6201,"enabled":true,"running":false,"created_at":0},
        {"id":"svc_target","name":"target-service","host":"127.0.0.1","port":6202,"enabled":true,"running":false,"created_at":0}
    ]});
    for (args, result, expected) in [
        (
            vec!["apikey", "show", "ak_target"],
            keys.clone(),
            "ak_target",
        ),
        (vec!["apikey", "show", "target-key"], keys, "ak_target"),
        (
            vec!["service", "show", "svc_target"],
            services.clone(),
            "svc_target",
        ),
        (
            vec!["service", "show", "target-service"],
            services,
            "svc_target",
        ),
    ] {
        let (output, _) = run(&args, vec![result]).await;
        assert_success(&output);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["id"], expected);
    }
}

#[tokio::test]
async fn management_id_collision_service_rename_returns_the_selected_stable_id() {
    use crosslane_core::config::{ApiKeyConfig, Config, ProxyServiceConfig};

    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let config = Config {
        api_key: vec![ApiKeyConfig {
            id: Some("ak_fixture".into()),
            name: "fixture".into(),
            key: "fixture-client-key".into(),
            ..ApiKeyConfig::default()
        }],
        proxy_service: [
            ("svc_shadow", "neighbor", 6201),
            ("svc_target", "target", 6202),
        ]
        .map(|(id, name, port)| ProxyServiceConfig {
            id: id.into(),
            name: name.into(),
            host: "127.0.0.1".into(),
            port,
            api_key_ids: vec!["ak_fixture".into()],
            ..ProxyServiceConfig::default()
        })
        .to_vec(),
        ..Config::default()
    };
    fs::write(&file, toml::to_string(&config).unwrap()).unwrap();
    let (output, requests) = run_in_workspace(workspace.path(),
        &["service", "edit", "target", "--rename", "svc_shadow"],
        vec![
            json!({"config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""}),
            json!({"applied":true,"needs_restart":[]}),
            json!({"services":[
                {"id":"svc_shadow","name":"neighbor","host":"127.0.0.1","port":6201,"enabled":true,"running":false,"created_at":0},
                {"id":"svc_target","name":"svc_shadow","host":"127.0.0.1","port":6202,"enabled":true,"running":false,"created_at":0}
            ]}),
        ]
    ).await;
    assert_success(&output);
    assert_eq!(requests.len(), 3);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result["id"], "svc_target",
        "rename result must retain the edited service's stable ID"
    );
    assert_eq!(result["name"], "svc_shadow");
    let saved: Config = toml::from_str(&fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(saved.proxy_service[0].name, "neighbor");
    assert_eq!(saved.proxy_service[1].name, "svc_shadow");
}

#[tokio::test]
async fn contradictory_provider_edits_and_multi_provider_tasks_fail_before_rpc() {
    for args in [
        &[
            "service",
            "edit",
            "team",
            "-p",
            "copilot",
            "--clear-providers",
        ][..],
        &[
            "-p",
            "copilot",
            "apikey",
            "edit",
            "team",
            "--clear-providers",
        ][..],
        &[
            "model-map",
            "edit",
            "team",
            "--clear-providers",
            "-p",
            "copilot",
        ][..],
        &["tasks", "run", "status_check", "-p", "copilot,kiro"][..],
    ] {
        let (output, requests) = run(args, vec![]).await;
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(requests.is_empty());
    }
}

#[tokio::test]
async fn aggregate_pool_reports_partial_discovery_in_text_and_json() {
    for json_output in [false, true] {
        let workspace = tempfile::tempdir().unwrap();
        let (output, _) = run_in_workspace_scoped(
            workspace.path(),
            &["pool", "-p", "all"],
            vec![json!({"accounts":[],"complete":false,"errors":{"work-cp":"unavailable"}})],
            json_output,
            None,
        )
        .await;
        assert!(!output.status.success());
        if json_output {
            let result: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["complete"], false);
            assert_eq!(result["errors"]["work-cp"], "unavailable");
        } else {
            assert!(stderr(&output).contains("work-cp: unavailable"));
        }
    }
}

#[tokio::test]
async fn disabled_models_cli_persists_global_rules_preserves_comments_and_enables_aliases() {
    for (command, input, expected) in [
        ("disable", "gpt-test", vec!["claude-sonnet-4.6", "gpt-test"]),
        ("enable", "sonnet4.6", vec![]),
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("config.toml");
        fs::write(&file, "# policy comment\n[models]\ndisabled = [\"claude-sonnet-4.6\"]\ncache_ttl_ms = 60000\n").unwrap();
        let (output, requests) = run_in_workspace(workspace.path(), &["model", command, input], vec![
            json!({"features":[crosslane_ipc::protocol::GLOBAL_MODEL_DISABLE_FEATURE]}),
            json!({"config_file":file,"accounts_file":"","daily_file":"","stats_file":"","admin_socket":""}),
            json!({"applied":true,"needs_restart":[]}),
        ]).await;
        assert_success(&output);
        assert_eq!(
            requests
                .iter()
                .map(|request| request.method.as_str())
                .collect::<Vec<_>>(),
            [
                method::V2_CAPABILITIES,
                method::CONFIG_PATH,
                method::CONFIG_RELOAD
            ]
        );
        let raw = fs::read_to_string(file).unwrap();
        assert!(raw.contains("# policy comment"));
        let config: crosslane_core::config::Config = toml::from_str(&raw).unwrap();
        assert_eq!(config.models.disabled, expected);
        assert_eq!(config.models.cache_ttl_ms, 60000);
    }
}

#[tokio::test]
async fn disabled_models_cli_rejects_old_daemons_without_mutating_configuration() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("config.toml");
    let raw = "[models]\ndisabled = []\n";
    fs::write(&file, raw).unwrap();
    let (output, requests) = run_in_workspace(
        workspace.path(),
        &["model", "disable", "gpt-test"],
        vec![json!({"features":[]})],
    )
    .await;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("不支持全局模型禁用"));
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, method::V2_CAPABILITIES);
    assert_eq!(fs::read_to_string(file).unwrap(), raw);
}

#[tokio::test]
async fn disabled_models_cli_list_marks_catalog_and_missing_entries() {
    let result = json!({"schema_version":2,"scope":{"provider":"all"},"models":[
        {"provider_id":"copilot","id":"gpt-test","display_name":"Test","protocols":[],"capabilities":{}}
    ],"disabled_models":["gpt-test","retired-model"],"errors":{},"complete":true});
    let (output, _) = run(&["model", "list"], vec![result.clone()]).await;
    assert_success(&output);
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["models"].as_array().unwrap().len(), 2);
    for model in body["models"].as_array().unwrap() {
        assert_eq!(model["disabled"], true);
        assert_eq!(model["available"], false);
    }
    let (output, _) = run_human(&["models", "list"], vec![result]).await;
    assert_success(&output);
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .matches("不可用（已禁用）")
            .count(),
        2
    );
}

async fn run_human(args: &[&str], results: Vec<Value>) -> (std::process::Output, Vec<Request>) {
    let workspace = tempfile::tempdir().expect("tempdir");
    run_in_workspace_mode(workspace.path(), args, results, false).await
}

async fn run_in_workspace(
    workspace: &Path,
    args: &[&str],
    results: Vec<Value>,
) -> (std::process::Output, Vec<Request>) {
    run_in_workspace_mode(workspace, args, results, true).await
}

async fn run_in_workspace_mode(
    workspace: &Path,
    args: &[&str],
    results: Vec<Value>,
    json_output: bool,
) -> (std::process::Output, Vec<Request>) {
    run_in_workspace_scoped(workspace, args, results, json_output, None).await
}

async fn run_in_workspace_scoped(
    workspace: &Path,
    args: &[&str],
    results: Vec<Value>,
    json_output: bool,
    provider: Option<&str>,
) -> (std::process::Output, Vec<Request>) {
    run_configured_cli(workspace, args, results, json_output, provider, None).await
}

async fn run_configured_cli(
    workspace: &Path,
    args: &[&str],
    results: Vec<Value>,
    json_output: bool,
    provider: Option<&str>,
    editor: Option<&str>,
) -> (std::process::Output, Vec<Request>) {
    let socket = workspace.join("admin.sock");
    let listener = UnixListener::bind(&socket).expect("bind mock admin socket");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for result in results {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("accept timeout")
                .expect("accept request");
            let (read, mut write) = stream.into_split();
            let line = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .expect("read request")
                .expect("request line");
            let request: Request = decode_line(&line).expect("decode request");
            write
                .write_all(
                    encode_line(&Response::ok(request.id, result))
                        .expect("encode response")
                        .as_bytes(),
                )
                .await
                .expect("write response");
            requests.push(request);
        }
        requests
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_crosslane"));
    if json_output {
        command.arg("--json");
    }
    command
        .current_dir(workspace)
        .arg("--socket")
        .arg(&socket)
        .args(args)
        .env_remove("CROSSLANE_ADMIN_SOCKET")
        .env_remove("CROSSLANE_WRAPPER_LOCAL_ONLY")
        .env_remove("CROSSLANE_PROVIDER");
    if let Some(provider) = provider {
        command.env("CROSSLANE_PROVIDER", provider);
    }
    if let Some(editor) = editor {
        command.env("VISUAL", editor);
    }
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .expect("CLI timeout")
        .expect("run CLI");
    let requests = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("mock server timeout")
        .expect("mock server task");
    (output, requests)
}

#[tokio::test]
async fn provider_environment_and_explicit_scope_reach_the_same_tag_rpc() {
    for (args, expected) in [
        (
            vec!["account", "tag", "acc_b85b28b7", "--add", "copilot-test"],
            "copilot",
        ),
        (
            vec![
                "--provider",
                "kiro",
                "account",
                "tag",
                "acc_test",
                "--add",
                "prod",
            ],
            "kiro",
        ),
        (
            vec![
                "account",
                "--provider",
                "kiro",
                "tag",
                "acc_test",
                "--add",
                "prod",
            ],
            "kiro",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (output, requests) = run_in_workspace_scoped(
            directory.path(),
            &args,
            vec![json!({"id":"acc_test","tags":["prod"]})],
            true,
            Some("copilot"),
        )
        .await;
        assert_success(&output);
        assert_eq!(requests[0].method, method::V2_ACCOUNT_TAG);
        assert_eq!(requests[0].params["provider"], expected);
    }
}

#[tokio::test]
async fn copilot_scope_cannot_execute_kiro_only_account_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_crosslane"))
        .args(["--provider", "copilot", "account", "overage", "disable"])
        .env_remove("CROSSLANE_PROVIDER")
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr(&output).contains("仅适用于 Kiro"));
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn run_with_secret_input(
    args: &[&str],
    input: &str,
    result: Value,
) -> (std::process::Output, Request) {
    let directory = tempfile::tempdir().unwrap();
    let (output, mut requests) =
        run_with_secret_input_in_workspace(directory.path(), args, input, vec![result], None).await;
    (output, requests.pop().unwrap())
}

async fn run_with_secret_input_in_workspace(
    workspace: &Path,
    args: &[&str],
    input: &str,
    results: Vec<Value>,
    provider: Option<&str>,
) -> (std::process::Output, Vec<Request>) {
    let socket = workspace.join("admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for result in results {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let raw = BufReader::new(read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let request: Request = decode_line(&raw).unwrap();
            write
                .write_all(
                    encode_line(&Response::ok(request.id, result))
                        .unwrap()
                        .as_bytes(),
                )
                .await
                .unwrap();
            requests.push(request);
        }
        requests
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_crosslane"));
    command
        .current_dir(workspace)
        .args(["--json", "--socket"])
        .arg(&socket)
        .args(args)
        .env_remove("CROSSLANE_ADMIN_SOCKET")
        .env_remove("CROSSLANE_PROVIDER")
        .env_remove("CROSSLANE_WRAPPER_LOCAL_ONLY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(provider) = provider {
        command.env("CROSSLANE_PROVIDER", provider);
    }
    let mut process = command.spawn().unwrap();
    let mut stdin = process.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).await.unwrap();
    stdin.shutdown().await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(5), process.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_success(&output);
    let requests = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    (output, requests)
}

#[tokio::test]
async fn dotenv_provider_reaches_auth_rpc_and_respects_override_precedence() {
    for (args, rpc, input) in [
        (
            &["account", "add", "--token-stdin"][..],
            method::V2_ACCOUNT_IMPORT_TOKEN,
            "synthetic-test-token\n",
        ),
        (
            &[
                "account",
                "login-code",
                "--task",
                "test-task",
                "--code-stdin",
            ][..],
            method::V2_LOGIN_SUBMIT_CODE,
            "123456\n",
        ),
    ] {
        for (shell_provider, explicit_provider, expected) in [
            (None, None, "dotenv-cp"),
            (Some("shell-cp"), None, "shell-cp"),
            (Some("shell-cp"), Some("flag-cp"), "flag-cp"),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            fs::write(
                workspace.path().join(".env"),
                "CROSSLANE_PROVIDER=dotenv-cp\n",
            )
            .unwrap();
            let mut args = args.to_vec();
            if let Some(provider) = explicit_provider {
                args.extend(["--provider", provider]);
            }
            let (output, requests) = run_with_secret_input_in_workspace(
                workspace.path(),
                &args,
                input,
                vec![json!({"ok":true})],
                shell_provider,
            )
            .await;
            assert_success(&output);
            let request = &requests[0];
            assert_eq!(request.method, rpc);
            assert_eq!(request.params["provider"], expected);
            let field = if rpc == method::V2_ACCOUNT_IMPORT_TOKEN {
                "token"
            } else {
                "code"
            };
            assert_eq!(request.params[field], input.trim());
            assert!(!String::from_utf8_lossy(&output.stdout).contains(input.trim()));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(input.trim()));
        }
    }
}

#[tokio::test]
async fn auth_commands_still_require_a_provider_after_loading_dotenv() {
    for args in [
        &["account", "add", "--token-stdin"][..],
        &[
            "account",
            "login-code",
            "--task",
            "test-task",
            "--code-stdin",
        ][..],
    ] {
        let (output, requests) = run(args, vec![]).await;
        assert_eq!(output.status.code(), Some(2));
        assert!(requests.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("需要 --provider <ID>"));
    }
}

#[tokio::test]
async fn remote_copilot_login_uses_the_instance_id_and_keeps_origin_credentials_separate() {
    let (output, request) = run_with_secret_input(
        &[
            "account",
            "add",
            "--provider",
            "github-copilot",
            "--auth",
            "device-flow",
            "--username",
            "developer_company",
            "--sso-username",
            "developer@example.com",
            "--password-stdin",
            "--capture-headers",
        ],
        "private-azure-password\n",
        json!({
            "id":"login_test","status":"authorized","account_id":"acc_test",
            "browser":{"mode":"headless","stage":"finished","message":"远端授权完成"}
        }),
    )
    .await;
    assert_success(&output);
    assert_eq!(request.method, method::V2_LOGIN_START);
    assert_eq!(request.params["provider"], "github-copilot");
    assert_eq!(request.params["auth"], "device-flow-headless");
    assert_eq!(
        request.params["browser"]["github_username"],
        "developer_company"
    );
    assert!(request.params["browser"].get("github_password").is_none());
    assert_eq!(
        request.params["browser"]["sso_password"],
        "private-azure-password"
    );
    assert_eq!(request.params["capture_headers"], true);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("private-azure-password"));
    assert!(!stderr.contains("private-azure-password"));
    assert!(stderr.contains("无需打开本地浏览器"));
    assert!(!stderr.contains("请在自己电脑"));
    let final_state: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(final_state["status"], "authorized");
}

#[tokio::test]
async fn copilot_csv_batch_uses_remote_browser_credentials_and_returns_one_json_result() {
    let (output, request) = run_with_secret_input(
        &["account", "add", "--provider", "github-copilot", "--batch", "-"],
        "github_username,sso_username,sso_password,label\ndeveloper_company,developer@example.com,private-azure-password,team\n",
        json!({"id":"login_test","status":"authorized","account_id":"acc_test"}),
    ).await;
    assert_success(&output);
    assert_eq!(request.method, method::V2_LOGIN_START);
    assert_eq!(request.params["auth"], "device-flow-headless");
    assert_eq!(request.params["provider"], "github-copilot");
    assert_eq!(
        request.params["browser"]["github_username"],
        "developer_company"
    );
    assert_eq!(
        request.params["browser"]["sso_password"],
        "private-azure-password"
    );
    assert_eq!(request.params["label"], "team");
    assert!(request.params["browser"].get("github_password").is_none());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-azure-password"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-azure-password"));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(result["complete"], true);
}

#[tokio::test]
async fn remote_copilot_mfa_code_stays_out_of_command_arguments_and_output() {
    let (output, request) = run_with_secret_input(
        &[
            "account",
            "login-code",
            "--provider",
            "github-copilot",
            "--task",
            "login_test",
            "--code-stdin",
        ],
        "123456\n",
        json!({"submitted":true}),
    )
    .await;
    assert_success(&output);
    assert_eq!(request.method, method::V2_LOGIN_SUBMIT_CODE);
    assert_eq!(request.params["code"], "123456");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("123456"));
}

#[tokio::test]
async fn explicit_list_actions_use_the_existing_methods() {
    let (tasks, requests) = run(&["tasks", "list"], vec![json!([])]).await;
    assert_success(&tasks);
    assert_eq!(requests[0].method, method::TASKS);
    assert_eq!(requests[0].params, json!({}));

    let (models, requests) = run(
        &["models", "list", "--refresh"],
        vec![json!({
            "schema_version": 2,
            "scope": {"provider": "all"},
            "models": [],
            "errors": {},
            "complete": true
        })],
    )
    .await;
    assert_success(&models);
    assert_eq!(requests[0].method, method::V2_MODELS);
    assert_eq!(
        requests[0].params,
        json!({"provider": "all", "provider_kind": null, "refresh": true})
    );
}

#[tokio::test]
async fn account_list_sends_a_boolean_enabled_filter() {
    let (output, requests) = run(
        &["account", "list"],
        vec![json!({
            "schema_version": 2,
            "scope": {"provider": "all"},
            "accounts": [],
            "errors": {},
            "complete": true
        })],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].method, method::V2_ACCOUNT_LIST);
    assert_eq!(requests[0].params["enabled_only"], false);
}

#[tokio::test]
async fn copilot_account_list_projects_legacy_daemon_data_for_json_and_humans() {
    let account = json!({
        "provider_id":"work-cp","provider_kind":"copilot","id":"acc_business",
        "display_name":"business-fixture","enabled":true,"health":"available","auth_state":"ready",
        "details":{"info":{"plan":"business","token_based_billing":true,
            "quota_snapshots":{"premium_interactions":{"unlimited":true,
                "entitlement":0,"remaining":0,"quota_remaining":0,
                "percent_remaining":100,"credits_used":1}}},
            "local_aiu_usage":{"total_nano_aiu":83_000_000}}
    });
    for json_output in [true, false] {
        let workspace = tempfile::tempdir().unwrap();
        let (output, requests) = run_in_workspace_scoped(
            workspace.path(),
            &["account", "list"],
            vec![json!({
                "schema_version":2,"scope":{"provider":"work-cp"},
                "accounts":[account.clone()],"complete":true
            })],
            json_output,
            Some("work-cp"),
        )
        .await;
        assert_success(&output);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, method::V2_ACCOUNT_LIST);
        let text = String::from_utf8(output.stdout).unwrap();
        if json_output {
            let output: Value = serde_json::from_str(&text).unwrap();
            let details = &output["accounts"][0]["details"];
            assert_eq!(details["info"], account["details"]["info"]);
            assert_eq!(details["quota_summary"]["used"], 1.0);
            assert_eq!(details["quota_summary"]["unit"], "ai_credits");
            assert!(details["quota_summary"]["total"].is_null());
            assert!(details["quota_summary"]["remaining"].is_null());
            assert!(details["quota_summary"]["percent_remaining"].is_null());
            assert_eq!(details["local_aiu_usage"]["total_nano_aiu"], 83_000_000);
        } else {
            assert!(text.contains("总额/余额未知"), "{text}");
            assert!(text.contains("上游月用量(credits_used)"), "{text}");
            assert!(text.contains("0.083"), "{text}");
            assert!(!text.contains("剩余 100%"), "{text}");
            assert!(!text.contains("0/0"), "{text}");
        }
    }
}

#[tokio::test]
async fn account_overage_enable_updates_config_and_uses_the_minimal_rpc_sequence() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_file = workspace.path().join("config.toml");
    fs::write(
        &config_file,
        "# keep this comment\n[pool]\nenable_overage = false\nmax_overage_credits_per_account = 250.0\n",
    )
    .expect("write config");
    let mut effective = crosslane_core::config::Config::default();
    effective.pool.enable_overage = true;
    effective.pool.max_overage_credits_per_account = Some(500.0);
    let path = config_file.to_string_lossy().into_owned();
    let (output, requests) = run_in_workspace(
        workspace.path(),
        &[
            "account",
            "overage",
            "enable",
            "--max-credits",
            "500",
            "--no-refresh",
        ],
        vec![
            json!({
                "config_file": path,
                "accounts_file": workspace.path().join("accounts.json"),
                "daily_file": workspace.path().join("daily.json"),
                "stats_file": workspace.path().join("stats.json"),
                "admin_socket": workspace.path().join("admin.sock")
            }),
            json!({"applied": true, "needs_restart": []}),
            json!({
                "path": config_file,
                "raw": "",
                "effective_json": serde_json::to_value(effective).expect("effective config")
            }),
            json!({
                "schema_version": 2,
                "scope": {"provider": "kiro"},
                "accounts": [],
                "errors": {},
                "complete": true
            }),
        ],
    )
    .await;
    assert_success(&output);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        [
            method::CONFIG_PATH,
            method::CONFIG_RELOAD,
            method::CONFIG_SHOW,
            method::V2_ACCOUNT_LIST
        ]
    );
    assert_eq!(requests[3].params["enabled_only"], false);
    let saved = fs::read_to_string(&config_file).expect("read updated config");
    assert!(saved.contains("# keep this comment"));
    let parsed: crosslane_core::config::Config =
        toml::from_str(&saved).expect("parse updated config");
    assert!(parsed.pool.enable_overage);
    assert_eq!(parsed.pool.max_overage_credits_per_account, Some(500.0));
    let output: Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(output["action"], "enabled");
    assert_eq!(output["enabled"], true);
}

#[tokio::test]
async fn account_overage_refresh_reports_raw_machine_values() {
    let mut effective = crosslane_core::config::Config::default();
    effective.pool.enable_overage = true;
    effective.pool.max_overage_credits_per_account = Some(500.0);
    let (output, requests) = run(
        &["account", "overage", "show", "--refresh"],
        vec![
            json!({"name": "status_check", "result": "ok: 1 healthy, 0 failed"}),
            json!({
                "path": "/tmp/config.toml",
                "raw": "",
                "effective_json": serde_json::to_value(effective).expect("effective config")
            }),
            json!({
                "schema_version": 2,
                "scope": {"provider": "kiro"},
                "accounts": [{
                    "provider_id": "kiro",
                    "provider_kind": "kiro",
                    "id": "acc_00000001",
                    "display_name": "a@example.com",
                    "email": "a@example.com",
                    "label": null,
                    "enabled": true,
                    "health": "available",
                    "auth_state": "ready",
                    "tags": ["prod"],
                    "quota_current": 10000.01,
                    "quota_limit": 10500.0,
                    "quota_unit": "kiro_credits",
                    "supported_models": [],
                    "details": {
                        "overage_enabled": true,
                        "max_overage_credits_per_account": 500.0,
                        "effective_overage_cap": 500.0,
                        "kiro_overage_cap": 10000.0,
                        "kiro_overage_total_limit": 20000.0
                    }
                }],
                "errors": {},
                "complete": true
            }),
        ],
    )
    .await;
    assert_success(&output);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        [
            method::TASK_RUN,
            method::CONFIG_SHOW,
            method::V2_ACCOUNT_LIST
        ]
    );
    assert_eq!(
        requests[0].params,
        json!({"name": "status_check", "provider": null})
    );
    let output: Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(output["refresh"]["ok"], true);
    assert_eq!(output["accounts"][0]["health"], "available");
    assert_eq!(output["accounts"][0]["current"], 10000.01);
    assert_eq!(output["accounts"][0]["proxy_total"], 10500.0);
    assert_eq!(output["accounts"][0]["kiro_total"], 20000.0);
    assert_eq!(output["accounts"][0]["effective_overage"], 500.0);
    assert_eq!(output["accounts"][0]["kiro_overage"], 10000.0);
}

#[tokio::test]
async fn explicit_log_action_preserves_the_existing_query_parameters() {
    let (output, requests) = run(
        &[
            "logs",
            "show",
            "--tail",
            "25",
            "--level",
            "error",
            "--account",
            "alice@example.com",
        ],
        vec![json!({"entries": []})],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].method, method::LOGS);
    assert_eq!(
        requests[0].params,
        json!({
            "after_request_id": null,
            "tail": 25,
            "wait_ms": 0,
            "level": "error",
            "account": "alice@example.com",
            "provider": null
        })
    );

    let (output, requests) = run(
        &["logs", "show", "--level", "info"],
        vec![json!({"entries": []})],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].params["level"], Value::Null);

    let (output, _) = run_human(
        &["logs", "show"],
        vec![json!({"entries": [{
            "timestamp": 1,
            "status": 400,
            "duration_ms": 1,
            "path": "/v1/messages",
            "trace_id": "trace_client_error",
            "request_id": "req_client_error",
            "user_agent": "claude-cli/2.1.260 (external, test)"
        }]})],
    )
    .await;
    assert_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("user_agent=claude-cli/2.1.260 (external, test)"),
        "{stdout}"
    );
}

#[tokio::test]
async fn stats_group_is_normalized_to_the_daemon_contract() {
    let (output, requests) = run(&["stats", "--detail", "--by", "apikey"], vec![json!({})]).await;
    assert_success(&output);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, method::STATS);
    assert_eq!(requests[0].params["by"], "apikey");
    assert_eq!(requests[0].params["detail"], true);
}

#[tokio::test]
async fn diagnose_all_preserves_the_two_step_diagnosis_parameters() {
    let (output, requests) = run(
        &[
            "diagnose",
            "all",
            "--region",
            "us-west-2",
            "--timeout",
            "30s",
            "--concurrency",
            "4",
        ],
        vec![json!({"reachable": true}), json!({"healthy": true})],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].method, method::DIAGNOSE_ENDPOINTS);
    assert_eq!(requests[0].params, json!({"region": "us-west-2"}));
    assert_eq!(requests[1].method, method::DIAGNOSE_ACCOUNT);
    assert_eq!(
        requests[1].params,
        json!({"all": true, "timeout_secs": 30, "concurrency": 4})
    );
}

#[tokio::test]
async fn service_create_sends_multiple_account_tags_as_one_array() {
    let (output, requests) = run(
        &[
            "service",
            "create",
            "--name",
            "team",
            "--account-tag",
            "xx1",
            "xx2",
        ],
        vec![json!({
            "service": {
                "id": "svc_team",
                "name": "team",
                "host": "127.0.0.1",
                "port": 5581,
                "enabled": true,
                "running": true,
                "api_key_ids": ["ak_team"],
                "account_tags": ["xx1", "xx2"],
                "account_ids": [],
                "excluded_account_ids": [],
                "created_at": 1
            },
            "api_key": {"id": "ak_team", "name": "team-default", "key": "sk-test"}
        })],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, method::SERVICE_CREATE);
    assert_eq!(requests[0].params["account_tag"], json!(["xx1", "xx2"]));
}

#[tokio::test]
async fn destructive_account_command_supports_yes_and_json_cancellation() {
    let (removed, requests) = run(
        &["account", "rm", "acc_00000001", "--yes"],
        vec![json!({"id": "acc_00000001", "removed": true})],
    )
    .await;
    assert_success(&removed);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, method::V2_ACCOUNT_REMOVE);
    assert_eq!(requests[0].params["id"], "acc_00000001");
    assert_eq!(requests[0].params["force"], false);

    let (cancelled, requests) = run(&["account", "rm", "acc_00000001"], vec![]).await;
    assert_success(&cancelled);
    assert!(requests.is_empty());
    let cancelled: Value = serde_json::from_slice(&cancelled.stdout).expect("JSON cancellation");
    assert_eq!(cancelled["removed"], false);
    assert_eq!(cancelled["cancelled"], true);
}

#[tokio::test]
async fn batch_account_remove_emits_one_json_document() {
    let (output, requests) = run(
        &["account", "rm", "acc_00000001", "acc_00000002", "--yes"],
        vec![
            json!({"id": "acc_00000001", "removed": true}),
            json!({"id": "acc_00000002", "removed": true}),
        ],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests.len(), 2);
    let output: Value = serde_json::from_slice(&output.stdout).expect("single JSON document");
    assert_eq!(output["results"].as_array().map(Vec::len), Some(2));
    assert_eq!(output["errors"].as_array().map(Vec::len), Some(0));
    assert_eq!(output["complete"], true);
}

#[tokio::test]
async fn force_account_remove_reaches_every_account_and_still_requires_confirmation() {
    for ids in [vec!["acc_00000001"], vec!["acc_00000001", "acc_00000002"]] {
        let mut args = vec!["account", "rm"];
        args.extend(ids.iter().copied());
        args.extend(["--provider", "kiro", "--force", "--yes"]);
        let (output, requests) =
            run(&args, ids.iter().map(|id| json!({"removed":id})).collect()).await;
        assert_success(&output);
        assert_eq!(requests.len(), ids.len());
        for (request, id) in requests.iter().zip(ids) {
            assert_eq!(request.method, method::V2_ACCOUNT_REMOVE);
            assert_eq!(
                request.params,
                json!({"id":id,"provider":"kiro","force":true})
            );
        }
    }
    let (output, requests) = run(&["account", "delete", "acc_00000001", "--force"], vec![]).await;
    assert_success(&output);
    assert!(requests.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["cancelled"], true);
}

#[tokio::test]
async fn edit_commands_reject_empty_changes_without_rpc_calls() {
    for args in [
        &["provider", "edit", "kiro"][..],
        &["service", "edit", "main"][..],
        &["apikey", "edit", "ci"][..],
        &["alert", "edit", "ops"][..],
        &["model-map", "edit", "low-credit"][..],
    ] {
        let (output, requests) = run(args, vec![]).await;
        assert!(!output.status.success(), "{args:?}");
        assert!(requests.is_empty(), "{args:?}");
        assert!(stderr(&output).contains("没有指定修改项"), "{args:?}");
    }
    for resource in ["service", "apikey", "model-map"] {
        let workspace = tempfile::tempdir().unwrap();
        let (output, requests) = run_in_workspace_scoped(
            workspace.path(),
            &[resource, "edit", "team"],
            vec![],
            true,
            Some("copilot"),
        )
        .await;
        assert!(!output.status.success());
        assert!(requests.is_empty());
        assert!(
            stderr(&output).contains("没有指定修改项"),
            "{resource}: {}",
            stderr(&output)
        );
    }
}

#[tokio::test]
async fn diagnose_all_honors_human_output_mode() {
    let (output, requests) = run_human(
        &["diagnose", "all"],
        vec![json!({"reachable": true}), json!({"healthy": true})],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests.len(), 2);
    let text = String::from_utf8(output.stdout).expect("UTF-8 output");
    assert!(text.contains("端点诊断"), "{text}");
    assert!(text.contains("账号诊断"), "{text}");
    assert!(serde_json::from_str::<Value>(&text).is_err());
}

#[tokio::test]
async fn config_mutations_restore_the_original_file_on_reload_rpc_errors() {
    let workspace = tempfile::tempdir().unwrap();
    let config = workspace.path().join("config.toml");
    let original = "# keep this comment and exact layout\n[server]\nport=5580\n";
    fs::write(&config, original).unwrap();
    let (output, requests) = run_in_workspace(workspace.path(), &[
        "alert", "add", "--name", "robot", "--platform", "feishu",
        "--webhook-url", "https://example.com/hook", "--event","token-refresh-failed",
    ], vec![
        json!({"config_file":config, "accounts_file":"","daily_file":"","stats_file":"","admin_socket":""}),
        Value::Null, // missing RPC response data, no applied flag
        json!({"applied":true}),
    ]).await;
    assert!(!output.status.success());
    assert_eq!(requests[2].method, method::CONFIG_RELOAD);
    assert!(
        stderr(&output).contains("磁盘文件已回滚"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fs::read_to_string(config).unwrap(), original);
}

#[tokio::test]
async fn alert_feishu_sign_can_be_added_rotated_and_cleared() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_file = workspace.path().join("config.toml");
    fs::write(&config_file, "").expect("write initial config");
    let responses = vec![
        json!({
            "config_file": config_file,
            "accounts_file": workspace.path().join("accounts.json"),
            "daily_file": workspace.path().join("daily.json"),
            "stats_file": workspace.path().join("stats.json"),
            "admin_socket": workspace.path().join("admin.sock")
        }),
        json!({"applied": true, "needs_restart": []}),
    ];
    let cases: [(&[&str], Option<&str>); 3] = [
        (
            &[
                "alert",
                "add",
                "--name",
                "feishu-ops",
                "--platform",
                "feishu",
                "--webhook-url",
                "https://example.com/hook",
                "--event",
                "token-refresh-failed",
                "--feishu-sign",
                "fixture-feishu-initial",
            ],
            Some("fixture-feishu-initial"),
        ),
        (
            &[
                "alert",
                "edit",
                "feishu-ops",
                "--feishu-sign",
                "fixture-feishu-rotated",
            ],
            Some("fixture-feishu-rotated"),
        ),
        (
            &["alert", "edit", "feishu-ops", "--clear-feishu-sign"],
            None,
        ),
    ];

    for (args, expected) in cases {
        let (output, requests) = run_in_workspace(workspace.path(), args, responses.clone()).await;
        fs::remove_file(workspace.path().join("admin.sock")).expect("remove mock admin socket");
        assert_success(&output);
        assert_eq!(requests[1].method, method::CONFIG_RELOAD);
        let config: crosslane_core::config::Config =
            toml::from_str(&fs::read_to_string(&config_file).unwrap()).unwrap();
        assert_eq!(config.webhook[0].feishu_sign.as_deref(), expected);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture-feishu-"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture-feishu-"));
    }
}

#[tokio::test]
async fn config_mutation_commands_honor_json_output() {
    let alert_workspace = tempfile::tempdir().expect("tempdir");
    let alert_config = alert_workspace.path().join("config.toml");
    fs::write(&alert_config, "").expect("write alert config");
    let (alert, requests) = run_in_workspace(
        alert_workspace.path(),
        &[
            "alert",
            "add",
            "--name",
            "ops",
            "--platform",
            "dingtalk",
            "--webhook-url",
            "https://example.com/hook",
            "--event",
            "token-refresh-failed",
        ],
        vec![
            json!({
                "config_file": alert_config,
                "accounts_file": alert_workspace.path().join("accounts.json"),
                "daily_file": alert_workspace.path().join("daily.json"),
                "stats_file": alert_workspace.path().join("stats.json"),
                "admin_socket": alert_workspace.path().join("admin.sock")
            }),
            json!({"applied": true, "needs_restart": []}),
        ],
    )
    .await;
    assert_success(&alert);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        [method::CONFIG_PATH, method::CONFIG_RELOAD]
    );
    let alert: Value = serde_json::from_slice(&alert.stdout).expect("alert JSON");
    assert_eq!(alert, json!({"name": "ops", "created": true}));

    let map_workspace = tempfile::tempdir().expect("tempdir");
    let map_config = map_workspace.path().join("config.toml");
    fs::write(&map_config, "").expect("write model map config");
    let (mapping, requests) = run_in_workspace(
        map_workspace.path(),
        &[
            "model-map",
            "add",
            "--name",
            "low-credit",
            "--source",
            "claude-opus-*",
            "--target",
            "claude-sonnet-4",
        ],
        vec![
            json!({
                "config_file": map_config,
                "accounts_file": map_workspace.path().join("accounts.json"),
                "daily_file": map_workspace.path().join("daily.json"),
                "stats_file": map_workspace.path().join("stats.json"),
                "admin_socket": map_workspace.path().join("admin.sock")
            }),
            json!({"applied": true, "needs_restart": []}),
        ],
    )
    .await;
    assert_success(&mapping);
    assert_eq!(
        requests
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        [method::CONFIG_PATH, method::CONFIG_RELOAD]
    );
    let mapping: Value = serde_json::from_slice(&mapping.stdout).expect("model map JSON");
    assert_eq!(mapping, json!({"name": "low-credit", "created": true}));
}

#[tokio::test]
async fn account_list_counts_filtered_accounts_by_instance_plan_and_auth() {
    let listing = json!({
        "schema_version": 2, "scope": {"provider":"all"}, "complete":true,
        "provider_kinds":{"kiro":"kiro","team-a":"copilot","team-b":"copilot","unused":"copilot"},
        "accounts":[
            {"provider_id":"kiro","provider_kind":"kiro","id":"a","display_name":"a","enabled":true,"health":"available","auth_state":"ready",
                "details":{"subscription":"Power","auth_method":"idc","claude_status":"claude"}},
            {"provider_id":"kiro","provider_kind":"kiro","id":"b","display_name":"b","enabled":true,"health":"available","auth_state":"ready",
                "details":{"subscription":"Free","auth_method":"social","claude_status":"pending"}},
            {"provider_id":"kiro","provider_kind":"kiro","id":"c","display_name":"c","enabled":true,"health":"available","auth_state":"ready",
                "details":{"auth_method":"api_key"}},
            {"provider_id":"team-a","provider_kind":"copilot","id":"d","display_name":"d","enabled":true,"health":"available","auth_state":"ready",
                "details":{"info":{"plan":"business"}}},
            {"provider_id":"team-b","provider_kind":"copilot","id":"e","display_name":"e","enabled":true,"health":"available","auth_state":"ready",
                "details":{"info":{"sku":"pro"}}}
        ]
    });
    let args = ["account", "list", "--tag", "ops", "--enabled-only"];
    let (output, requests) = run(&args, vec![listing.clone()]).await;
    assert_success(&output);
    assert_eq!(requests[0].params["tag"], "ops");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["summary"]["total"], 5);
    assert_eq!(
        result["summary"]["by_provider_kind"],
        json!({"kiro":3,"copilot":2})
    );
    let counts = &result["summary"]["providers"];
    assert_eq!(counts["unused"]["total"], 0);
    assert_eq!(counts["kiro"]["total"], 3);
    assert_eq!(
        counts["kiro"]["by_plan"],
        json!({"Free":1,"Power":1,"unknown":1})
    );
    assert_eq!(
        counts["kiro"]["by_auth_method"],
        json!({"idc":1,"social":1,"api_key":1})
    );
    assert_eq!(
        counts["kiro"]["by_claude_status"],
        json!({"claude":1,"pending":1,"unknown":1})
    );
    assert!(counts["team-a"].get("by_claude_status").is_none());
    assert_eq!(counts["team-a"]["by_plan"], json!({"business":1}));
    assert_eq!(counts["team-b"]["by_plan"], json!({"pro":1}));
    let (output, _) = run_human(&args, vec![listing]).await;
    assert_success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("账号统计（共 5 个）")
            && text.contains("Claude  有 1、待确认 1、未知 1")
            && text.contains("Power 1")
            && text.contains("api_key 1"),
        "{text}"
    );
}

#[tokio::test]
async fn account_plan_summary_uses_subscription_kind_independently_of_title() {
    let listing = json!({
        "schema_version":2,"scope":{"provider":"kiro"},"complete":true,
        "accounts":(["Kiro Pro+", "ProPlus"].map(|title| json!({
            "id":title,"provider_id":"kiro","provider_kind":"kiro","display_name":title,
            "enabled":true,"health":"available","auth_state":"ready",
            "details":{"subscription":title,"subscription_kind":"pro_plus","auth_method":"idc"}
        })))
    });
    let args = ["account", "list"];
    let (output, _) = run(&args, vec![listing.clone()]).await;
    assert_success(&output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result["summary"]["providers"]["kiro"]["by_plan"],
        json!({"pro_plus":2})
    );
    let (output, _) = run_human(&args, vec![listing]).await;
    assert_success(&output);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("Kiro Pro+ 2") && text.contains("ProPlus"),
        "{text}"
    );
}

#[tokio::test]
async fn model_list_accounts_groups_exact_sets_and_distinguishes_unknown_from_empty() {
    let account = |id: &str, models: &[&str], source: &str| {
        json!({
            "provider_id":"team-a", "provider_kind":"copilot","id":id,"display_name":id,
            "enabled":true,"health":"available","auth_state":"ready",
            "supported_models":models,"details":{"model_source":source}
        })
    };
    let listing = json!({
        "schema_version":2,"scope":{"provider":"team-a"},"complete":true,
        "accounts":[
            account("one", &["model-b","model-a","model-b"], "upstream"),
            account("two", &["model-a","model-b"], "stale"),
            account("three", &["model-x","model-a"], "upstream"),
            account("four", &[], "upstream"),
            account("five", &[], "unknown")
        ]
    });
    let (output, requests) = run(
        &[
            "model",
            "list",
            "accounts",
            "--provider",
            "team-a",
            "--provider-kind",
            "copilot",
            "--refresh",
        ],
        vec![listing.clone()],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].method, method::V2_ACCOUNT_LIST);
    assert_eq!(
        requests[0].params,
        json!({"provider":"team-a","provider_kind":"copilot","model_view":true,"refresh_models":true})
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let groups = result["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0]["models"], json!(["model-a", "model-b"]));
    assert_eq!(groups[0]["model_count"], 2);
    assert_eq!(groups[0]["account_count"], 2);
    assert_eq!(groups[0]["accounts"][1]["id"], "two");
    assert!(groups
        .iter()
        .any(|g| g["models"] == json!(["model-a", "model-x"])));
    assert!(groups
        .iter()
        .any(|g| g["model_count"] == 0 && g["models"] == json!([])));
    assert!(groups.last().unwrap()["model_count"].is_null());
    let (output, requests) = run_human(
        &["--provider", "team-a", "models", "list", "account"],
        vec![listing],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests[0].params["provider"], "team-a");
    assert_eq!(requests[0].params["refresh_models"], false);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.matches("model-b").count(), 1, "{text}");
    assert!(
        text.contains("team-a/two") && text.contains("模型未知") && text.contains("0 个模型"),
        "{text}"
    );
}

#[path = "cli_actions/scheduling.rs"]
mod scheduling;

#[tokio::test]
async fn account_refresh_scopes_status_and_keeps_old_single_token_shape() {
    let (output, requests) = run(
        &[
            "account",
            "refresh",
            "a",
            "user@example.com",
            "--status-only",
            "--concurrency",
            "2",
        ],
        vec![json!({"results":[],"errors":[],"complete":true,"succeeded":2})],
    )
    .await;
    assert_success(&output);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, method::V2_ACCOUNT_REFRESH_BATCH);
    assert_eq!(
        requests[0].params,
        json!({"provider":"kiro","ids":["a","user@example.com"],"all":false,"status_only":true,"concurrency":2})
    );

    let (output, requests)=run(&["account","refresh","--provider","kiro","--all"],
        vec![json!({"results":[[{"ok":true}]],"errors":["kiro/b: failed"],"complete":false,"succeeded":1})]).await;
    assert!(!output.status.success());
    assert_eq!(requests[0].method, method::V2_ACCOUNT_REFRESH_BATCH);
    assert_eq!(requests[0].params["all"], true);
    assert_eq!(requests[0].params["status_only"], false);
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["succeeded"],
        1
    );

    for (success, row) in [
        (true, json!({"ok":true,"persisted":true})),
        (false, json!({"ok":false,"error":"failed"})),
        (false, json!({"ok":true,"persisted":false})),
    ] {
        let (output, requests) = run(&["account", "refresh", "a"], vec![json!([row])]).await;
        assert_eq!(output.status.success(), success);
        assert_eq!(requests[0].method, method::V2_ACCOUNT_REFRESH);
        assert_eq!(requests[0].params, json!({"id":"a","provider":null}));
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!([row])
        );
    }
}

#[tokio::test]
async fn invalid_refresh_arguments_do_not_send_a_token_rpc() {
    for args in [
        &["account", "refresh", "a", "--all"][..],
        &["account", "refresh", "a", "--concurrency", "0"][..],
        &["account", "refresh", "--all", "--concurrency", "9"][..],
        &[
            "account",
            "refresh",
            "--all",
            "--status-only",
            "-p",
            "copilot",
        ][..],
    ] {
        let (output, requests) = run(args, vec![]).await;
        assert!(!output.status.success(), "{args:?}");
        assert!(requests.is_empty());
    }
}
