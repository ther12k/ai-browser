//! Owner-side renderer spawn contract (issue #136, ADR-0096).
//!
//! Every `tab_renderer` launch goes through
//! [`configure_renderer_command`]: the environment is scrubbed so no
//! owner credential, token, or `HOME` leaks into the untrusted
//! renderer, and the renderer is told the OS sandbox is required.
//! The renderer refuses to launch without it (fail-closed) in
//! every shipped mode, including `--headed-proof` (ADR-0123,
//! superseding ADR-0122). Only a test-only build compiled with
//! `isolated-headed-proof-test-only` may declare
//! `isolated-headed-proof-test-only`, and only from explicit
//! `--headed-proof` mode for a loopback fixture inside a
//! disposable isolated environment; that build is never the
//! shipped artifact. Keep the variable names in sync with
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
    renderer_env_with_isolated_test_only_proof(
        ipc_addr,
        tab_id,
        shm_dir,
        allowed_origin,
        extra_connect_ports,
        false,
    )
}

/// Like [`renderer_env`], but `isolated_test_only_proof` asks
/// for the ADR-0123 isolated test-only declaration. The
/// declaration is emitted only when this crate was compiled
/// with `isolated-headed-proof-test-only`; a shipped build
/// always emits `required`, even in `--headed-proof` mode.
/// The environment is scrubbed (`env_clear`) so neither
/// ambient operator env nor page/renderer input can set it.
pub fn renderer_env_with_isolated_test_only_proof(
    ipc_addr: &str,
    tab_id: u64,
    shm_dir: &Path,
    allowed_origin: Option<&str>,
    extra_connect_ports: Option<&str>,
    isolated_test_only_proof: bool,
) -> Vec<(&'static str, OsString)> {
    let mut env = vec![
        ("AI_BROWSER_IPC_ADDR", OsString::from(ipc_addr)),
        ("AI_BROWSER_TAB_ID", OsString::from(tab_id.to_string())),
        ("AI_BROWSER_SHM_DIR", shm_dir.as_os_str().to_os_string()),
        (
            "AI_BROWSER_SANDBOX",
            OsString::from(
                if isolated_test_only_proof && cfg!(feature = "isolated-headed-proof-test-only") {
                    "isolated-headed-proof-test-only"
                } else {
                    "required"
                },
            ),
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
    configure_renderer_command_with_isolated_test_only_proof(
        command,
        ipc_addr,
        tab_id,
        shm_dir,
        allowed_origin,
        extra_connect_ports,
        false,
    );
}

/// [`configure_renderer_command`] plus the ADR-0123 isolated
/// test-only declaration (see
/// [`renderer_env_with_isolated_test_only_proof`]).
pub fn configure_renderer_command_with_isolated_test_only_proof(
    command: &mut tokio::process::Command,
    ipc_addr: &str,
    tab_id: u64,
    shm_dir: &Path,
    allowed_origin: Option<&str>,
    extra_connect_ports: Option<&str>,
    isolated_test_only_proof: bool,
) {
    command.env_clear();
    for (key, value) in renderer_env_with_isolated_test_only_proof(
        ipc_addr,
        tab_id,
        shm_dir,
        allowed_origin,
        extra_connect_ports,
        isolated_test_only_proof,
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
    fn isolated_test_only_declaration_requires_test_only_build() {
        // Shipped spawn contract stays fail-closed `required`
        // even when headed proof asks; only a test-only build
        // changes the value, and no other env rides along.
        let default = renderer_env("127.0.0.1:1234", 1, Path::new("/tmp/shm"), None, None);
        assert_eq!(default[3].1, "required");
        let proof = renderer_env_with_isolated_test_only_proof(
            "127.0.0.1:1234",
            1,
            Path::new("/tmp/shm"),
            Some("http://127.0.0.1:9999"),
            None,
            true,
        );
        assert_eq!(
            proof[3].1,
            if cfg!(feature = "isolated-headed-proof-test-only") {
                "isolated-headed-proof-test-only"
            } else {
                "required"
            }
        );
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
