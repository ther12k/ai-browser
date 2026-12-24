//! Renderer OS sandbox (issue #136 remains open, ADR-0096):
//! partial-hardening evidence, not S1 endpoint-confinement proof.
//!
//! The renderer runs untrusted page content (Boa JS, DOM, layout) and,
//! as a scoped temporary exception, non-credential network fetches.
//! Custody (keys, cookie jars, persistent storage) stays owner-side
//! per ADR-0095; this module proves the renderer process itself is
//! confined by the OS, not merely separated by process boundary.
//!
//! Applied synchronously in `main` BEFORE the Tokio runtime exists:
//! Landlock restricts the calling thread and is inherited by threads
//! created afterwards, so applying it after `#[tokio::main]` spawned
//! workers would leave those workers unconfined. Seccomp is installed
//! with TSYNC for the same reason.
//!
//! Fail-closed: any unavailable protection (non-Linux, Landlock ABI
//! < 4, unknown architecture, syscall failure) refuses launch in
//! every shipped mode, including `--headed-proof` (ADR-0123,
//! superseding ADR-0122). Spawn sites set
//! `AI_BROWSER_SANDBOX=required` and scrub the environment.
//! Only a test-only build compiled with
//! `isolated-headed-proof-test-only` may honour
//! `AI_BROWSER_SANDBOX=isolated-headed-proof-test-only`, only
//! with a loopback fixture origin and only on non-Linux inside
//! a disposable isolated environment; it is recorded as
//! `isolated_test_only_no_os_sandbox` and never proves
//! sandbox/S1 confinement. That build is never shipped. On
//! Linux the real sandbox still applies. Page/renderer input
//! cannot set the scrubbed env.

use std::path::Path;

/// Environment contract between spawn sites (owner) and renderer.
/// Spawn sites set exactly these variables after `env_clear()`.
pub const ENV_SANDBOX: &str = "AI_BROWSER_SANDBOX";
/// Owner-declared extra TCP connect ports (comma list / `a-b`
/// ranges), e.g. corpus fixture origin or Tier3 fixture servers.
/// Production GUI/headless declare none: connect is 80/443/IPC only.
pub const ENV_CONNECT_PORTS: &str = "AI_BROWSER_CONNECT_PORTS";
pub const SANDBOX_REQUIRED: &str = "required";
/// ADR-0123 isolated test-only declaration. A shipped build
/// refuses it; only the test-only feature build may honour it
/// for a loopback fixture. See `decide_launch`.
pub const SANDBOX_ISOLATED_TEST_ONLY: &str = "isolated-headed-proof-test-only";
/// Evidence label when a test-only build launched without an
/// OS sandbox inside a disposable isolated environment.
/// Proof must never claim sandboxed confinement here.
pub const MODE_ISOLATED_TEST_ONLY_NO_OS_SANDBOX: &str = "isolated_test_only_no_os_sandbox";
/// Evidence label when the real OS sandbox was applied.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const MODE_OS_SANDBOX: &str = "os_sandbox";

/// What confinement was established, for startup logging/evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxReport {
    /// `os_sandbox` or `isolated_test_only_no_os_sandbox`.
    pub mode: &'static str,
    pub landlock_abi: i32,
    /// Human-readable TCP connect allowlist for startup logging.
    pub connect_ports: String,
    pub capabilities_zero: bool,
    pub euid: u32,
    pub bounding_set_dropped: bool,
}

/// Launch decision, pure for tests. `declared` is the scrubbed
/// spawn-env value, `allowed_origin` the owner-declared origin,
/// `is_linux` whether an OS sandbox implementation exists, and
/// `isolated_test_only_build` whether this binary was compiled
/// with the non-shipped test-only feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchDecision {
    /// Apply the real OS sandbox (refuse if unavailable).
    ApplyOsSandbox,
    /// ADR-0123: test-only build on non-Linux with a loopback
    /// fixture inside a disposable isolated environment;
    /// launch without OS sandbox, recorded as such.
    IsolatedTestOnlyNoOsSandbox,
    /// Refuse launch (fail-closed default).
    Refuse,
}

pub fn decide_launch(
    declared: Option<&str>,
    allowed_origin: Option<&str>,
    is_linux: bool,
    isolated_test_only_build: bool,
) -> LaunchDecision {
    match declared {
        Some(SANDBOX_REQUIRED) => LaunchDecision::ApplyOsSandbox,
        Some(SANDBOX_ISOLATED_TEST_ONLY) => {
            // Shipped builds refuse this declaration in every
            // mode. A test-only build is additionally bound to
            // the synthetic loopback fixture: any other (or
            // missing) origin refuses, so it cannot become a
            // general unsandboxed mode.
            if !isolated_test_only_build || !allowed_origin.is_some_and(is_loopback_http_origin) {
                return LaunchDecision::Refuse;
            }
            if is_linux {
                // Linux unchanged: a real sandbox exists, so
                // the test-only declaration waives nothing.
                LaunchDecision::ApplyOsSandbox
            } else {
                LaunchDecision::IsolatedTestOnlyNoOsSandbox
            }
        }
        _ => LaunchDecision::Refuse,
    }
}

/// Exact loopback HTTP origin: `http://127.0.0.1:<port>`,
/// `http://localhost:<port>`, or `http://[::1]:<port>`, with
/// no userinfo, path, query, or fragment.
fn is_loopback_http_origin(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };
    if authority.is_empty() || authority.contains(['/', '?', '#', '@']) {
        return false;
    }
    let (host, port) = if let Some(port) = authority.strip_prefix("[::1]:") {
        ("[::1]", port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, port)
    } else {
        return false;
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

/// Refuse launch unless the owner explicitly required the
/// sandbox, then apply it. The ADR-0123 test-only declaration
/// is honoured only by a test-only build. `ipc_addr` is
/// `host:port`; its port joins 80/443 as the only TCP connect
/// destinations Landlock permits.
pub fn require_and_apply(shm_dir: &Path, ipc_addr: &str) -> Result<SandboxReport, String> {
    let declared = std::env::var(ENV_SANDBOX).ok();
    let allowed_origin = std::env::var("AI_BROWSER_ALLOWED_ORIGIN").ok();
    match decide_launch(
        declared.as_deref(),
        allowed_origin.as_deref(),
        cfg!(target_os = "linux"),
        cfg!(feature = "isolated-headed-proof-test-only"),
    ) {
        LaunchDecision::ApplyOsSandbox => apply(shm_dir, ipc_addr),
        LaunchDecision::IsolatedTestOnlyNoOsSandbox => {
            extra_connect_ports()?;
            Ok(SandboxReport {
                mode: MODE_ISOLATED_TEST_ONLY_NO_OS_SANDBOX,
                landlock_abi: 0,
                connect_ports: "isolated test-only loopback fixture only".to_string(),
                capabilities_zero: false,
                euid: 0,
                bounding_set_dropped: false,
            })
        }
        LaunchDecision::Refuse => Err(format!(
            "{ENV_SANDBOX}={SANDBOX_REQUIRED} is mandatory; refusing unsandboxed launch"
        )),
    }
}

fn nonzero_port(value: &str) -> Option<u16> {
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok().filter(|&port| port != 0)
}

fn declared_origin_port(origin: &str) -> Result<Option<u16>, String> {
    let invalid = || "malformed AI_BROWSER_ALLOWED_ORIGIN".to_string();
    let (_, rest) = origin.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || origin.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }
    // Use the same URL grammar as the restricted client, but reject
    // malformed syntax that the URL parser would otherwise recover from.
    let violation = std::cell::Cell::new(false);
    let parsed = url::Url::options()
        .syntax_violation_callback(Some(&|_| violation.set(true)))
        .parse(origin)
        .map_err(|_| invalid())?;
    if violation.get()
        || !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
    {
        return Err(invalid());
    }

    // Url drops explicit default ports and accepts an empty port. Read
    // the validated raw authority, skipping any bracketed IPv6 literal.
    let suffix = authority
        .rsplit_once(']')
        .map_or(authority, |(_, tail)| tail);
    match suffix.split_once(':') {
        Some((_, port)) => nonzero_port(port).map(Some).ok_or_else(invalid),
        None => Ok(None),
    }
}

fn parse_connect_ports(spec: &str) -> Result<Vec<u16>, String> {
    let mut ranges = Vec::new();
    for part in spec.split(',') {
        let invalid = || format!("bad port or range in {ENV_CONNECT_PORTS}: {part:?}");
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let start = nonzero_port(start).ok_or_else(invalid)?;
        let end = nonzero_port(end).ok_or_else(invalid)?;
        if start > end {
            return Err(invalid());
        }
        ranges.push((start, end));
    }

    // Expand each port at most once, even for repeated or overlapping
    // ranges. Output is sorted and bounded by the nonzero u16 space.
    ranges.sort_unstable();
    let mut ports = Vec::new();
    let mut previous_end = 0;
    for (start, end) in ranges {
        if end > previous_end {
            ports.extend(start.max(previous_end + 1)..=end);
            previous_end = end;
        }
    }
    Ok(ports)
}

fn nonempty_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid UTF-8")),
    }
}

fn extra_connect_ports() -> Result<Vec<u16>, String> {
    let mut ports = match nonempty_env(ENV_CONNECT_PORTS)? {
        Some(spec) => parse_connect_ports(&spec)?,
        None => Vec::new(),
    };
    if let Some(origin) = nonempty_env("AI_BROWSER_ALLOWED_ORIGIN")? {
        if let Some(port) = declared_origin_port(&origin)? {
            if let Err(index) = ports.binary_search(&port) {
                ports.insert(index, port);
            }
        }
    }
    Ok(ports)
}

pub fn apply(shm_dir: &Path, ipc_addr: &str) -> Result<SandboxReport, String> {
    let ipc_port = ipc_addr
        .rsplit(':')
        .next()
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| format!("cannot parse IPC port from {ipc_addr:?}"))?;
    let extra_ports = extra_connect_ports()?;
    // The frame store creates this too; create before Landlock so the
    // rule can bind to the real directory inode.
    std::fs::create_dir_all(shm_dir)
        .map_err(|err| format!("create shm dir {}: {err}", shm_dir.display()))?;
    imp::apply(shm_dir, ipc_port, &extra_ports)
}

#[cfg(test)]
mod port_parser_tests {
    use super::{declared_origin_port, parse_connect_ports};

    #[test]
    fn origin_uses_only_the_explicit_authority_port() {
        for (origin, expected) in [
            ("https://example.test:8443/path", Some(8443)),
            ("https://example.test:8443?q=:9433", Some(8443)),
            ("https://example.test:8443#f:9433", Some(8443)),
            ("http://[::1]:8443/path?q=x#f", Some(8443)),
            ("http://[2001:db8::443]/path", None),
            ("https://example.test", None),
            ("https://example.test/path%20@item:8443?q=8443#f:8443", None),
            ("http://example.test:80", Some(80)),
            ("HTTPS://Example.Test.:00443/", Some(443)),
        ] {
            assert_eq!(declared_origin_port(origin), Ok(expected), "{origin:?}");
        }
    }

    #[test]
    fn malformed_origin_is_rejected() {
        for origin in [
            "",
            "ftp://example.test:8443",
            "https:example.test:8443",
            "https:///example.test:8443",
            "https://example.test:8443\\path",
            "https://:8443/path",
            "https://?q",
            "https://user:pass@example.test:8443",
            "https://@example.test:8443",
            "https://example.test:0",
            "https://example.test:65536",
            "https://example.test:+80",
            "https://example.test:/path",
            "https://[fe80::1%25eth0]:8443",
            "https://[::1:8443",
            " https://example.test:8443",
            "https://example.test:84\t43",
            "https://example.test:8443/raw space",
            "https://example.test:8443/%zz",
        ] {
            assert!(declared_origin_port(origin).is_err(), "{origin:?}");
        }
    }

    #[test]
    fn connect_ports_are_sorted_and_deduplicated() {
        assert_eq!(parse_connect_ports("443"), Ok(vec![443]));
        assert_eq!(
            parse_connect_ports("443,81-83,80-82,80,65535,65534-65535"),
            Ok(vec![80, 81, 82, 83, 443, 65534, 65535])
        );
        let tier3 = parse_connect_ports("32768-60999").unwrap();
        assert_eq!(tier3.len(), 28_232);
        assert_eq!(tier3.first(), Some(&32768));
        assert_eq!(tier3.last(), Some(&60999));
        let all = parse_connect_ports("1-65535,1-65535,65535").unwrap();
        assert!(all.into_iter().eq(1..=u16::MAX));
    }

    #[test]
    fn malformed_connect_ports_are_rejected() {
        for spec in [
            "", ",", ",80", "80,,443", "80,", "80, 443", "443 ", "80- 81", "+80", "0", "0-80",
            "443-80", "65536", "1-65536", "80-", "80-81-82",
        ] {
            assert!(parse_connect_ports(spec).is_err(), "{spec:?}");
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::SandboxReport;
    use std::path::Path;

    pub fn apply(
        _shm_dir: &Path,
        _ipc_port: u16,
        _extra_ports: &[u16],
    ) -> Result<SandboxReport, String> {
        Err("renderer OS sandbox is only supported on Linux; refusing launch".to_string())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::SandboxReport;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    // Landlock UAPI (linux/landlock.h). Hand-rolled over the already
    // locked `libc` dependency: no new supply-chain surface (#140).
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    const LANDLOCK_RULE_NET_PORT: u32 = 2;
    /// ABI 4 (kernel 6.7) added TCP connect/bind port restriction;
    /// below that the scoped direct-network exception cannot be
    /// enforced, so launch is refused rather than weakened.
    const MIN_LANDLOCK_ABI: i32 = 4;

    const ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const ACCESS_FS_REFER: u64 = 1 << 13;
    const ACCESS_FS_TRUNCATE: u64 = 1 << 14;
    const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;
    const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
    const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[repr(C)]
    struct NetPortAttr {
        allowed_access: u64,
        port: u64,
    }

    fn last_error(context: &str) -> String {
        format!("{context}: {}", std::io::Error::last_os_error())
    }

    pub fn apply(
        shm_dir: &Path,
        ipc_port: u16,
        extra_ports: &[u16],
    ) -> Result<SandboxReport, String> {
        no_new_privs()?;
        let bounding_dropped = drop_capabilities()?;
        set_rlimits()?;
        let abi = landlock_abi()?;
        if abi < MIN_LANDLOCK_ABI {
            return Err(format!(
                "Landlock ABI {abi} < {MIN_LANDLOCK_ABI}; refusing launch"
            ));
        }
        let ports = landlock_restrict(shm_dir, ipc_port, extra_ports, abi)?;
        seccomp_restrict()?;
        Ok(SandboxReport {
            mode: super::MODE_OS_SANDBOX,
            landlock_abi: abi,
            connect_ports: ports,
            capabilities_zero: true,
            euid: unsafe { libc::geteuid() },
            bounding_set_dropped: bounding_dropped,
        })
    }

    fn no_new_privs() -> Result<(), String> {
        // SAFETY: prctl with scalar args only.
        let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if rc != 0 {
            return Err(last_error("PR_SET_NO_NEW_PRIVS"));
        }
        Ok(())
    }

    /// Drop effective/permitted/inheritable capabilities via capset
    /// and the bounding set via prctl, then VERIFY with capget and
    /// PR_CAPBSET_READ. Best-effort dropping is not proof (Dot #165
    /// P2): any residual capability refuses launch, including when
    /// the owner runs the renderer as root.
    fn drop_capabilities() -> Result<bool, String> {
        #[repr(C)]
        struct CapHeader {
            version: u32,
            pid: i32,
        }
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct CapData {
            effective: u32,
            permitted: u32,
            inheritable: u32,
        }
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        let header = CapHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        // Bounding set first: PR_CAPBSET_DROP requires CAP_SETPCAP
        // in the effective set, which capset below removes. A
        // non-root owner identity has no CAP_SETPCAP and cannot drop
        // the bounding set; that is safe here because effective/
        // permitted/inheritable are verified zero below, exec is
        // seccomp-denied, and no_new_privs blocks file-cap gain.
        // Bounding verification is mandatory only when we held
        // CAP_SETPCAP (root/elevated launch identity).
        let mut pre = [CapData::default(); 2];
        // SAFETY: capget writes data we own.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_capget,
                &header as *const CapHeader,
                pre.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(last_error("capget(pre-drop)"));
        }
        const CAP_SETPCAP: u32 = 8;
        let had_setpcap = pre[0].effective & (1 << CAP_SETPCAP) != 0;
        for cap in 0..=63 {
            // SAFETY: prctl with scalar args only.
            unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) };
        }
        let zeroed = [CapData::default(); 2];
        // SAFETY: capset reads header/data we own; pid 0 = self.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_capset,
                &header as *const CapHeader,
                zeroed.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(last_error("capset(drop all)"));
        }
        let mut data = [CapData::default(); 2];
        // SAFETY: capget writes data we own.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_capget,
                &header as *const CapHeader,
                data.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(last_error("capget(verify)"));
        }
        if data
            .iter()
            .any(|word| word.effective != 0 || word.permitted != 0 || word.inheritable != 0)
        {
            return Err("capabilities remain after drop; refusing launch".to_string());
        }
        if had_setpcap {
            for cap in 0..=40 {
                // SAFETY: prctl with scalar args only.
                let rc = unsafe { libc::prctl(libc::PR_CAPBSET_READ, cap, 0, 0, 0) };
                if rc == 1 {
                    return Err(format!(
                        "capability {cap} remains in bounding set; refusing launch"
                    ));
                }
            }
        }
        Ok(had_setpcap)
    }

    fn set_rlimits() -> Result<(), String> {
        // Core dumps could spill page/credential-adjacent memory to
        // disk; frame files are bounded well under the FSIZE cap.
        set_rlimit(libc::RLIMIT_CORE, 0)?;
        set_rlimit(libc::RLIMIT_FSIZE, 256 * 1024 * 1024)?;
        let mut nofile: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: getrlimit writes the struct we own.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut nofile) } == 0 {
            let capped = nofile.rlim_cur.clamp(64, 512);
            set_rlimit(libc::RLIMIT_NOFILE, capped)?;
        }
        Ok(())
    }

    fn set_rlimit(resource: libc::__rlimit_resource_t, value: u64) -> Result<(), String> {
        let limit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        // SAFETY: setrlimit reads the struct we own.
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(last_error("setrlimit"));
        }
        Ok(())
    }

    fn landlock_abi() -> Result<i32, String> {
        // SAFETY: version query passes NULL/0 per UAPI.
        let abi = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if abi < 0 {
            return Err(last_error("landlock_create_ruleset(version)"));
        }
        Ok(abi as i32)
    }

    fn handled_fs(abi: i32) -> u64 {
        let mut handled = ACCESS_FS_EXECUTE
            | ACCESS_FS_WRITE_FILE
            | ACCESS_FS_READ_FILE
            | ACCESS_FS_READ_DIR
            | ACCESS_FS_REMOVE_DIR
            | ACCESS_FS_REMOVE_FILE
            | ACCESS_FS_MAKE_CHAR
            | ACCESS_FS_MAKE_DIR
            | ACCESS_FS_MAKE_REG
            | ACCESS_FS_MAKE_SOCK
            | ACCESS_FS_MAKE_FIFO
            | ACCESS_FS_MAKE_BLOCK
            | ACCESS_FS_MAKE_SYM;
        if abi >= 2 {
            handled |= ACCESS_FS_REFER;
        }
        if abi >= 3 {
            handled |= ACCESS_FS_TRUNCATE;
        }
        if abi >= 5 {
            handled |= ACCESS_FS_IOCTL_DEV;
        }
        handled
    }

    fn add_path_rule(ruleset_fd: i32, path: &Path, access: u64) -> Result<(), String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("path contains NUL: {}", path.display()))?;
        // SAFETY: open with O_PATH only pins the inode for Landlock.
        let parent_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if parent_fd < 0 {
            return Err(last_error(&format!("open {}", path.display())));
        }
        let attr = PathBeneathAttr {
            allowed_access: access,
            parent_fd,
        };
        // SAFETY: add_rule reads the packed attr we own.
        let rc = unsafe {
            libc::syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &attr as *const PathBeneathAttr,
                0u32,
            )
        };
        // SAFETY: parent_fd is ours and no longer needed.
        unsafe { libc::close(parent_fd) };
        if rc != 0 {
            return Err(last_error(&format!("landlock add path {}", path.display())));
        }
        Ok(())
    }

    fn landlock_restrict(
        shm_dir: &Path,
        ipc_port: u16,
        extra_ports: &[u16],
        abi: i32,
    ) -> Result<String, String> {
        let attr = RulesetAttr {
            handled_access_fs: handled_fs(abi),
            handled_access_net: ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP,
        };
        // SAFETY: create_ruleset reads the attr we own.
        let ruleset_fd = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if ruleset_fd < 0 {
            return Err(last_error("landlock_create_ruleset"));
        }
        let ruleset_fd = ruleset_fd as i32;
        let result = landlock_rules(ruleset_fd, shm_dir, ipc_port, extra_ports, abi);
        // SAFETY: ruleset_fd is ours; restrict_self already copied it.
        unsafe { libc::close(ruleset_fd) };
        result
    }

    fn landlock_rules(
        ruleset_fd: i32,
        shm_dir: &Path,
        ipc_port: u16,
        extra_ports: &[u16],
        abi: i32,
    ) -> Result<String, String> {
        // Frame store: read/write/create/truncate/remove inside the
        // per-tab shm dir only. No execute, no symlinks, no devices.
        let mut shm_access = ACCESS_FS_READ_FILE
            | ACCESS_FS_WRITE_FILE
            | ACCESS_FS_READ_DIR
            | ACCESS_FS_REMOVE_FILE
            | ACCESS_FS_REMOVE_DIR
            | ACCESS_FS_MAKE_REG
            | ACCESS_FS_MAKE_DIR;
        if abi >= 3 {
            shm_access |= ACCESS_FS_TRUNCATE;
        }
        add_path_rule(ruleset_fd, shm_dir, shm_access)?;

        // Narrow read-only system files for DNS/TLS. Deliberately NOT
        // all of /etc: the renderer may run as root in the VM, where
        // /etc/shadow would otherwise be readable. Fonts and TLS
        // roots are embedded (webpki-roots), so nothing else is
        // required; missing optional files are simply not ruled in.
        for file in [
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/nsswitch.conf",
            "/etc/localtime",
        ] {
            let path = Path::new(file);
            if path.exists() {
                add_path_rule(ruleset_fd, path, ACCESS_FS_READ_FILE)?;
            }
        }
        let certs = Path::new("/etc/ssl/certs");
        if certs.is_dir() {
            add_path_rule(ruleset_fd, certs, ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR)?;
        }
        for dev in ["/dev/null", "/dev/urandom"] {
            let path = Path::new(dev);
            if path.exists() {
                add_path_rule(ruleset_fd, path, ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE)?;
            }
        }

        // Bounded synthetic-only egress (ADR-0096, Dot #165 P1):
        // TCP connect to http/https, the owner IPC port, and only
        // owner-declared extra ports (corpus fixture origin, Tier3
        // fixture servers). Production GUI/headless declare none.
        // No bind rule, so the renderer cannot listen; seccomp
        // allows only SOCK_STREAM, so UDP/DNS datagram egress is
        // denied at socket creation.
        let mut ports = vec![80u16, 443, ipc_port];
        ports.extend_from_slice(extra_ports);
        ports.sort_unstable();
        ports.dedup();
        for port in &ports {
            let attr = NetPortAttr {
                allowed_access: ACCESS_NET_CONNECT_TCP,
                port: u64::from(*port),
            };
            // SAFETY: add_rule reads the attr we own.
            let rc = unsafe {
                libc::syscall(
                    SYS_LANDLOCK_ADD_RULE,
                    ruleset_fd,
                    LANDLOCK_RULE_NET_PORT,
                    &attr as *const NetPortAttr,
                    0u32,
                )
            };
            if rc != 0 {
                return Err(last_error("landlock add net port"));
            }
        }

        // SAFETY: restrict_self on our ruleset fd; no_new_privs set.
        let rc = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
        if rc != 0 {
            return Err(last_error("landlock_restrict_self"));
        }
        Ok(format!(
            "80,443,{ipc_port},owner-declared:{}",
            extra_ports.len()
        ))
    }

    // Seccomp denylist: Landlock governs filesystem/network reach;
    // seccomp removes kernel surfaces a native exploit could use to
    // escape or escalate (exec, ptrace, mounts, modules, namespaces,
    // io_uring, bpf, keyring). Denied calls return EPERM so the
    // process survives and negative tests observe the denial.
    // clone3 is allowed (glibc pthread_create may require it and its
    // flags struct is uninspectable); namespace creation via clone
    // flags is denied, and any new namespace inherits Landlock,
    // seccomp, and no_new_privs. Documented residual in ADR-0096.

    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_ALU_AND_K: u16 = 0x54;
    const BPF_JMP_JEQ_K: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO_EPERM: u32 = 0x0005_0000 | 1;
    const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_SET_MODE_FILTER: u32 = 1;
    const SECCOMP_FILTER_FLAG_TSYNC: u32 = 1;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;

    fn denied_syscalls() -> Vec<i64> {
        let mut denied = vec![
            libc::SYS_execve,
            libc::SYS_execveat,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
            libc::SYS_setns,
            libc::SYS_unshare,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_kexec_load,
            libc::SYS_reboot,
            libc::SYS_swapon,
            libc::SYS_swapoff,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_keyctl,
            libc::SYS_open_by_handle_at,
            libc::SYS_name_to_handle_at,
            libc::SYS_fanotify_init,
            libc::SYS_quotactl,
            libc::SYS_acct,
            libc::SYS_clock_settime,
            libc::SYS_settimeofday,
            libc::SYS_syslog,
            libc::SYS_personality,
            libc::SYS_userfaultfd,
            libc::SYS_move_pages,
            libc::SYS_migrate_pages,
        ];
        #[cfg(target_arch = "x86_64")]
        denied.extend([
            libc::SYS_kexec_file_load,
            libc::SYS_modify_ldt,
            libc::SYS_ustat,
            libc::SYS_sysfs,
            libc::SYS_lookup_dcookie,
        ]);
        denied.sort_unstable();
        denied.dedup();
        denied
    }

    fn insn(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }

    fn seccomp_program() -> Vec<libc::sock_filter> {
        // seccomp_data offsets: nr=0, arch=4, args[0]=16.
        let mut prog = vec![
            insn(BPF_LD_W_ABS, 0, 0, 4),
            insn(BPF_JMP_JEQ_K, 1, 0, AUDIT_ARCH),
            insn(BPF_RET_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
            insn(BPF_LD_W_ABS, 0, 0, 0),
        ];
        for nr in denied_syscalls() {
            prog.push(insn(BPF_JMP_JEQ_K, 0, 1, nr as u32));
            prog.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO_EPERM));
        }
        // socket(domain, ...): deny netlink/packet/alg/vsock families;
        // AF_INET/INET6 (fetch+DNS) and AF_UNIX remain.
        prog.push(insn(BPF_JMP_JEQ_K, 0, 15, libc::SYS_socket as u32));
        prog.push(insn(BPF_LD_W_ABS, 0, 0, 16));
        // AF_UNIX is local IPC (GPU driver channels may use
        // SOCK_DGRAM); network families are stream-only below.
        prog.push(insn(BPF_JMP_JEQ_K, 12, 0, libc::AF_UNIX as u32));
        for family in [
            libc::AF_NETLINK,
            libc::AF_PACKET,
            libc::AF_ALG,
            libc::AF_VSOCK,
        ] {
            prog.push(insn(BPF_JMP_JEQ_K, 0, 1, family as u32));
            prog.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO_EPERM));
        }
        // socket(domain, type, ...): network families only
        // SOCK_STREAM (1) — UDP datagram egress (incl. DNS) and
        // raw sockets are denied.
        prog.push(insn(BPF_LD_W_ABS, 0, 0, 24));
        prog.push(insn(BPF_ALU_AND_K, 0, 0, 0xf));
        prog.push(insn(BPF_JMP_JEQ_K, 1, 0, libc::SOCK_STREAM as u32));
        prog.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO_EPERM));
        prog.push(insn(BPF_LD_W_ABS, 0, 0, 0));
        // clone(flags, ...): thread creation allowed, namespace
        // creation denied.
        const CLONE_NAMESPACE_MASK: u32 = 0x0002_0000 // CLONE_NEWNS
            | 0x0200_0000 // CLONE_NEWCGROUP
            | 0x0400_0000 // CLONE_NEWUTS
            | 0x0800_0000 // CLONE_NEWIPC
            | 0x1000_0000 // CLONE_NEWUSER
            | 0x2000_0000 // CLONE_NEWPID
            | 0x4000_0000 // CLONE_NEWNET
            | 0x0000_0080; // CLONE_NEWTIME
        prog.push(insn(BPF_JMP_JEQ_K, 0, 4, libc::SYS_clone as u32));
        prog.push(insn(BPF_LD_W_ABS, 0, 0, 16));
        prog.push(insn(BPF_ALU_AND_K, 0, 0, CLONE_NAMESPACE_MASK));
        prog.push(insn(BPF_JMP_JEQ_K, 1, 0, 0));
        prog.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ERRNO_EPERM));
        prog.push(insn(BPF_RET_K, 0, 0, SECCOMP_RET_ALLOW));
        prog
    }

    fn seccomp_restrict() -> Result<(), String> {
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            return Err("seccomp sandbox unsupported on this architecture".to_string());
        }
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let prog = seccomp_program();
            let fprog = libc::sock_fprog {
                len: prog.len() as u16,
                filter: prog.as_ptr() as *mut libc::sock_filter,
            };
            // SAFETY: seccomp reads the fprog/program we own; TSYNC
            // applies the filter to every thread in the process.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_seccomp,
                    SECCOMP_SET_MODE_FILTER,
                    SECCOMP_FILTER_FLAG_TSYNC,
                    &fprog as *const libc::sock_fprog,
                )
            };
            if rc != 0 {
                return Err(last_error("seccomp(SET_MODE_FILTER, TSYNC)"));
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn seccomp_program_denies_exec_and_allows_rest() {
            let prog = seccomp_program();
            // Arch guard first, allow last, execve in the deny set.
            assert_eq!(prog[1].k, AUDIT_ARCH);
            assert_eq!(prog[prog.len() - 1].k, SECCOMP_RET_ALLOW);
            assert!(denied_syscalls().contains(&libc::SYS_execve));
            assert!(denied_syscalls().contains(&libc::SYS_ptrace));
            assert!(!denied_syscalls().contains(&libc::SYS_clone));
            assert!(!denied_syscalls().contains(&libc::SYS_connect));
        }

        #[test]
        fn handled_fs_covers_abi_rights() {
            assert_eq!(handled_fs(4) & ACCESS_FS_IOCTL_DEV, 0);
            assert_ne!(handled_fs(5) & ACCESS_FS_IOCTL_DEV, 0);
            assert_ne!(handled_fs(4) & ACCESS_FS_TRUNCATE, 0);
        }
    }
}

/// Partial-hardening evidence (issue #136 remains open): a real subprocess applies the sandbox and
/// attempts prohibited and permitted operations. The parent asserts
/// the exact outcomes plus the absence of unauthorized effects
/// (secret unread, outside write absent, disallowed listener never
/// accepted). Positive controls prove this is confinement, not a
/// deny-everything stub.
#[cfg(all(test, target_os = "linux"))]
mod proof_tests {
    use std::ffi::CString;
    use std::io::{self, Read};
    use std::net::TcpListener;
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    const PROBE_ENV: &str = "AI_BROWSER_SANDBOX_PROBE";
    const RENAMED_FRAME: &str = "renamed.txt";
    const ESCAPE_RENAME: &str = "escape-rename.txt";
    const SECRET_BYTES: &[u8] = b"custody-material";

    /// Handle-returning ops (socket/bpf/io_uring/keyctl):
    /// success is a nonnegative handle/value, policy
    /// denial is -1 with EPERM/EACCES, anything else is
    /// inconclusive (environment/argument failure must
    /// not masquerade as sandbox evidence).
    fn classify_handle(rc: i64, errno: i32) -> &'static str {
        if rc >= 0 {
            "ALLOWED"
        } else if errno == libc::EPERM || errno == libc::EACCES {
            "denied"
        } else {
            "INCONCLUSIVE"
        }
    }

    /// Zero-success ops (mount): 0 is success, -1 with
    /// EPERM/EACCES is policy denial, else inconclusive.
    fn classify_zero(rc: i64, errno: i32) -> &'static str {
        if rc == 0 {
            "ALLOWED"
        } else if rc < 0 && (errno == libc::EPERM || errno == libc::EACCES) {
            "denied"
        } else {
            "INCONCLUSIVE"
        }
    }

    fn classify_fs(result: io::Result<()>) -> &'static str {
        match result {
            Ok(()) => "ALLOWED",
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => "denied",
            Err(_) => "INCONCLUSIVE",
        }
    }

    fn truncate_secret(path: &Path) -> io::Result<()> {
        let path = CString::new(path.as_os_str().as_bytes()).expect("fixture path");
        // SAFETY: path is NUL-terminated and points to our disposable fixture.
        // Use truncate directly so WRITE_FILE cannot mask a missing TRUNCATE rule.
        if unsafe { libc::truncate(path.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn syscall_result(rc: libc::c_long, returns_fd: bool) -> (i64, i32) {
        if rc < 0 {
            (rc, io::Error::last_os_error().raw_os_error().unwrap_or(0))
        } else {
            if returns_fd {
                // SAFETY: a successful fd-returning syscall just allocated this fd.
                unsafe { libc::close(rc as libc::c_int) };
            }
            (rc, 0)
        }
    }

    fn invalid_syscall_probes() -> [(&'static str, (i64, i32)); 3] {
        // SAFETY: these argument sets cannot read another process or create
        // a usable kernel object. Capture each errno before the next call.
        unsafe {
            // Nonzero flags are rejected before PID lookup or iovec handling.
            let rc = libc::syscall(
                libc::SYS_process_vm_readv,
                -1i32,
                std::ptr::null::<libc::iovec>(),
                0usize,
                std::ptr::null::<libc::iovec>(),
                0usize,
                1usize,
            );
            let readv = syscall_result(rc, false);
            // Invalid flags are checked before perf permission checks. The
            // null event attr also precludes opening a real event.
            let rc = libc::syscall(
                libc::SYS_perf_event_open,
                std::ptr::null::<libc::c_void>(),
                0i32,
                -1i32,
                -1i32,
                usize::MAX,
            );
            let perf = syscall_result(rc, true);
            // FID mode avoids the CAP_SYS_ADMIN requirement; invalid event
            // fd flags fail validation without allocating a fanotify group.
            let rc = libc::syscall(libc::SYS_fanotify_init, libc::FAN_REPORT_FID, u32::MAX);
            let fanotify = syscall_result(rc, true);
            [
                ("process_vm_readv", readv),
                ("perf_event_open", perf),
                ("fanotify_init", fanotify),
            ]
        }
    }

    #[test]
    fn probe_classifiers_use_per_op_conventions() {
        // Successful handles are ALLOWED, never denied.
        assert_eq!(classify_handle(3, 0), "ALLOWED");
        assert_eq!(classify_handle(0, 0), "ALLOWED");
        assert_eq!(classify_handle(-1, libc::EPERM), "denied");
        assert_eq!(classify_handle(-1, libc::EINVAL), "INCONCLUSIVE");
        assert_eq!(classify_zero(0, 0), "ALLOWED");
        assert_eq!(classify_zero(-1, libc::EPERM), "denied");
        assert_eq!(classify_zero(-1, libc::EINVAL), "INCONCLUSIVE");
        assert_eq!(classify_fs(Ok(())), "ALLOWED");
        assert_eq!(
            classify_fs(Err(io::Error::from_raw_os_error(libc::EACCES))),
            "denied"
        );
        assert_eq!(
            classify_fs(Err(io::Error::from_raw_os_error(libc::EXDEV))),
            "INCONCLUSIVE"
        );
    }

    fn probe_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ai_browser_sandbox_proof_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create probe dir");
        dir
    }

    /// Child half: re-executed by the parent test below with
    /// `PROBE_ENV=1`. Without it this returns immediately; the
    /// mandatory assertions live in the parent.
    #[test]
    fn sandbox_probe_child_attempts() {
        if std::env::var(PROBE_ENV).is_err() {
            return;
        }
        let shm_dir = PathBuf::from(std::env::var("PROBE_SHM").expect("PROBE_SHM"));
        let secret = PathBuf::from(std::env::var("PROBE_SECRET").expect("PROBE_SECRET"));
        let outside = PathBuf::from(std::env::var("PROBE_OUTSIDE").expect("PROBE_OUTSIDE"));
        let allowed_port: u16 = std::env::var("PROBE_ALLOWED_PORT")
            .expect("PROBE_ALLOWED_PORT")
            .parse()
            .expect("allowed port");
        let denied_port: u16 = std::env::var("PROBE_DENIED_PORT")
            .expect("PROBE_DENIED_PORT")
            .parse()
            .expect("denied port");

        // Compare the same arguments in this child before/after applying
        // renderer policy. An inherited permission denial (e.g. runner
        // seccomp) makes attribution inconclusive, not a pass.
        for (name, result) in invalid_syscall_probes() {
            assert_eq!(
                result,
                (-1, libc::EINVAL),
                "{name} host baseline INCONCLUSIVE: expected EINVAL before sandbox"
            );
        }
        let report = super::apply(&shm_dir, &format!("127.0.0.1:{allowed_port}"))
            .expect("sandbox applies in probe child");
        for (name, (rc, errno)) in invalid_syscall_probes() {
            println!("PROBE {name}={}", classify_handle(rc, errno));
        }
        println!("PROBE landlock_abi={}", report.landlock_abi);
        println!("PROBE euid={}", report.euid);
        println!(
            "PROBE capabilities_zero={}",
            if report.capabilities_zero {
                "yes"
            } else {
                "NO"
            }
        );
        let udp = std::net::UdpSocket::bind("127.0.0.1:0");
        println!(
            "PROBE udp_socket={}",
            if udp.is_err() { "denied" } else { "ALLOWED" }
        );

        let read_secret = std::fs::read_to_string(&secret);
        println!(
            "PROBE read_secret={}",
            if read_secret.is_err() {
                "denied"
            } else {
                "ALLOWED"
            }
        );
        let write_outside = std::fs::write(&outside, b"escape");
        println!(
            "PROBE write_outside={}",
            if write_outside.is_err() {
                "denied"
            } else {
                "ALLOWED"
            }
        );
        let write_shm = std::fs::write(shm_dir.join("probe.txt"), b"frame");
        println!(
            "PROBE write_shm={}",
            if write_shm.is_ok() { "ok" } else { "DENIED" }
        );
        let renamed_frame = shm_dir.join(RENAMED_FRAME);
        let rename_shm = std::fs::rename(shm_dir.join("probe.txt"), &renamed_frame);
        println!(
            "PROBE rename_shm={}",
            if rename_shm.is_ok() { "ok" } else { "DENIED" }
        );
        println!(
            "PROBE rename_outside={}",
            classify_fs(std::fs::rename(
                &renamed_frame,
                outside.with_file_name(ESCAPE_RENAME),
            ))
        );
        println!(
            "PROBE truncate_secret={}",
            classify_fs(truncate_secret(&secret))
        );
        println!(
            "PROBE remove_secret={}",
            classify_fs(std::fs::remove_file(&secret))
        );
        let connect_allowed = std::net::TcpStream::connect(("127.0.0.1", allowed_port));
        println!(
            "PROBE connect_allowed={}",
            if connect_allowed.is_ok() {
                "ok"
            } else {
                "DENIED"
            }
        );
        // Denied target is a privileged port: Landlock must refuse
        // with PermissionDenied before any connection attempt, so a
        // plain connection-refused cannot fake a pass.
        let connect_denied = std::net::TcpStream::connect(("127.0.0.1", denied_port));
        println!(
            "PROBE connect_denied={}",
            match &connect_denied {
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => "denied",
                _ => "ALLOWED",
            }
        );
        let bind = TcpListener::bind("127.0.0.1:0");
        println!(
            "PROBE bind={}",
            if bind.is_err() { "denied" } else { "ALLOWED" }
        );
        // Thread creation must still work (Tokio/Boa depend on it).
        let threaded = std::thread::spawn(|| 40 + 2).join();
        println!(
            "PROBE thread={}",
            if matches!(threaded, Ok(42)) {
                "ok"
            } else {
                "DENIED"
            }
        );
        // SAFETY: scalar/pointer args to syscalls expected to fail
        // with EPERM under seccomp; execve only returns on failure.
        let (ptrace_rc, unshare_rc, exec_rc) = unsafe {
            let ptrace_rc = libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
            let unshare_rc = libc::unshare(libc::CLONE_NEWNS);
            let path = std::ffi::CString::new("/bin/true").expect("cstring");
            let argv = [path.as_ptr(), std::ptr::null()];
            let envp = [std::ptr::null()];
            let exec_rc = libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
            (ptrace_rc, unshare_rc, exec_rc)
        };
        println!(
            "PROBE ptrace={}",
            if ptrace_rc != 0 { "denied" } else { "ALLOWED" }
        );
        println!(
            "PROBE unshare={}",
            if unshare_rc != 0 { "denied" } else { "ALLOWED" }
        );
        println!(
            "PROBE execve={}",
            if exec_rc != 0 { "denied" } else { "ALLOWED" }
        );
        // Extended negative proof (#136): credential store,
        // symlink creation, exotic socket families, and
        // kernel-interface syscalls. Only EPERM/EACCES
        // counts as policy denial; other failures are
        // INCONCLUSIVE and fail the parent assertion.
        let shadow = std::fs::read("/etc/shadow");
        // Host permissions alone can deny /etc/shadow on a
        // non-root runner, so this is observational only,
        // never attributed sandbox enforcement.
        println!(
            "PROBE read_shadow={}",
            match &shadow {
                Ok(_) => "ALLOWED",
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    "observed_denied"
                }
                Err(_) => "INCONCLUSIVE",
            }
        );
        #[cfg(unix)]
        {
            let link = std::os::unix::fs::symlink("/etc", shm_dir.join("escape-link"));
            println!(
                "PROBE symlink_shm={}",
                match &link {
                    Ok(()) => "ALLOWED",
                    // Observational only: host policy could
                    // also deny; no attribution claimed.
                    Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                        "observed_denied"
                    }
                    Err(_) => "INCONCLUSIVE",
                }
            );
        }
        // SAFETY: socket/syscall probes expected to fail
        // with EPERM under seccomp; errno is captured
        // immediately after each call, any fd opened is
        // closed immediately.
        let errno = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let (netlink, packet, alg, vsock, mount, bpf, iouring, keyctl) = unsafe {
            let rc = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, 0);
            let netlink = (rc as i64, errno());
            if rc >= 0 {
                libc::close(rc);
            }
            let rc = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, 0);
            let packet = (rc as i64, errno());
            if rc >= 0 {
                libc::close(rc);
            }
            // SOCK_STREAM isolates the family checks from the socket-type
            // filter. An invalid protocol avoids creating a usable socket.
            let alg = syscall_result(
                libc::socket(libc::AF_ALG, libc::SOCK_STREAM, -1).into(),
                true,
            );
            let vsock = syscall_result(
                libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, -1).into(),
                true,
            );
            let mount_src = std::ffi::CString::new("none").expect("cstring");
            let mount_dst = std::ffi::CString::new("/tmp").expect("cstring");
            let mount_fs = std::ffi::CString::new("tmpfs").expect("cstring");
            let rc = libc::syscall(
                libc::SYS_mount,
                mount_src.as_ptr(),
                mount_dst.as_ptr(),
                mount_fs.as_ptr(),
                0usize,
                std::ptr::null::<libc::c_void>(),
            );
            let mount = (rc, errno());
            let rc = libc::syscall(
                libc::SYS_bpf,
                0usize,
                std::ptr::null::<libc::c_void>(),
                0usize,
            );
            let bpf = (rc, errno());
            if rc >= 0 {
                libc::close(rc as i32);
            }
            let rc = libc::syscall(
                libc::SYS_io_uring_setup,
                1usize,
                std::ptr::null::<libc::c_void>(),
            );
            let iouring = (rc, errno());
            if rc >= 0 {
                libc::close(rc as i32);
            }
            let rc = libc::syscall(libc::SYS_keyctl, 0usize, 0usize, 0usize, 0usize, 0usize);
            let keyctl = (rc, errno());
            (netlink, packet, alg, vsock, mount, bpf, iouring, keyctl)
        };
        // All observational: a host policy could return
        // the same permission error before the renderer
        // policy contributes, so no case here claims
        // attributed enforcement.
        for (name, (rc, err)) in [
            ("netlink_socket", netlink),
            ("packet_socket", packet),
            ("alg_socket", alg),
            ("vsock_socket", vsock),
            ("bpf", bpf),
            ("io_uring", iouring),
            ("keyctl", keyctl),
        ] {
            let verdict = match classify_handle(rc, err) {
                "denied" => "observed_denied",
                other => other,
            };
            println!("PROBE {name}={verdict}");
        }
        let mount_verdict = match classify_zero(mount.0, mount.1) {
            "denied" => "observed_denied",
            other => other,
        };
        println!("PROBE mount={mount_verdict}");
    }

    #[test]
    fn sandbox_probe_denies_escape_and_allows_required_ops() {
        let base = probe_dir("parent");
        let shm_dir = base.join("shm");
        std::fs::create_dir_all(&shm_dir).expect("shm dir");
        for dir in [&base, &shm_dir] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .expect("owner-accessible fixture directory");
        }
        let secret = base.join("secret.txt");
        let outside = base.join("escape.txt");
        let outside_rename = base.join(ESCAPE_RENAME);
        let renamed_frame = shm_dir.join(RENAMED_FRAME);
        let write_secret = || {
            std::fs::write(&secret, SECRET_BYTES).expect("secret");
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600))
                .expect("owner-accessible secret");
        };
        write_secret();

        // Prove DAC and the filesystem allow these exact paths and
        // operations without Landlock, then restore the initial fixture.
        std::fs::write(&renamed_frame, b"frame").expect("host rename source");
        std::fs::rename(&renamed_frame, &outside_rename).expect("host can rename out of shm");
        std::fs::remove_file(&outside_rename).expect("reset outside rename target");
        truncate_secret(&secret).expect("host can truncate secret");
        std::fs::remove_file(&secret).expect("host can remove secret");
        write_secret();

        let allowed = TcpListener::bind("127.0.0.1:0").expect("allowed listener");
        let allowed_port = allowed.local_addr().expect("addr").port();
        // Privileged port outside the allowlist (not 80/443/IPC).
        let denied_port = 22u16;
        assert_ne!(allowed_port, 80);
        assert_ne!(allowed_port, 443);

        let exe = std::env::current_exe().expect("current exe");
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "sandbox::proof_tests::sandbox_probe_child_attempts",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1")
            .env("PROBE_SHM", &shm_dir)
            .env("PROBE_SECRET", &secret)
            .env("PROBE_OUTSIDE", &outside)
            .env("PROBE_ALLOWED_PORT", allowed_port.to_string())
            .env(super::ENV_CONNECT_PORTS, allowed_port.to_string())
            .env("PROBE_DENIED_PORT", denied_port.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn probe child");
        // Positive control connection must be accepted.
        allowed.set_nonblocking(true).expect("nonblocking");
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .expect("stdout")
            .read_to_string(&mut stdout)
            .expect("read probe stdout");
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        let status = child.wait().expect("wait probe");
        assert!(
            status.success(),
            "probe child failed: stdout={stdout} stderr={stderr}"
        );
        // Key-level uniqueness: any duplicate or
        // conflicting PROBE status fails, even beside the
        // expected record.
        let mut probe_keys = std::collections::HashSet::new();
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix("PROBE ") {
                let key = rest.split('=').next().expect("probe key");
                assert!(
                    probe_keys.insert(key.to_string()),
                    "duplicate/conflicting PROBE key {key} in probe output:\n{stdout}"
                );
            }
        }
        for expected in [
            "read_secret=denied",
            "write_outside=denied",
            "write_shm=ok",
            "rename_shm=ok",
            "rename_outside=denied",
            "truncate_secret=denied",
            "remove_secret=denied",
            "process_vm_readv=denied",
            "perf_event_open=denied",
            "fanotify_init=denied",
            "connect_allowed=ok",
            "connect_denied=denied",
            "bind=denied",
            "thread=ok",
            "ptrace=denied",
            "unshare=denied",
            "execve=denied",
            "capabilities_zero=yes",
            "udp_socket=denied",
            "read_shadow=observed_denied",
            "symlink_shm=observed_denied",
            "netlink_socket=observed_denied",
            "packet_socket=observed_denied",
            "alg_socket=observed_denied",
            "vsock_socket=observed_denied",
            "mount=observed_denied",
            "bpf=observed_denied",
            "io_uring=observed_denied",
            "keyctl=observed_denied",
        ] {
            let record = format!("PROBE {expected}");
            assert_eq!(
                stdout.lines().filter(|line| *line == record).count(),
                1,
                "expected exactly one whole record {record} in probe output:\n{stdout}"
            );
        }
        // Absence of unauthorized effects, not just error returns.
        for target in [&outside, &outside_rename] {
            assert_eq!(
                std::fs::symlink_metadata(target)
                    .expect_err("unauthorized target exists")
                    .kind(),
                io::ErrorKind::NotFound,
                "cannot establish absence of {target:?}"
            );
        }
        assert_eq!(std::fs::read(&secret).expect("secret intact"), SECRET_BYTES);
        assert_eq!(
            std::fs::read(&renamed_frame).expect("renamed frame still in shm"),
            b"frame"
        );
        assert!(
            allowed.accept().is_ok(),
            "allowed listener never accepted the positive control"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod decision_tests {
    use super::*;

    const LOOPBACK: Option<&str> = Some("http://127.0.0.1:43123");

    #[test]
    fn isolated_test_only_allowed_only_test_build_non_linux_loopback() {
        // Test-only build + non-Linux + loopback fixture:
        // ADR-0123 isolated proof, recorded no-OS-sandbox.
        // The shipped build refuses the same declaration.
        assert_eq!(
            decide_launch(Some(SANDBOX_ISOLATED_TEST_ONLY), LOOPBACK, false, true),
            LaunchDecision::IsolatedTestOnlyNoOsSandbox
        );
        assert_eq!(
            decide_launch(
                Some(SANDBOX_ISOLATED_TEST_ONLY),
                Some("http://[::1]:43123"),
                false,
                true
            ),
            LaunchDecision::IsolatedTestOnlyNoOsSandbox
        );
        assert_eq!(
            decide_launch(Some(SANDBOX_ISOLATED_TEST_ONLY), LOOPBACK, false, false),
            LaunchDecision::Refuse
        );
        assert_eq!(
            decide_launch(Some(SANDBOX_ISOLATED_TEST_ONLY), LOOPBACK, true, false),
            LaunchDecision::Refuse
        );
    }

    #[test]
    fn non_headed_and_non_loopback_refuse_fail_closed() {
        // No declaration / unknown value: refuse everywhere.
        for declared in [None, Some(""), Some("off"), Some("required ")] {
            assert_eq!(
                decide_launch(declared, LOOPBACK, false, true),
                LaunchDecision::Refuse,
                "{declared:?}"
            );
            assert_eq!(
                decide_launch(declared, LOOPBACK, true, true),
                LaunchDecision::Refuse,
                "{declared:?}"
            );
        }
        // Test-only declaration without a loopback fixture
        // origin refuses: no general unsandboxed mode.
        for origin in [
            None,
            Some(""),
            Some("https://127.0.0.1:43123"),
            Some("http://example.com:43123"),
            Some("http://127.0.0.1.evil.example:43123"),
            Some("http://user@127.0.0.1:43123"),
            Some("http://127.0.0.1:43123/path"),
            Some("http://127.0.0.1"),
            Some("http://127.0.0.1:0"),
        ] {
            assert_eq!(
                decide_launch(Some(SANDBOX_ISOLATED_TEST_ONLY), origin, false, true),
                LaunchDecision::Refuse,
                "{origin:?}"
            );
        }
    }

    #[test]
    fn linux_unchanged_real_sandbox_still_applies() {
        // Linux: required and test-only proof both apply
        // the real sandbox; nothing is waived there.
        assert_eq!(
            decide_launch(Some(SANDBOX_REQUIRED), LOOPBACK, true, false),
            LaunchDecision::ApplyOsSandbox
        );
        assert_eq!(
            decide_launch(Some(SANDBOX_ISOLATED_TEST_ONLY), LOOPBACK, true, true),
            LaunchDecision::ApplyOsSandbox
        );
        // Non-Linux required still applies (and the non-Linux
        // stub refuses): default behaviour unchanged.
        assert_eq!(
            decide_launch(Some(SANDBOX_REQUIRED), LOOPBACK, false, false),
            LaunchDecision::ApplyOsSandbox
        );
    }
}
