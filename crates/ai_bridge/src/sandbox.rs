//! Owner-side renderer spawn contract (issue #136, ADR-0096).
//!
//! Every `tab_renderer` launch goes through
//! [`configure_renderer_command`]: the environment is scrubbed so no
//! owner credential, token, or `HOME` leaks into the untrusted
//! renderer, and the renderer is told the OS sandbox is required.
//! The renderer refuses to launch without it (fail-closed). The
//! sole exception is the explicit headed-proof mode (ADR-0122):
//! the shell, never page/renderer input, may declare
//! `headed-proof-exception`, which the renderer honours only for a
//! loopback fixture origin and only where no OS sandbox exists
//! (non-Linux); on Linux the real sandbox still applies. Keep the
//! variable names in sync with
//! `bins/tab_renderer/src/sandbox.rs`.

use std::ffi::OsString;
use std::path::Path;

/// The exact environment a renderer child receives. Pure builder so
/// the scrub contract is unit-testable without spawning.
pub fn renderer_env(
    ipc_addr: &str,
    tab_id: u64,
    shm_dir: &Path,
    allowed_origin: Option<&str>,
    extra_connect_ports: Option<&str>,
) -> Vec<(&'static str, OsString)> {
    renderer_env_with_sandbox_mode(
        ipc_addr,
        tab_id,
        shm_dir,
        allowed_origin,
        extra_connect_ports,
        false,
    )
}

/// Like [`renderer_env`], but `headed_proof_exception` declares
/// the ADR-0122 headed-proof-only sandbox exception. Only the
/// shell's explicit `--headed-proof` CLI mode may set this; the
/// environment is scrubbed (`env_clear`) so neither ambient
/// operator env nor page/renderer input can trigger it.
pub fn renderer_env_with_sandbox_mode(
    ipc_addr: &str,
    tab_id: u64,
    shm_dir: &Path,
    allowed_origin: Option<&str>,
    extra_connect_ports: Option<&str>,
    headed_proof_exception: bool,
) -> Vec<(&'static str, OsString)> {
    let mut env = vec![
        ("AI_BROWSER_IPC_ADDR", OsString::from(ipc_addr)),
        ("AI_BROWSER_TAB_ID", OsString::from(tab_id.to_string())),
        ("AI_BROWSER_SHM_DIR", shm_dir.as_os_str().to_os_string()),
        (
            "AI_BROWSER_SANDBOX",
            OsString::from(if headed_proof_exception {
                "headed-proof-exception"
            } else {
                "required"
            }),
        ),
    ];
    if let Some(origin) = allowed_origin {
        env.push(("AI_BROWSER_ALLOWED_ORIGIN", OsString::from(origin)));
    }
    if let Some(ports) = extra_connect_ports {
        env.push(("AI_BROWSER_CONNECT_PORTS", OsString::from(ports)));
    }
    env
}

/// Scrub and configure a renderer spawn command. Callers still set
/// `kill_on_drop` and spawn; nothing else may add environment.
pub fn configure_renderer_command(
    command: &mut tokio::process::Command,
    ipc_addr: &str,
    tab_id: u64,
    shm_dir: &Path,
    allowed_origin: Option<&str>,
    extra_connect_ports: Option<&str>,
) {
    configure_renderer_command_with_sandbox_mode(
        command,
        ipc_addr,
        tab_id,
        shm_dir,
        allowed_origin,
        extra_connect_ports,
        false,
    );
}

/// [`configure_renderer_command`] plus the ADR-0122
/// headed-proof exception declaration (see
/// [`renderer_env_with_sandbox_mode`]).
pub fn configure_renderer_command_with_sandbox_mode(
    command: &mut tokio::process::Command,
    ipc_addr: &str,
    tab_id: u64,
    shm_dir: &Path,
    allowed_origin: Option<&str>,
    extra_connect_ports: Option<&str>,
    headed_proof_exception: bool,
) {
    command.env_clear();
    for (key, value) in renderer_env_with_sandbox_mode(
        ipc_addr,
        tab_id,
        shm_dir,
        allowed_origin,
        extra_connect_ports,
        headed_proof_exception,
    ) {
        command.env(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_env_contains_only_sandbox_contract() {
        let env = renderer_env("127.0.0.1:1234", 7, Path::new("/tmp/shm"), None, None);
        let keys: Vec<&str> = env.iter().map(|(key, _)| *key).collect();
        assert_eq!(
            keys,
            [
                "AI_BROWSER_IPC_ADDR",
                "AI_BROWSER_TAB_ID",
                "AI_BROWSER_SHM_DIR",
                "AI_BROWSER_SANDBOX"
            ]
        );
        assert_eq!(env[3].1, "required");
        // No credential-shaped or home variables ride along.
        assert!(!keys.iter().any(|key| key.contains("HOME")
            || key.contains("TOKEN")
            || key.contains("KEY")
            || key.contains("SECRET")));
    }

    #[test]
    fn headed_proof_exception_only_when_explicitly_declared() {
        // Default spawn contract stays fail-closed `required`;
        // only the explicit headed-proof declaration changes
        // the value, and no other env rides along either way.
        let default = renderer_env("127.0.0.1:1234", 1, Path::new("/tmp/shm"), None, None);
        assert_eq!(default[3].1, "required");
        let proof = renderer_env_with_sandbox_mode(
            "127.0.0.1:1234",
            1,
            Path::new("/tmp/shm"),
            Some("http://127.0.0.1:9999"),
            None,
            true,
        );
        assert_eq!(proof[3].1, "headed-proof-exception");
        assert_eq!(proof.len(), 5);
    }

    #[test]
    fn renderer_env_allowed_origin_only_when_named() {
        let env = renderer_env(
            "127.0.0.1:1234",
            1,
            Path::new("/tmp/shm"),
            Some("http://127.0.0.1:9999"),
            None,
        );
        assert_eq!(env.len(), 5);
        assert_eq!(env[4].0, "AI_BROWSER_ALLOWED_ORIGIN");
    }
}
