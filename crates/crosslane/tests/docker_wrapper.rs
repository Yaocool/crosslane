//! Exercise Docker-backed CLI routing with a strict Docker stub.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

fn executable(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write executable");
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("set executable mode");
}

fn run_wrapper_with_local_support(
    state: &str,
    args: &[&str],
    local_supported: bool,
) -> (Output, String, String) {
    run_wrapper_scoped(state, args, local_supported, None)
}

fn run_wrapper_scoped(
    state: &str,
    args: &[&str],
    local_supported: bool,
    provider: Option<&str>,
) -> (Output, String, String) {
    let workspace = tempfile::tempdir().expect("tempdir");
    let docker = workspace.path().join("docker");
    let calls = workspace.path().join("docker.calls");
    let stdin_log = workspace.path().join("docker.stdin");
    let batch_file = workspace.path().join("accounts.csv");
    fs::write(&batch_file, "email,password\nalice@example.com,secret\n")
        .expect("write batch fixture");
    executable(
        &docker,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$DOCKER_CALL_LOG"
case "$1" in
  ps)
    case "$DOCKER_STATE" in
      missing) ;;
      multiple) printf '%s\n' test-container other-container ;;
      *) printf '%s\n' test-container ;;
    esac
    ;;
  inspect)
    case "$*" in
      *'{{.State.Status}}'*) printf '%s\n' "$DOCKER_STATE" ;;
      *'{{.Image}}'*) printf '%s\n' 'sha256:test-image' ;;
      *'{{range .Mounts}}'*) printf '%s\n' '/srv/crosslane-data' ;;
      *) printf '%s\n' 'unexpected inspect' >&2; exit 91 ;;
    esac
    ;;
  run)
    case "$DOCKER_LOCAL_SUPPORTED:$*" in
      0:*' help --all') exit 2 ;;
    esac
    printf '%s\n' 'stopped-container navigation'
    ;;
  restart|start|stop)
    ;;
  exec)
    while [ "$1" != test-container ]; do
      case "$1" in
        CROSSLANE_WRAPPER_BATCH_STDIN=1) export CROSSLANE_WRAPPER_BATCH_STDIN=1 ;;
      esac
      shift
    done
    shift
    if [ "$1" = /bin/bash ]; then
      exec /bin/bash -c "$3" "$4" /bin/sh -c '
        cat > "$DOCKER_STDIN_LOG"
        echo "running-container command"
      '
    fi
    cat > "$DOCKER_STDIN_LOG"
    printf '%s\n' 'running-container command'
    ;;
  *)
    printf 'unexpected docker command: %s\n' "$*" >&2
    exit 92
    ;;
esac
"#,
    );
    let path = format!(
        "{}:{}",
        workspace.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let wrapper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/crosslane-docker");
    let args = args
        .iter()
        .map(|argument| {
            if *argument == "__HOST_BATCH__" {
                batch_file.to_string_lossy().into_owned()
            } else {
                (*argument).to_owned()
            }
        })
        .collect::<Vec<_>>();
    let mut command = Command::new("sh");
    if let Some(provider) = provider {
        command.env("CROSSLANE_PROVIDER", provider);
    } else {
        command.env_remove("CROSSLANE_PROVIDER");
    }
    let output = command
        .arg(wrapper)
        .args(&args)
        .env("PATH", path)
        .env("DOCKER_CALL_LOG", &calls)
        .env("DOCKER_STDIN_LOG", &stdin_log)
        .env("DOCKER_STATE", state)
        .env(
            "DOCKER_LOCAL_SUPPORTED",
            if local_supported { "1" } else { "0" },
        )
        .output()
        .expect("run wrapper");
    let calls = fs::read_to_string(calls).unwrap_or_default();
    let stdin = fs::read_to_string(stdin_log).unwrap_or_default();
    (output, calls, stdin)
}

fn run_wrapper(state: &str, args: &[&str]) -> (Output, String, String) {
    run_wrapper_with_local_support(state, args, true)
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("UTF-8 stderr")
}

fn run_without_docker(args: &[&str]) -> Output {
    let wrapper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/crosslane-docker");
    Command::new("/bin/sh")
        .arg(wrapper)
        .args(args)
        .env_clear()
        .env("PATH", "/path/without/docker")
        .output()
        .expect("run wrapper without Docker")
}

#[test]
fn stopped_container_uses_its_exact_image_for_local_navigation() {
    let (output, calls, _) = run_wrapper("exited", &["logs"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "stopped-container navigation\n");
    assert!(calls.contains("ps --all"), "{calls}");
    assert!(calls.contains("inspect --format {{.State.Status}} test-container"));
    assert!(calls.contains("inspect --format {{.Image}} test-container"));
    assert!(calls.contains("sha256:test-image help --all"));
    assert!(calls.contains(
        "run --rm --pull never --network none --read-only --no-healthcheck -e CROSSLANE_WRAPPER_LOCAL_ONLY=1 --entrypoint /usr/local/bin/crosslane sha256:test-image logs"
    ));
    assert!(!calls.contains("exec -i"));
}

#[test]
fn stopped_legacy_image_reports_that_offline_navigation_is_unavailable() {
    let (output, calls, _) = run_wrapper_with_local_support("exited", &["logs"], false);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("image is unavailable or too old"),
        "{}",
        stderr(&output)
    );
    assert!(calls.contains("sha256:test-image help --all"), "{calls}");
    assert!(!calls
        .lines()
        .any(|line| line.ends_with("sha256:test-image logs")));
}

#[test]
fn ambiguous_or_missing_deployments_have_actionable_errors() {
    let (missing, _, _) = run_wrapper("missing", &["help"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("no crosslane daemon container found"));

    let (multiple, _, _) = run_wrapper("multiple", &["help"]);
    assert!(!multiple.status.success());
    assert!(stderr(&multiple).contains("set CROSSLANE_COMPOSE_PROJECT"));
}

#[test]
fn running_container_keeps_the_normal_exec_path() {
    let (output, calls, _) = run_wrapper("running", &["logs", "show", "--tail", "10"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "running-container command\n");
    assert!(calls.contains(
        "exec -i -e CROSSLANE_WRAPPER_HOST_DATA_DIR test-container /usr/local/bin/crosslane logs show --tail 10"
    ));
    assert!(!calls.contains("run --rm"));
}

#[test]
fn public_sso_batch_files_are_streamed_from_the_host() {
    let (output, calls, stdin) = run_wrapper(
        "running",
        &["account", "--json", "add-sso", "--batch", "__HOST_BATCH__"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        calls.contains("exec -i -e CROSSLANE_WRAPPER_BATCH_STDIN=1"),
        "{calls}"
    );
    assert_eq!(stdin, "email,password\nalice@example.com,secret\n");
    assert!(!calls.contains("alice@example.com,secret"));
    assert!(calls.contains("crosslane-batch /usr/local/bin/crosslane"));
}

#[tokio::test]
async fn kiro_batch_interrupt_is_scoped_to_its_own_exec_and_waits_for_cleanup() {
    use std::io::{Read, Write};
    use std::os::unix::process::CommandExt;
    use tokio::signal::unix::{signal, SignalKind};
    use tokio::time::{sleep, timeout};

    // Re-run this test as a fake in-container CLI. The wrapper and both shell
    // interpreters are real. Only Docker and the final login are substituted.
    if let Some(path) = std::env::var_os("FAKE_BATCH_CLI") {
        let mut interrupt = signal(SignalKind::interrupt()).unwrap();
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes).unwrap();
        let staging = Path::new(&path).with_extension("tmp");
        fs::write(&staging, bytes).unwrap();
        fs::rename(staging, &path).unwrap();
        timeout(Duration::from_secs(8), interrupt.recv())
            .await
            .expect("container CLI missed SIGINT")
            .unwrap();
        sleep(Duration::from_millis(80)).await;
        fs::write(Path::new(&path).with_extension("done"), []).unwrap();
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let input = b"email,password\r\na@example.com,\"$, \"\"p\0w\"\r\n";
    let csv = temp.path().join("private accounts.csv");
    fs::write(&csv, input).unwrap();
    executable(
        &temp.path().join("docker"),
        r#"#!/bin/sh
set -eu
if [ "$1" = inspect ]; then echo running; exit; fi
ps -o pgid= -p "$$" > "$FAKE_BATCH_CLI.group"
while [ "$1" != test-container ]; do
  if [ "$1" = CROSSLANE_WRAPPER_BATCH_STDIN=1 ]; then export CROSSLANE_WRAPPER_BATCH_STDIN=1; fi
  shift
done
shift
[ "$1" = /bin/bash ] && [ "$5" = /usr/local/bin/crosslane ] || exit 92
exec /bin/bash -c "$3" "$4" "$TEST_EXE" --exact kiro_batch_interrupt_is_scoped_to_its_own_exec_and_waits_for_cleanup
"#,
    );
    let password = b" \t$\\p\0w \r\n";
    let unterminated = b" \\ $password  ";
    let mut running = Vec::new();
    let batch = |auth, source| {
        [
            "account", "add", "--auth", auth, "--batch", source, "-pkiro",
        ]
    };
    for (args, expected) in [
        (
            &batch("device-flow", csv.to_str().unwrap())[..],
            input.as_slice(),
        ),
        (&batch("sso", "-")[..], input.as_slice()),
        (
            &[
                "account",
                "add",
                "-pkiro",
                "--auth",
                "device-flow",
                "--email",
                "u@example.com",
                "--password-stdin",
            ][..],
            password.as_slice(),
        ),
        (
            &[
                "account",
                "add-sso",
                "--email",
                "u@example.com",
                "--password-stdin",
            ][..],
            unterminated.as_slice(),
        ),
        (
            &batch("device-flow", "/nonexistent/container.csv")[..],
            &[][..],
        ),
    ] {
        let ready = temp.path().join(format!("cli-{}", running.len()));
        let mut child = Command::new("sh")
            .process_group(0)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/crosslane-docker"))
            .args(args)
            .env("CROSSLANE_DOCKER_CONTAINER", "test-container")
            .env("TEST_EXE", std::env::current_exe().unwrap())
            .env("FAKE_BATCH_CLI", &ready)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    temp.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        if args.contains(&"-") {
            child.stdin.take().unwrap().write_all(input).unwrap();
        } else if args.contains(&"add-sso") {
            child.stdin.take().unwrap().write_all(unterminated).unwrap();
        } else if args.contains(&"--password-stdin") {
            // The second line must neither reach the CLI nor trigger its interrupt
            // watcher. Leave the producer open until after the wrapper exits.
            let writer = child.stdin.as_mut().unwrap();
            writer.write_all(password).unwrap();
            writer.write_all(b"another line\n").unwrap();
        }
        timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                assert!(child.try_wait().unwrap().is_none(), "batch exited early");
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let docker_group = fs::read_to_string(ready.with_extension("group")).unwrap();
        assert_ne!(
            docker_group.trim(),
            child.id().to_string(),
            "the Docker transport must survive a terminal interrupt"
        );
        assert_eq!(fs::read(&ready).unwrap(), expected);
        running.push((child, ready.with_extension("done")));
    }
    // Unexpected loss of the host wrapper also closes the live stream.
    let (mut lost, done) = running.pop().unwrap();
    lost.kill().unwrap();
    lost.wait().unwrap();
    timeout(Duration::from_secs(5), async {
        while !done.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("CLI survived losing the wrapper");
    while let Some((mut child, done)) = running.pop() {
        // SAFETY: process_group(0) isolated this wrapper from the test runner.
        // Match a terminal's Ctrl+C, which targets the foreground process group.
        assert_eq!(
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGINT) },
            0
        );
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(done.exists(), "wrapper returned before CLI cleanup");
        assert!(running.iter().all(|(_, other)| !other.exists()));
    }
}

#[tokio::test]
async fn unfinished_stdin_cannot_hold_docker_or_start_a_partial_batch() {
    use tokio::io::AsyncWriteExt;
    use tokio::time::{sleep, timeout};

    for (mode, password) in ["docker-exit", "interrupt", "lost-wrapper"]
        .into_iter()
        .flat_map(|mode| [(mode, false), (mode, true)])
    {
        let temp = tempfile::tempdir().unwrap();
        let ready = temp.path().join("reading");
        let done = temp.path().join("finished");
        let started = temp.path().join("unexpected-login");
        // Flush a line immediately, then stay blocked on the open producer.
        // A real base64 encoder may buffer several kilobytes before writing.
        executable(
            &temp.path().join("base64"),
            "#!/bin/sh\necho encoder-ready\nexec cat\n",
        );
        executable(
            &temp.path().join("docker"),
            r#"#!/bin/sh
if [ "$1" = inspect ]; then echo running; exit; fi
while [ "$1" != test-container ]; do shift; done
shift
IFS= read -r marker
[ "$marker" = encoder-ready ] || exit 92
touch "$READY"
if [ "$MODE" = docker-exit ]; then exit 125; fi
export CROSSLANE_WRAPPER_BATCH_STDIN=1
/bin/bash -c "$3" "$4" touch "$STARTED"
result=$?
touch "$DONE"
exit "$result"
"#,
        );
        let mut child = tokio::process::Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/crosslane-docker"))
            .args(["account", "add-sso"])
            .args(if password {
                &["--email", "u@example.com", "--password-stdin"][..]
            } else {
                &["--batch", "-"][..]
            })
            .env("CROSSLANE_DOCKER_CONTAINER", "test-container")
            .env("MODE", mode)
            .env("READY", &ready)
            .env("DONE", &done)
            .env("STARTED", &started)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    temp.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Keep this handle open even when waiting for the wrapper to exit.
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"unfinished").await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                sleep(Duration::from_millis(10)).await;
            }
            match mode {
                "lost-wrapper" => child.start_kill().unwrap(),
                "interrupt" => {
                    // SAFETY: this test owns the unreaped child.
                    assert_eq!(
                        unsafe { libc::kill(child.id().unwrap() as libc::pid_t, libc::SIGINT) },
                        0
                    );
                }
                _ => {}
            }
            let status = child.wait().await.unwrap();
            if mode == "docker-exit" {
                assert_eq!(status.code(), Some(125));
            } else {
                if mode == "interrupt" {
                    assert_eq!(status.code(), Some(130));
                }
                while !done.exists() {
                    sleep(Duration::from_millis(10)).await;
                }
            }
            assert!(!started.exists(), "partial credentials reached the CLI");
        })
        .await
        .unwrap_or_else(|_| {
            panic!("blocked on unfinished stdin during {mode}, password={password}")
        });
    }
}

#[test]
fn batch_supervisor_respects_explicit_provider_and_host_defaults() {
    for (provider, options, supervised) in [
        ("kiro", &[][..], true),
        ("kiro", &["--provider=work-cp"][..], false),
        ("work-cp", &["--provider", "kiro"][..], true),
        ("work-cp", &[][..], false),
    ] {
        let mut args = vec!["account", "add", "--batch", "__HOST_BATCH__"];
        args.extend_from_slice(options);
        let (output, calls, _) = run_wrapper_scoped("running", &args, true, Some(provider));
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(calls.contains("crosslane-batch"), supervised, "{calls}");
        let mut args = vec![
            "account",
            "add",
            "--username",
            "u@example.com",
            "--password-stdin",
        ];
        args.extend_from_slice(options);
        let (output, calls, _) = run_wrapper_scoped("running", &args, true, Some(provider));
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(calls.contains("crosslane-batch"), supervised, "{calls}");
    }
}

#[test]
fn kiro_help_and_manual_login_do_not_capture_passwords() {
    for args in [
        &["account", "add", "-pkiro", "--auth", "device-flow"][..],
        &["account", "add-sso", "--password-stdin", "--help"][..],
    ] {
        let (output, calls, _) = run_wrapper("running", args);
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(!calls.contains("crosslane-batch"), "{calls}");
    }
}

#[test]
fn copilot_batch_files_are_streamed_from_the_host() {
    let (output, calls, stdin) = run_wrapper(
        "running",
        &[
            "account",
            "add",
            "--provider",
            "github-copilot",
            "--batch",
            "__HOST_BATCH__",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        calls.contains("exec -i -e CROSSLANE_WRAPPER_BATCH_STDIN=1"),
        "{calls}"
    );
    assert!(!calls.contains("alice@example.com,secret"));
    assert_eq!(stdin, "email,password\nalice@example.com,secret\n");
}

#[test]
fn provider_scope_does_not_break_host_batch_detection_at_any_depth() {
    for args in [
        &[
            "--provider",
            "work-cp",
            "account",
            "add",
            "--batch",
            "__HOST_BATCH__",
        ][..],
        &[
            "account",
            "--provider",
            "work-cp",
            "add",
            "--batch",
            "__HOST_BATCH__",
        ][..],
        &[
            "-p",
            "work-cp",
            "account",
            "add",
            "--batch",
            "__HOST_BATCH__",
        ][..],
        &["account", "-pwork-cp", "add", "--batch", "__HOST_BATCH__"][..],
        &[
            "--provider=work-cp",
            "account",
            "add",
            "--batch",
            "__HOST_BATCH__",
        ][..],
    ] {
        let (output, calls, stdin) = run_wrapper("running", args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(calls.contains("CROSSLANE_WRAPPER_BATCH_STDIN=1"), "{calls}");
        assert_eq!(stdin, "email,password\nalice@example.com,secret\n");
    }
}

#[test]
fn host_provider_default_is_forwarded_for_business_batch_and_offline_navigation() {
    for (state, args) in [
        ("running", &["account", "list"][..]),
        (
            "running",
            &["account", "add", "--batch", "__HOST_BATCH__"][..],
        ),
        ("exited", &["guide", "copilot"][..]),
    ] {
        let (output, calls, _) = run_wrapper_scoped(state, args, true, Some("work-cp"));
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(calls.contains("-e CROSSLANE_PROVIDER "), "{calls}");
    }
}

#[test]
fn sso_batch_help_does_not_inspect_the_host_path() {
    let (output, calls, stdin) =
        run_wrapper("running", &["account", "add-sso", "--batch", ".", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(calls.lines().any(|line| line.starts_with("exec -i ")));
    assert!(
        !calls.contains("CROSSLANE_WRAPPER_BATCH_STDIN=1"),
        "{calls}"
    );
    assert!(stdin.is_empty());
}

#[test]
fn lifecycle_help_is_navigation_even_when_the_daemon_is_stopped() {
    for args in [
        &["uninstall", "--help"][..],
        &["uninstall", "--yes", "--help"][..],
        &["restart", "--json", "--help"][..],
        &["stop", "--socket", "/tmp/admin.sock", "--help"][..],
        &["--json", "restart", "--help"][..],
        &["--socket", "/tmp/admin.sock", "stop", "--help"][..],
    ] {
        let (output, calls, _) = run_wrapper("exited", args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(
            calls.lines().any(|line| {
                line.starts_with("run ")
                    && line.contains("sha256:test-image")
                    && args.iter().all(|argument| line.contains(argument))
            }),
            "{args:?}: {calls}"
        );
        assert!(!calls.lines().any(|line| line.starts_with("stop ")));
        assert!(!calls.lines().any(|line| line.starts_with("rm ")));
        assert!(!calls.lines().any(|line| line.starts_with("restart ")));
    }
}

#[test]
fn lifecycle_help_has_a_safe_fallback_when_docker_is_unavailable() {
    for args in [
        &["restart", "--json", "--help"][..],
        &["stop", "--help"][..],
        &["uninstall", "--yes", "--help"][..],
        &["--json", "restart", "--help"][..],
        &["--socket", "/tmp/admin.sock", "stop", "--help"][..],
    ] {
        let output = run_without_docker(args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        let text = stdout(&output);
        assert!(text.contains("Usage: crosslane"), "{args:?}: {text}");
        assert!(text.contains("Docker 当前不可用"), "{args:?}: {text}");
    }

    let regular_help = run_without_docker(&["help"]);
    assert!(!regular_help.status.success());
    assert!(stderr(&regular_help).contains("docker command not found"));
}

#[test]
fn lifecycle_actions_accept_leading_global_options() {
    let (restart, calls, _) = run_wrapper("running", &["--json", "restart"]);
    assert!(restart.status.success(), "{}", stderr(&restart));
    assert!(
        calls.contains("restart --time 30 test-container"),
        "{calls}"
    );
    assert!(!calls.lines().any(|line| line.starts_with("exec ")));

    let (stop, calls, _) = run_wrapper("running", &["--socket", "/tmp/admin.sock", "stop"]);
    assert!(stop.status.success(), "{}", stderr(&stop));
    assert!(calls.contains("stop --time 30 test-container"), "{calls}");
    assert!(!calls.lines().any(|line| line.starts_with("exec ")));
}

#[test]
fn malformed_lifecycle_arguments_never_execute_an_action() {
    for args in [
        &["--socket", "--help", "restart"][..],
        &["restart", "unexpected", "--help"][..],
        &["--json", "--json", "restart"][..],
        &["restart", "--socket", "--json"][..],
        &["restart", "--socket", "one", "--socket", "two"][..],
        &["uninstall", "--backup-dir", "--yes", "-y"][..],
        &["uninstall", "--backup-dir", ""][..],
        &["uninstall", "--backup-dir=one", "--backup-dir=two"][..],
        &["uninstall", "-y", "--yes"][..],
        &["uninstall", "--keep-backup", "--delete-backup"][..],
    ] {
        let (output, calls, _) = run_wrapper("running", args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(calls.is_empty(), "{args:?}: {calls}");
    }
}
