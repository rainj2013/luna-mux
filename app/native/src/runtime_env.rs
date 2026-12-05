use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use crate::shell_quoting::{posix_shell_quote, powershell_quote};

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, Default)]
pub(crate) struct RuntimeEnvironment {
    pub hook_endpoint: Option<String>,
    pub hook_authorization: Option<String>,
    pub mcp_endpoint: Option<String>,
    pub mcp_authorization: Option<String>,
    pub browser_bridge_credentials: Option<String>,
    pub browser_cdp_port: Option<u16>,
}

#[cfg_attr(not(windows), allow(dead_code))]
const ENV_FILE_NAME_SH: &str = "agent-env.sh";
#[cfg_attr(not(windows), allow(dead_code))]
const ENV_FILE_NAME_PS: &str = "agent-env.ps1";
const RUNTIME_OWNER_FILE_NAME: &str = ".runtime-owner";
pub(crate) const HOOK_AUTH_DIR_NAME: &str = "hook-auth";

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub(crate) fn is_loopback_http_endpoint(endpoint: &str) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    matches!(
        parsed.host_str(),
        Some("127.0.0.1") | Some("localhost") | Some("::1") | Some("[::1]")
    )
}

pub(crate) fn create_private_dir_all(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path).map_err(|error| error.to_string())?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).map_err(|error| error.to_string())
    }
}

pub(crate) fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    file.write_all(contents).map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())?;
    Ok(())
}

pub(crate) fn hook_auth_dir() -> PathBuf {
    std::env::temp_dir()
        .join("luna-mux")
        .join(HOOK_AUTH_DIR_NAME)
}

pub(crate) fn runtime_temp_dir(runtime_id: &str) -> Result<PathBuf, String> {
    if !is_valid_runtime_id(runtime_id) {
        return Err("Runtime ID 无效，无法写入持久环境文件".into());
    }
    Ok(std::env::temp_dir().join("luna-mux").join(runtime_id))
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn sh_env_file(runtime_id: &str) -> Result<PathBuf, String> {
    Ok(runtime_temp_dir(runtime_id)?.join(ENV_FILE_NAME_SH))
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn ps_env_file(runtime_id: &str) -> Result<PathBuf, String> {
    Ok(runtime_temp_dir(runtime_id)?.join(ENV_FILE_NAME_PS))
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn write_environment_for_target(
    runtime_id: &str,
    target_id: &str,
    environment: &RuntimeEnvironment,
) -> Result<PathBuf, String> {
    write_runtime_owner(runtime_id)?;
    let directory = runtime_temp_dir(runtime_id)?;
    create_private_dir_all(&directory)?;
    let path = if crate::local_pty_backend::is_powershell_target(target_id) {
        ps_env_file(runtime_id)?
    } else {
        sh_env_file(runtime_id)?
    };
    let contents = if crate::local_pty_backend::is_powershell_target(target_id) {
        powershell_environment_contents(environment)
    } else {
        posix_environment_contents(environment)
    };
    write_private_file(&path, contents.as_bytes())?;
    Ok(path)
}

/// Marks a Runtime directory as owned by this Luna Mux desktop process.
///
/// Startup cleanup only removes directories with this marker. This keeps
/// directories created by another still-running Luna Mux instance intact,
/// while allowing crashed instances to be cleaned up on the next start.
pub(crate) fn write_runtime_owner(runtime_id: &str) -> Result<(), String> {
    let directory = runtime_temp_dir(runtime_id)?;
    create_private_dir_all(&directory)?;
    write_private_file(
        &directory.join(RUNTIME_OWNER_FILE_NAME),
        format!("{}\n", std::process::id()).as_bytes(),
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn posix_environment_contents(environment: &RuntimeEnvironment) -> String {
    let mut contents = String::new();
    if let Some(value) = environment.hook_endpoint.as_deref() {
        contents.push_str(&format!(
            "export LUNA_MUX_HOOK_ENDPOINT={}\n",
            posix_shell_quote(value)
        ));
    }
    if let Some(value) = environment.hook_authorization.as_deref() {
        contents.push_str(&format!(
            "export LUNA_MUX_HOOK_AUTHORIZATION={}\n",
            posix_shell_quote(value)
        ));
    }
    if let Some(value) = environment.mcp_endpoint.as_deref() {
        contents.push_str(&format!(
            "export LUNA_MUX_MCP_ENDPOINT={}\n",
            posix_shell_quote(value)
        ));
    }
    if let Some(value) = environment.mcp_authorization.as_deref() {
        contents.push_str(&format!(
            "export LUNA_MUX_MCP_AUTHORIZATION={}\n",
            posix_shell_quote(value)
        ));
    }
    if let Some(value) = environment.browser_bridge_credentials.as_deref() {
        contents.push_str(&format!(
            "export LUNA_MUX_BROWSER_BRIDGE_CREDENTIALS={}\n",
            posix_shell_quote(value)
        ));
    }
    if let Some(value) = environment.browser_cdp_port {
        contents.push_str(&format!("export LUNA_MUX_BROWSER_CDP_PORT={value}\n"));
    }
    contents
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn powershell_environment_contents(environment: &RuntimeEnvironment) -> String {
    let mut contents = String::new();
    for (name, value) in [
        (
            "LUNA_MUX_HOOK_ENDPOINT",
            environment.hook_endpoint.as_deref(),
        ),
        (
            "LUNA_MUX_HOOK_AUTHORIZATION",
            environment.hook_authorization.as_deref(),
        ),
        ("LUNA_MUX_MCP_ENDPOINT", environment.mcp_endpoint.as_deref()),
        (
            "LUNA_MUX_MCP_AUTHORIZATION",
            environment.mcp_authorization.as_deref(),
        ),
        (
            "LUNA_MUX_BROWSER_BRIDGE_CREDENTIALS",
            environment.browser_bridge_credentials.as_deref(),
        ),
    ] {
        if let Some(value) = value {
            contents.push_str(&format!("$env:{name} = {}\n", powershell_quote(value)));
        }
    }
    if let Some(value) = environment.browser_cdp_port {
        contents.push_str(&format!("$env:LUNA_MUX_BROWSER_CDP_PORT = '{value}'\n"));
    }
    contents
}

pub(crate) fn cleanup_stale_runtime_dirs() {
    let root = std::env::temp_dir().join("luna-mux");
    cleanup_stale_runtime_dirs_at(&root, process_is_alive);
}

fn cleanup_stale_runtime_dirs_at(root: &Path, is_process_alive: impl Fn(u32) -> bool) {
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == "agent-browser" || name == HOOK_AUTH_DIR_NAME {
            continue;
        }
        let owner_path = path.join(RUNTIME_OWNER_FILE_NAME);
        let Ok(owner) = fs::read_to_string(owner_path) else {
            // Runtime directories created by older versions have no owner
            // metadata. Preserve them rather than risking a live Runtime.
            continue;
        };
        let Ok(pid) = owner.trim().parse::<u32>() else {
            continue;
        };
        if !is_process_alive(pid) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProcessLiveness {
    Alive,
    Exited,
    Unknown,
}

impl ProcessLiveness {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Exited => "exited",
            Self::Unknown => "unknown",
        }
    }
}

fn process_is_alive(pid: u32) -> bool {
    !matches!(process_liveness(pid), ProcessLiveness::Exited)
}

#[cfg(windows)]
pub(crate) fn process_liveness(pid: u32) -> ProcessLiveness {
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    use windows::core::HRESULT;

    if pid == 0 {
        return ProcessLiveness::Exited;
    }
    // A process handle can still be opened after a process exits, so inspect
    // its exit code instead of treating OpenProcess success as liveness.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(error) => {
            // Access denied or another inconclusive error must not make one
            // Luna Mux instance delete files owned by another instance.
            return if error.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) {
                ProcessLiveness::Exited
            } else {
                ProcessLiveness::Unknown
            };
        }
    };
    let mut exit_code = 1_u32;
    let status = match unsafe { GetExitCodeProcess(handle, &mut exit_code) } {
        Ok(()) if exit_code == STILL_ACTIVE.0 as u32 => ProcessLiveness::Alive,
        Ok(()) => ProcessLiveness::Exited,
        Err(_) => ProcessLiveness::Unknown,
    };
    let _ = unsafe { CloseHandle(handle) };
    status
}

#[cfg(unix)]
pub(crate) fn process_liveness(pid: u32) -> ProcessLiveness {
    if pid == 0 {
        return ProcessLiveness::Exited;
    }
    // The desktop process and the cleanup process run as the same user, so a
    // successful zero-signal probe is sufficient and avoids spawning a shell.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return ProcessLiveness::Alive;
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => ProcessLiveness::Exited,
        Some(libc::EPERM) => ProcessLiveness::Alive,
        _ => ProcessLiveness::Unknown,
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn process_liveness(_pid: u32) -> ProcessLiveness {
    ProcessLiveness::Unknown
}

fn is_valid_runtime_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_reported_alive() {
        assert_eq!(process_liveness(std::process::id()), ProcessLiveness::Alive);
    }

    fn test_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("luna-mux-runtime-env-{name}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn posix_environment_quotes_all_supported_values() {
        let environment = RuntimeEnvironment {
            hook_endpoint: Some("http://127.0.0.1:43127/v1/hooks".into()),
            hook_authorization: Some("lmxh_hook-secret".into()),
            mcp_endpoint: Some("http://127.0.0.1:43128/mcp".into()),
            mcp_authorization: Some("lmx_control-secret".into()),
            browser_bridge_credentials: Some("/tmp/browser-bridge.json".into()),
            browser_cdp_port: Some(43129),
        };
        let contents = posix_environment_contents(&environment);
        assert!(
            contents.contains("export LUNA_MUX_HOOK_ENDPOINT='http://127.0.0.1:43127/v1/hooks'")
        );
        assert!(contents.contains("export LUNA_MUX_HOOK_AUTHORIZATION='lmxh_hook-secret'"));
        assert!(contents.contains("export LUNA_MUX_MCP_ENDPOINT='http://127.0.0.1:43128/mcp'"));
        assert!(contents.contains("export LUNA_MUX_MCP_AUTHORIZATION='lmx_control-secret'"));
        assert!(
            contents
                .contains("export LUNA_MUX_BROWSER_BRIDGE_CREDENTIALS='/tmp/browser-bridge.json'")
        );
        assert!(contents.contains("export LUNA_MUX_BROWSER_CDP_PORT=43129"));
    }

    #[test]
    fn runtime_directory_names_cannot_escape_temp_root() {
        assert!(is_valid_runtime_id("0198af43-f96e-7161-87a1-cf2f1c181294"));
        assert!(!is_valid_runtime_id("../runtime-1"));
        assert!(!is_valid_runtime_id("runtime/1"));
        assert!(!is_valid_runtime_id(""));
    }

    #[test]
    fn stale_cleanup_preserves_live_and_unowned_runtime_directories() {
        let root = test_root("preserve");
        let live = root.join("live");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join(RUNTIME_OWNER_FILE_NAME), "42\n").unwrap();
        let unowned = root.join("unowned");
        fs::create_dir_all(&unowned).unwrap();
        cleanup_stale_runtime_dirs_at(&root, |pid| pid == 42);
        assert!(live.is_dir());
        assert!(unowned.is_dir());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stale_cleanup_removes_runtime_owned_by_exited_process() {
        let root = test_root("remove");
        let stale = root.join("stale");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join(RUNTIME_OWNER_FILE_NAME), "42\n").unwrap();
        cleanup_stale_runtime_dirs_at(&root, |_| false);
        assert!(!stale.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn process_probe_recognizes_current_process() {
        assert!(process_is_alive(std::process::id()));
        assert!(!process_is_alive(0));
    }
}
