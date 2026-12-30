//! Send a real SIGINT to the CLI while a mock daemon holds Kiro logins open.
#![cfg(unix)]

use std::{fs, process::Stdio, time::Duration};

use crosslane_ipc::protocol::{decode_line, encode_line, method, Request, Response, RpcError};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;

fn batch(args: &[&str]) -> (TempDir, UnixListener, Child) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::write(
        dir.path().join("accounts.csv"),
        "email,password\na@example.invalid,fixture-a\nb@example.invalid,fixture-b\nc@example.invalid,fixture-c\n",
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_crosslane"))
        .current_dir(dir.path())
        .args(["--json", "--socket"])
        .arg(socket)
        .arg("account")
        .args(args)
        .args(["--batch", "accounts.csv"])
        .env_remove("CROSSLANE_PROVIDER")
        .env_remove("CROSSLANE_WRAPPER_BATCH_STDIN")
        .env_remove("CROSSLANE_WRAPPER_LOCAL_ONLY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    (dir, listener, child)
}

async fn accept(listener: &UnixListener, method: &str) -> (Request, UnixStream) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut line = String::new();
    BufReader::new(&mut stream)
        .read_line(&mut line)
        .await
        .unwrap();
    let request: Request = decode_line(&line).unwrap();
    assert_eq!(request.method, method);
    (request, stream)
}

async fn reply(stream: &mut UnixStream, response: Response) {
    stream
        .write_all(encode_line(&response).unwrap().as_bytes())
        .await
        .unwrap();
}

fn interrupt(child: &Child) {
    let pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
    // SAFETY: target only this test's unreaped CLI child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
}

async fn stopped(listener: &UnixListener, child: Child, skipped: usize) -> (Value, String) {
    let output = tokio::select! {
        biased;
        _ = listener.accept() => panic!("unexpected login request after SIGINT"),
        output = child.wait_with_output() => output.unwrap(),
    };
    assert!(!output.status.success());
    assert!(output.status.code().is_some(), "CLI died from a signal");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["cancelled"], true);
    assert_eq!(result["complete"], false);
    assert_eq!(result["skipped"], skipped);
    assert!(!format!("{output:?}").contains("fixture-"));
    (result, String::from_utf8(output.stderr).unwrap())
}

fn assert_cancelled((result, progress): (Value, String)) {
    assert_eq!(result["accounts"], json!([]));
    assert_eq!(result["errors"], json!([]));
    assert!(progress.contains("登录已取消"));
    assert!(!progress.contains("登录失败"));
    assert!(!progress.contains("添加失败"));
}

async fn device_start(listener: &UnixListener) -> (Request, UnixStream) {
    let (caps, mut stream) = accept(listener, method::V2_CAPABILITIES).await;
    reply(
        &mut stream,
        Response::ok(caps.id, json!({"kiro_headless_device_flow":true})),
    )
    .await;
    let (start, owner) = accept(listener, method::V2_LOGIN_START).await;
    assert!(start.cancel_on_disconnect);
    assert_eq!(start.params["email"], "a@example.invalid");
    (start, owner)
}

#[tokio::test]
async fn device_interrupt_before_task_id_cancels_the_start_request() {
    timeout(Duration::from_secs(10), async {
        let (_dir, listener, child) = batch(&["add", "-p", "kiro", "--auth", "device-flow"]);
        let (start, mut owner) = device_start(&listener).await;
        interrupt(&child);
        assert_eq!(owner.read(&mut [0]).await.unwrap(), 0);
        reply(
            &mut owner,
            Response::err(start.id, RpcError::login_cancelled()),
        )
        .await;
        assert_cancelled(stopped(&listener, child, 2).await);
    })
    .await
    .expect("SIGINT did not cancel device setup");
}

async fn interrupt_device(status_before: &str, acknowledgement: Option<Value>) -> (Value, String) {
    timeout(Duration::from_secs(10), async {
        let (_dir, listener, mut child) = batch(&["add", "-p", "kiro", "--auth", "device-flow"]);
        let (start, mut owner) = device_start(&listener).await;
        reply(
            &mut owner,
            Response::ok(start.id, json!({"id":"device-1","status":"pending"})),
        )
        .await;

        let (status, mut stream) = tokio::select! {
            biased;
            _ = owner.read_u8() => panic!("CLI dropped login ownership before polling"),
            rpc = accept(&listener, method::V2_LOGIN_STATUS) => rpc,
        };
        reply(
            &mut stream,
            Response::ok(status.id, json!({"status":status_before})),
        )
        .await;
        interrupt(&child);
        let (cancel, mut stream) = accept(&listener, method::V2_LOGIN_CANCEL).await;
        assert_eq!(
            cancel.params,
            json!({"provider":"kiro","task_id":"device-1"})
        );
        assert!(child.try_wait().unwrap().is_none());
        if let Some(result) = acknowledgement {
            reply(&mut stream, Response::ok(cancel.id, result)).await;
        }
        drop(stream);
        stopped(&listener, child, 2).await
    })
    .await
    .expect("device login did not stop after SIGINT")
}

#[tokio::test]
async fn device_interrupt_cancels_owned_login_and_stops_the_batch() {
    assert_cancelled(interrupt_device("pending", Some(json!({"status":"cancelled"}))).await);
}

#[tokio::test]
async fn device_interrupt_preserves_commit_failure() {
    let (result, progress) = interrupt_device(
        "saving",
        Some(json!({
            "status":"failed", "error":"account storage unavailable"
        })),
    )
    .await;
    assert_eq!(result["accounts"], json!([]));
    assert!(result["errors"][0]
        .as_str()
        .unwrap()
        .contains("account storage unavailable"));
    assert!(progress.contains("account storage unavailable"));
    assert!(!progress.contains("登录已取消"));
}

#[tokio::test]
async fn device_interrupt_reports_already_committed_account() {
    let (result, progress) = interrupt_device(
        "saving",
        Some(json!({
            "status":"authorized", "account":{
                "id":"acc_saved","email":"a@example.invalid","enabled":true,
                "token_expires_at":2_000_000_000_i64, "credit_exhausted":false
            }
        })),
    )
    .await;
    assert_eq!(result["accounts"][0]["id"], "acc_saved");
    assert_eq!(result["errors"], json!([]));
    assert!(!progress.contains("登录已取消"));
}

#[tokio::test]
async fn device_interrupt_never_claims_cleanup_when_acknowledgement_is_lost() {
    let (result, progress) = interrupt_device("pending", None).await;
    assert!(result["errors"][0].as_str().unwrap().contains("未能确认"));
    assert!(progress.contains("未能确认"));
    assert!(!progress.contains("登录已取消"));
}

#[tokio::test]
async fn sso_interrupt_half_closes_all_active_logins_before_waiting_for_cleanup() {
    timeout(Duration::from_secs(10), async {
        let (_dir, listener, mut child) = batch(&["add-sso", "--concurrency", "2"]);
        let (config, mut stream) = accept(&listener, method::CONFIG_SHOW).await;
        let settings = json!({"path":"","raw":"","effective_json":{"sso":{
            "start_url":"https://example.awsapps.com/start"
        }}});
        reply(&mut stream, Response::ok(config.id, settings)).await;
        let mut active = [
            accept(&listener, method::ACCOUNT_ADD_SSO).await,
            accept(&listener, method::ACCOUNT_ADD_SSO).await,
        ];
        let mut emails = active.each_ref().map(|(request, _)| {
            assert!(request.cancel_on_disconnect);
            request.params["email"].as_str().unwrap()
        });
        emails.sort_unstable();
        assert_eq!(emails, ["a@example.invalid", "b@example.invalid"]);
        interrupt(&child);
        // Neither pending operation should block cancellation of the other.
        for (_, stream) in &mut active {
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        }
        for (request, mut stream) in active {
            assert!(child.try_wait().unwrap().is_none());
            reply(
                &mut stream,
                Response::err(request.id, RpcError::login_cancelled()),
            )
            .await;
        }
        assert_cancelled(stopped(&listener, child, 1).await);
    })
    .await
    .expect("SSO logins did not stop after SIGINT");
}
