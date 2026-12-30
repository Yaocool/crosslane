use super::*;
use crosslane_kiro::{endpoint::EndpointOverrides, KiroClient};
use serde_json::{json, Value};
use std::time::Duration;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const START: &str = "https://example.awsapps.com/start";
const PROFILE: &str = "arn:aws:codewhisperer:eu-central-1:123456789012:profile/first";
const SECOND: &str = "arn:aws:codewhisperer:us-east-1:123456789012:profile/second";

async fn service() -> (TempDir, Arc<AppState>, MockServer) {
    let (dir, state) = state_with(vec![]).await;
    let server = MockServer::start().await;
    let mut config = Config::default();
    config.sso.start_url = START.into();
    state.config.replace(config);
    state
        .providers
        .kiro_logins
        .test_endpoint
        .set(server.uri())
        .unwrap();
    state.set_test_kiro(
        KiroClient::new(
            Default::default(),
            EndpointOverrides {
                management_url: Some(server.uri()),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    (dir, state, server)
}

async fn fixture() -> (TempDir, Arc<AppState>, MockServer) {
    let (dir, state, server) = service().await;
    Mock::given(method("POST"))
        .and(path("/client/register"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "clientId":"test-client", "clientSecret":"test-secret"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST")).and(path("/device_authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "deviceCode":"device-private", "userCode":"ABCD-EFGH", "expiresIn":30, "interval":1,
            "verificationUri":"https://example.awsapps.com/start/#/device",
            "verificationUriComplete":"https://example.awsapps.com/start/#/device?user_code=ABCD-EFGH"
        }))).mount(&server).await;
    (dir, state, server)
}

async fn grant(server: &MockServer, profiles: Value, identity: Value) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_json(json!({
            "clientId":"test-client","clientSecret":"test-secret","deviceCode":"device-private",
            "grantType":"urn:ietf:params:oauth:grant-type:device_code"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accessToken":"access-private","refreshToken":"refresh-private","expiresIn":3600
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/ListAvailableProfiles"))
        .and(header("authorization", "Bearer access-private"))
        .respond_with(ResponseTemplate::new(200).set_body_json(profiles))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/getUsageLimits"))
        .and(header("authorization", "Bearer access-private"))
        .and(query_param("isEmailRequired", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"userInfo":identity})))
        .mount(server)
        .await;
}

fn params() -> Value {
    json!({"provider":"kiro","auth":"device-flow","region":"eu-west-1"})
}

async fn call(state: &Arc<AppState>, name: &str, params: Value) -> Value {
    let result = expect_ok(dispatch(state, Request::new(1, name, params)).await);
    for secret in [
        "browser-private",
        "device-private",
        "test-secret",
        "access-private",
        "refresh-private",
    ] {
        assert!(!result.to_string().contains(secret));
    }
    result
}

#[tokio::test]
async fn headless_device_login_requires_pinned_email_and_private_browser_password() {
    let (_dir, state, server) = fixture().await;
    let support = call(&state, method::V2_CAPABILITIES, json!({})).await;
    assert_eq!(support["kiro_headless_device_flow"], cfg!(feature = "sso"));
    let input = json!({
        "provider":"kiro", "region":"eu-west-1", "auth":"device-flow-headless",
        "email":"user@example.com", "browser":{"password":"browser-private"},
    });
    for (key, value) in [
        ("email", Value::Null),
        ("email", json!("invalid")),
        ("auth", json!("device-flow")),
        ("browser", Value::Null),
        ("browser", json!({"password":""})),
        (
            "browser",
            json!({"password":"browser-private","other":"field"}),
        ),
        ("browser", json!({"password":{"secret":"browser-private"}})),
    ] {
        let mut invalid = input.clone();
        invalid[key] = value;
        let response = dispatch(&state, Request::new(1, method::V2_LOGIN_START, invalid)).await;
        assert!(matches!(response, Response::Err { .. }));
        assert!(!serde_json::to_string(&response)
            .unwrap()
            .contains("browser-private"));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    #[cfg(not(feature = "sso"))]
    {
        let response = dispatch(&state, Request::new(1, method::V2_LOGIN_START, input)).await;
        assert!(
            matches!(response, Response::Err { error, .. } if error.message.contains("SSO browser support"))
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
    #[cfg(feature = "sso")]
    {
        // Cancel on the current-thread runtime before the background task runs.
        let result = call(&state, method::V2_LOGIN_START, input).await;
        assert!(result.get("challenge").is_none());
        assert!(!result.to_string().contains("ABCD-EFGH"));
        let task = json!({"provider":"kiro", "task_id":result["id"]});
        assert_eq!(
            call(&state, method::V2_LOGIN_CANCEL, task.clone()).await["status"],
            "cancelled"
        );
        assert_eq!(progress(&state, &task).await["status"], "cancelled");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|r| !String::from_utf8_lossy(&r.body).contains("browser-private")));
    }
    assert!(state.with_accounts(|store| store.is_empty()));
}

async fn start(state: &Arc<AppState>, params: Value) -> Value {
    let result = call(state, method::V2_LOGIN_START, params).await;
    assert_eq!(result["challenge"]["user_code"], "ABCD-EFGH");
    assert_eq!(result["challenge"]["interval_secs"], 1);
    json!({"provider":"kiro", "task_id":result["id"]})
}

async fn progress(state: &Arc<AppState>, task: &Value) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let result = call(state, method::V2_LOGIN_STATUS, task.clone()).await;
            assert!(result.get("challenge").is_none());
            if result["status"] != "pending" && result["status"] != "saving" {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("login progress")
}

#[tokio::test]
async fn device_login_registers_once_and_persists_refreshable_idc_credentials() {
    let (_dir, state, server) = fixture().await;
    grant(
        &server,
        json!({"profiles":[{"arn":PROFILE}]}),
        json!({"userId":"user-1","email":"User@Example.com"}),
    )
    .await;
    let mut input = params();
    input["email"] = json!("user@example.com");
    let task = start(&state, input).await;
    let result = progress(&state, &task).await;
    assert_eq!(result["status"], "authorized", "{result}");
    assert_eq!(result["account"]["email"], "user@example.com");
    assert_eq!(call(&state, method::V2_LOGIN_CANCEL, task).await, result);
    let requests = server.received_requests().await.unwrap();
    let registration = requests[0].body_json::<Value>().unwrap();
    assert_eq!(registration["issuerUrl"], START);
    assert_eq!(
        registration["grantTypes"],
        json!([
            "urn:ietf:params:oauth:grant-type:device_code",
            "refresh_token"
        ])
    );
    assert!(registration.get("redirectUris").is_none());
    assert_eq!(requests[1].body_json::<Value>().unwrap()["startUrl"], START);
    assert!(requests
        .iter()
        .all(|r| !String::from_utf8_lossy(&r.body).contains("user@example.com")));
    let saved = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    let account = saved.find("user@example.com").unwrap();
    assert_eq!(account.upstream_user_id.as_deref(), Some("user-1"));
    assert_eq!(account.profile_arn.as_deref(), Some(PROFILE));
    assert_eq!(account.credentials.auth_method, AuthMethod::Idc);
    assert_eq!(account.credentials.region, "eu-west-1");
    assert_eq!(
        account.credentials.client_secret.as_deref(),
        Some("test-secret")
    );
    assert_eq!(
        account.credentials.refresh_token.as_deref(),
        Some("refresh-private")
    );
    assert_eq!(state.with_accounts(|store| store.len()), 1);
}

#[tokio::test]
async fn device_login_confirms_only_offered_profiles_and_missing_email() {
    let (_dir, state, server) = fixture().await;
    grant(
        &server,
        json!({"profiles":[{"arn":PROFILE},{"arn":PROFILE},{"arn":SECOND}]}),
        json!({"userId":"user-1","email":"Some Display Name"}),
    )
    .await;
    let task = start(&state, params()).await;
    let select = progress(&state, &task).await;
    assert_eq!(select["profiles"], json!([PROFILE, SECOND]));
    let mut choice = task.clone();
    choice["profile_arn"] = json!("arn:aws:codewhisperer:us-east-1:123456789012:profile/other");
    assert!(matches!(
        dispatch(
            &state,
            Request::new(1, method::V2_LOGIN_CONFIRM, choice.clone())
        )
        .await,
        Response::Err { .. }
    ));
    choice["profile_arn"] = json!(SECOND);
    call(&state, method::V2_LOGIN_CONFIRM, choice).await;
    assert_eq!(progress(&state, &task).await["status"], "confirm_email");
    assert!(state.with_accounts(|store| store.is_empty()));
    let mut label = task.clone();
    label["email"] = json!("local@example.com");
    call(&state, method::V2_LOGIN_CONFIRM, label).await;
    assert_eq!(progress(&state, &task).await["status"], "authorized");
    let stored = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    assert_eq!(
        stored
            .find("local@example.com")
            .unwrap()
            .profile_arn
            .as_deref(),
        Some(SECOND)
    );
}

#[tokio::test]
async fn device_login_never_saves_another_user_or_an_unverified_identity() {
    for identity in [
        json!({"email":"same@different.example","userId":"user-1"}),
        json!({"email":"other@invalid address","userId":"user-1"}),
        json!({"email":"same","userId":" "}),
        json!({"email":"same@example.com"}),
    ] {
        let (_dir, state, server) = fixture().await;
        grant(&server, json!({"profiles":[{"arn":PROFILE}]}), identity).await;
        let mut input = params();
        input["email"] = json!("same@example.com");
        let task = start(&state, input).await;
        assert_eq!(progress(&state, &task).await["status"], "failed");
        assert!(state.with_accounts(|store| store.is_empty()));
    }
}

#[tokio::test]
async fn device_logins_keep_local_emails_and_oidc_grants_separate_without_prompting() {
    let (_dir, state, server) = service().await;
    let mut tasks = Vec::new();
    // Both browser modes use the same grant exchange and account transaction.
    // Exercise them without sending a browser to an external identity provider.
    for (row, code, identity) in [
        (
            "one",
            "AAAA-1111",
            json!({"userId":"id-one","email":"Display Name"}),
        ),
        ("two", "BBBB-2222", json!({"userId":"id-two"})),
        (
            "three",
            "CCCC-3333",
            json!({"userId":"id-three","email":null}),
        ),
        ("repeat", "DDDD-4444", json!({"userId":"id-one"})),
    ] {
        let client = format!("client-{row}");
        let secret = format!("secret-{row}");
        let device = format!("private-{row}");
        let bearer = format!("Bearer access-{row}");
        Mock::given(path("/client/register"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "clientId": client, "clientSecret": secret
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/device_authorization"))
            .and(body_json(
                json!({"clientId":client,"clientSecret":secret,"startUrl":START}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "deviceCode":device, "userCode":code, "expiresIn":30, "interval":1,
                "verificationUri":"https://example.awsapps.com/start/#/device"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/token"))
            .and(body_json(json!({
                "clientId":client,"clientSecret":secret,"deviceCode":device,
                "grantType":"urn:ietf:params:oauth:grant-type:device_code"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "accessToken":format!("access-{row}"), "refreshToken":format!("refresh-{row}"), "expiresIn":3600
            })))
            .expect(1)
            .mount(&server).await;
        Mock::given(path("/ListAvailableProfiles"))
            .and(header("authorization", bearer.as_str()))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"profiles":[{"arn":PROFILE}]})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/getUsageLimits"))
            .and(header("authorization", bearer.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"userInfo":identity})))
            .mount(&server)
            .await;

        let mut input = params();
        input["email"] = json!(format!("{row}@example.com"));
        let result = call(&state, method::V2_LOGIN_START, input).await;
        assert_eq!(result["challenge"]["user_code"], code);
        let task = json!({"provider":"kiro","task_id":result["id"]});
        assert!(!tasks.contains(&task));
        let status = progress(&state, &task).await;
        if row == "repeat" {
            assert_eq!(status["status"], "failed");
            assert!(status["error"]
                .as_str()
                .unwrap()
                .contains("already registered"));
        } else {
            assert_eq!(status["status"], "authorized");
            assert_eq!(status["account"]["email"], format!("{row}@example.com"));
        }
        tasks.push(task);
    }
    let saved = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    assert_eq!(saved.len(), 3);
    for row in ["one", "two", "three"] {
        let account = saved.find(&format!("{row}@example.com")).unwrap();
        assert_eq!(account.upstream_user_id, Some(format!("id-{row}")));
        assert_eq!(account.credentials.client_id, Some(format!("client-{row}")));
        assert_eq!(
            account.credentials.client_secret,
            Some(format!("secret-{row}"))
        );
        assert_eq!(account.credentials.access_token, format!("access-{row}"));
        assert_eq!(
            account.credentials.refresh_token,
            Some(format!("refresh-{row}"))
        );
    }
}

#[tokio::test]
async fn sso_login_rejects_reused_tokens_even_without_a_stored_user_id() {
    let first = sample_account("acc_00000001", "one@example.com", true);
    let (_dir, state) = state_with(vec![first]).await;
    for reuse_access in [true, false] {
        let mut next = sample_account("acc_00000002", "two@example.com", true);
        next.upstream_user_id = Some("id-two".into());
        if reuse_access {
            next.credentials.refresh_token = Some("different-refresh".into());
        } else {
            next.credentials.access_token = "different-access".into();
        }
        let write = accounts::AccountWrite::prepare(&state).await.unwrap();
        let error = accounts::save_sso_account(write, next, Default::default())
            .await
            .unwrap_err();
        assert!(error.message.contains("登录令牌"));
        assert!(!error.message.contains("secret"));
    }
    assert_eq!(state.with_accounts(|store| store.len()), 1);
}

#[tokio::test]
async fn device_login_checks_input_and_cancels_before_first_poll() {
    let (_dir, state, server) = fixture().await;
    for (key, value) in [
        ("region", "eu-west-1.example.com/"),
        ("start_url", "http://invalid"),
        ("email", "invalid"),
        ("browser", "secret"),
        ("auth", "device-flow-headless"),
    ] {
        let mut input = params();
        input[key] = json!(value);
        assert!(matches!(
            dispatch(&state, Request::new(1, method::V2_LOGIN_START, input)).await,
            Response::Err { .. }
        ));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    let task = start(&state, params()).await;
    assert_eq!(
        call(&state, method::V2_LOGIN_CANCEL, task.clone()).await["status"],
        "cancelled"
    );
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(progress(&state, &task).await["status"], "cancelled");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn daemon_shutdown_leaves_a_terminal_device_login_status() {
    let (_dir, state, _server) = fixture().await;
    let task = start(&state, params()).await;
    let login = state
        .providers
        .kiro_logins
        .get(task["task_id"].as_str().unwrap())
        .unwrap();
    state.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), login.finished.cancelled())
        .await
        .expect("shutdown must stop the device grant");
    assert_eq!(login.status()["status"], "cancelled");
    assert!(state.with_accounts(|store| store.is_empty()));
}

#[tokio::test]
async fn device_login_handles_pending_then_denial_without_leaking_response() {
    let (_dir, state, server) = fixture().await;
    Mock::given(path("/token"))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(json!({"error":"authorization_pending"})),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/token"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({"error":"access_denied","error_description":"test-secret"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let task = start(&state, params()).await;
    assert_eq!(progress(&state, &task).await["status"], "denied");
    assert!(state.with_accounts(|s| s.is_empty()));
}

#[tokio::test]
async fn only_explicit_builder_id_login_uses_the_fixed_profile() {
    for builder in [false, true] {
        let (_dir, state, server) = fixture().await;
        grant(
            &server,
            json!({"profiles":[]}),
            json!({"userId":"user-1","email":"user@example.com"}),
        )
        .await;
        let mut input = params();
        if builder {
            input["region"] = json!("us-east-1");
            input["start_url"] = json!("https://view.awsapps.com/start");
        }
        let task = start(&state, input).await;
        let result = progress(&state, &task).await;
        let requests = server.received_requests().await.unwrap();
        let registration = requests[0].body_json::<Value>().unwrap();
        assert_eq!(registration.get("issuerUrl").is_none(), builder);
        assert_eq!(
            requests
                .iter()
                .any(|r| r.url.path() == "/ListAvailableProfiles"),
            !builder
        );
        if builder {
            assert_eq!(result["status"], "authorized", "{result}");
            assert_eq!(state.with_accounts(|s| s.len()), 1);
        } else {
            assert_eq!(result["status"], "failed", "{result}");
            assert!(state.with_accounts(|s| s.is_empty()));
        }
    }
}

#[tokio::test]
async fn device_login_backs_off_on_slow_down_and_stops_on_expiry() {
    let (_dir, state, server) = fixture().await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error":"slow_down"})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error":"expired_token"})))
        .expect(1)
        .mount(&server)
        .await;
    let before = std::time::Instant::now();
    let task = start(&state, params()).await;
    assert_eq!(progress(&state, &task).await["status"], "expired");
    // 1 second before the first request, then interval + 5 seconds.
    assert!(before.elapsed() >= Duration::from_secs(7));
    assert!(state.with_accounts(|s| s.is_empty()));
}

#[tokio::test]
async fn disconnect_cancels_only_the_owned_grant_and_releases_the_sso_reservation() {
    use crosslane_ipc::protocol::{decode_line, encode_line};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (_dir, state, server) = fixture().await;
    let mut input = params();
    input["email"] = json!("a@example.com");
    let mut request = Request::new(1, method::V2_LOGIN_START, input.clone());
    request.cancel_on_disconnect = true;
    let (mut client, socket) = tokio::net::UnixStream::pair().unwrap();
    let handler = tokio::spawn(crate::admin::server::handle_connection(
        state.clone(),
        socket,
    ));
    client
        .write_all(encode_line(&request).unwrap().as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    BufReader::new(&mut client)
        .read_line(&mut line)
        .await
        .unwrap();
    let response = expect_ok(decode_line(&line).unwrap());
    let task = json!({"provider":"kiro", "task_id":response["id"]});
    let mut other = params();
    other["email"] = json!("b@example.com");
    let other = start(&state, other).await;

    let sso = json!({"email":" A@EXAMPLE.COM ", "password":"private", "start_url":START});
    for (method, params) in [
        (method::ACCOUNT_ADD_SSO, sso),
        (method::V2_LOGIN_START, input.clone()),
    ] {
        let result = dispatch(&state, Request::new(2, method, params)).await;
        assert!(
            matches!(result, Response::Err { error, .. } if error.message.contains("正在登录"))
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), handler)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        call(&state, method::V2_LOGIN_STATUS, task).await["status"],
        "cancelled"
    );
    assert_eq!(
        call(&state, method::V2_LOGIN_STATUS, other.clone()).await["status"],
        "pending"
    );
    call(&state, method::V2_LOGIN_CANCEL, other).await;
    // A terminal task remains queryable but must not block immediate retries.
    let retry = start(&state, input).await;
    call(&state, method::V2_LOGIN_CANCEL, retry).await;
    assert!(state.with_accounts(|store| store.is_empty()));
}

#[tokio::test]
async fn half_close_cancels_setup_before_oidc_and_returns_cleanup_acknowledgement() {
    use crosslane_ipc::protocol::{decode_line, encode_line};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (_dir, state, server) = fixture().await;
    let mut device = params();
    device["email"] = json!("a@example.com");
    let sso = json!({"email":"a@example.com", "password":"private", "start_url":"invalid"});
    for (method, params) in [
        (method::V2_LOGIN_START, device),
        (method::ACCOUNT_ADD_SSO, sso),
    ] {
        let mut request = Request::new(1, method, params);
        request.cancel_on_disconnect = true;
        let (mut client, socket) = tokio::net::UnixStream::pair().unwrap();
        client
            .write_all(encode_line(&request).unwrap().as_bytes())
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        crate::admin::server::handle_connection(state.clone(), socket)
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).await.unwrap();
        assert!(
            matches!(decode_line::<Response>(&line).unwrap(), Response::Err { error, .. }
            if error.code == RpcError::LOGIN_CANCELLED)
        );
        assert!(state.providers.kiro_logins.reserve("a@example.com").is_ok());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(state.with_accounts(|store| store.is_empty()));
}

#[tokio::test]
async fn cancelling_a_validated_device_login_does_not_wait_for_a_writer_or_save_later() {
    let (_dir, state, server) = fixture().await;
    let address = "queued@example.com";
    grant(
        &server,
        json!({"profiles":[{"arn": PROFILE}]}),
        json!({
            "userId":"queued-user", "email":address
        }),
    )
    .await;
    let writer = state.lock_config_mutation().await;
    let mut input = params();
    input["email"] = json!(address);
    let task = start(&state, input).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|req| req.url.path().ends_with("/getUsageLimits"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("login did not reach validation");
    assert_eq!(
        call(&state, method::V2_LOGIN_STATUS, task.clone()).await["status"],
        "pending"
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        call(&state, method::V2_LOGIN_CANCEL, task),
    )
    .await
    .expect("cancelling a queued login must not wait for the writer");
    assert_eq!(result["status"], "cancelled");
    assert!(state.providers.kiro_logins.reserve(address).is_ok());
    drop(writer);
    assert!(state.with_accounts(|store| store.is_empty()));
    assert!(AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn sso_disconnect_wins_if_the_storage_lock_also_becomes_available() {
    let (_dir, state) = state_with(vec![]).await;
    let (disconnect, disconnected) = tokio::sync::oneshot::channel();
    let lock = state.lock_runtime_accounts().await;
    let pending = accounts::AccountWrite::for_login(&state, disconnected);
    tokio::pin!(pending);
    assert!(futures::poll!(&mut pending).is_pending());
    disconnect.send(()).unwrap();
    drop(lock);
    assert!(matches!(pending.await, Err(error) if error.code == RpcError::LOGIN_CANCELLED));
}
