use super::*;
use crate::bootstrap::render_default_config;
use crosslane_core::config::CAPACITY_FAILOVER_TEMPLATE;

const SCHEDULING: &str = include_str!("../../../crosslane/tests/fixtures/scheduling.toml");

fn migrate(raw: &str) -> Migration {
    let first = plan(raw).unwrap();
    let second = plan(&first.text).unwrap();
    assert_eq!(first.text, second.text);
    assert!(!second.scheduling_reference_added);
    assert!(!second.capacity_reference_added);
    assert!(second.added.is_empty());
    assert!(equivalent(&checked(raw).unwrap(), &first.config).unwrap());
    first
}

#[test]
fn default_template_needs_no_migration() {
    let fresh = render_default_config(&Config::default().admin.socket);
    let result = migrate(&fresh);
    assert_eq!(result.text, fresh);
    assert!(!result.scheduling_reference_added);
    assert!(!result.capacity_reference_added);
    assert!(result.text.contains(CAPACITY_FAILOVER_TEMPLATE));
    assert!(result.config.pool.untagged.is_none());
    assert!(result.config.model_mapping.is_empty());
}

#[test]
fn old_scheduling_example_gets_only_the_missing_capacity_reference() {
    let old = r#"# [pool.untagged.claude.failover.partial]
# mode = "off"
# triggers = ["member_loss", "sustained_load"]
# request_classes = ["stateless_text"]
"#;
    let raw = DEFAULT_CONFIG_TOML.replace(CAPACITY_FAILOVER_TEMPLATE, old);
    let result = migrate(&raw);
    assert!(result
        .added
        .iter()
        .all(|path| path.starts_with("pool.capacity_failover.")));
    assert!(!result.scheduling_reference_added);
    assert!(result.capacity_reference_added);
    assert!(result.text.contains(old));
    let doc = result.text.parse::<Value>().unwrap();
    assert_eq!(
        result.config.pool.capacity_failover.source_models,
        ["claude*"]
    );
    assert_eq!(
        doc["pool"]["capacity_failover"]["target_model"].as_str(),
        Some("gpt-5.6-terra")
    );
    assert!(result.config.pool.untagged.is_none());
    assert!(result.config.model_mapping.is_empty());
}

#[test]
fn capacity_migration_preserves_legacy_mappings_and_operator_choices() {
    let maps = r#"[[model_mapping]]
name = "legacy"
type = "replace"
source_models = ["claude*"]
target_models = ["gpt-5.6-terra"]
priority = -10

[[model_mapping]]
name = "override"
type = "replace"
source_models = ["claude-opus-5"]
target_models = ["gpt-5.6-sol"]
"#;
    for (policy, enabled) in [
        ("", false),
        ("[pool.scheduling]\nmode='observe'", false),
        ("[pool.untagged]\nmode='hold'", false),
        ("[pool.scheduling]\nmode='auto'\nfailover='off'", false),
        ("[pool.untagged]\nmode='enforce'", true),
    ] {
        let raw = format!("{maps}\n{policy}\n");
        let result = migrate(&raw);
        assert!(result.text.contains(maps));
        assert_eq!(
            result.config.pool.capacity_failover.source_models,
            ["claude*"]
        );
        assert_eq!(result.config.uses_capacity_defaults(), enabled);
        assert_eq!(result.config.model_mapping.len(), 2);
        assert!(!result.text.contains("kiro-capacity-target"));
    }
}

#[test]
fn partial_capacity_settings_keep_explicit_opt_out_classes_and_budget() {
    let raw = "[pool.capacity_failover]\nenabled = false # operator choice\nmax_inflight = 9\nrequest_classes = ['stateless_text']\n";
    let result = migrate(raw);
    assert!(result.capacity_reference_added);
    assert!(result.text.contains("enabled = false # operator choice"));
    assert_eq!(result.config.pool.capacity_failover.max_inflight, 9);
    assert_eq!(
        result.config.pool.capacity_failover.request_classes,
        ["stateless_text"]
    );
    assert!(result
        .added
        .contains(&"pool.capacity_failover.source_models".to_owned()));
    assert!(!result
        .added
        .contains(&"pool.capacity_failover.request_classes".to_owned()));
}

#[test]
fn multiline_text_cannot_hide_a_missing_capacity_template() {
    let raw = format!(
        "[features]\nrequest_redaction_notice_text = '''\n{CAPACITY_FAILOVER_TEMPLATE}'''\n"
    );
    let result = migrate(&raw);
    assert!(result.capacity_reference_added);
    assert!(result
        .text
        .contains(&format!("'''\n{CAPACITY_FAILOVER_TEMPLATE}'''")));
}

#[test]
fn old_config_preserves_unknown_values_comments_and_resources() {
    let raw = r#"# a note
[pool]
max_queue_size = 4_000 # formatting
[unknown]
newer_key = { arbitrary = 'future' } # keep unknown
old_series = [
    +nan, # unchanged
    -nan,
]
[[api_key]]
name = 'dev'
key = 'private-value' # key note
"#;
    let result = migrate(raw);
    assert!(result.config.pool.untagged.is_none());
    assert!(result.config.model_mapping.is_empty());
    assert!(result.scheduling_reference_added);
    assert!(result.capacity_reference_added);
    assert!(result.text.contains("[pool.capacity_failover]"));
    assert!(!result.added.iter().any(|p| p == "admin.socket"));
    assert!(result.text.contains("# [pool.scheduling]\n"));
    for line in raw.lines() {
        assert!(result.text.contains(line), "missing original line {line}");
    }
    assert!(!result
        .added
        .iter()
        .any(|p| p.contains("unknown") || p.contains("private")));
    assert!(result
        .added
        .contains(&"tasks.account_refresh_concurrency".to_owned()));
}

#[test]
fn documentation_or_a_multiline_notice_is_not_a_commented_policy() {
    for raw in [
        "# [pool.scheduling] see docs\n",
        "[features]\nrequest_redaction_notice_text='''\n# [pool.scheduling]\n# mode = 'observe'\n'''\n",
    ] {
        let result = migrate(raw);
        assert!(result.scheduling_reference_added);
        assert!(result.config.pool.untagged.is_none());
    }
}

#[test]
fn old_and_new_spelling_keep_shorthand_and_never_double_apply_it() {
    for name in ["untagged", "scheduling"] {
        for overrides in [
            "mode='auto'\nscope='selected'\ntags=['a','b']\nactive_minutes=90\nrest_minutes=45\ntarget_concurrency=2\nmax_concurrency=3",
            "shortage_policy='strict'\nactive_minutes=180\nrest_minutes=150\npool_size=6",
            "allow_shift_extension=false\nprefer_continuity=false\nmax_shift_extension_minutes=30",
            "max_concurrency=1\npool_size=0",
            "batch_interval_minutes=45",
            "fallback_model='gpt-5.6-sol'\nfailover='adaptive'",
        ] {
            let raw = format!("[pool.{name}]\n{overrides} # keep\n[pool.{name}.catalog]\nrefresh_seconds = 300\n");
            let result = migrate(&raw);
            assert!(result.text.contains(overrides));
            assert!(result.text.contains("# keep"));
            let doc: Value = result.text.parse().unwrap();
            let p = &doc["pool"][name];
            assert_eq!(p["catalog"]["max_requests_per_second"].as_integer(), Some(12));
            assert_eq!(p["catalog"]["refresh_seconds"].as_integer(), Some(300));
            let applied = result.config.pool.untagged.unwrap();
            assert!(applied.claude.failover.is_empty());
            assert!(result.config.model_mapping.is_empty());
            assert!(!result.scheduling_reference_added);
            assert!(result.capacity_reference_added);
            assert!(result.text.contains("[pool.capacity_failover]"));
        }
    }
}

#[test]
fn dotted_inline_implicit_and_windows_files_keep_their_meaning() {
    for raw in [
        "pool.scheduling.active_minutes = 90 # original\n",
        "pool = { max_queue_size = 7, scheduling = { mode = 'observe' } } # original\n",
        "[pool.untagged.claude]\nmax_size = 55 # original\n",
        "[pool]\nscheduling.mode = 'auto' # original\n",
        "[pool.untagged.catalog]\r\nmax_requests_per_second = 6 # original\r\n",
    ] {
        let result = migrate(raw);
        assert!(result.text.contains("# original"));
        if raw.contains("\r\n") {
            assert!(!result.text.replace("\r\n", "").contains('\n'));
        }
    }
}

#[test]
fn existing_failover_and_tag_permissions_are_unchanged() {
    let raw = SCHEDULING;
    let result = migrate(raw);
    assert!(result.capacity_reference_added);
    assert_eq!(
        result
            .config
            .pool
            .untagged
            .as_ref()
            .unwrap()
            .claude
            .failover
            .len(),
        2
    );
    let old: Value = raw.parse().unwrap();
    let next: Value = result.text.parse().unwrap();
    for field in ["api_key", "proxy_service", "model_mapping"] {
        assert_eq!(next.get(field), old.get(field));
    }
    assert_eq!(
        next["pool"]["untagged"]["claude"]["failover"],
        old["pool"]["untagged"]["claude"]["failover"]
    );
    assert_eq!(
        next["pool"]["untagged"]["transfer_target"],
        old["pool"]["untagged"]["transfer_target"]
    );
}

#[test]
fn fill_only_capacity_rules_and_their_budgets_without_extending_permissions() {
    let raw = SCHEDULING
        .replace("pool.untagged", "pool.scheduling")
        .replace(
            r#"triggers = ["member_loss"]"#,
            r#"triggers = ["capacity_shortage"] # keep"#,
        )
        .replace(
            "max_share = 0.75",
            "max_share = 0.75\nmax_inflight = 7 # per rule",
        )
        .replace("max_idle_ms = 10000\n", "")
        .replace(
            r#"target_models = ["gpt-5.6-sol"]"#,
            r#"target_models = ["kiro/gpt-5.6-sol"]"#,
        );
    let result = migrate(&raw);
    assert!(result.capacity_reference_added);
    assert!(result
        .text
        .contains(r#"triggers = ["capacity_shortage"] # keep"#));
    assert!(result.text.contains("max_inflight = 7 # per rule"));
    assert!(result
        .added
        .iter()
        .any(|path| path == "pool.scheduling.claude.failover.1.partial.request_classes"));
    let old: Value = raw.parse().unwrap();
    let next: Value = result.text.parse().unwrap();
    let before = &old["pool"]["scheduling"];
    let after = &next["pool"]["scheduling"];
    assert_eq!(
        after["claude"]["failover"][0],
        before["claude"]["failover"][0]
    );
    assert_eq!(after["transfer_target"][1], before["transfer_target"][1]);
    let rule = &after["claude"]["failover"][1];
    assert_eq!(rule["enabled"].as_bool(), Some(true));
    assert_eq!(rule["partial"]["max_share"].as_float(), Some(0.75));
    assert_eq!(
        rule["partial"]["request_classes"],
        Value::try_from(["stateless_text"]).unwrap()
    );
    assert_eq!(rule["partial"]["hold_seconds"].as_integer(), Some(15));
    assert_eq!(rule["quality"]["max_idle_ms"].as_integer(), Some(0));
    assert_eq!(
        after["transfer_target"][0]["max_inflight"].as_integer(),
        Some(20)
    );
    assert_eq!(
        after["transfer_target"][0]["starts_per_second"].as_integer(),
        Some(5)
    );
}

#[test]
fn inline_capacity_rule_keeps_explicit_classes_and_shorthand() {
    let (_, resources) = SCHEDULING.split_once("[[model_mapping]]").unwrap();
    let raw = format!(
        r#"
[pool.untagged]
failover = "overflow"
transfer_target = [{{model = "gpt-5.6-sol", max_inflight = 8}}]
[pool.untagged.claude]
failover = [
    {{ name = "first", enabled = false, service_ids = ["svc"], api_key_ids = ["ak"], source_models = ["claude-opus-5"], target_mapping = "to-sol", partial = {{ triggers = ["capacity_shortage"], request_classes = ['claude_code'], max_share = 0.35 }} }}, # keep
]
[[model_mapping]]{resources}"#
    );
    let result = migrate(&raw);
    // The independent preset must not grant this manual rule quality approval.
    assert!(result.capacity_reference_added);
    let off = migrate(&raw.replace("failover = \"overflow\"", "failover = \"off\""));
    let restored = off
        .text
        .replace("failover = \"off\"", "failover = \"overflow\"");
    assert!(equivalent(&result.config, &checked(&restored).unwrap()).unwrap());
    assert!(result.text.contains("request_classes = ['claude_code']"));
    assert!(result.text.contains("# keep"));
    let doc: Value = result.text.parse().unwrap();
    let policy = &doc["pool"]["untagged"];
    let rule = &policy["claude"]["failover"][0];
    assert_eq!(rule["enabled"].as_bool(), Some(false));
    assert_eq!(rule["when"].as_str(), Some("never"));
    assert!(rule.get("quality").is_none());
    assert!(rule["partial"].get("mode").is_none());
    assert_eq!(rule["partial"]["max_share"].as_float(), Some(0.35));
    assert_eq!(rule["partial"]["max_inflight"].as_integer(), Some(50));
    assert_eq!(
        policy["transfer_target"][0]["max_inflight"].as_integer(),
        Some(8)
    );
    assert_eq!(
        policy["transfer_target"][0]["fast_window_seconds"].as_integer(),
        Some(10)
    );
}

#[test]
fn capacity_budget_is_never_created_or_duplicated_from_shorthand() {
    let (_, rules) = SCHEDULING
        .split_once("[[pool.untagged.claude.failover]]")
        .unwrap();
    let rules = rules.replace(
        r#"triggers = ["member_loss"]"#,
        r#"triggers = ["capacity_shortage"]"#,
    );
    for fallback in ["", "fallback_model = 'gpt-5.6-sol'"] {
        let raw = format!("[pool.untagged]\n{fallback}\n[[pool.untagged.claude.failover]]{rules}");
        let result = migrate(&raw);
        assert!(result.capacity_reference_added);
        let doc: Value = result.text.parse().unwrap();
        assert!(doc["pool"]["untagged"].get("transfer_target").is_none());
    }
}

#[test]
fn positional_arrays_accepted_by_the_loader_are_preserved_during_migration() {
    let (_, resources) = SCHEDULING.split_once("[[model_mapping]]").unwrap();
    let rule = r#"name = "capacity"
service_ids = ["svc"]
api_key_ids = ["ak"]
source_models = ["claude-opus-5"]
target_mapping = "to-sol""#;
    let positional = r#"partial = ["overflow", ["capacity_shortage"]]"#;
    let named = r#"partial = { mode = "overflow", triggers = ["capacity_shortage"] }"#;
    for (target, partial) in [
        (r#"{model = "gpt-5.6-sol"}"#, positional),
        (r#"["kiro", "gpt-5.6-sol"]"#, named),
    ] {
        let raw = format!(
            "[pool.scheduling]\ntransfer_target = [{target}]\n[[pool.scheduling.claude.failover]]\n{rule}\n{partial}\nquality = {{accepted = false}}\n[[model_mapping]]{resources}"
        );
        let result = migrate(&raw);
        assert!(result.capacity_reference_added);
        if partial == positional {
            assert!(result.text.contains(positional));
        } else {
            assert!(result
                .text
                .contains(&format!("transfer_target = [{target}]")));
        }
    }
}

#[test]
fn migration_errors_never_repeat_input_values() {
    for raw in [
        "token='private-value",
        "[pool.scheduling]\nmode='private-value'",
        "[pool.scheduling]\n[pool.untagged]\nmode='private-value'",
        "[pool.scheduling]\nmode='auto'\n[models]\ndynamic_discovery=false # private-value",
    ] {
        let error = plan(raw).err().expect("invalid config");
        assert!(!format!("{error:#}").contains("private-value"));
    }
}
