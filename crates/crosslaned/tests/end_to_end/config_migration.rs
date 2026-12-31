use super::*;
use crosslane_core::config::CAPACITY_FAILOVER_TEMPLATE;
use crosslane_ipc::protocol::{method, ConfigMigrateResult};
use crosslane_store::atomic::{lock_file_exclusive, write_bytes_atomically};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;

const SECRET: &str = "private-test-key-for-migration";

async fn install(daemon: &Daemon, raw: &str) -> Value {
    let file = daemon.home().join("config.toml");
    {
        let _lock = lock_file_exclusive(&file).await.unwrap();
        write_bytes_atomically(&file, raw.as_bytes(), Some(0o600))
            .await
            .unwrap();
    }
    expect_ok(daemon.call(method::CONFIG_RELOAD, json!({})).await)
}

async fn migrate(daemon: &Daemon, dry_run: bool) -> ConfigMigrateResult {
    let result = expect_ok(
        tokio::time::timeout(
            Duration::from_secs(15),
            daemon.call(method::CONFIG_MIGRATE, json!({"dry_run": dry_run})),
        )
        .await
        .expect("migration deadlocked"),
    );
    assert!(!result.to_string().contains(SECRET));
    let result: ConfigMigrateResult = serde_json::from_value(result).unwrap();
    assert_eq!(
        Path::new(&result.config_file),
        daemon.home().join("config.toml")
    );
    assert_eq!(result.dry_run, dry_run);
    result
}

fn backups(daemon: &Daemon) -> usize {
    fs::read_dir(daemon.home())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with("config.toml.bak"))
        .count()
}

#[tokio::test]
async fn migration_previews_without_writing_and_concurrent_commits_back_up_once() {
    let daemon = Daemon::start().await;
    // A fresh daemon has already installed the real capacity defaults.
    let fresh = migrate(&daemon, true).await;
    assert!(!fresh.changed && !fresh.scheduling_reference_added && !fresh.capacity_reference_added);
    let raw = format!(
        "# operator notes\n[pool]\nmax_concurrent_per_account = 9 # local limit\n\
         [[api_key]]\nname = 'test'\nkey = '{SECRET}'\n"
    );
    assert_eq!(install(&daemon, &raw).await["applied"], true);
    let file = daemon.home().join("config.toml");
    for params in [json!({}), json!({"dry_run": false, "typo": true})] {
        assert!(matches!(
            daemon.call(method::CONFIG_MIGRATE, params).await,
            Response::Err { .. }
        ));
    }
    // A read-only preview must not contend with a CLI writer holding the lock.
    let preview = {
        let _writer = lock_file_exclusive(&file).await.unwrap();
        migrate(&daemon, true).await
    };
    assert!(preview.changed && preview.scheduling_reference_added);
    assert!(preview.capacity_reference_added);
    assert!(preview
        .added
        .iter()
        .any(|key| key == "server.max_connections"));
    for field in [
        "models.disabled",
        "model_thinking_mode",
        "api_key.0.skip_user_agent_check",
    ] {
        assert!(preview.added.iter().any(|path| path == field), "{field}");
    }
    assert!(preview.backup_file.is_none() && preview.needs_restart.is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), raw);
    assert_eq!(backups(&daemon), 0);

    let (first, second) = tokio::join!(migrate(&daemon, false), migrate(&daemon, false));
    let (write, noop) = if first.changed {
        (first, second)
    } else {
        (second, first)
    };
    assert!(write.changed && write.scheduling_reference_added);
    assert!(write.capacity_reference_added);
    assert_eq!(write.added, preview.added);
    assert!(!noop.changed && !noop.scheduling_reference_added);
    assert!(!noop.capacity_reference_added);
    assert!(noop.backup_file.is_none() && noop.added.is_empty());
    let backup = PathBuf::from(write.backup_file.unwrap());
    assert_eq!(fs::read_to_string(&backup).unwrap(), raw);
    assert_eq!(backups(&daemon), 1);
    for path in [&file, &backup] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let text = fs::read_to_string(file).unwrap();
    assert!(text.contains("# operator notes") && text.contains("# local limit"));
    assert_eq!(text.matches("# [pool.scheduling]").count(), 1);
    assert_eq!(text.matches("[pool.capacity_failover]").count(), 1);
    let config: Config = toml::from_str(&text).unwrap();
    assert!(config.pool.untagged.is_none());
    assert_eq!(config.pool.max_concurrent_per_account, 9);
    assert_eq!(config.api_key[0].key, SECRET);
    daemon.stop().await;
}

#[tokio::test]
async fn migration_can_add_only_the_capacity_template_to_an_older_reference() {
    let daemon = Daemon::start().await;
    let path = daemon.home().join("config.toml");
    let raw = fs::read_to_string(&path).unwrap().replace(
        CAPACITY_FAILOVER_TEMPLATE,
        "# [pool.untagged.claude.failover.partial]\n# triggers = ['member_loss']\n",
    );
    assert_eq!(install(&daemon, &raw).await["applied"], true);
    let preview = migrate(&daemon, true).await;
    assert!(preview.changed && preview.capacity_reference_added);
    assert!(
        !preview.scheduling_reference_added
            && preview
                .added
                .iter()
                .all(|s| s.starts_with("pool.capacity_failover."))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), raw);
    assert_eq!(backups(&daemon), 0);
    let write = migrate(&daemon, false).await;
    assert!(write.capacity_reference_added && write.needs_restart.is_empty());
    assert_eq!(fs::read_to_string(write.backup_file.unwrap()).unwrap(), raw);
    let updated = fs::read_to_string(&path).unwrap();
    assert!(updated.contains("[pool.capacity_failover]"));
    assert!(updated.contains("# triggers = ['member_loss']"));
    let config: Config = toml::from_str(&updated).unwrap();
    assert!(config.pool.untagged.is_none() && config.model_mapping.is_empty());
    assert!(!migrate(&daemon, false).await.changed);
    assert_eq!(backups(&daemon), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn migration_preserves_scheduling_shorthand_and_pending_restart_settings() {
    let daemon = Daemon::start().await;
    let socket = toml::Value::String(daemon.home().join("next.sock").display().to_string());
    let raw = format!(
        r#"
[admin]
socket = {socket}
[server]
max_concurrent_requests = 77
[server.tls]
enabled = true
cert_path = "next.crt"
key_path = "next.key"
[pool.scheduling]
mode = "observe"
active_minutes = 90 # custom shift
rest_minutes = 45
target_concurrency = 2
max_concurrency = 3
"#
    );
    assert_eq!(install(&daemon, &raw).await["applied"], true);
    let result = migrate(&daemon, false).await;
    assert!(result.changed && !result.scheduling_reference_added);
    assert!(result.capacity_reference_added);
    assert!(result.needs_restart.iter().any(|key| key == "admin.socket"));
    assert!(result
        .needs_restart
        .iter()
        .any(|key| key == "server.tls.enabled"));
    let text = fs::read_to_string(result.config_file).unwrap();
    assert!(text.contains("active_minutes = 90 # custom shift"));
    let doc: toml::Value = toml::from_str(&text).unwrap();
    let policy = &doc["pool"]["scheduling"];
    let catalog = &policy["catalog"];
    assert_eq!(catalog["max_requests_per_second"].as_integer(), Some(80));
    assert_eq!(
        catalog["confirmation_interval_seconds"].as_integer(),
        Some(2)
    );
    assert_eq!(catalog["refresh_seconds"].as_integer(), Some(5));
    assert_eq!(
        doc["pool"]["capacity_failover"]["absence_recheck_seconds"].as_integer(),
        Some(1)
    );
    assert!(policy["rotation"].get("active_minutes").is_none());
    let saved: Config = toml::from_str(&text).unwrap();
    let original: Config = toml::from_str(&raw).unwrap();
    assert_eq!(saved.pool.untagged, original.pool.untagged);
    assert_eq!(saved.admin.socket, original.admin.socket);
    assert!(saved.server.tls.enabled);
    assert_eq!(saved.server.tls.key_path, original.server.tls.key_path);
    let show = expect_ok(daemon.call(method::CONFIG_SHOW, Value::Null).await);
    let active = &show["effective_json"];
    assert_eq!(active["admin"]["socket"], daemon.socket.to_str().unwrap());
    assert_eq!(active["server"]["tls"]["enabled"], false);
    assert_eq!(active["server"]["max_concurrent_requests"], 77);
    assert!(!migrate(&daemon, true).await.changed);
    daemon.stop().await;
}

#[tokio::test]
async fn migration_rejects_unapplied_hot_changes_without_overwriting_or_backing_up() {
    let daemon = Daemon::start().await;
    // Both manual reload and the file watcher must fail to apply this valid file.
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = occupied.local_addr().unwrap().port();
    let raw = format!("[status_http]\nenabled = true\nport = {port}\n");
    toml::from_str::<Config>(&raw).unwrap().validate().unwrap();
    assert_eq!(install(&daemon, &raw).await["applied"], false);
    assert!(matches!(
        daemon
            .call(method::CONFIG_MIGRATE, json!({"dry_run": false}))
            .await,
        Response::Err { .. }
    ));
    assert_eq!(backups(&daemon), 0);
    let show = expect_ok(daemon.call(method::CONFIG_SHOW, Value::Null).await);
    assert_eq!(show["raw"], raw);
    assert_eq!(show["effective_json"]["status_http"]["enabled"], false);

    // TOML parser errors can echo the offending line, including credentials.
    let malformed = format!("[[api_key]]\nname = 'test'\nkey = '{SECRET}' !\n");
    assert_eq!(install(&daemon, &malformed).await["applied"], false);
    let Response::Err { error, .. } = daemon
        .call(method::CONFIG_MIGRATE, json!({"dry_run": true}))
        .await
    else {
        panic!("invalid TOML must fail migration");
    };
    assert!(!error.message.contains(SECRET));
    assert_eq!(backups(&daemon), 0);
    daemon.stop().await;
}
