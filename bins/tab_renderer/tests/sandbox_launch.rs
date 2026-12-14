//! Launch contract (issue #136, ADR-0096): the real renderer binary
//! refuses to start without the required OS sandbox (fail-closed,
//! no IPC connection), and connects when the owner requires it
//! (positive control).

use std::io::Read;
use std::net::TcpListener;
use std::process::{Command, Stdio};

fn wait_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
    // Bounded poll: refusal is immediate; a hang is a failure.
    for _ in 0..100_000 {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        std::thread::yield_now();
    }
    let _ = child.kill();
    panic!("renderer did not exit");
}

#[test]
fn renderer_without_sandbox_requirement_refuses_launch() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let shm_dir =
        std::env::temp_dir().join(format!("ai_browser_sandbox_refusal_{}", std::process::id()));
    let mut child = Command::new(env!("CARGO_BIN_EXE_tab_renderer"))
        .env_clear()
        .env("AI_BROWSER_IPC_ADDR", addr.to_string())
        .env("AI_BROWSER_TAB_ID", "1")
        .env("AI_BROWSER_SHM_DIR", &shm_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn renderer");
    let status = wait_exit(&mut child);
    assert!(!status.success(), "unsandboxed launch must fail");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(
        stderr.contains("refusing unsandboxed launch"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        listener.accept().is_err(),
        "refused renderer must not connect to IPC"
    );
}

#[test]
fn renderer_with_sandbox_requirement_connects_to_owner() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shm_dir =
        std::env::temp_dir().join(format!("ai_browser_sandbox_connect_{}", std::process::id()));
    let mut command = Command::new(env!("CARGO_BIN_EXE_tab_renderer"));
    // Same scrubbed contract the owner spawn sites use, via std
    // Command mirroring ai_bridge::sandbox::renderer_env.
    command
        .env_clear()
        .env("AI_BROWSER_IPC_ADDR", addr.to_string())
        .env("AI_BROWSER_TAB_ID", "1")
        .env("AI_BROWSER_SHM_DIR", &shm_dir)
        .env("AI_BROWSER_SANDBOX", "required")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn renderer");
    listener.set_nonblocking(true).expect("nonblocking");
    let mut accepted = None;
    for _ in 0..10_000 {
        match listener.accept() {
            Ok(pair) => {
                accepted = Some(pair);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait().expect("try_wait") {
                    panic!("sandboxed renderer exited before connect: {status}");
                }
                std::thread::yield_now();
            }
            Err(err) => panic!("accept: {err}"),
        }
    }
    assert!(accepted.is_some(), "sandboxed renderer did not connect");
    child.kill().expect("kill renderer");
    let _ = child.wait();
}
