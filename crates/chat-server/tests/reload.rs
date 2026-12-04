//! End-to-end local signal handling. Uses only synthetic credentials.
#![cfg(unix)]
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::os::unix::fs::PermissionsExt;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn wait_log(receiver: &mpsc::Receiver<String>, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let line = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("server log timed out");
        if line.contains(expected) {
            return;
        }
    }
}

#[test]
#[ignore = "requires CHAT_TEST_DATABASE_URL pointing to a disposable database"]
fn sighup_rejects_invalid_policy_and_accepts_valid_policy() {
    let database = std::env::var("CHAT_TEST_DATABASE_URL").expect("disposable database required");
    let directory = tempfile::tempdir().unwrap();
    let catalog = directory.path().join("models.toml");
    let policy = directory.path().join("routes.toml");
    let key_file = directory.path().join("openai.key");
    std::fs::write(&key_file, "first-test-key\n").unwrap();
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let valid_policy = include_str!("../../../config/gateway-routes.example.toml").replace(
        "key_env = \"CHAT_OPENAI_KEY\"",
        &format!("key_file = {:?}", key_file.to_str().unwrap()),
    );
    std::fs::write(
        &catalog,
        include_str!("../../../config/models.example.toml"),
    )
    .unwrap();
    std::fs::write(&policy, &valid_policy).unwrap();
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let child = Command::new(env!("CARGO_BIN_EXE_chat-server"))
        .arg("serve")
        .env("CHAT_DEV_MODE", "1")
        .env("CHAT_DATABASE_URL", database)
        .env("CHAT_TOTP_KEY_BASE64", STANDARD.encode([1; 32]))
        .env("CHAT_DATA_KEY_BASE64", STANDARD.encode([2; 32]))
        .env("CHAT_PORT", port.to_string())
        .env("CHAT_GATEWAY_ENABLED", "1")
        .env("CHAT_MODELS_PATH", &catalog)
        .env("CHAT_GATEWAY_ROUTES_PATH", &policy)
        .env("CHAT_OPENAI_KEY", "test-key")
        .env("CHAT_DEEPSEEK_KEY", "test-key")
        .env_remove("CHAT_DEV_PASSKEYS")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut process = Process(child);
    let stderr = process.0.stderr.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    wait_log(&receiver, "development server listening");
    std::fs::write(&policy, "invalid = [").unwrap();
    assert!(
        Command::new("kill")
            .arg("-HUP")
            .arg(process.0.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    wait_log(
        &receiver,
        "reload rejected; previous configuration retained",
    );
    assert!(process.0.try_wait().unwrap().is_none());
    std::fs::write(&policy, &valid_policy).unwrap();
    assert!(
        Command::new("kill")
            .arg("-HUP")
            .arg(process.0.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    wait_log(&receiver, "configuration reloaded");
    assert!(process.0.try_wait().unwrap().is_none());
    // Rotation is validated before replacement; a bad file leaves the old key active.
    std::fs::write(&key_file, "\n").unwrap();
    assert!(
        Command::new("kill")
            .arg("-HUP")
            .arg(process.0.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    wait_log(
        &receiver,
        "reload rejected; previous configuration retained",
    );
    std::fs::write(&key_file, "rotated-test-key\n").unwrap();
    assert!(
        Command::new("kill")
            .arg("-HUP")
            .arg(process.0.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    wait_log(&receiver, "configuration reloaded");
    assert!(process.0.try_wait().unwrap().is_none());
}
