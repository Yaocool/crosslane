use super::*;
use crosslane_core::config::{NotifyConfig, WebhookConfig};
use crosslane_pool::rotation::Report;
use serde_json::{json, Value};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

fn health() -> ScheduleHealth {
    ScheduleHealth {
        at_ms: 1_000_000,
        enforcing: true,
        ready: true,
        known_claude: true,
        preparation_ms: 60_000,
        rotation: Report {
            on_duty: 2,
            ordinary: 4,
            available: 2,
            required: 4,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn rotation_alerts_distinguish_auto_claude_and_paused_gpt_capacity() {
    use crosslane_core::config::{UntaggedConfig, UntaggedMode};
    use crosslane_pool::rotation::{Member, Pressure, Rotation};

    let cfg = UntaggedConfig {
        mode: UntaggedMode::Enforce,
        ..Default::default()
    };
    let mut rotation = Rotation::default();
    let mut members: Vec<_> = (0..4)
        .map(|i| Member {
            id: format!("acc{i}"),
            models: vec![
                "claude-sonnet-5".into(),
                "claude-opus-5".into(),
                "auto".into(),
                "gpt-5.6-sol".into(),
            ],
            ..Default::default()
        })
        .collect();
    rotation.reconcile(0, &cfg, 50, &members, Pressure::default());
    for member in &mut members {
        member
            .models
            .retain(|id| id != "claude-opus-5" && id != "auto");
    }
    rotation.reconcile(1, &cfg, 50, &members, Pressure::default());
    let mut snapshot = health();
    snapshot.rotation.incidents = rotation.report().incidents;
    let mut monitor = Monitor::default();
    let risks = monitor.assess(Some(&snapshot));
    let claude = risks.iter().find(|r| r.id == "loss/claude-opus-5").unwrap();
    assert!(claude.immediate && claude.label.contains("Claude"));
    let auto = risks.iter().find(|r| r.id == "loss/auto").unwrap();
    assert!(auto.immediate && auto.label.contains("自动选模入口"));
    assert!(!auto.label.contains("Claude") && !auto.message.contains("型号"));
    assert!(risks.iter().all(|r| !r.id.contains("gpt-")));

    // Old checkpoints may contain a rotation incident for a GPT model
    // that's still advertised but paused during group reconfirmation.
    let mut other = snapshot
        .rotation
        .incidents
        .iter()
        .find(|i| i.model == "claude-opus-5")
        .unwrap()
        .clone();
    other.model = "gpt-5.6-sol".into();
    snapshot.rotation.incidents = vec![other];
    snapshot.models.push("auto".into());
    snapshot.denied.insert("auto".into(), vec!["acc1".into()]);
    snapshot
        .denied
        .insert("gpt-5.6-sol".into(), vec!["acc2".into()]);
    let risks = monitor.assess(Some(&snapshot));
    assert!(risks.iter().all(|r| !r.label.contains("Claude")));
    assert!(risks
        .iter()
        .any(|r| r.id == "access/auto" && r.label.contains("自动选模")));
    assert!(risks
        .iter()
        .any(|r| r.id == "shared/模型/auto" && r.message.contains("自动选模入口")));
    assert!(risks
        .iter()
        .any(|r| r.id == "access/gpt-5.6-sol" && r.label.contains("拒绝")));
    assert!(risks
        .iter()
        .any(|r| r.id == "loss/gpt-5.6-sol" && r.label.contains("名额")));
    snapshot.rotation.incidents[0].overload = true;
    assert!(monitor
        .assess(Some(&snapshot))
        .iter()
        .any(|r| r.id == "loss/gpt-5.6-sol" && r.label.contains("过载")));
}

#[test]
fn outage_and_imminent_handoff_are_immediate_but_pressure_does_not_claim_model_loss() {
    let mut monitor = Monitor::default();
    let mut snapshot = health();
    assert!(monitor.assess(Some(&snapshot)).is_empty());
    snapshot.rotation.required = 6;
    let risks = monitor.assess(Some(&snapshot));
    assert_eq!(risks.len(), 1);
    assert_eq!(risks[0].id, "capacity");
    assert!(!risks[0].immediate);
    snapshot.rotation.available = 0;
    snapshot.rotation.first_gap_ms = Some(snapshot.at_ms + 60_001);
    let risks = monitor.assess(Some(&snapshot));
    assert!(risks
        .iter()
        .any(|r| r.id == "handoff-forecast" && !r.immediate));
    assert!(risks.iter().any(|r| r.id == "no-on-duty" && r.immediate));
    snapshot.at_ms += 1;
    assert!(monitor
        .assess(Some(&snapshot))
        .iter()
        .any(|r| r.id == "handoff-imminent" && r.immediate));
    snapshot.storage_error = Some("invalid_checkpoint".into());
    let risks = monitor.assess(Some(&snapshot));
    assert_eq!(risks.len(), 1);
    assert_eq!(risks[0].id, "state");
    snapshot.enforcing = false;
    snapshot.storage_error = None;
    assert!(monitor.assess(Some(&snapshot)).is_empty());
}

fn hook(server: &MockServer, name: &str, sign: bool) -> WebhookConfig {
    WebhookConfig {
        name: name.into(),
        url: format!("{}/{name}", server.uri()),
        kind: "feishu".into(),
        enabled: true,
        events: vec!["pool-scheduling".into()],
        feishu_sign: sign.then(|| "example-signing-secret".into()),
        dingtalk_sign: None,
        telegram_chat_id: None,
        custom_template: None,
    }
}

async fn wait_until(check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("notification did not settle");
}

#[tokio::test]
async fn plain_and_signed_feishu_deliver_once_until_verified_recovery_and_rearm() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let hooks = vec![hook(&server, "plain", false), hook(&server, "signed", true)];
    let create = || {
        Notifier::persistent(
            hooks.clone(),
            NotifyConfig::default(),
            32,
            dir.path().join("alerts.json"),
        )
    };
    let notifier = create();
    let mut monitor = Monitor::default();
    let mut pressure = health();
    pressure.rotation.required = 6;
    monitor.sync(&notifier, Some(&pressure));
    assert!(notifier.scheduling_incidents().is_empty());
    for _ in 0..5 {
        monitor.sync(&notifier, Some(&pressure));
    }
    wait_until(|| notifier.logs(10).len() == 2).await;
    assert!(notifier.logs(10).iter().all(|v| v.success));
    drop(notifier);
    let notifier = create();
    let mut monitor = Monitor::default();
    for _ in 0..3 {
        monitor.sync(&notifier, Some(&pressure));
    }
    let mut uncertain = health();
    uncertain.ready = false;
    uncertain.unverified = 2;
    monitor.sync(&notifier, Some(&uncertain));
    monitor.sync(&notifier, Some(&health()));
    assert!(notifier.incident_active(KIND, Some("capacity")));
    for _ in 0..4 {
        monitor.sync(&notifier, Some(&health()));
    }
    wait_until(|| notifier.scheduling_incidents().is_empty()).await;
    for _ in 0..3 {
        monitor.sync(&notifier, Some(&pressure));
    }
    wait_until(|| notifier.logs(10).len() == 4).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    for path in ["/plain", "/signed"] {
        let messages = requests
            .iter()
            .filter(|r| r.url.path() == path)
            .map(|r| r.body_json::<Value>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(messages.len(), 3);
        for (i, body) in messages.iter().enumerate() {
            assert_eq!(body["sign"].is_string(), path == "/signed");
            assert_eq!(body["timestamp"].is_string(), path == "/signed");
            assert!(!body.to_string().contains("example-signing-secret"));
            let title = body["card"]["header"]["title"]["content"].as_str().unwrap();
            assert_eq!(title.contains("已解除"), i == 1);
        }
    }
}

#[tokio::test]
async fn state_recovery_and_deactivation_do_not_require_fresh_catalogs() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
        .mount(&server)
        .await;
    let notifier = Notifier::new(
        vec![hook(&server, "plain", false)],
        NotifyConfig::default(),
        32,
    );
    let mut monitor = Monitor::default();
    let mut snapshot = health();
    snapshot.rotation.required = 6;
    for _ in 0..2 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.logs(10).len() == 1).await;
    snapshot.rotation.required = 4;
    snapshot.ready = false;
    snapshot.unverified = 2;
    snapshot.storage_error = Some("clock".into());
    monitor.sync(&notifier, Some(&snapshot));
    wait_until(|| notifier.logs(10).len() == 2).await;
    snapshot.storage_error = None;
    monitor.sync(&notifier, Some(&snapshot));
    assert!(notifier.incident_active(KIND, Some("state")));
    monitor.sync(&notifier, Some(&snapshot));
    wait_until(|| !notifier.incident_active(KIND, Some("state"))).await;
    assert!(notifier.incident_active(KIND, Some("capacity")));
    assert!(notifier.incident_active(KIND, Some("catalog")));
    snapshot.storage_error = Some("clock".into());
    monitor.sync(&notifier, Some(&snapshot));
    assert!(notifier.incident_active(KIND, Some("state")));
    snapshot.storage_error = None;
    snapshot.enforcing = false;
    for _ in 0..2 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.scheduling_incidents().is_empty()).await;
    let requests = server.received_requests().await.unwrap();
    let titles = requests
        .iter()
        .map(|request| {
            request.body_json::<Value>().unwrap()["card"]["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(titles.iter().filter(|s| s.contains("已解除")).count(), 1);
    assert_eq!(
        titles.iter().filter(|s| s.contains("调度已停用")).count(),
        3
    );
}

#[tokio::test]
async fn handoff_severity_changes_only_recover_after_gap_closes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
        .mount(&server)
        .await;
    let notifier = Notifier::new(
        vec![hook(&server, "plain", false)],
        NotifyConfig::default(),
        32,
    );
    let mut monitor = Monitor::default();
    let mut snapshot = health();
    snapshot.rotation.first_gap_ms = Some(snapshot.at_ms + 120_000);
    for _ in 0..2 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.logs(10).len() == 1).await;
    snapshot.rotation.first_gap_ms = Some(snapshot.at_ms + 1_000);
    monitor.sync(&notifier, Some(&snapshot));
    wait_until(|| notifier.logs(10).len() == 2).await;
    let mut monitor = Monitor::default();
    for remaining in [120_000, 120_000, 1_000, 120_000, 120_000] {
        snapshot.rotation.first_gap_ms = Some(snapshot.at_ms + remaining);
        monitor.sync(&notifier, Some(&snapshot));
    }
    assert!(notifier.incident_active(KIND, Some("handoff-imminent")));
    assert!(!notifier.incident_active(KIND, Some("handoff-forecast")));
    snapshot.rotation.first_gap_ms = None;
    for _ in 0..2 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.scheduling_incidents().is_empty()).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let body = requests[2].body_json::<Value>().unwrap();
    assert!(body["card"]["header"]["title"]["content"]
        .as_str()
        .unwrap()
        .contains("已解除"));
}

#[tokio::test]
async fn target_pause_escalates_an_existing_warning_once_and_recovers_after_healthy() {
    use crosslane_pool::failover::TransferTargetSnapshot;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
        .mount(&server)
        .await;
    let notifier = Notifier::new(
        vec![hook(&server, "plain", false)],
        NotifyConfig::default(),
        32,
    );
    let mut monitor = Monitor::default();
    let mut snapshot = health();
    snapshot.failover.targets.push(TransferTargetSnapshot {
        model: "gpt-5.6-sol".into(),
        status: "warning",
        inflight: 0,
        limit: 1,
        tokens: 0,
        retry_at_ms: None,
        generation: 1,
        probe_successes: 0,
        slow_count: 0,
        slow_total: 0,
        failure_count: 2,
    });
    for _ in 0..2 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.logs(10).len() == 1).await;
    snapshot.failover.targets[0].status = "paused";
    monitor.sync(&notifier, Some(&snapshot));
    wait_until(|| notifier.logs(10).len() == 2).await;
    for status in ["trial", "recovering", "paused", "trial", "recovering"] {
        snapshot.failover.targets[0].status = status;
        monitor.sync(&notifier, Some(&snapshot));
    }
    assert!(notifier.incident_active(KIND, Some("target-paused/gpt-5.6-sol")));
    assert!(!notifier.incident_active(KIND, Some("target/gpt-5.6-sol")));
    snapshot.failover.targets[0].status = "healthy";
    for _ in 0..2 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.scheduling_incidents().is_empty()).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    let body = requests[1].body_json::<Value>().unwrap();
    assert!(body["card"]["header"]["title"]["content"]
        .as_str()
        .unwrap()
        .contains("已暂停"));
}

#[tokio::test]
async fn rejected_recovery_only_retries_the_destination_that_rejected_it() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let signed = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let reject =
                request.url.path() == "/signed" && signed.fetch_add(1, Ordering::SeqCst) == 1;
            ResponseTemplate::new(200).set_body_json(json!({"code": if reject { 42 } else { 0 }}))
        })
        .mount(&server)
        .await;
    let notifier = Notifier::new(
        vec![hook(&server, "plain", false), hook(&server, "signed", true)],
        NotifyConfig::default(),
        32,
    );
    let mut monitor = Monitor::default();
    let mut outage = health();
    outage.rotation.available = 0;
    monitor.sync(&notifier, Some(&outage));
    wait_until(|| notifier.logs(10).len() == 2).await;
    monitor.sync(&notifier, Some(&health()));
    monitor.sync(&notifier, Some(&health()));
    wait_until(|| notifier.logs(10).len() == 4).await;
    assert!(notifier.incident_active(KIND, Some("no-on-duty")));
    tokio::time::timeout(Duration::from_secs(5), async {
        while notifier.incident_active(KIND, Some("no-on-duty")) {
            monitor.sync(&notifier, Some(&health()));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path() == "/signed")
            .count(),
        3
    );
    assert_eq!(
        requests.iter().filter(|r| r.url.path() == "/plain").count(),
        2
    );
}

#[tokio::test]
async fn approval_is_a_milestone_even_if_target_pauses_then_resumes_after_restart() {
    use crosslane_pool::failover::FailoverScopeSnapshot;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
        .mount(&server)
        .await;
    let notifier = Notifier::new(
        vec![hook(&server, "plain", false)],
        NotifyConfig::default(),
        32,
    );
    let mut monitor = Monitor::default();
    let mut snapshot = health();
    snapshot.failover.scopes.push(FailoverScopeSnapshot {
        service: "svc".into(),
        key: "sensitive-key-id".into(),
        model: "claude-opus-5".into(),
        rule: "backup".into(),
        target: "gpt-5.6-sol".into(),
        proof_status: ProofStatus::Absent,
        scope_size: 5,
        confirmed: 5,
        available_targets: 2,
        approved: true,
        incident_ms: Some(100),
        opened_ms: Some(200),
        ..Default::default()
    });
    monitor.sync(&notifier, Some(&snapshot));
    wait_until(|| notifier.logs(10).len() == 2).await;
    let phase = notifier
        .scheduling_incidents()
        .into_iter()
        .find(|id| id.starts_with("phase/allowed/"))
        .unwrap();
    let mut monitor = Monitor::default();
    snapshot.failover.scopes[0].approved = false;
    snapshot.failover.scopes[0].available_targets = 0;
    for _ in 0..4 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    assert!(notifier.incident_active(KIND, Some(&phase)));
    wait_until(|| notifier.logs(10).len() == 3).await;
    snapshot.failover.scopes[0].approved = true;
    snapshot.failover.scopes[0].available_targets = 2;
    for _ in 0..4 {
        monitor.sync(&notifier, Some(&snapshot));
    }
    wait_until(|| notifier.scheduling_incidents().len() == 2).await;
    let delivered = server.received_requests().await.unwrap();
    assert!(delivered.iter().all(|r| !r
        .body_json::<Value>()
        .unwrap()
        .to_string()
        .contains("sensitive-key-id")));
    assert_eq!(
        delivered
            .iter()
            .filter(|r| r
                .body_json::<Value>()
                .unwrap()
                .to_string()
                .contains("备用路由已获准"))
            .count(),
        1
    );
    for _ in 0..3 {
        monitor.sync(&notifier, Some(&health()));
    }
    wait_until(|| notifier.scheduling_incidents().is_empty()).await;
    snapshot.failover.scopes[0].incident_ms = Some(900);
    monitor.sync(&notifier, Some(&snapshot));
    assert!(notifier
        .scheduling_incidents()
        .iter()
        .any(|id| id.starts_with("phase/allowed/") && id.ends_with("/900")));
}

#[test]
fn last_holder_warns_before_cutoff_and_extension_clears_on_replacement() {
    let mut m = Monitor::default();
    let mut h = health();
    h.preparation_ms = 0;
    h.rotation.last_holder_at_risk_ms = Some(h.at_ms + 60_001);
    assert!(m.assess(Some(&h)).is_empty());
    h.at_ms += 1;
    assert!(m
        .assess(Some(&h))
        .iter()
        .any(|r| r.id == "last-holder" && r.immediate));
    let end = h.at_ms + 120_000;
    h.rotation.last_holder_at_risk_ms = Some(end);
    h.rotation.extended = 1;
    h.rotation.earliest_extension_end_ms = Some(end);
    let risks = m.assess(Some(&h));
    assert_eq!(risks.len(), 1);
    assert!(risks[0].id == "shift-extension" && risks[0].immediate);
    assert!(m.assess(Some(&health())).is_empty());
}

#[test]
fn emergency_survives_total_removal_and_recovery_but_not_a_gpt_only_boot() {
    let mut m = Monitor::default();
    let mut h = health();
    h.rotation.emergency = true;
    h.rotation.inventory = 2;
    h.rotation.effective_rest_minutes = 15;
    for recovering in [false, true] {
        h.rotation.inventory_recovering = recovering;
        let risks = m.assess(Some(&h));
        assert!(risks.iter().any(|r| r.id == "emergency" && r.immediate));
    }
    h.known_claude = false;
    h.rotation.inventory = 0;
    h.rotation.inventory_recovering = false;
    h.rotation.available = 0;
    h.rotation.ordinary = 0;
    let lost = m.assess(Some(&h));
    for id in ["emergency", "no-on-duty", "capacity"] {
        assert!(lost.iter().any(|r| r.id == id));
    }
    h.rotation.emergency = false;
    assert!(m.assess(Some(&h)).is_empty());
}
