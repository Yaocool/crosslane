//! Catalog differences are authoritative only after complete discovery. A
//! generation failure can precede a catalog change or affect just one model.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crosslane_notify::{Notifier, TrackedDelivery, WebhookEvent, WebhookEventKind};
use crosslane_pool::catalog::{is_claude, is_claude_or_auto};
use crosslane_provider::ProviderResponseBody;
use crosslane_store::{atomic::write_json_atomically, config_loader::ConfigHandle};
use futures::{stream::FuturesUnordered, StreamExt};
use serde_json::Value;

use super::markdown_code;

type Catalogs = BTreeMap<String, BTreeSet<String>>;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct Observations {
    catalogs: Catalogs,
    // A successful generation clears a request failure. A catalog that still
    // advertises the failed model does not prove that it has recovered.
    failures: Catalogs,
    // Written atomically with catalogs and failures. An observation is not
    // proof that all of its destinations received the corresponding alert.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, PendingAlert>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct PendingAlert {
    destination: String,
    account: String,
    detail: String,
    #[serde(default)]
    observed_at: Option<i64>,
    #[serde(default)]
    affected: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    recovered: BTreeSet<String>,
    // Recovery only needs scoped IDs. Never persist email, credentials, or
    // raw error responses alongside the alert.
    #[serde(skip)]
    name: String,
    #[serde(skip)]
    retry_at: Option<Instant>,
}

impl PendingAlert {
    fn event(&self) -> WebhookEvent {
        let observed = self.observed_at.map_or_else(
            || "历史告警补发，原记录无时间，当前状态待确认".to_owned(),
            |at| {
                let seconds = at.rem_euclid(86400);
                format!(
                    "{} {:02}:{:02}:{:02} UTC",
                    crate::meter::utc_day(at),
                    seconds / 3600,
                    seconds / 60 % 60,
                    seconds % 60
                )
            },
        );
        let mut message = format!(
            "- **实例/账号：** `{}` {}\n- **发现时间：** {}\n{}",
            markdown_code(&self.account),
            markdown_code(&self.name),
            observed,
            self.detail
        );
        if !self.recovered.is_empty() {
            message.push_str(&format!(
                "\n- **此后已恢复：** {}",
                model_list(&self.recovered, self.account.starts_with("kiro/"))
            ));
        }
        let mut title = if self.account.starts_with("kiro/")
            && self.affected.len() == 1
            && self
                .affected
                .iter()
                .any(|id| id.eq_ignore_ascii_case("auto"))
        {
            "Crosslane Kiro 自动选模入口不可用".to_owned()
        } else {
            "Crosslane 账号模型不可用".to_owned()
        };
        if !self.recovered.is_empty() && self.recovered == self.affected {
            title.push_str("（已恢复）");
        }
        let mut event =
            WebhookEvent::new(WebhookEventKind::AccountModelUnavailable, title, message);
        if let Some(at) = self.observed_at {
            event.timestamp = at;
        }
        event.account_id = Some(self.account.clone());
        event
    }
}

fn model_list(ids: &BTreeSet<String>, kiro: bool) -> String {
    ids.iter()
        .map(|id| {
            if kiro && id.eq_ignore_ascii_case("auto") {
                format!("`{id}`（Kiro 自动选模入口）")
            } else {
                format!("`{}`", markdown_code(id))
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

pub(crate) struct ModelAlerts {
    notifier: Arc<RwLock<Notifier>>,
    config: ConfigHandle,
    store: Arc<ObservationStore>,
    wake: tokio::sync::Notify,
    dispatch: tokio::sync::Mutex<()>,
}

struct ObservationStore {
    observations: Mutex<Observations>,
    path: PathBuf,
    dirty: AtomicBool,
    persist: tokio::sync::Mutex<()>,
}

impl ObservationStore {
    async fn flush(&self) -> bool {
        let _write = self.persist.lock().await;
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return true;
        }
        let snapshot = self
            .observations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Err(error) = write_json_atomically(&self.path, &snapshot, Some(0o600)).await {
            self.dirty.store(true, Ordering::Release);
            tracing::warn!(%error, "cannot persist model alert baseline");
            return false;
        }
        true
    }
}

impl ModelAlerts {
    pub(crate) fn new(
        notifier: Arc<RwLock<Notifier>>,
        config: ConfigHandle,
        path: PathBuf,
    ) -> Self {
        let observations = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!(%error, "ignoring invalid model alert baseline");
                Observations::default()
            }),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, "cannot load model alert baseline");
                }
                Observations::default()
            }
        };
        Self {
            notifier,
            config,
            wake: tokio::sync::Notify::new(),
            dispatch: tokio::sync::Mutex::new(()),
            store: Arc::new(ObservationStore {
                observations: Mutex::new(observations),
                path,
                dirty: AtomicBool::new(false),
                persist: tokio::sync::Mutex::new(()),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Observations> {
        self.store
            .observations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    // Coalesce changes from a large pool. Do not wait for filesystem I/O
    // while holding account locks or serving a generation request.
    fn changed(&self) {
        if !self.store.dirty.swap(true, Ordering::AcqRel) {
            let store = self.store.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                store.flush().await;
            });
        }
    }

    pub(crate) async fn flush(&self) {
        self.store.flush().await;
    }

    pub(crate) async fn run(&self, shutdown: tokio_util::sync::CancellationToken) {
        // The first pass also replays unconfirmed deliveries from a prior run.
        loop {
            let delay = self.deliver_pending().await;
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = self.wake.notified() => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    }

    pub(crate) async fn drain(&self) {
        // Serialize with the live worker so shutdown cannot submit an in-flight
        // batch twice. Any unconfirmed destinations remain on disk for restart.
        self.deliver_pending().await;
        self.flush().await;
    }

    async fn deliver_pending(&self) -> Duration {
        let _dispatch = self.dispatch.lock().await;
        let mut submitted = BTreeSet::new();
        let mut receipts = FuturesUnordered::new();
        let mut persist_failed = false;
        'submit: loop {
            let now = Instant::now();
            let ready: Vec<_> = self
                .lock()
                .pending
                .iter()
                .filter(|(id, pending)| {
                    !submitted.contains(*id) && pending.retry_at.is_none_or(|at| at <= now)
                })
                .map(|(id, pending)| (id.clone(), pending.clone()))
                .collect();
            if !ready.is_empty() && !self.store.flush().await {
                persist_failed = true;
            } else {
                let notifier = self
                    .notifier
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                for (id, pending) in ready {
                    match notifier.enqueue_model_alert(&pending.destination, pending.event()) {
                        TrackedDelivery::Queued(receipt) => {
                            submitted.insert(id.clone());
                            receipts.push(async move { (id, receipt.await.unwrap_or(false)) });
                        }
                        TrackedDelivery::Unsubscribed => self.settle(&id, None),
                        TrackedDelivery::Busy => self.settle(&id, Some(Duration::from_secs(1))),
                    }
                }
            }
            // Continue feeding the notifier during its aggregation window.
            // A slow destination must not hold up newly discovered incidents.
            while !receipts.is_empty() {
                tokio::select! {
                    Some((id, delivered)) = receipts.next() => {
                        self.settle(&id, (!delivered).then_some(Duration::from_secs(60)));
                    }
                    _ = self.wake.notified(), if !persist_failed => {
                        // Coalesce nearby catalog updates before another atomic write.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue 'submit;
                    }
                }
            }
            break;
        }
        if persist_failed {
            return Duration::from_secs(5);
        }
        self.flush().await;
        let now = Instant::now();
        self.lock()
            .pending
            .values()
            .map(|item| item.retry_at.unwrap_or(now).saturating_duration_since(now))
            .min()
            .unwrap_or(Duration::from_secs(60))
    }

    fn settle(&self, id: &str, retry_after: Option<Duration>) {
        let mut state = self.lock();
        if let Some(delay) = retry_after {
            if let Some(item) = state.pending.get_mut(id) {
                item.retry_at = Some(Instant::now() + delay);
            }
        } else if state.pending.remove(id).is_some() {
            self.changed();
        }
    }

    pub(crate) fn catalog(
        &self,
        provider: &str,
        account: &str,
        name: &str,
        models: BTreeSet<String>,
    ) {
        let key = format!("{provider}/{account}");
        {
            let mut state = self.lock();
            if state.catalogs.get(&key) == Some(&models) {
                return;
            }
            if let Some(previous) = state.catalogs.get(&key) {
                let config = self.config.current();
                let mut lost = previous
                    .difference(&models)
                    .filter(|id| !config.is_model_disabled(id))
                    .cloned()
                    .collect::<BTreeSet<_>>();
                let joint_loss = provider == "kiro"
                    && lost.iter().any(|id| id.eq_ignore_ascii_case("auto"))
                    && lost.iter().any(|id| is_claude(id));
                if let Some(failed) = state.failures.get(&key) {
                    // A request can fail before the catalog changes. Keep the
                    // whole observed auto + Claude delta together when at least
                    // one of them is new, but never re-alert an old loss alone.
                    let joint_update =
                        joint_loss && lost.difference(failed).any(|id| is_claude_or_auto(id));
                    lost.retain(|id| !failed.contains(id) || joint_update && is_claude_or_auto(id));
                }
                if !lost.is_empty() {
                    let detail = format!(
                        "- **模型数量：** {} → {}\n- **从上游目录消失：** {}",
                        previous.len(),
                        models.len(),
                        model_list(&lost, provider == "kiro")
                    );
                    self.enqueue(&mut state, &key, name, &detail, &lost);
                }
            }
            // Once absent, the catalog itself suppresses further failures.
            // Reappearance then arms that model for the next incident.
            if let Some(failed) = state.failures.get_mut(&key) {
                failed.retain(|id| models.contains(id));
                if failed.is_empty() {
                    state.failures.remove(&key);
                }
            }
            // A still-advertised model can fail generation. Only a genuine
            // reappearance or a successful request establishes recovery.
            let Observations {
                catalogs, pending, ..
            } = &mut *state;
            if let Some(previous) = catalogs.get(&key) {
                for item in pending.values_mut().filter(|item| item.account == key) {
                    item.recovered.extend(
                        item.affected
                            .iter()
                            .filter(|id| models.contains(*id) && !previous.contains(*id))
                            .cloned(),
                    );
                }
            }
            catalogs.insert(key, models);
        }
        self.changed();
    }

    pub(crate) fn forget(&self, provider: &str, account: &str) {
        let key = format!("{provider}/{account}");
        let changed = {
            let mut state = self.lock();
            let before = state.pending.len();
            state.pending.retain(|_, item| item.account != key);
            let failed = state.failures.remove(&key);
            state.catalogs.remove(&key).is_some()
                || failed.is_some()
                || before != state.pending.len()
        };
        if changed {
            self.changed();
        }
    }

    pub(crate) fn unavailable(&self, provider: &str, account: &str, model: &str) {
        if account.is_empty() || model.is_empty() || self.config.current().is_model_disabled(model)
        {
            return;
        }
        let key = format!("{provider}/{account}");
        let mut state = self.lock();
        if state
            .catalogs
            .get(&key)
            .is_some_and(|models| !models.contains(model))
            || state
                .failures
                .get(&key)
                .is_some_and(|failed| failed.contains(model))
        {
            return;
        }
        let detail = if provider == "kiro" && model.eq_ignore_ascii_case("auto") {
            format!("- 上游报告 Kiro 自动选模入口 `{model}` 不可用。")
        } else {
            format!(
                "- **请求时上游报告模型不可用：** `{}`",
                markdown_code(model)
            )
        };
        if self.enqueue(
            &mut state,
            &key,
            "",
            &detail,
            &BTreeSet::from([model.to_owned()]),
        ) {
            state
                .failures
                .entry(key)
                .or_default()
                .insert(model.to_owned());
            self.changed();
        }
    }

    /// Only inspect bodies discarded by an automatic retry. Bound both the
    /// work and the latency added before trying the next account.
    pub(crate) async fn rejected_attempt(
        &self,
        provider: &str,
        account: &str,
        model: &str,
        body: ProviderResponseBody,
    ) {
        if account.is_empty()
            || self
                .notifier
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .model_destinations()
                .next()
                .is_none()
        {
            return;
        }
        const LIMIT: usize = 64 * 1024;
        let read = async {
            let mut bytes = Vec::new();
            match body {
                ProviderResponseBody::Full(data) if data.len() <= LIMIT => {
                    bytes.extend_from_slice(&data)
                }
                ProviderResponseBody::Full(_) => return None,
                ProviderResponseBody::Stream(mut stream) => {
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk.ok()?;
                        if chunk.len() > LIMIT - bytes.len() {
                            return None;
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                }
            }
            serde_json::from_slice::<Value>(&bytes).ok()
        };
        if let Ok(Some(value)) = tokio::time::timeout(Duration::from_millis(250), read).await {
            if model_error_response(&value, value.get("message").and_then(Value::as_str)) {
                self.unavailable(provider, account, model);
            }
        }
    }

    pub(crate) fn success(&self, provider: &str, account: &str, model: &str) {
        let mut state = self.lock();
        if state.failures.is_empty() && state.pending.is_empty() {
            return;
        }
        let key = format!("{provider}/{account}");
        for item in state
            .pending
            .values_mut()
            .filter(|item| item.account == key)
        {
            if item.affected.contains(model) && item.recovered.insert(model.to_owned()) {
                self.changed();
            }
        }
        if let Some(failed) = state.failures.get_mut(&key) {
            if failed.remove(model) {
                self.changed();
            }
            if failed.is_empty() {
                state.failures.remove(&key);
            }
        }
    }

    fn enqueue(
        &self,
        state: &mut Observations,
        key: &str,
        name: &str,
        detail: &str,
        affected: &BTreeSet<String>,
    ) -> bool {
        let targets: BTreeSet<_> = self
            .notifier
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .model_destinations()
            .collect();
        if targets.is_empty() {
            return false;
        }
        let observed_at = Some(crate::meter::now_secs());
        for destination in targets {
            state.pending.insert(
                uuid::Uuid::new_v4().to_string(),
                PendingAlert {
                    destination,
                    account: key.to_owned(),
                    name: name.to_owned(),
                    detail: detail.to_owned(),
                    observed_at,
                    affected: affected.clone(),
                    recovered: BTreeSet::new(),
                    retry_at: None,
                },
            );
        }
        self.changed();
        self.wake.notify_one();
        true
    }
}

/// Only check fields belonging to error envelopes, never generated content.
pub(crate) fn model_error_response(value: &Value, message: Option<&str>) -> bool {
    if message.is_some_and(model_unavailable)
        || value
            .get("code")
            .and_then(Value::as_str)
            .is_some_and(model_unavailable)
    {
        return true;
    }
    value
        .get("error")
        .or_else(|| value.pointer("/response/error"))
        .is_some_and(|error| {
            error.as_str().is_some_and(model_unavailable)
                || ["code", "type", "message"]
                    .iter()
                    .filter_map(|key| error.get(key).and_then(Value::as_str))
                    .any(model_unavailable)
        })
}

#[async_trait::async_trait]
impl crosslane_copilot::CatalogObserver for ModelAlerts {
    fn observe(&self, provider: &str, account: &str, login: &str, models: BTreeSet<String>) {
        self.catalog(provider, account, login, models);
    }

    fn removed(&self, provider: &str, account: &str) {
        self.forget(provider, account);
    }

    async fn rejected(
        &self,
        provider: &str,
        account: &str,
        model: &str,
        body: ProviderResponseBody,
    ) {
        self.rejected_attempt(provider, account, model, body).await;
    }
}

/// Only explicit upstream model diagnostics qualify. Never forward raw
/// upstream text, which can contain request data or credentials.
pub(crate) fn model_unavailable(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    [
        "model_not_found",
        "modelnotfound",
        "modelnotavailable",
        "modelunavailable",
        "model_access_revoked",
        "model_decommissioned",
        "model_not_enabled",
        "model_not_available",
        "model_unavailable",
        "model_deprecated",
        "model_retired",
        "model_not_supported",
        "model_access_denied",
        "model_disabled",
        "model_temporarily_unavailable",
        "insufficient_model_capacity",
        "model is not available",
        "model not available",
        "model is unavailable",
        "model is temporarily unavailable",
        "model temporarily unavailable",
        "model is no longer available",
        "model is no longer supported",
        "model is disabled",
        "model is not enabled",
        "model has been retired",
        "model not found",
        "model is not supported",
        "model has been deprecated",
        "model does not exist",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
        || text.split_once("model ").is_some_and(|(_, rest)| {
            let Some((_, reason)) = rest.split_once(' ') else {
                return false;
            };
            [
                "does not exist",
                "has been retired",
                "is no longer available",
                "is not available",
                "is unavailable",
                "has been deprecated",
            ]
            .iter()
            .any(|prefix| reason.starts_with(prefix))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosslane_core::config::Config;
    use serde_json::json;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn kiro_catalog_retains_joint_auto_and_claude_loss_even_after_a_request_failure() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.models.disabled.push("claude-haiku-4.5".into());
        config.webhook.push(
            serde_json::from_value(json!({
                "name":"ops", "kind":"custom", "url":"http://127.0.0.1:9/hook",
                "events":["account-model-unavailable"]
            }))
            .unwrap(),
        );
        let alerts = ModelAlerts::new(
            Arc::new(RwLock::new(Notifier::new(
                config.webhook.clone(),
                config.notify.clone(),
                16,
            ))),
            ConfigHandle::new(config),
            directory.path().join("model-alerts.json"),
        );
        let original = BTreeSet::from([
            "auto".to_owned(),
            "claude-opus-5".into(),
            "claude-sonnet-5".into(),
            "claude-haiku-4.5".into(),
            "gpt-5.6-sol".into(),
        ]);
        let reduced = BTreeSet::from(["gpt-5.6-sol".to_owned()]);
        for failed in [None, Some("auto"), Some("claude-opus-5")] {
            alerts.catalog("kiro", "acc", "fixture", original.clone());
            if let Some(id) = failed {
                alerts.unavailable("kiro", "acc", id);
            }
            for _ in 0..2 {
                alerts.catalog("kiro", "acc", "fixture", reduced.clone());
            }
            let state = alerts.lock();
            assert_eq!(state.pending.len(), 1 + usize::from(failed.is_some()));
            let delta = state
                .pending
                .values()
                .find(|item| item.detail.contains("从上游目录消失"))
                .unwrap();
            assert_eq!(
                delta.affected,
                BTreeSet::from([
                    "auto".into(),
                    "claude-opus-5".into(),
                    "claude-sonnet-5".into()
                ])
            );
            let message = delta.event().message;
            assert!(message.contains("5 → 1") && message.contains("Kiro 自动选模入口"));
            for id in &delta.affected {
                assert_eq!(message.matches(&format!("`{id}`")).count(), 1);
            }
            assert!(!message.contains("gpt-5.6-sol") && !message.contains("claude-haiku-4.5"));
            drop(state);
            alerts.forget("kiro", "acc");
        }

        // Neither model implies the other, even for the same Kiro account.
        let mut without_auto = original.clone();
        without_auto.remove("auto");
        alerts.catalog("kiro", "acc", "fixture", original.clone());
        alerts.catalog("kiro", "acc", "fixture", without_auto);
        let event = alerts.lock().pending.values().next().unwrap().event();
        assert!(event.title.contains("自动选模入口") && !event.message.contains("claude"));
        alerts.catalog("kiro", "acc", "fixture", original);
        assert!(alerts
            .lock()
            .pending
            .values()
            .next()
            .unwrap()
            .event()
            .title
            .contains("已恢复"));
        alerts.forget("kiro", "acc");
        let pair = BTreeSet::from(["auto".into(), "claude-opus-5".into()]);
        alerts.catalog("kiro", "acc", "fixture", pair);
        alerts.unavailable("kiro", "acc", "auto");
        alerts.unavailable("kiro", "acc", "claude-opus-5");
        alerts.catalog("kiro", "acc", "fixture", BTreeSet::new());
        assert_eq!(alerts.lock().pending.len(), 2, "no new loss to announce");
    }

    #[tokio::test]
    async fn restart_retries_only_unconfirmed_targets_and_checks_unsigned_feishu_codes() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("model-alerts.json");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/signed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
            .expect(1)
            .mount(&server)
            .await;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Mock::given(method("POST"))
            .and(path("/plain"))
            .respond_with(move |_: &wiremock::Request| {
                let code = if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    19021
                } else {
                    0
                };
                ResponseTemplate::new(200).set_body_json(json!({"code":code}))
            })
            .expect(2)
            .mount(&server)
            .await;
        let mut config = Config::default();
        for target in ["signed", "plain"] {
            let mut entry = json!({"name":target, "kind":"feishu",
                "url":format!("{}/{target}",server.uri()), "events":["account-model-unavailable"]});
            if target == "signed" {
                entry["feishu_sign"] = json!("fixture-signing-secret");
            }
            config.webhook.push(serde_json::from_value(entry).unwrap());
        }
        let make = || {
            let notifier = Notifier::new(config.webhook.clone(), config.notify.clone(), 16);
            let alerts = ModelAlerts::new(
                Arc::new(RwLock::new(notifier.clone())),
                ConfigHandle::new(config.clone()),
                file.clone(),
            );
            (alerts, notifier)
        };
        let (alerts, notifier) = make();
        alerts.catalog(
            "kiro",
            "id",
            "private@example.test",
            BTreeSet::from(["gone".to_owned()]),
        );
        alerts.catalog("kiro", "id", "private@example.test", BTreeSet::new());
        // The second incident arrives while awaiting receipts for the first.
        // Both should still be included in one message per destination.
        tokio::join!(alerts.drain(), async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            alerts.unavailable("team", "other", "model-b");
        });
        let logs = notifier.logs(10);
        assert_eq!(logs.len(), 2);
        assert!(logs.iter().any(|log| log.target == "plain"
            && !log.success
            && log.error.as_deref() == Some("Feishu code 19021")));
        assert!(logs.iter().any(|log| log.target == "signed" && log.success));
        assert_eq!(alerts.lock().pending.len(), 2);
        alerts.catalog(
            "kiro",
            "id",
            "private@example.test",
            BTreeSet::from(["gone".into()]),
        );
        alerts.flush().await;
        let persisted = std::fs::read_to_string(&file).unwrap();
        for sensitive in [
            "private@example.test",
            "fixture-signing-secret",
            &server.uri(),
        ] {
            assert!(!persisted.contains(sensitive));
        }
        drop(alerts);
        let (restarted, _) = make();
        restarted.drain().await;
        assert!(restarted.lock().pending.is_empty());
        let (again, _) = make();
        assert!(again.lock().pending.is_empty());
        again.catalog(
            "kiro",
            "id",
            "private@example.test",
            BTreeSet::from(["gone".into()]),
        );
        again.unavailable("team", "other", "model-b");
        again.drain().await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        for (index, request) in requests.into_iter().enumerate() {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            assert!(body["card"].to_string().contains("发现时间"));
            assert_eq!(body["card"].to_string().contains("此后已恢复"), index == 2);
            let signed = request.url.path() == "/signed";
            assert_eq!(body.get("sign").is_some(), signed);
            assert_eq!(body.get("timestamp").is_some(), signed);
            let message = body["card"].to_string();
            assert!(
                message.contains("gone") && message.contains("model-b"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn full_queue_preserves_pending_deliveries_until_retry() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("model-alerts.json");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.webhook.push(
            serde_json::from_value(json!({
                "name":"ops","kind":"feishu","url":format!("{}/hook",server.uri()),
                "events":["account-model-unavailable"]
            }))
            .unwrap(),
        );
        let make = || {
            ModelAlerts::new(
                Arc::new(RwLock::new(Notifier::new(
                    config.webhook.clone(),
                    config.notify.clone(),
                    1,
                ))),
                ConfigHandle::new(config.clone()),
                file.clone(),
            )
        };
        let alerts = make();
        alerts.unavailable("cp", "one", "a");
        alerts.unavailable("cp", "two", "b");
        alerts.drain().await;
        assert_eq!(alerts.lock().pending.len(), 1);
        let restarted = make();
        restarted.drain().await;
        assert!(restarted.lock().pending.is_empty());
        let deliveries = server.received_requests().await.unwrap();
        assert_eq!(deliveries.len(), 2);
        for account in ["cp/one", "cp/two"] {
            assert_eq!(
                deliveries
                    .iter()
                    .filter(|request| String::from_utf8_lossy(&request.body).contains(account))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn delayed_alerts_include_the_original_time_and_partial_recovery() {
        let mut pending: PendingAlert = serde_json::from_value(json!({
            "account":"kiro/a","destination":"ops","detail":"two lost"
        }))
        .unwrap();
        assert!(pending.event().message.contains("历史告警补发"));
        pending.observed_at = Some(1_700_000_000);
        pending.affected = BTreeSet::from(["a".into(), "b".into()]);
        pending.recovered.insert("a".into());
        let event = pending.event();
        assert_eq!(event.timestamp, 1_700_000_000);
        assert!(event.message.contains("2023-11-14 22:13:20 UTC"));
        assert!(event.message.contains("此后已恢复"));
        assert!(!event.title.contains("已恢复"));
        pending.recovered.insert("b".into());
        assert!(pending.event().title.contains("已恢复"));
    }

    #[test]
    fn upstream_model_errors_are_distinct_from_other_failures() {
        for error in [
            "MODEL_TEMPORARILY_UNAVAILABLE",
            "ModelNotFoundException",
            "The model `gpt-test` does not exist or you do not have access to it.",
            "model my-model is no longer available",
        ] {
            assert!(model_unavailable(error), "{error}");
        }
        for error in [
            "HTTP 404: path not found",
            "authentication failed",
            "quota exhausted",
            "too many requests",
            "the model does not support this tool",
            "context window exceeded",
            "upstream service unavailable",
            "model catalog fetch timed out",
        ] {
            assert!(!model_unavailable(error), "{error}");
        }
    }

    #[tokio::test]
    async fn failures_survive_restart_and_rearm_only_for_the_recovered_model() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("model-alerts.json");
        let mut config = Config::default();
        config.models.disabled.push("denied".into());
        config.webhook.push(
            serde_json::from_value(serde_json::json!({
                "name":"ops","kind":"custom","url":"http://127.0.0.1:9/hook",
                "events":["account-model-unavailable"]
            }))
            .unwrap(),
        );
        let make = || {
            ModelAlerts::new(
                Arc::new(RwLock::new(Notifier::new(
                    config.webhook.clone(),
                    config.notify.clone(),
                    32,
                ))),
                ConfigHandle::new(config.clone()),
                path.clone(),
            )
        };
        let alerts = make();
        let ids = BTreeSet::from(["one".into(), "two".into(), "denied".into()]);
        alerts.catalog("kiro", "acc", "fixture", ids.clone());
        for model in ["one", "two", "denied", "unknown"] {
            alerts.unavailable("kiro", "acc", model);
        }
        alerts.unavailable("work-cp", "acc", "two");
        alerts.flush().await;
        let alerts = make();
        alerts.catalog("kiro", "acc", "fixture", ids);
        assert_eq!(
            alerts.lock().failures["kiro/acc"],
            BTreeSet::from(["one".into(), "two".into()])
        );
        alerts.success("kiro", "acc", "one");
        assert_eq!(
            alerts.lock().failures["kiro/acc"],
            BTreeSet::from(["two".into()])
        );
        alerts.unavailable("kiro", "acc", "one");
        assert!(alerts.lock().failures["kiro/acc"].contains("one"));
        alerts.catalog("kiro", "acc", "fixture", BTreeSet::new());
        assert!(!alerts.lock().failures.contains_key("kiro/acc"));
        alerts.forget("kiro", "acc");
        alerts.flush().await;
        let restarted = make();
        assert!(!restarted.lock().catalogs.contains_key("kiro/acc"));
        assert!(restarted.lock().failures["work-cp/acc"].contains("two"));
    }
}
