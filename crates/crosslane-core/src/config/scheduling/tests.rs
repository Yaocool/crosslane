use super::*;

const POLICY: &str = r#"
[pool.untagged]
mode = "enforce"
[[pool.untagged.transfer_target]]
model = "gpt-5.6-sol"
[[pool.untagged.claude.failover]]
name = "claude-to-sol"
enabled = true
service_ids = ["svc"]
api_key_ids = ["ak"]
source_models = ["claude-opus-5", "claude-sonnet-4.6"]
when = "claude_group_empty"
target_mapping = "to-sol"
[pool.untagged.claude.failover.partial]
mode = "adaptive"
triggers = ["member_loss", "sustained_load"]
allow_zero_on_duty = true
resume_after_full = true
[pool.untagged.claude.failover.quality]
accepted = true
max_ttft_ms = 5000
max_idle_ms = 30000
max_duration_ms = 90000
min_success_rate = 0.99
cost_ratio = 1.0

[[model_mapping]]
name = "to-sol"
type = "alias"
source_models = ["sol"]
target_models = ["gpt-5.6-sol"]
target_account_group = "non_claude"

[[api_key]]
id = "ak"
name = "test"
key = "sk-test"

[[proxy_service]]
id = "svc"
name = "test"
host = "127.0.0.1"
port = 6200
api_key_ids = ["ak"]
"#;

fn config() -> Config {
    let c: Config = toml::from_str(POLICY).unwrap();
    c.validate().unwrap();
    c
}

#[test]
fn catalog_timing_defaults_and_explicit_intervals_work_for_both_policy_formats() {
    for section in ["pool.scheduling", "pool.untagged"] {
        let cfg: Config = toml::from_str(&format!("[{section}]")).unwrap();
        let catalog = cfg.pool.untagged.unwrap().catalog;
        assert_eq!(catalog.refresh_seconds, 5);
        assert_eq!(catalog.max_requests_per_second, 80);
        let legacy: Config = toml::from_str(&format!(
            "[{section}.catalog]\nrefresh_seconds = 30\nmax_requests_per_second = 12"
        ))
        .unwrap();
        legacy.validate().unwrap();
        let saved = toml::to_string(&legacy).unwrap();
        let restored: Config = toml::from_str(&saved).unwrap();
        let restored = restored.pool.untagged.unwrap().catalog;
        assert_eq!(restored.refresh_seconds, 30);
        assert_eq!(restored.max_requests_per_second, 12);
        for rate in [0, 6, 1001] {
            let cfg: Config = toml::from_str(&format!(
                "[{section}.catalog]\nmax_requests_per_second = {rate}"
            ))
            .unwrap();
            assert_eq!(cfg.validate().is_ok(), rate == 6);
        }
        assert_eq!(catalog.absence_confirmations, 2);
        assert_eq!(catalog.confirmation_interval_seconds, 2);

        let cfg: Config = toml::from_str(&format!(
            "[{section}.catalog]\nrefresh_seconds = 300\nconfirmation_interval_seconds = 300"
        ))
        .unwrap();
        cfg.validate().unwrap();
        let catalog = cfg.pool.untagged.unwrap().catalog;
        assert_eq!(catalog.refresh_seconds, 300);
        assert_eq!(catalog.confirmation_interval_seconds, 300);
    }
}

#[test]
fn short_policy_expands_to_one_validated_policy_without_affecting_legacy_defaults() {
    let legacy: Config = toml::from_str("[pool.untagged]").unwrap();
    let p = legacy.pool.untagged.as_ref().unwrap();
    assert_eq!(p, &UntaggedConfig::default());
    assert!(legacy.pool.schedules(&[]));
    assert!(!legacy.pool.schedules(&["prod".into()]));
    assert!(!toml::to_string(p)
        .unwrap()
        .lines()
        .any(|line| line.starts_with("scope =")));
    let cfg: Config = toml::from_str(
        r#"
        [pool.scheduling]
        mode = "auto"
        scope = "selected"
        tags = ["prod", "team-a"]
        active_minutes = 60
        rest_minutes = 30
        pool_size = 0
        target_concurrency = 2
        max_concurrency = 3
        [pool.scheduling.catalog]
        confirmation_interval_seconds = 180
    "#,
    )
    .unwrap();
    cfg.validate().unwrap();
    assert!(!cfg.pool.schedules(&[]));
    assert!(!cfg.pool.schedules(&["private".into()]));
    assert!(cfg.pool.schedules(&["private".into(), "team-a".into()]));
    let p = cfg.pool.untagged.as_ref().unwrap();
    assert_eq!(p.mode, UntaggedMode::Enforce);
    assert_eq!(p.rotation.batch_interval_minutes, 10);
    assert_eq!(p.rotation.rest_minutes, 30);
    assert_eq!(p.claude.size_mode, SizeMode::Auto);
    assert_eq!(p.claude.max_concurrent, 3);
    assert_eq!(p.catalog.confirmation_interval_seconds, 180);
    let round_trip: Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(round_trip.pool.untagged, cfg.pool.untagged);
    let cfg: Config = toml::from_str("[pool.scheduling]\nscope='all'\npool_size=3").unwrap();
    cfg.validate().unwrap();
    assert!(cfg.pool.schedules(&[]) && cfg.pool.schedules(&["any".into()]));
    assert_eq!(cfg.pool.untagged.unwrap().claude.fixed_size, Some(3));
}

#[test]
fn shorthand_never_merges_ambiguous_policies_or_grants_transfer_permissions() {
    for invalid in [
        "[pool.untagged]\n[pool.scheduling]",
        "[pool.scheduling]\nactive_minutes=12\n[pool.scheduling.rotation]\nactive_minutes=24",
        "[pool.scheduling]\nscope='selected'",
        "[pool.scheduling]\nscope='selected'\ntags=['x','x']",
        "[pool.scheduling]\nscope='all'\ntags=['x']",
        "[pool.scheduling]\nscope='selected'\ntags=[' ']",
        "[pool.scheduling]\ntarget_concurrency=3\nmax_concurrency=2",
        "[pool.scheduling]\nmax_concurreny=2",
    ] {
        assert!(
            !toml::from_str::<Config>(invalid).is_ok_and(|c| c.validate().is_ok()),
            "{invalid}"
        );
    }
    let preset: Config = toml::from_str(
        r#"
        [pool.scheduling]
        mode = "auto"
        scope = "all"
        max_concurrency = 1
        active_minutes = 3
        rest_minutes = 2
        failover = "adaptive"
        fallback_model = "gpt-5.6-sol"
    "#,
    )
    .unwrap();
    preset.validate().unwrap();
    let p = preset.pool.untagged.unwrap();
    assert_eq!(p.failover_preset, Some(PartialMode::Adaptive));
    assert!(p.claude.failover.is_empty());
    assert_eq!(p.effective_hard_limit(50), 1);
    let off = POLICY.replace("[pool.untagged]", "[pool.untagged]\nfailover = 'off'");
    let cfg: Config = toml::from_str(&off).unwrap();
    cfg.validate().unwrap();
    assert!(!cfg.pool.untagged.unwrap().claude.failover[0].enabled);
    let short = POLICY
        .replace("pool.untagged", "pool.scheduling")
        .replace(
            "[[pool.scheduling.transfer_target]]\nmodel =",
            "failover = \"adaptive\"\nfallback_model =",
        )
        .replace(
            "mode = \"adaptive\"\ntriggers = [\"member_loss\", \"sustained_load\"]",
            "",
        );
    let cfg: Config = toml::from_str(&short).unwrap();
    cfg.validate().unwrap();
    assert_eq!(cfg.pool.untagged, config().pool.untagged);
    assert!(
        toml::from_str::<Config>(&short.replace("service_ids = [\"svc\"]", ""))
            .unwrap()
            .validate()
            .is_err()
    );
}

fn invalid(c: &Config, field: &str) {
    let msg = c.validate().unwrap_err().to_string();
    assert!(msg.contains(field), "expected {field:?} in {msg:?}");
}

#[test]
fn disabled_by_default_and_legacy_config_round_trips_without_new_fields() {
    let legacy: Config = toml::from_str(
        r#"[[model_mapping]]
name = "legacy"
type = "alias"
source_models = ["old"]
target_models = ["auto"]
"#,
    )
    .unwrap();
    legacy.validate().unwrap();
    assert!(legacy.pool.untagged.is_none());
    assert!(legacy.model_mapping[0].target_account_group.is_none());
    let raw = toml::to_string(&legacy).unwrap();
    assert!(!raw.contains("untagged"));
    assert!(!raw.contains("target_account_group"));

    let c: Config = toml::from_str("[pool.untagged]").unwrap();
    c.validate().unwrap();
    let p = c.pool.untagged.unwrap();
    assert!(!p.executing());
    assert_eq!(p.mode, UntaggedMode::Observe);
    let r = p.rotation;
    assert_eq!(
        (r.active_minutes, r.rest_minutes, r.batch_interval_minutes),
        (60, 30, 10)
    );
    assert_eq!(r.shortage_policy, ShortagePolicy::Adaptive);
    assert!(r.prefer_continuity && r.allow_shift_extension);
    assert_eq!(r.max_shift_extension_minutes, 15);
    assert_eq!(r.extension_minutes(), 15);
    assert_eq!(p.non_claude.max_concurrent, 0);
    assert!(!p.non_claude.rotation_enabled);
    assert!(p.transfer_target.is_empty() && p.claude.failover.is_empty());
    let f = FailoverConfig::default();
    assert!(!f.enabled && !f.allow_empty_start && !f.allow_recovery_probe);
    assert_eq!(f.when, FailoverWhen::Never);
    assert!(!f.partial.mode.executing());
    assert!(
        !f.partial.safe_on_hold && !f.partial.allow_zero_on_duty && !f.partial.resume_after_full
    );
}

#[test]
fn policy_round_trips_including_nested_arrays_and_explicit_approval() {
    let original = config();
    let from_toml: Config = toml::from_str(&toml::to_string_pretty(&original).unwrap()).unwrap();
    let from_json: Config =
        serde_json::from_value(serde_json::to_value(&original).unwrap()).unwrap();
    for c in [from_toml, from_json] {
        c.validate().unwrap();
        assert_eq!(c.pool.untagged, original.pool.untagged);
        let p = c.pool.untagged.unwrap();
        assert!(p.executing());
        assert_eq!(p.transfer_target[0].model, "gpt-5.6-sol");
        assert_eq!(
            p.claude.failover[0].approved_quality().unwrap().cost_ratio,
            1.0
        );
        assert_eq!(
            c.model_mapping[0].target_account_group,
            Some(AccountGroup::NonClaude)
        );
    }
}

#[test]
fn missing_acceptance_price_or_slo_does_not_implicitly_approve_transfers() {
    let mut f = config().pool.untagged.unwrap().claude.failover.remove(0);
    let verified = f.quality.take().unwrap();
    assert!(f.approved_quality().is_none());
    for incomplete in [
        FailoverQualityConfig {
            accepted: false,
            ..verified.clone()
        },
        FailoverQualityConfig {
            cost_ratio: 0.0,
            ..verified.clone()
        },
        FailoverQualityConfig {
            cost_ratio: 1.1,
            ..verified.clone()
        },
        FailoverQualityConfig {
            max_ttft_ms: 0,
            ..verified.clone()
        },
        FailoverQualityConfig {
            max_idle_ms: 0,
            ..verified.clone()
        },
        FailoverQualityConfig {
            max_duration_ms: 1000,
            ..verified.clone()
        },
        FailoverQualityConfig {
            min_success_rate: 0.0,
            ..verified.clone()
        },
    ] {
        f.quality = Some(incomplete);
        assert!(f.approved_quality().is_none());
    }
    f.quality = Some(FailoverQualityConfig {
        cost_ratio: 1.1,
        ..verified
    });
    f.partial.max_extra_cost_ratio = 0.1;
    assert!(f.approved_quality().is_some());

    let mut c = config();
    let p = c.pool.untagged.as_mut().unwrap();
    p.transfer_target.clear();
    p.claude.failover[0].quality = None;
    c.validate().unwrap(); // Valid observation-only policy.
}

#[test]
fn unknown_nested_fields_modes_triggers_and_groups_fail_closed() {
    for (from, to) in [
        ("mode = \"enforce\"", "mode = \"enabled\""),
        ("mode = \"enforce\"", "rotate_now = true"),
        (
            "mode = \"adaptive\"",
            "mode = \"overflow\"\nmax_infligt = 10",
        ),
        ("sustained_load", "model_loss"),
        ("non_claude", "nonclaude"),
        ("target_account_group", "target_account_grop"),
        ("target_account_group", "account_group"),
        ("target_account_group", "target-group"),
        (
            "target_account_group",
            "schedule = { mod = 'daily' }\ntarget_account_group",
        ),
        ("accepted = true", "approved = true"),
        ("model = \"gpt-5.6-sol\"", "unlimited = true"),
    ] {
        assert!(
            toml::from_str::<Config>(&POLICY.replace(from, to)).is_err(),
            "{to}"
        );
    }
}

#[test]
fn unknown_legacy_extensions_still_load_without_group_policy() {
    let config: Config = toml::from_str(
        r#"
[[model_mapping]]
name = "legacy"
type = "alias"
source_models = ["fast"]
target_models = ["gpt-5.6-sol"]
deployment_note = "legacy extension"
[model_mapping.schedule]
mode = "daily"
days = ["mon"]
local_label = "old metadata"
"#,
    )
    .unwrap();
    config.validate().unwrap();
    assert_eq!(
        config.model_mapping[0].schedule.as_ref().unwrap().mode,
        "daily"
    );
}

#[test]
fn fixed_ratio_auto_and_manual_caps_are_distinct() {
    let mut c = config();
    c.pool.max_concurrent_per_account = 1;
    invalid(&c, ".adaptive");
    c.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Hold;
    c.validate().unwrap();
    let p = c.pool.untagged.as_ref().unwrap();
    assert_eq!(p.effective_hard_limit(0), 2);
    assert_eq!(p.effective_hard_limit(1), 1);
    c.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    assert_eq!(c.pool.untagged.as_ref().unwrap().effective_hard_limit(0), 3);
    {
        let claude = &mut c.pool.untagged.as_mut().unwrap().claude;
        claude.adaptive.mode = AdaptiveMode::Manual;
        claude.adaptive.manual_limit = 1;
        claude.size_mode = SizeMode::Fixed;
        claude.fixed_size = Some(1); // Less than auto's min_size.
        claude.queue.capacity = 0;
        claude.queue.wait_ms = 0;
    }
    c.validate().unwrap();
    c.pool.untagged.as_mut().unwrap().claude.active_ratio = Some(0.25);
    invalid(&c, ".size_mode");
    {
        let claude = &mut c.pool.untagged.as_mut().unwrap().claude;
        claude.fixed_size = None;
        claude.size_mode = SizeMode::Ratio;
    }
    c.validate().unwrap();
    for bad in [0.0, 1.1, f64::NAN] {
        c.pool.untagged.as_mut().unwrap().claude.active_ratio = Some(bad);
        invalid(&c, ".size_mode");
    }
}

#[test]
fn short_shifts_diagnose_the_incompatible_window_and_accept_batch_or_staggered() {
    let mut c = config();
    {
        let r = &mut c.pool.untagged.as_mut().unwrap().rotation;
        r.active_minutes = 5;
        r.rest_minutes = 4;
        r.drain_budget_minutes = 0;
    }
    invalid(&c, ".rotation.batch_interval_minutes");
    c.pool
        .untagged
        .as_mut()
        .unwrap()
        .rotation
        .batch_interval_minutes = 1;
    invalid(&c, ".rotation.prepare_minutes");
    c.pool.untagged.as_mut().unwrap().rotation.prepare_minutes = 1;
    invalid(&c, ".rotation.near_handoff_minutes");
    c.pool
        .untagged
        .as_mut()
        .unwrap()
        .rotation
        .near_handoff_minutes = 1;
    c.validate().unwrap();
    {
        let r = &mut c.pool.untagged.as_mut().unwrap().rotation;
        assert_eq!(r.groups(), 2);
        r.drain_budget_minutes = 1;
        assert_eq!(r.groups(), 3);
        r.handoff = RotationHandoff::Batch;
        r.batch_interval_minutes = 30;
    }
    c.validate().unwrap();
    c.pool.untagged.as_mut().unwrap().rotation.active_minutes = 0;
    invalid(&c, ".rotation.active_minutes");
}

#[test]
fn overload_thresholds_must_fit_the_per_model_history() {
    let mut c = config();
    {
        let a = &mut c.pool.untagged.as_mut().unwrap().claude.adaptive;
        a.minimum_attempts = MAX_ADAPTIVE_SAMPLES;
        a.minimum_overloads = MAX_ADAPTIVE_SAMPLES;
    }
    c.validate().unwrap();
    for invalid_count in [0, MAX_ADAPTIVE_SAMPLES + 1] {
        let mut bad = c.clone();
        bad.pool
            .untagged
            .as_mut()
            .unwrap()
            .claude
            .adaptive
            .minimum_attempts = invalid_count;
        invalid(&bad, ".adaptive.minimum_attempts");
        let mut bad = c.clone();
        bad.pool
            .untagged
            .as_mut()
            .unwrap()
            .claude
            .adaptive
            .minimum_overloads = invalid_count;
        invalid(&bad, ".adaptive.minimum_overloads");
    }
}

#[test]
fn unbounded_auto_plan_checks_initial_slot_product() {
    let mut c = config();
    c.pool.max_concurrent_per_account = 0;
    {
        let claude = &mut c.pool.untagged.as_mut().unwrap().claude;
        claude.max_size = 0;
        claude.max_concurrent = usize::MAX / 2;
        claude.adaptive.mode = AdaptiveMode::Manual;
        claude.adaptive.manual_limit = claude.max_concurrent;
    }
    invalid(&c, ".claude");
    // Both the legacy limit and the fixed roster can constrain the product.
    c.pool.max_concurrent_per_account = 2;
    c.validate().unwrap();
    c.pool.max_concurrent_per_account = 0;
    let claude = &mut c.pool.untagged.as_mut().unwrap().claude;
    claude.size_mode = SizeMode::Fixed;
    claude.fixed_size = Some(2);
    claude.max_size = 60;
    c.validate().unwrap();
}

#[cfg(target_pointer_width = "64")]
#[test]
fn transfer_token_capacity_must_fit_milli_tokens() {
    let mut c = config();
    let largest = (u64::MAX / 1_000) as usize;
    c.pool.untagged.as_mut().unwrap().transfer_target[0].start_burst = largest;
    c.validate().unwrap();
    c.pool.untagged.as_mut().unwrap().transfer_target[0].start_burst = largest + 1;
    invalid(&c, ".start_burst");
}

#[test]
fn invalid_rotation_pressure_confirmation_and_recovery_bounds_are_rejected() {
    let base = config();
    let check = |field: &str, change: fn(&mut UntaggedConfig)| {
        let mut c = base.clone();
        change(c.pool.untagged.as_mut().unwrap());
        invalid(&c, field);
    };
    check(".rotation", |p| p.rotation.batch_interval_minutes = 17);
    check(".rotation", |p| p.rotation.reserve_ratio = 1.0);
    check(".rotation", |p| p.rotation.rest_minutes = u64::MAX);
    check(".rotation", |p| {
        p.rotation.prepare_minutes = p.rotation.active_minutes
    });
    check(".catalog", |p| p.catalog.absence_confirmations = 1);
    check(".catalog.max_stale_seconds", |p| {
        p.catalog.max_stale_seconds = 901
    });
    check(".catalog", |p| {
        p.catalog.confirmation_interval_seconds = p.catalog.max_stale_seconds
    });
    check(".absence_recheck_seconds", |p| {
        p.claude.failover[0].absence_recheck_seconds = p.catalog.max_stale_seconds
    });
    check(".non_claude", |p| p.non_claude.max_concurrent = 2);
    check(".non_claude", |p| p.non_claude.rotation_enabled = true);
    check(".claude", |p| p.claude.max_size = usize::MAX);
    check(".adaptive", |p| p.claude.adaptive.target_utilization = 1.0);
    check(".adaptive", |p| {
        p.claude.adaptive.target_utilization = f64::MIN_POSITIVE
    });
    check(".adaptive", |p| p.claude.adaptive.sample_interval_ms = 0);
    check(".adaptive", |p| p.claude.adaptive.min_limit = 1);
    check(".burst", |p| p.claude.burst.max_per_account = 4);
    check(".queue", |p| p.claude.queue.review_after_ms = 0);
    check(".sustained_load", |p| {
        p.claude.sustained_load.recover_mean_ratio = 0.9
    });
    check(".shared", |p| p.shared.reserved_claude_streams = usize::MAX);
    check(".shared", |p| {
        p.shared.reserved_claude_streams = Config::default().upstream.pool.stream_max_connections
    });
    check(".shared", |p| {
        p.shared.reserved_claude_requests = Config::default().server.max_concurrent_requests
    });
    check(".shared", |p| p.shared.claude_weight = usize::MAX);
    check(".incident", |p| p.claude.incident.retry_spacing_ms = 0);
    check(".recovery", |p| p.claude.recovery.first_slots = 2);
    check(".recovery", |p| p.claude.recovery.backoff_max_seconds = 1);
    check(".transfer_target", |p| p.transfer_target[0].start_burst = 0);
    check(".transfer_target", |p| {
        p.transfer_target[0].fast_failure_count = MAX_TRANSFER_SAMPLES + 1
    });
    check(".transfer_target", |p| {
        p.transfer_target[0].slow_count = MAX_TRANSFER_SAMPLES + 1
    });
    check(".partial.min_quality_samples", |p| {
        p.claude.failover[0].partial.min_quality_samples = MAX_TRANSFER_SAMPLES + 1
    });
    check(".transfer_target", |p| {
        p.transfer_target.push(p.transfer_target[0].clone())
    });
    let mut c = base;
    c.models.dynamic_discovery = false;
    invalid(&c, "dynamic_discovery");
    c.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    c.validate().unwrap();
}

#[test]
fn grouped_aliases_cannot_drop_their_group_or_cross_provider() {
    let mut c = config();
    c.pool.untagged = None;
    invalid(&c, "target_account_group");
    c.model_mapping[0].enabled = false;
    c.validate().unwrap();
    let mut c = config();
    c.pool.untagged.as_mut().unwrap().claude.failover.clear();
    for bad in [
        "auto",
        "claude-opus-5",
        "opus-5",
        "copilot/gpt-5",
        "gpt-*",
        "kiro/auto",
    ] {
        c.model_mapping[0].target_models = vec![bad.into()];
        invalid(&c, "target_account_group");
    }
    c.model_mapping[0].target_models = vec!["gpt-5.6-sol".into(), "glm-5".into()];
    invalid(&c, "target_account_group");
    c.model_mapping[0].kind = "loadbalance".into();
    c.model_mapping[0].weights = Some(vec![3, 2]);
    c.validate().unwrap();
    c.model_mapping[0].max_remaining_credit_percent = Some(30.0);
    invalid(&c, "target_account_group");
}

#[test]
fn scoped_target_schedule_must_not_silently_expand_to_all_day() {
    for schedule in [
        r#"mode="daily""#,
        r#"mode="daily"
start="25:00"
end="08:00""#,
        r#"mode="daily"
days=["never"]"#,
        r#"mode="range"
start_at=200
end_at=100"#,
    ] {
        let mut c = config();
        c.model_mapping[0].schedule = Some(toml::from_str(schedule).unwrap());
        invalid(&c, "schedule");
    }
    let mut c = config();
    c.model_mapping[0].schedule =
        Some(toml::from_str("mode='daily'\nstart='22:00'\nend='08:00'").unwrap());
    c.validate().unwrap();
}

#[test]
fn conditional_scope_requires_an_unambiguous_target_and_bound_key() {
    let mut c: Config = toml::from_str(&format!("{POLICY}\naccount_tag = 'team-a'")).unwrap();
    invalid(&c, ".untagged_only");
    c.pool.untagged.as_mut().unwrap().claude.failover[0].untagged_only = true;
    c.validate().unwrap();
    for bad in [
        "claude-*",
        "claude-5",
        "claude-opus",
        "auto",
        "opus-5",
        "kiro/claude-opus-5",
        "claude-sonet-5",
    ] {
        let mut c = config();
        c.pool.untagged.as_mut().unwrap().claude.failover[0].source_models = vec![bad.into()];
        invalid(&c, ".source_models");
    }
    let mut c = config();
    c.model_mapping[0].target_account_group = Some(AccountGroup::Claude);
    invalid(&c, ".target_mapping");
    let mut c = config();
    c.model_mapping[0].enabled = false;
    invalid(&c, ".target_mapping");
    let mut c = config();
    c.model_mapping[0].target_models = vec!["glm-5".into()];
    invalid(&c, ".target_mapping");
    let mut c = config();
    c.pool.untagged.as_mut().unwrap().claude.failover[0].api_key_ids = vec!["unknown".into()];
    invalid(&c, ".api_key_ids");
    let mut c: Config = toml::from_str(&format!(
        "{POLICY}\n[[api_key]]\nid='other'\nkey='sk-other'\nname='other'"
    ))
    .unwrap();
    c.model_mapping[0].api_key_ids = Some(vec!["other".into()]);
    invalid(&c, "no common");
}

#[test]
fn mapping_service_exclusions_apply_to_failover_targets_and_conflicts() {
    let mut c = config();
    let mut shadow = c.model_mapping[0].clone();
    shadow.name = "shadow".into();
    shadow.source_models = vec!["claude-*".into()];
    shadow.excluded_service_ids = vec!["svc".into()];
    c.model_mapping.push(shadow);
    c.validate().unwrap();
    c.model_mapping[0].excluded_service_ids = vec!["svc".into()];
    invalid(&c, "no common");
}

#[test]
fn alias_glob_and_duplicate_conditional_conflicts_are_rejected_even_at_lower_priority() {
    let base = config();
    for source in [
        "claude-*",
        "kiro/claude-opus-5",
        "anthropic.claude-opus-5",
        "claude-5-opus",
        "opus5",
        "*opus-5",
        "claudeopus*",
        "gpt-*",
        "sol",
    ] {
        let mut c = base.clone();
        let mut rule = c.model_mapping[0].clone();
        rule.name = "shadow".into();
        rule.source_models = vec![source.into()];
        rule.priority = 100;
        rule.target_account_group = None;
        c.model_mapping.push(rule);
        invalid(&c, "conflicts with mapping");
        c.model_mapping[1].enabled = false;
        c.validate().unwrap();
    }
    let mut c = base;
    let rules = &mut c.pool.untagged.as_mut().unwrap().claude.failover;
    let mut overlapping = rules[0].clone();
    overlapping.name = "other".into();
    rules.push(overlapping);
    invalid(&c, "overlaps another");
    c.pool.untagged.as_mut().unwrap().claude.failover[1].source_models =
        vec!["claude-haiku-4.5".into()];
    c.validate().unwrap();
}

#[test]
fn dated_claude_glob_cannot_shadow_conditional_source() {
    let mut c = config();
    let mut shadow = c.model_mapping[0].clone();
    shadow.name = "dated".into();
    shadow.target_account_group = None;
    c.model_mapping.push(shadow);
    for pattern in [
        "claude-opus-5-20*",
        "anthropic.claude-opus-5-2026*26",
        "opus5-2026*20261226",
        "*-20261226-latest",
        "anth*opus-5-20261226",
    ] {
        c.model_mapping[1].source_models = vec![pattern.into()];
        invalid(&c, "conflicts with mapping");
    }
    for pattern in [
        "claude-opus-4-20*",
        "claude-opus-5-19*",
        "opus5-2025*20261226",
        "claude-opus-5-20*experiment",
    ] {
        c.model_mapping[1].source_models = vec![pattern.into()];
        c.validate().unwrap();
    }
    let mut key = c.api_key[0].clone();
    key.id = Some("other".into());
    key.name = "other".into();
    key.key = "sk-other".into();
    c.api_key.push(key);
    c.proxy_service[0].api_key_ids.push("other".into());
    c.model_mapping[1].source_models = vec!["claude-opus-5-20*".into()];
    c.model_mapping[1].api_key_ids = Some(vec!["other".into()]);
    c.validate().unwrap();
}

#[test]
fn disabled_rule_allows_turning_off_sustained_load_without_enabling_it_on_reload() {
    for mode in [SustainedLoadMode::Observe, SustainedLoadMode::Off] {
        let mut c = config();
        let claude = &mut c.pool.untagged.as_mut().unwrap().claude;
        claude.failover[0].enabled = false;
        claude.sustained_load.mode = mode;
        c.validate().unwrap();
        c.pool.untagged.as_mut().unwrap().claude.failover[0].enabled = true;
        invalid(&c, ".partial");
    }
}

#[test]
fn unknown_routing_selectors_are_not_echoed() {
    for field in ["api_key_ids", "service_ids"] {
        let mut c = config();
        let rule = &mut c.pool.untagged.as_mut().unwrap().claude.failover[0];
        let ids = if field == "api_key_ids" {
            &mut rule.api_key_ids
        } else {
            &mut rule.service_ids
        };
        ids.push("sk-accidental".into());
        let error = c.validate().unwrap_err().to_string();
        assert!(error.contains(&format!(".{field}.1")));
        assert!(!error.contains("sk-accidental"));
    }
    for service in [true, false] {
        let mut c = config();
        let (ids, field) = if service {
            (&mut c.proxy_service[0].api_key_ids, "api_key_ids")
        } else {
            (&mut c.model_mapping[0].service_ids, "service_ids")
        };
        let position = ids.len();
        ids.push("sk-accidental".into());
        let error = c.validate().unwrap_err().to_string();
        assert!(error.contains(&format!(".{field}.{position}")), "{error}");
        assert!(!error.contains("sk-accidental"));
    }
}

#[test]
fn claude_code_overflow_requires_explicit_class_and_capacity_trigger() {
    let mut cfg = config();
    let rule = &mut cfg.pool.untagged.as_mut().unwrap().claude.failover[0];
    assert!(rule.partial.allows_request_class("messages:medium"));
    assert!(!rule.partial.allows_request_class("claude_code:long"));
    rule.partial.request_classes.push("claude_code".into());
    invalid(&cfg, ".partial.request_classes");
    let rule = &mut cfg.pool.untagged.as_mut().unwrap().claude.failover[0];
    rule.partial.triggers.push(PartialTrigger::CapacityShortage);
    cfg.validate().unwrap();
    let rule = &mut cfg.pool.untagged.as_mut().unwrap().claude.failover[0];
    rule.partial.request_classes = vec!["claude_code".into()];
    assert!(rule.partial.allows_request_class("claude_code:long"));
    assert!(!rule.partial.allows_request_class("messages:short"));
    assert!(!rule.partial.allows_request_class("claude_code:unknown"));
    cfg.validate().unwrap();
    for classes in [vec![], vec!["claude_code".into(), "claude_code".into()]] {
        cfg.pool.untagged.as_mut().unwrap().claude.failover[0]
            .partial
            .request_classes = classes;
        invalid(&cfg, ".partial.request_classes");
    }
}

#[test]
fn partial_permissions_cannot_expand_into_a_different_trigger_or_class() {
    let base = config();
    let check = |field: &str, change: fn(&mut FailoverConfig)| {
        let mut c = base.clone();
        change(&mut c.pool.untagged.as_mut().unwrap().claude.failover[0]);
        invalid(&c, field);
    };
    check(".partial", |f| f.partial.triggers.clear());
    check(".partial", |f| {
        f.partial.triggers = vec![PartialTrigger::DemandSpike]
    });
    check(".partial", |f| {
        f.partial.request_classes = vec!["chat".into()]
    });
    check(".partial", |f| f.partial.max_share = 0.0);
    check(".partial", |f| f.partial.retry_ratio = 1.1);
    check(".partial", |f| f.partial.max_retries_per_request = 2);
    check(".partial", |f| f.when = FailoverWhen::Never);
    check(".quality", |f| {
        f.quality.as_mut().unwrap().cost_ratio = f64::INFINITY
    });
    let mut c = base;
    c.pool.untagged.as_mut().unwrap().claude.sustained_load.mode = SustainedLoadMode::Observe;
    invalid(&c, ".partial");
    let f = &mut c.pool.untagged.as_mut().unwrap().claude.failover[0];
    f.partial.mode = PartialMode::Observe;
    f.partial.resume_after_full = false;
    c.validate().unwrap();
}

#[test]
fn scheduling_migration_expands_only_configured_and_derived_paths() {
    use serde_json::json;
    assert_eq!(expanded_scheduling_fields(json!({})).unwrap(), json!({}));
    let input = json!({
        "mode": "auto", "active_minutes": 3, "shortage_policy": "strict",
        "pool_size": 2, "max_concurrency": 1, "fallback_model": "gpt-5.6-sol"
    });
    let expanded = expanded_scheduling_fields(input.clone()).unwrap();
    assert_eq!(expanded["mode"], "enforce");
    assert_eq!(expanded["rotation"]["batch_interval_minutes"], 1);
    assert_eq!(expanded["rotation"]["near_handoff_minutes"], 1);
    assert_eq!(expanded["rotation"]["allow_shift_extension"], false);
    assert_eq!(expanded["claude"]["fixed_size"], 2);
    assert_eq!(expanded["claude"]["adaptive"]["initial_limit"], 1);
    assert_eq!(expanded["transfer_target"][0]["model"], "gpt-5.6-sol");
    assert!(expanded["rotation"].get("rest_minutes").is_none());
    assert!(expanded["claude"].get("failover").is_none());
    assert_eq!(
        expanded_scheduling_fields(expanded.clone()).unwrap(),
        expanded
    );
    let original: Config = serde_json::from_value(json!({"pool":{"scheduling":input}})).unwrap();
    let migrated: Config = serde_json::from_value(json!({"pool":{"untagged":expanded}})).unwrap();
    assert_eq!(original.pool.untagged, migrated.pool.untagged);
    assert!(expanded_scheduling_fields(
        json!({"active_minutes": 15, "rotation":{"active_minutes": 30}})
    )
    .is_err());
    assert!(expanded_scheduling_fields(json!([])).is_err());
}

#[test]
fn explicit_legacy_rotation_and_independent_opt_outs_survive_toml_and_json() {
    for table in [
        "pool.scheduling",
        "pool.untagged",
        "pool.scheduling.rotation",
        "pool.untagged.rotation",
    ] {
        for (settings, prefer, extend) in [
            ("shortage_policy='strict'", false, false),
            (
                "shortage_policy='adaptive'\nprefer_continuity=false",
                false,
                true,
            ),
            ("allow_shift_extension=false", true, false),
            (
                "prefer_continuity=false\nallow_shift_extension=false",
                false,
                false,
            ),
        ] {
            let raw = format!("[{table}]\nactive_minutes=180\nrest_minutes=150\nbatch_interval_minutes=30\nmax_shift_extension_minutes=30\n{settings}");
            let c: Config = toml::from_str(&raw).unwrap();
            c.validate().unwrap();
            let p = c.pool.untagged.as_ref().unwrap();
            let r = &p.rotation;
            assert_eq!(
                (r.active_minutes, r.rest_minutes, r.batch_interval_minutes),
                (180, 150, 30)
            );
            assert_eq!(r.prefer_continuity, prefer);
            assert_eq!(r.allow_shift_extension, extend);
            assert_eq!(r.max_shift_extension_minutes, 30);
            assert_eq!(r.extension_minutes(), if extend { 30 } else { 0 });
            if settings.contains("strict") {
                assert_eq!(r.shortage_policy, ShortagePolicy::Strict);
            }
            assert!(!p.executing() && p.claude.failover.is_empty());
            let toml: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
            let json: Config = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
            assert_eq!(toml.pool.untagged, c.pool.untagged);
            assert_eq!(json.pool.untagged, c.pool.untagged);
        }
    }
}

#[test]
fn omitted_shift_settings_fit_short_and_legacy_windows_without_rewriting_explicit_limits() {
    for table in ["pool.scheduling", "pool.untagged.rotation"] {
        for work in [1, 3, 5, 7, 60, 180] {
            let c: Config = toml::from_str(&format!("[{table}]\nactive_minutes={work}")).unwrap();
            c.validate().unwrap();
            let r = c.pool.untagged.unwrap().rotation;
            assert_eq!(r.active_minutes, work);
            assert!(work.is_multiple_of(r.batch_interval_minutes));
            assert!(r.prepare_minutes < work && r.near_handoff_minutes < work);
            assert_eq!(r.extension_minutes(), work.min(15));
        }
    }
    for (settings, expected) in [
        ("batch_interval_minutes=45", 180),
        ("batch_interval_minutes=30", 60),
        ("batch_interval_minutes=45\nhandoff='batch'", 60),
        ("prepare_minutes=60", 180),
        ("near_handoff_minutes=179", 180),
    ] {
        let c: Config = toml::from_str(&format!("[pool.untagged.rotation]\n{settings}")).unwrap();
        c.validate().unwrap();
        assert_eq!(c.pool.untagged.unwrap().rotation.active_minutes, expected);
    }
    for settings in [
        "active_minutes=60\nbatch_interval_minutes=45",
        "batch_interval_minutes=0",
        "batch_interval_minutes=17",
        "active_minutes=5\nprepare_minutes=5",
        "near_handoff_minutes=180",
    ] {
        let c: Config = toml::from_str(&format!("[pool.untagged.rotation]\n{settings}")).unwrap();
        invalid(&c, ".rotation.");
    }
}

#[test]
fn explicit_continuity_options_round_trip_and_strict_disables_extension() {
    for table in [
        "pool.scheduling",
        "pool.scheduling.rotation",
        "pool.untagged.rotation",
    ] {
        let raw = format!("[{table}]\nshortage_policy='adaptive'\nprefer_continuity=true\nmin_emergency_rest_minutes=3\nallow_shift_extension=true\nmax_shift_extension_minutes=23");
        let cfg: Config = toml::from_str(&raw).unwrap();
        cfg.validate().unwrap();
        let mut r = cfg.pool.untagged.unwrap().rotation;
        assert!(r.prefer_continuity);
        assert_eq!(r.min_emergency_rest_minutes, 3);
        assert_eq!(r.extension_minutes(), 23);
        assert_eq!(
            r,
            toml::from_str::<RotationConfig>(&toml::to_string(&r).unwrap()).unwrap()
        );
        r.active_minutes = 2;
        assert_eq!(r.extension_minutes(), 2);
        r.shortage_policy = ShortagePolicy::Strict;
        assert_eq!(r.extension_minutes(), 0);
    }
    for bad in [
        "max_shift_extension_minutes=0",
        "max_shift_extension_minutes=31",
        "min_emergency_rest_minutes=0",
        "prefer_continuity=true\n[pool.scheduling.rotation]\nprefer_continuity=true",
        "allow_shift_extension=true\n[pool.scheduling.rotation]\nallow_shift_extension=false",
    ] {
        if let Ok(c) = toml::from_str::<Config>(&format!("[pool.scheduling]\n{bad}")) {
            assert!(c.validate().is_err(), "{bad}");
        }
    }
}

#[test]
fn shortage_options_preserve_legacy_limits_and_never_authorize_a_transfer_alone() {
    let old = config();
    let old = old.pool.untagged.as_ref().unwrap();
    assert_eq!(old.rotation.shortage_policy, ShortagePolicy::Adaptive);
    assert!(!old.claude.failover[0]
        .partial
        .triggers
        .contains(&PartialTrigger::CapacityShortage));
    let encoded = toml::to_string(old).unwrap();
    assert!(!encoded.contains("emergency_"));
    let cfg: Config = toml::from_str(
        r#"[pool.scheduling]
mode = "auto"
shortage_policy = "adaptive"
emergency_active_ratio = 0.75
emergency_rest_minutes = 12"#,
    )
    .unwrap();
    cfg.validate().unwrap();
    let p = cfg.pool.untagged.unwrap();
    assert_eq!(p.rotation.shortage_policy, ShortagePolicy::Adaptive);
    assert_eq!(p.rotation.emergency_active_ratio, 0.75);
    assert_eq!(p.rotation.emergency_rest_minutes, 12);
    assert!(p.claude.failover.is_empty());
    let custom = POLICY
        .replace(
            "\"member_loss\", \"sustained_load\"",
            "\"capacity_shortage\"",
        )
        .replace("resume_after_full = true", "resume_after_full = false");
    toml::from_str::<Config>(&custom)
        .unwrap()
        .validate()
        .unwrap();
    for bad in [
        "emergency_active_ratio = nan",
        "emergency_active_ratio = 0.0",
        "emergency_active_ratio = 1.1",
        "emergency_rest_minutes = 0",
        "shortage_policy='other'",
        "shortage_policy='adaptive'\n[pool.scheduling.rotation]\nshortage_policy='strict'",
    ] {
        if let Ok(cfg) = toml::from_str::<Config>(&format!("[pool.scheduling]\n{bad}")) {
            assert!(cfg.validate().is_err(), "{bad}");
        }
    }
}

#[test]
fn mapped_scheduling_preserves_rules_and_requires_an_explicit_target_transition() {
    use crate::config::ModelMappingRule;
    let mut cfg = config();
    cfg.pool.untagged = None;
    let make = |name: &str, kind: &str, from: &str, to: &str| ModelMappingRule {
        name: name.into(),
        kind: kind.into(),
        source_models: vec![from.into()],
        target_models: vec![to.into()],
        ..Default::default()
    };
    cfg.model_mapping = vec![
        make("legacy", "replace", "claude*", "gpt-5.6-terra"),
        make("ordinary", "replace", "claude-opus*", "claude-sonnet-5.5"),
        make("custom", "fallback", "claude-sonnet*", "gpt-5.6-sol"),
        make("custom2", "fallback", "claude-haiku*", "gpt-5.6-sol"),
        make("pass", "direct", "claude-fast", "gpt-5.6-terra"),
    ];
    cfg.validate().unwrap();
    let old = cfg.clone();
    assert!(cfg
        .routing_notices()
        .iter()
        .any(|n| n.code == RoutingNoticeKind::Shadowed && n.index == 1 && n.earlier == Some(0)));
    let policy = cfg.pool.untagged.get_or_insert_default();
    policy.mode = UntaggedMode::Enforce;
    let routing = cfg.clone().into_kiro_routing();
    let runtime = routing.pool.untagged.unwrap();
    assert_eq!(runtime.transfer_target.len(), 2);
    assert_eq!(runtime.claude.failover.len(), 3);
    assert_eq!(runtime.claude.failover[0].name, "custom");
    assert!(runtime.claude.failover.last().unwrap().selector.is_none());
    assert_eq!(cfg.model_mapping, old.model_mapping);
    cfg.pool.capacity_failover.target_model = "gpt-5.6-sol".into();
    assert!(cfg
        .validate_capacity_transition(&old)
        .unwrap_err()
        .contains("legacy"));
    cfg.model_mapping[0].name = "renamed".into();
    assert!(
        cfg.validate_capacity_transition(&old).is_err(),
        "a rename cannot change a wildcard from automatic to static"
    );
    cfg.model_mapping[0].kind = "direct".into();
    cfg.validate_capacity_transition(&old).unwrap();
    for mode in [UntaggedMode::Observe, UntaggedMode::Hold] {
        cfg.pool.untagged.as_mut().unwrap().mode = mode;
        assert!(cfg
            .clone()
            .into_kiro_routing()
            .pool
            .untagged
            .unwrap()
            .claude
            .failover
            .is_empty());
    }
}

#[test]
fn mapped_scheduling_rejects_ambiguous_targets_and_typos() {
    let raw = r#"[[model_mapping]]
name = "sol"
type = "fallback"
source_models = ["claude-sonnet*"]
target_models = ["gpt-5.6-sol"]
"#;
    let valid = |raw: &str| toml::from_str::<Config>(raw).is_ok_and(|c| c.validate().is_ok());
    assert!(valid(raw));
    for bad in [
        "claude-haiku-5",
        "other/gpt-5.6-sol",
        "gpt-*",
        "auto",
        "gpt-5.6-sol/other",
    ] {
        assert!(!valid(&raw.replace("gpt-5.6-sol", bad)), "{bad}");
    }
    for extra in [
        "weights=[1]",
        "service_id=['svc']",
        "max_remaining_credit_percent=10",
        "target_account_group='non_claude'",
        "providers=['copilot']",
        "[model_mapping.schedule]\nstar='01:00'",
    ] {
        assert!(!valid(&format!("{raw}{extra}")), "{extra}");
    }
    assert!(!valid(&raw.replace("claude-sonnet*", "claude-*-x")));
    assert!(!valid(&format!("{raw}{raw}")));
}
