use super::*;
use crate::bootstrap::render_default_config;

fn migrate(raw: &str) -> Migration {
    let first = plan(raw).unwrap();
    let second = plan(&first.text).unwrap();
    assert_eq!(first.text, second.text);
    assert!(!second.scheduling_reference_added);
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
    let raw = include_str!("../../../crosslane/tests/fixtures/scheduling.toml");
    let result = migrate(raw);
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
