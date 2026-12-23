//! Launch contract (issue #136, ADR-0096): the real renderer binary
//! refuses to start without the required OS sandbox (fail-closed,
//! no IPC connection), and connects when the owner requires it
//! (positive control). Monotonic deadlines + guaranteed child
//! cleanup (Dot #165 P3): sandbox startup cost varies by host.

use std::io::Read;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn wait_for_refusal(mut child: ChildGuard) -> String {
    let limit = deadline();
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < limit, "renderer did not exit in 30s");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(!status.success(), "renderer launch must fail");
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    stderr
}

#[test]
fn renderer_without_sandbox_requirement_refuses_launch() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let shm_dir =
        std::env::temp_dir().join(format!("ai_browser_sandbox_refusal_{}", std::process::id()));
    let child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_tab_renderer"))
            .env_clear()
            .env("AI_BROWSER_IPC_ADDR", addr.to_string())
            .env("AI_BROWSER_TAB_ID", "1")
            .env("AI_BROWSER_SHM_DIR", &shm_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn renderer"),
    );
    let stderr = wait_for_refusal(child);
    assert!(
        stderr.contains("refusing unsandboxed launch"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        listener.accept().is_err(),
        "refused renderer must not connect to IPC"
    );
}

fn assert_bad_network_profile_refused(var: &str, value: &str, refusal: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let shm_dir = std::env::temp_dir().join(format!(
        "ai_browser_sandbox_bad_profile_{}_{}_{var}",
        std::process::id(),
        addr.port(),
    ));
    let assert_shm_absent = |phase: &str| {
        let result = std::fs::symlink_metadata(&shm_dir);
        assert!(
            matches!(&result, Err(err) if err.kind() == std::io::ErrorKind::NotFound),
            "shm path {shm_dir:?} must be absent {phase}: {result:?}"
        );
    };
    assert_shm_absent("before launch");
    let child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_tab_renderer"))
            .env_clear()
            .env("AI_BROWSER_IPC_ADDR", addr.to_string())
            .env("AI_BROWSER_TAB_ID", "1")
            .env("AI_BROWSER_SHM_DIR", &shm_dir)
            .env("AI_BROWSER_SANDBOX", "required")
            .env(var, value)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn renderer"),
    );
    let stderr = wait_for_refusal(child);
    // Profile parsing precedes even the unsupported-platform refusal.
    assert!(stderr.contains(refusal), "unexpected stderr: {stderr}");
    assert_eq!(
        listener
            .accept()
            .expect_err("refused renderer must not connect to IPC")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_shm_absent("after refusal");
}

#[test]
fn renderer_with_malformed_origin_refuses_before_side_effects() {
    assert_bad_network_profile_refused(
        "AI_BROWSER_ALLOWED_ORIGIN",
        "http://127.0.0.1:/",
        "renderer sandbox refused launch: malformed AI_BROWSER_ALLOWED_ORIGIN",
    );
}

#[test]
fn renderer_with_malformed_connect_ports_refuses_before_side_effects() {
    assert_bad_network_profile_refused(
        "AI_BROWSER_CONNECT_PORTS",
        ",",
        "renderer sandbox refused launch: bad port or range in AI_BROWSER_CONNECT_PORTS",
    );
}

#[test]
fn renderer_with_sandbox_requirement_connects_to_owner() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shm_dir =
        std::env::temp_dir().join(format!("ai_browser_sandbox_connect_{}", std::process::id()));
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_tab_renderer"))
            .env_clear()
            .env("AI_BROWSER_IPC_ADDR", addr.to_string())
            .env("AI_BROWSER_TAB_ID", "1")
            .env("AI_BROWSER_SHM_DIR", &shm_dir)
            .env("AI_BROWSER_SANDBOX", "required")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn renderer"),
    );
    listener.set_nonblocking(true).expect("nonblocking");
    let limit = deadline();
    loop {
        match listener.accept() {
            Ok(_) => break,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.0.try_wait().expect("try_wait") {
                    panic!("sandboxed renderer exited before connect: {status}");
                }
                assert!(Instant::now() < limit, "renderer did not connect in 30s");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("accept: {err}"),
        }
    }
}
