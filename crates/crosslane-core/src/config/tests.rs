use super::*;

#[test]
fn claude_code_review_defaults_and_bounds_are_independent_of_mapping() {
    let config: Config = toml::from_str("").unwrap();
    let settings = &config.claude_code.auto_mode;
    assert!(settings.enabled && settings.fail_closed);
    assert_eq!(settings.classifier_model, "gpt-5.6-terra");
    assert_eq!(settings.timeout_secs, 10);
    assert_eq!(settings.max_concurrency, 10);
    assert!(config.model_mapping.is_empty());
    for field in [
        "timeout_secs = 0",
        "timeout_secs = 121",
        "max_concurrency = 0",
        "max_concurrency = 1025",
        "fail_closed = false",
        "provider = 'copilot'",
        "classifier_model = ''",
        "classifier_model = 'auto'",
        "classifier_model = 'kiro/gpt-5.6-terra'",
        "classifier_model = 'claude*'",
    ] {
        let config: Config = toml::from_str(&format!("[claude_code.auto_mode]\n{field}")).unwrap();
        assert!(config.validate().is_err(), "{field}");
    }
}

#[test]
fn defaults_match_the_spec() {
    let config = Config::default();
    assert_eq!(config.server.host, "0.0.0.0");
    assert_eq!(config.server.port, 5580);
    assert!(config.server.enforce_user_agent_check);
    assert_eq!(config.server.max_concurrent_requests, 500);
    assert!(!config.server.tls.enabled);
    assert!(!config.server.adaptive.enabled);
    assert_eq!(config.server.adaptive.minimum_samples, 5);
    assert_eq!(config.server.adaptive.overload_error_rate, 0.05);
    assert!(!config.status_http.enabled);
    assert_eq!(config.status_http.host, "127.0.0.1");
    assert_eq!(config.status_http.port, 7651);
    assert!(!config.admin.rest.enabled);
    assert!(config.admin.rest.token_sha256.is_empty());
    assert!(config.admin.rest.read_token_sha256.is_none());
    assert!(config.admin.rest.tokens.is_empty());

    assert_eq!(config.pool.max_concurrent_per_account, 50);
    assert_eq!(config.pool.max_queue_size, 10);
    assert_eq!(config.pool.max_queue_wait_ms, 30_000);
    assert_eq!(config.pool.queue_full_wait_ms, 5_000);
    assert_eq!(config.pool.low_credit_min_remaining, 4.0);
    assert!(!config.pool.enable_overage);
    assert_eq!(config.pool.max_overage_credits_per_account, None);
    assert_eq!(config.pool.credit_estimate_per_1k_tokens, 1.0);
    assert_eq!(config.pool.credit_estimate_output_token_cap, 8_192);
    assert!(config.pool.auto_switch_on_quota_exhausted);
    assert_eq!(config.pool.balance.weight_active, 0.5);
    assert_eq!(config.pool.balance.weight_credit, 0.4);
    assert_eq!(config.pool.balance.weight_idle, 0.1);
    assert_eq!(config.pool.balance.idle_window_ms, 300_000);
    assert_eq!(config.pool.cooldown.max_error_count, 3);
    assert_eq!(config.pool.cooldown.cooldown_ms, 30_000);
    assert_eq!(config.pool.cooldown.error_cooldown_ms, 5_000);
    assert_eq!(config.pool.cooldown.quota_reset_ms, 300_000);
    assert_eq!(config.pool.cooldown.quota_error_window_ms, 300_000);
    assert_eq!(config.pool.cooldown.quota_error_threshold, 50);

    assert_eq!(config.features.auto_continue_rounds, 0);
    assert!(config.features.enable_model_fallback);
    assert!(!config.features.enable_prompt_cache);
    assert!(config.features.enhance_system_prompt);
    assert!(config.features.buffer_tool_calls);
    assert_eq!(config.features.tool_call_buffer_delay_ms, 0);
    assert!(!config.features.adaptive_thinking);
    assert_eq!(config.features.max_thinking_budget_tokens, 8192);
    assert!(config.features.enable_web_tools);
    assert!(config.features.enable_tool_leak_filter);
    assert!(config.features.enable_request_redaction);
    assert!(!config.features.enable_request_redaction_notice);
    assert_eq!(config.features.tool_search_max_rounds, 4);
    assert_eq!(config.features.tool_search_max_operations, 32);
    assert!(config.features.enable_tool_search);
    assert_eq!(config.features.web_search_max_rounds, 20);

    assert_eq!(config.upstream.preferred_endpoint, Some(Endpoint::Runtime));
    assert_eq!(config.upstream.pool.stream_pipelining, 1);
    assert_eq!(config.upstream.pool.http_pipelining, 5);
    assert_eq!(config.upstream.pool.stream_max_connections, 256);
    assert_eq!(config.upstream.pool.http_max_connections, 128);
    assert_eq!(config.upstream.token_refresh_before_expiry, 900);
    assert_eq!(config.upstream.web_search_timeout_ms, 60_000);
    assert_eq!(config.upstream.stream_slot_wait_timeout_ms, 30_000);
    assert_eq!(config.upstream.stream_read_timeout_ms, 600_000);
    assert!(config.upstream.web_search_endpoint.is_none());
    assert_eq!(config.effective_token_refresh_before_expiry(), 900);
    assert_eq!(config.context.max_input_tokens, 200_000);
    assert_eq!(config.context.safe_input_ratio, 0.95);
    assert_eq!(config.context.compact_safe_input_ratio, 0.99);
    assert!(config.context.auto_compact_on_overflow);
    assert_eq!(config.context.max_tool_input_tokens, 32_000);
    assert_eq!(config.context.max_loaded_tools, MAX_LOADED_TOOLS);
    assert_eq!(config.context.max_upstream_payload_bytes, 8 * 1024 * 1024);
    assert!(config.context.compaction_summary_model.is_empty());
    assert_eq!(config.context.compaction_summary_timeout_ms, 120_000);
    assert_eq!(config.context.compaction_preserve_recent_turns, 3);
    assert_eq!(config.notify.low_credit_threshold_percent, 10.0);
    assert_eq!(config.notify.max_notifications, 5);
    assert_eq!(config.storage.compression_threshold, 100);
    assert!(config.storage.incremental_write);
    assert_eq!(config.log.max_file_size_mb, 100);
    assert_eq!(config.log.retention_days, 3);
    assert_eq!(config.log.max_files_per_day, 3);
    assert!(config.model_mapping.is_empty());
    assert!(config.provider.is_empty());
    let providers = config.effective_providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].id, "kiro");
    assert_eq!(providers[0].kind, "kiro");
    assert!(providers[0].enabled);
    assert!(config.sso.start_url.is_empty());
    assert_eq!(config.sso.login_timeout_secs, 120);
    assert!(config.webhook.is_empty());
    assert!(config.api_key.is_empty());
    assert!(config.proxy_service.is_empty());
}

#[test]
fn admin_rest_requires_a_listener_and_distinct_hashed_tokens() {
    let mut config = Config::default();
    config.admin.rest.enabled = true;
    config.admin.rest.token_sha256 = "a".repeat(64);
    assert!(config
        .validate()
        .unwrap_err()
        .to_string()
        .contains("status_http.enabled"));
    config.status_http.enabled = true;
    config.validate().unwrap();
    for invalid in [
        String::new(),
        "plaintext-admin-secret".into(),
        "g".repeat(64),
    ] {
        config.admin.rest.token_sha256 = invalid.clone();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("admin.rest.token_sha256"));
        if !invalid.is_empty() {
            assert!(!error.contains(&invalid));
        }
    }
    config.admin.rest.token_sha256 = "a".repeat(64);
    config.admin.rest.read_token_sha256 = Some("A".repeat(64));
    assert!(config
        .validate()
        .unwrap_err()
        .to_string()
        .contains("distinct"));
    config.admin.rest.read_token_sha256 = Some("b".repeat(64));
    config.validate().unwrap();
    let debug = format!("{:?}", config.admin);
    assert!(!debug.contains(&"a".repeat(64)));
    assert!(!debug.contains(&"b".repeat(64)));
    let roundtrip: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(
        roundtrip.admin.rest.token_sha256,
        config.admin.rest.token_sha256
    );
    assert_eq!(
        roundtrip.admin.rest.read_token_sha256,
        config.admin.rest.read_token_sha256
    );
}

#[test]
fn admin_rest_named_tokens_validate_roles_uniqueness_and_redact_debug() {
    let mut config = Config::default();
    config.status_http.enabled = true;
    config.admin.rest.enabled = true;
    let make = |id: &str, name: &str, digest: &str, role| AdminRestTokenConfig {
        id: id.into(),
        name: name.into(),
        role,
        token_sha256: digest.into(),
        enabled: true,
        created_at: Some(123),
    };
    config.admin.rest.tokens = vec![
        make(
            "adm_0000000000000001",
            "ops",
            &"a".repeat(64),
            AdminTokenRole::Admin,
        ),
        make(
            "adm_0000000000000002",
            "monitor",
            &"b".repeat(64),
            AdminTokenRole::ReadOnly,
        ),
    ];
    config.validate().unwrap();
    assert!(!format!("{:?}", config.admin).contains(&"a".repeat(64)));
    assert!(!format!("{:?}", config.admin).contains(&"b".repeat(64)));
    let valid = config.clone();
    config.admin.rest.tokens[1].name = "ops".into();
    assert!(config.validate().is_err());
    config = valid.clone();
    config.admin.rest.tokens[1].id = config.admin.rest.tokens[0].id.clone();
    assert!(config.validate().is_err());
    config = valid.clone();
    config.admin.rest.tokens[1].token_sha256 = "A".repeat(64);
    assert!(config
        .validate()
        .unwrap_err()
        .to_string()
        .contains("distinct"));
    config = valid.clone();
    config.admin.rest.read_token_sha256 = Some("b".repeat(64));
    assert!(config.validate().is_err());
    config = valid.clone();
    config.admin.rest.tokens[1].name = "adm_0000000000000001".into();
    assert!(config.validate().is_err());
    config = valid.clone();
    config.admin.rest.tokens[1].name = "line\nbreak".into();
    assert!(config.validate().is_err());
    config = valid;
    config
        .admin
        .rest
        .tokens
        .retain(|token| token.role == AdminTokenRole::ReadOnly);
    config.validate().unwrap();
    config.admin.rest.tokens[0].enabled = false;
    config.validate().unwrap(); // A deliberate deny-all state remains recoverable over UDS.
}

#[test]
fn legacy_config_without_provider_stays_kiro_scoped() {
    let config: Config = toml::from_str(
        r#"
[[api_key]]
id = "ak_legacy"
name = "legacy"
key = "sk-legacy"

[[proxy_service]]
id = "svc_legacy"
name = "legacy"
host = "127.0.0.1"
port = 5580
api_key_ids = ["ak_legacy"]

[[model_mapping]]
name = "legacy-alias"
type = "alias"
source_models = ["team-fast"]
target_models = ["claude-sonnet-4.6"]
"#,
    )
    .expect("legacy config parses");

    config.validate().expect("legacy config remains valid");
    assert!(config.provider.is_empty());
    assert_eq!(
        config.default_provider_for_service(&config.proxy_service[0]),
        "kiro"
    );
    assert_eq!(
        config.allowed_providers_for_service(&config.proxy_service[0]),
        vec!["kiro"]
    );
    assert_eq!(
        config.allowed_providers_for_key(&config.api_key[0]),
        vec!["kiro"]
    );
    assert!(config.model_mapping[0].providers.is_empty());
    assert!(config.model_mapping[0].excluded_service_ids.is_empty());
}

#[test]
fn model_mapping_rejects_unknown_service_exclusions_without_echoing_the_id() {
    let config: Config = toml::from_str(
        r#"[[model_mapping]]
name = "example"
type = "replace"
source_models = ["*"]
target_models = ["fast"]
excluded_service_ids = ["unknown-input"]
"#,
    )
    .unwrap();
    let error = config.validate().unwrap_err().to_string();
    assert!(
        error.contains("model_mapping.0.excluded_service_ids.0"),
        "{error}"
    );
    assert!(!error.contains("unknown-input"));
}

#[test]
fn user_agent_policy_reports_the_effective_bypass_scope() {
    assert_eq!(
        resolve_user_agent_check_policy(true, false, false),
        UserAgentCheckPolicy::Enforced
    );
    assert_eq!(
        resolve_user_agent_check_policy(false, true, true),
        UserAgentCheckPolicy::GlobalDisabled
    );
    assert_eq!(
        resolve_user_agent_check_policy(true, true, true),
        UserAgentCheckPolicy::ServiceBypass
    );
    assert_eq!(
        resolve_user_agent_check_policy(true, false, true),
        UserAgentCheckPolicy::ApiKeyBypass
    );
}

#[test]
fn existing_service_and_api_key_configs_default_to_user_agent_checks() {
    let config: Config = toml::from_str(
        r#"
[[api_key]]
id = "ak_existing"
name = "existing"
key = "sk-existing"
format = "sk"
enabled = true

[[proxy_service]]
id = "svc_existing"
name = "existing"
host = "127.0.0.1"
port = 5580
enabled = true
api_key_ids = ["ak_existing"]
created_at = 0
"#,
    )
    .expect("existing config");

    assert!(!config.api_key[0].skip_user_agent_check);
    assert!(!config.proxy_service[0].skip_user_agent_check);
}

#[test]
fn default_toml_parses_into_default_config() {
    let parsed: Config = toml::from_str(DEFAULT_CONFIG_TOML).expect("default toml must parse");
    let expected = Config::default();
    assert!(parsed.pool.untagged.is_none());
    assert_eq!(parsed.server.port, expected.server.port);
    assert_eq!(
        parsed.sso.login_timeout_secs,
        expected.sso.login_timeout_secs
    );
    assert_eq!(
        parsed.pool.balance.weight_active,
        expected.pool.balance.weight_active
    );
    assert_eq!(
        parsed.features.auto_continue_rounds,
        expected.features.auto_continue_rounds
    );
    assert_eq!(
        parsed.features.enable_request_redaction,
        expected.features.enable_request_redaction
    );
    assert_eq!(parsed.upstream, expected.upstream);
}

#[test]
fn commented_rotation_example_matches_the_opt_in_defaults() {
    let documented = uncomment_documented_settings()
        .parse::<toml::Value>()
        .unwrap();
    let rotation: RotationConfig = documented["pool"]["untagged"]["rotation"]
        .clone()
        .try_into()
        .unwrap();
    assert_eq!(rotation, RotationConfig::default());
}

#[test]
fn capacity_defaults_are_real_settings_but_only_execution_builds_routes() {
    let raw = format!(
        r#"{DEFAULT_CONFIG_TOML}
[[api_key]]
id = "ak_example"
name = "test"
key = "test-only"
[[proxy_service]]
id = "svc_example"
name = "test"
host = "127.0.0.1"
port = 6201
api_key_ids = ["ak_example"]
"#
    );
    let doc = raw.parse::<toml::Value>().unwrap();
    assert_eq!(
        doc["pool"]["capacity_failover"],
        toml::Value::try_from(CapacityFailoverConfig::default()).unwrap()
    );
    for mode in [None, Some("observe"), Some("hold"), Some("enforce")] {
        let extra = mode.map_or_else(String::new, |m| {
            format!("\n[pool.scheduling]\nmode = '{m}'")
        });
        let config: Config = toml::from_str(&format!("{raw}{extra}")).unwrap();
        config.validate().unwrap();
        let routing = config.clone().into_kiro_routing();
        assert!(config.model_mapping.is_empty());
        if mode != Some("enforce") {
            assert!(routing.model_mapping.is_empty());
            continue;
        }
        let policy = routing.pool.untagged.unwrap();
        assert_eq!(policy.transfer_target.len(), 1);
        assert_eq!(policy.claude.failover.len(), 1);
        let rule = &policy.claude.failover[0];
        assert!(rule.automatic && rule.enabled && rule.approved_quality().is_some());
        assert_eq!(rule.service_ids, ["svc_example"]);
        assert_eq!(rule.api_key_ids, ["ak_example"]);
        assert_eq!(rule.source_models, ["claude*"]);
        for name in [
            "claude-opus-5.1",
            "anthropic.claude-future-7",
            "claude-next-10",
        ] {
            assert!(rule.matches_source(name));
        }
        for name in [
            "claude*",
            "auto",
            "gpt-5.6-terra",
            "copilot/claude-opus-5",
            "claude-",
        ] {
            assert!(!rule.matches_source(name));
        }
        assert_eq!(rule.when, FailoverWhen::ClaudeGroupEmpty);
        assert_eq!(rule.partial.mode, PartialMode::Overflow);
        assert_eq!(rule.partial.triggers, [PartialTrigger::CapacityShortage]);
        assert_eq!(
            rule.partial.request_classes,
            ["stateless_text", "claude_code"]
        );
        assert_eq!(routing.model_mapping[0].target_models, ["gpt-5.6-terra"]);
        assert!(routing.model_mapping[0].source_models.is_empty());
        assert_eq!(routing.model_mapping[0].name, rule.target_mapping);
    }
}

#[test]
fn capacity_defaults_yield_to_operator_settings_and_validate_limits() {
    for mode in ["off", "observe"] {
        let raw = format!(
            "[pool.capacity_failover]\nwhen = 'never'\npartial_mode = '{mode}'\n[pool.scheduling]\nmode = 'enforce'"
        );
        let config: Config = toml::from_str(&raw).unwrap();
        config.validate().unwrap();
        assert!(!config.uses_capacity_defaults());
    }
    for value in ["enabled = false", "enabled = true"] {
        for manual in [
            "failover = 'off'",
            "fallback_model = 'gpt-5.6-sol'",
            "failover = 'observe'",
        ] {
            let raw = format!(
                "[pool.capacity_failover]\n{value}\n[pool.scheduling]\nmode = 'enforce'\n{manual}"
            );
            let config: Config = toml::from_str(&raw).unwrap();
            config.validate().unwrap();
            assert!(!config.uses_capacity_defaults());
        }
    }
    for value in [
        "source_models = ['*']",
        "source_models = ['claude*', 'claude-opus-5']",
        "source_models = ['gpt-*']",
        "source_models = []",
        "target_model = 'copilot/gpt-5'",
        "max_inflight = 0",
        "starts_per_second = 0",
        "request_classes = []",
        "max_ttft_ms = 0",
    ] {
        let raw = format!("[pool.capacity_failover]\n{value}");
        assert!(
            toml::from_str::<Config>(&raw).unwrap().validate().is_err(),
            "{value}"
        );
    }
}

#[test]
fn endpoint_preference_defaults_to_runtime_and_preserves_explicit_choices() {
    let existing: Config =
        toml::from_str("[upstream]\nagent_mode = \"spec\"\n").expect("existing configuration");
    assert_eq!(
        existing.upstream.preferred_endpoint,
        Some(Endpoint::Runtime)
    );

    for (value, expected) in [
        ("auto", None),
        ("runtime", Some(Endpoint::Runtime)),
        ("amazonq", Some(Endpoint::Amazonq)),
        ("codewhisperer", Some(Endpoint::Codewhisperer)),
    ] {
        let config: UpstreamConfig = toml::from_str(&format!("preferred_endpoint = \"{value}\""))
            .expect("explicit endpoint preference");
        assert_eq!(config.preferred_endpoint, expected);
        let saved = toml::to_string(&config).expect("serialize preference");
        let loaded: UpstreamConfig = toml::from_str(&saved).expect("reload preference");
        assert_eq!(loaded.preferred_endpoint, expected);
    }
}

#[test]
fn kiro_client_versions_default_independently_and_reject_malformed_values() {
    let mut config: Config = toml::from_str("[upstream]\nide_version = \"1.4.154\"\n")
        .expect("existing upstream configuration with one override");
    assert_eq!(config.upstream.ide_version, "1.4.154");
    assert_eq!(config.upstream.cli_version, DEFAULT_KIRO_CLI_VERSION);
    config.validate().expect("valid override");

    for invalid in ["", "3.2", "3.2.1.0", "3.2.+1", "3.2.1\n"] {
        config.upstream.cli_version = invalid.into();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::InvalidValue { field, .. }) if field == "upstream.cli_version"
        ));
    }
}

#[test]
fn request_redaction_defaults_on_and_accepts_only_boolean_switches() {
    for source in ["", "[features]\nenable_web_tools = false\n"] {
        let config: Config = toml::from_str(source).expect("legacy config");
        assert!(config.features.enable_request_redaction);
    }
    for enabled in [false, true] {
        let source = format!("[features]\nenable_request_redaction = {enabled}\n");
        let config: Config = toml::from_str(&source).expect("redaction toggle");
        assert_eq!(config.features.enable_request_redaction, enabled);
        let encoded = toml::to_string(&config).expect("serialize configuration");
        let roundtrip: Config = toml::from_str(&encoded).expect("configuration roundtrip");
        assert_eq!(roundtrip.features.enable_request_redaction, enabled);
    }
    for invalid in ["\"false\"", "0", "[]", "{}"] {
        let source = format!("[features]\nenable_request_redaction = {invalid}\n");
        assert!(toml::from_str::<Config>(&source).is_err());
    }
}

#[test]
fn request_redaction_notice_defaults_off_and_accepts_only_boolean_switches() {
    for source in [
        "",
        "[features]\nenable_request_redaction = false\n",
        DEFAULT_CONFIG_TOML,
    ] {
        let config: Config = toml::from_str(source).unwrap();
        assert!(!config.features.enable_request_redaction_notice);
    }
    for enabled in [false, true] {
        let config: Config = toml::from_str(&format!(
            "[features]\nenable_request_redaction_notice = {enabled}\n"
        ))
        .unwrap();
        assert_eq!(config.features.enable_request_redaction_notice, enabled);
        let roundtrip: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(roundtrip.features.enable_request_redaction_notice, enabled);
    }
    for invalid in ["\"false\"", "0", "[]", "{}"] {
        assert!(toml::from_str::<Config>(&format!(
            "[features]\nenable_request_redaction_notice = {invalid}\n"
        ))
        .is_err());
    }
}

#[test]
fn request_redaction_notice_text_supports_multiline_markdown_and_legacy_defaults() {
    for source in [
        "",
        "[features]\nenable_request_redaction_notice = true\n",
        DEFAULT_CONFIG_TOML,
    ] {
        let config: Config = toml::from_str(source).unwrap();
        assert_eq!(
            config.features.request_redaction_notice_text,
            DEFAULT_REQUEST_REDACTION_NOTICE_TEXT
        );
    }
    for blank in ["", " \n\t"] {
        let mut config = Config::default();
        config.features.request_redaction_notice_text = blank.into();
        let roundtrip: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(roundtrip.features.request_redaction_notice_text, blank);
    }
    let source = "[features]\nrequest_redaction_notice_text = '''\n> **疑似敏感凭证**\n>\n> 请使用 `$TOKEN`。\n'''\n";
    let config: Config = toml::from_str(source).unwrap();
    assert_eq!(
        config.features.request_redaction_notice_text,
        "> **疑似敏感凭证**\n>\n> 请使用 `$TOKEN`。\n"
    );
    let roundtrip: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(
        roundtrip.features.request_redaction_notice_text,
        config.features.request_redaction_notice_text
    );
    for invalid in ["false", "0", "[]", "{}"] {
        assert!(toml::from_str::<Config>(&format!(
            "[features]\nrequest_redaction_notice_text = {invalid}\n"
        ))
        .is_err());
    }
}

#[test]
fn summary_timeout_default_preserves_existing_explicit_settings() {
    for (source, expected) in [
        ("", 120_000),
        (DEFAULT_CONFIG_TOML, 120_000),
        ("[context]\ncompaction_summary_timeout_ms = 30000\n", 30_000),
        ("[context]\ncompaction_summary_timeout_ms = 60000\n", 60_000),
        (
            "[context]\ncompaction_summary_timeout_ms = 150000\n",
            150_000,
        ),
    ] {
        let config: Config = toml::from_str(source).expect("valid config");
        assert_eq!(config.context.compaction_summary_timeout_ms, expected);
    }
}

#[test]
fn legacy_credit_ratio_setting_is_ignored() {
    let parsed: Config =
        toml::from_str("[pool]\nlow_credit_ratio = 0.25\nlow_credit_min_remaining = 6.0\n")
            .expect("legacy credit ratio must remain forward-compatible");

    assert_eq!(parsed.pool.low_credit_min_remaining, 6.0);
}

#[test]
fn overage_is_disabled_by_default_and_can_be_enabled_for_the_pool() {
    let default: Config = toml::from_str("[pool]\n").expect("default pool config");
    assert!(!default.pool.enable_overage);
    assert_eq!(default.pool.max_overage_credits_per_account, None);

    let enabled: Config =
        toml::from_str("[pool]\nenable_overage = true\nmax_overage_credits_per_account = 500.0\n")
            .expect("overage pool config");
    assert!(enabled.pool.enable_overage);
    assert_eq!(enabled.pool.max_overage_credits_per_account, Some(500.0));
    enabled.validate().expect("valid overage cap");

    for invalid in [-1.0, f64::NAN, f64::INFINITY] {
        let mut config = enabled.clone();
        config.pool.max_overage_credits_per_account = Some(invalid);
        assert!(config.validate().is_err(), "invalid cap {invalid}");
    }
}

#[test]
fn documented_default_covers_every_config_field() {
    let mut documented: toml::Value = toml::from_str(&uncomment_documented_settings())
        .expect("all documented settings must form valid TOML");
    // The advanced per-key rules are documented separately so that a fresh
    // config contains only the runnable built-in policy.
    let manual: toml::Value = toml::from_str(include_str!(
        "../../../../docs/examples/kiro-scheduling.toml"
    ))
    .unwrap();
    let policy = &mut documented["pool"]["untagged"];
    let example = &manual["pool"]["untagged"];
    policy
        .as_table_mut()
        .unwrap()
        .insert("transfer_target".into(), example["transfer_target"].clone());
    policy["claude"]
        .as_table_mut()
        .unwrap()
        .insert("failover".into(), example["claude"]["failover"].clone());
    assert_eq!(
        documented["features"]["request_redaction_notice_text"].as_str(),
        Some(DEFAULT_REQUEST_REDACTION_NOTICE_TEXT)
    );
    let expected = fully_populated_config();
    let serialized = toml::to_string(&expected).expect("serialize populated config");
    let expected: toml::Value = toml::from_str(&serialized).expect("parse populated config");

    assert_same_config_shape(&expected, &documented, "config");
}

#[test]
fn provider_pool_balance_config_round_trips_and_rejects_invalid_weights() {
    let mut config: Config = toml::from_str(
        "[[provider]]\nid = 'copilot'\nkind = 'copilot'\n[provider.pool.balance]\nweight_active = 0.7\nweight_idle = 0.3\nidle_window_ms = 1000\n",
    )
    .expect("provider balance config");
    assert_eq!(config.provider[0].pool.balance.weight_active, 0.7);
    assert_eq!(config.provider[0].pool.balance.weight_idle, 0.3);
    config.validate().expect("valid provider balance config");

    config.provider[0].pool.balance.weight_active = f64::NAN;
    assert!(config.validate().is_err());
    config.provider[0].pool.balance.weight_active = 1.0e308;
    config.provider[0].pool.balance.weight_idle = 1.0e308;
    assert!(config.validate().is_err());
    config.provider[0].pool.balance.weight_active = 0.0;
    config.provider[0].pool.balance.weight_idle = 0.0;
    assert!(config.validate().is_err());
    config.provider[0].pool.balance.weight_idle = 1.0;
    config.provider[0].pool.balance.idle_window_ms = 0;
    assert!(config.validate().is_err());
}

fn uncomment_documented_settings() -> String {
    DEFAULT_CONFIG_TOML
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            let Some(setting) = trimmed.strip_prefix("# ") else {
                return line;
            };
            let is_table = setting.starts_with('[') && setting.ends_with(']');
            let is_value = setting.contains(" = ");
            // Keep active lines verbatim, including multiline string bodies.
            if is_table || is_value {
                setting
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn fully_populated_config() -> Config {
    let mut config = Config::default();
    config.admin.rest.read_token_sha256 = Some("b".repeat(64));
    config.admin.rest.tokens = vec![AdminRestTokenConfig {
        id: "adm_0123456789abcdef".into(),
        name: "ops".into(),
        role: AdminTokenRole::Admin,
        enabled: true,
        token_sha256: "c".repeat(64),
        created_at: Some(1),
    }];
    config.pool.max_overage_credits_per_account = Some(500.0);
    config.pool.untagged = Some(UntaggedConfig {
        scope: SchedulingScope::Selected,
        tags: vec!["prod".into()],
        // The default rate is omitted for compatibility with older daemons.
        catalog: CatalogConfig {
            max_requests_per_second: 6,
            ..CatalogConfig::default()
        },
        rotation: RotationConfig {
            emergency_active_ratio: 0.75,
            emergency_rest_minutes: 12,
            prefer_continuity: true,
            min_emergency_rest_minutes: 3,
            allow_shift_extension: true,
            max_shift_extension_minutes: 10,
            ..RotationConfig::default()
        },
        claude: ClaudeConfig {
            fixed_size: Some(32),
            active_ratio: Some(0.35),
            failover: vec![FailoverConfig {
                quality: Some(FailoverQualityConfig::default()),
                ..FailoverConfig::default()
            }],
            ..ClaudeConfig::default()
        },
        transfer_target: vec![TransferTargetConfig::default()],
        ..UntaggedConfig::default()
    });
    let mut provider = ProviderConfig {
        id: "copilot".into(),
        kind: "copilot".into(),
        enabled: true,
        pool: ProviderPoolConfig {
            max_concurrent_per_account: 2,
            ..ProviderPoolConfig::default()
        },
        models: ProviderModelsConfig {
            cache_ttl_ms: 300_000,
            max_stale_ms: 1_800_000,
        },
        routing: ProviderRoutingConfig::default(),
        ..ProviderConfig::default()
    };
    provider.settings.insert(
        "client_id".into(),
        serde_json::json!(DEFAULT_COPILOT_OAUTH_CLIENT_ID),
    );
    provider
        .settings
        .insert("client_secret".into(), serde_json::json!("replace-me"));
    provider
        .settings
        .insert("github_host".into(), serde_json::json!("github.com"));
    provider.settings.insert(
        "github_api_base".into(),
        serde_json::json!("https://api.github.com"),
    );
    provider
        .settings
        .insert("oauth_base".into(), serde_json::json!("https://github.com"));
    provider.settings.insert(
        "api_token_refresh_before_secs".into(),
        serde_json::json!(300),
    );
    for (name, value) in [
        ("model_refresh_concurrency", 32),
        ("stream_read_timeout_ms", 600_000),
        ("oauth_refresh_timeout_ms", 30_000),
        ("account_queue_wait_timeout_ms", 30_000),
    ] {
        provider
            .settings
            .insert(name.into(), serde_json::json!(value));
    }
    provider.settings.insert(
        "api_endpoint_fallback".into(),
        serde_json::json!("https://api.enterprise.githubcopilot.com"),
    );
    provider.settings.insert(
        "allowed_endpoint_hosts".into(),
        serde_json::json!(["api.example.ghe.com"]),
    );
    provider
        .settings
        .insert("allow_insecure_http".into(), serde_json::json!(false));
    provider
        .settings
        .insert("editor_version".into(), serde_json::json!("vscode/1.104.0"));
    provider.settings.insert(
        "editor_plugin_version".into(),
        serde_json::json!("copilot-chat/0.31.0"),
    );
    provider
        .settings
        .insert("integration_id".into(), serde_json::json!("vscode-chat"));
    provider.settings.insert(
        "user_agent".into(),
        serde_json::json!("GitHubCopilotChat/0.31.0"),
    );
    config.provider.push(provider);
    config.server.tls.cert_path = Some("/cert.pem".into());
    config.server.tls.key_path = Some("/key.pem".into());
    config.server.tls.cert = Some("certificate".into());
    config.server.tls.key = Some("private-key".into());
    config.upstream.preferred_endpoint = Some(Endpoint::Amazonq);
    config.upstream.web_search_endpoint = Some("https://example.com/mcp".into());
    config.model_mapping.push(ModelMappingRule {
        name: "mapping".into(),
        enabled: true,
        kind: "replace".into(),
        source_models: vec!["source".into()],
        target_models: vec!["target".into()],
        target_account_group: Some(AccountGroup::Claude),
        providers: vec!["copilot".into()],
        service_ids: vec!["svc_example".into()],
        excluded_service_ids: vec!["svc_other".into()],
        priority: 1,
        weights: Some(vec![1]),
        max_remaining_credit_percent: Some(10.0),
        api_key_ids: Some(vec!["ak_example".into()]),
        schedule: Some(ModelMappingSchedule {
            mode: "daily".into(),
            days_of_week: Some(vec![1]),
            days: Some(vec!["mon".into()]),
            start_minutes: Some(540),
            start: Some("09:00".into()),
            end_minutes: Some(1080),
            end: Some("18:00".into()),
            start_at: Some(1),
            end_at: Some(2),
        }),
    });
    config.webhook.push(WebhookConfig {
        name: "webhook".into(),
        kind: "custom".into(),
        url: "https://example.com/webhook".into(),
        enabled: true,
        events: vec!["account-credit-protected".into(), "low-credit".into()],
        dingtalk_sign: Some("secret".into()),
        feishu_sign: Some("feishu-fixture".into()),
        telegram_chat_id: Some("123".into()),
        custom_template: Some("template".into()),
    });
    config.api_key.push(ApiKeyConfig {
        id: Some("ak_example".into()),
        name: "example".into(),
        key: "sk-example".into(),
        format: ApiKeyFormat::Sk,
        enabled: true,
        skip_user_agent_check: false,
        credits_limit: Some(100.0),
        allowed_providers: vec!["copilot".into()],
        allowed_models: vec!["copilot/claude-*".into(), "copilot/gpt-*".into()],
    });
    config.proxy_service.push(ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_example".into(),
        name: "example".into(),
        host: "127.0.0.1".into(),
        port: 5580,
        enabled: true,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_example".into()],
        account_tag: Some("team-a".into()),
        account_ids: Vec::new(),
        excluded_account_ids: Vec::new(),
        default_provider: "copilot".into(),
        allowed_providers: vec!["copilot".into()],
        created_at: 1,
    });
    config
        .model_thinking_mode
        .insert("claude-sonnet-4.6".into(), true);
    config
        .model_thinking_mode
        .insert("claude-haiku".into(), false);
    config
}

fn assert_same_config_shape(expected: &toml::Value, actual: &toml::Value, path: &str) {
    match (expected, actual) {
        (toml::Value::Table(expected), toml::Value::Table(actual)) => {
            let expected_keys = expected.keys().collect::<BTreeSet<_>>();
            let actual_keys = actual.keys().collect::<BTreeSet<_>>();
            assert_eq!(
                actual_keys, expected_keys,
                "documented fields differ at {path}"
            );
            for (key, expected) in expected {
                assert_same_config_shape(
                    expected,
                    actual.get(key).expect("matching key checked above"),
                    &format!("{path}.{key}"),
                );
            }
        }
        (toml::Value::Array(expected), toml::Value::Array(actual)) => {
            // Empty defaults such as models.disabled have no sample element.
            if expected.is_empty() && actual.is_empty() {
                return;
            }
            assert!(!actual.is_empty(), "documented array is empty at {path}");
            if let Some(expected) = expected.first() {
                assert_same_config_shape(
                    expected,
                    actual.first().expect("non-empty documented array"),
                    &format!("{path}[0]"),
                );
            }
        }
        (expected, actual) => assert_eq!(
            std::mem::discriminant(expected),
            std::mem::discriminant(actual),
            "value type differs at {path}"
        ),
    }
}

#[test]
fn empty_toml_yields_defaults() {
    let parsed: Config = toml::from_str("").expect("empty toml must parse");
    assert_eq!(parsed.server.port, 5580);
    assert_eq!(parsed.pool.max_concurrent_per_account, 50);
}

#[test]
fn provider_settings_accept_toml_scalars_and_arrays() {
    let parsed: Config = toml::from_str(
        r#"
[[provider]]
id = "copilot"
kind = "copilot"

[provider.settings]
client_id = "client"
api_token_refresh_before_secs = 300
allowed_endpoint_hosts = ["copilot.example.com"]
allow_insecure_http = false
"#,
    )
    .expect("provider settings must deserialize");
    let settings = &parsed.provider[0].settings;
    assert_eq!(settings["client_id"], serde_json::json!("client"));
    assert_eq!(
        settings["api_token_refresh_before_secs"],
        serde_json::json!(300)
    );
    assert_eq!(
        settings["allowed_endpoint_hosts"],
        serde_json::json!(["copilot.example.com"])
    );
    assert_eq!(settings["allow_insecure_http"], serde_json::json!(false));
}

#[test]
fn built_in_kiro_provider_keeps_its_compatibility_id() {
    let mut config = Config::default();
    config.provider.push(ProviderConfig {
        id: "kiro-secondary".into(),
        kind: "kiro".into(),
        ..ProviderConfig::default()
    });
    let error = config.validate().expect_err("Kiro alias must be rejected");
    assert!(error.to_string().contains("must use id 'kiro'"), "{error}");
}

#[test]
fn stream_and_log_resource_limits_must_be_positive() {
    let mut config = Config::default();
    config.upstream.stream_slot_wait_timeout_ms = 0;
    assert!(config
        .validate()
        .expect_err("zero stream timeout")
        .to_string()
        .contains("upstream.stream_timeout"));

    let mut config = Config::default();
    config.log.max_files_per_day = 0;
    assert!(config
        .validate()
        .expect_err("zero log file limit")
        .to_string()
        .contains("log"));
}

#[test]
fn loaded_tool_limit_cannot_exceed_the_proxy_ceiling() {
    let mut config = Config::default();
    config.context.max_loaded_tools = MAX_LOADED_TOOLS + 1;
    let error = config
        .validate()
        .expect_err("limits above the proxy ceiling must be rejected");
    assert!(
        error.to_string().contains("context.max_loaded_tools"),
        "{error}"
    );
}

#[test]
fn compaction_summary_limits_are_validated() {
    let mut config = Config::default();
    config.context.compaction_summary_timeout_ms = 0;
    let error = config
        .validate()
        .expect_err("zero compaction summary timeout must be rejected");
    assert!(
        error
            .to_string()
            .contains("context.compaction_summary_timeout_ms"),
        "{error}"
    );

    let mut config = Config::default();
    config.context.compaction_preserve_recent_turns = 65;
    let error = config
        .validate()
        .expect_err("unbounded retained compact turns must be rejected");
    assert!(
        error
            .to_string()
            .contains("context.compaction_preserve_recent_turns"),
        "{error}"
    );
}

#[test]
fn tool_search_operation_limit_is_positive_and_bounded() {
    for value in [0, 257] {
        let mut config = Config::default();
        config.features.tool_search_max_operations = value;
        let error = config
            .validate()
            .expect_err("unsafe Tool Search operation limit must be rejected");
        assert!(
            error
                .to_string()
                .contains("features.tool_search_max_operations"),
            "{error}"
        );
    }
}

#[test]
fn sso_start_url_requires_https_when_configured() {
    let mut config = Config::default();
    config.sso.start_url = "http://example.awsapps.com/start".into();
    let error = config
        .validate()
        .expect_err("HTTP SSO URL must be rejected");
    assert!(error.to_string().contains("sso.start_url"), "{error}");

    config.sso.start_url = "https://example.awsapps.com/start".into();
    config.validate().expect("HTTPS SSO URL must be accepted");
}

#[test]
fn sso_login_timeout_defaults_for_legacy_configs_and_must_be_positive() {
    let legacy: Config =
        toml::from_str("[sso]\nstart_url = 'https://example.awsapps.com/start'\n").unwrap();
    assert_eq!(legacy.sso.login_timeout_secs, 120);

    let configured: Config = toml::from_str("[sso]\nlogin_timeout_secs = 600\n").unwrap();
    configured.validate().unwrap();
    assert_eq!(configured.sso.login_timeout_secs, 600);

    let zero: Config = toml::from_str("[sso]\nlogin_timeout_secs = 0\n").unwrap();
    let error = zero.validate().unwrap_err();
    assert!(
        error.to_string().contains("sso.login_timeout_secs"),
        "{error}"
    );
    for invalid in ["-1", "1.5", "'120'"] {
        let source = format!("[sso]\nlogin_timeout_secs = {invalid}\n");
        assert!(toml::from_str::<Config>(&source).is_err());
    }
}

#[test]
fn token_refresh_lead_has_a_safe_runtime_floor() {
    let mut config = Config::default();
    config.upstream.token_refresh_before_expiry = 300;
    config.tasks.token_refresh_interval_ms = 300_000;
    assert_eq!(config.effective_token_refresh_before_expiry(), 600);

    config.tasks.token_refresh_interval_ms = 600_001;
    assert_eq!(config.effective_token_refresh_before_expiry(), 1_202);
}

#[test]
fn model_mapping_schedule_accepts_documented_human_format() {
    let parsed: Config = toml::from_str(
        r#"
[[model_mapping]]
name = "office hours"
type = "replace"
source_models = ["claude-opus-4*"]
target_models = ["claude-sonnet-4"]
schedule = { start = "09:00", end = "18:00", days = ["mon", "tue"] }
"#,
    )
    .expect("documented schedule");
    let schedule = parsed.model_mapping[0].schedule.as_ref().expect("schedule");
    assert_eq!(schedule.start.as_deref(), Some("09:00"));
    assert_eq!(schedule.days.as_ref().expect("days")[0], "mon");
}

#[test]
fn rejects_port_below_privileged_range() {
    let mut config = Config::default();
    config.server.port = 80;
    let error = config.validate().expect_err("port 80 must be rejected");
    assert!(error.to_string().contains("port"), "{error}");
}

#[test]
fn validates_independent_status_http_listener() {
    let mut config = Config::default();
    config.status_http.enabled = true;
    config
        .validate()
        .expect("status listener needs no proxy service or client key");
    config.status_http.port = 80;
    assert!(config
        .validate()
        .unwrap_err()
        .to_string()
        .contains("status_http.port"));
    config.status_http.port = 7651;
    config.status_http.host = " ".into();
    assert!(config
        .validate()
        .unwrap_err()
        .to_string()
        .contains("status_http.host"));
    config.status_http.host = "127.0.0.1".into();
    config.proxy_service.push(ProxyServiceConfig {
        id: "svc_collision".into(),
        name: "collision".into(),
        host: "127.0.0.1".into(),
        port: 7651,
        enabled: true,
        ..ProxyServiceConfig::default()
    });
    let error = config.validate().unwrap_err().to_string();
    assert!(
        error.contains("reserved for the independent status HTTP listener"),
        "{error}"
    );
}

#[test]
fn rejects_non_local_host_without_api_key() {
    let mut config = Config::default();
    config.proxy_service.push(ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_test".into(),
        name: "test".into(),
        host: "0.0.0.0".into(),
        port: 5580,
        enabled: true,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_missing".into()],
        account_tag: None,
        account_ids: Vec::new(),
        excluded_account_ids: Vec::new(),
        created_at: 0,
        default_provider: String::new(),
        allowed_providers: Vec::new(),
    });
    let error = config.validate().expect_err("public bind must fail");
    assert!(error.to_string().contains("API key"), "{error}");
}

#[test]
fn accepts_non_local_host_with_enabled_api_key() {
    let mut config = Config::default();
    config.api_key.push(ApiKeyConfig {
        id: Some("ak_test".into()),
        name: "alice".into(),
        key: "sk-test".into(),
        format: ApiKeyFormat::Sk,
        enabled: true,
        skip_user_agent_check: false,
        credits_limit: None,
        allowed_providers: Vec::new(),
        allowed_models: Vec::new(),
    });
    config.proxy_service.push(ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_test".into(),
        name: "test".into(),
        host: "0.0.0.0".into(),
        port: 5580,
        enabled: true,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_test".into()],
        account_tag: None,
        account_ids: Vec::new(),
        excluded_account_ids: Vec::new(),
        created_at: 0,
        default_provider: String::new(),
        allowed_providers: Vec::new(),
    });
    config.validate().expect("public bind with key must pass");
}

#[test]
fn treats_loopback_hosts_as_local() {
    for host in ["localhost", "127.0.0.1", "::1", "[::1]"] {
        let mut config = Config::default();
        config.api_key.push(ApiKeyConfig {
            id: Some("ak_test".into()),
            name: "alice".into(),
            key: "sk-test".into(),
            format: ApiKeyFormat::Sk,
            enabled: true,
            skip_user_agent_check: false,
            credits_limit: None,
            allowed_providers: Vec::new(),
            allowed_models: Vec::new(),
        });
        config.proxy_service.push(ProxyServiceConfig {
            web_search_provider: None,
            crs_relay: None,
            id: "svc_test".into(),
            name: "test".into(),
            host: host.into(),
            port: 5580,
            enabled: true,
            skip_user_agent_check: false,
            api_key_ids: vec!["ak_test".into()],
            account_tag: None,
            account_ids: Vec::new(),
            excluded_account_ids: Vec::new(),
            created_at: 0,
            default_provider: String::new(),
            allowed_providers: Vec::new(),
        });
        config
            .validate()
            .unwrap_or_else(|error| panic!("{host} should be local: {error}"));
    }
}

#[test]
fn rejects_disabled_api_key_as_public_credential() {
    let mut config = Config::default();
    config.api_key.push(ApiKeyConfig {
        id: Some("ak_test".into()),
        name: "off".into(),
        key: "sk-test".into(),
        format: ApiKeyFormat::Sk,
        enabled: false,
        skip_user_agent_check: false,
        credits_limit: None,
        allowed_providers: Vec::new(),
        allowed_models: Vec::new(),
    });
    config.proxy_service.push(ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_test".into(),
        name: "test".into(),
        host: "0.0.0.0".into(),
        port: 5580,
        enabled: true,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_test".into()],
        account_tag: None,
        account_ids: Vec::new(),
        excluded_account_ids: Vec::new(),
        created_at: 0,
        default_provider: String::new(),
        allowed_providers: Vec::new(),
    });
    assert!(config.validate().is_err());
}

#[test]
fn rejects_ratios_outside_zero_to_one() {
    let mut config = Config::default();
    config.context.safe_input_ratio = 1.5;
    assert!(config.validate().is_err());

    let mut config = Config::default();
    config.server.adaptive.overload_error_rate = f64::NAN;
    assert!(config.validate().is_err());

    let mut config = Config::default();
    config.server.adaptive.overload_error_rate = 1.1;
    assert!(config.validate().is_err());
}

#[test]
fn adaptive_feedback_sample_count_is_positive_and_bounded() {
    for minimum_samples in [0, 10_001] {
        let mut config = Config::default();
        config.server.adaptive.enabled = true;
        config.server.adaptive.minimum_samples = minimum_samples;
        let error = config
            .validate()
            .expect_err("unsafe adaptive sample count must be rejected");
        assert!(error.to_string().contains("server.adaptive"), "{error}");
    }
}

#[test]
fn rejects_invalid_credit_estimation_coefficient() {
    let mut config = Config::default();
    config.pool.credit_estimate_per_1k_tokens = f64::NAN;
    assert!(config.validate().is_err());
    config.pool.credit_estimate_per_1k_tokens = -0.1;
    assert!(config.validate().is_err());
}

#[test]
fn socket_path_honours_development_environment() {
    assert_eq!(
        default_socket_path_from(Some("/tmp/crosslane"), None),
        "/tmp/crosslane/admin.sock"
    );
    assert_eq!(
        default_socket_path_from(None, Some("/run/user/1000")),
        "/run/user/1000/crosslane/admin.sock"
    );
    assert_eq!(
        default_socket_path_from(None, None),
        "/run/crosslane/admin.sock"
    );
}

fn tagged_account(id: &str, tag: &str) -> Account {
    Account {
        id: id.into(),
        email: format!("{id}@example.com"),
        label: None,
        enabled: true,
        machine_id: "a".repeat(64),
        profile_arn: None,
        upstream_user_id: None,
        credentials: crate::account::Credentials {
            access_token: "secret".into(),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            region: "us-east-1".into(),
            expires_at: 0,
            auth_method: crate::account::AuthMethod::Idc,
        },
        usage: None,
        subscription: None,
        tags: vec![tag.into()],
        created_at: 0,
        credit_exhausted: false,
    }
}

#[test]
fn proxy_service_pool_combines_tag_manual_binding_and_exclusion() {
    let service = ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_team".into(),
        name: "team".into(),
        host: "127.0.0.1".into(),
        port: 5580,
        enabled: true,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_team".into()],
        account_tag: Some("team-a".into()),
        account_ids: vec!["acc_manual".into()],
        excluded_account_ids: vec!["acc_excluded".into()],
        default_provider: String::new(),
        allowed_providers: Vec::new(),
        created_at: 0,
    };

    assert!(service.includes_account(&tagged_account("acc_tagged", "team-a")));
    assert!(service.includes_account(&tagged_account("acc_manual", "team-b")));
    assert!(!service.includes_account(&tagged_account("acc_other", "team-b")));
    assert!(!service.includes_account(&tagged_account("acc_excluded", "team-a")));
    assert!(!service.uses_global_account_pool());
}

#[test]
fn proxy_service_without_tag_uses_only_untagged_accounts_except_exclusions() {
    let service = ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_global".into(),
        name: "global".into(),
        host: "127.0.0.1".into(),
        port: 5580,
        enabled: true,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_global".into()],
        account_tag: None,
        account_ids: Vec::new(),
        excluded_account_ids: vec!["acc_excluded".into()],
        default_provider: String::new(),
        allowed_providers: Vec::new(),
        created_at: 0,
    };

    let untagged = |id: &str| Account {
        tags: Vec::new(),
        ..tagged_account(id, "unused")
    };
    assert!(service.includes_account(&untagged("acc_any")));
    assert!(!service.includes_account(&untagged("acc_excluded")));
    assert!(!service.includes_account(&tagged_account("acc_tagged", "anything")));
    assert!(service.uses_global_account_pool());

    let manual = ProxyServiceConfig {
        account_ids: vec!["acc_manual".into()],
        ..service
    };
    assert!(manual.includes_account(&tagged_account("acc_manual", "anything")));
    assert!(!manual.includes_account(&tagged_account("acc_tagged", "anything")));
}

#[test]
fn proxy_service_multiple_tags_match_the_union_and_roundtrip_as_an_array() {
    let mut service = ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_multi".into(),
        name: "multi".into(),
        host: "127.0.0.1".into(),
        port: 5580,
        enabled: false,
        skip_user_agent_check: false,
        api_key_ids: Vec::new(),
        account_tag: Some(ServiceAccountTags::Many(vec![
            "team-a".into(),
            "team-b".into(),
        ])),
        account_ids: vec!["acc_manual".into()],
        excluded_account_ids: vec!["acc_excluded".into()],
        default_provider: String::new(),
        allowed_providers: Vec::new(),
        created_at: 0,
    };
    assert!(service.includes_account(&tagged_account("acc_a", "team-a")));
    assert!(service.includes_account(&tagged_account("acc_b", "team-b")));
    assert!(service.includes_account(&tagged_account("acc_manual", "other")));
    assert!(!service.includes_account(&tagged_account("acc_other", "other")));
    assert!(!service.includes_account(&tagged_account("acc_excluded", "team-b")));
    assert!(!service.uses_global_account_pool());

    let encoded = toml::to_string(&service).expect("serialize multi-tag service");
    assert!(encoded.contains("account_tag = [\"team-a\", \"team-b\"]"));
    let decoded: ProxyServiceConfig = toml::from_str(&encoded).expect("reload multi-tag service");
    assert_eq!(decoded.selected_account_tags(), ["team-a", "team-b"]);

    service.account_tag = Some("team-a".into());
    let legacy = toml::to_string(&service).expect("serialize legacy service");
    assert!(legacy.contains("account_tag = \"team-a\""));
    let decoded: ProxyServiceConfig = toml::from_str(&legacy).expect("reload legacy service");
    assert_eq!(decoded.selected_account_tags(), ["team-a"]);
}

#[test]
fn proxy_service_rejects_empty_duplicate_and_malformed_account_tags() {
    let mut config = Config::default();
    config.proxy_service.push(ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_multi".into(),
        name: "multi".into(),
        host: "127.0.0.1".into(),
        port: 5580,
        enabled: false,
        skip_user_agent_check: false,
        api_key_ids: Vec::new(),
        account_tag: None,
        account_ids: Vec::new(),
        excluded_account_ids: Vec::new(),
        default_provider: String::new(),
        allowed_providers: Vec::new(),
        created_at: 0,
    });
    for tags in [
        vec![],
        vec!["team-a".into(), "team-a".into()],
        vec!["team-a".into(), " team-b".into()],
    ] {
        config.proxy_service[0].account_tag = Some(ServiceAccountTags::Many(tags));
        assert!(config.validate().is_err());
    }
}

#[test]
fn proxy_service_account_references_reject_surrounding_whitespace() {
    let mut config = Config::default();
    config.api_key.push(ApiKeyConfig {
        id: Some("ak_team".into()),
        name: "team".into(),
        key: "sk-team".into(),
        format: ApiKeyFormat::Sk,
        enabled: true,
        skip_user_agent_check: false,
        credits_limit: None,
        allowed_providers: Vec::new(),
        allowed_models: Vec::new(),
    });
    config.proxy_service.push(ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: "svc_team".into(),
        name: "team".into(),
        host: "127.0.0.1".into(),
        port: 5580,
        enabled: false,
        skip_user_agent_check: false,
        api_key_ids: vec!["ak_team".into()],
        account_tag: Some("team-a".into()),
        account_ids: vec![" acc_manual".into()],
        excluded_account_ids: Vec::new(),
        default_provider: String::new(),
        allowed_providers: Vec::new(),
        created_at: 0,
    });
    assert!(config
        .validate()
        .expect_err("manual account whitespace must be rejected")
        .to_string()
        .contains("surrounding whitespace"));

    config.proxy_service[0].account_ids.clear();
    config.proxy_service[0].excluded_account_ids = vec!["acc_excluded ".into()];
    assert!(config
        .validate()
        .expect_err("excluded account whitespace must be rejected")
        .to_string()
        .contains("surrounding whitespace"));
}

#[test]
fn provider_model_cache_staleness_cannot_be_shorter_than_ttl() {
    let mut config = Config::default();
    let mut provider = ProviderConfig::default();
    provider.models.cache_ttl_ms = 60_000;
    provider.models.max_stale_ms = 30_000;
    config.provider = vec![provider];
    let error = config
        .validate()
        .expect_err("provider stale window shorter than TTL must fail");
    assert!(error.to_string().contains("max_stale_ms"), "{error}");
}

#[test]
fn kiro_provider_id_cannot_be_reassigned_to_another_driver() {
    let config = Config {
        provider: vec![ProviderConfig {
            id: "kiro".into(),
            kind: "copilot".into(),
            ..ProviderConfig::default()
        }],
        ..Config::default()
    };
    let error = config
        .validate()
        .expect_err("the legacy Kiro identity must stay reserved");
    assert!(error.to_string().contains("reserved"), "{error}");
}

#[test]
fn provider_credit_conditions_cannot_silently_cross_provider_boundaries() {
    let mut config = Config {
        provider: vec![
            ProviderConfig::default(),
            ProviderConfig {
                id: "copilot".into(),
                kind: "copilot".into(),
                ..ProviderConfig::default()
            },
        ],
        model_mapping: vec![ModelMappingRule {
            name: "low-credit-cross-provider".into(),
            source_models: vec!["claude-opus-*".into()],
            target_models: vec!["copilot/gpt-test".into()],
            max_remaining_credit_percent: Some(10.0),
            ..ModelMappingRule::default()
        }],
        ..Config::default()
    };
    config.provider[0].routing.allow_cross_provider_fallback = true;

    let error = config
        .validate()
        .expect_err("account-aware routing cannot change provider after Kiro selection");
    assert!(
        error
            .to_string()
            .contains("cannot route from Kiro to another provider"),
        "{error}"
    );

    config.model_mapping[0].target_models = vec!["gpt-test".into()];
    config.model_mapping[0].providers = vec!["copilot".into()];
    let error = config
        .validate()
        .expect_err("Copilot has no Kiro credit percentage context");
    assert!(
        error
            .to_string()
            .contains("available only for the Kiro provider"),
        "{error}"
    );
}

#[test]
fn cross_provider_mapping_requires_an_explicit_source_opt_in() {
    let mut config = Config {
        provider: vec![
            ProviderConfig::default(),
            ProviderConfig {
                id: "copilot".into(),
                kind: "copilot".into(),
                ..ProviderConfig::default()
            },
        ],
        model_mapping: vec![ModelMappingRule {
            name: "kiro-to-copilot".into(),
            source_models: vec!["team-fast".into()],
            target_models: vec!["copilot/gpt-test".into()],
            providers: vec!["kiro".into()],
            ..ModelMappingRule::default()
        }],
        ..Config::default()
    };

    let error = config
        .validate()
        .expect_err("cross-provider routing must be explicitly enabled on the source");
    assert!(
        error
            .to_string()
            .contains("allow_cross_provider_fallback = true"),
        "{error}"
    );

    config.provider[0].routing.allow_cross_provider_fallback = true;
    config
        .validate()
        .expect("the source provider opt-in must enable the cross-provider rule");
}
#[test]
fn disabled_models_validate_exact_global_ids_and_round_trip() {
    let mut config = Config::default();
    for invalid in ["", "*", "gpt ?", "kiro/claude-sonnet-4.6"] {
        config.models.disabled = vec![invalid.into()];
        assert!(config.validate().is_err(), "{invalid}");
    }
    config.models.disabled = vec!["claude-sonnet-4.6".into(), "gpt-test".into()];
    config.validate().unwrap();
    let decoded: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert!(decoded.is_model_disabled("kiro/sonnet4.6"));
    assert!(!decoded.is_model_disabled("claude-sonnet-4.5"));
    assert_eq!(decoded.models.disabled, config.models.disabled);
}

#[test]
fn refresh_concurrency_defaults_for_legacy_tasks_and_rejects_unbounded_batches() {
    let mut config: Config = toml::from_str("[tasks]\nstatus_check_interval_ms = 30000\n").unwrap();
    assert_eq!(config.tasks.account_refresh_concurrency, 4);
    for width in [0, 1, 4, 8, 9] {
        config.tasks.account_refresh_concurrency = width;
        assert_eq!(config.validate().is_ok(), (1..=8).contains(&width));
    }
}
