#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gait_auth::SubscriptionCredential;
use gait_auth::signin::{SignInSecret, SignInTokens};
use serial_test::serial;

fn remove_inherited_env(command: &mut Command) {
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "HTTP_PROXY",
        "http_proxy",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    ] {
        command.env_remove(variable);
    }
}

struct Proxy {
    port: u16,
    arrived: Receiver<()>,
    release: Sender<()>,
    connections: Arc<AtomicUsize>,
}

impl Proxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived_tx, arrived) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { continue };
                let connection = count.fetch_add(1, Ordering::SeqCst) + 1;
                if connection == 1 {
                    let arrived_tx = arrived_tx.clone();
                    let release_rx = Arc::clone(&release_rx);
                    thread::spawn(move || {
                        let mut stream = stream;
                        let mut request = Vec::new();
                        let mut buf = [0u8; 4096];
                        loop {
                            let n = stream.read(&mut buf).unwrap();
                            if n == 0 {
                                return;
                            }
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let first = String::from_utf8_lossy(&request)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        assert!(first.starts_with("CONNECT auth.openai.com:443"));
                        arrived_tx.send(()).unwrap();
                        let _ = release_rx.lock().unwrap().recv();
                        let _ = stream.shutdown(Shutdown::Both);
                    });
                } else {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
        });
        Self {
            port,
            arrived,
            release,
            connections,
        }
    }
}

fn git_repo(path: &Path, home: &Path) {
    fs::create_dir_all(path).unwrap();
    let mut init = Command::new("git");
    remove_inherited_env(&mut init);
    let init_status = init
        .args(["init", "-q"])
        .current_dir(path)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .status()
        .unwrap();
    assert!(init_status.success(), "git init failed: {init_status}");
    let mut commit = Command::new("git");
    remove_inherited_env(&mut commit);
    let commit_status = commit
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ])
        .current_dir(path)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .status()
        .unwrap();
    assert!(
        commit_status.success(),
        "git commit failed: {commit_status}"
    );
}

struct Run {
    _tmp: tempfile::TempDir,
    gait_dir: PathBuf,
    repo: PathBuf,
    child: Child,
    stderr: PathBuf,
    proxy: Proxy,
}

impl Run {
    fn start() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let gait_home = tmp.path().join("gait-home");
        let gait_dir = tmp.path().join("gait");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&gait_home).unwrap();
        fs::create_dir_all(&gait_dir).unwrap();
        fs::set_permissions(&gait_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&gait_dir, fs::Permissions::from_mode(0o700)).unwrap();
        git_repo(&gait_dir, &home);
        git_repo(&repo, &home);
        fs::write(
            repo.join(".gaitref"),
            format!("gaitdir: {}\n", gait_dir.display()),
        )
        .unwrap();
        fs::create_dir_all(gait_dir.join("inferences/signin")).unwrap();
        fs::write(
            gait_dir.join("inferences/signin/inference.textproto"),
            "model: \"openai-signin/gpt-test\"\ncompaction_threshold_tokens: 128000\n",
        )
        .unwrap();
        fs::write(gait_dir.join("gait.jsonc"), r#"{ "inference": "signin" }"#).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let secret = SignInSecret {
            client_id: Some("test-client".into()),
            host_id: "test-host".into(),
            subject: Some("test-subject".into()),
            tokens: Some(SignInTokens {
                access_token: "test-access".into(),
                refresh_token: "test-refresh".into(),
                id_token: "test-id".into(),
                scopes: vec!["openid".into()],
                expires_at_unix_s: now + 10,
                earliest_refresh_at_unix_s: None,
            }),
        };
        let credential = SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(now + 10),
            account_label: None,
            secret: serde_json::to_value(secret).unwrap(),
        };
        gait_state::auth::write_subscription_credential_to(
            &gait_home.join("auth.json"),
            "openai-signin",
            &credential,
        )
        .unwrap();
        let proxy = Proxy::start();
        let stderr = tmp.path().join("stderr");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gait-acp"));
        remove_inherited_env(&mut command);
        command
            .env("HOME", &home)
            .env("GAIT_HOME", &gait_home)
            .env("HTTPS_PROXY", format!("http://127.0.0.1:{}", proxy.port))
            .env("https_proxy", format!("http://127.0.0.1:{}", proxy.port))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .env_remove("GAIT_DIR")
            .env_remove("GAIT_IDENTITY_DIR")
            .env_remove("GAIT_BRAIN_EXE")
            .env_remove("GAIT_PROCESS_EXE");
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            _tmp: tmp,
            gait_dir,
            repo,
            child,
            stderr,
            proxy,
        }
    }

    fn finish(mut self, session_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "gait-acp did not exit; stderr: {}",
                fs::read_to_string(&self.stderr).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(100));
        };
        let mut log = None;
        let mut stack = vec![self.gait_dir.clone()];
        while let Some(path) = stack.pop() {
            for entry in fs::read_dir(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())) {
                let path = entry.unwrap().path();
                if path.file_name().is_some_and(|n| n == "log.jsonl") {
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    if path.to_string_lossy().contains(session_id) || text.contains(session_id) {
                        log = Some(text);
                        break;
                    }
                }
                if path.is_dir() {
                    stack.push(path);
                }
            }
            if log.is_some() {
                break;
            }
        }
        let stderr = fs::read_to_string(&self.stderr).unwrap();
        let log =
            log.unwrap_or_else(|| panic!("no log for session {session_id}; stderr: {stderr}"));
        let context = format!("stderr:\n{stderr}\nlog:\n{log}");
        assert_eq!(status.code(), Some(0), "{context}");
        assert!(log.contains("cancellationSignal"), "{context}");
        assert!(log.contains("runCancelled"), "{context}");
        assert!(!log.contains("runFailed"), "{context}");
        assert_eq!(
            self.proxy.connections.load(Ordering::SeqCst),
            1,
            "{context}"
        );
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

fn start_a_sign_in_refresh(run: &mut Run) -> (String, ChildStdin) {
    let mut stdin = run.child.stdin.take().unwrap();
    let stdout = run.child.stdout.take().unwrap();
    let (line_tx, line_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = line_tx.send(line);
        }
    });
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":1,"clientCapabilities":{{}}}}}}"#).unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"session/new","params":{{"cwd":"{}","mcpServers":[]}}}}"#, run.repo.display()).unwrap();
    stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let session_id = loop {
        assert!(
            Instant::now() < deadline,
            "session/new did not complete; stderr: {}",
            fs::read_to_string(&run.stderr).unwrap_or_default()
        );
        let line = match line_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!(
                    "ACP stdout closed before session/new completed; stderr: {}",
                    fs::read_to_string(&run.stderr).unwrap_or_default()
                );
            }
        };
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value.get("id") == Some(&serde_json::json!(1)) {
            break value["result"]["sessionId"].as_str().unwrap().to_owned();
        }
    };
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{{"sessionId":"{}","prompt":[{{"type":"text","text":"hi"}}]}}}}"#, session_id).unwrap();
    stdin.flush().unwrap();
    assert!(
        run.proxy
            .arrived
            .recv_timeout(Duration::from_secs(60))
            .is_ok(),
        "refresh request did not arrive; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    (session_id, stdin)
}

#[test]
#[serial]
fn a_signal_during_a_sign_in_refresh_waits_for_it() {
    let mut run = Run::start();
    let (session_id, stdin) = start_a_sign_in_refresh(&mut run);
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(2));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited while the refresh request was in flight; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    run.proxy.release.send(()).unwrap();
    drop(stdin);
    run.finish(&session_id);
}

#[test]
#[serial]
fn the_settle_limit_does_not_drop_a_sign_in_refresh() {
    let mut run = Run::start();
    let (session_id, mut stdin) = start_a_sign_in_refresh(&mut run);
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":3,"method":"session/close","params":{{"sessionId":"{}"}}}}"#,
        session_id
    )
    .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(500));
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(12));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited at its settle limit while the refresh request was in flight"
    );
    run.proxy.release.send(()).unwrap();
    drop(stdin);
    run.finish(&session_id);
}
