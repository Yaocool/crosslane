//! Keep ownership of Chromium from spawn until reap. Browser::launch only
//! exposes the child after DevTools connects and cannot set a process group.

use std::net::SocketAddr;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use chromiumoxide::handler::HandlerConfig;
use chromiumoxide::{Browser, Handler};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinSet;
use tokio::time::timeout;

pub(super) const KILL_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct BrowserProcess {
    // Taken only when transferring an interrupted session to the reaper.
    child: Option<Child>,
    profile_dir: Option<TempDir>,
    stderr_drain: JoinSet<()>,
}

fn devtools_endpoint(line: &str) -> Option<&str> {
    // Chromium builds may prefix the announcement with log metadata. Require
    // a literal loopback socket, not a URI containing a loopback-looking prefix.
    let (_, address) = line.rsplit_once("DevTools listening on ")?;
    let address = address.trim();
    let (socket, id) = address
        .strip_prefix("ws://")?
        .split_once("/devtools/browser/")?;
    let socket = socket.parse::<SocketAddr>().ok()?;
    (socket.ip().is_loopback()
        && socket.port() != 0
        && !id.is_empty()
        && !id.contains(['/', '?', '#'])
        && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control()))
    .then_some(address)
}

impl BrowserProcess {
    pub(super) async fn launch(headful: bool) -> Result<(Self, Browser, Handler)> {
        let executable = chromiumoxide::detection::default_executable(Default::default())
            .map_err(anyhow::Error::msg)?;
        let profile = super::isolated_profile_dir()?;
        let mut command = Command::new(executable);
        // Match chromiumoxide's launch defaults, including isolated credentials,
        // and keep the DevTools socket on a random loopback port.
        command.args([
            "--remote-debugging-port=0",
            "--window-size=1100,800",
            "--disable-extensions",
            "--disable-background-networking",
            "--enable-features=NetworkService,NetworkServiceInProcess",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-breakpad",
            "--disable-client-side-phishing-detection",
            "--disable-component-extensions-with-background-pages",
            "--disable-default-apps",
            "--disable-dev-shm-usage",
            "--disable-features=TranslateUI",
            "--disable-hang-monitor",
            "--disable-ipc-flooding-protection",
            "--disable-popup-blocking",
            "--disable-prompt-on-repost",
            "--disable-renderer-backgrounding",
            "--disable-sync",
            "--force-color-profile=srgb",
            "--metrics-recording-only",
            "--no-first-run",
            "--enable-automation",
            "--password-store=basic",
            "--use-mock-keychain",
            "--enable-blink-features=IdleDetection",
            "--lang=en_US",
        ]);
        if !headful {
            command.args(["--headless", "--hide-scrollbars", "--mute-audio"]);
        }
        if std::env::var("CROSSLANE_CHROMIUM_NO_SANDBOX").as_deref() == Ok("1") {
            command.args(["--no-sandbox", "--disable-setuid-sandbox"]);
        }
        command.arg(format!("--user-data-dir={}", profile.path().display()));
        let mut process = Self::spawn(command, profile)?;
        let (browser, events) = timeout(Duration::from_secs(20), process.connect())
            .await
            .context("Chromium launch timed out")??;
        Ok((process, browser, events))
    }

    fn spawn(mut command: Command, profile: TempDir) -> Result<Self> {
        #[cfg(unix)]
        command.process_group(0);
        let child = command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(Self {
            child: Some(child),
            profile_dir: Some(profile),
            stderr_drain: JoinSet::new(),
        })
    }

    pub(super) fn child(&mut self) -> &mut Child {
        self.child.as_mut().expect("owned until drop")
    }

    #[cfg(test)]
    pub(super) fn profile_path(&self) -> std::path::PathBuf {
        self.profile_dir.as_ref().unwrap().path().to_owned()
    }

    async fn read_endpoint(&mut self) -> Result<String> {
        let stderr = self.child().stderr.take().expect("piped Chromium stderr");
        let mut lines = BufReader::new(stderr).lines();
        // Never include Chromium stderr or a debugger URI in diagnostics.
        while let Some(line) = lines.next_line().await? {
            if let Some(ws) = devtools_endpoint(&line) {
                // Keep draining while Chromium is running. Closing the pipe can
                // break later writes, while leaving it unread can block them.
                self.stderr_drain.spawn(async move {
                    let _ = tokio::io::copy(&mut lines.into_inner(), &mut tokio::io::sink()).await;
                });
                return Ok(ws.to_owned());
            }
        }
        Err(anyhow!("Chromium exited before DevTools was ready"))
    }

    async fn connect(&mut self) -> Result<(Browser, Handler)> {
        let ws = self.read_endpoint().await?;
        let config = HandlerConfig {
            viewport: Some(Default::default()),
            ..Default::default()
        };
        Browser::connect_with_config(ws, config)
            .await
            .map_err(|_| anyhow!("unable to connect to Chromium"))
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(id) = self.child().id().filter(|id| *id > 1) {
            // SAFETY: process_group(0) gave this child its own process group.
            // Only signal it while we hold the unreaped leader, so the group
            // ID cannot be reused by another login or by the daemon.
            if unsafe { libc::killpg(id as libc::pid_t, libc::SIGKILL) } == 0 {
                return;
            }
        }
        let _ = self.child().start_kill();
    }

    pub(super) async fn kill(&mut self) {
        self.stop();
        match timeout(KILL_TIMEOUT, self.child().wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => tracing::warn!(%error, "unable to reap Chromium"),
            Err(_) => tracing::warn!("timed out waiting for killed Chromium"),
        }
    }

    pub(super) fn remove_profile(&mut self) {
        if let Some(profile) = self.profile_dir.take() {
            if let Err(error) = profile.close() {
                tracing::warn!(%error, "unable to remove isolated Chromium profile");
            }
        }
    }
}

impl Drop for BrowserProcess {
    fn drop(&mut self) {
        if self.child().id().is_none() {
            return;
        }
        // A dropped launch, navigation, login or close future cannot await
        // cleanup. Signal synchronously and retain the profile until reap.
        self.stop();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let mut child = self.child.take().expect("owned until drop");
            let profile = self.profile_dir.take();
            let reaping = crate::sso::REAPERS.try_with(|tasks| tasks.token()).ok();
            runtime.spawn(async move {
                if !matches!(timeout(KILL_TIMEOUT, child.wait()).await, Ok(Ok(_))) {
                    tracing::warn!("unable to confirm interrupted Chromium was reaped");
                }
                drop(profile);
                drop(reaping);
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_browser_endpoints_on_loopback_sockets() {
        for socket in ["127.0.0.1:45678", "[::1]:45678"] {
            let url = format!("ws://{socket}/devtools/browser/test-id");
            let line = format!("[chromium] DevTools listening on {url}  ");
            assert_eq!(devtools_endpoint(&line), Some(url.as_str()));
        }
        for address in [
            "ws://127.0.0.1:1234@example.invalid/devtools/browser/id",
            "ws://host@127.0.0.1:1234/devtools/browser/id",
            "ws://192.0.2.1:1234/devtools/browser/id",
            "ws://[::]:1234/devtools/browser/id",
            "ws://127.0.0.1:0/devtools/browser/id",
            "ws://127.0.0.1:1234/devtools/page/id",
            "ws://127.0.0.1:1234/devtools/browser/",
            "ws://127.0.0.1:1234/other?path=/devtools/browser/id",
        ] {
            assert!(devtools_endpoint(&format!("DevTools listening on {address}")).is_none());
        }
    }

    #[tokio::test]
    async fn startup_keeps_draining_browser_stderr_after_the_announcement() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo 'DevTools listening on ws://127.0.0.1:45678/devtools/browser/id' >&2; exec dd if=/dev/zero bs=65536 count=16 >&2"]);
        let mut process = BrowserProcess::spawn(command, tempfile::tempdir().unwrap()).unwrap();
        timeout(Duration::from_secs(3), async {
            assert_eq!(
                process.read_endpoint().await.unwrap(),
                "ws://127.0.0.1:45678/devtools/browser/id"
            );
            assert!(process.child().wait().await.unwrap().success());
        })
        .await
        .expect("Chromium must not block on a full stderr pipe");
    }

    #[tokio::test]
    async fn interrupted_setup_kills_the_child_and_its_helpers() {
        // Both the simulated browser and its helper own the pipe. Merely
        // killing the browser would leave the pipe open for thirty seconds.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30 & echo ready >&2; wait"]);
        let profile = tempfile::tempdir().unwrap();
        let path = profile.path().to_owned();
        let mut process = BrowserProcess::spawn(command, profile).unwrap();
        let mut stderr = BufReader::new(process.child().stderr.take().unwrap()).lines();
        assert_eq!(stderr.next_line().await.unwrap().as_deref(), Some("ready"));
        crate::sso::with_cleanup(async move {
            let setup = async move {
                let _process = process;
                std::future::pending::<()>().await;
            };
            tokio::select! {
                biased;
                _ = setup => unreachable!(),
                _ = std::future::ready(()) => {}
            }
        })
        .await;
        assert!(!path.exists(), "cleanup must finish before acknowledgement");
        timeout(Duration::from_secs(3), async {
            assert!(stderr.next_line().await.unwrap().is_none());
        })
        .await
        .expect("the session and its helper should both be gone");
    }
}
