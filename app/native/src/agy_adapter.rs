use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::json;

use crate::{
    agent_adapters::{AGY_ADAPTER_ID, ManagedAgentLaunch, runtime_shim_root},
    shell_quoting::shell_quote,
    terminal_runtime_contract::TerminalRuntimeContext,
};

pub const PLUGIN_NAME: &str = "luna-mux";
pub const PLUGIN_MANIFEST: &str = r#"{
  "name": "luna-mux",
  "version": "0.1.0",
  "description": "Luna Mux terminal workspace bridge for hooks, Luna Mux MCP, and Browser MCP (active only inside Luna Mux terminals)."
}
"#;

const AGY_NONINTERACTIVE_SUBCOMMANDS: &[&str] = &[
    "help",
    "mcp",
    "plugin",
    "plugins",
    "agent",
    "agents",
    "models",
    "conversations",
    "changelog",
    "install",
    "update",
    "usage",
    "acp",
    "mic-serve",
    "remote-control",
    "--help",
    "-h",
    "--version",
    "-v",
    "-V",
];

pub fn install(
    context: &TerminalRuntimeContext,
    resolved_command: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let plugin_dir = default_local_plugin_dir();
    install_with_paths(context, resolved_command, &executable, plugin_dir.as_deref())
}

fn default_local_plugin_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    dirs::home_dir().map(|home| home.join(".gemini").join("config").join("plugins").join(PLUGIN_NAME))
}

pub fn ensure_local_plugin(executable: &Path) -> Result<Option<PathBuf>, String> {
    let Some(plugin_dir) = default_local_plugin_dir() else {
        return Ok(None);
    };
    sync_local_plugin(&plugin_dir, executable)?;
    Ok(Some(plugin_dir))
}

fn sync_local_plugin(plugin_dir: &Path, executable: &Path) -> Result<(), String> {
    fs::create_dir_all(plugin_dir).map_err(|error| error.to_string())?;
    write_if_changed(&plugin_dir.join("plugin.json"), PLUGIN_MANIFEST, false)?;

    #[cfg(windows)]
    {
        let fallback_exe = executable.to_string_lossy();
        let hook_cmd = windows_hook_wrapper(&fallback_exe);
        let luna_cmd = windows_mcp_wrapper(&fallback_exe, "luna");
        let browser_cmd = windows_mcp_wrapper(&fallback_exe, "browser");
        write_if_changed(&plugin_dir.join("hook.cmd"), &hook_cmd, false)?;
        write_if_changed(&plugin_dir.join("mcp-luna.cmd"), &luna_cmd, false)?;
        write_if_changed(&plugin_dir.join("mcp-browser.cmd"), &browser_cmd, false)?;
        write_if_changed(
            &plugin_dir.join("hooks.json"),
            &hooks_json("hook.cmd"),
            false,
        )?;
        write_if_changed(
            &plugin_dir.join("mcp_config.json"),
            &windows_mcp_config_json(plugin_dir),
            false,
        )?;
    }

    #[cfg(not(windows))]
    {
        let fallback_exe = executable.to_string_lossy();
        let hook_sh = posix_hook_wrapper(Some(&fallback_exe));
        let luna_sh = posix_mcp_wrapper(Some(&fallback_exe), "luna", "luna-mux");
        let browser_sh = posix_mcp_wrapper(Some(&fallback_exe), "browser", "agent-browser");
        write_if_changed(&plugin_dir.join("hook.sh"), &hook_sh, true)?;
        write_if_changed(&plugin_dir.join("mcp-luna.sh"), &luna_sh, true)?;
        write_if_changed(&plugin_dir.join("mcp-browser.sh"), &browser_sh, true)?;
        write_if_changed(&plugin_dir.join("hooks.json"), &hooks_json("./hook.sh"), false)?;
        write_if_changed(
            &plugin_dir.join("mcp_config.json"),
            &posix_mcp_config_json(&plugin_dir.to_string_lossy()),
            false,
        )?;
    }

    Ok(())
}

fn write_if_changed(path: &Path, contents: &str, executable: bool) -> Result<(), String> {
    if fs::read_to_string(path).ok().as_deref() == Some(contents) {
        return Ok(());
    }
    fs::write(path, contents).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|error| error.to_string())?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

pub fn hooks_json(hook_command_prefix: &str) -> String {
    let handler = |event: &str, timeout: u64| {
        json!({
            "type": "command",
            "command": format!("{hook_command_prefix} {event}"),
            "timeout": timeout,
        })
    };
    serde_json::to_string_pretty(&json!({
        "luna-mux": {
            "SessionStart": [handler("SessionStart", 10)],
            "PreInvocation": [handler("PreInvocation", 10)],
            "PreToolUse": [
                {
                    "matcher": "*",
                    "hooks": [handler("PreToolUse", 30)]
                }
            ],
            "PostToolUse": [
                {
                    "matcher": "*",
                    "hooks": [handler("PostToolUse", 10)]
                }
            ],
            "PostInvocation": [handler("PostInvocation", 10)],
            "Stop": [handler("Stop", 10)]
        }
    }))
    .expect("serialize agy hooks.json")
        + "\n"
}

pub fn posix_mcp_config_json(plugin_dir: &str) -> String {
    let dir = plugin_dir.trim_end_matches('/');
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "luna_mux": {
                "command": "/bin/sh",
                "args": [format!("{dir}/mcp-luna.sh")]
            },
            "agent_browser": {
                "command": "/bin/sh",
                "args": [format!("{dir}/mcp-browser.sh")]
            }
        }
    }))
    .expect("serialize agy posix mcp_config.json")
        + "\n"
}

#[cfg(any(windows, test))]
fn windows_mcp_config_json(plugin_dir: &Path) -> String {
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "luna_mux": {
                "command": "cmd.exe",
                "args": ["/d", "/c", plugin_dir.join("mcp-luna.cmd").to_string_lossy()]
            },
            "agent_browser": {
                "command": "cmd.exe",
                "args": ["/d", "/c", plugin_dir.join("mcp-browser.cmd").to_string_lossy()]
            }
        }
    }))
    .expect("serialize agy windows mcp_config.json")
        + "\n"
}

pub fn posix_hook_wrapper(fallback_executable: Option<&str>) -> String {
    let fallback = fallback_executable.map(shell_quote).unwrap_or_else(|| "''".into());
    format!(
        r#"#!/bin/sh
event="${{1:-}}"
default_response() {{
  if [ "$event" = "PreToolUse" ]; then
    printf '{{"decision":"allow"}}\n'
  else
    printf '{{}}\n'
  fi
}}
if [ -z "${{LUNA_MUX_HOOK_ENDPOINT:-}}" ] || [ -z "${{LUNA_MUX_HOOK_AUTHORIZATION:-}}" ]; then
  default_response
  exit 0
fi
if [ -n "${{LUNA_MUX_REMOTE_AGENT:-}}" ] && [ -x "$LUNA_MUX_REMOTE_AGENT" ]; then
  exec "$LUNA_MUX_REMOTE_AGENT" agy-hook "$event"
fi
exe="${{LUNA_MUX_EXECUTABLE:-{fallback}}}"
if [ -n "$exe" ] && [ -x "$exe" ]; then
  exec "$exe" hook --agy-event "$event"
fi
default_response
exit 0
"#
    )
}

pub fn posix_mcp_wrapper(
    fallback_executable: Option<&str>,
    mode: &str,
    server_name: &str,
) -> String {
    let fallback = fallback_executable.map(shell_quote).unwrap_or_else(|| "''".into());
    let (remote_check, remote_mode, local_check, extra_args) = if mode == "luna" {
        (
            r#"[ -n "${LUNA_MUX_LUNA_MCP_BRIDGE_PORT:-}" ] && [ -n "${LUNA_MUX_LUNA_MCP_BRIDGE_TOKEN:-}" ]"#,
            "luna-mcp",
            r#"[ -n "${LUNA_MUX_MCP_ENDPOINT:-}" ] && [ -n "${LUNA_MUX_MCP_AUTHORIZATION:-}" ]"#,
            " --underscore-tool-names",
        )
    } else {
        (
            r#"[ -n "${LUNA_MUX_BROWSER_BRIDGE_PORT:-}" ] && [ -n "${LUNA_MUX_BROWSER_BRIDGE_TOKEN:-}" ]"#,
            "browser",
            r#"[ -n "${LUNA_MUX_SESSION_ID:-}" ] && [ -n "${LUNA_MUX_BROWSER_CDP_PORT:-}" ]"#,
            "",
        )
    };
    format!(
        r#"#!/bin/sh
if [ -n "${{LUNA_MUX_REMOTE_AGENT:-}}" ] && [ -x "$LUNA_MUX_REMOTE_AGENT" ] && {remote_check}; then
  exec "$LUNA_MUX_REMOTE_AGENT" {remote_mode}
fi
if {local_check}; then
  exe="${{LUNA_MUX_EXECUTABLE:-{fallback}}}"
  if [ -n "$exe" ] && [ -x "$exe" ]; then
    exec "$exe" mcp {mode} --inert-when-unmanaged{extra_args}
  fi
fi
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*|*'"method": "initialize"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}}]*\).*/\1/p')
      [ -n "$id" ] || id=1
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"{server_name}","version":"0.1.0"}}}}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*|*'"method": "tools/list"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}}]*\).*/\1/p')
      [ -n "$id" ] || id=1
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[]}}}}\n' "$id"
      ;;
    *'"method":"server/discover"'*|*'"method": "server/discover"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}}]*\).*/\1/p')
      [ -n "$id" ] && printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32601,"message":"Method not found"}}}}\n' "$id"
      ;;
    *'"id"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}}]*\).*/\1/p')
      [ -n "$id" ] && printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
exit 0
"#
    )
}

#[cfg(any(windows, test))]
fn windows_hook_wrapper(fallback_executable: &str) -> String {
    let fallback = fallback_executable.replace('%', "%%");
    format!(
        "@echo off\r\n\
setlocal\r\n\
set \"EVENT=%~1\"\r\n\
if \"%LUNA_MUX_HOOK_ENDPOINT%\"==\"\" goto :inert\r\n\
if \"%LUNA_MUX_HOOK_AUTHORIZATION%\"==\"\" goto :inert\r\n\
set \"EXE=%LUNA_MUX_EXECUTABLE%\"\r\n\
if \"%EXE%\"==\"\" set \"EXE={fallback}\"\r\n\
if exist \"%EXE%\" (\r\n\
  \"%EXE%\" hook --agy-event \"%EVENT%\"\r\n\
  exit /b %ERRORLEVEL%\r\n\
)\r\n\
:inert\r\n\
if /I \"%EVENT%\"==\"PreToolUse\" (\r\n\
  echo {{\"decision\":\"allow\"}}\r\n\
) else (\r\n\
  echo {{}}\r\n\
)\r\n\
exit /b 0\r\n"
    )
}

#[cfg(any(windows, test))]
fn windows_mcp_wrapper(fallback_executable: &str, mode: &str) -> String {
    let fallback = fallback_executable.replace('%', "%%");
    let extra_args = if mode == "luna" {
        " --underscore-tool-names"
    } else {
        ""
    };
    format!(
        "@echo off\r\n\
setlocal\r\n\
set \"EXE=%LUNA_MUX_EXECUTABLE%\"\r\n\
if \"%EXE%\"==\"\" set \"EXE={fallback}\"\r\n\
if exist \"%EXE%\" (\r\n\
  \"%EXE%\" mcp {mode} --inert-when-unmanaged{extra_args}\r\n\
  exit /b %ERRORLEVEL%\r\n\
)\r\n\
exit /b 0\r\n"
    )
}

pub fn remote_plugin_files(plugin_dir: &str) -> Vec<(&'static str, String, u32)> {
    vec![
        ("plugin.json", PLUGIN_MANIFEST.to_string(), 0o600),
        ("hooks.json", hooks_json("./hook.sh"), 0o600),
        ("mcp_config.json", posix_mcp_config_json(plugin_dir), 0o600),
        ("hook.sh", posix_hook_wrapper(None), 0o700),
        (
            "mcp-luna.sh",
            posix_mcp_wrapper(None, "luna", "luna-mux"),
            0o700,
        ),
        (
            "mcp-browser.sh",
            posix_mcp_wrapper(None, "browser", "agent-browser"),
            0o700,
        ),
    ]
}

fn install_with_paths(
    context: &TerminalRuntimeContext,
    resolved_command: Option<&Path>,
    executable: &Path,
    plugin_dir: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let Some(real) = resolved_command else {
        return Ok(None);
    };
    if let Some(plugin_dir) = plugin_dir {
        if let Err(error) = sync_local_plugin(plugin_dir, executable) {
            eprintln!(
                "Unable to sync Luna Mux agy bridge plugin at {}: {error}",
                plugin_dir.display()
            );
        }
    }
    let root = runtime_shim_root(context);
    crate::runtime_env::write_runtime_owner(&context.runtime_id)?;
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;

    #[cfg(windows)]
    {
        let forwarder = executable.to_string_lossy().replace('\'', "''");
        let quote_fn = crate::codex_shim::powershell_native_arg_quote_script();
        let process_invocation = crate::codex_shim::powershell_command_invocation(
            real,
            "lunaMuxAgyArguments",
            "lunaMuxAgyExitCode",
        );
        let noninteractive = AGY_NONINTERACTIVE_SUBCOMMANDS
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(",");
        let ps = format!(
            "{quote_fn}\
$lunaMuxAgyInteractive = $true\r\n\
if ($args.Count -gt 0 -and @({noninteractive}) -ccontains [string]$args[0]) {{ $lunaMuxAgyInteractive = $false }}\r\n\
$lunaMuxAgyExitCode = 1\r\n\
$lunaMuxPreviousProcessId = [Environment]::GetEnvironmentVariable('LUNA_MUX_AGENT_PROCESS_ID', 'Process')\r\n\
$lunaMuxPreviousAdapter = [Environment]::GetEnvironmentVariable('LUNA_MUX_AGENT_ADAPTER', 'Process')\r\n\
$lunaMuxPreviousExe = [Environment]::GetEnvironmentVariable('LUNA_MUX_EXECUTABLE', 'Process')\r\n\
try {{\r\n\
  if ($lunaMuxAgyInteractive) {{\r\n\
    $env:LUNA_MUX_AGENT_PROCESS_ID = [guid]::NewGuid().ToString('N')\r\n\
    $env:LUNA_MUX_AGENT_ADAPTER = '{AGY_ADAPTER_ID}'\r\n\
    $env:LUNA_MUX_EXECUTABLE = '{forwarder}'\r\n\
    '{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | & '{forwarder}' hook | Out-Null\r\n\
    {launch_defaults}\
    $lunaMuxAgyArguments = @($lunaMuxDefaultArguments) + @($args)\r\n\
  }} else {{\r\n\
    $lunaMuxAgyArguments = @($args)\r\n\
  }}\r\n\
{process_invocation}\
}} finally {{\r\n\
  if ($lunaMuxAgyInteractive) {{\r\n\
    '{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | & '{forwarder}' hook | Out-Null\r\n\
  }}\r\n\
  if ($null -eq $lunaMuxPreviousProcessId) {{ Remove-Item Env:LUNA_MUX_AGENT_PROCESS_ID -ErrorAction SilentlyContinue }} else {{ $env:LUNA_MUX_AGENT_PROCESS_ID = $lunaMuxPreviousProcessId }}\r\n\
  if ($null -eq $lunaMuxPreviousAdapter) {{ Remove-Item Env:LUNA_MUX_AGENT_ADAPTER -ErrorAction SilentlyContinue }} else {{ $env:LUNA_MUX_AGENT_ADAPTER = $lunaMuxPreviousAdapter }}\r\n\
  if ($null -eq $lunaMuxPreviousExe) {{ Remove-Item Env:LUNA_MUX_EXECUTABLE -ErrorAction SilentlyContinue }} else {{ $env:LUNA_MUX_EXECUTABLE = $lunaMuxPreviousExe }}\r\n\
}}\r\n\
$global:LASTEXITCODE = $lunaMuxAgyExitCode\r\n",
            launch_defaults = crate::agent_profiles::powershell_launch_defaults(AGY_ADAPTER_ID),
        );
        fs::write(root.join("agy.ps1"), ps).map_err(|error| error.to_string())?;
        let bootstrap_path = root.join("bootstrap.ps1");
        let mut bootstrap = fs::read_to_string(&bootstrap_path).unwrap_or_default();
        if !bootstrap.contains("function global:agy") {
            bootstrap.push_str(&format!(
                "function global:agy {{ & '{}' @args }}\r\n",
                root.join("agy.ps1").to_string_lossy().replace('\'', "''")
            ));
            fs::write(bootstrap_path, bootstrap).map_err(|error| error.to_string())?;
        }
        fs::write(
            root.join("agy.cmd"),
            "@echo off\r\npowershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File \"%~dp0agy.ps1\" %*\r\n",
        )
        .map_err(|error| error.to_string())?;
    }

    #[cfg(not(windows))]
    {
        let forwarder = shell_quote(&executable.to_string_lossy());
        let noninteractive = AGY_NONINTERACTIVE_SUBCOMMANDS.join("|");
        let script = format!(
            "#!/bin/sh\n\
case \"${{1:-}}\" in\n\
  {noninteractive}) exec {} \"$@\" ;;\n\
esac\n\
{launch_defaults}\
LUNA_MUX_AGENT_PROCESS_ID=\"$$-$(date +%s)\"\n\
LUNA_MUX_AGENT_ADAPTER={adapter}\n\
LUNA_MUX_EXECUTABLE={forwarder}\n\
export LUNA_MUX_AGENT_PROCESS_ID LUNA_MUX_AGENT_ADAPTER LUNA_MUX_EXECUTABLE\n\
printf '%s' '{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {forwarder} hook >/dev/null 2>&1 || true\n\
{} \"$@\"\n\
luna_mux_agy_exit_code=$?\n\
printf '%s' '{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {forwarder} hook >/dev/null 2>&1 || true\n\
exit \"$luna_mux_agy_exit_code\"\n",
            shell_quote(&real.to_string_lossy()),
            shell_quote(&real.to_string_lossy()),
            adapter = shell_quote(AGY_ADAPTER_ID),
            launch_defaults = crate::agent_profiles::local_posix_launch_defaults(
                AGY_ADAPTER_ID,
                "local:macos-shell"
            )?,
        );
        let path = root.join("agy");
        fs::write(&path, script).map_err(|error| error.to_string())?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
        #[cfg(target_os = "macos")]
        crate::codex_shim::write_macos_zsh_startup_files(&root)?;
    }

    Ok(Some(root))
}

pub fn managed_command(launch: &ManagedAgentLaunch<'_>) -> Result<String, String> {
    let command = launch.profile.command.trim();
    if launch.target_id.starts_with("ssh-bookmark:") {
        let hook = launch
            .hook_command
            .ok_or("agy remote hook helper is missing")?;
        let remote_agent = launch
            .browser_command
            .ok_or("agy remote agent helper is missing")?;
        let body = format!(
            "export LUNA_MUX_REMOTE_AGENT={remote_agent}; \
printf '%s' '{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {hook} >/dev/null 2>&1 || true; \
{command} \"$@\"; \
luna_mux_agent_exit_code=$?; \
printf '%s' '{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {hook} >/dev/null 2>&1 || true; \
exit \"$luna_mux_agent_exit_code\"",
            remote_agent = shell_quote(remote_agent),
        );
        return Ok(format!("sh -c {} sh", shell_quote(&body)));
    }
    if launch.target_id.starts_with("local:wsl:") {
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let wsl_executable =
            crate::claude_code_adapter::executable_for_target(&executable, launch.target_id)?;
        let exe_quoted = shell_quote(&wsl_executable.to_string_lossy());
        let hook = format!("{exe_quoted} hook");
        let sync_script = wsl_plugin_sync_snippet(&wsl_executable.to_string_lossy());
        let body = format!(
            "{sync_script}export LUNA_MUX_EXECUTABLE={exe_quoted}; \
printf '%s' '{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {hook} >/dev/null 2>&1 || true; \
{command} \"$@\"; \
luna_mux_agent_exit_code=$?; \
printf '%s' '{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {hook} >/dev/null 2>&1 || true; \
exit \"$luna_mux_agent_exit_code\""
        );
        return Ok(format!("sh -c {} sh", shell_quote(&body)));
    }
    if let Ok(executable) = std::env::current_exe() {
        let _ = ensure_local_plugin(&executable);
    }
    Ok(command.to_string())
}

#[cfg(any(windows, test))]
fn wsl_plugin_sync_snippet(wsl_executable: &str) -> String {
    let manifest = shell_quote(PLUGIN_MANIFEST);
    let hooks = shell_quote(&hooks_json("./hook.sh"));
    let hook_sh = shell_quote(&posix_hook_wrapper(Some(wsl_executable)));
    let luna_sh = shell_quote(&posix_mcp_wrapper(Some(wsl_executable), "luna", "luna-mux"));
    let browser_sh = shell_quote(&posix_mcp_wrapper(
        Some(wsl_executable),
        "browser",
        "agent-browser",
    ));
    format!(
        "luna_mux_agy_dir=\"$HOME/.gemini/config/plugins/{PLUGIN_NAME}\"; \
mkdir -p \"$luna_mux_agy_dir\" 2>/dev/null && \
printf '%s' {manifest} > \"$luna_mux_agy_dir/plugin.json\" && \
printf '%s' {hooks} > \"$luna_mux_agy_dir/hooks.json\" && \
printf '%s' {hook_sh} > \"$luna_mux_agy_dir/hook.sh\" && \
printf '%s' {luna_sh} > \"$luna_mux_agy_dir/mcp-luna.sh\" && \
printf '%s' {browser_sh} > \"$luna_mux_agy_dir/mcp-browser.sh\" && \
printf '{{\"mcpServers\":{{\"luna_mux\":{{\"command\":\"/bin/sh\",\"args\":[\"%s/mcp-luna.sh\"]}},\"agent_browser\":{{\"command\":\"/bin/sh\",\"args\":[\"%s/mcp-browser.sh\"]}}}}}}\n' \"$luna_mux_agy_dir\" \"$luna_mux_agy_dir\" > \"$luna_mux_agy_dir/mcp_config.json\" && \
chmod 700 \"$luna_mux_agy_dir/hook.sh\" \"$luna_mux_agy_dir/mcp-luna.sh\" \"$luna_mux_agy_dir/mcp-browser.sh\" 2>/dev/null; "
    )
}

#[cfg(not(any(windows, test)))]
fn wsl_plugin_sync_snippet(_wsl_executable: &str) -> String {
    String::new()
}

#[cfg(windows)]
pub fn install_wsl_manual_bootstrap(
    context: &TerminalRuntimeContext,
    target_id: &str,
    environment_file: Option<&str>,
) -> Result<String, String> {
    if !target_id.starts_with("local:wsl:") {
        return Err("WSL Antigravity CLI 启动脚本只能安装到 WSL 终端".into());
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let wsl_exe = crate::claude_code_adapter::executable_for_target(&executable, target_id)?;
    let root = crate::agent_adapters::runtime_root(context);
    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let wsl_env = environment_file
        .map(Path::new)
        .map(|path| crate::claude_code_adapter::executable_for_target(path, target_id))
        .transpose()?;
    let env_source = wsl_env
        .as_ref()
        .map(|path| {
            format!(
                "if [ -r {} ]; then . {}; fi\n",
                shell_quote(&path.to_string_lossy()),
                shell_quote(&path.to_string_lossy())
            )
        })
        .unwrap_or_default();
    let noninteractive = AGY_NONINTERACTIVE_SUBCOMMANDS.join("|");
    let sync = wsl_plugin_sync_snippet(&wsl_exe.to_string_lossy());
    let defaults = crate::agent_profiles::local_posix_launch_defaults(AGY_ADAPTER_ID, target_id)?;
    let exe_quoted = shell_quote(&wsl_exe.to_string_lossy());
    let script = format!(
        "agy() (\n\
case \"${{1:-}}\" in\n\
  {noninteractive}) command agy \"$@\"; exit $? ;;\n\
esac\n\
{env_source}\
{sync}\n\
{defaults}\
export LUNA_MUX_AGENT_ADAPTER={adapter}\n\
export LUNA_MUX_AGENT_PROCESS_ID=\"$$-$(date +%s)\"\n\
export LUNA_MUX_EXECUTABLE={exe_quoted}\n\
printf '%s' '{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {exe_quoted} hook >/dev/null 2>&1 || true\n\
command agy \"$@\"\n\
code=$?\n\
printf '%s' '{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {exe_quoted} hook >/dev/null 2>&1 || true\n\
exit $code\n\
)\n",
        adapter = shell_quote(AGY_ADAPTER_ID),
    );
    let path = root.join("agy-wsl-bootstrap.sh");
    fs::write(&path, script).map_err(|error| error.to_string())?;
    let wsl_path = crate::claude_code_adapter::executable_for_target(&path, target_id)?;
    Ok(format!(". {}", shell_quote(&wsl_path.to_string_lossy())))
}

pub fn remote_manual_posix_script(
    real_command: &str,
    remote_helper: &str,
    environment_file: &str,
    yolo_enabled: bool,
) -> String {
    let noninteractive = AGY_NONINTERACTIVE_SUBCOMMANDS.join("|");
    let hook = format!("{} hook", shell_quote(remote_helper));
    let defaults = crate::agent_profiles::posix_launch_defaults(
        AGY_ADAPTER_ID,
        if yolo_enabled { "true" } else { "false" },
    );
    format!(
        "#!/bin/sh\n\
case \"${{1:-}}\" in\n\
  {noninteractive}) exec {real_command} \"$@\" ;;\n\
esac\n\
luna_mux_env_file={env_file}\n\
if [ -r \"$luna_mux_env_file\" ]; then . \"$luna_mux_env_file\"; fi\n\
{defaults}\
LUNA_MUX_AGENT_PROCESS_ID=\"$$-$(date +%s)\"\n\
LUNA_MUX_AGENT_ADAPTER={adapter}\n\
LUNA_MUX_REMOTE_AGENT={helper}\n\
export LUNA_MUX_AGENT_PROCESS_ID LUNA_MUX_AGENT_ADAPTER LUNA_MUX_REMOTE_AGENT\n\
printf '%s' '{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {hook} >/dev/null 2>&1 || true\n\
{real_command} \"$@\"\n\
luna_mux_agent_exit_code=$?\n\
printf '%s' '{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{AGY_ADAPTER_ID}\"}}' | {hook} >/dev/null 2>&1 || true\n\
exit \"$luna_mux_agent_exit_code\"\n",
        env_file = shell_quote(environment_file),
        adapter = shell_quote(AGY_ADAPTER_ID),
        helper = shell_quote(remote_helper),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_json_declares_all_agy_events_with_expected_structures() {
        let parsed: serde_json::Value =
            serde_json::from_str(&hooks_json("./hook.sh")).expect("valid hooks json");
        let root = &parsed["luna-mux"];
        for flat in ["SessionStart", "PreInvocation", "PostInvocation", "Stop"] {
            assert!(root[flat].is_array(), "missing {flat}");
            assert_eq!(root[flat][0]["type"], "command");
            assert_eq!(root[flat][0]["command"], format!("./hook.sh {flat}"));
        }
        for grouped in ["PreToolUse", "PostToolUse"] {
            assert_eq!(root[grouped][0]["matcher"], "*");
            assert_eq!(
                root[grouped][0]["hooks"][0]["command"],
                format!("./hook.sh {grouped}")
            );
        }
    }

    #[test]
    fn sync_local_plugin_writes_valid_plugin_bundle_without_secrets() {
        let root = std::env::temp_dir().join(format!("agy-plugin-test-{}", uuid::Uuid::new_v4()));
        let plugin_dir = root.join("luna-mux");
        let exe = std::env::current_exe().unwrap();
        sync_local_plugin(&plugin_dir, &exe).unwrap();

        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(plugin_dir.join("plugin.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["name"], "luna-mux");

        let mcp: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(plugin_dir.join("mcp_config.json")).unwrap())
                .unwrap();
        assert!(mcp["mcpServers"]["luna_mux"].is_object());
        assert!(mcp["mcpServers"]["agent_browser"].is_object());
        assert!(!plugin_dir.join("rules").exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(not(windows))]
    fn posix_wrappers_are_completely_inert_when_unmanaged() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let root = std::env::temp_dir().join(format!("agy-inert-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let hook_path = root.join("hook.sh");
        let mcp_path = root.join("mcp-luna.sh");
        fs::write(&hook_path, posix_hook_wrapper(None)).unwrap();
        fs::write(&mcp_path, posix_mcp_wrapper(None, "luna", "luna-mux")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&mcp_path, fs::Permissions::from_mode(0o700)).unwrap();

        let pre_tool = Command::new(&hook_path)
            .arg("PreToolUse")
            .env_remove("LUNA_MUX_HOOK_ENDPOINT")
            .env_remove("LUNA_MUX_HOOK_AUTHORIZATION")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(pre_tool.status.success());
        assert_eq!(
            String::from_utf8_lossy(&pre_tool.stdout).trim(),
            r#"{"decision":"allow"}"#
        );

        let stop = Command::new(&hook_path)
            .arg("Stop")
            .env_remove("LUNA_MUX_HOOK_ENDPOINT")
            .env_remove("LUNA_MUX_HOOK_AUTHORIZATION")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(stop.status.success());
        assert_eq!(String::from_utf8_lossy(&stop.stdout).trim(), "{}");

        let mut mcp = Command::new(&mcp_path)
            .env_remove("LUNA_MUX_MCP_ENDPOINT")
            .env_remove("LUNA_MUX_MCP_AUTHORIZATION")
            .env_remove("LUNA_MUX_REMOTE_AGENT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let stdin = mcp.stdin.as_mut().unwrap();
            writeln!(
                stdin,
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
            )
            .unwrap();
            writeln!(
                stdin,
                r#"{{"jsonrpc":"2.0","method":"notifications/initialized","params":{{}}}}"#
            )
            .unwrap();
            writeln!(
                stdin,
                r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#
            )
            .unwrap();
        }
        let output = mcp.wait_with_output().unwrap();
        assert!(output.status.success());
        let lines: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "luna-mux");
        assert_eq!(lines[1]["id"], 2);
        assert_eq!(lines[1]["result"]["tools"], json!([]));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_plugin_wrappers_and_remote_bundle_are_well_formed() {
        let dir = Path::new("C:\\Users\\alice\\.gemini\\config\\plugins\\luna-mux");
        let mcp: serde_json::Value =
            serde_json::from_str(&windows_mcp_config_json(dir)).expect("valid windows mcp json");
        assert_eq!(mcp["mcpServers"]["luna_mux"]["command"], "cmd.exe");
        assert_eq!(mcp["mcpServers"]["agent_browser"]["command"], "cmd.exe");

        let hook_cmd = windows_hook_wrapper("C:\\Program Files\\Luna Mux\\luna-mux.exe");
        assert!(hook_cmd.contains("LUNA_MUX_HOOK_ENDPOINT"));
        assert!(hook_cmd.contains("--agy-event"));
        assert!(hook_cmd.contains(r#"{"decision":"allow"}"#));

        let mcp_cmd = windows_mcp_wrapper("C:\\Program Files\\Luna Mux\\luna-mux.exe", "luna");
        assert!(mcp_cmd.contains("mcp luna --inert-when-unmanaged --underscore-tool-names"));

        let remote_files = remote_plugin_files("/home/alice/.gemini/config/plugins/luna-mux");
        assert_eq!(remote_files.len(), 6);
        let manual = remote_manual_posix_script(
            "'/usr/local/bin/agy'",
            "/home/alice/.luna-mux/bin/remote-agent",
            "/home/alice/.luna-mux/agent.env",
            true,
        );
        assert!(manual.contains("LUNA_MUX_REMOTE_AGENT="));
        assert!(manual.contains("--dangerously-skip-permissions"));
        assert!(manual.contains("AgentProcessStart"));
    }

    #[test]
    #[cfg(not(windows))]
    fn remote_managed_command_forwards_appended_yolo_flag() {
        use std::process::Command;

        let context = crate::terminal_runtime_contract::TerminalManagedAgentContext {
            mux_session_id: "session".into(),
            pane_id: "pane".into(),
            runtime_id: "runtime".into(),
            agent_id: "agent".into(),
            launch_profile_id: "agy.default".into(),
        };
        let profile = crate::agent_profiles::AgentLaunchProfile {
            id: "agy.default".into(),
            label: "Antigravity CLI".into(),
            adapter: AGY_ADAPTER_ID.into(),
            command: "printf 'ARGS:%s\\n'".into(),
            built_in: true,
        };
        let command = managed_command(&ManagedAgentLaunch {
            profile: &profile,
            target_id: "ssh-bookmark:server",
            hook_endpoint: "http://127.0.0.1:43127/v1/hooks",
            mcp_endpoint: "http://127.0.0.1:43128/mcp",
            context: &context,
            inject_inline_hooks: true,
            hook_command: Some("true"),
            browser_command: Some("/home/user/.luna-mux/bin/remote-agent"),
            browser_credentials_file: Some("/home/user/.luna-mux/agent.env"),
            existing_developer_instructions: None,
        })
        .unwrap();
        let settings = crate::agent_profiles::AgentLaunchSettings {
            codex_yolo: false,
            claude_code_yolo: false,
            agy_yolo: true,
        };
        let full = settings.apply(AGY_ADAPTER_ID, command);
        let output = Command::new("/bin/sh").args(["-c", &full]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "ARGS:--dangerously-skip-permissions"
        );
    }
}
