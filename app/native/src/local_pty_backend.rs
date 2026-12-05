#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::path::PathBuf;
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use async_trait::async_trait;
use portable_pty::{Child, ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::json;
use uuid::Uuid;

use crate::{
    sessions::Utf8Decoder,
    terminal_backend::{
        TerminalBackend, TerminalBackendResult, TerminalRuntimeEventSink,
        standard_terminal_capabilities,
    },
    terminal_input_diagnostics::TerminalInputDiagnostics,
    terminal_output::{OUTPUT_CAPACITY_BYTES, OutputBuffer},
    terminal_runtime_contract::{
        TerminalCapabilities, TerminalRuntime, TerminalRuntimeCreateRequest, TerminalRuntimeEvent,
        TerminalRuntimeExitEvent, TerminalRuntimeExitReason, TerminalRuntimeOutputReadResult,
        TerminalRuntimeStatus, TerminalRuntimeStatusEvent, TerminalTarget, TerminalTargetKind,
        TerminalTransport,
    },
};

const LOCAL_TARGET_PREFIX: &str = "local:";
const POWERSHELL_TARGET: &str = "local:powershell";
const POWERSHELL5_TARGET: &str = "local:powershell5";
const WSL_TARGET_PREFIX: &str = "local:wsl:";
const LOCAL_PTY_READER_DRAIN_TIMEOUT_MS: u64 = 750;
const MACOS_SHELL_TARGET: &str = "local:macos-shell";
const XTERM_256COLOR: &str = "xterm-256color";
const TRUECOLOR: &str = "truecolor";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A poisoned output mutex means some thread panicked while holding it. Every
/// later lock fails, and the PTY reader thread dies on its next chunk, so the
/// runtime stops producing output for the rest of the process.
const OUTPUT_LOCK_POISONED: &str = "本地 output 锁已损坏";

/// Locks a runtime's output buffer, or reports the poison once per runtime.
///
/// The condition has to be recorded explicitly: an unlocked failure looks
/// exactly like a runtime that simply has nothing to say, and it is the one
/// state the frontend cannot distinguish on its own.
fn try_lock_output<'a>(
    record: &'a RuntimeRecord,
    runtime_id: &str,
    site: &'static str,
    diagnostics: Option<&TerminalInputDiagnostics>,
) -> Option<std::sync::MutexGuard<'a, OutputBuffer>> {
    match record.output.lock() {
        Ok(output) => Some(output),
        Err(_) => {
            if let Some(diagnostics) = diagnostics
                && !record.output_poison_reported.swap(true, Ordering::AcqRel)
            {
                diagnostics.record_runtime_event(
                    runtime_id,
                    "output_lock_poisoned",
                    json!({ "site": site }),
                );
            }
            None
        }
    }
}

fn lock_output<'a>(
    record: &'a RuntimeRecord,
    runtime_id: &str,
    site: &'static str,
    diagnostics: Option<&TerminalInputDiagnostics>,
) -> TerminalBackendResult<std::sync::MutexGuard<'a, OutputBuffer>> {
    try_lock_output(record, runtime_id, site, diagnostics)
        .ok_or_else(|| OUTPUT_LOCK_POISONED.to_string())
}

/// Records a screen rebuild on the runtime that needed it.
///
/// The panic itself is already logged by the global hook, which has no runtime
/// context. This adds the runtime, the call site and whether the screen contents
/// could be restored — the difference between a recoverable parse bug and the
/// frozen pane it used to cause.
fn record_screen_recovery(
    output: &OutputBuffer,
    runtime_id: &str,
    site: &'static str,
    diagnostics: Option<&TerminalInputDiagnostics>,
    before: u64,
) {
    let Some(diagnostics) = diagnostics else {
        return;
    };
    let recoveries = output.screen_recoveries();
    if recoveries == before {
        return;
    }
    diagnostics.record_runtime_event(
        runtime_id,
        "screen_recovered",
        json!({
            "site": site,
            "recoveries": recoveries,
            "degraded": output.degraded_screen_recoveries(),
        }),
    );
}

fn local_pty_reader_drain_timeout() -> Option<std::time::Duration> {
    Some(std::time::Duration::from_millis(
        LOCAL_PTY_READER_DRAIN_TIMEOUT_MS,
    ))
}

struct RuntimeRecord {
    runtime: Mutex<TerminalRuntime>,
    output: Mutex<OutputBuffer>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    process_id: Option<u32>,
    #[cfg(target_os = "macos")]
    process_group_id: Option<i32>,
    paused: AtomicBool,
    close_requested: AtomicBool,
    child_exited: AtomicBool,
    reader_abandoned: AtomicBool,
    reader_done: AtomicBool,
    /// Set once when a poisoned output mutex is first seen, so the failure is
    /// recorded without one line per failed read.
    output_poison_reported: AtomicBool,
}

pub struct InProcessLocalPtyTerminalBackend {
    runtimes: RwLock<HashMap<String, Arc<RuntimeRecord>>>,
    event_sink: Arc<RwLock<Option<TerminalRuntimeEventSink>>>,
    input_diagnostics: RwLock<Option<Arc<TerminalInputDiagnostics>>>,
}

impl InProcessLocalPtyTerminalBackend {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            runtimes: RwLock::new(HashMap::new()),
            event_sink: Arc::new(RwLock::new(None)),
            input_diagnostics: RwLock::new(None),
        })
    }

    pub fn contains_runtime(&self, runtime_id: &str) -> Result<bool, String> {
        Ok(self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .contains_key(runtime_id))
    }

    pub fn set_input_diagnostics(&self, diagnostics: Arc<TerminalInputDiagnostics>) {
        if let Ok(mut slot) = self.input_diagnostics.write() {
            *slot = Some(diagnostics);
        }
    }

    fn diagnostics(&self) -> Option<Arc<TerminalInputDiagnostics>> {
        self.input_diagnostics
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    pub fn is_local_target(target_id: &str) -> bool {
        target_id.starts_with(LOCAL_TARGET_PREFIX)
    }

    pub fn capabilities() -> TerminalCapabilities {
        standard_terminal_capabilities(false)
    }

    fn emit(&self, event: TerminalRuntimeEvent) {
        Self::emit_to_sink(&self.event_sink, event);
    }

    fn emit_to_sink(
        sink: &Arc<RwLock<Option<TerminalRuntimeEventSink>>>,
        event: TerminalRuntimeEvent,
    ) {
        if let Some(sink) = sink.read().expect("local event sink lock").as_ref() {
            sink(event);
        }
    }

    fn command_for_request(
        request: &TerminalRuntimeCreateRequest,
    ) -> TerminalBackendResult<CommandBuilder> {
        if is_powershell_target(&request.target_id) {
            #[cfg(windows)]
            {
                let executable = if request.target_id == POWERSHELL5_TARGET {
                    windows_powershell5_executable().ok_or_else(|| {
                        "未找到 Windows PowerShell 5.1（powershell.exe）".to_string()
                    })?
                } else {
                    windows_powershell7_executable()
                        .ok_or_else(|| "未找到 PowerShell 7（pwsh.exe）".to_string())?
                };
                let mut command = CommandBuilder::new(executable);
                command.args(["-NoLogo", "-NoExit"]);
                if let Some(bootstrap) = request
                    .launch_environment
                    .get("LUNA_MUX_AGENT_BOOTSTRAP")
                    .or_else(|| request.launch_environment.get("LUNA_MUX_CODEX_BOOTSTRAP"))
                    .filter(|value| !value.trim().is_empty())
                {
                    // Profiles are loaded explicitly so the bootstrap runs after fnm and
                    // other profile-managed PATH changes, while still preserving the
                    // standard PowerShell profile order.
                    let script = format!(
                        "{}; . '{}'",
                        crate::agent_command::powershell_profile_load_script(
                            request.target_id == POWERSHELL5_TARGET,
                        ),
                        bootstrap.replace('\'', "''")
                    );
                    command.args(["-NoProfile", "-Command", &script]);
                }
                return Ok(command);
            }
            #[cfg(not(windows))]
            {
                return Err("PowerShell 目标仅在 Windows 上可用".into());
            }
        }
        if let Some(distribution) = request.target_id.strip_prefix(WSL_TARGET_PREFIX) {
            #[cfg(windows)]
            {
                if distribution.trim().is_empty() {
                    return Err("WSL 目标缺少发行版名称".into());
                }
                let mut command = CommandBuilder::new("wsl.exe");
                command.args(["--distribution", distribution]);
                if let Some(cwd) = request
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    command.args(["--cd", cwd]);
                }
                command.args([
                    "--exec",
                    "/bin/sh",
                    "-c",
                    crate::terminal_environment::WSL_COLOR_SHELL,
                ]);
                return Ok(command);
            }
            #[cfg(not(windows))]
            {
                let _ = distribution;
                return Err("WSL 目标仅在 Windows 上可用".into());
            }
        }
        if request.target_id == MACOS_SHELL_TARGET {
            #[cfg(target_os = "macos")]
            {
                let shell = macos_supported_shell()
                    .ok_or_else(|| "未找到受支持的 macOS Shell（zsh 或 bash）".to_string())?;
                let mut command = CommandBuilder::new(shell);
                command.args(["-l"]);
                return Ok(command);
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err("macOS Shell 目标仅在 macOS 上可用".into());
            }
        }
        Err("本地终端目标不存在".into())
    }

    #[cfg(windows)]
    fn discover_wsl_distributions() -> Vec<String> {
        // Reading the per-user WSL registration is effectively instantaneous and
        // does not wake the WSL service. `wsl.exe --list --quiet` can block for a
        // long time while the service or a distribution is cold-starting.
        let Ok(output) = windows_no_window_command("reg.exe")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss",
                "/s",
                "/v",
                "DistributionName",
            ])
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        parse_wsl_registry_output(&decode_windows_command_output(&output.stdout))
    }

    fn spawn_worker(
        runtime_id: String,
        record: Arc<RuntimeRecord>,
        sink: Arc<RwLock<Option<TerminalRuntimeEventSink>>>,
        mut reader: Box<dyn Read + Send>,
        mut child: Box<dyn Child + Send + Sync>,
        reader_drain_timeout: Option<std::time::Duration>,
        diagnostics: Option<Arc<TerminalInputDiagnostics>>,
        shell_process_id: Option<u32>,
    ) {
        let reader_record = record.clone();
        let reader_sink = sink.clone();
        let reader_runtime_id = runtime_id.clone();
        let reader_diagnostics = diagnostics.clone();
        // Named so that a panic inside this thread, which the panic hook records
        // globally without runtime context, still identifies its runtime.
        let reader_thread = thread::Builder::new()
            .name(format!("pty-reader-{runtime_id}"))
            .spawn(move || {
                let mut decoder = Utf8Decoder::default();
                let mut bytes = [0_u8; 8192];
                loop {
                    while reader_record.paused.load(Ordering::Acquire) {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    if reader_record.reader_abandoned.load(Ordering::Acquire) {
                        if let Some(diagnostics) = &reader_diagnostics {
                            diagnostics.record_runtime_event(
                                &reader_runtime_id,
                                "pty_reader_abandoned",
                                json!({}),
                            );
                        }
                        break;
                    }
                    match reader.read(&mut bytes) {
                        Ok(0) => {
                            if let Some(diagnostics) = &reader_diagnostics {
                                diagnostics.record_runtime_event(
                                    &reader_runtime_id,
                                    "pty_reader_eof",
                                    json!({}),
                                );
                            }
                            break;
                        }
                        Ok(size) => {
                            if reader_record.reader_abandoned.load(Ordering::Acquire) {
                                break;
                            }
                            let text = decoder.push(&bytes[..size]);
                            if !text.is_empty() {
                                // A poisoned lock must end this loop with a record
                                // rather than a second panic: the panic that poisoned
                                // it is already logged, and a panicking reader would
                                // take the reason for the silence with it.
                                let Some(mut output) = try_lock_output(
                                    &reader_record,
                                    &reader_runtime_id,
                                    "reader",
                                    reader_diagnostics.as_deref(),
                                ) else {
                                    break;
                                };
                                let before = output.screen_recoveries();
                                let event = output.push(&reader_runtime_id, text);
                                record_screen_recovery(
                                    &output,
                                    &reader_runtime_id,
                                    "reader",
                                    reader_diagnostics.as_deref(),
                                    before,
                                );
                                drop(output);
                                Self::emit_to_sink(
                                    &reader_sink,
                                    TerminalRuntimeEvent::Output(event),
                                );
                            }
                        }
                        Err(error) => {
                            if reader_record.reader_abandoned.load(Ordering::Acquire) {
                                break;
                            }
                            if let Some(diagnostics) = &reader_diagnostics {
                                diagnostics.record_runtime_event(
                                    &reader_runtime_id,
                                    "pty_reader_error",
                                    json!({ "errorKind": format!("{:?}", error.kind()) }),
                                );
                            }
                            let text = decoder.finish();
                            if !text.is_empty()
                                && let Some(mut output) = try_lock_output(
                                    &reader_record,
                                    &reader_runtime_id,
                                    "reader-error",
                                    reader_diagnostics.as_deref(),
                                )
                            {
                                let before = output.screen_recoveries();
                                let event = output.push(&reader_runtime_id, text);
                                record_screen_recovery(
                                    &output,
                                    &reader_runtime_id,
                                    "reader-error",
                                    reader_diagnostics.as_deref(),
                                    before,
                                );
                                drop(output);
                                Self::emit_to_sink(
                                    &reader_sink,
                                    TerminalRuntimeEvent::Output(event),
                                );
                            }
                            reader_record.reader_done.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
                if reader_record.reader_abandoned.load(Ordering::Acquire) {
                    return;
                }
                let tail = decoder.finish();
                if !tail.is_empty()
                    && let Some(mut output) = try_lock_output(
                        &reader_record,
                        &reader_runtime_id,
                        "reader-tail",
                        reader_diagnostics.as_deref(),
                    )
                {
                    let before = output.screen_recoveries();
                    let event = output.push(&reader_runtime_id, tail);
                    record_screen_recovery(
                        &output,
                        &reader_runtime_id,
                        "reader-tail",
                        reader_diagnostics.as_deref(),
                        before,
                    );
                    drop(output);
                    Self::emit_to_sink(&reader_sink, TerminalRuntimeEvent::Output(event));
                }
                reader_record.reader_done.store(true, Ordering::Release);
                if let Some(diagnostics) = &reader_diagnostics {
                    diagnostics.record_runtime_event(
                        &reader_runtime_id,
                        "pty_reader_finished",
                        json!({}),
                    );
                }
            });
        if let Err(error) = reader_thread {
            // Same outcome as the panic `thread::spawn` would have produced, but
            // recorded instead of vanishing into a discarded stderr.
            if let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    &runtime_id,
                    "pty_reader_spawn_failed",
                    json!({ "error": error.to_string() }),
                );
            }
            record.reader_done.store(true, Ordering::Release);
        }
        thread::spawn(move || {
            let status = child.wait().ok();
            record.child_exited.store(true, Ordering::Release);
            if let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    &runtime_id,
                    "shell_exited",
                    json!({
                        "closeRequested": record.close_requested.load(Ordering::Acquire),
                        "exitCode": status.as_ref().map(|value| value.exit_code()),
                        "readerDone": record.reader_done.load(Ordering::Acquire),
                        "shellPid": shell_process_id,
                        "signal": status.as_ref().and_then(|value| value.signal()),
                        "waitStatus": if status.is_some() { "ok" } else { "error" },
                    }),
                );
            }
            record.paused.store(false, Ordering::Release);
            let writer_present = record
                .writer
                .lock()
                .ok()
                .and_then(|mut writer| writer.take())
                .is_some();
            let master_present = record
                .master
                .lock()
                .ok()
                .and_then(|mut master| master.take())
                .is_some();
            if let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    &runtime_id,
                    "pty_reader_drain_started",
                    json!({
                        "masterPresent": master_present,
                        "timeoutMs": reader_drain_timeout.map(|value| value.as_millis()),
                        "writerPresent": writer_present,
                    }),
                );
            }
            match reader_drain_timeout {
                Some(timeout) => {
                    let drain_deadline = std::time::Instant::now() + timeout;
                    while !record.reader_done.load(Ordering::Acquire)
                        && std::time::Instant::now() < drain_deadline
                    {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                None => {
                    while !record.reader_done.load(Ordering::Acquire) {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            }
            let reader_abandoned = !record.reader_done.load(Ordering::Acquire);
            record
                .reader_abandoned
                .store(reader_abandoned, Ordering::Release);
            if reader_abandoned && let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    &runtime_id,
                    "pty_reader_drain_timeout",
                    json!({
                        "shellPid": shell_process_id,
                        "timeoutMs": reader_drain_timeout.map(|value| value.as_millis()),
                    }),
                );
            }
            let signal = status
                .as_ref()
                .and_then(|value| value.signal().map(str::to_owned));
            Self::finish_record(
                &runtime_id,
                &record,
                &sink,
                status.map(|value| value.exit_code() as i32),
                signal,
            );
            if let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    &runtime_id,
                    "runtime_finished",
                    json!({ "readerAbandoned": reader_abandoned }),
                );
            }
        });
    }

    fn finish_record(
        runtime_id: &str,
        record: &RuntimeRecord,
        sink: &Arc<RwLock<Option<TerminalRuntimeEventSink>>>,
        exit_code: Option<i32>,
        signal: Option<String>,
    ) {
        let (runtime, reason, cursor) = {
            let mut runtime = record.runtime.lock().expect("local runtime lock");
            if matches!(
                runtime.status,
                TerminalRuntimeStatus::Exited | TerminalRuntimeStatus::Error
            ) {
                return;
            }
            runtime.status = TerminalRuntimeStatus::Exited;
            let reason = if record.close_requested.load(Ordering::Acquire) {
                TerminalRuntimeExitReason::Closed
            } else if signal.is_some() {
                TerminalRuntimeExitReason::Signaled
            } else {
                TerminalRuntimeExitReason::Exited
            };
            let cursor = record
                .output
                .lock()
                .map(|output| output.next_cursor())
                .unwrap_or(0);
            (runtime.clone(), reason, cursor)
        };
        Self::emit_to_sink(
            sink,
            TerminalRuntimeEvent::Status(TerminalRuntimeStatusEvent { runtime }),
        );
        Self::emit_to_sink(
            sink,
            TerminalRuntimeEvent::Exit(TerminalRuntimeExitEvent {
                runtime_id: runtime_id.into(),
                reason,
                cursor,
                exit_code,
                signal,
                message: None,
            }),
        );
    }

    pub async fn close_all(&self) {
        let ids = self
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|runtime| runtime.runtime_id)
            .collect::<Vec<_>>();
        for id in ids {
            let _ = self.close(&id).await;
        }
    }

    fn initial_input(request: &TerminalRuntimeCreateRequest) -> Option<String> {
        let command = request
            .command
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        command.map(|command| format!("{command}\r"))
    }
}

fn configure_terminal_environment(command: &mut CommandBuilder, target_id: &str) {
    // The desktop may be launched by an agent/build tool with NO_COLOR=1.
    // A terminal runtime has its own color capabilities, regardless of that parent.
    command.env_remove("NO_COLOR");
    for (name, value) in crate::terminal_environment::COLOR_ENVIRONMENT {
        command.env(name, value);
    }
    if target_id == MACOS_SHELL_TARGET {
        // Finder-launched applications do not inherit terminal capabilities or
        // necessarily receive a UTF-8 locale from a parent terminal. zsh treats
        // multibyte input as raw control bytes without one, rendering CJK input
        // as sequences such as `<0095>` instead of text.
        command.env("TERM", XTERM_256COLOR);
        command.env("COLORTERM", TRUECOLOR);
        if macos_terminal_locale_needs_fallback(command) {
            // `UTF-8` is macOS's locale-independent UTF-8 ctype. Set only the
            // character type so a user's language, collation, and messages stay
            // unchanged. An explicit LC_ALL remains authoritative.
            command.env("LC_CTYPE", "UTF-8");
        }
    } else if is_powershell_target(target_id) {
        let needs_fallback = command.get_env("TERM").is_none_or(|value| {
            let value = value.to_string_lossy();
            value.trim().is_empty() || value.eq_ignore_ascii_case("dumb")
        });
        if needs_fallback {
            command.env("TERM", XTERM_256COLOR);
        }
    }
}

fn macos_terminal_locale_needs_fallback(command: &CommandBuilder) -> bool {
    let environment = |name: &str| {
        command
            .get_env(name)
            .map(|value| value.to_string_lossy().into_owned())
            .or_else(|| std::env::var(name).ok())
    };
    let lc_all = environment("LC_ALL");
    if lc_all
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return false;
    }
    let effective = environment("LC_CTYPE")
        .filter(|value| !value.trim().is_empty())
        .or_else(|| environment("LANG").filter(|value| !value.trim().is_empty()));
    effective.as_deref().is_none_or(|value| {
        value.trim().eq_ignore_ascii_case("c") || value.trim().eq_ignore_ascii_case("posix")
    })
}

#[cfg(windows)]
fn is_real_powershell7_executable(path: &std::path::Path) -> bool {
    windows_no_window_command(path)
        .args(["-NoLogo", "-NoProfile", "-Command", "exit 0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(windows)]
pub(crate) fn windows_powershell7_executable() -> Option<String> {
    std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .map(|root| root.join("PowerShell").join("7").join("pwsh.exe"))
        .filter(|candidate| is_real_powershell7_executable(candidate))
        .or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|directory| directory.join("pwsh.exe"))
                    .find(|candidate| is_real_powershell7_executable(candidate))
            })
        })
        .or_else(|| {
            first_command_path("pwsh.exe")
                .filter(|candidate| is_real_powershell7_executable(candidate))
        })
        .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(windows)]
pub(crate) fn windows_powershell5_executable() -> Option<String> {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join("powershell.exe"))
                .find(|candidate| candidate.is_file())
        })
        .or_else(|| first_command_path("powershell.exe"))
        .or_else(|| {
            std::env::var_os("WINDIR")
                .or_else(|| std::env::var_os("SystemRoot"))
                .map(PathBuf::from)
                .map(|root| {
                    root.join("System32")
                        .join("WindowsPowerShell")
                        .join("v1.0")
                        .join("powershell.exe")
                })
                .filter(|candidate| candidate.is_file())
        })
        .map(|path| path.to_string_lossy().into_owned())
}

pub(crate) fn is_powershell_target(target_id: &str) -> bool {
    target_id == POWERSHELL_TARGET || target_id == POWERSHELL5_TARGET
}

#[cfg(windows)]
fn first_command_path(command: &str) -> Option<PathBuf> {
    let output = windows_no_window_command("where.exe")
        .arg(command)
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
pub(crate) fn windows_no_window_command(
    program: impl AsRef<std::ffi::OsStr>,
) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

fn wsl_environment_bridge(request: &TerminalRuntimeCreateRequest) -> String {
    let mut names = std::env::var("WSLENV")
        .unwrap_or_default()
        .split(':')
        .filter(|value| {
            !value.is_empty()
                && !is_color_environment_name(value.split('/').next().unwrap_or(value))
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    names.extend(
        request
            .launch_environment
            .keys()
            .filter(|name| !is_color_environment_name(name))
            .cloned(),
    );
    names.extend(
        crate::terminal_environment::COLOR_ENVIRONMENT
            .into_iter()
            .map(|(name, _)| name.to_owned()),
    );
    names.push("TERM".into());
    if request.managed_agent.is_some() {
        names.extend(
            [
                "LUNA_MUX_SESSION_ID",
                "LUNA_MUX_PANE_ID",
                "LUNA_MUX_RUNTIME_ID",
                "LUNA_MUX_AGENT_ID",
                "LUNA_MUX_LAUNCH_PROFILE_ID",
            ]
            .into_iter()
            .map(str::to_owned),
        );
    }
    names.sort();
    names.dedup();
    names.join(":")
}

fn is_color_environment_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("NO_COLOR")
        || name.eq_ignore_ascii_case("TERM")
        || crate::terminal_environment::COLOR_ENVIRONMENT
            .iter()
            .any(|(key, _)| name.eq_ignore_ascii_case(key))
}

#[async_trait]
impl TerminalBackend for InProcessLocalPtyTerminalBackend {
    fn set_event_sink(&self, sink: TerminalRuntimeEventSink) {
        *self.event_sink.write().expect("local event sink lock") = Some(sink);
    }

    fn targets(&self) -> TerminalBackendResult<Vec<TerminalTarget>> {
        let mut targets = Vec::new();
        #[cfg(windows)]
        {
            if windows_powershell7_executable().is_some() {
                targets.push(TerminalTarget {
                    id: POWERSHELL_TARGET.into(),
                    label: "PowerShell 7".into(),
                    transport: TerminalTransport::LocalPty,
                    kind: TerminalTargetKind::Powershell,
                    capabilities: Self::capabilities(),
                });
            }
            if windows_powershell5_executable().is_some() {
                targets.push(TerminalTarget {
                    id: POWERSHELL5_TARGET.into(),
                    label: "PowerShell 5.1".into(),
                    transport: TerminalTransport::LocalPty,
                    kind: TerminalTargetKind::Powershell,
                    capabilities: Self::capabilities(),
                });
            }
            targets.extend(
                Self::discover_wsl_distributions()
                    .into_iter()
                    .map(|distribution| TerminalTarget {
                        id: format!("{WSL_TARGET_PREFIX}{distribution}"),
                        label: format!("WSL · {distribution}"),
                        transport: TerminalTransport::LocalPty,
                        kind: TerminalTargetKind::Wsl,
                        capabilities: Self::capabilities(),
                    }),
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(shell) = macos_supported_shell() {
            let label = std::path::Path::new(&shell)
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| format!("macOS {name}"))
                .unwrap_or_else(|| "macOS Shell".into());
            targets.push(TerminalTarget {
                id: MACOS_SHELL_TARGET.into(),
                label,
                transport: TerminalTransport::LocalPty,
                kind: TerminalTargetKind::MacosShell,
                capabilities: Self::capabilities(),
            });
        }
        Ok(targets)
    }

    fn list(&self) -> TerminalBackendResult<Vec<TerminalRuntime>> {
        Ok(self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .values()
            .map(|record| record.runtime.lock().expect("local runtime lock").clone())
            .collect())
    }

    async fn create(
        &self,
        mut request: TerminalRuntimeCreateRequest,
    ) -> TerminalBackendResult<TerminalRuntime> {
        if request.authentication.is_some() {
            return Err("本地终端不支持该认证方式".into());
        }
        if !request.target_id.starts_with(WSL_TARGET_PREFIX)
            && let Some(context) = request.context.as_ref()
            && let Some(shim_dir) = crate::agent_adapters::install_runtime_shims(
                context,
                &request.target_id,
                request
                    .launch_environment
                    .get("LUNA_MUX_HOOK_ENDPOINT")
                    .map(String::as_str),
                request
                    .launch_environment
                    .get("LUNA_MUX_MCP_ENDPOINT")
                    .map(String::as_str),
            )?
        {
            let current_path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![shim_dir.clone()];
            paths.extend(std::env::split_paths(&current_path));
            let joined = std::env::join_paths(paths).map_err(|error| error.to_string())?;
            request
                .launch_environment
                .insert("PATH".into(), joined.to_string_lossy().into_owned());
            if is_powershell_target(&request.target_id) {
                request.launch_environment.insert(
                    "LUNA_MUX_AGENT_BOOTSTRAP".into(),
                    shim_dir
                        .join("bootstrap.ps1")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            #[cfg(target_os = "macos")]
            if request.target_id == MACOS_SHELL_TARGET
                && macos_supported_shell().is_some_and(|shell| {
                    std::path::Path::new(&shell)
                        .file_name()
                        .and_then(|name| name.to_str())
                        == Some("zsh")
                })
            {
                request
                    .launch_environment
                    .insert("ZDOTDIR".into(), shim_dir.to_string_lossy().into_owned());
                if let Some(user_zdotdir) = std::env::var_os("ZDOTDIR")
                    .filter(|value| !value.is_empty())
                    .or_else(|| std::env::var_os("HOME"))
                {
                    request.launch_environment.insert(
                        "LUNA_MUX_USER_ZDOTDIR".into(),
                        user_zdotdir.to_string_lossy().into_owned(),
                    );
                }
            }
            #[cfg(target_os = "macos")]
            if request.target_id == MACOS_SHELL_TARGET
                && macos_supported_shell().is_some_and(|shell| {
                    std::path::Path::new(&shell)
                        .file_name()
                        .and_then(|name| name.to_str())
                        == Some("bash")
                })
            {
                let bootstrap = format!(
                    ". {}",
                    crate::shell_quoting::posix_shell_quote(
                        &shim_dir.join("bootstrap.sh").to_string_lossy()
                    )
                );
                request.command = Some(match request.command.take() {
                    Some(command) if !command.trim().is_empty() => {
                        format!("{bootstrap}; {command}")
                    }
                    _ => bootstrap,
                });
            }
        }
        let mut command = Self::command_for_request(&request)?;
        for (key, value) in &request.launch_environment {
            command.env(key, value);
        }
        configure_terminal_environment(&mut command, &request.target_id);
        if let Some(agent) = &request.managed_agent {
            command.env("LUNA_MUX_SESSION_ID", &agent.mux_session_id);
            command.env("LUNA_MUX_PANE_ID", &agent.pane_id);
            command.env("LUNA_MUX_RUNTIME_ID", &agent.runtime_id);
            command.env("LUNA_MUX_AGENT_ID", &agent.agent_id);
            command.env("LUNA_MUX_LAUNCH_PROFILE_ID", &agent.launch_profile_id);
        }
        if request.target_id.starts_with(WSL_TARGET_PREFIX) {
            command.env("WSLENV", wsl_environment_bridge(&request));
        }
        if !request.target_id.starts_with(WSL_TARGET_PREFIX)
            && let Some(cwd) = request
                .cwd
                .as_deref()
                .filter(|value| !value.trim().is_empty())
        {
            command.cwd(cwd);
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: request.rows.clamp(1, u16::MAX as u32) as u16,
                cols: request.cols.clamp(1, u16::MAX as u32) as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| error.to_string())?;
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| error.to_string())?;
        let shell_process_id = child.process_id();
        let process_id = shell_process_id;
        #[cfg(target_os = "macos")]
        let process_group_id = pair.master.process_group_leader();
        let killer = child.clone_killer();
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| error.to_string())?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| error.to_string())?;
        let runtime = TerminalRuntime {
            runtime_id: request
                .runtime_id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            target_id: request.target_id.clone(),
            title: request.title.clone().unwrap_or_else(|| "本地终端".into()),
            status: TerminalRuntimeStatus::Running,
            capabilities: Self::capabilities(),
            context: request.context.clone(),
            managed_agent: request.managed_agent.clone(),
            error: None,
        };
        let record = Arc::new(RuntimeRecord {
            runtime: Mutex::new(runtime.clone()),
            output: Mutex::new(OutputBuffer::with_size(
                OUTPUT_CAPACITY_BYTES,
                request.rows,
                request.cols,
            )),
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pair.master)),
            killer: Mutex::new(killer),
            process_id,
            #[cfg(target_os = "macos")]
            process_group_id,
            paused: AtomicBool::new(false),
            close_requested: AtomicBool::new(false),
            child_exited: AtomicBool::new(false),
            reader_abandoned: AtomicBool::new(false),
            reader_done: AtomicBool::new(false),
            output_poison_reported: AtomicBool::new(false),
        });
        {
            let mut runtimes = self
                .runtimes
                .write()
                .map_err(|_| "本地 Runtime 状态锁已损坏")?;
            if runtimes.contains_key(&runtime.runtime_id) {
                return Err("终端 Runtime ID 已存在".into());
            }
            runtimes.insert(runtime.runtime_id.clone(), record);
        }
        self.emit(TerminalRuntimeEvent::Status(TerminalRuntimeStatusEvent {
            runtime: runtime.clone(),
        }));
        let diagnostics = self.diagnostics();
        if let Some(diagnostics) = &diagnostics {
            diagnostics.record_runtime_event(
                &runtime.runtime_id,
                "runtime_spawned",
                json!({
                    "cols": request.cols,
                    "managedAgent": request.managed_agent.is_some(),
                    "rows": request.rows,
                    "shellPid": shell_process_id,
                    "targetId": &request.target_id,
                }),
            );
        }
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(&runtime.runtime_id)
            .cloned()
            .ok_or_else(|| "本地 Runtime 不存在".to_string())?;
        let reader_drain_timeout = local_pty_reader_drain_timeout();
        Self::spawn_worker(
            runtime.runtime_id.clone(),
            record,
            self.event_sink.clone(),
            reader,
            child,
            reader_drain_timeout,
            diagnostics,
            shell_process_id,
        );
        if let Some(input) = Self::initial_input(&request) {
            let _ = self.write(&runtime.runtime_id, &input).await;
        }
        Ok(runtime)
    }

    async fn write(&self, runtime_id: &str, data: &str) -> TerminalBackendResult<()> {
        let diagnostics = self.diagnostics();
        let write_id = Uuid::new_v4().simple().to_string();
        if let Some(diagnostics) = &diagnostics {
            diagnostics.record_runtime_event(
                runtime_id,
                "pty_write_started",
                json!({ "byteLen": data.len(), "writeId": &write_id }),
            );
        }
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| "终端 Runtime 不存在".to_string())?;
        let input = data.as_bytes().to_vec();
        let write_runtime_id = runtime_id.to_string();
        let write_diagnostics = diagnostics.clone();
        let write_started = std::time::Instant::now();
        // PTY backpressure can block write_all. Keep blocking I/O and the writer
        // mutex off async workers, and never hold the Runtime registry while writing.
        let result = tokio::task::spawn_blocking(move || {
            let mut writer_guard = record
                .writer
                .lock()
                .map_err(|_| "本地 PTY writer 锁已损坏".to_string())?;
            let writer = writer_guard
                .as_mut()
                .ok_or_else(|| "本地 PTY 已退出".to_string())?;
            let result = writer
                .write_all(&input)
                .and_then(|_| writer.flush())
                .map_err(|error| error.to_string());
            if let Some(diagnostics) = &write_diagnostics {
                diagnostics.record_runtime_event(
                    &write_runtime_id,
                    "pty_write_completed",
                    json!({
                        "elapsedMs": write_started.elapsed().as_millis(),
                        "status": if result.is_ok() { "ok" } else { "error" },
                        "writeId": write_id,
                    }),
                );
            }
            result
        })
        .await
        .map_err(|error| error.to_string())?;
        if result.is_ok()
            && let Some(diagnostics) = &diagnostics
            && let Some(observation) =
                diagnostics.observe("local_pty_write", runtime_id, data, None)
        {
            diagnostics.record_observation(observation, "ok");
        }
        result
    }

    async fn resize(&self, runtime_id: &str, cols: u32, rows: u32) -> TerminalBackendResult<()> {
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| "终端 Runtime 不存在".to_string())?;
        let cols = cols.clamp(1, u16::MAX as u32);
        let rows = rows.clamp(1, u16::MAX as u32);
        let diagnostics = self.diagnostics();
        let runtime_id = runtime_id.to_owned();
        // ConPTY resize can wait for its output pipe to drain. Neither the
        // output lock (needed by the reader) nor an async worker (needed to
        // resume flow control) may be held while waiting for the OS call.
        tokio::task::spawn_blocking(move || {
            let master = record
                .master
                .lock()
                .map_err(|_| "本地 PTY master 锁已损坏")?;
            master
                .as_ref()
                .ok_or_else(|| "本地 PTY 已退出".to_string())?
                .resize(PtySize {
                    rows: rows as u16,
                    cols: cols as u16,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|error| error.to_string())?;
            // Keep the master guard until the screen catches up so concurrent
            // resizes cannot leave the screen at an older size than the PTY.
            let mut output = lock_output(&record, &runtime_id, "resize", diagnostics.as_deref())?;
            let before = output.screen_recoveries();
            output.resize_screen(rows, cols);
            record_screen_recovery(
                &output,
                &runtime_id,
                "resize",
                diagnostics.as_deref(),
                before,
            );
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())?
    }

    fn set_output_paused(&self, runtime_id: &str, paused: bool) -> TerminalBackendResult<()> {
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| "终端 Runtime 不存在".to_string())?;
        record.paused.store(paused, Ordering::Release);
        if let Some(diagnostics) = self.diagnostics() {
            diagnostics.record_runtime_event(
                runtime_id,
                "backend_flow_set",
                json!({ "paused": paused }),
            );
        }
        Ok(())
    }

    async fn interrupt(&self, runtime_id: &str) -> TerminalBackendResult<()> {
        self.write(runtime_id, "\u{3}").await
    }

    async fn close(&self, runtime_id: &str) -> TerminalBackendResult<()> {
        let diagnostics = self.diagnostics();
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| "终端 Runtime 不存在".to_string())?;
        if matches!(
            record
                .runtime
                .lock()
                .map_err(|_| "本地 runtime 锁已损坏")?
                .status,
            TerminalRuntimeStatus::Exited | TerminalRuntimeStatus::Error
        ) {
            if let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    runtime_id,
                    "close_ignored",
                    json!({ "reason": "alreadyExited" }),
                );
            }
            return Ok(());
        }
        let shell_process_id = record.process_id;
        let process_state_at_close = shell_process_id
            .map(crate::runtime_env::process_liveness)
            .map(crate::runtime_env::ProcessLiveness::as_str)
            .unwrap_or("unknown");
        if let Some(diagnostics) = &diagnostics {
            diagnostics.record_runtime_event(
                runtime_id,
                "close_requested",
                json!({
                    "readerDone": record.reader_done.load(Ordering::Acquire),
                    "shellPid": shell_process_id,
                    "processStateAtClose": process_state_at_close,
                }),
            );
        }
        record.close_requested.store(true, Ordering::Release);
        record.paused.store(false, Ordering::Release);
        let already_exited = record.child_exited.load(Ordering::Acquire);
        #[cfg(windows)]
        if !already_exited && let Some(process_id) = record.process_id {
            let status = windows_no_window_command("taskkill")
                .args(["/PID", &process_id.to_string(), "/T", "/F"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if let Some(diagnostics) = &diagnostics {
                diagnostics.record_runtime_event(
                    runtime_id,
                    "taskkill_completed",
                    json!({
                        "shellPid": process_id,
                        "status": if status.as_ref().is_ok_and(|value| value.success()) { "ok" } else { "error" },
                        "taskkillExitCode": status.ok().and_then(|value| value.code()),
                    }),
                );
            }
        }
        #[cfg(target_os = "macos")]
        if !already_exited
            && let Some(process_group_id) = record.process_group_id
            && process_group_id > 0
        {
            // portable-pty starts the shell as a new session leader; kill the whole
            // group so background commands do not survive closing their pane.
            unsafe {
                libc::killpg(process_group_id, libc::SIGKILL);
            }
        }
        if already_exited {
            return Ok(());
        }
        let kill_result = record
            .killer
            .lock()
            .map_err(|_| "本地 child killer 锁已损坏")?
            .kill();
        #[cfg(windows)]
        if let Err(error) = &kill_result {
            if error.raw_os_error() == Some(0) {
                return Ok(());
            }
        }
        kill_result.map_err(|error| error.to_string())
    }

    fn screen_snapshot(
        &self,
        runtime_id: &str,
        max_bytes: usize,
    ) -> TerminalBackendResult<crate::terminal_runtime_contract::TerminalScreenSnapshot> {
        let diagnostics = self.diagnostics();
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| "终端 Runtime 不存在".to_string())?;
        Ok(lock_output(
            &record,
            runtime_id,
            "screen-snapshot",
            diagnostics.as_deref(),
        )?
        .screen_snapshot(runtime_id, max_bytes))
    }

    fn read_output(
        &self,
        runtime_id: &str,
        from_cursor: u64,
        max_bytes: usize,
    ) -> TerminalBackendResult<TerminalRuntimeOutputReadResult> {
        let diagnostics = self.diagnostics();
        let record = self
            .runtimes
            .read()
            .map_err(|_| "本地 Runtime 状态锁已损坏")?
            .get(runtime_id)
            .cloned()
            .ok_or_else(|| "终端 Runtime 不存在".to_string())?;
        lock_output(&record, runtime_id, "read-output", diagnostics.as_deref())?.read(
            runtime_id,
            from_cursor,
            max_bytes,
        )
    }
}

#[cfg(windows)]
pub(crate) fn decode_windows_command_output(bytes: &[u8]) -> String {
    let looks_utf16 = bytes.len() >= 2
        && bytes.len().is_multiple_of(2)
        && bytes
            .iter()
            .skip(1)
            .step_by(2)
            .filter(|byte| **byte == 0)
            .count()
            * 2
            >= bytes.len() / 2;
    if looks_utf16 {
        let units = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]));
        String::from_utf16_lossy(&units.collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(windows)]
fn parse_wsl_registry_output(output: &str) -> Vec<String> {
    let mut distributions = output
        .lines()
        .filter_map(|line| line.split_once("REG_SZ").map(|(_, value)| value.trim()))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    distributions.sort_unstable();
    distributions.dedup();
    distributions
}

#[cfg(target_os = "macos")]
pub(crate) fn macos_supported_shell() -> Option<String> {
    if let Ok(shell) = std::env::var("SHELL")
        && supported_macos_shell(&shell)
    {
        return Some(shell);
    }
    unsafe {
        let account = libc::getpwuid(libc::geteuid());
        if !account.is_null() && !(*account).pw_shell.is_null() {
            let shell = std::ffi::CStr::from_ptr((*account).pw_shell)
                .to_string_lossy()
                .into_owned();
            if supported_macos_shell(&shell) {
                return Some(shell);
            }
        }
    }
    ["/bin/zsh", "/bin/bash"]
        .into_iter()
        .find(|shell| std::path::Path::new(shell).is_file())
        .map(str::to_owned)
}

#[cfg(target_os = "macos")]
fn supported_macos_shell(shell: &str) -> bool {
    std::path::Path::new(shell.trim())
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "zsh" | "bash"))
}

#[cfg(test)]
mod terminal_environment_tests {
    use std::ffi::OsStr;
    #[cfg(target_os = "macos")]
    use std::time::Duration;

    use super::*;

    #[test]
    fn macos_shell_uses_the_emulated_terminal_capabilities() {
        let mut command = CommandBuilder::new("zsh");
        command.env("TERM", "dumb");
        command.env("LC_ALL", "");
        command.env("LC_CTYPE", "");
        command.env("LANG", "C");

        configure_terminal_environment(&mut command, MACOS_SHELL_TARGET);

        assert_eq!(command.get_env("TERM"), Some(OsStr::new(XTERM_256COLOR)));
        assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new(TRUECOLOR)));
        assert_eq!(command.get_env("LC_CTYPE"), Some(OsStr::new("UTF-8")));
    }

    #[test]
    fn macos_shell_preserves_an_explicit_locale() {
        let mut command = CommandBuilder::new("zsh");
        command.env("LANG", "zh_CN.UTF-8");
        command.env("LC_CTYPE", "zh_CN.UTF-8");

        configure_terminal_environment(&mut command, MACOS_SHELL_TARGET);

        assert_eq!(command.get_env("LC_CTYPE"), Some(OsStr::new("zh_CN.UTF-8")));
    }

    #[test]
    fn macos_shell_respects_lc_all() {
        let mut command = CommandBuilder::new("zsh");
        command.env("LC_ALL", "C");
        let original_lc_ctype = command.get_env("LC_CTYPE").map(ToOwned::to_owned);

        configure_terminal_environment(&mut command, MACOS_SHELL_TARGET);

        assert_eq!(command.get_env("LC_CTYPE"), original_lc_ctype.as_deref());
    }

    #[test]
    fn powershell_replaces_an_unusable_parent_terminal_type() {
        for target_id in [POWERSHELL_TARGET, POWERSHELL5_TARGET] {
            let mut command = CommandBuilder::new("shell");

            command.env("TERM", "dumb");

            configure_terminal_environment(&mut command, target_id);

            assert_eq!(command.get_env("TERM"), Some(OsStr::new(XTERM_256COLOR)));
            assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new(TRUECOLOR)));
        }
    }

    #[test]
    fn powershell_preserves_a_usable_parent_terminal_type() {
        let mut command = CommandBuilder::new("shell");
        command.env("TERM", "custom-terminal");
        command.env("COLORTERM", "platform-color");

        configure_terminal_environment(&mut command, POWERSHELL_TARGET);

        assert_eq!(command.get_env("TERM"), Some(OsStr::new("custom-terminal")));
        assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new(TRUECOLOR)));
    }

    #[test]
    fn wsl_advertises_color_without_replacing_the_windows_launcher_term() {
        let mut command = CommandBuilder::new("shell");
        command.env("TERM", "platform-default");
        command.env("COLORTERM", "platform-color");

        configure_terminal_environment(&mut command, "local:wsl:Ubuntu");

        assert_eq!(
            command.get_env("TERM"),
            Some(OsStr::new("platform-default"))
        );
        assert_eq!(command.get_env("COLORTERM"), Some(OsStr::new(TRUECOLOR)));
    }

    #[test]
    fn all_terminal_targets_remove_inherited_color_suppression() {
        for target in [
            POWERSHELL_TARGET,
            POWERSHELL5_TARGET,
            MACOS_SHELL_TARGET,
            "local:wsl:Ubuntu",
        ] {
            let mut command = CommandBuilder::new("shell");
            command.env("NO_COLOR", "1");
            command.env("FORCE_COLOR", "0");
            command.env("CLICOLOR", "0");
            command.env("CLICOLOR_FORCE", "0");
            configure_terminal_environment(&mut command, target);
            assert!(command.get_env("NO_COLOR").is_none(), "{target}");
            for (name, value) in crate::terminal_environment::COLOR_ENVIRONMENT {
                assert_eq!(
                    command.get_env(name),
                    Some(OsStr::new(value)),
                    "{target}: {name}"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_pty_preserves_sixel_and_capability_queries() {
        let backend = InProcessLocalPtyTerminalBackend::new();
        let runtime = backend
            .create(TerminalRuntimeCreateRequest {
                runtime_id: None,
                context: None,
                target_id: MACOS_SHELL_TARGET.into(),
                title: Some("image transport test".into()),
                cwd: None,
                command: None,
                authentication: None,
                managed_agent: None,
                launch_environment: Default::default(),
                cols: 100,
                rows: 30,
            })
            .await
            .expect("create macOS image probe PTY");
        backend
            .write(
                &runtime.runtime_id,
                "printf '\\033[c\\033P0;1;0q\"1;1;2;6#0;2;100;0;0#0~~\\033\\\\ImageAfter\\n'\r",
            )
            .await
            .expect("write image probe");
        let mut cursor = 0;
        let mut collected = String::new();
        for _ in 0..100 {
            let output = backend
                .read_output(&runtime.runtime_id, cursor, 65536)
                .unwrap();
            cursor = output.next_cursor;
            collected.push_str(&output.data);
            if collected.contains("\u{1b}P0;1;0q\"1;1;2;6#0;2;100;0;0#0~~\u{1b}\\ImageAfter") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        backend
            .close(&runtime.runtime_id)
            .await
            .expect("cleanup macOS image probe PTY");
        assert!(
            collected.contains("\u{1b}P0;1;0q\"1;1;2;6#0;2;100;0;0#0~~\u{1b}\\ImageAfter"),
            "macOS PTY stripped SIXEL"
        );
        assert!(
            collected.contains("\u{1b}[c"),
            "macOS PTY intercepted the capability query"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_zsh_backspace_emits_cursor_controls_without_a_parent_term() {
        let Some(shell) = macos_supported_shell() else {
            return;
        };
        if std::path::Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            != Some("zsh")
        {
            return;
        }

        let zdotdir = std::env::temp_dir().join(format!("luna-mux-zsh-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&zdotdir).expect("create empty ZDOTDIR");
        let mut launch_environment = std::collections::BTreeMap::new();
        launch_environment.insert("TERM".into(), "dumb".into());
        launch_environment.insert("LC_CTYPE".into(), String::new());
        launch_environment.insert("ZDOTDIR".into(), zdotdir.to_string_lossy().into_owned());
        let request = TerminalRuntimeCreateRequest {
            runtime_id: None,
            context: None,
            target_id: MACOS_SHELL_TARGET.into(),
            title: Some("zsh backspace test".into()),
            cwd: None,
            command: None,
            authentication: None,
            managed_agent: None,
            launch_environment,
            cols: 80,
            rows: 24,
        };
        let backend = InProcessLocalPtyTerminalBackend::new();
        let runtime = backend.create(request).await.expect("start zsh PTY");

        std::thread::sleep(Duration::from_millis(150));
        let prompt = backend
            .read_output(&runtime.runtime_id, 0, 64 * 1024)
            .expect("read initial zsh prompt");
        backend
            .write(&runtime.runtime_id, "中文abc\u{7f}")
            .await
            .expect("write UTF-8 text and Backspace");

        let mut output = String::new();
        let mut cursor = prompt.next_cursor;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(25));
            let next = backend
                .read_output(&runtime.runtime_id, cursor, 64 * 1024)
                .expect("read zsh echo");
            output.push_str(&next.data);
            cursor = next.next_cursor;
            if output.contains("\u{8} \u{8}") {
                break;
            }
        }

        backend
            .close(&runtime.runtime_id)
            .await
            .expect("close zsh PTY");
        let _ = std::fs::remove_dir(&zdotdir);
        assert!(
            output.contains("中文") && output.contains("\u{8} \u{8}"),
            "zsh did not preserve UTF-8 input and emit a visual erase sequence: {output:?}"
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn powershell_test_target_id() -> &'static str {
        if windows_powershell7_executable().is_some() {
            POWERSHELL_TARGET
        } else {
            POWERSHELL5_TARGET
        }
    }

    fn request(command: Option<&str>) -> TerminalRuntimeCreateRequest {
        request_for_target(powershell_test_target_id(), command)
    }

    fn request_for_target(target_id: &str, command: Option<&str>) -> TerminalRuntimeCreateRequest {
        TerminalRuntimeCreateRequest {
            runtime_id: None,
            context: None,
            target_id: target_id.into(),
            title: Some("PTY test".into()),
            cwd: None,
            command: command.map(str::to_owned),
            authentication: None,
            managed_agent: None,
            launch_environment: Default::default(),
            cols: 100,
            rows: 30,
        }
    }

    #[tokio::test]
    async fn powershell_runtime_preserves_unicode_sets_terminal_type_and_exits() {
        let mut target_ids = Vec::new();
        if windows_powershell7_executable().is_some() {
            target_ids.push(POWERSHELL_TARGET);
        }
        if windows_powershell5_executable().is_some() {
            target_ids.push(POWERSHELL5_TARGET);
        }
        assert!(!target_ids.is_empty(), "no PowerShell target is available");

        for target_id in target_ids {
            assert_powershell_runtime_preserves_unicode_sets_terminal_type_and_exits(target_id)
                .await;
        }
    }

    async fn assert_powershell_runtime_preserves_unicode_sets_terminal_type_and_exits(
        target_id: &str,
    ) {
        let log_dir =
            std::env::temp_dir().join(format!("luna-mux-pty-natural-exit-{}", Uuid::new_v4()));
        let backend = InProcessLocalPtyTerminalBackend::new();
        backend.set_input_diagnostics(Arc::new(TerminalInputDiagnostics::new_detailed(
            log_dir.clone(),
        )));
        let mut request = request_for_target(
            target_id,
            Some(
                "Write-Output \"LunaMux local ✓ TERM=$env:TERM\"; Write-Output ('ColorEnv=' + $env:COLORTERM + ',' + $env:FORCE_COLOR + ',' + [string][bool](Test-Path Env:NO_COLOR)); [Console]::Write(([char]27).ToString() + '[31mColorProbe' + ([char]27).ToString() + '[0m'); exit 0",
            ),
        );
        request
            .launch_environment
            .insert("TERM".into(), "dumb".into());
        request
            .launch_environment
            .insert("NO_COLOR".into(), "1".into());
        request
            .launch_environment
            .insert("FORCE_COLOR".into(), "0".into());
        let runtime = backend
            .create(request)
            .await
            .unwrap_or_else(|error| panic!("create {target_id} runtime: {error}"));
        let mut cursor = 0;
        let mut collected = String::new();
        for _ in 0..100 {
            let output = backend
                .read_output(&runtime.runtime_id, cursor, 64 * 1024)
                .expect("read PTY output");
            if output.next_cursor > cursor {
                if output.data.contains("\u{1b}[6n") {
                    let _ = backend.write(&runtime.runtime_id, "\u{1b}[1;1R").await;
                }
                collected.push_str(&output.data);
                cursor = output.next_cursor;
            }
            if backend
                .list()
                .expect("list runtimes")
                .iter()
                .find(|item| item.runtime_id == runtime.runtime_id)
                .is_some_and(|item| item.status == TerminalRuntimeStatus::Exited)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            collected.contains("LunaMux local") && collected.contains("TERM=xterm-256color"),
            "{target_id} output was: {collected:?}"
        );
        assert!(
            collected.contains("ColorEnv=truecolor,3,False"),
            "{target_id}: {collected:?}"
        );
        assert!(
            collected
                .split_once("\u{1b}[31m")
                .is_some_and(|(_, after_color)| after_color.contains("ColorProbe")),
            "{target_id}: {collected:?}"
        );
        assert_eq!(
            backend
                .list()
                .expect("list runtimes")
                .into_iter()
                .find(|item| item.runtime_id == runtime.runtime_id)
                .expect("runtime remains queryable")
                .status,
            TerminalRuntimeStatus::Exited
        );
        let log = wait_for_diagnostic_events(&log_dir, &["shell_exited", "runtime_finished"]);
        let shell_exit = log
            .lines()
            .find(|line| line.contains("\"event\":\"shell_exited\""))
            .expect("shell exit diagnostic");
        assert!(shell_exit.contains("\"closeRequested\":false"), "{log}");
        assert!(!log.contains("\"event\":\"close_requested\""), "{log}");
        let _ = std::fs::remove_dir_all(log_dir);
    }

    #[tokio::test]
    async fn powershell_conpty_preserves_sixel_and_capability_queries() {
        let mut target_ids = Vec::new();
        if windows_powershell7_executable().is_some() {
            target_ids.push(POWERSHELL_TARGET);
        }
        if windows_powershell5_executable().is_some() {
            target_ids.push(POWERSHELL5_TARGET);
        }
        assert!(!target_ids.is_empty());
        let sixel = "\u{1b}P0;1;0q\"1;1;2;6#0;2;100;0;0#0~~\u{1b}\\";
        for target_id in target_ids {
            let backend = InProcessLocalPtyTerminalBackend::new();
            let runtime = backend.create(request_for_target(target_id, Some(
                "[Console]::Write('ImageBefore'+[char]27+'[c'+[char]27+'P0;1;0q'+[char]34+'1;1;2;6#0;2;100;0;0#0~~'+[char]27+'\\'+'ImageAfter'); exit 0",
            ))).await.expect("create image probe PTY");
            let mut cursor = 0;
            let mut collected = String::new();
            for _ in 0..160 {
                let output = backend
                    .read_output(&runtime.runtime_id, cursor, 65536)
                    .unwrap();
                cursor = output.next_cursor;
                if output.data.contains("\u{1b}[6n") {
                    let _ = backend.write(&runtime.runtime_id, "\u{1b}[1;1R").await;
                }
                if output.data.contains("\u{1b}[c") {
                    let _ = backend
                        .write(&runtime.runtime_id, "\u{1b}[?62;4;6;22c")
                        .await;
                }
                collected.push_str(&output.data);
                if collected.contains(sixel) && collected.contains("ImageAfter") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            backend
                .close(&runtime.runtime_id)
                .await
                .expect("cleanup image probe PTY");
            assert!(
                collected.contains("ImageBefore") && collected.contains("ImageAfter"),
                "{target_id}: probe did not finish"
            );
            assert!(
                collected.contains(sixel),
                "{target_id}: ConPTY stripped SIXEL output; ensure the bundled ConPTY resources are present"
            );
            assert!(
                collected.contains("\u{1b}[c"),
                "{target_id}: ConPTY intercepted the terminal capability query"
            );
        }
    }

    #[tokio::test]
    async fn close_kills_powershell_runtime() {
        let log_dir =
            std::env::temp_dir().join(format!("luna-mux-pty-lifecycle-{}", Uuid::new_v4()));
        let backend = InProcessLocalPtyTerminalBackend::new();
        backend.set_input_diagnostics(Arc::new(TerminalInputDiagnostics::new_detailed(
            log_dir.clone(),
        )));
        let runtime = backend
            .create(request(None))
            .await
            .expect("create PowerShell runtime");
        backend
            .close(&runtime.runtime_id)
            .await
            .expect("close runtime");
        let mut exited = false;
        for _ in 0..100 {
            if backend
                .list()
                .expect("list runtimes")
                .iter()
                .find(|item| item.runtime_id == runtime.runtime_id)
                .is_some_and(|item| item.status == TerminalRuntimeStatus::Exited)
            {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(exited, "PowerShell runtime did not exit after close");
        let expected_events = [
            "runtime_spawned",
            "close_requested",
            "taskkill_completed",
            "shell_exited",
            "runtime_finished",
        ];
        let log = wait_for_diagnostic_events(&log_dir, &expected_events);
        let close_request = log
            .lines()
            .find(|line| line.contains("\"event\":\"close_requested\""))
            .expect("close request diagnostic");
        assert!(
            close_request.contains("\"processStateAtClose\":\"alive\""),
            "{log}"
        );
        let event_position = |event: &str| {
            log.find(&format!("\"event\":\"{event}\""))
                .unwrap_or_else(|| panic!("missing {event}: {log}"))
        };
        assert!(
            event_position("runtime_spawned") < event_position("close_requested"),
            "{log}"
        );
        assert!(
            event_position("close_requested") < event_position("shell_exited"),
            "{log}"
        );
        assert!(
            event_position("shell_exited") < event_position("runtime_finished"),
            "{log}"
        );
        let _ = std::fs::remove_dir_all(log_dir);
    }

    fn wait_for_diagnostic_events(log_dir: &std::path::Path, events: &[&str]) -> String {
        let log_path = log_dir.join(crate::terminal_input_diagnostics::LOG_FILE_NAME);
        for _ in 0..100 {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            if events
                .iter()
                .all(|event| log.contains(&format!("\"event\":\"{event}\"")))
            {
                return log;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("diagnostic events did not arrive: {}", log_path.display());
    }

    #[test]
    fn decodes_wsl_utf16_distribution_output() {
        let bytes = "Ubuntu\r\nDebian\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            decode_windows_command_output(&bytes),
            "Ubuntu\r\nDebian\r\n"
        );
    }

    #[test]
    fn parses_wsl_distributions_from_registry_output() {
        let output = "    DistributionName    REG_SZ    Ubuntu 24.04\r\n    DistributionName    REG_SZ    Debian\r\n";
        assert_eq!(
            parse_wsl_registry_output(output),
            ["Debian", "Ubuntu 24.04"]
        );
    }

    #[test]
    fn powershell_loads_profiles_before_the_codex_bootstrap() {
        let mut request = request(None);
        request.launch_environment.insert(
            "LUNA_MUX_CODEX_BOOTSTRAP".into(),
            r"C:\Temp\luna-mux\runtime\bin\bootstrap.ps1".into(),
        );

        let command = InProcessLocalPtyTerminalBackend::command_for_request(&request)
            .expect("build PowerShell command");
        let argv = command
            .get_argv()
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(argv.iter().any(|value| value == "-NoProfile"));
        let script = argv
            .last()
            .expect("PowerShell initialization command is present");
        let profile_index = script
            .find("$PROFILE.CurrentUserCurrentHost")
            .expect("normal PowerShell profiles are loaded");
        let bootstrap_index = script
            .find(r"C:\Temp\luna-mux\runtime\bin\bootstrap.ps1")
            .expect("Luna Codex bootstrap is loaded");
        assert!(profile_index < bootstrap_index);
    }

    #[test]
    fn builds_wsl_target_with_distribution_and_cwd() {
        let request = TerminalRuntimeCreateRequest {
            runtime_id: None,
            context: None,
            target_id: format!("{WSL_TARGET_PREFIX}Ubuntu"),
            title: None,
            cwd: Some("D:\\code\\project".into()),
            command: Some("codex".into()),
            authentication: None,
            managed_agent: None,
            launch_environment: Default::default(),
            cols: 100,
            rows: 30,
        };
        let command = InProcessLocalPtyTerminalBackend::command_for_request(&request)
            .expect("build WSL command");
        assert_eq!(
            command
                .get_argv()
                .iter()
                .map(|value| value.to_string_lossy())
                .collect::<Vec<_>>(),
            [
                "wsl.exe",
                "--distribution",
                "Ubuntu",
                "--cd",
                "D:\\code\\project",
                "--exec",
                "/bin/sh",
                "-c",
                crate::terminal_environment::WSL_COLOR_SHELL
            ]
        );
        assert_eq!(
            InProcessLocalPtyTerminalBackend::initial_input(&request),
            Some("codex\r".into())
        );
    }

    #[test]
    fn bridges_managed_agent_and_hook_environment_into_wsl() {
        let mut request = TerminalRuntimeCreateRequest {
            runtime_id: Some("runtime-1".into()),
            context: None,
            target_id: format!("{WSL_TARGET_PREFIX}Ubuntu"),
            title: None,
            cwd: None,
            command: Some("codex".into()),
            authentication: None,
            managed_agent: Some(
                crate::terminal_runtime_contract::TerminalManagedAgentContext {
                    mux_session_id: "session-1".into(),
                    pane_id: "pane-1".into(),
                    runtime_id: "runtime-1".into(),
                    agent_id: "agent-1".into(),
                    launch_profile_id: "codex.default".into(),
                },
            ),
            launch_environment: Default::default(),
            cols: 100,
            rows: 30,
        };
        request.launch_environment.insert(
            "LUNA_MUX_HOOK_ENDPOINT".into(),
            "http://127.0.0.1:1234/v1/hooks".into(),
        );
        request
            .launch_environment
            .insert("LUNA_MUX_HOOK_AUTHORIZATION".into(), "secret".into());
        request.launch_environment.insert(
            "LUNA_MUX_MCP_ENDPOINT".into(),
            "http://127.0.0.1:1235/mcp".into(),
        );
        request
            .launch_environment
            .insert("LUNA_MUX_MCP_AUTHORIZATION".into(), "mcp-secret".into());
        request
            .launch_environment
            .insert("NO_COLOR".into(), "1".into());
        request
            .launch_environment
            .insert("FORCE_COLOR".into(), "0".into());
        let bridge = wsl_environment_bridge(&request);
        assert!(
            !bridge
                .split(':')
                .any(|value| value.eq_ignore_ascii_case("NO_COLOR"))
        );
        for name in [
            "LUNA_MUX_HOOK_ENDPOINT",
            "LUNA_MUX_HOOK_AUTHORIZATION",
            "LUNA_MUX_MCP_ENDPOINT",
            "LUNA_MUX_MCP_AUTHORIZATION",
            "LUNA_MUX_SESSION_ID",
            "LUNA_MUX_RUNTIME_ID",
            "LUNA_MUX_AGENT_ID",
            "COLORTERM",
            "FORCE_COLOR",
            "CLICOLOR",
            "CLICOLOR_FORCE",
            "TERM",
        ] {
            assert!(bridge.split(':').any(|value| value == name));
        }
        assert!(!bridge.contains("secret"));
        assert!(!bridge.contains("mcp-secret"));
    }
}
