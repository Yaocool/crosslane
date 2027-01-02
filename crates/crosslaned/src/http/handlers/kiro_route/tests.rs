use super::*;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use crosslane_core::config::{
    AccountGroup, ApiKeyConfig, FailoverQualityConfig, FailoverWhen, TransferTargetConfig,
    UntaggedConfig, UntaggedMode,
};
use crosslane_kiro::{endpoint::EndpointOverrides, KiroClient};
use crosslane_pool::catalog::CatalogSample;
use serde_json::json;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::http::router_for_service;
use crate::http::tests::{account_with_usage, body_json, discovered_model};

mod claude_code_overflow;
#[path = "../../../transport/http_tests.rs"]
mod transport_http;

const SOURCE: &str = "claude-sonnet-5";
const TARGET: &str = "gpt-5.6-sol";
const ALIAS: &str = "kiro-fast";
const SERVICE: &str = "svc_route";
const KEY: &str = "ak_route";

fn prompt(model: &str) -> Value {
    json!({"model":model,"max_tokens":32,"messages":[{"role":"user","content":"hello"}]})
}

#[test]
fn stateless_classification_uses_wire_fields_before_normalization() {
    let ok = |protocol, value: Value| {
        !request_class(
            &serde_json::to_vec(&value).unwrap(),
            protocol,
            &HeaderMap::new(),
        )
        .is_empty()
    };
    let messages = ProviderProtocol::ClaudeMessages;
    let chat = ProviderProtocol::OpenAiChat;
    let responses = ProviderProtocol::OpenAiResponses;
    assert!(ok(messages, prompt(SOURCE)));
    assert!(ok(chat, prompt(SOURCE)));
    assert!(ok(
        responses,
        json!({"model":SOURCE,"store":false,"input":"hello"})
    ));
    for extra in [
        json!({"tools":[{"name":"side_effect"}]}),
        json!({"thinking":{"type":"enabled","budget_tokens":1024}}),
        json!({"response_format":{"type":"json_object"}}),
        json!({"metadata":{"user_id":"session"}}),
        json!({"messages":[{"role":"assistant","content":"history"},{"role":"user","content":"next"}]}),
        json!({"messages":[{"role":"user","content":[{"type":"image","source":{}}]}]}),
        json!({"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}),
        json!({"n":2}),
    ] {
        let mut body = prompt(SOURCE);
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        for protocol in [messages, chat] {
            assert!(!ok(protocol, body.clone()), "unexpected transfer {extra}");
        }
    }
    for body in [
        json!({"input":"hi"}),
        json!({"input":"hi","store":true}),
        json!({"input":"hi","store":false,"previous_response_id":"resp_1"}),
        json!({"input":"hi","store":false,"reasoning":{"effort":"high"}}),
    ] {
        assert!(!ok(responses, body));
    }
    for header in [
        "x-crosslane-require-original-model",
        "session-id",
        "x-conversation-id",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(header, "true".parse().unwrap());
        assert!(request_class(
            &serde_json::to_vec(&prompt(SOURCE)).unwrap(),
            messages,
            &headers
        )
        .is_empty());
    }
}

#[test]
fn parsed_and_wire_classification_agree_at_each_payload_boundary() {
    let message = prompt(SOURCE);
    let headers = HeaderMap::new();
    for (size, expected) in [
        (8192, "short"),
        (8193, "medium"),
        (65536, "medium"),
        (65537, "long"),
    ] {
        let mut encoded = serde_json::to_vec(&message).unwrap();
        encoded.resize(size, b' ');
        for (protocol, family) in [
            (ProviderProtocol::ClaudeMessages, "messages"),
            (ProviderProtocol::OpenAiChat, "chat"),
        ] {
            let class = request_class_value(&message, size, protocol, &headers);
            assert_eq!(class, format!("{family}:{expected}"));
            assert_eq!(request_class(&encoded, protocol, &headers), class);
        }
    }
}

fn settings() -> Config {
    let mut cfg = Config::default();
    cfg.features.default_model_id = TARGET.to_owned();
    cfg.models.dynamic_discovery = true;
    cfg.api_key = vec![ApiKeyConfig {
        name: "route".into(),
        id: Some(KEY.into()),
        key: "sk-test-route".into(),
        enabled: true,
        skip_user_agent_check: true,
        ..Default::default()
    }];
    cfg.proxy_service = vec![ProxyServiceConfig {
        name: "routing".into(),
        id: SERVICE.into(),
        host: "127.0.0.1".into(),
        port: 5580,
        api_key_ids: vec![KEY.into()],
        skip_user_agent_check: true,
        ..Default::default()
    }];
    cfg.model_mapping = vec![ModelMappingRule {
        name: "fast".into(),
        kind: "alias".into(),
        source_models: vec![ALIAS.into()],
        target_models: vec![TARGET.into()],
        target_account_group: Some(AccountGroup::NonClaude),
        ..Default::default()
    }];
    let mut policy = UntaggedConfig {
        mode: UntaggedMode::Enforce,
        transfer_target: vec![TransferTargetConfig {
            model: TARGET.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    policy.claude.failover.push(FailoverConfig {
        enabled: true,
        name: "backup".into(),
        service_ids: vec![SERVICE.into()],
        api_key_ids: vec![KEY.into()],
        source_models: vec![SOURCE.into()],
        target_mapping: "fast".into(),
        when: FailoverWhen::ClaudeGroupEmpty,
        allow_empty_start: true,
        quality: Some(FailoverQualityConfig {
            accepted: true,
            max_ttft_ms: 5_000,
            max_idle_ms: 10_000,
            max_duration_ms: 30_000,
            min_success_rate: 0.90,
            cost_ratio: 1.0,
        }),
        ..Default::default()
    });
    cfg.pool.untagged = Some(policy);
    cfg
}

fn event(kind: &str, payload: Value) -> Vec<u8> {
    let mut headers = Vec::new();
    for (name, value) in [
        (":message-type", "event"),
        (":event-type", kind),
        (":content-type", "application/json"),
    ] {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let data = serde_json::to_vec(&payload).unwrap();
    let len = (16 + headers.len() + data.len()) as u32;
    let mut frame = Vec::from(len.to_be_bytes());
    frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0; 4]);
    frame.extend(headers);
    frame.extend(data);
    frame.extend_from_slice(&[0; 4]);
    frame
}

struct Fixture {
    _directory: tempfile::TempDir,
    state: Arc<AppState>,
    upstream: MockServer,
}

impl Fixture {
    async fn new(config: Config, status: u16, confirmed: bool) -> Self {
        let upstream = MockServer::start().await;
        let endpoint = format!("{}/generateAssistantResponse", upstream.uri());
        let client = KiroClient::new(
            config.upstream.clone(),
            EndpointOverrides {
                amazonq_url: Some(endpoint.clone()),
                codewhisperer_url: Some(endpoint.clone()),
                runtime_url: Some(endpoint),
                management_url: Some(upstream.uri()),
                mcp_url: Some(upstream.uri()),
            },
        )
        .unwrap();
        let response = if status == 200 {
            let mut body = event("assistantResponseEvent", json!({"content":"pong"}));
            body.extend(event(
                "messageMetadataEvent",
                json!({"messageMetadataEvent":{"usage":{
                    "inputTokens":100,"outputTokens":20,"creditsConsumed":0.25
                }}}),
            ));
            ResponseTemplate::new(status)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(body)
        } else {
            ResponseTemplate::new(status).set_body_json(json!({"message":"service unavailable"}))
        };
        Mock::given(method("POST"))
            .and(path("/generateAssistantResponse"))
            .respond_with(response)
            .mount(&upstream)
            .await;
        let mut account = account_with_usage("acc_route", "gpt@example.invalid", true, None);
        account.profile_arn =
            Some("arn:aws:codewhisperer:us-east-1:111111111111:profile/test".into());
        // Register the initial identity before the first policy evaluation.
        // An empty-to-populated scope change intentionally invalidates proof.
        let directory = tempfile::tempdir().unwrap();
        let paths = crosslane_core::paths::Paths::from_env_values(
            directory.path().to_str(),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .unwrap();
        let mut store = crosslane_store::accounts::AccountStore::load(&paths.accounts_file)
            .await
            .unwrap();
        store.insert(account.clone()).unwrap();
        let state = Arc::new(AppState::new(
            paths,
            crosslane_store::config_loader::ConfigHandle::new(config),
            store,
        ));
        state.set_test_kiro(client);
        let pool = state.pool();
        pool.get(&account.id)
            .await
            .unwrap()
            .set_supported_models([TARGET.into()])
            .await;
        state.models.finish_refresh(vec![discovered_model(
            TARGET,
            TARGET,
            Some(65_536),
            Some(4_096),
        )]);
        if state.config.current().pool.untagged.is_some() {
            let now = crosslane_pool::scheduling_time_ms();
            assert!(pool.record_catalog(
                &account,
                CatalogSample::upstream(now - 10_000, now - 9_950, vec![TARGET.into()])
            ));
            if confirmed {
                assert!(pool.record_catalog(
                    &account,
                    CatalogSample::upstream(now - 1_000, now - 950, vec![TARGET.into()])
                ));
            }
            pool.reconcile_schedule().await;
        }
        Self {
            _directory: directory,
            state,
            upstream,
        }
    }

    async fn call(&self, path: &str, body: Value, strict: bool) -> (StatusCode, Value) {
        let response = self.call_response(path, body, strict).await;
        (response.status(), body_json(response).await)
    }

    async fn call_response(
        &self,
        path: &str,
        body: Value,
        strict: bool,
    ) -> axum::response::Response {
        self.call_as(path, body, strict, "codex_cli_rs/0.147.0 (test)")
            .await
    }

    async fn call_as(
        &self,
        path: &str,
        body: Value,
        strict: bool,
        user_agent: &str,
    ) -> axum::response::Response {
        let mut request = if body.is_null() {
            Request::get(path)
        } else {
            Request::post(path)
        }
        .header(header::AUTHORIZATION, "Bearer sk-test-route")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, user_agent);
        if strict {
            request = request.header("x-crosslane-require-original-model", "true");
        }
        router_for_service(
            self.state.clone(),
            self.state.config.current().proxy_service[0].clone(),
            true,
        )
        .oneshot(
            request
                .body(if body.is_null() {
                    Body::empty()
                } else {
                    Body::from(body.to_string())
                })
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn wire_models(&self) -> Vec<String> {
        self.upstream
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/generateAssistantResponse")
            .map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                body.pointer("/conversationState/currentMessage/userInputMessage/modelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }
}

async fn assert_terminal_released(fixture: &Fixture) {
    assert_eq!(fixture.state.kiro().stream_capacity().active, 0);
    assert_eq!(
        fixture
            .state
            .pool()
            .get("acc_route")
            .await
            .unwrap()
            .active(),
        0
    );
    assert_eq!(fixture.state.meter.list()[0].reserved_credits, 0.);
}

#[tokio::test]
async fn terminal_metadata_closes_a_nonstream_body_before_eof() {
    let fixture = Fixture::new(settings(), 200, true).await;
    let frames = event(
        "messageMetadataEvent",
        json!({"messageMetadataEvent":{
            "stopReason":"RATE_LIMITED",
            "usage":{"inputTokens":96,"outputTokens":12,"creditsConsumed":0.125}
        }}),
    );
    let server = transport_http::stalled_frames(&fixture, frames).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fixture.call("/v1/chat/completions", prompt(SOURCE), false),
    )
    .await;
    server.abort();
    let (status, body) = result.expect("a terminal failure must not wait for EOF");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_terminal_released(&fixture).await;
    assert_eq!(fixture.state.meter.list()[0].usage.total_credits, 0.125);
}

#[tokio::test]
async fn terminal_metadata_aborts_summary_collection_before_eof() {
    let fixture = Fixture::new(settings(), 200, true).await;
    let frames = event("metadataEvent", json!({"stopReason":"SERVICE_UNAVAILABLE"}));
    failed_summary(&fixture, frames, "Kiro reported a terminal summary error").await;
}

#[tokio::test]
async fn failed_summaries_record_quota_and_only_confirmed_charges() {
    for billed in [false, true] {
        let fixture = transport_http::quota_fixture(false).await;
        let mut frames = event("assistantResponseEvent", json!({"content":"partial"}));
        let mut metadata = json!({"stopReason":"USAGE_LIMIT_REACHED"});
        if billed {
            metadata["usage"] = json!({"inputTokens":96,"outputTokens":12,"creditsConsumed":0.125});
        }
        frames.extend(event("messageMetadataEvent", metadata));
        failed_summary(&fixture, frames, "Kiro reported a terminal summary error").await;
        let meter = fixture.state.meter.list();
        assert_eq!(
            meter[0].usage.total_credits,
            if billed { 0.125 } else { 0. }
        );
        assert_eq!(
            meter[0].usage.total_input_tokens,
            if billed { 96 } else { 0 }
        );
        assert_eq!(
            meter[0].usage.total_output_tokens,
            if billed { 12 } else { 0 }
        );
        let runtime = fixture.state.pool().get("acc_route").await.unwrap();
        assert_eq!(runtime.health(), crosslane_pool::AccountHealth::Exhausted);
    }
}

async fn failed_summary(fixture: &Fixture, frames: Vec<u8>, message: &str) {
    use super::super::{claude_to_kiro, compaction, TranslationOptions};
    use crosslane_translate::tokenizer::CompactionSummaryPart;

    let config = fixture.state.config.current();
    let route = RouteRequest {
        source: TARGET.into(),
        service: SERVICE.into(),
        key: KEY.into(),
        auxiliary: true,
        ..RouteRequest::default()
    };
    route.bind_policy(&config);
    let part = CompactionSummaryPart {
        payload: claude_to_kiro(
            &serde_json::from_value(prompt(TARGET)).unwrap(),
            &TranslationOptions::new(TARGET, "AI_EDITOR"),
        ),
        input_tokens: 10,
    };
    let server = transport_http::stalled_frames(fixture, frames).await;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        compaction::generate_compaction_summary_inner(
            &fixture.state,
            &HashSet::from(["acc_route".to_owned()]),
            &route,
            "terminal_summary",
            &ClientContext::default(),
            Some(KEY),
            &[],
            Some(SERVICE),
            TARGET,
            &part,
            tokio_util::sync::CancellationToken::new(),
        ),
    )
    .await;
    server.abort();
    let failure = result
        .expect("a terminal failure must not wait for EOF")
        .err()
        .expect("the summary failed");
    assert_eq!(failure.message, message);
    assert_terminal_released(fixture).await;
}

#[tokio::test]
async fn scoped_alias_and_confirmed_empty_group_share_a_real_target_without_rewriting_the_catalog()
{
    let fixture = Fixture::new(settings(), 200, true).await;
    let (status, models) = fixture.call("/v1/models", Value::Null, false).await;
    assert_eq!(status, StatusCode::OK, "{models}");
    for id in [ALIAS, SOURCE, TARGET] {
        assert!(
            models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == id),
            "{models}"
        );
    }
    let count = fixture
        .call("/v1/messages/count_tokens", prompt(SOURCE), false)
        .await;
    assert_eq!(count.0, StatusCode::OK, "{}", count.1);
    assert!(fixture.wire_models().await.is_empty());
    for (path, body) in [
        ("/v1/chat/completions", prompt(ALIAS)),
        ("/v1/messages", prompt(SOURCE)),
        ("/v1/chat/completions", prompt(SOURCE)),
        (
            "/v1/responses",
            json!({"model":SOURCE,"input":"hello","store":false,"max_output_tokens":32}),
        ),
    ] {
        let (status, result) = fixture.call(path, body.clone(), false).await;
        assert_eq!(status, StatusCode::OK, "{path}: {result}");
        assert_eq!(result["model"], body["model"], "{path}: {result}");
    }
    assert_eq!(fixture.wire_models().await, [TARGET; 4]);
    let account = fixture.state.pool().get("acc_route").await.unwrap();
    assert_eq!(account.active(), 0);
    assert_eq!(account.supported_models().await, vec![TARGET]);
    let keys = fixture.state.meter.list();
    assert_eq!(keys[0].reserved_credits, 0.);
    assert_eq!(keys[0].usage.total_requests, 4);
    assert_eq!(keys[0].usage.by_kiro_model[TARGET].requests, 4);
    assert_eq!(keys[0].usage.by_original_model[SOURCE].requests, 3);
    assert_eq!(keys[0].usage.by_original_model[ALIAS].requests, 1);
    for log in fixture.state.stats.snapshot(Some(8)).recent_requests.iter() {
        assert_eq!(log.kiro_model, TARGET);
        assert_eq!(log.model, TARGET);
        let rule = if log.original_model == SOURCE {
            "backup"
        } else {
            "fast"
        };
        assert_eq!(log.model_mapping_rule.as_deref(), Some(rule));
    }
}

#[tokio::test]
async fn uncertain_proof_strict_or_disallowed_requests_never_use_global_default() {
    let fixture = Fixture::new(settings(), 200, false).await;
    let path = "/v1/chat/completions";
    let result = fixture.call(path, prompt(SOURCE), false).await;
    assert!(!result.0.is_success(), "{}", result.1);
    assert!(fixture.wire_models().await.is_empty());
    let fixture = Fixture::new(settings(), 200, true).await;
    let result = fixture.call(path, prompt(SOURCE), true).await;
    assert!(!result.0.is_success(), "{}", result.1);
    let mut history = prompt(SOURCE);
    history["messages"] = json!([{"role":"user","content":"hi"},{"role":"assistant","content":"yes"},{"role":"user","content":"next"}]);
    assert!(!fixture.call(path, history, false).await.0.is_success());
    assert!(fixture.wire_models().await.is_empty());
    let mut config = settings();
    config.api_key[0].allowed_models = vec![SOURCE.into(), ALIAS.into()];
    let fixture = Fixture::new(config, 200, true).await;
    assert!(!fixture
        .call(path, prompt(SOURCE), false)
        .await
        .0
        .is_success());
    assert_eq!(
        fixture.call(path, prompt(ALIAS), false).await.0,
        StatusCode::FORBIDDEN
    );
    assert!(fixture.wire_models().await.is_empty());
    let (_, models) = fixture.call("/v1/models", Value::Null, false).await;
    assert!(models["data"].as_array().unwrap().is_empty(), "{models}");
}

#[tokio::test]
async fn mixed_providers_require_one_explicit_kiro_prefix_and_both_model_permissions() {
    use crosslane_core::config::ProviderConfig;
    let mut config = settings();
    config.features.default_model_id.clear();
    config.provider = vec![
        ProviderConfig::default(),
        ProviderConfig {
            id: "copilot".into(),
            kind: "copilot".into(),
            enabled: true,
            ..Default::default()
        },
    ];
    let service = &mut config.proxy_service[0];
    service.allowed_providers = vec!["kiro".into(), "copilot".into()];
    service.default_provider = "kiro".into();
    let fixture = Fixture::new(config, 200, true).await;
    // This key sees only Kiro. Its model list omits provider qualifiers,
    // while the mixed listener accepts a transfer only with that qualifier.
    let (status, models) = fixture.call("/v1/models", Value::Null, false).await;
    assert_eq!(status, StatusCode::OK, "{models}");
    let ids = models["data"].as_array().unwrap();
    assert!(ids.iter().any(|item| item["id"] == TARGET));
    assert!(ids.iter().all(|item| item["id"] != SOURCE));
    let path = "/v1/chat/completions";
    for source in [
        SOURCE.to_owned(),
        format!("kiro/kiro/{SOURCE}"),
        "kiro/claude-sonnet-6".into(),
    ] {
        let (status, body) = fixture.call(path, prompt(&source), false).await;
        assert!(!status.is_success(), "{source}: {body}");
    }
    assert!(fixture.wire_models().await.is_empty());
    let source = format!("kiro/{SOURCE}");
    let (status, result) = fixture.call(path, prompt(&source), false).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["model"], source);
    assert_eq!(fixture.wire_models().await, [TARGET]);

    let mut config = settings();
    config.api_key[0].allowed_models = vec![TARGET.into()];
    let fixture = Fixture::new(config, 200, true).await;
    for path in [path, "/v1/messages", "/v1/messages/count_tokens"] {
        let (status, result) = fixture.call(path, prompt(SOURCE), false).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {result}");
    }
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn stale_meter_index_cannot_authenticate_a_rotated_key_with_the_same_id() {
    let mut current = settings();
    current.api_key[0].key = "sk-rotated-test".into();
    let fixture = Fixture::new(current, 200, true).await;
    // Simulate the narrow interval between policy and index publication.
    fixture.state.meter.replace_configs(&settings().api_key);
    let (status, body) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(fixture.wire_models().await.is_empty());
}

async fn lists_auto(fixture: &Fixture) -> bool {
    let (status, list) = fixture.call("/v1/models", Value::Null, false).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == "auto")
}

#[tokio::test]
async fn auto_discovery_requires_current_evidence_for_managed_accounts() {
    use crosslane_pool::catalog::{CatalogSource, CatalogStatus};
    let fixture = Fixture::new(settings(), 200, false).await;
    let pool = fixture.state.pool();
    let mut account = account_with_usage("cold", "cold@example.invalid", true, None);
    account.machine_id = "c".repeat(64);
    pool.replace_accounts(vec![account.clone()]).await;
    let runtime = pool.get(&account.id).await.unwrap();
    fixture
        .state
        .models
        .finish_refresh(crosslane_kiro::static_models());
    let now = crosslane_pool::scheduling_time_ms();
    let stale = now - crosslane_core::config::CatalogConfig::MAX_STALE_SECONDS * 1000 - 1;
    let models = vec!["auto".to_owned(), SOURCE.into(), TARGET.into()];
    runtime.set_supported_models(models.clone()).await;
    assert!(pool.record_catalog(
        &account,
        CatalogSample::upstream(stale - 1, stale, models.clone())
    ));
    assert_eq!(pool.catalog_view(&account).status, CatalogStatus::Stale);
    assert!(!lists_auto(&fixture).await);
    let mut sample = CatalogSample::upstream(now - 1, now, models.clone());
    sample.source = CatalogSource::Static;
    runtime
        .set_model_catalog(models, crosslane_kiro::ModelSource::Static)
        .await;
    assert!(pool.record_catalog(&account, sample));
    assert_eq!(pool.catalog_view(&account).status, CatalogStatus::Static);
    assert!(!lists_auto(&fixture).await);
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn auto_discovery_keeps_legacy_scopes_and_explicit_aliases() {
    let mut config = settings();
    config.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let fixture = Fixture::new(config, 200, false).await;
    fixture
        .state
        .models
        .finish_refresh(crosslane_kiro::static_models());
    fixture
        .state
        .pool()
        .get("acc_route")
        .await
        .unwrap()
        .set_supported_models(["auto".into()])
        .await;
    assert!(lists_auto(&fixture).await);

    let mut config = settings();
    config
        .pool
        .untagged
        .as_mut()
        .unwrap()
        .claude
        .failover
        .clear();
    config.proxy_service[0].account_tag = Some(String::from("manual").into());
    let fixture = Fixture::new(config, 200, false).await;
    let mut account = account_with_usage("legacy", "legacy@example.invalid", true, None);
    account.tags.push("manual".into());
    account.machine_id = "d".repeat(64);
    let pool = fixture.state.pool();
    pool.replace_accounts(vec![account]).await;
    pool.get("legacy")
        .await
        .unwrap()
        .set_supported_models(["auto".into()])
        .await;
    fixture
        .state
        .models
        .finish_refresh(crosslane_kiro::static_models());
    assert!(lists_auto(&fixture).await);

    let mut config = settings();
    config
        .pool
        .untagged
        .as_mut()
        .unwrap()
        .claude
        .failover
        .clear();
    config.model_mapping[0].source_models = vec!["auto".into()];
    let fixture = Fixture::new(config, 200, true).await;
    assert!(lists_auto(&fixture).await);
}

#[tokio::test]
async fn auto_tracks_the_verified_account_catalog_across_loss_and_recovery() {
    let mut config = settings();
    config.features.default_model_id.clear();
    let fixture = Fixture::new(config, 200, false).await;
    let pool = fixture.state.pool();
    let account = pool.snapshot().await.pop().unwrap();
    let runtime = pool.get(&account.id).await.unwrap();
    // Leave auto in the global metadata even when it disappears for this account.
    fixture
        .state
        .models
        .finish_refresh(crosslane_kiro::static_models());
    let now = crosslane_pool::scheduling_time_ms();
    for (at, ids) in [
        (now - 400, vec!["auto", SOURCE, TARGET]),
        (now - 300, vec![TARGET]),
        (now - 200, vec!["auto", SOURCE, TARGET]),
        (now - 100, vec![SOURCE, TARGET]),
    ] {
        let available = ids.contains(&"auto");
        let models: Vec<_> = ids.into_iter().map(str::to_owned).collect();
        runtime.set_supported_models(models.clone()).await;
        assert!(pool.record_catalog(&account, CatalogSample::upstream(at - 1, at, models)));
        pool.reconcile_schedule().await;
        assert_eq!(lists_auto(&fixture).await, available);
        let (status, body) = fixture.call("/v1/messages", prompt("auto"), false).await;
        assert_eq!(status.is_success(), available, "{body}");
        if available {
            assert_eq!(body["model"], "auto");
        }
    }
    assert_eq!(fixture.wire_models().await, ["auto", "auto"]);
    assert_eq!(runtime.active(), 0);
}

#[tokio::test]
async fn auto_cannot_borrow_a_confirmed_claude_transfer() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let mut config = settings();
    config.features.default_model_id.clear();
    let fixture = Fixture::new(config, 200, true).await;
    for operation in [method::POOL, method::MODEL_RESOLVE] {
        let params = json!({"model":"kiro/auto","service_id":SERVICE,"api_key_id":KEY});
        let Response::Ok { result, .. } =
            crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, operation, params)).await
        else {
            panic!("auto inspection failed");
        };
        assert!(result["failover"].is_null());
        assert_eq!(result["preview"]["transferred"], false);
        assert_eq!(result["preview"]["eligible"], 0);
        if operation == method::MODEL_RESOLVE {
            assert_eq!(result["available"], false);
            assert!(result["resolved_model"].is_null());
        }
    }
    for (path, model) in [
        ("/v1/messages", "auto"),
        ("/v1/chat/completions", "kiro/auto"),
        ("/v1/messages/count_tokens", "auto"),
    ] {
        let (status, body) = fixture.call(path, prompt(model), false).await;
        assert!(!status.is_success(), "{path}: {body}");
    }
    assert!(fixture.wire_models().await.is_empty());
    // Positive control: the same key, service and account can use the approved source.
    let (status, body) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
}

#[tokio::test]
async fn auto_respects_an_explicit_default_without_charging_it_as_a_claude_transfer() {
    let fixture = Fixture::new(settings(), 200, true).await;
    let path = "/v1/messages";
    assert!(!fixture
        .call(path, prompt("auto"), true)
        .await
        .0
        .is_success());
    assert!(fixture.wire_models().await.is_empty());
    let (status, body) = fixture.call(path, prompt("auto"), false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
    let keys = fixture.state.meter.list();
    assert_eq!(keys[0].usage.by_original_model["auto"].requests, 1);
    assert_eq!(keys[0].usage.by_kiro_model[TARGET].requests, 1);
    let logs = fixture.state.stats.snapshot(Some(1));
    assert!(logs.recent_requests[0].model_mapping_rule.is_none());
}

#[tokio::test]
async fn strict_headers_stop_default_fallback_even_without_a_conditional_rule() {
    let mut config = settings();
    config
        .pool
        .untagged
        .as_mut()
        .unwrap()
        .claude
        .failover
        .clear();
    let fixture = Fixture::new(config, 200, true).await;
    for path in [
        "/v1/chat/completions",
        "/v1/messages",
        "/v1/messages/count_tokens",
    ] {
        let (status, result) = fixture.call(path, prompt(SOURCE), true).await;
        assert!(!status.is_success(), "{path}: {result}");
    }
    assert!(fixture.wire_models().await.is_empty());
    let (status, result) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
}

#[tokio::test]
async fn strict_model_does_not_approve_a_replacement_before_account_selection() {
    for group in [None, Some(AccountGroup::NonClaude)] {
        let mut config = settings();
        config
            .pool
            .untagged
            .as_mut()
            .unwrap()
            .claude
            .failover
            .clear();
        config.model_mapping = vec![ModelMappingRule {
            name: "replace-sonnet".into(),
            kind: "replace".into(),
            source_models: vec![SOURCE.into()],
            target_models: vec![TARGET.into()],
            target_account_group: group,
            ..Default::default()
        }];
        let fixture = Fixture::new(config, 200, true).await;
        for path in [
            "/v1/chat/completions",
            "/v1/messages",
            "/v1/messages/count_tokens",
        ] {
            let (status, result) = fixture.call(path, prompt(SOURCE), true).await;
            assert!(!status.is_success(), "{group:?} {path}: {result}");
        }
        assert!(fixture.wire_models().await.is_empty());
        let (status, result) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(fixture.wire_models().await, [TARGET]);
    }
}

#[tokio::test]
async fn strict_weighted_rule_keeps_a_same_model_alias_but_never_enables_zero_weight() {
    for (scheduled, group) in [
        (false, None),
        (true, None),
        (true, Some(AccountGroup::NonClaude)),
    ] {
        for weight in [0, 1] {
            let mut config = settings();
            config
                .pool
                .untagged
                .as_mut()
                .unwrap()
                .claude
                .failover
                .clear();
            if !scheduled {
                config.pool.untagged = None;
            }
            config.model_mapping = vec![ModelMappingRule {
                name: "weighted".into(),
                kind: "loadbalance".into(),
                source_models: vec!["gpt-5-6-sol".into()],
                target_models: vec!["gpt-5.6-luna".into(), format!("kiro/{TARGET}")],
                weights: Some(vec![u32::MAX, weight]),
                target_account_group: group,
                ..Default::default()
            }];
            let fixture = Fixture::new(config, 200, true).await;
            let (status, body) = fixture
                .call("/v1/messages", prompt("kiro/gpt-5-6-sol"), true)
                .await;
            if weight == 0 {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{group:?}: {body}");
                assert!(fixture.wire_models().await.is_empty());
            } else {
                assert_eq!(status, StatusCode::OK, "{group:?}: {body}");
                assert_eq!(fixture.wire_models().await, [TARGET]);
            }
        }
    }
}

#[tokio::test]
async fn weighted_claude_mapping_excludes_a_denied_resolved_version_before_drawing() {
    let mut config = capacity_with_legacy_mapping();
    let requested = "claude-opus-5.6";
    let denied_after_resolution = "claude-sonnet-5.1";
    let allowed = "claude-haiku-4.5";
    config.api_key[0].allowed_models = vec![
        requested.into(),
        denied_after_resolution.into(),
        allowed.into(),
    ];
    config.model_mapping = vec![ModelMappingRule {
        name: "weighted".into(),
        kind: "loadbalance".into(),
        source_models: vec![requested.into()],
        target_models: vec![denied_after_resolution.into(), allowed.into()],
        weights: Some(vec![u32::MAX, 1]),
        ..Default::default()
    }];
    let fixture = Fixture::with_source(config, 200, false).await;
    let pool = fixture.state.pool();
    let source = pool
        .get("source")
        .await
        .unwrap()
        .account
        .read()
        .await
        .clone();
    let now = crosslane_pool::scheduling_time_ms();
    assert!(pool.record_catalog(
        &source,
        CatalogSample::upstream(now, now, vec![SOURCE.into(), allowed.into()])
    ));
    pool.reconcile_schedule().await;
    let (status, body) = fixture.call("/v1/messages", prompt(requested), false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [allowed]);
}

#[tokio::test]
async fn legacy_dispatch_keeps_the_weighted_target_after_version_resolution() {
    let mut config = settings();
    config.pool.untagged = None;
    let selected = "claude-opus-5.6";
    let actual = "claude-opus-5.5";
    let rule = ModelMappingRule {
        name: "weighted".into(),
        kind: "loadbalance".into(),
        source_models: vec![ALIAS.into()],
        target_models: vec![TARGET.into(), selected.into()],
        weights: Some(vec![u32::MAX, 1]),
        ..Default::default()
    };
    // Simulate an earlier draw for the same root. Selecting an account
    // must not change either the weighted branch or its concrete version.
    let root = crosslane_pool::RequestBudget::new();
    root.freeze_mapping(&rule, selected);
    config.model_mapping = vec![rule];
    let fixture = Fixture::new(config, 200, false).await;
    fixture
        .state
        .pool()
        .get("acc_route")
        .await
        .unwrap()
        .set_supported_models([TARGET.into(), actual.into()])
        .await;
    let (status, body) = root
        .scope(fixture.call("/v1/messages", prompt(ALIAS), false))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [actual]);
}

#[tokio::test]
async fn capacity_retry_uses_only_authorized_models_from_the_current_account() {
    const GLOBAL: &str = "claude-sonnet-4.9";
    const LOCAL: &str = "claude-sonnet-4.8";
    for stream in [true, false] {
        for (allowed, disabled) in [(false, false), (true, true), (true, false)] {
            let mut config = settings();
            config.pool.untagged = None;
            config.model_mapping.clear();
            config.features.enable_model_fallback = true;
            config.api_key[0].allowed_models = vec![SOURCE.into(), GLOBAL.into()];
            if allowed {
                config.api_key[0].allowed_models.push(LOCAL.into());
            }
            if disabled {
                config.models.disabled.push(LOCAL.into());
            }
            let fixture = Fixture::new(config, 200, false).await;
            // The global cache includes a version advertised by a different
            // account. This one can serve only the next lower version.
            fixture.state.models.finish_refresh(
                [SOURCE, GLOBAL]
                    .into_iter()
                    .map(|id| discovered_model(id, id, Some(65_536), Some(4_096)))
                    .collect(),
            );
            fixture
                .state
                .pool()
                .get("acc_route")
                .await
                .unwrap()
                .set_supported_models([SOURCE.into(), LOCAL.into()])
                .await;
            fixture.upstream.reset().await;
            let message =
                "Encountered unexpectedly high load when processing the request, please try again.";
            let failure = if stream {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.amazon.eventstream")
                    .set_body_bytes(event(
                        "error",
                        json!({"__type":"MODEL_TEMPORARILY_UNAVAILABLE", "message":message}),
                    ))
            } else {
                ResponseTemplate::new(500).set_body_json(
                    json!({"reason":"MODEL_TEMPORARILY_UNAVAILABLE","message":message}),
                )
            };
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(failure)
                .up_to_n_times(1)
                .mount(&fixture.upstream)
                .await;
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(event(
                            "assistantResponseEvent",
                            json!({"content":"fallback ok"}),
                        )),
                )
                .mount(&fixture.upstream)
                .await;
            let mut body = prompt(SOURCE);
            body["stream"] = stream.into();
            let response = fixture.call_response("/v1/messages", body, false).await;
            let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let expected = if allowed && !disabled {
                vec![SOURCE, LOCAL]
            } else {
                vec![SOURCE]
            };
            assert_eq!(
                fixture.wire_models().await,
                expected,
                "stream={stream} allowed={allowed} disabled={disabled}"
            );
            let rows = fixture
                .state
                .stats
                .follow(None, 1, 3000, None, None, None)
                .await;
            assert_eq!(rows[0].model_path, expected);
        }
    }
}

#[tokio::test]
async fn stream_account_switch_rechecks_the_final_wire_model_after_fallback() {
    const LOWER: &str = "claude-sonnet-4.8";
    const OTHER: &str = "claude-sonnet-4.7";
    for disabled in [true, false] {
        let mut config = settings();
        config.pool.untagged = None;
        config.model_mapping.clear();
        config.features.enable_model_fallback = true;
        config.upstream.max_retries = 2;
        if disabled {
            config.models.disabled.push(OTHER.into());
        }
        let fixture = Fixture::new(config, 200, false).await;
        let pool = fixture.state.pool();
        let mut accounts = pool.snapshot().await;
        let mut other = account_with_usage("other", "other@example.invalid", true, None);
        other.machine_id = "d".repeat(64);
        other.profile_arn =
            Some("arn:aws:codewhisperer:us-east-1:111111111111:profile/other".into());
        accounts.push(other);
        pool.replace_accounts(accounts).await;
        pool.get("acc_route")
            .await
            .unwrap()
            .set_supported_models([SOURCE.into(), LOWER.into()])
            .await;
        pool.get("other")
            .await
            .unwrap()
            .set_supported_models([OTHER.into()])
            .await;
        fixture.upstream.reset().await;
        Mock::given(method("POST")).and(path("/generateAssistantResponse"))
            .respond_with(ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(event("error", json!({"__type":"MODEL_TEMPORARILY_UNAVAILABLE",
                    "message":"Encountered unexpectedly high load when processing the request, please try again."}))))
            .mount(&fixture.upstream).await;
        let mut body = prompt(SOURCE);
        body["stream"] = true.into();
        let response = fixture.call_response("/v1/messages", body, false).await;
        let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let expected = if disabled {
            vec![SOURCE, LOWER]
        } else {
            vec![SOURCE, LOWER, OTHER]
        };
        assert_eq!(fixture.wire_models().await, expected);
        let rows = fixture
            .state
            .stats
            .follow(None, 1, 3000, None, None, None)
            .await;
        assert_eq!(rows[0].model_path, expected);
        if !disabled {
            let steps = serde_json::to_value(&rows[0].model_steps).unwrap();
            assert_eq!(steps[2]["reason"], "version_fallback");
            assert_eq!(steps[2]["trigger"], "account_retry");
        }
    }
}

#[tokio::test]
async fn cold_stream_retry_sends_the_new_accounts_credit_mapping() {
    use crosslane_core::account::{Subscription, SubscriptionKind, Usage};

    const NEW: &str = "partner-chat-2";
    let mut config = settings();
    config.pool.untagged = None;
    config.upstream.max_retries = 1;
    config.features.enable_model_fallback = false;
    config.model_mapping = vec![ModelMappingRule {
        name: "low-balance".into(),
        kind: "replace".into(),
        source_models: vec![SOURCE.into()],
        target_models: vec![NEW.into()],
        max_remaining_credit_percent: Some(75.0),
        ..Default::default()
    }];
    let fixture = Fixture::new(config, 200, false).await;
    // Both accounts are awaiting discovery. Only the second account matches
    // the credit rule, whose target is newer than the built-in catalog.
    let accounts = [("first", 0.0), ("second", 50.0)].map(|(id, current)| {
        let mut account = account_with_usage(
            id,
            &format!("{id}@example.invalid"),
            true,
            Some(Usage {
                current,
                limit: 100.0,
                overage_cap: None,
                percent_used: current,
                updated_at: 1,
                next_reset_date: None,
            }),
        );
        account.subscription = Some(Subscription {
            kind: SubscriptionKind::Pro,
            title: None,
            raw_type: None,
            expires_at: None,
            days_remaining: None,
        });
        account.machine_id = if id == "first" { "a" } else { "b" }.repeat(64);
        account.profile_arn = Some(format!(
            "arn:aws:codewhisperer:us-east-1:111111111111:profile/{id}"
        ));
        account
    });
    fixture.state.pool().replace_accounts(accounts.into()).await;
    Mock::given(method("POST")).and(path("/generateAssistantResponse"))
        .respond_with(ResponseTemplate::new(200)
            .insert_header("content-type", "application/vnd.amazon.eventstream")
            .set_body_bytes(event("error", json!({"__type":"MODEL_TEMPORARILY_UNAVAILABLE",
                "message":"Encountered unexpectedly high load when processing the request, please try again."}))))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&fixture.upstream).await;
    let mut body = prompt(SOURCE);
    body["stream"] = true.into();
    let response = fixture.call_response("/v1/messages", body, false).await;
    let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let rows = fixture
        .state
        .stats
        .follow(None, 1, 3000, None, None, None)
        .await;
    assert_eq!(rows[0].model_path, [SOURCE, NEW]);
    assert_eq!(fixture.wire_models().await, rows[0].model_path);
    let steps = serde_json::to_value(&rows[0].model_steps).unwrap();
    assert_eq!(steps[1]["rule"], "low-balance");
}

#[tokio::test]
async fn count_tokens_keeps_the_service_catalog_choice_on_the_legacy_pool() {
    let mut config = settings();
    config.pool.untagged = None;
    config.model_mapping.clear();
    let requested = "claude-opus-5.6";
    let actual = "claude-opus-5.5";
    config.api_key[0].allowed_models = vec![requested.into(), actual.into()];
    let fixture = Fixture::new(config, 200, false).await;
    // The global cache still contains only the unrelated default.
    fixture
        .state
        .pool()
        .get("acc_route")
        .await
        .unwrap()
        .set_supported_models(["claude-opus-5".into(), actual.into()])
        .await;
    for path in ["/v1/messages", "/v1/messages/count_tokens"] {
        let (status, body) = fixture.call(path, prompt(requested), false).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    assert_eq!(fixture.wire_models().await, [actual]);
    let (status, _) = fixture
        .call("/v1/messages/count_tokens", prompt(requested), true)
        .await;
    assert!(!status.is_success());
}

async fn tagged_credit_fixture() -> Fixture {
    use crosslane_core::account::Usage;

    let mut config = settings();
    config
        .pool
        .untagged
        .as_mut()
        .unwrap()
        .claude
        .failover
        .clear();
    config.proxy_service[0].account_tag = Some(String::from("manual").into());
    config.upstream.max_retries = 1;
    config.webhook.push(
        serde_json::from_value(json!({
            "name":"models","enabled":true,"kind":"custom","url":"http://127.0.0.1:9/unused",
            "events":["account-model-unavailable"]
        }))
        .unwrap(),
    );
    config.model_mapping = vec![ModelMappingRule {
        name: "credit-override".into(),
        kind: "replace".into(),
        source_models: vec![SOURCE.into()],
        target_models: vec![TARGET.into()],
        max_remaining_credit_percent: Some(90.0),
        ..Default::default()
    }];
    let fixture = Fixture::new(config, 200, true).await;
    let pool = fixture.state.pool();
    let mut accounts = pool.snapshot().await;
    for i in 1..=2 {
        let id = format!("acc_manual_{i}");
        let mut account = account_with_usage(
            &id,
            &format!("{id}@example.invalid"),
            true,
            Some(Usage {
                current: 50.0,
                limit: 100.0,
                overage_cap: None,
                percent_used: 50.0,
                updated_at: 1,
                next_reset_date: None,
            }),
        );
        account.machine_id = i.to_string().repeat(64);
        account.tags.push("manual".into());
        account.profile_arn = Some(format!(
            "arn:aws:codewhisperer:us-east-1:111111111111:profile/{id}"
        ));
        accounts.push(account);
    }
    pool.replace_accounts(accounts).await;
    for id in ["acc_manual_1", "acc_manual_2"] {
        pool.get(id)
            .await
            .unwrap()
            .set_supported_models([SOURCE.into(), TARGET.into()])
            .await;
    }
    pool.reconcile_schedule().await;
    fixture
}

#[tokio::test]
async fn tagged_credit_mapping_reports_the_wire_model_on_terminal_denial() {
    for stream in [false, true] {
        let fixture = tagged_credit_fixture().await;
        fixture.upstream.reset().await;
        Mock::given(method("POST"))
            .and(path("/generateAssistantResponse"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.amazon.eventstream")
                    .set_body_bytes(event(
                        "messageMetadataEvent",
                        json!({"stopReason":"MODEL_ACCESS_REVOKED"}),
                    )),
            )
            .expect(1)
            .mount(&fixture.upstream)
            .await;
        let mut request = prompt(SOURCE);
        request["stream"] = json!(stream);
        let response = fixture
            .call_response("/v1/chat/completions", request, false)
            .await;
        let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(fixture.wire_models().await, [TARGET]);
        fixture.state.model_alerts.flush().await;
        let file = fixture.state.paths.data_dir.join("model-alerts.json");
        let alerts: Value = serde_json::from_slice(&tokio::fs::read(file).await.unwrap()).unwrap();
        let failures = alerts["failures"].as_object().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures.values().next().unwrap(),
            &json!([TARGET]),
            "stream={stream}"
        );
    }
}

#[tokio::test]
async fn strict_tagged_retry_does_not_apply_credit_mapping_after_rejection() {
    let fixture = tagged_credit_fixture().await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(event("throttlingError", json!({"message":"slow down"}))),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&fixture.upstream)
        .await;
    let mut body = prompt(SOURCE);
    body["stream"] = json!(true);
    let response = fixture
        .call_response("/v1/chat/completions", body, true)
        .await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("pong"), "{text}");
    assert_eq!(fixture.wire_models().await, [SOURCE, SOURCE]);
    let stats = fixture.state.stats.snapshot(Some(5));
    let route = stats.recent_requests[0]
        .diagnostics
        .routing
        .as_ref()
        .unwrap();
    assert_eq!(route["attempts"], 2, "{route}");
    assert_eq!(route["sends"][0]["model"], SOURCE);
    assert_eq!(route["sends"][1]["model"], SOURCE);
}

#[tokio::test]
async fn messages_and_token_counts_authorize_both_requested_and_resolved_versions() {
    let requested = "claude-sonnet-5.6";
    for allowed in [vec![requested], vec![SOURCE], vec![requested, SOURCE]] {
        let mut config = settings();
        config
            .pool
            .untagged
            .as_mut()
            .unwrap()
            .claude
            .failover
            .clear();
        config.api_key[0].allowed_models = allowed.iter().copied().map(String::from).collect();
        let fixture = Fixture::with_source(config, 200, false).await;
        let permitted = allowed.len() == 2;
        for path in ["/v1/messages/count_tokens", "/v1/messages"] {
            let (status, result) = fixture.call(path, prompt(requested), false).await;
            if permitted {
                assert_eq!(status, StatusCode::OK, "{path} {result}");
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} {result}");
            }
        }
        if permitted {
            assert_eq!(fixture.wire_models().await, [SOURCE]);
        } else {
            assert!(fixture.wire_models().await.is_empty());
        }
    }
}

#[tokio::test]
async fn strict_requests_never_take_a_tagged_family_substitute() {
    const OLDER: &str = "claude-sonnet-4.6";
    for mixed in [false, true] {
        let mut config = settings();
        config.model_mapping.clear();
        config
            .pool
            .untagged
            .as_mut()
            .unwrap()
            .claude
            .failover
            .clear();
        config.proxy_service[0].account_tag = Some(String::from("manual").into());
        if mixed {
            // Explicitly include the existing untagged account. The tag
            // selector also picks up the manual account imported below.
            config.proxy_service[0].account_ids.push("acc_route".into());
        }
        let fixture = Fixture::new(config, 200, true).await;
        let mut account = account_with_usage("acc_manual", "manual@example.invalid", true, None);
        account.machine_id = "1".repeat(64);
        account.tags.push("manual".into());
        account.profile_arn =
            Some("arn:aws:codewhisperer:us-east-1:111111111111:profile/manual".into());
        let pool = fixture.state.pool();
        let mut accounts = pool.snapshot().await;
        accounts.push(account);
        pool.replace_accounts(accounts).await;
        pool.get("acc_manual")
            .await
            .unwrap()
            .set_supported_models([OLDER.to_owned()])
            .await;
        pool.reconcile_schedule().await;
        for path in [
            "/v1/chat/completions",
            "/v1/messages",
            "/v1/messages/count_tokens",
        ] {
            let (status, body) = fixture.call(path, prompt(SOURCE), true).await;
            assert!(!status.is_success(), "mixed={mixed} {path}: {body}");
        }
        assert!(fixture.wire_models().await.is_empty());
        let (status, body) = fixture
            .call("/v1/messages", prompt("claude-sonnet-4-6"), true)
            .await;
        assert_eq!(status, StatusCode::OK, "mixed={mixed}: {body}");
        assert_eq!(fixture.wire_models().await, [OLDER]);
        let (status, body) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
        assert_eq!(status, StatusCode::OK, "mixed={mixed}: {body}");
        assert_eq!(fixture.wire_models().await, [OLDER, OLDER]);
    }
}

#[tokio::test]
async fn unsent_rejections_preserve_mapping_and_version_resolution() {
    let requested = "claude-sonnet-5.6";
    for credit_limit in [true, false] {
        let mut config = settings();
        config.pool.untagged = None;
        config.context.auto_compact_on_overflow = false;
        config.model_mapping = vec![ModelMappingRule {
            name: "to-sonnet".into(),
            source_models: vec![ALIAS.into()],
            target_models: vec![requested.into()],
            ..Default::default()
        }];
        if credit_limit {
            config.api_key[0].credits_limit = Some(0.000_001);
        }
        let fixture = Fixture::new(config, 200, false).await;
        fixture
            .state
            .pool()
            .get("acc_route")
            .await
            .unwrap()
            .set_supported_models([SOURCE.into()])
            .await;
        let window = if credit_limit { 65_536 } else { 8 };
        fixture.state.models.finish_refresh(vec![discovered_model(
            SOURCE,
            SOURCE,
            Some(window),
            Some(4096),
        )]);
        for path in ["/v1/messages", "/v1/chat/completions"] {
            let mut input = prompt(ALIAS);
            input["messages"][0]["content"] = "long context ".repeat(256).into();
            let (status, result) = fixture.call(path, input, false).await;
            assert_eq!(
                status,
                if credit_limit {
                    StatusCode::TOO_MANY_REQUESTS
                } else if cfg!(feature = "crs") && path == "/v1/messages" {
                    assert_eq!(result["error"]["status"], 400);
                    StatusCode::OK
                } else {
                    StatusCode::BAD_REQUEST
                },
                "{path}: {result}"
            );
            let stats = fixture.state.stats.snapshot(Some(1));
            let row = &stats.recent_requests[0];
            assert_eq!(
                row.model_path,
                [ALIAS, requested, SOURCE],
                "{path} credit={credit_limit}"
            );
            let steps = serde_json::to_value(&row.model_steps).unwrap();
            assert_eq!(steps[1]["rule"], "to-sonnet");
            assert_eq!(steps[2]["reason"], "version_fallback");
            assert!(row.attempts.is_empty());
        }
        assert!(fixture.wire_models().await.is_empty());
    }
}

#[tokio::test]
async fn retain_the_original_request_when_only_the_resolved_version_matches_failover() {
    let fixture = Fixture::with_source(overflow_settings(), 200, false).await;
    let config = fixture.state.config.current();
    let service = crate::http::ServiceHttpState {
        app: fixture.state.clone(),
        service: Arc::new(config.proxy_service[0].clone()),
        allowed_api_key_ids: Arc::new(HashSet::from([KEY.into()])),
    };
    let key = AuthenticatedApiKey {
        id: KEY.into(),
        skip_user_agent_check: true,
        allowed_providers: vec![],
        allowed_models: vec![],
    };
    let input = prompt("claude-sonnet-5.6");
    let provider = super::super::provider_gateway::select_provider_route(
        &config,
        &service.service,
        Some(&key),
        &input.to_string().into(),
        ErrorFormat::Claude,
        false,
        true,
    )
    .ok()
    .unwrap();
    let (class, keep_original) = classify(
        &service,
        &provider,
        Some(&key),
        ProviderProtocol::ClaudeMessages,
        &HeaderMap::new(),
        &ClientContext::default(),
        Some(&input),
    );
    assert!(!class.is_empty());
    assert!(keep_original);
}

#[tokio::test]
async fn confirmed_empty_group_preserves_credit_errors_without_reserving_or_sending() {
    let mut config = settings();
    config.api_key[0].credits_limit = Some(0.000_001);
    let fixture = Fixture::new(config, 200, true).await;
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let (status, result) = fixture.call(path, prompt(SOURCE), false).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{path}: {result}");
    }
    let keys = fixture.state.meter.list();
    assert_eq!(keys[0].reserved_credits, 0.);
    assert_eq!(keys[0].usage.total_requests, 0);
    assert_eq!(
        fixture
            .state
            .pool()
            .get("acc_route")
            .await
            .unwrap()
            .active(),
        0
    );
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn failed_transfer_is_not_submitted_twice_or_replayed_to_another_model() {
    let fixture = Fixture::new(settings(), 503, true).await;
    let (status, result) = fixture
        .call("/v1/chat/completions", prompt(SOURCE), false)
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{result}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
    assert_eq!(
        fixture
            .state
            .pool()
            .get("acc_route")
            .await
            .unwrap()
            .active(),
        0
    );
}

fn capacity_with_legacy_mapping() -> Config {
    let mut config = settings();
    let policy = config.pool.untagged.as_mut().unwrap();
    policy.claude.failover.clear();
    policy.transfer_target.clear();
    config.features.default_model_id.clear();
    config.model_mapping = vec![ModelMappingRule {
        name: "old".into(),
        source_models: vec!["claude*".into()],
        target_models: vec!["gpt-5.6-terra".into()],
        ..Default::default()
    }];
    config
}

#[tokio::test]
async fn capacity_respects_account_credit_overrides_and_strict_requests() {
    use crosslane_core::account::Usage;
    let mut config = capacity_with_legacy_mapping();
    let cheaper = "claude-haiku-4.5";
    config.model_mapping.push(ModelMappingRule {
        name: "credit".into(),
        priority: 10,
        source_models: vec![SOURCE.into()],
        // Even late rules match against the selected account's real catalog.
        target_models: vec!["claude-haiku-4.6".into()],
        max_remaining_credit_percent: Some(75.0),
        ..Default::default()
    });
    let fixture = Fixture::with_source(config, 200, false).await;
    let pool = fixture.state.pool();
    let mut accounts = pool.snapshot().await;
    let source = accounts.iter_mut().find(|a| a.id == "source").unwrap();
    source.usage = Some(Usage {
        current: 50.0,
        limit: 100.0,
        overage_cap: None,
        percent_used: 50.0,
        updated_at: 1,
        next_reset_date: None,
    });
    let source = source.clone();
    pool.replace_accounts(accounts).await;
    pool.get("source")
        .await
        .unwrap()
        .set_supported_models([SOURCE.into(), cheaper.into()])
        .await;
    let now = crosslane_pool::scheduling_time_ms();
    assert!(pool.record_catalog(
        &source,
        CatalogSample::upstream(now, now, vec![SOURCE.into(), cheaper.into()])
    ));
    pool.reconcile_schedule().await;
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let params = json!({"model":SOURCE,"service_id":SERVICE,"api_key_id":KEY});
    let Response::Ok { result, .. } = crate::admin::handlers::dispatch(
        &fixture.state,
        Rpc::new(1, method::MODEL_RESOLVE, params),
    )
    .await
    else {
        panic!("resolution failed")
    };
    assert_eq!(result["resolved_model"], cheaper, "{result}");
    for strict in [false, true] {
        let (status, body) = fixture
            .call("/v1/chat/completions", prompt(SOURCE), strict)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(fixture.wire_models().await, [cheaper, SOURCE]);
}

#[tokio::test]
async fn capacity_keeps_the_local_draw_of_a_cross_provider_override() {
    use crosslane_core::config::ProviderConfig;
    let mut config = capacity_with_legacy_mapping();
    config.provider = vec![
        ProviderConfig::default(),
        ProviderConfig {
            id: "copilot".into(),
            kind: "copilot".into(),
            enabled: true,
            ..Default::default()
        },
    ];
    config.provider[0].routing.allow_cross_provider_fallback = true;
    config.proxy_service[0].allowed_providers = vec!["kiro".into(), "copilot".into()];
    config.api_key[0].allowed_providers = config.proxy_service[0].allowed_providers.clone();
    config.model_mapping.push(ModelMappingRule {
        name: "mixed".into(),
        priority: 10,
        kind: "loadbalance".into(),
        source_models: vec![SOURCE.into()],
        target_models: vec![format!("kiro/{TARGET}"), "copilot/gpt-test".into()],
        weights: Some(vec![1, 0]),
        ..Default::default()
    });
    config.validate().unwrap();
    let fixture = Fixture::new(config.clone(), 200, true).await;
    let (status, body) = fixture
        .call(
            "/v1/chat/completions",
            prompt(&format!("kiro/{SOURCE}")),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [TARGET]);

    config.model_mapping[1].weights = Some(vec![0, 1]);
    config.api_key[0].allowed_models = vec!["copilot/gpt-test".into()];
    let denied = Fixture::new(config, 200, true).await;
    let (status, body) = denied
        .call(
            "/v1/chat/completions",
            prompt(&format!("kiro/{SOURCE}")),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(denied.wire_models().await.is_empty());
}

#[tokio::test]
async fn capacity_discovery_keeps_the_group_override_after_the_blanket_map() {
    let mut config = capacity_with_legacy_mapping();
    config.model_mapping.push(ModelMappingRule {
        name: "special".into(),
        priority: 10,
        kind: "alias".into(),
        source_models: vec![SOURCE.into()],
        target_models: vec![TARGET.into()],
        target_account_group: Some(AccountGroup::NonClaude),
        ..Default::default()
    });
    config.validate().unwrap();
    let fixture = Fixture::new(config, 200, true).await;
    let (_, models) = fixture.call("/v1/models", Value::Null, false).await;
    assert!(
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == SOURCE),
        "{models}"
    );
    let (status, body) = fixture
        .call("/v1/chat/completions", prompt(SOURCE), false)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
}

#[tokio::test]
async fn observe_preserves_legacy_mapping_and_weighted_execution_filters_unavailable_models() {
    let mut config = settings();
    config.features.default_model_id.clear();
    config.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    config.model_mapping[0].target_models = vec!["gpt-5.6-luna".into()];
    config.model_mapping.push(ModelMappingRule {
        name: "ordinary".into(),
        kind: "alias".into(),
        source_models: vec![ALIAS.into()],
        target_models: vec![TARGET.into()],
        priority: 10,
        ..Default::default()
    });
    let fixture = Fixture::new(config, 200, false).await;
    let (_, models) = fixture.call("/v1/models", Value::Null, false).await;
    assert_eq!(models["data"].as_array().unwrap().len(), 1, "{models}");
    let (status, result) = fixture
        .call("/v1/chat/completions", prompt(ALIAS), false)
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(fixture.wire_models().await, [TARGET]);

    let mut config = settings();
    let rule = ModelMappingRule {
        name: "weighted".into(),
        kind: "loadbalance".into(),
        source_models: vec!["balanced".into()],
        target_models: vec!["gpt-5.6-luna".into(), TARGET.into()],
        weights: Some(vec![u32::MAX, 1]),
        target_account_group: Some(AccountGroup::NonClaude),
        ..Default::default()
    };
    config.model_mapping.push(rule);
    let fixture = Fixture::new(config, 200, true).await;
    let (status, result) = fixture
        .call("/v1/chat/completions", prompt("kiro/balanced"), false)
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["model"], "kiro/balanced");
    assert_eq!(fixture.wire_models().await, [TARGET]);
}

#[tokio::test]
async fn transfers_cannot_take_reserved_claude_request_slots() {
    let mut config = settings();
    config
        .pool
        .untagged
        .as_mut()
        .unwrap()
        .shared
        .reserved_claude_requests = 1;
    let fixture = Fixture::new(config, 200, true).await;
    let gate = &fixture.state.admission;
    gate.set_maximum(2);
    let other = gate.try_acquire().unwrap();
    let config = fixture.state.config.current();
    assert!(other.classify(&config, false));
    assert!(other.clone().classify(&config, false));
    let path = "/v1/chat/completions";
    for model in [TARGET, ALIAS, SOURCE] {
        let (status, result) = fixture.call(path, prompt(model), false).await;
        assert!(!status.is_success(), "{model}: {result}");
        assert_eq!(gate.current(), 1);
    }
    assert!(fixture.wire_models().await.is_empty());
    assert!(other.classify(&config, true));
    let (status, result) = fixture.call(path, prompt(SOURCE), false).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
    drop(other);
    assert_eq!(gate.current(), 0);
}

#[tokio::test]
async fn target_window_and_price_protect_input_without_touching_target() {
    let fixture = Fixture::new(settings(), 200, true).await;
    let path = "/v1/chat/completions";
    let mut request = prompt(SOURCE);
    request["max_tokens"] = json!(8192);
    assert!(!fixture.call(path, request, false).await.0.is_success());
    let mut target = discovered_model(TARGET, TARGET, Some(100_000), Some(8192));
    target.rate_multiplier = Some(2.);
    fixture
        .state
        .models
        .finish_refresh(vec![target, discovered_model(SOURCE, SOURCE, None, None)]);
    assert!(!fixture
        .call(path, prompt(SOURCE), false)
        .await
        .0
        .is_success());
    assert!(fixture.wire_models().await.is_empty());
    assert_eq!(
        fixture
            .state
            .pool()
            .get("acc_route")
            .await
            .unwrap()
            .active(),
        0
    );
}

#[tokio::test]
async fn admin_previews_share_the_serving_route_without_taking_capacity() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let mut config = settings();
    config.model_mapping.push(ModelMappingRule {
        name: "weighted".into(),
        kind: "loadbalance".into(),
        source_models: vec!["balanced".into()],
        target_models: vec!["gpt-5.6-luna".into(), TARGET.into(), "glm-5".into()],
        weights: Some(vec![u32::MAX, 1, 0]),
        target_account_group: Some(AccountGroup::NonClaude),
        ..Default::default()
    });
    let fixture = Fixture::new(config, 200, true).await;
    let pool = fixture.state.pool();
    let initial = pool.schedule_snapshot(SOURCE).unwrap();
    for (source, name, transferred) in [
        ("kiro/kiro-fast", "fast", false),
        ("kiro/balanced", "weighted", false),
        ("anthropic.claude-sonnet-5", "backup", true),
    ] {
        for operation in [method::POOL, method::MODEL_RESOLVE] {
            let scope = json!({"model":source,"service_id":"routing","api_key_id":"route"});
            let response =
                crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, operation, scope))
                    .await;
            let Response::Ok { result, .. } = response else {
                panic!("admin preview failed for {source}");
            };
            assert_eq!(result["service_id"], SERVICE);
            assert_eq!(result["api_key_id"], KEY);
            assert_eq!(result["preview"]["model"], TARGET, "{result}");
            assert_eq!(result["preview"]["transferred"], transferred, "{result}");
            assert_eq!(result["preview"]["group"], "non_claude");
            assert_eq!(result["preview"]["eligible"], 1);
            assert_eq!(result["accounts"][0]["account_name"], "");
            for secret in ["example.invalid", "sk-test-route"] {
                assert!(!result.to_string().contains(secret));
            }
            if operation == method::MODEL_RESOLVE {
                assert_eq!(result["mapping_rule"], name);
                assert_eq!(result["resolved_model"], TARGET);
                assert_eq!(result["matched_accounts"], 1);
                assert_eq!(result["available"], true);
            } else {
                assert_eq!(result["accounts"][0]["eligible"], true);
                assert_eq!(result["schedule"]["scoped"], true);
                assert!(result["schedule"]["failover"].is_null());
            }
        }
    }
    let params = json!({"input_model":"balanced","mapping":"weighted","model":"glm-5",
        "target_account_group":"non_claude","service_id":SERVICE});
    let Response::Ok { result, .. } =
        crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, method::POOL, params)).await
    else {
        panic!()
    };
    assert_eq!(result["preview"]["eligible"], 0);
    assert_eq!(result["accounts"][0]["eligible"], false);
    assert!(fixture.wire_models().await.is_empty());
    assert_eq!(pool.get("acc_route").await.unwrap().active(), 0);
    assert_eq!(fixture.state.meter.list()[0].usage.total_requests, 0);
    let after = pool.schedule_snapshot(SOURCE).unwrap();
    assert_eq!(
        initial["metrics"]["overall"]["counts"],
        after["metrics"]["overall"]["counts"]
    );
    assert_eq!(initial["transfers"], after["transfers"]);
}

#[tokio::test]
async fn legacy_alias_is_bound_to_the_authenticated_rule_until_delivery() {
    let mut config = settings();
    config.model_mapping.push(ModelMappingRule {
        name: "ordinary".into(),
        kind: "alias".into(),
        source_models: vec!["native".into()],
        target_models: vec![TARGET.into()],
        ..Default::default()
    });
    let fixture = Fixture::new(config.clone(), 200, true).await;
    let ids = HashSet::from(["acc_route".to_owned()]);
    let (mapping, route) = fixture
        .state
        .inspect_kiro_route(
            &config,
            &config.proxy_service[0],
            Some(&config.api_key[0]),
            &ids,
            "kiro/native",
            None,
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(mapping.mapped, TARGET);
    assert_eq!(mapping.rule_index, Some(1));
    assert_eq!(route.source, "native");
    assert_eq!(route.legacy_mapping.as_deref(), Some("ordinary"));
    let pool = fixture.state.pool();
    assert_eq!(pool.preview_route(TARGET, &ids, &route).await.eligible, 1);
    config.model_mapping.last_mut().unwrap().target_models = vec!["glm-5".into()];
    pool.apply_policy(&config);
    let stale = pool.preview_route(TARGET, &ids, &route).await;
    assert_eq!(stale.reason, "policy_changed");
    assert_eq!(stale.eligible, 0);
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn intercepted_source_never_advertises_an_unusable_failover_or_bypasses_the_source_acl() {
    let mut config = settings();
    config.features.default_model_id.clear();
    config.model_mapping.push(ModelMappingRule {
        name: "intercept".into(),
        kind: "alias".into(),
        source_models: vec![SOURCE.into()],
        target_models: vec!["gpt-5.6-luna".into()],
        ..Default::default()
    });
    let fixture = Fixture::new(config.clone(), 200, true).await;
    let (status, models) = fixture.call("/v1/models", Value::Null, false).await;
    assert_eq!(status, StatusCode::OK, "{models}");
    assert!(models["data"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["id"] != SOURCE));
    let (status, _) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
    assert!(!status.is_success());
    assert!(fixture.wire_models().await.is_empty());

    config.model_mapping.last_mut().unwrap().target_models = vec![TARGET.into()];
    config.api_key[0].allowed_models = vec![TARGET.into()];
    let fixture = Fixture::new(config, 200, true).await;
    for path in [
        "/v1/chat/completions",
        "/v1/messages",
        "/v1/messages/count_tokens",
    ] {
        let (status, response) = fixture.call(path, prompt(SOURCE), false).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {response}");
    }
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn pool_tables_opt_in_to_visible_names_without_changing_shared_snapshots() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let fixture = Fixture::new(settings(), 200, true).await;
    for service in [None, Some(SERVICE)] {
        for names in [true, false] {
            let params =
                json!({"model":ALIAS, "service_id":service, "include_account_names":names});
            let Response::Ok { result, .. } =
                crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, method::POOL, params))
                    .await
            else {
                panic!("pool lookup failed")
            };
            for row in [&result["accounts"][0], &result["schedule"]["accounts"][0]] {
                assert_eq!(row["account_id"], "acc_route");
                if names {
                    assert_eq!(row["account_name"], "gpt@example.invalid");
                } else {
                    assert!(row["account_name"].as_str().unwrap_or_default().is_empty());
                }
            }
            assert!(!result["diagnostics"]
                .to_string()
                .contains("example.invalid"));
        }
        let params = json!({"model":ALIAS, "service_id":service, "include_account_names":true});
        let Response::Ok { result, .. } = crate::admin::handlers::dispatch(
            &fixture.state,
            Rpc::new(1, method::MODEL_RESOLVE, params),
        )
        .await
        else {
            panic!("model lookup failed")
        };
        assert_eq!(result["accounts"][0]["account_name"], "gpt@example.invalid");
    }
    assert!(!fixture
        .state
        .pool()
        .schedule_snapshot(SOURCE)
        .unwrap()
        .to_string()
        .contains("example.invalid"));
}

#[tokio::test]
async fn disabled_mapping_target_does_not_resolve_back_to_the_requested_model() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    for observe in [false, true] {
        let mut config = settings();
        config.pool.untagged = observe.then(UntaggedConfig::default);
        config.models.disabled = vec![SOURCE.into()];
        config.model_mapping = vec![ModelMappingRule {
            name: "disabled-target".into(),
            kind: "replace".into(),
            source_models: vec![TARGET.into()],
            target_models: vec![SOURCE.into()],
            ..Default::default()
        }];
        let fixture = Fixture::new(config, 200, true).await;
        for service in [None, Some(SERVICE)] {
            let params = json!({"model":TARGET, "service_id":service});
            let Response::Ok { result, .. } = crate::admin::handlers::dispatch(
                &fixture.state,
                Rpc::new(1, method::MODEL_RESOLVE, params),
            )
            .await
            else {
                panic!("resolve failed")
            };
            assert_eq!(result["matched_accounts"], 0, "{result}");
            assert!(result["resolved_model"].is_null());
            assert_eq!(result["accounts"][0]["error"], "model_disabled");
            assert_eq!(result["accounts"][0]["schedulable"], false);
        }
    }
}

#[tokio::test]
async fn empty_service_previews_never_borrow_or_disclose_global_accounts() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let mut config = settings();
    config.proxy_service[0].excluded_account_ids = vec!["kiro/acc_route".into()];
    let fixture = Fixture::new(config, 200, true).await;
    for operation in [method::POOL, method::MODEL_RESOLVE] {
        for params in [
            json!({"model":ALIAS,"service_id":SERVICE}),
            json!({"model":ALIAS,"api_key_id":KEY,"explain":true}),
            json!({"model":ALIAS,"service_id":SERVICE,"include_account_names":true}),
        ] {
            let Response::Ok { result, .. } =
                crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, operation, params))
                    .await
            else {
                panic!()
            };
            assert_eq!(result["api_key_id"], KEY);
            if result["service_id"] == "" {
                assert_eq!(result["key_scope_filtered"], true);
            }
            assert_eq!(result["accounts"], json!([]));
            assert_eq!(result["preview"]["eligible"], 0);
            assert!(!result.to_string().contains("acc_route"));
            assert!(!result.to_string().contains("example.invalid"));
            if operation == method::MODEL_RESOLVE {
                assert_eq!(result["available"], false);
            } else {
                assert_eq!(result["ready_accounts"], 0);
            }
        }
    }
}

#[tokio::test]
async fn transferred_generation_failures_inside_http_200_stop_new_transfers() {
    for stream in [false, true] {
        for (kind, payload) in [
            ("metadataEvent", json!({"stopReason":"ERROR"})),
            (
                "error",
                json!({"__type":"InternalServerException","message":"internal error"}),
            ),
        ] {
            let fixture = Fixture::new(settings(), 200, true).await;
            fixture.upstream.reset().await;
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(event(kind, payload)),
                )
                .mount(&fixture.upstream)
                .await;
            let mut body = prompt(SOURCE);
            body["stream"] = json!(stream);
            let response = fixture
                .call_response("/v1/chat/completions", body, false)
                .await;
            let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            assert_eq!(fixture.wire_models().await, [TARGET]);
            let again = fixture
                .call("/v1/chat/completions", prompt(SOURCE), false)
                .await;
            assert!(!again.0.is_success());
            assert_eq!(
                fixture.wire_models().await,
                [TARGET],
                "{kind} stream={stream}"
            );
            assert_terminal_released(&fixture).await;
        }
    }
}

fn overflow_settings() -> Config {
    use crosslane_core::config::{PartialMode, PartialTrigger, ShortagePolicy};
    let mut config = settings();
    let policy = config.pool.untagged.as_mut().unwrap();
    policy.rotation.shortage_policy = ShortagePolicy::Adaptive;
    let rule = &mut policy.claude.failover[0];
    rule.when = FailoverWhen::Never;
    rule.allow_empty_start = false;
    rule.partial.mode = PartialMode::Overflow;
    rule.partial.triggers = vec![PartialTrigger::CapacityShortage];
    config
}

impl Fixture {
    async fn with_source(config: Config, status: u16, exhausted: bool) -> Self {
        config.validate().unwrap();
        let fixture = Self::new(config, status, false).await;
        let pool = fixture.state.pool();
        let mut accounts = pool.snapshot().await;
        let mut source = account_with_usage("source", "source@example.invalid", true, None);
        source.machine_id = "b".repeat(64);
        source.profile_arn =
            Some("arn:aws:codewhisperer:us-east-1:111111111111:profile/source".into());
        source.credit_exhausted = exhausted;
        accounts.push(source.clone());
        pool.replace_accounts(accounts).await;
        pool.get("source")
            .await
            .unwrap()
            .set_supported_models([SOURCE.into()])
            .await;
        let now = crosslane_pool::scheduling_time_ms();
        assert!(pool.record_catalog(
            &source,
            CatalogSample::upstream(now - 1, now, vec![SOURCE.into()])
        ));
        pool.reconcile_schedule().await;
        fixture
    }
}

#[tokio::test]
async fn capacity_shortage_serves_only_authorized_stateless_requests_and_never_replays() {
    for status in [200, 503, 502, 500, 504] {
        let mut config = overflow_settings();
        config.pool.untagged.as_mut().unwrap().claude.failover[0]
            .partial
            .allow_zero_on_duty = true;
        let fixture = Fixture::with_source(config, status, true).await;
        let pool = fixture.state.pool();
        let strict = fixture.call("/v1/messages", prompt(SOURCE), true).await;
        assert!(!strict.0.is_success(), "{strict:?}");
        assert!(fixture.wire_models().await.is_empty());
        let (result, body) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
        assert_eq!(result.as_u16(), status, "{body}");
        assert_eq!(fixture.wire_models().await, [TARGET]);
        if status == 200 {
            assert_eq!(body["model"], SOURCE);
            let keys = fixture.state.meter.list();
            assert_eq!(keys[0].usage.by_kiro_model[TARGET].requests, 1);
            assert_eq!(keys[0].usage.by_original_model[SOURCE].requests, 1);
        } else {
            let again = fixture.call("/v1/messages", prompt(SOURCE), false).await;
            assert!(!again.0.is_success());
            assert_eq!(fixture.wire_models().await, [TARGET], "status {status}");
        }
        assert_eq!(pool.get("acc_route").await.unwrap().active(), 0);
    }
}

#[tokio::test]
async fn direct_credit_mapping_checks_the_source_and_exact_request_on_the_legacy_pool() {
    for (strict, deny_source) in [(true, false), (false, true), (false, false)] {
        let mut config = settings();
        config.pool.untagged = None;
        config.model_mapping = vec![ModelMappingRule {
            name: "direct-credit".into(),
            kind: "direct".into(),
            source_models: vec![SOURCE.into()],
            target_models: vec![TARGET.into()],
            max_remaining_credit_percent: Some(75.0),
            ..Default::default()
        }];
        if deny_source {
            config.api_key[0].allowed_models = vec![TARGET.into()];
        }
        let fixture = Fixture::new(config, 200, true).await;
        let pool = fixture.state.pool();
        let mut accounts = pool.snapshot().await;
        accounts[0].usage = Some(crosslane_core::account::Usage {
            current: 50.0,
            limit: 100.0,
            overage_cap: None,
            percent_used: 50.0,
            updated_at: 1,
            next_reset_date: None,
        });
        pool.replace_accounts(accounts).await;
        pool.get("acc_route")
            .await
            .unwrap()
            .set_supported_models([SOURCE.into(), TARGET.into()])
            .await;
        let (status, body) = fixture.call("/v1/messages", prompt(SOURCE), strict).await;
        if strict || deny_source {
            assert!(
                !status.is_success(),
                "strict={strict}, denied={deny_source}: {body}"
            );
            assert!(fixture.wire_models().await.is_empty());
        } else {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(fixture.wire_models().await, [TARGET]);
        }
    }
}

#[tokio::test]
async fn direct_destination_acl_applies_before_admission_and_discovery() {
    for active in [true, false] {
        let mut config = capacity_with_legacy_mapping();
        config.model_mapping = vec![ModelMappingRule {
            name: "pin".into(),
            kind: "direct".into(),
            source_models: vec![SOURCE.into()],
            target_models: vec![TARGET.into()],
            ..Default::default()
        }];
        config.api_key[0].allowed_models = vec![SOURCE.into()];
        let fixture = if active {
            Fixture::with_source(config, 200, false).await
        } else {
            config.pool.untagged = None;
            let fixture = Fixture::new(config, 200, false).await;
            fixture
                .state
                .pool()
                .get("acc_route")
                .await
                .unwrap()
                .set_supported_models([SOURCE.into(), TARGET.into()])
                .await;
            fixture
        };
        fixture
            .state
            .models
            .finish_refresh(vec![discovered_model(SOURCE, SOURCE, None, None)]);
        let (status, models) = fixture.call("/v1/models", Value::Null, false).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = fixture.call("/v1/messages", prompt(SOURCE), false).await;
        assert!(fixture.wire_models().await.is_empty());
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}, listed={models}");
        assert!(
            !models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == SOURCE),
            "{models}"
        );
    }
}

#[tokio::test]
async fn weighted_explanation_reports_only_branch_specific_fallback_candidates() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let mut config = capacity_with_legacy_mapping();
    config.model_mapping[0].api_key_ids = Some(vec![KEY.into()]);
    config.model_mapping.push(ModelMappingRule {
        name: "weighted".into(),
        kind: "loadbalance".into(),
        source_models: vec!["claude-opus*".into()],
        target_models: vec![SOURCE.into(), "claude-opus-5".into()],
        ..Default::default()
    });
    config.model_mapping.push(ModelMappingRule {
        name: "sonnet-sol".into(),
        kind: "fallback".into(),
        source_models: vec!["claude-sonnet*".into()],
        target_models: vec![TARGET.into()],
        ..Default::default()
    });
    let fixture = Fixture::with_source(config, 200, false).await;
    let params =
        json!({"model":"claude-opus-5","service_id":SERVICE,"api_key_id":KEY,"explain":true});
    let Response::Ok { result, .. } =
        crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, method::POOL, params)).await
    else {
        panic!()
    };
    let d = &result["diagnostics"]["routing"];
    assert_eq!(d["decision"], "weighted", "{d}");
    let applies = |v: &Value| {
        v["candidates"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|c| c["rule"] == "sonnet-sol" && c["reason"] == "matched")
        })
    };
    assert!(applies(&d["paths"][0]["routing"]), "{d}");
    assert!(!applies(&d["paths"][1]["routing"]));
    assert!(!applies(d));

    // Supplying just this service would implicitly select its only key.
    let incomplete = json!({"model":"claude-opus-5","explain":true});
    let Response::Ok { result, .. } =
        crate::admin::handlers::dispatch(&fixture.state, Rpc::new(2, method::POOL, incomplete))
            .await
    else {
        panic!()
    };
    let d = &result["diagnostics"]["routing"];
    assert_eq!(d["decision"], "undetermined", "{d}");
    assert_eq!(d["mapping_rule"], "weighted", "{d}");
    assert_eq!(d["blocked_by"], "missing_scope");
    assert!(d["scheduled_model"].is_null(), "{d}");
    assert!(d["fallback_rule"].is_null());
    assert!(d["predicted_model"].is_null());
}

#[tokio::test]
async fn weighted_explanation_keeps_unavailable_group_paths_without_exposing_forbidden_ones() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let mut config = settings();
    config.model_mapping.push(ModelMappingRule {
        name: "empty".into(),
        kind: "loadbalance".into(),
        source_models: vec!["balanced".into()],
        target_models: vec!["gpt-5.6-absent".into(), "gpt-5.6-private".into()],
        target_account_group: Some(AccountGroup::NonClaude),
        ..Default::default()
    });
    config.api_key[0].allowed_models = vec!["balanced".into(), "gpt-5.6-absent".into()];
    let fixture = Fixture::new(config, 200, true).await;
    let params = json!({"model":"balanced","service_id":SERVICE,"api_key_id":KEY,"explain":true});
    let Response::Ok { result, .. } =
        crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, method::POOL, params)).await
    else {
        panic!()
    };
    let d = &result["diagnostics"]["routing"];
    assert_eq!(d["decision"], "weighted", "{d}");
    assert_eq!(d["paths"].as_array().unwrap().len(), 1);
    assert_eq!(d["paths"][0]["routing"]["decision"], "blocked");
    assert!(!d.to_string().contains("private"));
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn discovery_prefixed_sources_share_acl_with_the_scheduled_model() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    for permitted in [true, false] {
        let mut config = capacity_with_legacy_mapping();
        config.api_key[0].allowed_models = vec![TARGET.into()];
        if permitted {
            config.api_key[0].allowed_models.push("claude*".into());
        }
        let fixture = Fixture::with_source(config, 200, false).await;
        let input = format!("anthropic.{SOURCE}");
        let (status, body) = fixture.call("/v1/messages", prompt(&input), false).await;
        assert_eq!(
            status,
            if permitted {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{body}"
        );
        let params = json!({"model":input,"service_id":SERVICE,"api_key_id":KEY,"explain":true});
        let Response::Ok { result, .. } =
            crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, method::POOL, params))
                .await
        else {
            panic!()
        };
        let d = &result["diagnostics"]["routing"];
        if permitted {
            assert_eq!(d["predicted_model"], SOURCE, "{d}");
            assert_eq!(fixture.wire_models().await, [SOURCE]);
        } else {
            assert_eq!(d["blocked_by"], "model_unauthorized", "{d}");
            assert!(fixture.wire_models().await.is_empty());
        }
    }
}

#[tokio::test]
async fn zero_weight_gpt_does_not_disable_scheduling_of_the_only_claude_target() {
    use crosslane_ipc::protocol::{method, Request as Rpc, Response};
    let mut config = capacity_with_legacy_mapping();
    config.model_mapping.push(ModelMappingRule {
        name: "weighted".into(),
        kind: "loadbalance".into(),
        source_models: vec!["claude-opus*".into()],
        target_models: vec!["gpt-5.6-terra".into(), SOURCE.into()],
        weights: Some(vec![0, 1]),
        ..Default::default()
    });
    config.model_mapping.push(ModelMappingRule {
        name: "sonnet-sol".into(),
        kind: "fallback".into(),
        source_models: vec!["claude-sonnet*".into()],
        target_models: vec![TARGET.into()],
        ..Default::default()
    });
    let fixture = Fixture::with_source(config, 200, true).await;
    let params = json!({"model":"claude-opus-5","service_id":SERVICE,"api_key_id":KEY,"explain":true,"scenario":"shortage"});
    let Response::Ok { result, .. } =
        crate::admin::handlers::dispatch(&fixture.state, Rpc::new(1, method::POOL, params)).await
    else {
        panic!()
    };
    let d = &result["diagnostics"]["routing"];
    assert_eq!(
        d["paths"][0]["routing"]["fallback_rule"], "sonnet-sol",
        "{d}"
    );
    assert_eq!(d["paths"][0]["routing"]["predicted_model"], TARGET, "{d}");
    let (status, body) = fixture
        .call("/v1/messages", prompt("claude-opus-5"), false)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
}

#[tokio::test]
async fn mapped_primary_in_explicit_capacity_list_beats_the_old_blanket_rule() {
    let mut config = capacity_with_legacy_mapping();
    config.pool.capacity_failover.source_models = vec![SOURCE.into()];
    config.pool.capacity_failover.target_model = TARGET.into();
    config.model_mapping[0].target_models = vec![TARGET.into()];
    config.model_mapping.push(ModelMappingRule {
        name: "specific".into(),
        source_models: vec!["claude-opus*".into()],
        target_models: vec![SOURCE.into()],
        ..Default::default()
    });
    let fixture = Fixture::with_source(config.clone(), 200, false).await;
    for (source, expected) in [("claude-opus-5", SOURCE), ("claude-haiku-4.5", TARGET)] {
        let (status, body) = fixture.call("/v1/messages", prompt(source), false).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(fixture.wire_models().await.last().unwrap(), expected);
    }
    // A matching but unapproved branch must not broaden a custom source list.
    config.model_mapping[1].kind = "loadbalance".into();
    config.model_mapping[1]
        .target_models
        .push("claude-haiku-4.5".into());
    let fixture = Fixture::with_source(config, 200, false).await;
    let (status, body) = fixture
        .call("/v1/messages", prompt("claude-opus-5"), false)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.wire_models().await, [TARGET]);
}
