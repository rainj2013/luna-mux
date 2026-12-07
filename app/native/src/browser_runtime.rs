use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::Emitter;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use uuid::Uuid;

fn default_agent_browser_tool_profiles() -> Vec<String> {
    crate::models::default_agent_browser_tool_profiles()
}

/// Pointer movement for MCP-driven sessions.  `human` trades speed for
/// human-like motion, which keeps recorded runs and sites that reject
/// instant pointer jumps usable.  This is a global CLI flag; unlike `--tools`
/// it cannot be expressed as a config-file key, so it must precede the
/// subcommand.
const AGENT_BROWSER_INPUT_MODE: &str = "human";
const AGENT_BROWSER_CONFIG_STALE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(not(windows))]
const AGENT_BROWSER_UNIX_SESSION: &str = "lm";
#[cfg(not(windows))]
const UNIX_SOCKET_PATH_MAX_BYTES: usize = 103;
#[cfg(not(windows))]
const UNIX_SCOPE_SAMPLE: &str = "lm-0123456789abcdef";

#[cfg(not(windows))]
fn unix_socket_path_bytes(socket_dir: &Path, namespace: &str, session: &str) -> usize {
    use std::os::unix::ffi::OsStrExt;

    socket_dir
        .join("namespaces")
        .join(namespace)
        .join("run")
        .join(format!("{session}.sock"))
        .as_os_str()
        .as_bytes()
        .len()
}

#[cfg(not(windows))]
fn is_shared_unix_temp_dir(path: &Path) -> bool {
    matches!(
        path.to_str().map(|value| value.trim_end_matches('/')),
        Some("/tmp" | "/var/tmp" | "/private/tmp" | "/private/var/tmp")
    )
}

#[cfg(not(windows))]
fn ensure_private_socket_dir(dir: &Path, expected_uid: u32) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let verify = |metadata: &std::fs::Metadata| -> Result<(), String> {
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Browser socket 目录 {} 不能是软链接",
                dir.display()
            ));
        }
        if !metadata.is_dir() {
            return Err(format!(
                "Browser socket 路径 {} 不是目录",
                dir.display()
            ));
        }
        if metadata.uid() != expected_uid {
            return Err(format!(
                "Browser socket 目录 {} 属主与当前用户不匹配",
                dir.display()
            ));
        }
        if (metadata.mode() & 0o777) != 0o700 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("无法设置 Browser socket 目录权限：{error}"))?;
        }
        Ok(())
    };

    match std::fs::symlink_metadata(dir) {
        Ok(metadata) => verify(&metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            if let Err(create_error) = builder.create(dir)
                && create_error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(format!(
                    "无法创建 Browser socket 目录 {}：{create_error}",
                    dir.display()
                ));
            }
            let metadata = std::fs::symlink_metadata(dir).map_err(|meta_error| {
                format!(
                    "无法校验 Browser socket 目录 {}：{meta_error}",
                    dir.display()
                )
            })?;
            verify(&metadata)
        }
        Err(error) => Err(format!(
            "无法读取 Browser socket 目录 {}：{error}",
            dir.display()
        )),
    }
}

#[cfg(not(windows))]
fn resolve_agent_browser_socket_dir_with(
    xdg_runtime_dir: Option<&Path>,
    temp_dir: &Path,
    fallback_root: &Path,
    uid: u32,
) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(xdg) = xdg_runtime_dir.filter(|path| path.is_absolute()) {
        candidates.push(xdg.join("lm-ab"));
    }
    if temp_dir.is_absolute() && !is_shared_unix_temp_dir(temp_dir) {
        candidates.push(temp_dir.join("lm-ab"));
    }
    candidates.push(fallback_root.join(format!("lm-{uid}")));

    let mut last_error = None;
    for candidate in candidates {
        let socket_bytes =
            unix_socket_path_bytes(&candidate, UNIX_SCOPE_SAMPLE, AGENT_BROWSER_UNIX_SESSION);
        if socket_bytes > UNIX_SOCKET_PATH_MAX_BYTES {
            last_error = Some(format!(
                "Browser socket 目录 {} 拼出的路径长达 {socket_bytes} 字节（上限 {UNIX_SOCKET_PATH_MAX_BYTES}）",
                candidate.display()
            ));
            continue;
        }
        match ensure_private_socket_dir(&candidate, uid) {
            Ok(()) => return Ok(candidate),
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error.unwrap_or_else(|| "无法准备安全的 Browser socket 目录".into()))
}

#[cfg(not(windows))]
fn agent_browser_socket_dir() -> Result<PathBuf, String> {
    let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let temp_dir = std::env::temp_dir();
    let uid = unsafe { libc::geteuid() };
    resolve_agent_browser_socket_dir_with(
        xdg_runtime_dir.as_deref(),
        &temp_dir,
        Path::new("/tmp"),
        uid,
    )
}

/// Keep remote Browser MCP failures inspectable even when Luna Mux is started
/// from a GUI and stderr is not attached to a visible console.  Do not include
/// bridge tokens or request payloads in this log.
pub(crate) fn record_remote_bridge_diagnostic(message: &str) {
    let root = std::env::temp_dir().join("luna-mux");
    if crate::runtime_env::create_private_dir_all(&root).is_err() {
        return;
    }
    let path = root.join("remote-browser-bridge.log");
    let Ok(metadata) = std::fs::metadata(&path) else {
        let _ = crate::runtime_env::write_private_file(&path, format!("{message}\n").as_bytes());
        return;
    };
    if metadata.len() > 1024 * 1024 {
        let _ = crate::runtime_env::write_private_file(&path, format!("{message}\n").as_bytes());
        return;
    }
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = writeln!(file, "{message}");
    }
}

#[derive(Clone, Default)]
pub(crate) struct BrowserWarmupGate {
    sessions: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<String>>>>>>,
}

impl BrowserWarmupGate {
    pub(crate) async fn warm_once<F, Fut>(
        &self,
        mux_session_id: &str,
        runtime_id: &str,
        warmup: F,
    ) -> Result<(), String>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        // PreToolUse is emitted for every browser command. Serialize the first
        // probe and remember the concrete runtime so a normal workflow does not
        // spawn a fresh agent-browser probe for every command. A restarted
        // Browser Resource has a new runtime ID and is warmed again.
        let session = self
            .sessions
            .lock()
            .map_err(|_| "Browser 预热状态已损坏".to_string())?
            .entry(mux_session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone();
        let mut warmed_runtime_id = session.lock().await;
        if warmed_runtime_id.as_deref() == Some(runtime_id) {
            return Ok(());
        }
        let mut last_error = None;
        for attempt in 1..=2 {
            match warmup().await {
                Ok(()) => {
                    *warmed_runtime_id = Some(runtime_id.to_string());
                    return Ok(());
                }
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 2 {
                        // CDP and the agent-browser pin can become ready a
                        // moment after Chrome reports its port. Give that
                        // short startup race one bounded recovery attempt.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| "Browser 预热失败".into()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BrowserRuntimeRegistryEntry {
    mux_session_id: String,
    runtime_id: String,
    cdp_port: u16,
    process_id: u32,
    status: BrowserRuntimeStatus,
    #[serde(default)]
    profile_path: String,
    #[serde(default = "default_agent_browser_tool_profiles")]
    tool_profiles: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgentBrowserMcpConfig {
    cdp: String,
    content_boundaries: bool,
    max_output: u32,
    pin_tab: bool,
    annotate: bool,
    /// CLI HTTPS requests should use the same OS trust store as managed Chrome,
    /// including enterprise CAs. This does not disable certificate verification.
    use_system_ca: bool,
    /// Keep page-initiated downloads inside the product data directory instead
    /// of the user's default Downloads folder, so browser downloads stay
    /// isolated with the rest of the Session's browser state.
    download_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChromeInstallation {
    pub executable_path: String,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRuntime {
    pub id: String,
    pub mux_session_id: String,
    pub browser_resource_id: String,
    pub url: String,
    pub cdp_port: u16,
    pub profile_path: String,
    pub process_id: u32,
    pub status: BrowserRuntimeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum BrowserRuntimeStatus {
    Starting,
    Running,
    Stopped,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRuntimeCreateRequest {
    pub mux_session_id: String,
    pub browser_resource_id: String,
    #[serde(default = "default_url")]
    pub url: String,
    #[serde(default = "default_agent_browser_tool_profiles")]
    pub tool_profiles: Vec<String>,
    #[serde(skip)]
    pub proxy_server: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum BrowserRuntimeEvent {
    Started {
        runtime: BrowserRuntime,
    },
    Status {
        runtime_id: String,
        status: BrowserRuntimeStatus,
        error: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserMouseEvent {
    pub event_type: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub button: String,
    #[serde(default)]
    pub buttons: i64,
    #[serde(default)]
    pub delta_x: f64,
    #[serde(default)]
    pub delta_y: f64,
    #[serde(default)]
    pub modifiers: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserKeyEvent {
    pub event_type: String,
    pub key: String,
    pub code: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub modifiers: i64,
}

fn default_url() -> String {
    "about:blank".into()
}

struct ManagedBrowserRuntime {
    summary: BrowserRuntime,
    child: Child,
    cdp_tx: mpsc::UnboundedSender<CdpCommand>,
    retain_profile: bool,
    tool_profiles: Vec<String>,
}

struct CdpCommand {
    payload: Value,
    response: Option<oneshot::Sender<Result<Value, String>>>,
}

struct PageTarget {
    websocket_url: String,
}

type CdpSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

type BrowserRuntimeEventSink = Arc<dyn Fn(BrowserRuntimeEvent) + Send + Sync>;

struct ReservedCdpEndpoint {
    port: u16,
    reservation: Option<TcpListener>,
}

pub struct BrowserRuntimeManager {
    event_sink: BrowserRuntimeEventSink,
    color_scheme: Arc<dyn Fn() -> &'static str + Send + Sync>,
    profiles_root: PathBuf,
    runtimes: Mutex<HashMap<String, ManagedBrowserRuntime>>,
    start_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    session_endpoints: Mutex<HashMap<String, ReservedCdpEndpoint>>,
    registry_path: PathBuf,
}

impl BrowserRuntimeManager {
    pub fn new(
        app_handle: tauri::AppHandle,
        data_dir: &Path,
        database: Arc<crate::database::Database>,
    ) -> Arc<Self> {
        let color_scheme = Arc::new(move || {
            let theme = database.get_setting("uiTheme", crate::models::UiTheme::default());
            match theme {
                crate::models::UiTheme::Dark => "dark",
                crate::models::UiTheme::Light => "light",
                // Empty value removes the override; Chrome follows the OS itself.
                crate::models::UiTheme::System => "",
            }
        });
        let event_sink: BrowserRuntimeEventSink = Arc::new(move |event| {
            let _ = app_handle.emit("browser-runtime:event", event);
        });
        cleanup_stale_agent_browser_configs();
        let profiles_root = data_dir.join("browser-profiles");
        let registry_path = data_dir.join("browser-runtimes.json");
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            cleanup_stale_managed_chrome(&profiles_root);
            // Safe here and only here without checking: nothing has been started
            // yet, so no profile in this tree can belong to a live browser.
            sweep_stale_browser_profiles(&profiles_root);
            let _ = std::fs::remove_file(&registry_path);
        }
        Arc::new(Self {
            event_sink,
            color_scheme,
            profiles_root,
            runtimes: Mutex::new(HashMap::new()),
            start_locks: Mutex::new(HashMap::new()),
            session_endpoints: Mutex::new(HashMap::new()),
            registry_path,
        })
    }

    #[cfg(test)]
    fn new_for_test(data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            event_sink: Arc::new(|_| {}),
            color_scheme: Arc::new(|| ""),
            profiles_root: data_dir.join("browser-profiles"),
            runtimes: Mutex::new(HashMap::new()),
            start_locks: Mutex::new(HashMap::new()),
            session_endpoints: Mutex::new(HashMap::new()),
            registry_path: data_dir.join("browser-runtimes.json"),
        })
    }

    /// Root directory holding every artifact the manager owns.  It is derived
    /// from the registry path rather than from the environment so that a manager
    /// built for a test stays inside its own data directory instead of writing
    /// to the real product data directory.
    fn data_root(&self) -> PathBuf {
        data_root_from_registry_path(&self.registry_path).unwrap_or_else(browser_data_root)
    }

    fn download_dir(&self, mux_session_id: &str) -> PathBuf {
        browser_download_dir_under(&self.data_root(), &agent_browser_scope(mux_session_id))
    }

    /// Read the persisted application setting each time; no parallel theme state.
    /// A system theme clears emulation so Chrome follows OS changes natively.
    pub fn refresh_color_scheme(&self) {
        let scheme = (self.color_scheme)();
        if let Ok(runtimes) = self.runtimes.lock() {
            for runtime in runtimes.values() {
                let _ = runtime.cdp_tx.send(CdpCommand {
                    payload: color_scheme_command(scheme),
                    response: None,
                });
            }
        }
    }

    pub fn discover_chrome(&self) -> Option<ChromeInstallation> {
        discover_chrome()
    }

    pub fn registry_path(&self) -> String {
        self.registry_path.to_string_lossy().into_owned()
    }

    /// Where a disposable Runtime's Chrome profile lives.
    fn disposable_profile_path(&self, runtime_id: &str) -> PathBuf {
        self.profiles_root.join("temporary").join(runtime_id)
    }

    /// Stable profile owned by one Browser Resource inside one Mux Session.
    fn retained_profile_path(&self, mux_session_id: &str, browser_resource_id: &str) -> PathBuf {
        self.profiles_root
            .join("sessions")
            .join(mux_session_id)
            .join(browser_resource_id)
    }

    fn profile_path(
        &self,
        mux_session_id: &str,
        browser_resource_id: &str,
        runtime_id: &str,
        retain_profile: bool,
    ) -> PathBuf {
        if retain_profile {
            self.retained_profile_path(mux_session_id, browser_resource_id)
        } else {
            self.disposable_profile_path(runtime_id)
        }
    }

    pub fn session_cdp_port(&self, mux_session_id: &str) -> Result<u16, String> {
        let mux_session_id = validate_id("muxSessionId", mux_session_id)?;
        if let Some(port) = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?
            .values()
            .find(|runtime| {
                runtime.summary.mux_session_id == mux_session_id
                    && runtime.summary.status == BrowserRuntimeStatus::Running
            })
            .map(|runtime| runtime.summary.cdp_port)
        {
            return Ok(port);
        }
        let mut endpoints = self
            .session_endpoints
            .lock()
            .map_err(|_| "浏览器 Session 端点状态已损坏".to_string())?;
        if let Some(endpoint) = endpoints.get(&mux_session_id) {
            return Ok(endpoint.port);
        }
        let listener = reserve_loopback_listener()?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("无法读取 Chrome CDP 端口: {error}"))?
            .port();
        endpoints.insert(
            mux_session_id,
            ReservedCdpEndpoint {
                port,
                reservation: Some(listener),
            },
        );
        Ok(port)
    }

    pub async fn create(
        self: &Arc<Self>,
        request: BrowserRuntimeCreateRequest,
        retain_profile: bool,
    ) -> Result<BrowserRuntime, String> {
        let mux_session_id = validate_id("muxSessionId", &request.mux_session_id)?;
        let browser_resource_id = validate_id("browserResourceId", &request.browser_resource_id)?;
        let tool_profiles =
            crate::models::normalize_agent_browser_tool_profiles(request.tool_profiles)?;
        let start_lock = self
            .start_locks
            .lock()
            .map_err(|_| "浏览器 Runtime 启动锁已损坏".to_string())?
            .entry(mux_session_id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _start_guard = start_lock.lock().await;
        let stale_runtime = {
            let mut runtimes = self
                .runtimes
                .lock()
                .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?;
            let existing = runtimes.iter_mut().find_map(|(id, runtime)| {
                (runtime.summary.browser_resource_id == browser_resource_id).then(|| {
                    let running = !matches!(runtime.child.try_wait(), Ok(Some(_)));
                    (id.clone(), running, runtime.summary.clone())
                })
            });
            match existing {
                Some((_, true, summary)) => return Ok(summary),
                Some((id, false, _)) => runtimes.remove(&id),
                None => None,
            }
        };
        if let Some(runtime) = stale_runtime {
            cleanup_stale_runtime_profile(
                Path::new(&runtime.summary.profile_path),
                runtime.retain_profile,
            );
        }
        let another_runtime = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?
            .values_mut()
            .find_map(|runtime| {
                if runtime.summary.mux_session_id != mux_session_id
                    || runtime.summary.browser_resource_id == browser_resource_id
                {
                    return None;
                }
                (!matches!(runtime.child.try_wait(), Ok(Some(_)))).then(|| runtime.summary.clone())
            });
        if another_runtime.is_some() {
            return Err(
                "当前会话已有其他正在运行的浏览器。请先停止当前浏览器，再启动这个浏览器。".into(),
            );
        }
        let installation = discover_chrome().ok_or_else(|| {
            "未找到 Google Chrome。请先在本机安装 Chrome 后再创建浏览器资源。".to_string()
        })?;
        let url = normalize_url(&request.url)?;
        let proxy_arg = crate::browser_proxy::proxy_launch_arg(&request.proxy_server)?;
        let runtime_id = Uuid::new_v4().to_string();
        let profile_path = self.profile_path(
            &mux_session_id,
            &browser_resource_id,
            &runtime_id,
            retain_profile,
        );
        // A retained profile can still belong to Chrome after its Runtime was
        // lost. Check before touching Preferences or asking Chrome to reuse it:
        // Chrome's singleton handoff would otherwise leave our new CDP port idle.
        if retain_profile {
            let profile = profile_path.clone();
            let owner = tokio::task::spawn_blocking(move || chrome_profile_owner(&profile))
                .await
                .map_err(|_| "无法检查旧浏览器进程，请稍后重试".to_string())?;
            if let Some(process_id) = owner {
                return Err(format!(
                    "该会话的浏览器数据仍被旧 Chrome 窗口占用（PID {process_id}），但窗口未关联到当前运行时。请关闭旧窗口后再启动；浏览器数据会保留。"
                ));
            }
        }
        std::fs::create_dir_all(&profile_path).map_err(|error| {
            format!(
                "无法创建 Chrome 配置目录 {}: {error}",
                profile_path.display()
            )
        })?;
        // Held until the Runtime is registered below: every step between here and
        // there can fail after the directory has been prepared, and none of them should have to remember to clean up.
        let profile_guard =
            (!retain_profile).then(|| ProfileCleanupGuard::new(profile_path.clone()));
        mark_chrome_profile_clean(&profile_path)?;
        // The agent-browser config only carries the download directory, so it
        // must exist before the Agent can trigger a download.  Failing here is
        // deliberate: it is the same class of failure as an unusable profile
        // directory, and a silent fallback would let the user believe downloads
        // land in the product data directory when they do not.
        let download_dir = self.download_dir(&mux_session_id);
        std::fs::create_dir_all(&download_dir).map_err(|error| {
            format!("无法创建浏览器下载目录 {}: {error}", download_dir.display())
        })?;
        let port = self.take_session_cdp_port(&mux_session_id)?;
        let mut command = Command::new(&installation.executable_path);
        command
            .arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", profile_path.display()))
            .arg("--new-window")
            // chrome://newtab is not an agent-browser controllable target.
            // about:blank gives the Agent one reusable tab without a request.
            .arg(&url)
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-mode")
            .arg("--disable-session-crashed-bubble")
            .arg("--hide-crash-restore-bubble")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if tool_profiles.iter().any(|profile| profile == "webmcp") {
            // Enable the page API and testing interfaces only when the webmcp
            // tool profile is explicitly enabled for this Browser Resource.
            command.arg("--enable-features=WebMCP,WebMCPTesting");
        }
        if let Some(proxy_arg) = proxy_arg {
            command.arg(proxy_arg);
        }
        configure_process_group(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.reserve_session_cdp_port(&mux_session_id, port);
                return Err(format!("无法启动 Chrome: {error}"));
            }
        };
        let process_id = child.id();
        let mut summary = BrowserRuntime {
            id: runtime_id.clone(),
            mux_session_id: mux_session_id.clone(),
            browser_resource_id,
            url: url.clone(),
            cdp_port: port,
            profile_path: profile_path.to_string_lossy().into_owned(),
            process_id,
            status: BrowserRuntimeStatus::Starting,
            error: None,
        };
        if let Err(error) =
            wait_for_chrome_cdp(port, Duration::from_secs(8), Some(&mut child)).await
        {
            cleanup_failed_browser_start(&mut child);
            summary.status = BrowserRuntimeStatus::Error;
            summary.error = Some(error.clone());
            self.reserve_session_cdp_port(&mux_session_id, port);
            return Err(error);
        }
        let websocket_url = match page_websocket_url(port, &url).await {
            Ok(websocket_url) => websocket_url,
            Err(error) => {
                cleanup_failed_browser_start(&mut child);
                self.reserve_session_cdp_port(&mux_session_id, port);
                return Err(error);
            }
        };
        let cdp_socket =
            match tokio::time::timeout(Duration::from_secs(2), connect_async(&websocket_url)).await
            {
                Ok(Ok((socket, _))) => socket,
                result => {
                    cleanup_failed_browser_start(&mut child);
                    self.reserve_session_cdp_port(&mux_session_id, port);
                    return Err(if result.is_err() {
                        "连接 Chrome CDP 超时".into()
                    } else {
                        "无法连接 Chrome CDP".into()
                    });
                }
            };
        let (cdp_tx, cdp_rx) = mpsc::unbounded_channel();
        summary.status = BrowserRuntimeStatus::Running;
        self.runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?
            .insert(
                runtime_id,
                ManagedBrowserRuntime {
                    summary: summary.clone(),
                    child,
                    cdp_tx,
                    retain_profile,
                    tool_profiles,
                },
            );
        // Past this point the profile belongs to the Runtime. A disposable
        // Runtime deletes it on close; a retained Runtime leaves it for reuse.
        if let Some(profile_guard) = profile_guard {
            let _ = profile_guard.keep();
        }
        self.write_registry();
        (self.event_sink)(BrowserRuntimeEvent::Started {
            runtime: summary.clone(),
        });
        start_cdp_runtime(
            Arc::downgrade(self),
            self.event_sink.clone(),
            summary.clone(),
            cdp_socket,
            cdp_rx,
        );
        Ok(summary)
    }

    pub fn list(&self) -> Result<Vec<BrowserRuntime>, String> {
        let mut guard = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?;
        let mut items = Vec::with_capacity(guard.len());
        for runtime in guard.values_mut() {
            if matches!(runtime.child.try_wait(), Ok(Some(_))) {
                runtime.summary.status = BrowserRuntimeStatus::Stopped;
            }
            items.push(runtime.summary.clone());
        }
        drop(guard);
        self.write_registry();
        Ok(items)
    }

    pub fn set_tool_profiles(
        &self,
        mux_session_id: &str,
        profiles: Vec<String>,
    ) -> Result<(), String> {
        let profiles = crate::models::normalize_agent_browser_tool_profiles(profiles)?;
        let mut runtimes = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?;
        for runtime in runtimes
            .values_mut()
            .filter(|runtime| runtime.summary.mux_session_id == mux_session_id)
        {
            runtime.tool_profiles.clone_from(&profiles);
        }
        drop(runtimes);
        self.write_registry();
        Ok(())
    }

    pub async fn close(&self, runtime_id: &str) -> Result<(), String> {
        let mux_session_id = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?
            .get(runtime_id)
            .map(|runtime| runtime.summary.mux_session_id.clone());
        let start_lock = mux_session_id.and_then(|session_id| {
            self.start_locks
                .lock()
                .ok()
                .map(|mut locks| {
                    locks
                        .entry(session_id)
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                        .clone()
                })
        });
        let _start_guard = match start_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let runtime = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?
            .remove(runtime_id);
        if let Some(runtime) = runtime {
            let mux_session_id = runtime.summary.mux_session_id.clone();
            let port = runtime.summary.cdp_port;
            close_agent_browser_session(&mux_session_id).await;
            close_managed_runtime(runtime).await;
            self.reserve_session_cdp_port(&mux_session_id, port);
        }
        self.write_registry();
        Ok(())
    }

    pub async fn close_all(&self) {
        let runtimes = self
            .runtimes
            .lock()
            .map(|mut guard| {
                guard
                    .drain()
                    .map(|(_, runtime)| runtime)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for runtime in runtimes {
            close_agent_browser_session(&runtime.summary.mux_session_id).await;
            close_managed_runtime(runtime).await;
        }
        self.write_registry();
    }

    /// Delete every on-disk artifact owned by a Session.
    pub fn remove_session_data(&self, mux_session_id: &str) -> Result<(), String> {
        let mux_session_id = validate_id("muxSessionId", mux_session_id)?;
        if let Ok(mut endpoints) = self.session_endpoints.lock() {
            endpoints.remove(&mux_session_id);
        }
        if let Ok(mut locks) = self.start_locks.lock() {
            locks.remove(&mux_session_id);
        }
        let session_root = self.profiles_root.join("sessions").join(&mux_session_id);
        remove_dir_within(&self.profiles_root, &session_root)?;
        let download_dir = self.download_dir(&mux_session_id);
        remove_dir_within(&self.data_root(), &download_dir)
    }

    /// Delete a stopped Browser Resource's retained profile. Disposable profiles
    /// belong to their Runtime and are removed when that Runtime closes.
    pub fn remove_resource_data(
        &self,
        mux_session_id: &str,
        browser_resource_id: &str,
    ) -> Result<(), String> {
        let mux_session_id = validate_id("muxSessionId", mux_session_id)?;
        let browser_resource_id = validate_id("browserResourceId", browser_resource_id)?;
        let profile = self.retained_profile_path(&mux_session_id, &browser_resource_id);
        remove_dir_within(&self.profiles_root, &profile)
    }

    pub fn force_cleanup_managed_processes(&self) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            cleanup_stale_managed_chrome(&self.profiles_root);
            // The sweep deletes the directory a live Chrome is using, so it runs
            // only once the map is empty.  `close_all` waits before this is
            // called, but it waits with a timeout, and a runtime that outlived
            // that timeout still owns its profile.  The process enumeration is
            // not evidence either way: it reports nothing both when nothing is
            // running and when the platform command that lists processes is
            // missing, and only the map distinguishes those.
            let drained = self
                .runtimes
                .lock()
                .map(|runtimes| runtimes.is_empty())
                .unwrap_or(false);
            if drained {
                sweep_stale_browser_profiles(&self.profiles_root);
            }
            let _ = std::fs::remove_file(&self.registry_path);
        }
    }

    fn write_registry(&self) {
        let entries = self
            .runtimes
            .lock()
            .map(|runtimes| {
                runtimes
                    .values()
                    .filter(|runtime| runtime.summary.status == BrowserRuntimeStatus::Running)
                    .map(|runtime| BrowserRuntimeRegistryEntry {
                        mux_session_id: runtime.summary.mux_session_id.clone(),
                        runtime_id: runtime.summary.id.clone(),
                        cdp_port: runtime.summary.cdp_port,
                        process_id: runtime.summary.process_id,
                        status: runtime.summary.status.clone(),
                        profile_path: runtime.summary.profile_path.clone(),
                        tool_profiles: runtime.tool_profiles.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let parent = self
            .registry_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let _ = crate::runtime_env::create_private_dir_all(parent);
        if entries.is_empty() {
            let _ = std::fs::remove_file(&self.registry_path);
        } else if let Ok(contents) = serde_json::to_vec(&entries) {
            let tmp_path = parent.join(format!(".browser-runtimes-{}.tmp", Uuid::new_v4().simple()));
            if crate::runtime_env::write_private_file(&tmp_path, &contents).is_ok() {
                if std::fs::rename(&tmp_path, &self.registry_path).is_err() {
                    let _ = crate::runtime_env::write_private_file(&self.registry_path, &contents);
                    let _ = std::fs::remove_file(&tmp_path);
                }
            }
        }
    }

    fn take_session_cdp_port(&self, mux_session_id: &str) -> Result<u16, String> {
        let port = self.session_cdp_port(mux_session_id)?;
        if let Some(endpoint) = self
            .session_endpoints
            .lock()
            .map_err(|_| "浏览器 Session 端点状态已损坏".to_string())?
            .get_mut(mux_session_id)
        {
            endpoint.reservation.take();
        }
        Ok(port)
    }

    fn reserve_session_cdp_port(&self, mux_session_id: &str, port: u16) {
        let reservation =
            TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).ok();
        if let Ok(mut endpoints) = self.session_endpoints.lock() {
            endpoints.insert(
                mux_session_id.to_string(),
                ReservedCdpEndpoint { port, reservation },
            );
        }
    }

    pub fn navigate(&self, runtime_id: &str, url: &str) -> Result<(), String> {
        let url = normalize_url(url)?;
        self.send_cdp(runtime_id, "Page.navigate", json!({"url": url}))
    }

    pub fn focus_external_window(&self, runtime_id: &str) -> Result<(), String> {
        let process_id = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?
            .get(runtime_id)
            .map(|runtime| runtime.summary.process_id)
            .ok_or_else(|| "Browser Runtime 不存在或已经停止".to_string())?;
        focus_chrome_window(process_id)
    }

    pub fn resize(&self, runtime_id: &str, width: u32, height: u32) -> Result<(), String> {
        let width = width.clamp(320, 3840);
        let height = height.clamp(200, 2160);
        self.send_cdp(
            runtime_id,
            "Emulation.setDeviceMetricsOverride",
            json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": false}),
        )
    }

    pub fn mouse(&self, runtime_id: &str, event: BrowserMouseEvent) -> Result<(), String> {
        if !matches!(
            event.event_type.as_str(),
            "mousePressed" | "mouseReleased" | "mouseMoved" | "mouseWheel"
        ) {
            return Err("不支持的浏览器鼠标事件".into());
        }
        self.send_cdp(
            runtime_id,
            "Input.dispatchMouseEvent",
            json!({
                "type": event.event_type,
                "x": event.x.max(0.0),
                "y": event.y.max(0.0),
                "button": if event.button.is_empty() { "none" } else { &event.button },
                "buttons": event.buttons,
                "deltaX": event.delta_x,
                "deltaY": event.delta_y,
                "modifiers": event.modifiers
            }),
        )
    }

    pub fn key(&self, runtime_id: &str, event: BrowserKeyEvent) -> Result<(), String> {
        if !matches!(event.event_type.as_str(), "keyDown" | "keyUp" | "char") {
            return Err("不支持的浏览器键盘事件".into());
        }
        self.send_cdp(
            runtime_id,
            "Input.dispatchKeyEvent",
            json!({
                "type": event.event_type,
                "key": event.key,
                "code": event.code,
                "text": event.text,
                "unmodifiedText": event.text,
                "modifiers": event.modifiers
            }),
        )
    }

    pub fn insert_text(&self, runtime_id: &str, text: &str) -> Result<(), String> {
        if text.len() > 256 * 1024 {
            return Err("浏览器输入文本超过 256 KiB 限制".into());
        }
        self.send_cdp(runtime_id, "Input.insertText", json!({"text": text}))
    }

    pub async fn click(&self, runtime_id: &str, selector: &str) -> Result<bool, String> {
        let selector = validate_selector(selector)?;
        let encoded = serde_json::to_string(selector).map_err(|error| error.to_string())?;
        let result = self
            .evaluate(
                runtime_id,
                &format!(
                    "(() => {{ const element = document.querySelector({encoded}); if (!element) return false; element.scrollIntoView({{ block: 'center', inline: 'center' }}); element.click(); return true; }})()"
                ),
            )
            .await?;
        Ok(result.get("value").and_then(Value::as_bool) == Some(true))
    }

    pub async fn type_text(
        &self,
        runtime_id: &str,
        selector: &str,
        text: &str,
        clear: bool,
    ) -> Result<bool, String> {
        let selector = validate_selector(selector)?;
        if text.len() > 256 * 1024 {
            return Err("浏览器输入文本超过 256 KiB 限制".into());
        }
        let encoded = serde_json::to_string(selector).map_err(|error| error.to_string())?;
        let focus = self
            .evaluate(
                runtime_id,
                &format!(
                    "(() => {{ const element = document.querySelector({encoded}); if (!element) return false; element.scrollIntoView({{ block: 'center', inline: 'center' }}); element.focus(); {} return true; }})()",
                    if clear {
                        "if ('value' in element) { const prototype = Object.getPrototypeOf(element); const setter = Object.getOwnPropertyDescriptor(prototype, 'value')?.set; if (setter) setter.call(element, ''); else element.value = ''; element.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward', data: null })); } else if (element.isContentEditable) { element.textContent = ''; element.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward', data: null })); }"
                    } else {
                        ""
                    }
                ),
            )
            .await?;
        if focus.get("value").and_then(Value::as_bool) != Some(true) {
            return Ok(false);
        }
        self.insert_text(runtime_id, text)?;
        Ok(true)
    }

    pub fn press(&self, runtime_id: &str, shortcut: &str) -> Result<(), String> {
        let (key, code, text, modifiers, virtual_key_code) = parse_shortcut(shortcut)?;
        for event_type in ["rawKeyDown", "keyUp"] {
            self.send_cdp(
                runtime_id,
                "Input.dispatchKeyEvent",
                json!({
                    "type": event_type,
                    "key": key,
                    "code": code,
                    "text": if event_type == "rawKeyDown" { text.as_str() } else { "" },
                    "unmodifiedText": if event_type == "rawKeyDown" { text.as_str() } else { "" },
                    "modifiers": modifiers,
                    "windowsVirtualKeyCode": virtual_key_code,
                    "nativeVirtualKeyCode": virtual_key_code
                }),
            )?;
        }
        Ok(())
    }

    pub fn scroll(
        &self,
        runtime_id: &str,
        delta_x: f64,
        delta_y: f64,
        x: f64,
        y: f64,
    ) -> Result<(), String> {
        if ![delta_x, delta_y, x, y]
            .iter()
            .all(|value| value.is_finite())
        {
            return Err("浏览器滚动参数必须是有限数字".into());
        }
        if delta_x == 0.0 && delta_y == 0.0 {
            return Err("浏览器滚动距离不能同时为 0".into());
        }
        self.send_cdp(
            runtime_id,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": x.max(0.0),
                "y": y.max(0.0),
                "deltaX": delta_x.clamp(-100_000.0, 100_000.0),
                "deltaY": delta_y.clamp(-100_000.0, 100_000.0)
            }),
        )
    }

    pub async fn screenshot(&self, runtime_id: &str) -> Result<String, String> {
        let result = self
            .call_cdp(
                runtime_id,
                "Page.captureScreenshot",
                json!({"format": "png", "fromSurface": true, "captureBeyondViewport": false}),
            )
            .await?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "Chrome 截图响应缺少图像数据".to_string())?;
        BASE64
            .decode(data)
            .map_err(|error| format!("Chrome 截图数据无效: {error}"))?;
        Ok(format!("data:image/png;base64,{data}"))
    }

    pub async fn snapshot(&self, runtime_id: &str) -> Result<Value, String> {
        self.call_cdp(
            runtime_id,
            "Accessibility.getFullAXTree",
            json!({"depth": 12}),
        )
        .await
    }

    pub async fn evaluate(&self, runtime_id: &str, expression: &str) -> Result<Value, String> {
        if expression.len() > 256 * 1024 {
            return Err("浏览器表达式超过 256 KiB 限制".into());
        }
        let result = self
            .call_cdp(
                runtime_id,
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true,
                    "userGesture": true
                }),
            )
            .await?;
        if let Some(exception) = result.get("exceptionDetails") {
            return Err(format!("页面脚本执行失败: {exception}"));
        }
        Ok(result.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn wait_for_selector(
        &self,
        runtime_id: &str,
        selector: &str,
        timeout_ms: u64,
    ) -> Result<bool, String> {
        let selector = validate_selector(selector)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(100, 30_000));
        let encoded = serde_json::to_string(selector).map_err(|error| error.to_string())?;
        while Instant::now() < deadline {
            let result = self
                .evaluate(
                    runtime_id,
                    &format!("Boolean(document.querySelector({encoded}))"),
                )
                .await?;
            if result.get("value").and_then(Value::as_bool) == Some(true) {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(false)
    }

    fn send_cdp(&self, runtime_id: &str, method: &str, params: Value) -> Result<(), String> {
        let guard = self
            .runtimes
            .lock()
            .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?;
        let runtime = guard
            .get(runtime_id)
            .ok_or_else(|| "Browser Runtime 不存在或已经停止".to_string())?;
        runtime
            .cdp_tx
            .send(CdpCommand {
                payload: json!({"id": next_command_id(), "method": method, "params": params}),
                response: None,
            })
            .map_err(|_| "Chrome CDP 连接已经关闭".to_string())
    }

    async fn call_cdp(
        &self,
        runtime_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let id = next_command_id();
        let (response_tx, response_rx) = oneshot::channel();
        {
            let guard = self
                .runtimes
                .lock()
                .map_err(|_| "浏览器 Runtime 状态已损坏".to_string())?;
            let runtime = guard
                .get(runtime_id)
                .ok_or_else(|| "Browser Runtime 不存在或已经停止".to_string())?;
            runtime
                .cdp_tx
                .send(CdpCommand {
                    payload: json!({"id": id, "method": method, "params": params}),
                    response: Some(response_tx),
                })
                .map_err(|_| "Chrome CDP 连接已经关闭".to_string())?;
        }
        tokio::time::timeout(Duration::from_secs(10), response_rx)
            .await
            .map_err(|_| format!("Chrome CDP 操作 {method} 超时"))?
            .map_err(|_| "Chrome CDP 响应通道已经关闭".to_string())?
    }
}

impl Drop for BrowserRuntimeManager {
    fn drop(&mut self) {
        let Ok(runtimes) = self.runtimes.get_mut() else {
            return;
        };
        for (_, mut runtime) in runtimes.drain() {
            if !matches!(runtime.child.try_wait(), Ok(Some(_))) {
                close_process_tree(&mut runtime.child);
                let _ = runtime.child.kill();
            }
            let profile_path = PathBuf::from(&runtime.summary.profile_path);
            let _ = runtime.child.wait();
            if runtime.retain_profile {
                let _ = mark_chrome_profile_clean(&profile_path);
            } else {
                let _ = std::fs::remove_dir_all(profile_path);
            }
        }
    }
}

pub fn try_run_mcp_browser(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("mcp")
        || !matches!(args.get(2).map(String::as_str), Some("browser" | "chrome"))
    {
        return None;
    }
    let availability_probe = args.get(3).map(String::as_str) == Some("available");
    let inert_when_unmanaged = !availability_probe
        && args
            .iter()
            .skip(3)
            .any(|arg| arg == "--inert-when-unmanaged");
    let session_id = match std::env::var("LUNA_MUX_SESSION_ID") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            if inert_when_unmanaged {
                return Some(crate::luna_mcp_proxy::run_inert_mcp_stdio("agent-browser"));
            }
            if !availability_probe {
                eprintln!(
                    "Luna Mux Browser MCP 需要在 Luna Mux 终端中启动，并继承 LUNA_MUX_SESSION_ID。\n"
                );
            }
            return Some(1);
        }
    };
    let reserved_port = std::env::var("LUNA_MUX_BROWSER_CDP_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port > 0);
    let registry_path = browser_registry_path();
    let entries = std::fs::read_to_string(&registry_path)
        .ok()
        .and_then(|contents| {
            serde_json::from_str::<Vec<BrowserRuntimeRegistryEntry>>(&contents).ok()
        })
        .unwrap_or_default();
    let matching = entries
        .into_iter()
        .filter(|entry| {
            entry.mux_session_id == session_id
                && entry.status == BrowserRuntimeStatus::Running
                && entry.profile_path.contains("browser-profiles")
                && std::net::TcpStream::connect_timeout(
                    &SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), entry.cdp_port),
                    Duration::from_millis(250),
                )
                .is_ok()
        })
        .collect::<Vec<_>>();
    if matching.len() > 1 {
        if !availability_probe {
            eprintln!(
                "当前 Session 同时运行了多个 Chrome。请只保留一个 Browser Runtime 后重试。\n"
            );
        }
        return Some(1);
    }
    let tool_profiles = matching
        .first()
        .map(|runtime| runtime.tool_profiles.clone())
        .unwrap_or_else(default_agent_browser_tool_profiles);
    let tools_arg = agent_browser_tools_arg(&tool_profiles);
    let cdp_port = matching
        .first()
        .map(|runtime| runtime.cdp_port)
        .or(reserved_port);
    let Some(cdp_port) = cdp_port else {
        if inert_when_unmanaged {
            return Some(crate::luna_mcp_proxy::run_inert_mcp_stdio("agent-browser"));
        }
        if !availability_probe {
            eprintln!("当前终端没有 Luna Mux Browser CDP 端点。请在 Luna Mux 中重新启动此终端。\n");
        }
        return Some(1);
    };
    let agent_browser = match resolve_agent_browser_binary() {
        Ok(path) => path,
        Err(error) => {
            if inert_when_unmanaged {
                return Some(crate::luna_mcp_proxy::run_inert_mcp_stdio("agent-browser"));
            }
            if !availability_probe {
                eprintln!("Luna Mux 无法启动 Browser MCP：{error}");
            }
            return Some(1);
        }
    };
    if availability_probe {
        return Some(0);
    }
    let scope = agent_browser_scope(&session_id);
    let config_path = match create_agent_browser_mcp_config(&scope, cdp_port) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("Luna Mux 无法创建 Browser MCP 配置：{error}");
            return Some(1);
        }
    };
    ensure_agent_browser_skills_dir();
    let mut command = Command::new(&agent_browser);
    if let Err(error) = configure_agent_browser_command(&mut command) {
        let _ = std::fs::remove_file(&config_path);
        eprintln!("Luna Mux 无法准备 Browser MCP 环境：{error}");
        return Some(1);
    }
    configure_agent_browser_session_env(&mut command, &scope);
    command
        .args(["--input-mode", AGENT_BROWSER_INPUT_MODE])
        .arg("mcp")
        .args(["--tools", &tools_arg])
        .env("AGENT_BROWSER_CONFIG", &config_path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Err(error) = ensure_agent_browser_mcp_config(&config_path, &scope, cdp_port) {
        let _ = std::fs::remove_file(&config_path);
        eprintln!("Luna Mux 无法恢复 Browser MCP 配置：{error}");
        return Some(1);
    }
    let status = command.status();
    let _ = std::fs::remove_file(&config_path);
    match status {
        Ok(status) => Some(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!(
                "无法通过 {} 启动 agent-browser MCP: {error}",
                agent_browser.display()
            );
            Some(1)
        }
    }
}

const REMOTE_MCP_BRIDGE_PREAMBLE: &str = "LUNA_MUX_BROWSER_MCP_V1 ";
static REMOTE_BROWSER_BRIDGE_SEMAPHORE: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(8));

const FORBIDDEN_REMOTE_BROWSER_TOOLS: &[&str] = &[
    "agent_browser_connect",
    "agent_browser_install",
    "agent_browser_upgrade",
    "agent_browser_plugin_add",
    "agent_browser_plugin_run",
    "agent_browser_dashboard_start",
];

const REMOTE_MCP_MAX_REQUEST_FRAME_BYTES: usize = 16 * 1024 * 1024;
const REMOTE_MCP_MAX_RESPONSE_FRAME_BYTES: usize = 64 * 1024 * 1024;

fn remote_browser_mcp_object_denial(obj: &Value) -> Option<String> {
    if obj.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let params = obj.get("params")?;
    let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
    if FORBIDDEN_REMOTE_BROWSER_TOOLS.contains(&name) {
        return Some(format!(
            "Luna Mux blocks {name} over the remote Browser MCP bridge."
        ));
    }
    let has_named_session = match params.get("arguments").and_then(|args| args.get("session")) {
        None | Some(Value::Null) => false,
        Some(Value::String(session)) => !session.trim().is_empty(),
        Some(_) => true,
    };
    if has_named_session {
        return Some(
            "Named browser sessions are blocked; omit session to use the bound session.".into(),
        );
    }
    None
}

fn jsonrpc_policy_error(id: Value, reason: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32602,
            "message": reason
        }
    })
}

fn check_remote_browser_mcp_request_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    match parsed {
        Value::Object(_) => {
            let reason = remote_browser_mcp_object_denial(&parsed)?;
            let id = parsed.get("id").cloned().unwrap_or(Value::Null);
            Some(format!("{}\n", jsonrpc_policy_error(id, &reason)))
        }
        Value::Array(items) => {
            let denials = items
                .iter()
                .map(remote_browser_mcp_object_denial)
                .collect::<Vec<_>>();
            if denials.iter().all(Option::is_none) {
                return None;
            }
            let responses = items
                .iter()
                .zip(denials.iter())
                .filter_map(|(item, denial)| {
                    let id = item.get("id")?.clone();
                    let reason = denial.as_deref().unwrap_or(
                        "Batch rejected because another request violated remote Browser MCP policy.",
                    );
                    Some(jsonrpc_policy_error(id, reason))
                })
                .collect::<Vec<_>>();
            if responses.is_empty() {
                // Notification-only batch with forbidden calls: drop without forwarding.
                Some(String::new())
            } else {
                Some(format!("{}\n", Value::Array(responses)))
            }
        }
        _ => None,
    }
}

async fn read_bounded_line<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(buf.len());
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let take = newline.map(|idx| idx + 1).unwrap_or(available.len());
        if buf.len().saturating_add(take) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("remote Browser MCP frame exceeded {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(buf.len());
        }
    }
}

pub(crate) async fn bridge_remote_agent_browser_mcp<S>(
    mut stream: S,
    expected_token: &str,
    mux_session_id: &str,
    cdp_port: u16,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _bridge_permit = REMOTE_BROWSER_BRIDGE_SEMAPHORE
        .try_acquire()
        .map_err(|_| "远程 Browser MCP 并发会话过多，请稍后重试".to_string())?;
    record_remote_bridge_diagnostic(&format!(
        "bridge connection accepted: session={mux_session_id}, cdp_port={cdp_port}"
    ));
    let preamble = tokio::time::timeout(Duration::from_secs(5), async {
        let mut preamble = Vec::with_capacity(128);
        loop {
            if preamble.len() >= 512 {
                return Err("远程 Browser MCP 认证信息过长".to_string());
            }
            let byte = stream.read_u8().await.map_err(|error| error.to_string())?;
            match byte {
                b'\n' => break,
                b'\\' => {
                    let next = stream.read_u8().await.map_err(|error| error.to_string())?;
                    if next == b'n' {
                        break;
                    }
                    preamble.push(byte);
                    preamble.push(next);
                }
                _ => preamble.push(byte),
            }
        }
        Ok(preamble)
    })
    .await
    .map_err(|_| "远程 Browser MCP 认证超时".to_string())??;
    let expected = format!("{REMOTE_MCP_BRIDGE_PREAMBLE}{expected_token}");
    if !crate::runtime_env::constant_time_eq(&preamble, expected.as_bytes()) {
        record_remote_bridge_diagnostic(&format!(
            "bridge authentication failed: session={mux_session_id}, received_prefix_len={}",
            preamble.len()
        ));
        return Err("远程 Browser MCP 认证失败".into());
    }
    record_remote_bridge_diagnostic(&format!(
        "bridge authentication succeeded: session={mux_session_id}, cdp_port={cdp_port}"
    ));

    let binary = resolve_agent_browser_binary()?;
    let scope = agent_browser_scope(mux_session_id);
    let tools_arg = agent_browser_tools_for_runtime(mux_session_id, cdp_port);
    let config_path = create_agent_browser_mcp_config(&scope, cdp_port)?;
    record_remote_bridge_diagnostic(&format!(
        "starting agent-browser MCP: session={mux_session_id}, cdp_port={cdp_port}, binary={}",
        binary.display()
    ));
    ensure_agent_browser_skills_dir();
    let mut command = Command::new(binary);
    if let Err(error) = configure_agent_browser_command(&mut command) {
        let _ = std::fs::remove_file(&config_path);
        return Err(error);
    }
    configure_agent_browser_session_env(&mut command, &scope);
    command
        .args(["--input-mode", AGENT_BROWSER_INPUT_MODE])
        .arg("mcp")
        .args(["--tools", &tools_arg])
        .env("AGENT_BROWSER_CONFIG", &config_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Keep stderr observable.  A remote MCP client only reports that the
        // stdio connection closed when this child fails during startup;
        // discarding stderr turns the actual startup error into an opaque
        // handshake failure.
        .stderr(Stdio::piped());
    ensure_agent_browser_mcp_config(&config_path, &scope, cdp_port)?;
    let mut child = match tokio::process::Command::from(command).spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(config_path);
            record_remote_bridge_diagnostic(&format!(
                "agent-browser spawn failed: session={mux_session_id}, error={error}"
            ));
            return Err(format!("无法启动远程 agent-browser MCP：{error}"));
        }
    };
    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "无法打开远程 agent-browser MCP 输入".to_string())?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法打开远程 agent-browser MCP 输出".to_string())?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| "无法打开远程 agent-browser MCP 错误输出".to_string())?;
    let stderr_task = tokio::spawn(async move {
        let mut stderr = Vec::new();
        let result = child_stderr.take(16 * 1024).read_to_end(&mut stderr).await;
        (result, stderr)
    });
    let (remote_read, remote_write) = tokio::io::split(stream);
    let remote_write = Arc::new(tokio::sync::Mutex::new(remote_write));
    let remote_write_for_policy = remote_write.clone();
    let upstream = async move {
        let mut reader = tokio::io::BufReader::new(remote_read);
        let mut line = Vec::new();
        let mut total_bytes: u64 = 0;
        let result: std::io::Result<u64> = loop {
            match read_bounded_line(&mut reader, &mut line, REMOTE_MCP_MAX_REQUEST_FRAME_BYTES).await
            {
                Ok(0) => break Ok(total_bytes),
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n as u64);
                    if let Ok(text) = std::str::from_utf8(&line)
                        && let Some(rejection) = check_remote_browser_mcp_request_line(text)
                    {
                        if !rejection.is_empty() {
                            let mut writer = remote_write_for_policy.lock().await;
                            if let Err(error) = writer.write_all(rejection.as_bytes()).await {
                                break Err(error);
                            }
                            let _ = writer.flush().await;
                        }
                        continue;
                    }
                    if let Err(error) = child_stdin.write_all(&line).await {
                        break Err(error);
                    }
                    let _ = child_stdin.flush().await;
                }
                Err(error) => break Err(error),
            }
        };
        let _ = child_stdin.shutdown().await;
        result
    };
    let downstream = async move {
        let mut reader = tokio::io::BufReader::new(child_stdout);
        let mut line = Vec::new();
        let mut total_bytes: u64 = 0;
        let result: std::io::Result<u64> = loop {
            match read_bounded_line(&mut reader, &mut line, REMOTE_MCP_MAX_RESPONSE_FRAME_BYTES)
                .await
            {
                Ok(0) => break Ok(total_bytes),
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n as u64);
                    let mut writer = remote_write.lock().await;
                    if let Err(error) = writer.write_all(&line).await {
                        break Err(error);
                    }
                    let _ = writer.flush().await;
                }
                Err(error) => break Err(error),
            }
        };
        let mut writer = remote_write.lock().await;
        let _ = writer.shutdown().await;
        result
    };
    tokio::pin!(upstream);
    tokio::pin!(downstream);
    // A client may half-close its input after sending initialize.  That EOF
    // must only be forwarded to agent-browser's stdin; killing the child at
    // that point drops a valid initialize response.  Keep draining stdout
    // until the child exits.  If stdout closes first, the child really did
    // terminate before completing MCP startup and can be stopped immediately.
    let (direction, result, stop_child) = tokio::select! {
        result = &mut upstream => {
            match result {
                Ok(_) => ("remote input EOF", downstream.await, true),
                Err(error) => ("remote input", Err(error), true),
            }
        },
        result = &mut downstream => ("agent-browser output", result, true),
    };
    if stop_child {
        let _ = child.kill().await;
    }
    let status = child.wait().await.ok();
    let stderr = match stderr_task.await {
        Ok((Ok(_), bytes)) => String::from_utf8_lossy(&bytes).trim().to_string(),
        Ok((Err(error), _)) => format!("读取 agent-browser stderr 失败：{error}"),
        Err(error) => format!("收集 agent-browser stderr 失败：{error}"),
    };
    let _ = std::fs::remove_file(config_path);
    if let Err(error) = result {
        record_remote_bridge_diagnostic(&format!(
            "bridge copy failed: session={mux_session_id}, direction={direction}, exit={:?}, stderr={stderr}",
            status.as_ref().and_then(std::process::ExitStatus::code)
        ));
        return Err(format!(
            "远程 Browser MCP 桥接失败（{direction}）：{error}{}",
            if stderr.is_empty() {
                String::new()
            } else {
                format!("；agent-browser stderr: {stderr}")
            }
        ));
    }

    // The normal lifetime of an MCP server is longer than the first request.
    // If its stdout closes first, report its exit status/stderr instead of
    // silently turning that failure into the client's generic EOF error.
    if direction == "agent-browser output" {
        let exit = status
            .as_ref()
            .and_then(std::process::ExitStatus::code)
            .map_or_else(|| "unknown".to_string(), |code| code.to_string());
        record_remote_bridge_diagnostic(&format!(
            "agent-browser stdout closed: session={mux_session_id}, exit={exit}, stderr={stderr}"
        ));
        return Err(format!(
            "agent-browser 在 MCP 初始化期间关闭了 stdout（退出码 {exit}）{}",
            if stderr.is_empty() {
                String::new()
            } else {
                format!("；stderr: {stderr}")
            }
        ));
    }
    if direction == "remote input EOF" {
        if let Some(status) = status.as_ref().filter(|status| !status.success()) {
            let exit = status
                .code()
                .map_or_else(|| "unknown".to_string(), |code| code.to_string());
            record_remote_bridge_diagnostic(&format!(
                "agent-browser exited after remote input EOF: session={mux_session_id}, exit={exit}, stderr={stderr}"
            ));
            return Err(format!(
                "agent-browser 在远端输入结束后退出（退出码 {exit}）{}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!("；stderr: {stderr}")
                }
            ));
        }
        return Ok(());
    }
    record_remote_bridge_diagnostic(&format!(
        "remote input closed before agent-browser output: session={mux_session_id}, exit={:?}, stderr={stderr}",
        status.as_ref().and_then(std::process::ExitStatus::code)
    ));
    Ok(())
}

#[cfg(test)]
mod remote_mcp_bridge_tests {
    use super::bridge_remote_agent_browser_mcp;
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn remote_bridge_rejects_the_wrong_token_before_starting_a_sidecar() {
        let (mut client, server) = tokio::io::duplex(1024);
        let request = tokio::spawn(async move {
            client
                .write_all(b"LUNA_MUX_BROWSER_MCP_V1 wrong-token\n")
                .await
                .unwrap();
        });
        let error = bridge_remote_agent_browser_mcp(server, "expected-token", "session-1", 43129)
            .await
            .unwrap_err();
        request.await.unwrap();
        assert_eq!(error, "远程 Browser MCP 认证失败");
    }

    #[tokio::test]
    async fn remote_bridge_accepts_legacy_literal_newline_delimiter() {
        let (mut client, server) = tokio::io::duplex(1024);
        let bridge = tokio::spawn(async move {
            bridge_remote_agent_browser_mcp(server, "expected-token", "session-1", 43129).await
        });
        client
            .write_all(
                b"LUNA_MUX_BROWSER_MCP_V1 expected-token\\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        BufReader::new(&mut client)
            .read_line(&mut response)
            .await
            .expect("read initialize response");
        let response: Value = serde_json::from_str(response.trim()).expect("valid MCP JSON");
        assert_eq!(response["result"]["serverInfo"]["name"], "agent-browser");
        drop(client);
        bridge.abort();
    }

    #[tokio::test]
    async fn remote_bridge_forwards_a_real_initialize_response() {
        // This exercises the complete local half of the SSH path with the
        // bundled sidecar, without requiring a remote host or a live Chrome
        // page: agent-browser can answer MCP initialize before any browser
        // target is touched.
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let bridge = tokio::spawn(async move {
            bridge_remote_agent_browser_mcp(server, "expected-token", "session-1", 43129).await
        });
        client
            .write_all(
                b"LUNA_MUX_BROWSER_MCP_V1 expected-token\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let mut response = String::new();
        BufReader::new(&mut client)
            .read_line(&mut response)
            .await
            .expect("read initialize response");
        let response: Value = serde_json::from_str(response.trim()).expect("valid MCP JSON");
        assert_eq!(response["result"]["serverInfo"]["name"], "agent-browser");
        drop(client);
        bridge.abort();
    }

    #[tokio::test]
    async fn remote_bridge_does_not_drop_initialize_when_client_half_closes_input() {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let bridge = tokio::spawn(async move {
            bridge_remote_agent_browser_mcp(server, "expected-token", "session-1", 43129).await
        });
        client
            .write_all(
                b"LUNA_MUX_BROWSER_MCP_V1 expected-token\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            )
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut response = String::new();
        BufReader::new(&mut client)
            .read_line(&mut response)
            .await
            .expect("read initialize response");
        let response: Value = serde_json::from_str(response.trim()).expect("valid MCP JSON");
        assert_eq!(response["result"]["serverInfo"]["name"], "agent-browser");
        drop(client);
        bridge.abort();
    }
}

fn resolve_agent_browser_binary() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("LUNA_MUX_AGENT_BROWSER_PATH")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return path
            .is_file()
            .then_some(path.clone())
            .ok_or_else(|| format!("显式配置的 agent-browser 路径不存在：{}", path.display()));
    }

    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let runtime_name = if cfg!(windows) {
        "agent-browser.exe"
    } else {
        "agent-browser"
    };
    let source_name = agent_browser_sidecar_source_name();
    let mut candidates = Vec::new();
    if let Some(parent) = executable.parent() {
        candidates.push(parent.join(runtime_name));
        candidates.push(parent.join(source_name));
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("binaries")
            .join(source_name),
    );
    if let Some(path) = candidates.into_iter().find(|path| path.is_file()) {
        return Ok(path);
    }

    #[cfg(windows)]
    let discovered = {
        let mut discovery_command = Command::new("where.exe");
        let _ = configure_agent_browser_command(&mut discovery_command);
        discovery_command
            .arg("agent-browser.exe")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| first_existing_path(&output.stdout))
    };
    #[cfg(not(windows))]
    let discovered = Command::new("which")
        .arg("agent-browser")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| first_existing_path(&output.stdout));
    discovered
        .ok_or_else(|| "未找到原生 agent-browser sidecar；请重新运行应用构建准备步骤".to_string())
}

fn first_existing_path(output: &[u8]) -> Option<PathBuf> {
    String::from_utf8_lossy(output)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

fn agent_browser_sidecar_source_name() -> &'static str {
    #[cfg(all(windows, target_arch = "x86_64"))]
    return "agent-browser-x86_64-pc-windows-msvc.exe";
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return "agent-browser-x86_64-apple-darwin";
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return "agent-browser-aarch64-apple-darwin";
    #[allow(unreachable_code)]
    "agent-browser"
}

/// Directory agent-browser reads its bundled skills from.
///
/// Luna Mux bundles none, and the directory exists so the three `state`-profile
/// skills tools report that plainly instead of failing with the sidecar's advice
/// to "reinstall via npm", which nothing in a packaged app can act on.  Upstream
/// ships what would go here: a core skill that teaches the `agent-browser`
/// command line and a named session per task, both of which the Luna Mux browser
/// contract forbids because Luna Mux owns the browser process and pins every call
/// to the injected default session, plus a set of Vercel-internal workflows that
/// mean nothing to this product.  Installing them would answer the skills tools
/// by handing Agents guidance that contradicts the contract they were given.
fn agent_browser_skills_root() -> PathBuf {
    browser_data_root().join("agent-browser-skills")
}

/// Create the skills root before a `mcp` spawn.  Only an MCP server reads
/// skills, so only the two MCP launch paths call this, and a failure is not
/// fatal: agent-browser then reports a missing skills directory, which is what
/// leaving the tools exposed without this call would have done anyway.
fn ensure_agent_browser_skills_dir() {
    let root = agent_browser_skills_root();
    if let Err(error) = std::fs::create_dir_all(&root) {
        eprintln!(
            "Luna Mux 无法创建 Browser skills 目录 {}：{error}",
            root.display()
        );
    }
}

#[cfg(not(windows))]
fn configure_agent_browser_command(command: &mut Command) -> Result<(), String> {
    let socket_dir = agent_browser_socket_dir()?;
    command
        .env("AGENT_BROWSER_SOCKET_DIR", socket_dir)
        .env("AGENT_BROWSER_SKILLS_DIR", agent_browser_skills_root());
    Ok(())
}

#[cfg(windows)]
fn configure_agent_browser_command(command: &mut Command) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    command
        .creation_flags(CREATE_NO_WINDOW)
        .env("AGENT_BROWSER_SKILLS_DIR", agent_browser_skills_root());
    Ok(())
}

fn agent_browser_session_name(scope: &str) -> &str {
    #[cfg(windows)]
    {
        scope
    }
    #[cfg(not(windows))]
    {
        let _ = scope;
        AGENT_BROWSER_UNIX_SESSION
    }
}

fn configure_agent_browser_session_env(command: &mut Command, scope: &str) {
    command
        .env("AGENT_BROWSER_SESSION", agent_browser_session_name(scope))
        .env("AGENT_BROWSER_NAMESPACE", scope);
}

fn agent_browser_scope(mux_session_id: &str) -> String {
    #[cfg(windows)]
    {
        let safe = mux_session_id
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        format!("luna-mux-{safe}")
    }
    #[cfg(not(windows))]
    {
        use sha2::{Digest, Sha256};

        let digest = Sha256::digest(mux_session_id.as_bytes());
        format!(
            "lm-{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&digest[..12])
        )
    }
}

fn create_agent_browser_mcp_config(scope: &str, cdp_port: u16) -> Result<PathBuf, String> {
    let root = std::env::temp_dir().join("luna-mux").join("agent-browser");
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let path = root.join(format!("{scope}-{}.json", Uuid::new_v4()));
    write_agent_browser_mcp_config(&path, scope, cdp_port)?;
    Ok(path)
}

fn write_agent_browser_mcp_config(path: &Path, scope: &str, cdp_port: u16) -> Result<(), String> {
    let config = AgentBrowserMcpConfig {
        cdp: cdp_port.to_string(),
        content_boundaries: true,
        max_output: 50_000,
        pin_tab: true,
        annotate: true,
        use_system_ca: true,
        download_path: agent_browser_download_dir(scope)
            .to_string_lossy()
            .into_owned(),
    };
    let contents = serde_json::to_vec_pretty(&config).map_err(|error| error.to_string())?;
    crate::runtime_env::write_private_file(path, &contents)
}

fn ensure_agent_browser_mcp_config(path: &Path, scope: &str, cdp_port: u16) -> Result<(), String> {
    if path.exists() {
        Ok(())
    } else {
        write_agent_browser_mcp_config(path, scope, cdp_port)
    }
}

/// Remove configuration files left behind by an interrupted agent-browser
/// process.  The config is only needed while the MCP process starts; normal
/// shutdown removes it, but a forced app/process termination can skip that
/// cleanup.  Keep the matcher deliberately narrow so unrelated files in the
/// shared temporary directory are never touched.
fn cleanup_stale_agent_browser_configs() {
    let root = std::env::temp_dir().join("luna-mux").join("agent-browser");
    cleanup_agent_browser_config_dir(&root);
}

fn cleanup_agent_browser_config_dir(root: &Path) {
    cleanup_agent_browser_config_dir_at(root, std::time::SystemTime::now());
}

fn cleanup_agent_browser_config_dir_at(root: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file()
            || !entry
                .file_name()
                .to_str()
                .is_some_and(is_agent_browser_config_filename)
            || !entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .is_some_and(|modified| {
                    now.duration_since(modified)
                        .is_ok_and(|age| age >= AGENT_BROWSER_CONFIG_STALE_AGE)
                })
        {
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
}

fn is_agent_browser_config_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    // UUIDs contain hyphens themselves, so parse the fixed-width suffix
    // instead of splitting on the last hyphen.
    let Some(uuid_start) = stem.len().checked_sub(36) else {
        return false;
    };
    let Some((scope, uuid)) = stem.get(..uuid_start).and_then(|prefix| {
        prefix
            .strip_suffix('-')
            .and_then(|scope| stem.get(uuid_start..).map(|uuid| (scope, uuid)))
    }) else {
        return false;
    };
    (scope.starts_with("luna-mux-") || scope.starts_with("lm-")) && Uuid::parse_str(uuid).is_ok()
}

pub(crate) async fn warm_agent_browser_session(
    mux_session_id: &str,
    cdp_port: u16,
) -> Result<(), String> {
    let bootstrap_target = sole_blank_page_target(cdp_port).await?;
    let binary = resolve_agent_browser_binary()?;
    let scope = agent_browser_scope(mux_session_id);
    let config_path = create_agent_browser_mcp_config(&scope, cdp_port)?;
    let result = tokio::task::spawn_blocking(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let run_probe = |arguments: &[&str], stage: &str| -> Result<(i32, String), String> {
            let mut command = Command::new(&binary);
            configure_agent_browser_command(&mut command)?;
            configure_agent_browser_session_env(&mut command, &scope);
            let stdout_path = std::env::temp_dir()
                .join(format!("luna-mux-ab-stdout-{}.log", Uuid::new_v4()));
            let stderr_path = std::env::temp_dir()
                .join(format!("luna-mux-ab-stderr-{}.log", Uuid::new_v4()));
            let stdout = std::fs::File::create(&stdout_path)
                .map_err(|error| format!("agent-browser {stage} log create failed: {error}"))?;
            let stderr = std::fs::File::create(&stderr_path)
                .map_err(|error| format!("agent-browser {stage} log create failed: {error}"))?;
            command
                .args(arguments)
                .env("AGENT_BROWSER_CONFIG", &config_path)
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr));
            let mut child = command
                .spawn()
                .map_err(|error| format!("无法启动 agent-browser {stage}：{error}"))?;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let stdout_output =
                            std::fs::read_to_string(&stdout_path).unwrap_or_default();
                        let stderr_output =
                            std::fs::read_to_string(&stderr_path).unwrap_or_default();
                        let _ = std::fs::remove_file(&stdout_path);
                        let _ = std::fs::remove_file(&stderr_path);
                        let mut output = stdout_output.trim().to_string();
                        if !stderr_output.trim().is_empty() {
                            if !output.is_empty() {
                                output.push_str("; ");
                            }
                            output.push_str(stderr_output.trim());
                        }
                        return Ok((status.code().unwrap_or(1), output));
                    }
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = std::fs::remove_file(&stdout_path);
                        let _ = std::fs::remove_file(&stderr_path);
                        return Err(format!("agent-browser {stage}超时"));
                    }
                    Err(error) => {
                        let _ = std::fs::remove_file(&stdout_path);
                        let _ = std::fs::remove_file(&stderr_path);
                        return Err(format!("无法读取 agent-browser {stage}状态：{error}"));
                    }
                }
            }
        };
        let result = (|| {
            let (initial_code, initial_output) =
                run_probe(&["--json", "get", "url"], "连接预热")?;
            if initial_code == 0 {
                return Ok(());
            }

            // A managed Chrome restart invalidates agent-browser's persisted CDP
            // target ID. Temporarily relax the sticky pin so it adopts an existing
            // page, then immediately restore strict Session-to-tab binding.
            let (rebind_code, rebind_output) = run_probe(
                &["--no-pin-tab", "--json", "get", "url"],
                "旧标签页重新绑定",
            )?;
            if rebind_code != 0 {
                let details = [initial_output, rebind_output]
                    .into_iter()
                    .filter(|output| !output.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(format!(
                    "agent-browser 连接预热失败（初始退出码 {initial_code}，重新绑定退出码 {rebind_code}）{}",
                    if details.is_empty() {
                        String::new()
                    } else {
                        format!("：{details}")
                    }
                ));
            }
            let (repin_code, repin_output) = run_probe(
                &["--pin-tab", "--json", "get", "url"],
                "Session 标签页重新固定",
            )?;
            if repin_code != 0 {
                return Err(format!(
                    "agent-browser 已重新绑定标签页，但重新固定失败，退出码 {repin_code}{}",
                    if repin_output.is_empty() {
                        String::new()
                    } else {
                        format!("：{repin_output}")
                    }
                ));
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(config_path);
        result
    })
    .await
    .map_err(|error| format!("agent-browser 连接预热任务失败：{error}"))?;
    result?;
    if let Some(target_id) = bootstrap_target {
        close_replaced_bootstrap_target(cdp_port, &target_id).await?;
    }
    Ok(())
}

async fn close_agent_browser_session(mux_session_id: &str) {
    let Ok(binary) = resolve_agent_browser_binary() else {
        return;
    };
    let scope = agent_browser_scope(mux_session_id);
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            let mut command = Command::new(binary);
            if configure_agent_browser_command(&mut command).is_err() {
                return;
            }
            configure_agent_browser_session_env(&mut command, &scope);
            command
                .arg("close")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = crate::agent_command::run_bounded_bytes(command, Duration::from_secs(4));
        }),
    )
    .await;
}

/// Luna Mux data directory, as seen from any process that writes an
/// agent-browser configuration.  The app hands Agents the absolute registry
/// path via `LUNA_MUX_BROWSER_REGISTRY_PATH`, whose parent is this directory;
/// the fallback matches Tauri's `app_data_dir()` for the `com.luna.mux`
/// identifier so the app process resolves the same directory without extra
/// plumbing.  This is the single derivation, so the app, the MCP shim, and the
/// remote bridge always agree.
fn browser_data_root() -> PathBuf {
    if let Some(path) = std::env::var_os("LUNA_MUX_BROWSER_REGISTRY_PATH")
        && let Some(root) = data_root_from_registry_path(Path::new(&path))
    {
        return root;
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("com.luna.mux")
}

/// Parent directory of the browser registry file.  A bare filename has an empty
/// parent, which would resolve the data directory to the process working
/// directory; treat that as unresolvable and fall back instead.
fn data_root_from_registry_path(registry_path: &Path) -> Option<PathBuf> {
    registry_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn browser_registry_path() -> PathBuf {
    if let Some(path) = std::env::var_os("LUNA_MUX_BROWSER_REGISTRY_PATH") {
        return PathBuf::from(path);
    }
    browser_data_root().join("browser-runtimes.json")
}

fn agent_browser_tools_arg(profiles: &[String]) -> String {
    if profiles.is_empty() {
        return default_agent_browser_tool_profiles().join(",");
    }
    crate::models::normalize_agent_browser_tool_profiles(profiles.iter().cloned())
        .unwrap_or_else(|_| default_agent_browser_tool_profiles())
        .join(",")
}

fn agent_browser_tools_for_runtime(mux_session_id: &str, cdp_port: u16) -> String {
    let profiles = std::fs::read_to_string(browser_registry_path())
        .ok()
        .and_then(|contents| {
            serde_json::from_str::<Vec<BrowserRuntimeRegistryEntry>>(&contents).ok()
        })
        .and_then(|entries| {
            entries
                .into_iter()
                .find(|entry| entry.mux_session_id == mux_session_id && entry.cdp_port == cdp_port)
                .map(|entry| entry.tool_profiles)
        })
        .unwrap_or_else(default_agent_browser_tool_profiles);
    agent_browser_tools_arg(&profiles)
}

/// Downloads initiated by a page land here rather than in the user's default
/// Downloads folder.  `scope` is already the stable, filesystem-safe per-Session
/// token used for the agent-browser session and config file, so it is reused
/// here instead of deriving a second identifier.  The directory is created when
/// the Browser Runtime starts; this only computes the path.
fn browser_download_dir_under(data_root: &Path, scope: &str) -> PathBuf {
    data_root.join("browser-downloads").join(scope)
}

/// Download directory for a caller that has no manager and can only resolve the
/// data directory from the environment: the MCP shim process and the remote
/// bridge.  The app process derives the same directory from the manager's
/// registry path (see `BrowserRuntimeManager::download_dir`) so that the path
/// written into the agent-browser configuration matches the one the app
/// creates.
fn agent_browser_download_dir(scope: &str) -> PathBuf {
    browser_download_dir_under(&browser_data_root(), scope)
}

fn is_redirected_directory(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Remove `target`, but only when it is a strict descendant of `root`.
///
/// The paths handed here are built from Session and resource identifiers, and
/// `validate_id` only bounds their length, so a value like `../..` survives
/// validation.  Deletion is irreversible, so containment is enforced at the
/// point of deletion instead of being assumed from the caller.
fn remove_dir_within(root: &Path, target: &Path) -> Result<(), String> {
    if target == root || !target.starts_with(root) || has_unresolved_component(target) {
        return Err(format!(
            "拒绝删除浏览器数据目录之外的路径：{}",
            target.display()
        ));
    }
    match std::fs::symlink_metadata(root) {
        Ok(metadata) if is_redirected_directory(&metadata) => {
            return Err(format!(
                "拒绝删除重定向的浏览器数据根目录：{}",
                root.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    }
    let canonical_root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let mut current = root.to_path_buf();
    for component in target
        .strip_prefix(root)
        .map_err(|error| error.to_string())?
        .components()
    {
        current.push(component);
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.to_string()),
        };
        let redirected = is_redirected_directory(&metadata);
        let resolved = current.canonicalize().map_err(|error| error.to_string())?;
        if redirected || resolved == canonical_root || !resolved.starts_with(&canonical_root) {
            return Err(format!(
                "拒绝删除重定向的浏览器数据路径：{}",
                current.display()
            ));
        }
    }
    match std::fs::remove_dir_all(target) {
        Ok(()) => Ok(()),
        // A Session that never started a browser has nothing to remove, and a
        // sweep has nothing to do on a clean install; treating that as success
        // keeps the operation idempotent.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "无法删除浏览器数据目录 {}: {error}",
            target.display()
        )),
    }
}

/// Whether a path holds a component that only resolves once the OS reads it.
///
/// `Path::starts_with` compares components lexically and `Path::join` does not
/// normalize, so `<root>/sessions/../..` passes a containment check that is
/// written in terms of them — while `remove_dir_all` hands the same string to
/// the kernel, which resolves `..` for real and deletes `<root>`'s parent.  A
/// component that would move the target after the check has been trusted is
/// refused rather than resolved.
fn has_unresolved_component(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    })
}

/// Deletes a profile directory unless the Runtime that owns it takes it over.
///
/// `create` has several steps that can fail after the directory exists:
/// writing Chrome's preferences,
/// preparing the download directory, reserving the session's CDP port, spawning
/// the process. Each failure must remove the abandoned directory.
/// A guard makes deletion the default, so a step added later cannot forget it.
struct ProfileCleanupGuard {
    path: Option<PathBuf>,
}

impl ProfileCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Hand the directory to the Runtime that will own and delete it.
    fn keep(mut self) -> PathBuf {
        self.path
            .take()
            .expect("a profile guard is only ever released once")
    }
}

impl Drop for ProfileCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn validate_selector(selector: &str) -> Result<&str, String> {
    let selector = selector.trim();
    if selector.is_empty() || selector.len() > 4096 {
        Err("浏览器 selector 无效".into())
    } else {
        Ok(selector)
    }
}

fn parse_shortcut(shortcut: &str) -> Result<(String, String, String, i64, u32), String> {
    let parts = shortcut
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let Some(key_part) = parts.last().copied() else {
        return Err("浏览器按键不能为空".into());
    };
    let mut modifiers = 0_i64;
    for modifier in &parts[..parts.len().saturating_sub(1)] {
        match modifier.to_ascii_lowercase().as_str() {
            "alt" | "option" => modifiers |= 1,
            "control" | "ctrl" => modifiers |= 2,
            "meta" | "command" | "cmd" => modifiers |= 4,
            "shift" => modifiers |= 8,
            _ => return Err(format!("不支持的浏览器修饰键: {modifier}")),
        }
    }
    let (key, code, text, virtual_key_code) = match key_part.to_ascii_lowercase().as_str() {
        "enter" | "return" => ("Enter".into(), "Enter".into(), "\r".into(), 13),
        "tab" => ("Tab".into(), "Tab".into(), "".into(), 9),
        "escape" | "esc" => ("Escape".into(), "Escape".into(), "".into(), 27),
        "backspace" => ("Backspace".into(), "Backspace".into(), "".into(), 8),
        "delete" => ("Delete".into(), "Delete".into(), "".into(), 46),
        "arrowleft" | "left" => ("ArrowLeft".into(), "ArrowLeft".into(), "".into(), 37),
        "arrowup" | "up" => ("ArrowUp".into(), "ArrowUp".into(), "".into(), 38),
        "arrowright" | "right" => ("ArrowRight".into(), "ArrowRight".into(), "".into(), 39),
        "arrowdown" | "down" => ("ArrowDown".into(), "ArrowDown".into(), "".into(), 40),
        "home" => ("Home".into(), "Home".into(), "".into(), 36),
        "end" => ("End".into(), "End".into(), "".into(), 35),
        "pageup" => ("PageUp".into(), "PageUp".into(), "".into(), 33),
        "pagedown" => ("PageDown".into(), "PageDown".into(), "".into(), 34),
        "space" => (" ".into(), "Space".into(), " ".into(), 32),
        _ if key_part.chars().count() == 1 => {
            let character = key_part.chars().next().expect("single key");
            let upper = character.to_ascii_uppercase();
            let code = if character.is_ascii_alphabetic() {
                format!("Key{upper}")
            } else if character.is_ascii_digit() {
                format!("Digit{character}")
            } else {
                String::new()
            };
            (
                character.to_string(),
                code,
                if modifiers & (2 | 4) == 0 {
                    character.to_string()
                } else {
                    String::new()
                },
                upper as u32,
            )
        }
        _ => return Err(format!("不支持的浏览器按键: {key_part}")),
    };
    Ok((key, code, text, modifiers, virtual_key_code))
}

async fn close_managed_runtime(mut runtime: ManagedBrowserRuntime) {
    let _ = runtime.cdp_tx.send(CdpCommand {
        payload: json!({"id": next_command_id(), "method": "Browser.close"}),
        response: None,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let exited_cleanly = loop {
        match runtime.child.try_wait() {
            Ok(Some(_)) => break true,
            Ok(None) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            _ => break false,
        }
    };
    if !exited_cleanly {
        close_process_tree(&mut runtime.child);
        let _ = runtime.child.kill();
    }
    let _ = tokio::task::spawn_blocking(move || {
        let profile_path = PathBuf::from(&runtime.summary.profile_path);
        let _ = runtime.child.wait();
        if runtime.retain_profile {
            let _ = mark_chrome_profile_clean(&profile_path);
        } else {
            let _ = std::fs::remove_dir_all(&profile_path);
        }
    })
    .await;
}

fn cleanup_stale_runtime_profile(profile_path: &Path, retain_profile: bool) {
    // Retained Preferences may belong to an unassociated Chrome. The create
    // path checks ownership before preparing them; stale-record cleanup must
    // not write them first. Disposable profiles are unique to the old Runtime.
    if !retain_profile {
        let _ = std::fs::remove_dir_all(profile_path);
    }
}

/// Kill a Chrome that never became a Runtime.
///
/// A disposable profile is removed by the caller's `ProfileCleanupGuard`.
/// A retained profile survives a failed launch so earlier browser data is not
/// destroyed by a transient Chrome or CDP error.
fn cleanup_failed_browser_start(child: &mut Child) {
    close_process_tree(child);
    let _ = child.kill();
    let _ = child.wait();
}

fn mark_chrome_profile_clean(profile_path: &Path) -> Result<(), String> {
    let default_profile = profile_path.join("Default");
    std::fs::create_dir_all(&default_profile).map_err(|error| {
        format!(
            "无法准备 Chrome 默认配置目录 {}: {error}",
            default_profile.display()
        )
    })?;
    let preferences_path = default_profile.join("Preferences");
    let mut preferences = if preferences_path.is_file() {
        let contents = std::fs::read_to_string(&preferences_path).map_err(|error| {
            format!(
                "无法读取 Chrome 配置 {}: {error}",
                preferences_path.display()
            )
        })?;
        serde_json::from_str::<Value>(&contents).map_err(|error| {
            format!(
                "无法解析 Chrome 配置 {}: {error}",
                preferences_path.display()
            )
        })?
    } else {
        json!({})
    };
    let root = preferences
        .as_object_mut()
        .ok_or_else(|| format!("Chrome 配置 {} 不是 JSON 对象", preferences_path.display()))?;
    let profile = root.entry("profile").or_insert_with(|| json!({}));
    if !profile.is_object() {
        *profile = json!({});
    }
    let profile = profile
        .as_object_mut()
        .ok_or_else(|| "无法更新 Chrome 退出状态".to_string())?;
    profile.insert("exit_type".into(), Value::String("Normal".into()));
    profile.insert("exited_cleanly".into(), Value::Bool(true));
    let serialized = serde_json::to_vec(&preferences)
        .map_err(|error| format!("无法序列化 Chrome 配置: {error}"))?;
    std::fs::write(&preferences_path, serialized).map_err(|error| {
        format!(
            "无法更新 Chrome 配置 {}: {error}",
            preferences_path.display()
        )
    })
}

#[cfg(unix)]
fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(not(unix))]
fn configure_process_group(_command: &mut Command) {}

/// Delete disposable profile directories a previous run left behind.
///
/// A Runtime deletes its own profile when it closes, which covers every ordinary
/// exit.  It does not cover a crash, a force quit, or a kill — and a leftover
/// disposable profile holds a copy of the user's site cookies. This restores
/// the non-retention guarantee at the one moment it can be known that nothing is using them:
/// startup, before any Runtime exists, once the Chrome processes the last run
/// left running have been terminated.
///
/// Only the two callers that can prove nothing is live may use this: startup,
/// before any Runtime exists, and exit once the runtime map has drained.
/// Killing processes is not a substitute for that proof.
fn sweep_stale_browser_profiles(profiles_root: &Path) {
    let _ = remove_dir_within(profiles_root, &profiles_root.join("temporary"));
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn cleanup_stale_managed_chrome(profiles_root: &Path) {
    #[cfg(target_os = "macos")]
    let Ok(output) = Command::new("ps").args(["-axo", "pid=,command="]).output() else {
        return;
    };
    #[cfg(target_os = "macos")]
    let process_ids =
        managed_chrome_process_ids(&String::from_utf8_lossy(&output.stdout), profiles_root);
    #[cfg(target_os = "windows")]
    let process_ids = windows_runtime_process_ids(profiles_root);
    // Terminating first is what makes the sweep below safe: a profile may only
    // be deleted once the Chrome process that would still be using it is gone.
    if !process_ids.is_empty() {
        for process_id in &process_ids {
            terminate_managed_chrome_process(*process_id);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && process_ids.iter().any(|pid| process_exists(*pid)) {
            std::thread::sleep(Duration::from_millis(40));
        }
        for process_id in process_ids {
            if process_exists(process_id) {
                terminate_managed_chrome_process(process_id);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn managed_chrome_process_ids(process_list: &str, profiles_root: &Path) -> Vec<u32> {
    let profile_prefix = format!("--user-data-dir={}/", profiles_root.to_string_lossy());
    process_list
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let separator = line.find(char::is_whitespace)?;
            let process_id = line[..separator].parse::<u32>().ok()?;
            let command = line[separator..].trim_start();
            (command.contains("/Google Chrome.app/Contents/MacOS/Google Chrome ")
                && command.contains(&profile_prefix))
            .then_some(process_id)
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn terminate_managed_chrome_process(process_id: u32) {
    let Ok(process_id) = i32::try_from(process_id) else {
        return;
    };
    unsafe {
        if libc::killpg(process_id, libc::SIGKILL) == -1 {
            let _ = libc::kill(process_id, libc::SIGKILL);
        }
    }
}

#[cfg(target_os = "macos")]
fn process_exists(process_id: u32) -> bool {
    let Ok(process_id) = i32::try_from(process_id) else {
        return false;
    };
    unsafe {
        libc::kill(process_id, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(target_os = "windows")]
fn terminate_managed_chrome_process(process_id: u32) {
    let _ = crate::local_pty_backend::windows_no_window_command("taskkill")
        .args(["/PID", &process_id.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn process_exists(process_id: u32) -> bool {
    matches!(
        crate::runtime_env::process_liveness(process_id),
        crate::runtime_env::ProcessLiveness::Alive
    )
}

#[cfg(target_os = "windows")]
fn windows_runtime_process_ids(profiles_root: &Path) -> Vec<u32> {
    let normalized_root = normalize_chrome_profile_path(profiles_root);
    let root_prefix = format!("{normalized_root}/");
    chrome_process_profiles()
        .into_iter()
        .filter_map(|(pid, profile)| {
            let normalized = normalize_chrome_profile_path(&profile);
            (normalized == normalized_root || normalized.starts_with(&root_prefix)).then_some(pid)
        })
        .collect()
}

#[cfg(target_os = "windows")]
fn close_process_tree(child: &mut Child) {
    let _ = crate::local_pty_backend::windows_no_window_command("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn focus_chrome_window(process_id: u32) -> Result<(), String> {
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM},
            UI::WindowsAndMessaging::{
                EnumWindows, GetWindowThreadProcessId, IsWindowVisible, SW_RESTORE,
                SetForegroundWindow, ShowWindow,
            },
        },
        core::BOOL,
    };

    struct Search {
        process_id: u32,
        window: Option<HWND>,
    }
    unsafe extern "system" fn visit(window: HWND, state: LPARAM) -> BOOL {
        let search = unsafe { &mut *(state.0 as *mut Search) };
        let mut owner = 0_u32;
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        if owner == search.process_id && unsafe { IsWindowVisible(window) }.as_bool() {
            search.window = Some(window);
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut search = Search {
        process_id,
        window: None,
    };
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize)) };
    let window = search
        .window
        .ok_or_else(|| "未找到该 Browser Runtime 的 Chrome 窗口".to_string())?;
    let _ = unsafe { ShowWindow(window, SW_RESTORE) };
    let _ = unsafe { SetForegroundWindow(window) };
    Ok(())
}

#[cfg(target_os = "macos")]
fn focus_chrome_window(process_id: u32) -> Result<(), String> {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};

    let process_id = i32::try_from(process_id).map_err(|_| "Chrome 进程 ID 无效".to_string())?;
    let application = NSRunningApplication::runningApplicationWithProcessIdentifier(process_id)
        .ok_or_else(|| "未找到该 Browser Runtime 的 Chrome 应用实例".to_string())?;
    if application.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows) {
        Ok(())
    } else {
        Err("无法激活该 Browser Runtime 的 Chrome 窗口".into())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn focus_chrome_window(_process_id: u32) -> Result<(), String> {
    Err("当前平台不支持激活 Chrome 窗口".into())
}

#[cfg(unix)]
fn close_process_tree(child: &mut Child) {
    unsafe {
        libc::killpg(child.id() as i32, libc::SIGKILL);
    }
}

#[cfg(not(any(target_os = "windows", unix)))]
fn close_process_tree(_child: &mut Child) {}

fn next_command_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn validate_id(name: &str, value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(format!("{name} 无效"));
    }
    Ok(value.into())
}

fn chrome_profile_owner(profile: &Path) -> Option<u32> {
    chrome_process_profiles()
        .into_iter()
        .find_map(|(pid, actual)| chrome_profile_paths_equal(&actual, profile).then_some(pid))
}

/// Read native process metadata rather than invoking WMIC or a shell. No
/// browser is launched, adopted, or terminated by this probe.
fn chrome_process_profiles() -> Vec<(u32, PathBuf)> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    system
        .processes()
        .iter()
        .filter_map(|(pid, process)| {
            let profile = chrome_main_process_profile(process.name(), process.cmd())?;
            Some((pid.as_u32(), profile))
        })
        .collect()
}

fn chrome_main_process_profile(
    name: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
) -> Option<PathBuf> {
    let name = name.to_string_lossy();
    if !matches!(name.as_ref(), "chrome.exe" | "Google Chrome" | "chrome")
        || args
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with("--type="))
    {
        return None;
    }
    chrome_profile_from_args(args)
}

fn chrome_profile_from_args(args: &[std::ffi::OsString]) -> Option<PathBuf> {
    args.iter().find_map(|arg| {
        let arg = arg.to_str()?;
        let profile = arg.strip_prefix("--user-data-dir=")?;
        (!profile.is_empty()).then(|| PathBuf::from(profile))
    })
}

#[cfg(target_os = "windows")]
fn normalize_chrome_profile_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn chrome_profile_paths_equal(actual: &Path, expected: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        // Windows paths are insensitive to case and separator style. Compare
        // the whole path; prefix matching can capture another resource.
        normalize_chrome_profile_path(actual) == normalize_chrome_profile_path(expected)
    }
    #[cfg(not(target_os = "windows"))]
    {
        actual == expected
    }
}

fn normalize_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("about:blank") {
        return Ok("about:blank".into());
    }
    let with_scheme = if value.contains("://") {
        value.to_string()
    } else {
        format!("http://{value}")
    };
    let parsed =
        url::Url::parse(&with_scheme).map_err(|error| format!("浏览器 URL 无效: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("浏览器资源只允许 http、https 或 about:blank URL".into());
    }
    Ok(parsed.to_string())
}

#[cfg(test)]
fn reserve_loopback_port() -> Result<u16, String> {
    let listener = reserve_loopback_listener()?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| format!("无法读取 Chrome CDP 端口: {error}"))
}

fn reserve_loopback_listener() -> Result<TcpListener, String> {
    TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .map_err(|error| format!("无法分配 Chrome CDP 端口: {error}"))
}

#[cfg(test)]
async fn wait_for_cdp(port: u16, timeout: Duration) -> Result<(), String> {
    wait_for_chrome_cdp(port, timeout, None).await
}

fn local_cdp_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| "无法创建本地 CDP 客户端".into())
}

fn local_cdp_request_error(context: &str, error: reqwest::Error) -> String {
    // reqwest's Display includes the request URL (and therefore the private
    // CDP port). Return a category/status instead of the raw error or body.
    let reason = if error.is_timeout() {
        "请求超时".to_string()
    } else if let Some(status) = error.status() {
        format!("HTTP {}", status.as_u16())
    } else if error.is_connect() {
        "连接失败".to_string()
    } else if error.is_decode() {
        "响应格式无效".to_string()
    } else {
        "请求失败".to_string()
    };
    format!("{context}: {reason}")
}

async fn wait_for_chrome_cdp(
    port: u16,
    timeout: Duration,
    mut child: Option<&mut Child>,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let client = local_cdp_client(Duration::from_millis(500))?;
    let endpoint = format!("http://127.0.0.1:{port}/json/version");
    while Instant::now() < deadline {
        if let Some(child) = child.as_deref_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(format!(
                        "Chrome 在调试接口就绪前已退出（{status}）。可能已将启动请求转交给旧窗口，请关闭该会话的旧 Chrome 窗口后重试。"
                    ));
                }
                Ok(None) => {}
                Err(_) => return Err("无法检查 Chrome 启动状态，请重新启动浏览器".into()),
            }
        }
        if let Ok(response) = client.get(&endpoint).send().await
            && response.status().is_success()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    Err("Chrome 调试接口未在限定时间内就绪。请检查该会话是否有旧 Chrome 窗口未关闭，关闭后再启动浏览器。".into())
}

async fn page_websocket_url(port: u16, preferred_url: &str) -> Result<String, String> {
    preferred_page_target(port, preferred_url)
        .await
        .map(|target| target.websocket_url)
}

async fn cdp_targets(port: u16) -> Result<Vec<Value>, String> {
    let endpoint = format!("http://127.0.0.1:{port}/json/list");
    local_cdp_client(Duration::from_secs(2))?
        .get(endpoint)
        .send()
        .await
        .map_err(|error| local_cdp_request_error("无法读取 Chrome CDP 目标", error))?
        .error_for_status()
        .map_err(|error| local_cdp_request_error("Chrome CDP 目标请求失败", error))?
        .json::<Vec<Value>>()
        .await
        .map_err(|error| local_cdp_request_error("无法解析 Chrome CDP 目标", error))
}

async fn sole_blank_page_target(port: u16) -> Result<Option<String>, String> {
    let pages = cdp_targets(port)
        .await?
        .into_iter()
        .filter(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        .collect::<Vec<_>>();
    if pages.len() != 1 || pages[0].get("url").and_then(Value::as_str) != Some("about:blank") {
        return Ok(None);
    }
    Ok(pages[0]
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string))
}

async fn close_replaced_bootstrap_target(
    port: u16,
    bootstrap_target_id: &str,
) -> Result<(), String> {
    let pages = cdp_targets(port)
        .await?
        .into_iter()
        .filter(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        .collect::<Vec<_>>();
    let bootstrap_remains_blank = pages.iter().any(|target| {
        target.get("id").and_then(Value::as_str) == Some(bootstrap_target_id)
            && target.get("url").and_then(Value::as_str) == Some("about:blank")
    });
    let replacement_exists = pages.iter().any(|target| {
        target
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id != bootstrap_target_id)
    });
    if !bootstrap_remains_blank || !replacement_exists {
        return Ok(());
    }

    local_cdp_client(Duration::from_secs(2))?
        .get(format!(
            "http://127.0.0.1:{port}/json/close/{bootstrap_target_id}"
        ))
        .send()
        .await
        .map_err(|error| local_cdp_request_error("无法关闭 Chrome 启动标签页", error))?
        .error_for_status()
        .map_err(|error| local_cdp_request_error("关闭 Chrome 启动标签页失败", error))?;

    // /json/close acknowledges before Chrome has necessarily removed the
    // target. Waiting here prevents the caller (and the first MCP command)
    // from observing and selecting the soon-to-be-closed bootstrap page.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let target_still_exists = cdp_targets(port).await?.iter().any(|target| {
            target.get("type").and_then(Value::as_str) == Some("page")
                && target.get("id").and_then(Value::as_str) == Some(bootstrap_target_id)
        });
        if !target_still_exists {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    Err("Chrome 未能及时关闭启动标签页".into())
}

async fn preferred_page_target(port: u16, preferred_url: &str) -> Result<PageTarget, String> {
    let targets = cdp_targets(port).await?;
    let websocket_url = select_page_websocket_url(&targets, preferred_url)
        .ok_or_else(|| "Chrome 没有提供可控制的页面目标".to_string())?;
    Ok(PageTarget { websocket_url })
}

fn select_page_websocket_url(targets: &[Value], preferred_url: &str) -> Option<String> {
    targets
        .iter()
        .filter(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        .filter_map(|target| {
            let websocket = target.get("webSocketDebuggerUrl")?.as_str()?;
            let url = target
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let priority = if url == preferred_url {
                0
            } else if !url.is_empty()
                && url != "about:blank"
                && !url.starts_with("chrome://")
                && !url.starts_with("chrome-extension://")
                && !url.starts_with("devtools://")
            {
                1
            } else {
                2
            };
            Some((priority, websocket))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, websocket)| websocket.to_string())
}

fn color_scheme_command(scheme: &str) -> Value {
    json!({
        "id": next_command_id(),
        "method": "Emulation.setEmulatedMedia",
        "params": {"features": [{"name": "prefers-color-scheme", "value": scheme}]}
    })
}

fn start_cdp_runtime(
    manager: Weak<BrowserRuntimeManager>,
    event_sink: BrowserRuntimeEventSink,
    runtime: BrowserRuntime,
    initial_socket: CdpSocket,
    mut commands: mpsc::UnboundedReceiver<CdpCommand>,
) {
    tauri::async_runtime::spawn(async move {
        let mut socket = initial_socket;
        loop {
            // Emulation belongs to a page target. Reapply when a closed/replaced
            // tab causes the CDP socket to bind to another target.
            if let Some(manager) = manager.upgrade() {
                let payload = color_scheme_command((manager.color_scheme)());
                let _ = socket.send(Message::Text(payload.to_string().into())).await;
            }
            let connection_closed = drive_cdp_page(&mut commands, socket).await;
            if !connection_closed {
                return;
            }

            let runtime_is_registered = manager.upgrade().is_some_and(|manager| {
                manager
                    .runtimes
                    .lock()
                    .is_ok_and(|runtimes| runtimes.contains_key(&runtime.id))
            });
            if !runtime_is_registered {
                return;
            }

            // Closing or replacing a tab closes its page-level websocket but
            // does not mean the managed Chrome process has stopped. This is a
            // normal part of agent-browser pin recovery, so rebind Luna's CDP
            // controls to another page before declaring the Runtime stopped.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut replacement = None;
            while Instant::now() < deadline {
                if let Ok(target) = preferred_page_target(runtime.cdp_port, &runtime.url).await
                    && let Ok((candidate, _)) = connect_async(&target.websocket_url).await
                {
                    replacement = Some(candidate);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if let Some(candidate) = replacement {
                socket = candidate;
                continue;
            }

            event_sink(BrowserRuntimeEvent::Status {
                runtime_id: runtime.id.clone(),
                status: BrowserRuntimeStatus::Stopped,
                error: None,
            });
            drop(commands);
            if let Some(manager) = manager.upgrade() {
                let _ = manager.close(&runtime.id).await;
            }
            return;
        }
    });
}

/// Drives one page-level CDP connection. Returns `true` when the page socket
/// disappeared and the caller should try another target, or `false` when the
/// Runtime command channel was intentionally closed.
async fn drive_cdp_page(
    commands: &mut mpsc::UnboundedReceiver<CdpCommand>,
    socket: CdpSocket,
) -> bool {
    let (mut write, mut read) = socket.split();
    for command in [
        json!({"id": next_command_id(), "method": "Page.enable"}),
        json!({"id": next_command_id(), "method": "Runtime.enable"}),
    ] {
        if write
            .send(Message::Text(command.to_string().into()))
            .await
            .is_err()
        {
            return true;
        }
    }
    let mut pending = HashMap::<u64, oneshot::Sender<Result<Value, String>>>::new();
    let reconnect = loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break false };
                let id = command.payload.get("id").and_then(Value::as_u64);
                if write.send(Message::Text(command.payload.to_string().into())).await.is_err() {
                    if let Some(response) = command.response {
                        let _ = response.send(Err("Chrome CDP 页面连接已经关闭".into()));
                    }
                    break true;
                }
                pending.retain(|_, tx| !tx.is_closed());
                if let (Some(id), Some(response)) = (id, command.response) {
                    pending.insert(id, response);
                }
            }
            message = read.next() => {
                let Some(Ok(message)) = message else { break true };
                let Message::Text(text) = message else { continue };
                let Ok(payload) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = payload.get("id").and_then(Value::as_u64)
                    && let Some(response) = pending.remove(&id)
                {
                    let result = if let Some(error) = payload.get("error") {
                        Err(format!("Chrome CDP 操作失败: {error}"))
                    } else {
                        Ok(payload.get("result").cloned().unwrap_or(Value::Null))
                    };
                    let _ = response.send(result);
                }
            }
        }
    };
    for (_, response) in pending {
        let _ = response.send(Err("Chrome CDP 页面连接已经关闭".into()));
    }
    reconnect
}

#[cfg(target_os = "windows")]
fn discover_chrome() -> Option<ChromeInstallation> {
    let mut candidates = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local_app_data).join("Google/Chrome/Application/chrome.exe"));
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(program_files).join("Google/Chrome/Application/chrome.exe"));
    }
    if let Some(program_files_x86) = std::env::var_os("ProgramFiles(x86)") {
        candidates
            .push(PathBuf::from(program_files_x86).join("Google/Chrome/Application/chrome.exe"));
    }
    installation_from_candidates(candidates)
}

#[cfg(target_os = "macos")]
fn discover_chrome() -> Option<ChromeInstallation> {
    let mut candidates = vec![PathBuf::from(
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    )];
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
    }
    installation_from_candidates(candidates)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn discover_chrome() -> Option<ChromeInstallation> {
    installation_from_candidates([
        PathBuf::from("/usr/bin/google-chrome"),
        PathBuf::from("/usr/bin/google-chrome-stable"),
    ])
}

fn installation_from_candidates(
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Option<ChromeInstallation> {
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .map(|path| {
            let version = chrome_version(&path);
            ChromeInstallation {
                executable_path: path.to_string_lossy().into_owned(),
                version,
            }
        })
}

#[cfg(target_os = "windows")]
fn chrome_version(path: &Path) -> String {
    path.parent()
        .and_then(|directory| std::fs::read_dir(directory).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let value = entry.file_name().to_string_lossy().into_owned();
            parse_version_parts(&value).map(|parts| (parts, value))
        })
        .max_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, value)| value)
        .unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn parse_version_parts(value: &str) -> Option<Vec<u64>> {
    let parts = value
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (parts.len() >= 4).then_some(parts)
}

#[cfg(not(target_os = "windows"))]
fn chrome_version(path: &Path) -> String {
    Command::new(path)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|output| output.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::process::Command;
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
        sync::mpsc as std_mpsc,
        time::Duration,
    };

    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    use uuid::Uuid;

    use super::{
        BrowserRuntimeCreateRequest, BrowserRuntimeManager, BrowserRuntimeStatus,
        BrowserWarmupGate, cleanup_agent_browser_config_dir_at, close_agent_browser_session,
        close_process_tree, configure_process_group, create_agent_browser_mcp_config,
        discover_chrome, ensure_agent_browser_mcp_config, mark_chrome_profile_clean, normalize_url,
        page_websocket_url, parse_shortcut, reserve_loopback_port, resolve_agent_browser_binary,
        select_page_websocket_url, wait_for_cdp, warm_agent_browser_session,
    };

    #[test]
    fn stale_runtime_cleanup_preserves_retained_preferences_before_owner_check() {
        let root = std::env::temp_dir().join(format!("luna-stale-profile-{}", Uuid::new_v4()));
        let profile = root.join("retained");
        let preferences = profile.join("Default").join("Preferences");
        std::fs::create_dir_all(preferences.parent().unwrap()).unwrap();
        let contents =
            br#"{"profile":{"exit_type":"Crashed","exited_cleanly":false},"custom":"keep"}"#;
        std::fs::write(&preferences, contents).unwrap();
        super::cleanup_stale_runtime_profile(&profile, true);
        assert_eq!(std::fs::read(&preferences).unwrap(), contents);
        let absent = root.join("absent-retained");
        super::cleanup_stale_runtime_profile(&absent, true);
        assert!(
            !absent.exists(),
            "stale retained cleanup must not create Preferences"
        );
        let disposable = root.join("disposable");
        std::fs::create_dir_all(&disposable).unwrap();
        std::fs::write(disposable.join("cookie-data"), "temporary").unwrap();
        super::cleanup_stale_runtime_profile(&disposable, false);
        assert!(!disposable.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_cdp_initialization_ignores_inherited_proxy() {
        const CHILD: &str = "LUNA_MUX_CDP_PROXY_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let server = tokio::spawn(async move {
                    for (index, expected_path) in ["/json/version", "/json/list", "/json/list", "/json/close/blank", "/json/list"].into_iter().enumerate() {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let mut request = [0; 2048];
                        let length = socket.read(&mut request).await.unwrap();
                        assert!(String::from_utf8_lossy(&request[..length]).starts_with(&format!("GET {expected_path} ")));
                        let body = if expected_path == "/json/version" || expected_path == "/json/close/blank" {
                            "{}".to_string()
                        } else if expected_path == "/json/list" {
                            // The close call observes two targets, then just the replacement.
                            let mut targets = vec![
                                json!({"id":"blank", "type":"page", "url":"about:blank", "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/blank")}),
                                json!({"id":"replacement", "type":"page", "url":"https://example.com", "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/replacement")}),
                            ];
                            if index == 4 { targets.remove(0); }
                            serde_json::to_string(&targets).unwrap()
                        } else { unreachable!() };
                        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        socket.write_all(response.as_bytes()).await.unwrap();
                    }
                });
                wait_for_cdp(port, Duration::from_secs(2)).await.unwrap();
                let websocket = page_websocket_url(port, "https://example.com").await.unwrap();
                assert!(websocket.ends_with("/replacement"));
                // The final response must no longer contain the bootstrap target.
                let result = super::close_replaced_bootstrap_target(port, "blank").await;
                assert!(result.is_ok(), "bootstrap cleanup must use the direct CDP client");
                server.await.unwrap();
            });
            return;
        }
        // Set proxy variables only in a child test process; never mutate the
        // environment of parallel tests. The dummy proxy deliberately stalls.
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!(
            "http://127.0.0.1:{}",
            proxy_listener.local_addr().unwrap().port()
        );
        let log_path =
            std::env::temp_dir().join(format!("luna-cdp-proxy-test-{}.log", Uuid::new_v4()));
        let log = std::fs::File::create(&log_path).unwrap();
        #[cfg(windows)]
        let mut command =
            crate::local_pty_backend::windows_no_window_command(std::env::current_exe().unwrap());
        #[cfg(not(windows))]
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "browser_runtime::tests::local_cdp_initialization_ignores_inherited_proxy",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env(name, &proxy);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let success = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.success();
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                break false;
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        let output = std::fs::read_to_string(&log_path).unwrap();
        std::fs::remove_file(log_path).unwrap();
        assert!(success, "CDP proxy subprocess failed: {output}");
    }

    #[tokio::test]
    async fn local_cdp_target_errors_hide_endpoint_and_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for response_kind in ["status", "decode", "disconnect"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                socket.read(&mut request).await.unwrap();
                if response_kind == "disconnect" {
                    return;
                }
                let body = format!("private-body http://127.0.0.1:{port}/json/list");
                let status = if response_kind == "status" {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let error = super::cdp_targets(port).await.unwrap_err();
            assert!(!error.contains(&port.to_string()));
            assert!(!error.contains("127.0.0.1"));
            assert!(!error.contains("private-body"));
            if response_kind == "status" {
                assert!(error.contains("HTTP 503"));
            }
            if response_kind == "decode" {
                assert!(error.contains("响应格式无效"));
            }
            server.await.unwrap();
        }
        // A refused connection also must not disclose the request URL.
        let port = reserve_loopback_port().unwrap();
        let error = super::cdp_targets(port).await.unwrap_err();
        assert!(!error.contains(&port.to_string()));
        assert!(!error.contains("127.0.0.1"));
    }

    #[tokio::test]
    async fn local_cdp_target_request_has_a_bounded_timeout() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            socket.read(&mut request).await.unwrap();
            std::future::pending::<()>().await;
        });
        let started = std::time::Instant::now();
        let error = super::cdp_targets(port).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(error.contains("请求超时"));
        assert!(!error.contains(&port.to_string()));
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn chrome_profile_probe_matches_only_main_processes_and_exact_profiles() {
        use std::ffi::{OsStr, OsString};
        use std::path::Path;
        let profile = Path::new("C:/Users/Test User/browser-profiles/sessions/fc/resource");
        let args = vec![
            OsString::from("chrome.exe"),
            OsString::from(format!("--user-data-dir={}", profile.display())),
            OsString::from("--new-window"),
        ];
        for name in ["chrome.exe", "Google Chrome", "chrome"] {
            assert_eq!(
                super::chrome_main_process_profile(OsStr::new(name), &args),
                Some(profile.into())
            );
        }
        assert!(super::chrome_main_process_profile(OsStr::new("other.exe"), &args).is_none());
        let mut helper_args = args.clone();
        helper_args.push(OsString::from("--type=renderer"));
        assert!(
            super::chrome_main_process_profile(OsStr::new("chrome.exe"), &helper_args).is_none()
        );
        assert!(super::chrome_main_process_profile(OsStr::new("chrome.exe"), &[]).is_none());
        assert!(super::chrome_profile_paths_equal(profile, profile));
        for other in [
            "C:/Users/Test User/browser-profiles/sessions/fc/resource-other",
            "C:/Users/Test User/browser-profiles/sessions/fc/resource/child",
            "C:/Users/Test User/browser-profiles/sessions/other/resource",
        ] {
            assert!(!super::chrome_profile_paths_equal(
                Path::new(other),
                profile
            ));
        }
        #[cfg(windows)]
        assert!(super::chrome_profile_paths_equal(
            Path::new(r"c:\users\test user\browser-profiles\sessions\FC\resource\"),
            profile,
        ));
    }

    #[test]
    #[ignore = "requires an already running Chrome; never launches a browser"]
    fn chrome_profile_probe_reads_existing_native_process_metadata() {
        let profiles = super::chrome_process_profiles();
        assert!(
            !profiles.is_empty(),
            "open the Session browser before running this test"
        );
        for (_, profile) in profiles {
            assert!(super::chrome_profile_owner(&profile).is_some());
        }
    }

    #[tokio::test]
    async fn chrome_cdp_wait_reports_early_exit_without_waiting_for_timeout() {
        #[cfg(windows)]
        let mut command = crate::local_pty_backend::windows_no_window_command("cmd.exe");
        #[cfg(windows)]
        command.args(["/C", "exit 17"]);
        #[cfg(not(windows))]
        let mut command = std::process::Command::new("sh");
        #[cfg(not(windows))]
        command.args(["-c", "exit 17"]);
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let port = reserve_loopback_port().unwrap();
        let started = std::time::Instant::now();
        let error = super::wait_for_chrome_cdp(port, Duration::from_secs(8), Some(&mut child))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(error.contains("已退出"));
        assert!(error.contains("旧窗口"));
        assert!(!error.contains(&port.to_string()));
    }

    #[tokio::test]
    async fn chrome_cdp_wait_timeout_explains_recovery_without_exposing_endpoint() {
        let port = reserve_loopback_port().unwrap();
        let error = wait_for_cdp(port, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(error.contains("未在限定时间内就绪"));
        assert!(error.contains("旧 Chrome 窗口"));
        assert!(!error.contains(&port.to_string()));
    }

    #[tokio::test]
    async fn chrome_cdp_wait_accepts_ready_loopback_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            socket.read(&mut request).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
        });
        wait_for_cdp(port, Duration::from_secs(2)).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn browser_warmup_gate_runs_once_per_runtime_and_retries_failures() {
        let gate = BrowserWarmupGate::default();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let first_attempts = attempts.clone();
        gate.warm_once("session-1", "runtime-1", || {
            let attempts = first_attempts.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();
        gate.warm_once("session-1", "runtime-1", || async {
            panic!("the same runtime must not be warmed twice")
        })
        .await
        .unwrap();

        let restarted_attempts = attempts.clone();
        gate.warm_once("session-1", "runtime-2", || {
            let attempts = restarted_attempts.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        let transient_attempts = attempts.clone();
        let transient_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transient_count_for_probe = transient_count.clone();
        gate.warm_once("session-2", "runtime-3", || {
            let attempts = transient_attempts.clone();
            let transient_count = transient_count_for_probe.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if transient_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Err("probe not ready".into())
                } else {
                    Ok(())
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(transient_count.load(std::sync::atomic::Ordering::SeqCst), 2);

        let failed_attempts = attempts.clone();
        assert!(
            gate.warm_once("session-3", "runtime-4", || {
                let attempts = failed_attempts.clone();
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err("probe failed".into())
                }
            })
            .await
            .is_err()
        );
        let retry_attempts = attempts.clone();
        gate.warm_once("session-3", "runtime-4", || {
            let attempts = retry_attempts.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 7);
    }

    #[cfg(windows)]
    use super::{configure_agent_browser_command, parse_version_parts};

    #[cfg(windows)]
    #[test]
    fn agent_browser_commands_preserve_piped_output_without_a_console_window() {
        let mut command = Command::new("cmd.exe");
        configure_agent_browser_command(&mut command).unwrap();
        let output = command
            .args(["/d", "/s", "/c", "echo luna-mux"])
            .output()
            .expect("run a hidden console command");

        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "luna-mux");
    }

    #[test]
    fn agent_browser_commands_point_skills_at_the_product_directory() {
        // The skills tools are only as good as this variable: without it
        // agent-browser looks next to a binary that never shipped a skills
        // directory and answers every call with install advice a packaged app
        // cannot follow.
        let mut command = std::process::Command::new("agent-browser");
        super::configure_agent_browser_command(&mut command).unwrap();
        let skills = command
            .get_envs()
            .find(|(name, _)| *name == "AGENT_BROWSER_SKILLS_DIR")
            .and_then(|(_, value)| value)
            .map(std::path::PathBuf::from)
            .expect("agent-browser is told where its skills live");

        assert_eq!(skills, super::agent_browser_skills_root());
        assert_eq!(skills.file_name().unwrap(), "agent-browser-skills");
        assert!(skills.is_absolute());
    }

    #[test]
    fn normalizes_local_development_urls() {
        assert_eq!(
            normalize_url("localhost:3000").unwrap(),
            "http://localhost:3000/"
        );
        assert_eq!(normalize_url("").unwrap(), "about:blank");
        assert!(normalize_url("file:///tmp/private").is_err());
    }

    #[test]
    fn marks_managed_chrome_profile_clean_without_discarding_preferences() {
        let root = std::env::temp_dir().join(format!(
            "luna-mux-browser-preferences-{}",
            uuid::Uuid::new_v4()
        ));
        let default_profile = root.join("Default");
        std::fs::create_dir_all(&default_profile).unwrap();
        std::fs::write(
            default_profile.join("Preferences"),
            r#"{"bookmark_bar":{"show_on_all_tabs":true},"profile":{"exit_type":"Crashed","exited_cleanly":false}}"#,
        )
        .unwrap();

        mark_chrome_profile_clean(&root).unwrap();

        let preferences: Value = serde_json::from_str(
            &std::fs::read_to_string(default_profile.join("Preferences")).unwrap(),
        )
        .unwrap();
        assert_eq!(preferences["profile"]["exit_type"], "Normal");
        assert_eq!(preferences["profile"]["exited_cleanly"], true);
        assert_eq!(preferences["bookmark_bar"]["show_on_all_tabs"], true);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn parses_numeric_chrome_installation_directories() {
        assert_eq!(
            parse_version_parts("151.0.7922.77"),
            Some(vec![151, 0, 7922, 77])
        );
        assert_eq!(parse_version_parts("150.0.1"), None);
        assert_eq!(parse_version_parts("User Data"), None);
    }

    #[test]
    fn parses_browser_shortcuts_without_platform_specific_key_codes() {
        assert_eq!(
            parse_shortcut("Ctrl+Shift+A").unwrap(),
            ("A".into(), "KeyA".into(), String::new(), 10, 65)
        );
        assert_eq!(
            parse_shortcut("Meta+Enter").unwrap(),
            ("Enter".into(), "Enter".into(), "\r".into(), 4, 13)
        );
        assert!(parse_shortcut("Hyper+K").is_err());
        assert!(parse_shortcut("").is_err());
    }

    #[test]
    fn cdp_endpoint_is_stable_per_session_and_isolated_across_sessions() {
        let root = std::env::temp_dir().join(format!(
            "luna-mux-browser-endpoint-{}",
            uuid::Uuid::new_v4()
        ));
        let manager = BrowserRuntimeManager::new_for_test(&root);
        let first = manager.session_cdp_port("session-1").unwrap();
        let second = manager.session_cdp_port("session-1").unwrap();
        let other_session = manager.session_cdp_port("session-2").unwrap();
        assert_eq!(first, second);
        assert_ne!(first, other_session);
        assert!(std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, first)).is_ok());
        assert!(
            std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, other_session)).is_ok()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn disposable_profiles_are_swept_without_touching_retained_profiles() {
        let root =
            std::env::temp_dir().join(format!("luna-mux-browser-profile-{}", uuid::Uuid::new_v4()));
        let manager = BrowserRuntimeManager::new_for_test(&root);
        let first = manager.disposable_profile_path("runtime-1");
        let second = manager.disposable_profile_path("runtime-2");
        let retained_first = manager.profile_path("session-1", "resource-1", "runtime-1", true);
        let retained_second = manager.profile_path("session-1", "resource-1", "runtime-2", true);
        assert_eq!(
            first,
            root.join("browser-profiles")
                .join("temporary")
                .join("runtime-1")
        );
        assert_ne!(
            first, second,
            "two runtimes must never share a profile directory"
        );
        assert_eq!(retained_first, retained_second);
        assert_eq!(
            retained_first,
            root.join("browser-profiles")
                .join("sessions")
                .join("session-1")
                .join("resource-1")
        );
        assert_ne!(
            manager.profile_path("session-1", "resource-1", "runtime-1", false),
            manager.profile_path("session-1", "resource-1", "runtime-2", false)
        );

        // A disposable profile left by a crash must go. A Resource profile is
        // user-selected persistent state and must survive the same sweep.
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join("Cookies"), b"cookie-state").unwrap();
        let retained = manager.retained_profile_path("session-1", "resource-1");
        std::fs::create_dir_all(&retained).unwrap();
        std::fs::write(retained.join("Cookies"), b"cookie-state").unwrap();

        super::sweep_stale_browser_profiles(&manager.profiles_root);

        assert!(!first.exists());
        assert!(retained.join("Cookies").is_file());
        assert!(
            !root.join("browser-profiles").join("temporary").exists(),
            "the whole disposable profile root is swept, not just its entries"
        );
        manager
            .remove_resource_data("session-1", "resource-1")
            .unwrap();
        assert!(!retained.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn agent_browser_mcp_config_forces_the_session_cdp_endpoint() {
        let path = create_agent_browser_mcp_config("luna-mux-session-1", 43_129).unwrap();
        let config: Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("valid config JSON");
        assert_eq!(config["cdp"], "43129");
        assert_eq!(config["contentBoundaries"], true);
        assert_eq!(config["maxOutput"], 50_000);
        assert_eq!(config["pinTab"], true);
        assert_eq!(config["annotate"], true);
        assert_eq!(config["useSystemCa"], true);
        assert!(config.get("ignoreHttpsErrors").is_none());
        assert!(
            config["downloadPath"]
                .as_str()
                .expect("downloadPath is a string")
                .ends_with("browser-downloads/luna-mux-session-1")
                || config["downloadPath"]
                    .as_str()
                    .expect("downloadPath is a string")
                    .ends_with("browser-downloads\\luna-mux-session-1"),
            "downloads must stay inside the product data directory: {config}"
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn browser_data_root_ignores_a_registry_path_without_a_directory() {
        assert_eq!(
            super::data_root_from_registry_path(std::path::Path::new(
                "/data/com.luna.mux/browser-runtimes.json"
            )),
            Some(std::path::PathBuf::from("/data/com.luna.mux"))
        );
        // A bare filename must not resolve the data directory to the current
        // working directory.
        assert_eq!(
            super::data_root_from_registry_path(std::path::Path::new("browser-runtimes.json")),
            None
        );
    }

    #[test]
    fn browser_downloads_are_scoped_under_the_given_data_root() {
        let root = std::path::Path::new("/data/com.luna.mux");
        assert_eq!(
            super::browser_download_dir_under(root, "lm-session-scope"),
            std::path::PathBuf::from("/data/com.luna.mux/browser-downloads/lm-session-scope")
        );
        // Deriving the path must not touch the filesystem; the directory is
        // created when the Browser Runtime starts.
        assert!(!super::browser_download_dir_under(root, "lm-session-scope").exists());
    }

    /// A test manager owns its own data directory, so downloads started by the
    /// browser it launches must land there rather than in the real product data
    /// directory of the user running the tests.
    #[test]
    fn manager_downloads_stay_inside_the_managers_own_data_root() {
        let root = std::env::temp_dir().join(format!("luna-mux-browser-test-{}", Uuid::new_v4()));
        let manager = BrowserRuntimeManager::new_for_test(&root);
        let download_dir = manager.download_dir("integration-session");
        assert_eq!(
            download_dir,
            root.join("browser-downloads")
                .join(super::agent_browser_scope("integration-session"))
        );
        assert!(
            download_dir.starts_with(&root),
            "downloads escaped the manager data root: {}",
            download_dir.display()
        );
    }

    #[test]
    fn retired_cookie_reuse_request_is_ignored() {
        let request: super::BrowserRuntimeCreateRequest = serde_json::from_value(json!({
            "muxSessionId": "session", "browserResourceId": "resource",
            "reuseLocalProfile": true, "temporaryProfile": false
        }))
        .unwrap();
        let serialized = serde_json::to_value(request).unwrap();
        assert!(serialized.get("reuseLocalProfile").is_none());
        assert_eq!(serialized["url"], "about:blank");
        assert_eq!(serialized["toolProfiles"], json!(["core", "tabs"]));
    }

    #[test]
    fn agent_browser_tool_profiles_are_ordered_and_keep_core() {
        assert_eq!(
            super::agent_browser_tools_arg(&["react".into(), "network".into(), "react".into()]),
            "core,network,react"
        );
        assert_eq!(super::agent_browser_tools_arg(&[]), "core,tabs");
        assert_eq!(
            super::agent_browser_tools_arg(&["tabs".into(), "core".into()]),
            "core,tabs"
        );
    }

    #[test]
    fn fresh_profile_contains_no_imported_cookie_state() {
        let root = std::env::temp_dir().join(format!("luna-clean-profile-{}", Uuid::new_v4()));
        super::mark_chrome_profile_clean(&root).unwrap();
        assert!(!root.join("Local State").exists());
        assert!(!root.join("Default/Cookies").exists());
        assert!(!root.join("Default/Network/Cookies").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fresh_profile_does_not_require_a_local_chrome_profile() {
        let root = std::env::temp_dir().join(format!("luna-clean-profile-{}", Uuid::new_v4()));
        super::mark_chrome_profile_clean(&root).unwrap();
        assert!(root.join("Default/Preferences").is_file());
        super::mark_chrome_profile_clean(&root).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn profile_deletion_refuses_a_path_outside_the_profiles_root() {
        let root = std::env::temp_dir().join(format!("luna-mux-browser-remove-{}", Uuid::new_v4()));
        let profiles_root = root.join("browser-profiles");
        std::fs::create_dir_all(&profiles_root).unwrap();
        let outside = root.join("unrelated-data");
        std::fs::create_dir_all(&outside).unwrap();

        assert!(super::remove_dir_within(&profiles_root, &outside).is_err());
        assert!(outside.is_dir(), "a path outside the root must survive");
        assert!(
            super::remove_dir_within(&profiles_root, &profiles_root).is_err(),
            "the root itself must never be removed"
        );
        assert!(profiles_root.is_dir());

        // `<profiles_root>/sessions/../..` passes a lexical `starts_with` and
        // resolves to the data directory itself once the kernel reads it, which
        // is what makes this the case the guard exists for.
        let climbing = profiles_root.join("sessions").join("..").join("..");
        assert!(
            super::remove_dir_within(&profiles_root, &climbing).is_err(),
            "a path that only leaves the root when the OS resolves it must be refused"
        );
        assert!(outside.is_dir(), "nothing above the root may be deleted");
        assert!(profiles_root.is_dir());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn profile_deletion_refuses_redirected_roots_ancestors_and_leaf() {
        let root = std::env::temp_dir().join(format!("luna-delete-link-{}", Uuid::new_v4()));
        let profiles = root.join("profiles");
        let outside = root.join("outside");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::create_dir_all(outside.join("session")).unwrap();
        std::fs::write(outside.join("session/sentinel"), b"keep").unwrap();
        let link = profiles.join("sessions");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        {
            let status = crate::local_pty_backend::windows_no_window_command("cmd.exe")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .status()
                .unwrap();
            assert!(status.success(), "create fixture junction");
        }
        assert!(super::remove_dir_within(&link, &link.join("session")).is_err());
        assert!(super::remove_dir_within(&profiles, &profiles.join("sessions/session")).is_err());
        assert!(super::remove_dir_within(&profiles, &profiles.join("sessions")).is_err());
        assert!(outside.join("session/sentinel").is_file());
        #[cfg(windows)]
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn browser_connection_applies_theme_before_page_commands() {
        use futures::StreamExt;
        use std::sync::Arc;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = socket.next().await.unwrap().unwrap();
            let payload: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(payload["method"], "Emulation.setEmulatedMedia");
            assert_eq!(payload["params"]["features"][0]["value"], "dark");
            let next = socket.next().await.unwrap().unwrap();
            let payload: Value = serde_json::from_str(next.to_text().unwrap()).unwrap();
            assert_eq!(payload["method"], "Page.enable");
        });
        let root = std::env::temp_dir().join(format!("luna-cdp-theme-{}", Uuid::new_v4()));
        let mut manager = BrowserRuntimeManager::new_for_test(&root);
        Arc::get_mut(&mut manager).unwrap().color_scheme = Arc::new(|| "dark");
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let runtime = super::BrowserRuntime {
            id: "test".into(),
            mux_session_id: "session".into(),
            browser_resource_id: "resource".into(),
            url: "about:blank".into(),
            cdp_port: address.port(),
            profile_path: root.to_string_lossy().into_owned(),
            process_id: 0,
            status: super::BrowserRuntimeStatus::Running,
            error: None,
        };
        super::start_cdp_runtime(
            Arc::downgrade(&manager),
            Arc::new(|_| {}),
            runtime,
            socket,
            rx,
        );
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn browser_theme_emulates_explicit_themes_and_clears_for_system() {
        for scheme in ["dark", "light", ""] {
            let command = super::color_scheme_command(scheme);
            assert_eq!(command["method"], "Emulation.setEmulatedMedia");
            assert_eq!(
                command["params"]["features"],
                json!([{
                    "name": "prefers-color-scheme", "value": scheme
                }])
            );
        }
    }

    #[test]
    fn a_profile_guard_deletes_the_directory_unless_a_runtime_claims_it() {
        let root = std::env::temp_dir().join(format!("luna-mux-browser-guard-{}", Uuid::new_v4()));
        let abandoned = root.join("abandoned");
        std::fs::create_dir_all(abandoned.join("Default")).unwrap();
        std::fs::write(
            abandoned.join("Default").join("Cookies"),
            b"cookie database",
        )
        .unwrap();
        drop(super::ProfileCleanupGuard::new(abandoned.clone()));
        assert!(
            !abandoned.exists(),
            "a failed start must not leave its profile behind"
        );

        let claimed = root.join("claimed");
        std::fs::create_dir_all(&claimed).unwrap();
        let returned = super::ProfileCleanupGuard::new(claimed.clone()).keep();
        assert_eq!(returned, claimed);
        assert!(
            claimed.is_dir(),
            "a directory handed to a runtime outlives the guard"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_data_removal_is_idempotent_and_leaves_runtime_profiles_alone() {
        let root = std::env::temp_dir().join(format!("luna-mux-browser-remove-{}", Uuid::new_v4()));
        let manager = BrowserRuntimeManager::new_for_test(&root);
        let session_id = "removable-session";
        // A retained Resource profile belongs to its Session, so removing the
        // Session must remove it regardless of the saved toggle value.
        let retained = manager
            .profiles_root
            .join("sessions")
            .join(session_id)
            .join("removable-resource");
        std::fs::create_dir_all(retained.join("Default")).unwrap();
        std::fs::write(retained.join("Default").join("Cookies"), b"cookie database").unwrap();
        let downloads = manager.download_dir(session_id);
        std::fs::create_dir_all(&downloads).unwrap();
        // A live Runtime's profile.  It belongs to the Runtime and is deleted
        // when that closes, not by removing the Session that spawned it.
        let live = manager.disposable_profile_path("some-runtime");
        std::fs::create_dir_all(&live).unwrap();

        manager.remove_session_data(session_id).unwrap();
        assert!(
            !manager
                .profiles_root
                .join("sessions")
                .join(session_id)
                .exists()
        );
        assert!(
            !downloads.exists(),
            "a deleted Session keeps no download directory"
        );
        assert!(
            live.is_dir(),
            "a Runtime's profile is not a Session's to delete"
        );
        manager.remove_session_data(session_id).unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_browser_scope_is_stable_and_platform_safe() {
        let first = super::agent_browser_scope("cc469b2c-f1b2-4397-8eb2-21847984b6c7");
        let repeated = super::agent_browser_scope("cc469b2c-f1b2-4397-8eb2-21847984b6c7");
        let other = super::agent_browser_scope("dc469b2c-f1b2-4397-8eb2-21847984b6c7");
        assert_eq!(first, repeated);
        assert_ne!(first, other);

        #[cfg(not(windows))]
        {
            assert!(first.starts_with("lm-"));
            assert_eq!(first.len(), 19);
        }
        #[cfg(windows)]
        assert_eq!(first, "luna-mux-cc469b2c-f1b2-4397-8eb2-21847984b6c7");
    }

    #[test]
    fn agent_browser_config_cleanup_only_removes_owned_json_files() {
        let root =
            std::env::temp_dir().join(format!("luna-mux-agent-browser-cleanup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        // The scope may contain hyphens; the final UUID is the ownership marker.
        let owned = root.join(format!("luna-mux-session-{}.json", Uuid::new_v4()));
        let other_json = root.join("notes.json");
        let other_text = root.join("luna-mux-session.txt");
        std::fs::write(&owned, b"{}").unwrap();
        std::fs::write(&other_json, b"{}").unwrap();
        std::fs::write(&other_text, b"{}").unwrap();

        cleanup_agent_browser_config_dir_at(
            &root,
            std::time::SystemTime::now() + super::AGENT_BROWSER_CONFIG_STALE_AGE,
        );

        assert!(!owned.exists());
        assert!(other_json.exists());
        assert!(other_text.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn agent_browser_config_cleanup_keeps_recent_owned_files() {
        let root =
            std::env::temp_dir().join(format!("luna-mux-agent-browser-recent-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let recent = root.join(format!("luna-mux-session-{}.json", Uuid::new_v4()));
        std::fs::write(&recent, b"{}").unwrap();
        cleanup_agent_browser_config_dir_at(
            &root,
            std::time::SystemTime::now() + Duration::from_secs(6 * 24 * 60 * 60),
        );
        assert!(recent.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_agent_browser_config_is_recreated_on_demand() {
        let root = std::env::temp_dir().join(format!(
            "luna-mux-agent-browser-recreate-{}",
            Uuid::new_v4()
        ));
        let path = root.join("session.json");
        ensure_agent_browser_mcp_config(&path, "luna-mux-session-1", 43_129).unwrap();
        let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(config["cdp"], "43129");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn stale_chrome_detection_matches_only_luna_mux_main_processes() {
        let profiles_root = std::path::Path::new(
            "/Users/example/Library/Application Support/com.luna.mux/browser-profiles",
        );
        let processes = r#"
  101 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=43128 --user-data-dir=/Users/example/Library/Application Support/com.luna.mux/browser-profiles/sessions/session/resource
  102 /Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper --type=renderer --user-data-dir=/Users/example/Library/Application Support/com.luna.mux/browser-profiles/sessions/session/resource
  103 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/example/Library/Application Support/Google/Chrome
  104 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/example/Library/Application Support/com.luna.mux/browser-profiles-other/session/resource
  105 /usr/bin/some-tool --user-data-dir=/Users/example/Library/Application Support/com.luna.mux/browser-profiles/sessions/session/resource
"#;
        assert_eq!(
            super::managed_chrome_process_ids(processes, profiles_root),
            vec![101]
        );
    }

    #[tokio::test]
    #[ignore = "requires the bundled agent-browser sidecar"]
    async fn the_shared_tool_profile_exposes_every_enabled_group() {
        // Tool discovery is paginated at 64 per page.  Reading only the first
        // page would fit inside `core` alone and report a pass for any profile,
        // so every cursor is followed and the total is asserted to exceed one
        // page.
        use std::{io::Write, sync::mpsc as std_mpsc};

        let binary = resolve_agent_browser_binary().expect("bundled agent-browser sidecar");
        let all_profiles = crate::models::AGENT_BROWSER_TOOL_PROFILES
            .iter()
            .map(|profile| (*profile).to_string())
            .collect::<Vec<_>>();
        let tools_arg = super::agent_browser_tools_arg(&all_profiles);
        let mut command = std::process::Command::new(binary);
        super::configure_agent_browser_command(&mut command).unwrap();
        let mut mcp = command
            // No browser is needed: the tool surface is static and the server
            // answers discovery before anything is attached.
            .args(["mcp", "--tools", &tools_arg])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = mcp.stdin.take().unwrap();
        let stdout = mcp.stdout.take().unwrap();
        let (line_tx, line_rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });

        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "luna-mux-test", "version": "1.0" }
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        assert!(
            line_rx.recv_timeout(Duration::from_secs(10)).is_ok(),
            "agent-browser must answer initialize"
        );

        let mut names = Vec::new();
        let mut schemas = std::collections::HashMap::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let mut params = json!({});
            if let Some(cursor) = &cursor {
                params = json!({ "cursor": cursor });
            }
            writeln!(
                stdin,
                "{}",
                json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": params })
            )
            .unwrap();
            stdin.flush().unwrap();
            let page: Value = serde_json::from_str(
                &line_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("tools/list response"),
            )
            .expect("valid tools/list JSON");
            pages += 1;
            let tools = page["result"]["tools"].as_array().expect("tools array");
            for tool in tools {
                names.push(tool["name"].as_str().expect("tool name").to_string());
                schemas.insert(
                    tool["name"].as_str().unwrap().to_string(),
                    tool["inputSchema"].clone(),
                );
            }
            match page["result"]["nextCursor"].as_str() {
                Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
                _ => break,
            }
        }

        let _ = stdin.write_all(b"");
        drop(stdin);
        let _ = mcp.kill();
        let _ = mcp.wait();

        let has = |name: &str| names.iter().any(|tool| tool == name);
        assert!(
            pages > 1 && names.len() > 64,
            "discovery must be read to the end: {pages} page(s), {} tool(s)",
            names.len()
        );
        // The react group exists but stays inert until a page is opened with
        // `--enable react-devtools`; it is listed here so the injected
        // instructions can name tools that are actually reachable.
        for tool in [
            "agent_browser_react_tree",
            "agent_browser_react_inspect",
            "agent_browser_react_renders_start",
            "agent_browser_react_suspense",
        ] {
            assert!(has(tool), "{tool} is missing from {names:?}");
        }
        for tool in [
            "agent_browser_set_device",
            "agent_browser_set_viewport",
            "agent_browser_tap",
            "agent_browser_swipe",
        ] {
            assert!(has(tool), "{tool} is missing from {names:?}");
        }
        // Adding groups must not displace what earlier groups already exposed.
        for tool in [
            "agent_browser_open",
            "agent_browser_snapshot",
            "agent_browser_a11y",
            "agent_browser_webmcp_list",
            "agent_browser_auth_save",
            "agent_browser_network_requests",
        ] {
            assert!(has(tool), "{tool} disappeared from the tool list");
        }
        // These fields are used by the shared Codex/Claude instructions and
        // must remain available across sidecar upgrades, including remote MCP.
        let snapshot = &schemas["agent_browser_snapshot"]["properties"];
        for field in ["selector", "interactive", "delta", "full"] {
            assert!(snapshot.get(field).is_some(), "snapshot is missing {field}");
        }
        let read = &schemas["agent_browser_read"]["properties"];
        assert_eq!(read["useSystemCa"]["type"], "boolean");
        assert_eq!(read["caCert"]["type"], "string");
    }

    #[tokio::test]
    #[ignore = "requires installed Chrome and the bundled agent-browser sidecar"]
    async fn real_agent_browser_mcp_recovers_a_stale_pin_and_reuses_managed_chrome() {
        let chrome = discover_chrome().expect("Chrome installation");
        let session_id = format!("agent-browser-mcp-test-{}", Uuid::new_v4());
        let scope = super::agent_browser_scope(&session_id);
        let profile =
            std::env::temp_dir().join(format!("luna-mux-agent-browser-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&profile).unwrap();
        let port = reserve_loopback_port().unwrap();
        let mut chrome_command = std::process::Command::new(chrome.executable_path);
        chrome_command
            .arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--headless=new")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut chrome_command);
        let mut chrome_child = chrome_command.spawn().unwrap();
        wait_for_cdp(port, Duration::from_secs(8)).await.unwrap();

        let warm_result = warm_agent_browser_session(&session_id, port).await;
        let client = reqwest::Client::new();
        let pages = client
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
            .unwrap()
            .json::<Vec<Value>>()
            .await
            .unwrap();
        warm_result.as_ref().expect("agent-browser daemon warmup");
        assert_eq!(
            pages.iter().filter(|page| page["type"] == "page").count(),
            1,
            "warmup must remove Chrome's replaced bootstrap page: {pages:?}"
        );
        let pinned_target = pages
            .iter()
            .find(|page| page["type"] == "page")
            .and_then(|page| page["id"].as_str())
            .unwrap()
            .to_string();
        client
            .put(format!("http://127.0.0.1:{port}/json/new?about:blank"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        client
            .get(format!(
                "http://127.0.0.1:{port}/json/close/{pinned_target}"
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        // `/json/close` returns "Target is closing" asynchronously before Chrome
        // destroys the target; wait until it disappears from `/json/list` so the
        // warmup probe does not race a half-closed CDP target on busy CI runners.
        let close_deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let current_pages = client
                .get(format!("http://127.0.0.1:{port}/json/list"))
                .send()
                .await
                .unwrap()
                .json::<Vec<Value>>()
                .await
                .unwrap();
            let still_present = current_pages.iter().any(|page| {
                page["type"] == "page" && page["id"].as_str() == Some(pinned_target.as_str())
            });
            if !still_present {
                break;
            }
            assert!(
                std::time::Instant::now() < close_deadline,
                "closed target {pinned_target} never disappeared from /json/list: {current_pages:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let stale_pin_recovery = warm_agent_browser_session(&session_id, port).await;
        let rebound_pages = client
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
            .unwrap()
            .json::<Vec<Value>>()
            .await
            .unwrap();
        let rebound_target = rebound_pages
            .iter()
            .find(|page| page["type"] == "page")
            .and_then(|page| page["id"].as_str())
            .unwrap()
            .to_string();
        let config_path = create_agent_browser_mcp_config(&scope, port).unwrap();
        let binary = resolve_agent_browser_binary().unwrap();
        let mut mcp_command = std::process::Command::new(binary);
        super::configure_agent_browser_command(&mut mcp_command).unwrap();
        super::configure_agent_browser_session_env(&mut mcp_command, &scope);
        let mut mcp = mcp_command
            .args(["mcp", "--tools", "core"])
            .env("AGENT_BROWSER_CONFIG", &config_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = mcp.stdin.take().unwrap();
        let stdout = mcp.stdout.take().unwrap();
        let (line_tx, line_rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "luna-mux-test", "version": "1.0" }
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let initialize = line_rx.recv_timeout(Duration::from_secs(5));
        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "agent_browser_get_url",
                    "arguments": { "timeoutMs": 5_000 }
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let get_url_tool = line_rx.recv_timeout(Duration::from_secs(10));
        let pages_after_get = client
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
            .unwrap()
            .json::<Vec<Value>>()
            .await
            .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "agent_browser_open",
                    "arguments": {
                        "url": "data:text/html,<title>Luna Mux reused tab</title>",
                        "timeoutMs": 5_000
                    }
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let open_tool = line_rx.recv_timeout(Duration::from_secs(10));
        let pages_after_open = client
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
            .unwrap()
            .json::<Vec<Value>>()
            .await
            .unwrap();

        drop(stdin);
        for _ in 0..50 {
            if mcp.try_wait().is_ok_and(|status| status.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = mcp.kill();
        let _ = mcp.wait();
        close_agent_browser_session(&session_id).await;
        close_process_tree(&mut chrome_child);
        let _ = chrome_child.kill();
        let _ = chrome_child.wait();
        let _ = std::fs::remove_file(config_path);
        let _ = std::fs::remove_dir_all(profile);

        stale_pin_recovery.expect("stale agent-browser tab binding recovery");
        let initialize: Value = serde_json::from_str(&initialize.expect("initialize response"))
            .expect("valid initialize JSON");
        assert_eq!(initialize["result"]["serverInfo"]["name"], "agent-browser");
        let get_url_tool: Value =
            serde_json::from_str(&get_url_tool.expect("get URL tool response"))
                .expect("valid get URL tool JSON");
        assert_eq!(get_url_tool["id"], 2);
        assert_eq!(get_url_tool["result"]["isError"], false);
        assert_eq!(
            pages_after_get
                .iter()
                .filter(|page| page["type"] == "page")
                .count(),
            1,
            "get URL must reuse the bound page: {pages_after_get:?}"
        );
        assert_eq!(
            get_url_tool["result"]["structuredContent"]["response"]["data"]["lifecycle"]["reused"],
            true
        );
        let open_tool: Value = serde_json::from_str(&open_tool.expect("open tool response"))
            .expect("valid open tool JSON");
        assert_eq!(open_tool["id"], 3);
        assert_eq!(open_tool["result"]["isError"], false);
        let page_targets = pages_after_open
            .iter()
            .filter(|page| page["type"] == "page")
            .collect::<Vec<_>>();
        assert_eq!(page_targets.len(), 1, "open must reuse the bound page");
        assert_eq!(page_targets[0]["id"], rebound_target);
    }

    #[tokio::test]
    #[ignore = "requires installed Chrome and the bundled agent-browser sidecar"]
    async fn real_managed_browser_survives_agent_browser_replacing_its_bootstrap_page() {
        let root =
            std::env::temp_dir().join(format!("luna-mux-browser-rebind-test-{}", Uuid::new_v4()));
        let manager = BrowserRuntimeManager::new_for_test(&root);
        let session_id = format!("managed-browser-rebind-{}", Uuid::new_v4());
        let runtime = manager
            .create(
                BrowserRuntimeCreateRequest {
                    mux_session_id: session_id.clone(),
                    browser_resource_id: "browser-resource".into(),
                    url: "about:blank".into(),
                    tool_profiles: super::default_agent_browser_tool_profiles(),
                    proxy_server: String::new(),
                },
                false,
            )
            .await
            .unwrap();

        let warm_result = warm_agent_browser_session(&session_id, runtime.cdp_port).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let runtime_after_warm = manager
            .list()
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == runtime.id);
        let evaluate_after_warm = manager.evaluate(&runtime.id, "1 + 1").await;

        manager.close(&runtime.id).await.unwrap();
        let _ = std::fs::remove_dir_all(root);

        warm_result.expect("agent-browser warmup");
        assert_eq!(
            runtime_after_warm.map(|runtime| runtime.status),
            Some(BrowserRuntimeStatus::Running),
            "replacing the bootstrap tab must not stop the managed Chrome runtime"
        );
        assert_eq!(
            evaluate_after_warm.unwrap()["value"],
            2,
            "Luna CDP controls must reconnect to agent-browser's pinned tab"
        );
    }

    #[test]
    fn selects_the_requested_page_before_chrome_internal_targets() {
        let targets = json!([
            { "type": "page", "url": "chrome://newtab/", "webSocketDebuggerUrl": "ws://internal" },
            { "type": "page", "url": "http://localhost:3000/", "webSocketDebuggerUrl": "ws://requested" },
            { "type": "page", "url": "http://localhost:4000/", "webSocketDebuggerUrl": "ws://other" }
        ]);
        assert_eq!(
            select_page_websocket_url(targets.as_array().unwrap(), "http://localhost:3000/")
                .as_deref(),
            Some("ws://requested")
        );
    }

    #[tokio::test]
    #[ignore = "requires an installed Chrome and creates a real managed browser process"]
    async fn real_chrome_supports_an_on_demand_screenshot() {
        let chrome = discover_chrome().expect("Chrome installation");
        let profile =
            std::env::temp_dir().join(format!("luna-mux-browser-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&profile).unwrap();
        let port = reserve_loopback_port().unwrap();
        let mut command = std::process::Command::new(chrome.executable_path);
        command
            .arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--new-window")
            .arg("data:text/html,<main style='font:40px sans-serif'>Luna Mux Browser Test</main>")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-mode")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_process_group(&mut command);
        let mut child = command.spawn().unwrap();
        wait_for_cdp(port, Duration::from_secs(8)).await.unwrap();
        let websocket = page_websocket_url(
            port,
            "data:text/html,<main style='font:40px sans-serif'>Luna Mux Browser Test</main>",
        )
        .await
        .unwrap();
        let (socket, _) = connect_async(websocket).await.unwrap();
        let (mut write, mut read) = socket.split();
        write
            .send(Message::Text(
                json!({"id":1,"method":"Page.captureScreenshot","params":{"format":"png"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let screenshot = tokio::time::timeout(Duration::from_secs(8), async {
            while let Some(Ok(Message::Text(text))) = read.next().await {
                let value: Value = serde_json::from_str(&text).unwrap();
                if value.get("id").and_then(Value::as_u64) == Some(1) {
                    return value;
                }
            }
            panic!("CDP connection ended before the screenshot arrived")
        })
        .await
        .expect("screenshot timeout");
        assert!(
            screenshot["result"]["data"]
                .as_str()
                .is_some_and(|data| data.len() > 100)
        );
        close_process_tree(&mut child);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(profile);
    }

    #[tokio::test]
    #[ignore = "requires an installed Chrome and creates a real managed browser process"]
    async fn real_chrome_supports_high_level_agent_operations() {
        let root =
            std::env::temp_dir().join(format!("luna-mux-browser-manager-test-{}", Uuid::new_v4()));
        let manager = BrowserRuntimeManager::new_for_test(&root);
        let html = "<main><label>Name <input id='name'></label><button id='save' onclick=\"this.textContent='Saved'\">Save</button><div id='result'></div></main>";
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 4096];
                let _ = socket.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let runtime = manager
            .create(
                BrowserRuntimeCreateRequest {
                    mux_session_id: "integration-session".into(),
                    browser_resource_id: "browser-resource".into(),
                    url: format!("http://127.0.0.1:{port}"),
                    tool_profiles: super::default_agent_browser_tool_profiles(),
                    proxy_server: String::new(),
                },
                false,
            )
            .await
            .unwrap();
        manager.focus_external_window(&runtime.id).unwrap();
        assert!(
            manager
                .wait_for_selector(&runtime.id, "#save", 5_000)
                .await
                .unwrap()
        );
        assert!(
            manager
                .type_text(&runtime.id, "#name", "Luna Mux", true)
                .await
                .unwrap()
        );
        manager.press(&runtime.id, "End").unwrap();
        manager.scroll(&runtime.id, 0.0, 120.0, 50.0, 50.0).unwrap();
        assert!(manager.click(&runtime.id, "#save").await.unwrap());
        let values = manager
            .evaluate(
                &runtime.id,
                "({ name: document.querySelector('#name').value, saved: document.querySelector('#save').textContent })",
            )
            .await
            .unwrap();
        assert_eq!(values["value"]["name"], "Luna Mux");
        assert_eq!(values["value"]["saved"], "Saved");
        let snapshot = manager.snapshot(&runtime.id).await.unwrap();
        assert!(
            snapshot["nodes"]
                .as_array()
                .is_some_and(|nodes| !nodes.is_empty())
        );
        let screenshot = manager.screenshot(&runtime.id).await.unwrap();
        assert!(screenshot.starts_with("data:image/png;base64,"));
        assert!(screenshot.len() > 100);

        let second_runtime = manager
            .create(
                BrowserRuntimeCreateRequest {
                    mux_session_id: "integration-session-2".into(),
                    browser_resource_id: "browser-resource-2".into(),
                    url: "about:blank".into(),
                    tool_profiles: super::default_agent_browser_tool_profiles(),
                    proxy_server: String::new(),
                },
                false,
            )
            .await
            .unwrap();
        assert_ne!(runtime.process_id, second_runtime.process_id);
        assert_ne!(runtime.cdp_port, second_runtime.cdp_port);
        assert_ne!(runtime.profile_path, second_runtime.profile_path);
        assert_eq!(manager.list().unwrap().len(), 2);

        let profile = runtime.profile_path.clone();
        let second_profile = second_runtime.profile_path.clone();
        manager.close(&runtime.id).await.unwrap();
        assert_eq!(manager.list().unwrap().len(), 1);
        assert!(
            !std::path::Path::new(&profile).exists(),
            "closing a runtime deletes the profile it was using"
        );
        assert!(
            std::path::Path::new(&second_profile).exists(),
            "one runtime closing must not delete another runtime's profile"
        );
        manager.close(&second_runtime.id).await.unwrap();
        assert!(manager.list().unwrap().is_empty());
        assert!(!std::path::Path::new(&second_profile).exists());
        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn remote_browser_mcp_policy_blocks_unicode_escaped_and_batch_requests() {
        // Unicode-escaped method name must not bypass the policy filter.
        let escaped = r#"{"jsonrpc":"2.0","id":1,"method":"tools\u002fcall","params":{"name":"agent_browser_connect","arguments":{}}}"#;
        let response = super::check_remote_browser_mcp_request_line(escaped)
            .expect("unicode-escaped forbidden tool must be rejected");
        let parsed: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["error"]["code"], -32602);

        // Named session parameter (string or non-string) must be rejected.
        let named = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_browser_open","arguments":{"url":"https://example.com","session":"other"}}}"#;
        assert!(super::check_remote_browser_mcp_request_line(named).is_some());

        // Normal bound-session call is allowed.
        let allowed = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_browser_open","arguments":{"url":"https://example.com"}}}"#;
        assert!(super::check_remote_browser_mcp_request_line(allowed).is_none());

        // JSON-RPC batch containing a forbidden call rejects the entire batch.
        let batch = r#"[{"jsonrpc":"2.0","id":4,"method":"tools/list"},{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"agent_browser_install","arguments":{}}}]"#;
        let batch_resp = super::check_remote_browser_mcp_request_line(batch)
            .expect("batch with forbidden tool must be rejected");
        let batch_parsed: serde_json::Value = serde_json::from_str(&batch_resp).unwrap();
        assert_eq!(batch_parsed.as_array().unwrap().len(), 2);
        assert_eq!(batch_parsed[0]["id"], 4);
        assert_eq!(batch_parsed[1]["id"], 5);
    }

    #[test]
    fn agent_browser_session_env_isolates_namespace_and_uses_short_unix_session() {
        let scope = super::agent_browser_scope("cc469b2c-f1b2-4397-8eb2-21847984b6c7");
        let mut command = std::process::Command::new("agent-browser");
        super::configure_agent_browser_session_env(&mut command, &scope);
        let envs = command
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(envs.get("AGENT_BROWSER_NAMESPACE"), Some(&scope.as_str()));
        #[cfg(not(windows))]
        assert_eq!(
            envs.get("AGENT_BROWSER_SESSION"),
            Some(&super::AGENT_BROWSER_UNIX_SESSION)
        );
        #[cfg(windows)]
        assert_eq!(envs.get("AGENT_BROWSER_SESSION"), Some(&scope.as_str()));
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_socket_dir_keeps_host_socket_path_within_macos_limit() {
        use std::os::unix::fs::MetadataExt;

        let dir = super::agent_browser_socket_dir().expect("host browser socket dir");
        let scope = super::agent_browser_scope("cc469b2c-f1b2-4397-8eb2-21847984b6c7");
        let session = super::agent_browser_session_name(&scope);
        let bytes = super::unix_socket_path_bytes(&dir, &scope, session);
        assert!(
            bytes <= super::UNIX_SOCKET_PATH_MAX_BYTES,
            "socket path under {} is {bytes} bytes (max {})",
            dir.display(),
            super::UNIX_SOCKET_PATH_MAX_BYTES
        );
        let metadata = std::fs::symlink_metadata(&dir).expect("socket dir metadata");
        assert!(!metadata.file_type().is_symlink());
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(metadata.mode() & 0o777, 0o700);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_socket_dir_prefers_xdg_then_private_temp_and_falls_back_when_overlong() {
        use std::{
            os::unix::fs::MetadataExt,
            path::{Path, PathBuf},
        };

        let uid = unsafe { libc::geteuid() };
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = PathBuf::from("/tmp").join(format!("lmt-{short_id}"));
        let xdg = base.join("x");
        // Pad to 48 bytes to mirror macOS /var/folders/xx/<30 chars>/T.
        let mut mac_like_tmp = base.join("t");
        let cur_len = mac_like_tmp.as_os_str().len();
        if cur_len < 48 {
            let pad = "a".repeat(48 - cur_len - 1);
            mac_like_tmp = mac_like_tmp.join(pad);
        }
        let overlong_tmp = base.join("o".repeat(60));
        let fallback_root = base.join("f");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&mac_like_tmp).unwrap();
        std::fs::create_dir_all(&overlong_tmp).unwrap();
        std::fs::create_dir_all(&fallback_root).unwrap();

        let from_xdg = super::resolve_agent_browser_socket_dir_with(
            Some(&xdg),
            &mac_like_tmp,
            &fallback_root,
            uid,
        )
        .expect("XDG_RUNTIME_DIR candidate");
        assert_eq!(from_xdg, xdg.join("lm-ab"));
        assert_eq!(
            std::fs::symlink_metadata(&from_xdg).unwrap().mode() & 0o777,
            0o700
        );

        let from_mac_tmp = super::resolve_agent_browser_socket_dir_with(
            None,
            &mac_like_tmp,
            &fallback_root,
            uid,
        )
        .expect("macOS-sized TMPDIR candidate");
        assert_eq!(from_mac_tmp, mac_like_tmp.join("lm-ab"));
        assert!(
            super::unix_socket_path_bytes(
                &from_mac_tmp,
                super::UNIX_SCOPE_SAMPLE,
                super::AGENT_BROWSER_UNIX_SESSION,
            ) <= super::UNIX_SOCKET_PATH_MAX_BYTES
        );

        let from_overlong = super::resolve_agent_browser_socket_dir_with(
            None,
            &overlong_tmp,
            &fallback_root,
            uid,
        )
        .expect("overlong TMPDIR fallback");
        assert_eq!(from_overlong, fallback_root.join(format!("lm-{uid}")));
        assert!(
            super::unix_socket_path_bytes(
                &from_overlong,
                super::UNIX_SCOPE_SAMPLE,
                super::AGENT_BROWSER_UNIX_SESSION,
            ) <= super::UNIX_SOCKET_PATH_MAX_BYTES
        );

        let from_shared_tmp = super::resolve_agent_browser_socket_dir_with(
            None,
            Path::new("/tmp"),
            &fallback_root,
            uid,
        )
        .expect("shared /tmp skips lm-ab and uses per-uid fallback");
        assert_eq!(from_shared_tmp, fallback_root.join(format!("lm-{uid}")));

        let from_relative_env = super::resolve_agent_browser_socket_dir_with(
            Some(Path::new("rel-xdg")),
            Path::new("rel-tmp"),
            &fallback_root,
            uid,
        )
        .expect("relative XDG_RUNTIME_DIR and TMPDIR must be ignored");
        assert_eq!(from_relative_env, fallback_root.join(format!("lm-{uid}")));
        assert!(!Path::new("rel-xdg").exists());
        assert!(!Path::new("rel-tmp").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_socket_dir_rejects_symlink_and_tightens_loose_permissions() {
        use std::{
            os::unix::fs::{MetadataExt, PermissionsExt, symlink},
            path::{Path, PathBuf},
        };

        let uid = unsafe { libc::geteuid() };
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let base = PathBuf::from("/tmp").join(format!("lms-{short_id}"));
        let target = base.join("target");
        let link = base.join(format!("lm-{uid}"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&target, &link).unwrap();

        let symlink_err = super::ensure_private_socket_dir(&link, uid)
            .expect_err("symlink socket dir must be rejected");
        assert!(symlink_err.contains("软链接"), "unexpected error: {symlink_err}");
        assert_eq!(
            std::fs::symlink_metadata(&target).unwrap().mode() & 0o777,
            0o755,
            "rejecting a symlink must not modify its target permissions"
        );

        let resolve_err = super::resolve_agent_browser_socket_dir_with(
            None,
            Path::new("/tmp"),
            &base,
            uid,
        )
        .expect_err("resolver must not accept symlinked fallback");
        assert!(resolve_err.contains("软链接"), "unexpected error: {resolve_err}");

        let dangling_target = base.join("missing-target");
        let dangling_link = base.join("dangling-link");
        symlink(&dangling_target, &dangling_link).unwrap();
        let dangling_err = super::ensure_private_socket_dir(&dangling_link, uid)
            .expect_err("dangling symlink must be rejected");
        assert!(
            dangling_err.contains("软链接"),
            "unexpected error: {dangling_err}"
        );
        assert!(
            !dangling_target.exists(),
            "rejecting a dangling symlink must not create its target"
        );

        let regular_file_root = base.join("file-root");
        std::fs::create_dir_all(&regular_file_root).unwrap();
        let regular_file = regular_file_root.join(format!("lm-{uid}"));
        std::fs::write(&regular_file, b"not a directory").unwrap();
        let file_err = super::ensure_private_socket_dir(&regular_file, uid)
            .expect_err("regular file must be rejected");
        assert!(file_err.contains("不是目录"), "unexpected error: {file_err}");
        let resolve_file_err = super::resolve_agent_browser_socket_dir_with(
            None,
            Path::new("/tmp"),
            &regular_file_root,
            uid,
        )
        .expect_err("resolver must reject regular file fallback");
        assert!(
            resolve_file_err.contains("不是目录"),
            "unexpected error: {resolve_file_err}"
        );

        let other_uid = uid.wrapping_add(1);
        let owner_root = base.join("owner-root");
        let wrong_owner_dir = owner_root.join(format!("lm-{other_uid}"));
        std::fs::create_dir_all(&wrong_owner_dir).unwrap();
        std::fs::set_permissions(&wrong_owner_dir, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let owner_err = super::ensure_private_socket_dir(&wrong_owner_dir, other_uid)
            .expect_err("directory owned by another uid must be rejected");
        assert!(owner_err.contains("属主"), "unexpected error: {owner_err}");
        let resolve_owner_err = super::resolve_agent_browser_socket_dir_with(
            None,
            Path::new("/tmp"),
            &owner_root,
            other_uid,
        )
        .expect_err("resolver must reject wrong-owner fallback");
        assert!(
            resolve_owner_err.contains("属主"),
            "unexpected error: {resolve_owner_err}"
        );
        assert_eq!(
            std::fs::symlink_metadata(&wrong_owner_dir).unwrap().mode() & 0o777,
            0o755,
            "rejecting a wrong-owner directory must not modify its permissions"
        );

        let loose = base.join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::ensure_private_socket_dir(&loose, uid).expect("loose dir should be tightened");
        assert_eq!(
            std::fs::symlink_metadata(&loose).unwrap().mode() & 0o777,
            0o700
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
