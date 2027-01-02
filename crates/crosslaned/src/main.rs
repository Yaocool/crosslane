//! crosslane 常驻服务。

mod admin;
mod alerts;
mod config_rejection;
mod http;
mod logging;
mod meter;
mod model_path;
mod provider_routing;
mod providers;
mod sso;
mod state;
mod stats;
mod status_http;
mod tasks;
mod transport;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use crosslane_core::paths::Paths;
use crosslane_store::bootstrap::ensure_layout;
use crosslane_store::config_loader::{
    load_config, merge_hot_reload, spawn_config_watcher_with_snapshot, ConfigHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::state::AppState;

const CONFIG_DEBOUNCE: Duration = Duration::from_millis(500);

fn build_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            format!(
                "{}\nfeatures: crs={} sso={} claude-code-auto-mode={}",
                env!("CARGO_PKG_VERSION"),
                cfg!(feature = "crs"),
                cfg!(feature = "sso"),
                cfg!(feature = "claude-code-auto-mode")
            )
        })
        .as_str()
}

#[derive(Debug, Parser)]
#[command(name = "crosslaned", version, long_version = build_version(), about = "crosslane 常驻服务")]
struct Cli {
    /// 配置文件路径，默认按 XDG 解析。
    #[arg(long, value_name = "PATH")]
    config: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    crosslane_store::environment::load_dotenv()?;
    let cli = Cli::parse();
    let mut paths = Paths::from_env();
    if let Some(path) = cli.config {
        paths.config_file = path.into();
    }

    let report = ensure_layout(&paths).await?;
    let config = load_config(&paths.config_file).await?;
    config.validate().context("configuration is invalid")?;
    logging::init(
        &config.log,
        paths.data_dir.join("logs").join("crosslaned.log"),
    )?;

    info!(
        ide_version = %config.upstream.ide_version,
        cli_version = %config.upstream.cli_version,
        "Kiro upstream client identity"
    );

    if report.created_anything() {
        info!(config = %paths.config_file.display(), "wrote default configuration and data files");
    }

    let accounts = crosslane_store::accounts::AccountStore::load(&paths.accounts_file).await?;
    if accounts.is_empty() {
        info!("no accounts configured yet; add one with `crosslane account import`");
    }

    let config_handle = ConfigHandle::new(config);
    let socket_path = config_handle.current().admin.socket.clone().into();
    let state = Arc::new(AppState::load(paths, config_handle, accounts).await?);
    state.remember_applied_config_file();
    state.status_http.initialize(Arc::clone(&state)).await?;
    let reload_state = Arc::clone(&state);
    let reload_runtime = tokio::runtime::Handle::current();
    let _watcher = spawn_config_watcher_with_snapshot(
        state.paths.config_file.clone(),
        state.config.clone(),
        CONFIG_DEBOUNCE,
        Arc::new(move |config, raw| {
            reload_runtime.block_on(async {
                let _pool_change = reload_state.lock_pool_change().await;
                // An editor and an explicit reload may have overtaken this
                // event while it waited for the runtime transaction.
                if !std::fs::read_to_string(&reload_state.paths.config_file)
                    .is_ok_and(|latest| latest == raw)
                {
                    return Err("configuration changed before watcher apply".into());
                }
                let current = reload_state.config.current();
                // A migration or explicit reload has already committed these
                // bytes. Do not rebuild providers or touch the active roster
                // a second time when the file watcher observes the rename.
                if crosslane_store::config_migration::equivalent(&current, config).unwrap_or(false)
                    && reload_state.config_drift().is_none()
                    && reload_state.applied_config_text().as_deref() == Some(raw)
                {
                    return Ok(());
                }
                // The watcher holds the config file lock while this hook runs.
                if let Err(error) =
                    admin::handlers::reload_pool_guard(&reload_state, &current, config).await
                {
                    config_rejection::restore_rejected(&reload_state, &error).await;
                    return Err(error);
                }
                reload_state.apply_config_transaction(config).await?;
                reload_state.mark_config_snapshot_applied(now_secs(), raw.to_owned());
                Ok(())
            })
        }),
    )?;
    let shutdown = state.shutdown.clone();

    spawn_signal_handler(Arc::clone(&state), shutdown.clone());
    tasks::spawn(Arc::clone(&state), shutdown.clone());
    let initial_config = state.config.current();
    let failures = state.reconcile_proxy_services(&initial_config).await;
    for (service_id, error) in failures {
        warn!(%service_id, %error, "configured proxy service is not running");
    }
    let admin = admin::server::serve(Arc::clone(&state), socket_path, shutdown.clone());
    let status = state.status_http.run(Arc::clone(&state));
    let result = tokio::try_join!(admin, status).map(|((), ())| ());
    shutdown.cancel();
    // Let HTTP handlers finish before the last usage and alert checkpoint.
    state
        .proxy_services
        .reconcile(Arc::clone(&state), &[])
        .await;
    tasks::flush_before_shutdown(&state).await;
    result
}

#[cfg(unix)]
fn spawn_signal_handler(state: Arc<AppState>, shutdown: CancellationToken) {
    tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};

        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(stream) => stream,
            Err(error) => {
                warn!(error = %error, "failed to register SIGTERM handler");
                return;
            }
        };
        let mut hangup = match signal(SignalKind::hangup()) {
            Ok(stream) => stream,
            Err(error) => {
                warn!(error = %error, "failed to register SIGHUP handler");
                return;
            }
        };

        loop {
            tokio::select! {
                result = tokio::signal::ctrl_c() => {
                    if let Err(error) = result {
                        warn!(error = %error, "failed to listen for Ctrl-C");
                    }
                    shutdown.cancel();
                    break;
                }
                _ = terminate.recv() => {
                    shutdown.cancel();
                    break;
                }
                _ = hangup.recv() => reload_after_sighup(&state).await,
            }
        }
    });
}

#[cfg(unix)]
async fn reload_after_sighup(state: &Arc<AppState>) {
    let _file_lock =
        match crosslane_store::atomic::lock_file_exclusive(&state.paths.config_file).await {
            Ok(lock) => lock,
            Err(error) => {
                warn!(%error, "failed to lock config before SIGHUP reload");
                return;
            }
        };
    let _pool_change = state.lock_pool_change().await;
    match load_config(&state.paths.config_file).await {
        Ok(next) => match next.validate() {
            Ok(()) => {
                let current = state.config.current();
                let (next, needs_restart) = merge_hot_reload(&current, next);
                for field in needs_restart {
                    warn!(field, "SIGHUP field requires restart to take effect");
                }
                if let Err(error) = admin::handlers::reload_pool_guard(state, &current, &next).await
                {
                    config_rejection::restore_rejected(state, &error).await;
                    return;
                }
                match state.apply_config_transaction(&next).await {
                    Ok(()) => {
                        state.mark_config_reloaded(now_secs());
                        info!("configuration reloaded after SIGHUP");
                    }
                    Err(error) => {
                        warn!(%error, "SIGHUP config apply failed; previous config restored")
                    }
                }
            }
            Err(error) => {
                warn!(error = %error, "SIGHUP config validation failed; keeping old config")
            }
        },
        Err(error) => warn!(error = %error, "SIGHUP config load failed; keeping old config"),
    }
}

#[cfg(not(unix))]
fn spawn_signal_handler(_state: Arc<AppState>, shutdown: CancellationToken) {
    tokio::spawn(async move {
        let _result = tokio::signal::ctrl_c().await;
        shutdown.cancel();
    });
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}
