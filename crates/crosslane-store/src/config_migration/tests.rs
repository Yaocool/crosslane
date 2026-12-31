use super::*;
use crate::bootstrap::render_default_config;
use crosslane_core::config::{CAPACITY_FAILOVER_TEMPLATE, DEFAULT_CONFIG_TOML};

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
        for line in maps.lines() {
            assert!(result.text.contains(line));
        }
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
            assert_eq!(p["catalog"]["max_requests_per_second"].as_integer(), Some(80));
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
    let next: Value = result.text.parse().unwrap();
    let policy = &next["pool"]["untagged"];
    let rules = &policy["claude"]["failover"];
    for i in 0..2 {
        assert_eq!(rules[i]["absence_recheck_seconds"].as_integer(), Some(1));
        assert_eq!(rules[i]["max_round_seconds"].as_integer(), Some(60));
        assert_eq!(
            rules[i]["partial"]["request_classes"],
            Value::try_from(["stateless_text"]).unwrap()
        );
        assert_eq!(
            policy["transfer_target"][i]["starts_per_second"].as_integer(),
            Some(5)
        );
        assert_eq!(
            policy["transfer_target"][i]["max_inflight"].as_integer(),
            Some([20, 10][i])
        );
        assert_eq!(rules[i]["service_ids"], Value::try_from(["svc"]).unwrap());
        assert_eq!(rules[i]["api_key_ids"], Value::try_from(["ak"]).unwrap());
    }
    assert!(rules[0].get("quality").is_none());
    assert_eq!(rules[1]["quality"]["accepted"].as_bool(), Some(true));
    assert_eq!(
        next["proxy_service"][0]["api_key_ids"],
        Value::try_from(["ak"]).unwrap()
    );
    assert!(next["model_mapping"][0].get("api_key_ids").is_none());
    assert!(next["model_mapping"][0].get("schedule").is_none());
}

#[test]
fn fill_mixed_rules_and_their_budgets_without_extending_permissions() {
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
    let next: Value = result.text.parse().unwrap();
    let after = &next["pool"]["scheduling"];
    let first = &after["claude"]["failover"][0];
    assert_eq!(first["when"].as_str(), Some("claude_group_empty"));
    assert_eq!(first["partial"]["max_share"].as_float(), Some(0.25));
    assert_eq!(first["absence_recheck_seconds"].as_integer(), Some(1));
    assert_eq!(
        after["transfer_target"][1]["max_inflight"].as_integer(),
        Some(10)
    );
    assert_eq!(
        after["transfer_target"][1]["starts_per_second"].as_integer(),
        Some(5)
    );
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

#[test]
fn missing_sections_match_the_runtime_and_fresh_installation() {
    let result = migrate("");
    let mut defaults = Table::try_from(Config::default()).unwrap();
    // Empty sets of resources must remain absent so [[...]] can be appended.
    defaults.retain(|_, v| !v.is_array());
    defaults["admin"].as_table_mut().unwrap().remove("socket");
    let mut fresh = DEFAULT_CONFIG_TOML.parse::<Table>().unwrap();
    fresh["admin"].as_table_mut().unwrap().remove("socket");
    assert_eq!(fresh, defaults);
    assert_eq!(result.text.parse::<Table>().unwrap(), defaults);
    assert!(result.added.iter().any(|p| p == "models.disabled"));
    assert!(result.added.iter().any(|p| p == "model_thinking_mode"));
}

#[test]
fn existing_resources_receive_only_their_own_defaults() {
    let raw = r#"
api_key = [
    { id = 'ak', name = 'private-name', key = 'private-value', allowed_models = ['kiro/*'] }, # first
    { name = 'other', key = 'private-other', enabled = false },
]
[[provider]]
id = "kiro"
[provider.settings]
private_option = "private-string"
[provider.pool]
max_concurrent_per_account = 3 # per-provider override

[[proxy_service]]
id = "svc"
name = "local"
host = "127.0.0.1"
port = 6201
api_key_ids = ["ak"]

[[model_mapping]]
name = "mapping"
type = "replace"
source_models = ["fast"]
target_models = ["gpt-5.6-terra"]
schedule = {}

[[admin.rest.tokens]]
id = "adm_0123456789abcdef"
name = "private-token"
token_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
role = "read_only"

[[webhook]]
name = "private-hook"
kind = "custom"
url = "https://example.org/private"
"#;
    let result = migrate(raw);
    let doc = result.text.parse::<Value>().unwrap();
    assert!(result.text.contains("# first"));
    assert!(result
        .text
        .contains("max_concurrent_per_account = 3 # per-provider override"));
    assert!(!result.added.iter().any(|p| p.contains("private")));
    assert_eq!(doc["api_key"].as_array().unwrap().len(), 2);
    assert_eq!(doc["api_key"][0]["format"].as_str(), Some("sk"));
    assert_eq!(doc["api_key"][0]["enabled"].as_bool(), Some(true));
    assert_eq!(doc["api_key"][1]["enabled"].as_bool(), Some(false));
    assert_eq!(
        doc["api_key"][1]["allowed_models"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        doc["api_key"][1]["skip_user_agent_check"].as_bool(),
        Some(false)
    );
    assert!(doc["api_key"][0].get("credits_limit").is_none());
    assert!(doc["api_key"][1].get("id").is_none());
    let provider = &doc["provider"][0];
    assert_eq!(provider["kind"].as_str(), Some("kiro"));
    assert_eq!(provider["settings"].as_table().unwrap().len(), 1);
    assert_eq!(
        provider["pool"]["balance"]["weight_active"].as_float(),
        Some(0.8)
    );
    assert_eq!(
        provider["routing"]["failover_timeout_ms"].as_integer(),
        Some(300000)
    );
    assert_eq!(
        provider["models"]["max_stale_ms"].as_integer(),
        Some(1800000)
    );
    assert_eq!(doc["proxy_service"][0]["enabled"].as_bool(), Some(true));
    assert_eq!(
        doc["model_mapping"][0]["schedule"]["mode"].as_str(),
        Some("always")
    );
    assert_eq!(doc["model_mapping"][0]["priority"].as_integer(), Some(0));
    assert_eq!(doc["webhook"][0]["enabled"].as_bool(), Some(true));
    assert_eq!(doc["webhook"][0]["events"].as_array().unwrap().len(), 0);
    let token = &doc["admin"]["rest"]["tokens"][0];
    assert_eq!(token["role"].as_str(), Some("read_only"));
    assert_eq!(token["enabled"].as_bool(), Some(true));
    assert!(token.get("created_at").is_none());
}

#[test]
fn positional_subtrees_do_not_block_other_defaults() {
    let raw = "server = ['127.0.0.1', 6001]\n[pool.scheduling]\ncatalog = [2,20,30,12,900]\nshared = [1,1,0,0]\n";
    let result = migrate(raw);
    for line in raw.lines() {
        assert!(result.text.contains(line));
    }
    assert!(result
        .added
        .iter()
        .any(|p| p == "pool.scheduling.rotation.rest_minutes"));
    assert!(!result.added.iter().any(|p| p.starts_with("server.")));
}

#[test]
fn partial_commented_examples_are_completed_without_enabling_or_duplicating_them() {
    for name in ["untagged", "scheduling"] {
        let raw = format!("# [pool.{name}]\n# mode = 'observe' # keep this\n\n# [pool.{name}.catalog]\n# refresh_seconds = 90 # leave alone");
        let result = migrate(&raw);
        assert!(result.scheduling_reference_added);
        assert!(result.config.pool.untagged.is_none());
        assert_eq!(result.text.matches(&format!("# [pool.{name}]")).count(), 1);
        assert_eq!(
            result
                .text
                .matches(&format!("# [pool.{name}.catalog]"))
                .count(),
            1
        );
        assert!(result.text.contains("# mode = 'observe' # keep this"));
        assert!(result.text.contains("# refresh_seconds = 90 # leave alone"));
        assert!(result
            .text
            .contains("# confirmation_interval_seconds = 2\n"));
        assert!(result.text.contains("# max_requests_per_second = 80\n"));
        let example = result
            .text
            .lines()
            .map(|line| line.strip_prefix("# ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let config = checked(&example).unwrap();
        assert_eq!(config.pool.untagged.unwrap().catalog.refresh_seconds, 90);
    }
}

#[test]
fn new_reference_is_usable_for_one_slot_pools() {
    let result = migrate("[pool]\nmax_concurrent_per_account = 1\n");
    let example = result.text.split_once("# [pool.scheduling]").unwrap().1;
    let raw = format!(
        "[pool]\nmax_concurrent_per_account = 1\n[pool.scheduling]{}",
        example.replace("# ", "")
    );
    let config = checked(&raw).unwrap();
    assert_eq!(config.pool.untagged.unwrap().claude.target_concurrency, 1);
}

#[test]
fn refresh_only_the_stock_catalog_comment_and_leave_live_legacy_values_alone() {
    let old = DEFAULT_CONFIG_TOML
        .replace(
            "# confirmation_interval_seconds = 2\n",
            "# confirmation_interval_seconds = 20\n",
        )
        .replace("# refresh_seconds = 5\n", "# refresh_seconds = 30\n")
        .replace(
            "# max_requests_per_second = 80 ",
            "# max_requests_per_second = 12 ",
        );
    for newline in ["\n", "\r\n"] {
        let result = migrate(&old.replace('\n', newline));
        assert!(result.scheduling_reference_added);
        assert!(result.added.is_empty());
        assert_eq!(result.text, DEFAULT_CONFIG_TOML.replace('\n', newline));
    }
    let catalog = old
        .split_once("# [pool.untagged.catalog]")
        .unwrap()
        .1
        .split_once("\n\n")
        .unwrap()
        .0;
    let short = format!("# [pool.untagged]\n# mode = 'observe'\n# active_minutes = 90\n# target_concurrency = 1\n# [pool.untagged.catalog]{catalog}\n");
    let result = migrate(&short);
    let example = result
        .text
        .lines()
        .map(|line| line.strip_prefix("# ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    let policy = checked(&example).unwrap().pool.untagged.unwrap();
    assert_eq!(policy.rotation.active_minutes, 90);
    assert_eq!(policy.rotation.batch_interval_minutes, 15);
    assert_eq!(policy.claude.adaptive.min_limit, 1);
    assert_eq!(policy.catalog.refresh_seconds, 5);

    let custom = old.replace("# refresh_seconds = 30", "# refresh_seconds = 31 # custom");
    assert_eq!(migrate(&custom).text, custom);
    let active = "[pool.untagged.catalog]\nconfirmation_interval_seconds = 20\nrefresh_seconds = 30\nmax_requests_per_second = 12\n[pool.capacity_failover]\nabsence_recheck_seconds = 5\n";
    let result = migrate(active);
    let catalog = result.config.pool.untagged.unwrap().catalog;
    assert_eq!(catalog.confirmation_interval_seconds, 20);
    assert_eq!(catalog.refresh_seconds, 30);
    assert_eq!(catalog.max_requests_per_second, 12);
    assert_eq!(
        result.config.pool.capacity_failover.absence_recheck_seconds,
        5
    );
}

#[test]
fn positional_pool_with_a_policy_remains_intact() {
    let raw = "pool = [{mode = 'observe'}]\n";
    let result = migrate(raw);
    assert!(result.text.contains(raw));
    assert!(!result.scheduling_reference_added);
    assert!(result.added.iter().any(|p| p == "models.disabled"));
}

#[test]
fn stock_disabled_hint_does_not_suggest_declaring_the_new_key_twice() {
    let old = "# 默认不禁用模型；取消下一行注释可启用示例规则。\n# disabled = [\"claude-sonnet-4.6\", \"gpt-4.1\"]";
    let raw = format!("[models]\n{old}\ndynamic_discovery = true\n");
    for newline in ["\n", "\r\n"] {
        let result = migrate(&raw.replace('\n', newline));
        assert!(result.text.contains("disabled = []"));
        assert!(!result.text.contains("取消下一行注释"));
        assert!(result.text.contains("claude-sonnet-4.6"));
    }
    let custom = raw.replace("gpt-4.1", "custom");
    assert!(migrate(&custom).text.contains(&custom));
}

#[test]
fn scheduling_example_can_be_enabled_after_an_inline_pool() {
    let raw = "# local pool\npool = { max_queue_size = 4_000 } # keep this\n";
    let result = migrate(raw);
    assert!(result.text.contains("# local pool"));
    assert!(result.text.contains("# keep this"));
    assert!(result.text.contains("4_000"));
    let (before, example) = result.text.split_once("# [pool.scheduling]").unwrap();
    let enabled = format!("{before}[pool.scheduling]{}", example.replace("# ", ""));
    assert!(checked(&enabled).unwrap().pool.untagged.is_some());
}

#[test]
fn commented_nested_settings_keep_the_same_effective_policy() {
    for settings in [
        "[pool.scheduling.rotation]\nactive_minutes = 17",
        "[pool.scheduling.rotation]\nbatch_interval_minutes = 45",
        "[pool.scheduling.rotation]\nshortage_policy = 'strict'",
        "[pool.scheduling.rotation]\n\"active_minutes\" = 90",
        "[pool.scheduling]\ncatalog = {refresh_seconds = 31}",
        "[pool.scheduling]\ncatalog.refresh_seconds = 35",
        "[pool.scheduling]\nclaude = {adaptive = {manual_limit = 3}}",
        "[pool.scheduling.claude]\nadaptive = {manual_limit = 3}",
    ] {
        let raw = settings
            .lines()
            .map(|line| format!("# {line}\n"))
            .collect::<String>();
        let original = checked(settings).unwrap();
        let result = migrate(&raw);
        assert!(result.config.pool.untagged.is_none());
        let example = result
            .text
            .lines()
            .map(|line| line.strip_prefix("# ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let active = checked(&example).unwrap_or_else(|error| panic!("{settings}: {error}"));
        assert_eq!(active.pool.untagged, original.pool.untagged, "{settings}");
    }
}
