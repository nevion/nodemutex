//! The memory gate is checked against the live machine.
//! Threshold 0 holds unless memory use rounds to 0.0%. Threshold 100 always grants.
//! `--nomem` grants even at threshold 0.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nodemutex")
}

fn endpoint(name: &str) -> String {
    if cfg!(windows) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("127.0.0.1:{port}")
    } else {
        std::path::Path::new("/tmp")
            .join(format!("nm-{}-{name}.sock", std::process::id()))
            .display()
            .to_string()
    }
}

fn with_endpoint(cmd: &mut Command, endpoint: &str) {
    cmd.env_remove("NODEMUTEX_MEM_THRESHOLD");
    if cfg!(windows) {
        cmd.env("NODEMUTEX_ADDR", endpoint);
        cmd.env_remove("NODEMUTEX_SOCK");
    } else {
        cmd.env("NODEMUTEX_SOCK", endpoint);
        cmd.env_remove("NODEMUTEX_ADDR");
    }
}

fn success_command() -> Vec<&'static str> {
    if cfg!(windows) {
        vec!["cmd", "/C", "exit", "0"]
    } else {
        vec!["true"]
    }
}

struct Server {
    child: Child,
    log: Arc<Mutex<String>>,
    endpoint: String,
}

impl Server {
    fn start(name: &str, threshold: &str) -> Self {
        let endpoint = endpoint(name);
        let mut cmd = Command::new(bin());
        cmd.args(["server", "--mem-threshold", threshold])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        with_endpoint(&mut cmd, &endpoint);
        let mut child = cmd.spawn().expect("spawn server");
        let log = spawn_reader(child.stderr.take().unwrap());
        let server = Self {
            child,
            log,
            endpoint,
        };
        assert!(
            wait_for(&server.log, "listening", Duration::from_secs(5)),
            "server did not start:\n{}",
            server.log.lock().unwrap()
        );
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.endpoint);
    }
}

fn spawn_reader(stream: impl Read + Send + 'static) -> Arc<Mutex<String>> {
    let log = Arc::new(Mutex::new(String::new()));
    let out = Arc::clone(&log);
    std::thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let mut guard = out.lock().unwrap();
            guard.push_str(&line);
            guard.push('\n');
        }
    });
    log
}

fn wait_for(log: &Mutex<String>, needle: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if log.lock().unwrap().contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    false
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn spawn_job(endpoint: &str, nomem: bool) -> (Child, Arc<Mutex<String>>) {
    let mut cmd = Command::new(bin());
    if nomem {
        cmd.arg("--nomem");
    }
    cmd.arg("--").args(success_command());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    with_endpoint(&mut cmd, endpoint);
    let mut child = cmd.spawn().expect("spawn job");
    let log = spawn_reader(child.stderr.take().unwrap());
    (child, log)
}

fn status(endpoint: &str) -> String {
    let mut cmd = Command::new(bin());
    cmd.arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    with_endpoint(&mut cmd, endpoint);
    let output = cmd.output().expect("status");
    assert!(
        output.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn status_reports_memory_and_threshold() {
    let server = Server::start("status", "80");
    let text = status(&server.endpoint);
    assert!(
        text.contains("(no active resources)") || text.contains("holders:"),
        "{text}"
    );
    assert!(text.contains("memory:"), "{text}");
    assert!(
        text.contains("threshold 80%"),
        "status did not report the server threshold:\n{text}"
    );
    assert!(
        !text.contains("memory: unknown"),
        "memory sample failed:\n{text}"
    );
}

#[test]
fn nomem_runs_when_threshold_blocks_everyone_else() {
    let server = Server::start("nomem", "0");
    let text = status(&server.endpoint);
    if text.contains("0.0% used") {
        eprintln!("memory use rounded to 0; threshold 0 cannot block");
        return;
    }
    assert!(!text.contains("memory: unknown"), "{text}");

    let (mut child, log) = spawn_job(&server.endpoint, true);
    let finished = wait_exit(&mut child, Duration::from_secs(8));
    assert!(
        finished.is_some_and(|status| status.success()),
        "nomem job did not run:\nclient:\n{}\nserver:\n{}",
        log.lock().unwrap(),
        server.log.lock().unwrap()
    );
}

#[test]
fn threshold_zero_holds_until_nomem() {
    let server = Server::start("hold", "0");
    let text = status(&server.endpoint);
    if text.contains("0.0% used") {
        eprintln!("memory use rounded to 0; threshold 0 cannot block");
        return;
    }
    assert!(!text.contains("memory: unknown"), "{text}");

    let (mut child, client_log) = spawn_job(&server.endpoint, false);
    assert!(
        wait_for(&server.log, "holding", Duration::from_secs(5)),
        "server did not hold the job:\n{}\nclient:\n{}",
        server.log.lock().unwrap(),
        client_log.lock().unwrap()
    );
    assert!(
        wait_for(&client_log, "threshold 0%", Duration::from_secs(5)),
        "client did not report the memory wait:\n{}",
        client_log.lock().unwrap()
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "job ran while memory was above the threshold"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn client_threshold_overrides_a_server_that_would_grant() {
    let server = Server::start("override", "100");
    let text = status(&server.endpoint);
    if text.contains("0.0% used") {
        eprintln!("memory use rounded to 0; a client threshold of 0 cannot block");
        return;
    }
    assert!(!text.contains("memory: unknown"), "{text}");

    let mut cmd = Command::new(bin());
    cmd.args(["--mem-threshold", "0", "--"])
        .args(success_command())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    with_endpoint(&mut cmd, &server.endpoint);
    let mut child = cmd.spawn().expect("spawn job");
    let client_log = spawn_reader(child.stderr.take().unwrap());

    assert!(
        wait_for(&server.log, "holding", Duration::from_secs(5)),
        "server ignored the job threshold:\n{}\nclient:\n{}",
        server.log.lock().unwrap(),
        client_log.lock().unwrap()
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "job ran despite --mem-threshold 0"
    );
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn threshold_100_grants_without_nomem() {
    let server = Server::start("open", "100");
    let (mut child, log) = spawn_job(&server.endpoint, false);
    let finished = wait_exit(&mut child, Duration::from_secs(8));
    assert!(
        finished.is_some_and(|status| status.success()),
        "job was not granted at threshold 100:\nclient:\n{}\nserver:\n{}",
        log.lock().unwrap(),
        server.log.lock().unwrap()
    );
}
