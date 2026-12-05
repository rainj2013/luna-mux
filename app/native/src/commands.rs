use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::UNIX_EPOCH,
};

#[cfg(target_os = "macos")]
use crate::desktop;
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager, State, Theme, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_opener::OpenerExt;
use uuid::Uuid;

use crate::{
    agent_adapters::{self, ManagedAgentLaunch},
    agent_hooks::{AgentHookService, ManagedAgentEvent},
    agent_profiles::{self, AgentLaunchProfile, AgentProfileAvailability},
    ai, app_icon,
    browser_runtime::{
        BrowserKeyEvent, BrowserMouseEvent, BrowserRuntime, BrowserRuntimeCreateRequest,
        BrowserRuntimeManager, ChromeInstallation,
    },
    composite_terminal_backend::CompositeTerminalBackend,
    control_adapter::AuthenticatedControlAdapter,
    control_contract::{
        ControlApproval, ControlCatalog, ControlEventReadResult, ControlRequest, ControlResponse,
    },
    control_service::{self, InProcessControlService, LunaControlService},
    database::Database,
    database_pane_ui::{DatabasePaneUiBridge, PaneUiAction},
    database_runtime::{
        DatabaseConnectionConfig, DatabaseExportProgressSink, DatabaseQueryResult,
        DatabaseRuntimeManager, DatabaseRuntimeSummary, DatabaseSqlExportProgress,
    },
    doctor::{self, AgentCheckReport, DoctorManagedAgent, DoctorRuntimeInput},
    local_pty_backend::InProcessLocalPtyTerminalBackend,
    luna_mcp::{LunaMcpService, MCP_AUTHORIZATION_ENV},
    models::*,
    product,
    sessions::SessionManager,
    shell_quoting::posix_shell_quote,
    ssh_config,
    ssh_terminal_backend::InProcessSshTerminalBackend,
    terminal_backend::TerminalBackend,
    terminal_input_diagnostics::{TerminalInputDiagnostics, TerminalUiDiagnosticEvent},
    terminal_runtime_contract::{
        TerminalRuntime, TerminalRuntimeAuthentication, TerminalRuntimeContext,
        TerminalRuntimeCreateRequest, TerminalRuntimeOutputReadResult, TerminalTarget,
    },
    transfers::TransferManager,
    tunnels::{TunnelManager, validate_dynamic_bind_address},
};
#[cfg(windows)]
use crate::runtime_env::{self, RuntimeEnvironment};

const LUNA_REMOTE_CONNECTION_ARCHIVE_FORMAT: &str = "luna-remote-connections";
const LEGACY_CONNECTION_ARCHIVE_FORMAT: &str = "ssh-client-connections";
const LUNA_REMOTE_IDENTIFIER: &str = "com.local.lunaremote";
const LUNA_REMOTE_DATABASE_FILE: &str = "luna-remote.db";
const LUNA_REMOTE_CREDENTIAL_SERVICE: &str = "com.local.lunaremote.credentials";
const LUNA_REMOTE_LEGACY_CREDENTIAL_SERVICE: &str = "com.local.sshclient.credentials";

pub struct AppState {
    pub db: Arc<Database>,
    pub sessions: Arc<SessionManager>,
    pub ssh_terminal_backend: Arc<InProcessSshTerminalBackend>,
    pub local_pty_backend: Arc<InProcessLocalPtyTerminalBackend>,
    pub terminal_backend: Arc<CompositeTerminalBackend>,
    pub terminal_input_diagnostics: Arc<TerminalInputDiagnostics>,
    pub control: Arc<InProcessControlService>,
    pub control_adapter: Arc<AuthenticatedControlAdapter>,
    pub luna_mcp: Arc<LunaMcpService>,
    pub agent_hooks: Arc<AgentHookService>,
    pub transfers: Arc<TransferManager>,
    pub tunnels: Arc<TunnelManager>,
    pub browser_runtimes: Arc<BrowserRuntimeManager>,
    pub database_runtimes: Arc<DatabaseRuntimeManager>,
    pub database_pane_ui: Arc<DatabasePaneUiBridge>,
    pub agent_notification_focus: Arc<Mutex<AgentNotificationFocus>>,
    pub ai_diagnostics: ai::AiDiagnostics,
    pub allowed_imports: Mutex<HashSet<PathBuf>>,
    pub pending_archive_imports: Mutex<HashMap<String, BookmarkArchive>>,
    pub pending_luna_remote_imports: Mutex<HashMap<String, LunaRemoteSnapshot>>,
    pub exit_lifecycle: crate::exit_lifecycle::ExitLifecycle,
}

// Tauri synchronous commands run on the UI thread. Never wait for database I/O there.
async fn database_worker<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|_| "数据库后台任务异常终止".to_string())?
}

fn export_progress_sink(app: AppHandle, operation_id: String) -> DatabaseExportProgressSink {
    Arc::new(move |current, total, table| {
        let _ = app.emit(
            "database-export:progress",
            DatabaseSqlExportProgress {
                operation_id: operation_id.clone(),
                current,
                total,
                table: table.map(str::to_owned),
            },
        );
    })
}

fn resolve_database_password(
    db: &Database,
    config: &mut DatabaseConnectionConfig,
) -> Result<(), String> {
    if config.password.is_some()
        || matches!(
            config.driver,
            crate::database_runtime::DatabaseDriver::Sqlite
        )
    {
        return Ok(());
    }
    let Some(id) = config.profile_id.as_deref() else {
        return Ok(());
    };
    let profile = db
        .list_database_profiles()?
        .into_iter()
        .find(|profile| profile.id == id)
        .ok_or_else(|| "数据库连接不存在".to_string())?;
    let driver = match config.driver {
        crate::database_runtime::DatabaseDriver::Postgres => DatabaseDriver::Postgresql,
        _ => DatabaseDriver::Mysql,
    };
    let default_port = if driver == DatabaseDriver::Postgresql {
        5432
    } else {
        3306
    };
    // Never send a saved secret to an edited endpoint or through a downgraded TLS setting.
    if profile.driver != driver
        || Some(profile.host.as_str()) != config.host.as_deref()
        || profile.port != config.port.unwrap_or(default_port)
        || profile.username != config.username.as_deref().unwrap_or_default()
        || profile.database_name != config.database.as_deref().unwrap_or_default()
        || profile.ssl_enabled != config.ssl_enabled
    {
        return Err("连接设置已变更，请在表单中重新输入密码".into());
    }
    if profile.has_saved_credential {
        config.password = db.get_database_credential(id);
    }
    Ok(())
}

#[cfg(test)]
mod database_command_tests {
    use super::*;

    #[tokio::test]
    async fn database_worker_does_not_run_on_the_calling_thread() {
        let caller = std::thread::current().id();
        let worker = database_worker(move || Ok(std::thread::current().id()))
            .await
            .unwrap();
        assert_ne!(caller, worker);
    }

    #[test]
    fn saved_password_resolution_checks_the_destination_and_explicit_empty_password() {
        let path = std::env::temp_dir().join(format!("luna-db-command-{}.sqlite", Uuid::new_v4()));
        let db = Database::open(&path, "luna-mux-synthetic-test-no-credentials").unwrap();
        let profile = db
            .save_database_profile(
                serde_json::from_value(json!({
                    "name": "fixture", "driver": "mysql", "host": "127.0.0.1", "port": 3306,
                    "username": "fixture", "databaseName": "demo", "sslEnabled": true
                }))
                .unwrap(),
            )
            .unwrap();
        let original = json!({"profileId": profile.id, "driver": "mysql", "host": "127.0.0.1", "port": 3306,
            "username": "fixture", "database": "demo", "sslEnabled": true});
        let mut matching: DatabaseConnectionConfig =
            serde_json::from_value(original.clone()).unwrap();
        resolve_database_password(&db, &mut matching).unwrap();
        assert!(matching.password.is_none()); // No credential reference: never consult the OS store.
        for (field, value) in [
            ("host", json!("192.0.2.1")),
            ("port", json!(3307)),
            ("username", json!("different")),
            ("database", json!("other")),
            ("sslEnabled", json!(false)),
            ("driver", json!("postgresql")),
        ] {
            let mut changed = original.clone();
            changed[field] = value;
            let mut config: DatabaseConnectionConfig =
                serde_json::from_value(changed.clone()).unwrap();
            assert!(
                resolve_database_password(&db, &mut config).is_err(),
                "must reject changed {field}"
            );
            changed["password"] = json!("");
            let mut explicit: DatabaseConnectionConfig = serde_json::from_value(changed).unwrap();
            resolve_database_password(&db, &mut explicit).unwrap();
            assert_eq!(explicit.password.as_deref(), Some(""));
        }
        let mut missing = matching;
        missing.profile_id = Some("missing".into());
        assert!(resolve_database_password(&db, &mut missing).is_err());
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}

#[tauri::command]
pub fn database_profiles_list(state: State<AppState>) -> Result<Vec<DatabaseProfile>, String> {
    state.db.list_database_profiles()
}

#[tauri::command]
pub fn database_profiles_save(
    state: State<AppState>,
    input: DatabaseProfileInput,
) -> Result<DatabaseProfile, String> {
    state.db.save_database_profile(input)
}

#[tauri::command]
pub fn database_profiles_remove(state: State<AppState>, id: String) -> Result<(), String> {
    state.db.remove_database_profile(&id)
}

#[tauri::command]
pub fn database_profiles_reorder(
    state: State<AppState>,
    ids: Vec<String>,
) -> Result<Vec<DatabaseProfile>, String> {
    state.db.reorder_database_profiles(&ids)
}

#[tauri::command]
pub fn database_profiles_move_to_group(
    state: State<AppState>,
    id: String,
    group: String,
) -> Result<Vec<DatabaseProfile>, String> {
    state.db.move_database_profile_to_group(&id, &group)
}
#[tauri::command]
pub async fn database_profiles_save_credential(
    state: State<'_, AppState>,
    id: String,
    password: String,
) -> Result<(), String> {
    let db = state.db.clone();
    database_worker(move || db.save_database_credential(&id, &password)).await
}
#[tauri::command]
pub async fn database_profiles_forget_credential(
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let db = state.db.clone();
    database_worker(move || db.forget_database_credential(&id)).await
}

#[tauri::command]
pub fn database_pane_ui_mount(
    state: State<AppState>,
    pane_id: String,
    mount_id: String,
    mounted: bool,
) -> Result<(), String> {
    let pane = state
        .db
        .list_mux_panes(None)?
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .ok_or_else(|| "Mux Pane 不存在".to_string())?;
    if pane.kind != MuxPaneKind::Database {
        return Err("目标 Pane 不是数据库窗格".into());
    }
    state.database_pane_ui.mount(&pane_id, &mount_id, mounted)
}

#[tauri::command]
pub fn database_pane_ui_respond(
    state: State<AppState>,
    request_id: String,
    pane_id: String,
    mount_id: String,
    result: serde_json::Value,
) -> Result<(), String> {
    let result = if let Some(error) = result.get("error").and_then(|value| value.as_str()) {
        Err(error.to_string())
    } else {
        Ok(result.get("value").cloned().unwrap_or(result))
    };
    state
        .database_pane_ui
        .respond(&request_id, &pane_id, &mount_id, result)
}

#[tauri::command]
pub async fn database_pane_ui_request(
    app: AppHandle,
    state: State<'_, AppState>,
    pane_id: String,
    action: PaneUiAction,
) -> Result<serde_json::Value, String> {
    let pane = state
        .db
        .list_mux_panes(None)?
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .ok_or_else(|| "Mux Pane 不存在".to_string())?;
    if pane.kind != MuxPaneKind::Database {
        return Err("目标 Pane 不是数据库窗格".into());
    }
    state
        .database_pane_ui
        .request(&pane_id, action, |request| {
            app.emit("database-pane-ui:request", request)
                .map_err(|e| e.to_string())
        })
        .await
}

#[tauri::command]
pub async fn database_runtimes_list(
    state: State<'_, AppState>,
) -> Result<Vec<DatabaseRuntimeSummary>, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.list()).await
}

#[tauri::command]
pub async fn database_runtime_connect(
    state: State<'_, AppState>,
    mut config: DatabaseConnectionConfig,
) -> Result<DatabaseRuntimeSummary, String> {
    let manager = state.database_runtimes.clone();
    let db = state.db.clone();
    database_worker(move || {
        resolve_database_password(&db, &mut config)?;
        manager.connect(config)
    })
    .await
}

#[tauri::command]
pub async fn database_runtime_disconnect(
    state: State<'_, AppState>,
    runtime_id: String,
) -> Result<(), String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.disconnect(&runtime_id)).await
}

#[tauri::command]
pub async fn database_runtime_execute(
    state: State<'_, AppState>,
    runtime_id: String,
    sql: String,
    max_rows: Option<usize>,
    page_offset: Option<usize>,
) -> Result<DatabaseQueryResult, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || {
        if sql.trim().is_empty() {
            return Err("SQL 不能为空".into());
        }
        let page_size = max_rows.unwrap_or(500);
        if let Some(offset) = page_offset {
            manager.execute_page(&runtime_id, &sql, offset, page_size)
        } else {
            manager.execute(&runtime_id, &sql, page_size)
        }
    })
    .await
}

#[tauri::command]
pub async fn database_runtime_list_tables(
    state: State<'_, AppState>,
    runtime_id: String,
) -> Result<Vec<String>, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.list_tables(&runtime_id)).await
}

#[tauri::command]
pub async fn database_runtime_export_csv(
    state: State<'_, AppState>,
    runtime_id: String,
    sql: String,
) -> Result<String, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.export_csv(&runtime_id, &sql)).await
}

#[tauri::command]
pub async fn database_runtime_export_json(
    state: State<'_, AppState>,
    runtime_id: String,
    sql: String,
) -> Result<String, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.export_json(&runtime_id, &sql)).await
}

#[tauri::command]
pub async fn database_runtime_write_query_sql(
    app: AppHandle,
    operation_id: Option<String>,
    path: String,
    sql: String,
    rows: u64,
) -> Result<crate::database_runtime::DatabaseSqlExport, String> {
    let progress = operation_id.map(|id| export_progress_sink(app, id));
    database_worker(move || {
        crate::database_runtime::write_query_sql_file_with_progress(
            Path::new(&path),
            &sql,
            rows,
            progress,
        )
    })
    .await
}

#[tauri::command]
pub async fn database_runtime_describe_table(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
) -> Result<Vec<crate::database_runtime::DatabaseColumnInfo>, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.describe_table(&runtime_id, &table)).await
}

#[tauri::command]
pub async fn database_runtime_export_sql(
    app: AppHandle,
    state: State<'_, AppState>,
    runtime_id: String,
    operation_id: Option<String>,
    path: String,
    table: Option<String>,
    schema_only: bool,
) -> Result<crate::database_runtime::DatabaseSqlExport, String> {
    let manager = state.database_runtimes.clone();
    let progress = operation_id.map(|id| export_progress_sink(app, id));
    database_worker(move || {
        manager.export_sql_with_progress(
            &runtime_id,
            Path::new(&path),
            table.as_deref(),
            schema_only,
            progress,
        )
    })
    .await
}
#[tauri::command]
pub async fn database_runtime_import_sql_file(
    state: State<'_, AppState>,
    runtime_id: String,
    path: String,
) -> Result<(), String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.import_sql_file(&runtime_id, Path::new(&path))).await
}
#[tauri::command]
pub async fn database_runtime_import_rows(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
) -> Result<u64, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.import_rows(&runtime_id, &table, columns, rows)).await
}

#[tauri::command]
pub async fn database_connection_test(
    state: State<'_, AppState>,
    mut config: DatabaseConnectionConfig,
) -> Result<(), String> {
    let db = state.db.clone();
    database_worker(move || {
        resolve_database_password(&db, &mut config)?;
        crate::database_runtime::test_connection(config)
    })
    .await
}

#[tauri::command]
pub async fn database_protocol_connect(
    mut config: DatabaseConnectionConfig,
    password: Option<String>,
) -> Result<(), String> {
    if password.is_some() {
        config.password = password;
    }
    database_worker(move || crate::database_runtime::test_connection(config)).await
}

#[tauri::command]
pub async fn database_runtime_add_column(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
    column: String,
    data_type: String,
) -> Result<u64, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.add_column(&runtime_id, &table, &column, &data_type)).await
}

#[tauri::command]
pub async fn database_runtime_drop_column(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
    column: String,
) -> Result<u64, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.drop_column(&runtime_id, &table, &column)).await
}
#[tauri::command]
pub async fn database_runtime_list_indexes(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
) -> Result<Vec<crate::database_runtime::DatabaseIndexInfo>, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.list_indexes(&runtime_id, &table)).await
}
#[tauri::command]
pub async fn database_runtime_list_foreign_keys(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
) -> Result<Vec<crate::database_runtime::DatabaseForeignKeyInfo>, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.list_foreign_keys(&runtime_id, &table)).await
}
#[tauri::command]
pub async fn database_runtime_create_index(
    state: State<'_, AppState>,
    runtime_id: String,
    table: String,
    index: String,
    column: String,
    unique: bool,
) -> Result<u64, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.create_index(&runtime_id, &table, &index, &column, unique))
        .await
}
#[tauri::command]
pub async fn database_runtime_drop_index(
    state: State<'_, AppState>,
    runtime_id: String,
    index: String,
) -> Result<u64, String> {
    let manager = state.database_runtimes.clone();
    database_worker(move || manager.drop_index(&runtime_id, &index)).await
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentNotificationFocus {
    pub mux_session_id: Option<String>,
    pub pane_id: Option<String>,
    pub terminal_visible: bool,
}

#[tauri::command]
pub fn browser_chrome_discover(state: State<AppState>) -> Option<ChromeInstallation> {
    state.browser_runtimes.discover_chrome()
}

fn prepare_browser_runtime_request(
    request: &mut BrowserRuntimeCreateRequest,
    resource: &BrowserResource,
) -> Result<(), String> {
    if resource.mux_session_id != request.mux_session_id {
        return Err("浏览器资源与会话不匹配".into());
    }
    request.tool_profiles.clone_from(&resource.tool_profiles);
    request.proxy_server = resource.proxy_for_launch().to_owned();
    Ok(())
}

#[tauri::command]
pub async fn browser_runtime_create(
    state: State<'_, AppState>,
    mut request: BrowserRuntimeCreateRequest,
) -> Result<BrowserRuntime, String> {
    let browser_resource_id = request.browser_resource_id.clone();
    let resource = state
        .db
        .list_browser_resources(None)?
        .into_iter()
        .find(|resource| resource.id == browser_resource_id)
        .ok_or_else(|| "浏览器资源不存在".to_string())?;
    prepare_browser_runtime_request(&mut request, &resource)?;
    let runtime = state
        .browser_runtimes
        .create(request, resource.retain_profile)
        .await?;
    if let Err(error) = state
        .luna_mcp
        .refresh_target_resource("browser", &browser_resource_id)
    {
        let _ = state.browser_runtimes.close(&runtime.id).await;
        return Err(error);
    }
    Ok(runtime)
}

#[cfg(test)]
mod browser_runtime_request_tests {
    use super::*;

    #[test]
    fn desktop_launch_uses_persisted_proxy_switch_and_profiles() {
        let mut resource: BrowserResource = serde_json::from_value(json!({
            "id": "browser", "muxSessionId": "session", "name": "Browser",
            "sourcePaneId": "", "bookmarkId": "", "url": "about:blank",
            "retainProfile": true, "toolProfiles": ["core", "tabs"],
            "proxyServer": "http://localhost:7890", "proxyEnabled": false,
            "sortOrder": 0, "createdAt": "", "updatedAt": ""
        }))
        .unwrap();
        let mut request = BrowserRuntimeCreateRequest {
            mux_session_id: "session".into(),
            browser_resource_id: "browser".into(),
            url: "about:blank".into(),
            tool_profiles: vec!["debug".into()],
            proxy_server: "http://localhost:9999".into(),
        };
        prepare_browser_runtime_request(&mut request, &resource).unwrap();
        assert!(request.proxy_server.is_empty());
        assert_eq!(request.tool_profiles, resource.tool_profiles);
        assert_eq!(resource.proxy_server, "http://localhost:7890");
        resource.proxy_enabled = true;
        prepare_browser_runtime_request(&mut request, &resource).unwrap();
        assert_eq!(request.proxy_server, resource.proxy_server);
        resource.proxy_server.clear();
        prepare_browser_runtime_request(&mut request, &resource).unwrap();
        assert!(request.proxy_server.is_empty());
        request.mux_session_id = "another-session".into();
        assert!(prepare_browser_runtime_request(&mut request, &resource).is_err());
    }
}

#[tauri::command]
pub fn browser_runtimes_list(state: State<AppState>) -> Result<Vec<BrowserRuntime>, String> {
    state.browser_runtimes.list()
}

#[tauri::command]
pub async fn browser_runtime_close(
    state: State<'_, AppState>,
    runtime_id: String,
) -> Result<(), String> {
    let browser_resource_id = state
        .browser_runtimes
        .list()?
        .into_iter()
        .find(|runtime| runtime.id == runtime_id)
        .map(|runtime| runtime.browser_resource_id);
    state.browser_runtimes.close(&runtime_id).await?;
    if let Some(browser_resource_id) = browser_resource_id {
        if let Err(error) = state
            .luna_mcp
            .refresh_target_resource("browser", &browser_resource_id)
        {
            eprintln!("failed to refresh Browser resource grants after close: {error}");
        }
    }
    Ok(())
}

#[tauri::command]
pub fn browser_runtime_navigate(
    state: State<AppState>,
    runtime_id: String,
    url: String,
) -> Result<(), String> {
    state.browser_runtimes.navigate(&runtime_id, &url)
}

#[tauri::command]
pub fn browser_runtime_focus_external(
    state: State<AppState>,
    runtime_id: String,
) -> Result<(), String> {
    state.browser_runtimes.focus_external_window(&runtime_id)
}

#[tauri::command]
pub fn browser_runtime_resize(
    state: State<AppState>,
    runtime_id: String,
    width: u32,
    height: u32,
) -> Result<(), String> {
    state.browser_runtimes.resize(&runtime_id, width, height)
}

#[tauri::command]
pub fn browser_runtime_mouse(
    state: State<AppState>,
    runtime_id: String,
    event: BrowserMouseEvent,
) -> Result<(), String> {
    state.browser_runtimes.mouse(&runtime_id, event)
}

#[tauri::command]
pub fn browser_runtime_key(
    state: State<AppState>,
    runtime_id: String,
    event: BrowserKeyEvent,
) -> Result<(), String> {
    state.browser_runtimes.key(&runtime_id, event)
}

/// Tauri is the trusted local UI adapter. External Agent/CLI adapters must
/// authenticate independently and inject their own caller identity.
#[tauri::command]
pub fn control_catalog(state: State<AppState>) -> ControlCatalog {
    let _adapter = &state.control_adapter;
    state.control.catalog(&control_service::ui_caller())
}

#[tauri::command]
pub async fn control_invoke(
    state: State<'_, AppState>,
    request: ControlRequest,
) -> Result<ControlResponse, serde_json::Value> {
    state
        .control
        .invoke(&control_service::ui_caller(), request)
        .await
        .map_err(|error| serde_json::to_value(error).unwrap_or_else(|_| serde_json::json!({"code":"internal","message":"控制请求失败","retryable":false})))
}

#[tauri::command]
pub fn control_read_events(
    state: State<AppState>,
    from_sequence: u64,
    limit: usize,
) -> Result<ControlEventReadResult, serde_json::Value> {
    state
        .control
        .read_events(&control_service::ui_caller(), from_sequence, limit)
        .map_err(|error| serde_json::to_value(error).unwrap_or_else(|_| serde_json::json!({"code":"internal","message":"事件读取失败","retryable":false})))
}

/// File paths are available only to the trusted desktop, never to public events.
#[tauri::command]
pub fn control_transfer_approvals_list(
    state: State<AppState>,
) -> Result<Vec<control_service::PendingTransferApproval>, serde_json::Value> {
    state.control.pending_transfer_approvals().map_err(|error| {
        serde_json::to_value(error).unwrap_or_else(
            |_| serde_json::json!({"code":"internal","message":"审批读取失败","retryable":false}),
        )
    })
}

/// Only the trusted desktop UI can resolve an approval. External transports
/// receive approval IDs through the event stream but cannot call this IPC API.
#[tauri::command]
pub fn control_approval_resolve(
    state: State<AppState>,
    approval_id: String,
    approved: bool,
) -> Result<ControlApproval, serde_json::Value> {
    state
        .control
        .resolve_approval(&approval_id, approved)
        .map_err(|error| serde_json::to_value(error).unwrap_or_else(|_| serde_json::json!({"code":"internal","message":"审批处理失败","retryable":false})))
}

fn selected_path(value: Option<FilePath>) -> Option<String> {
    value?
        .into_path()
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}
fn require_session(session_id: Option<String>) -> Result<String, String> {
    session_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "SSH 会话未连接".into())
}

#[tauri::command]
pub fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}
#[tauri::command]
pub fn system_open_external(app: AppHandle, value: String) -> Result<(), String> {
    let url = url::Url::parse(&value).map_err(|_| "链接格式不正确".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("只允许打开 HTTP 或 HTTPS 链接".into());
    }
    app.opener()
        .open_url(url.to_string(), None::<&str>)
        .map_err(|e| e.to_string())
}

const LATEST_RELEASE_API: &str = "https://api.github.com/repos/rainj2013/luna-mux/releases/latest";

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    current_version: String,
    latest_version: String,
    release_url: String,
    update_available: bool,
}

fn version_parts(value: &str) -> Result<Vec<u64>, String> {
    let core = value
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("");
    if core.is_empty() {
        return Err(format!("无法识别版本号：{value}"));
    }
    core.split('.')
        .map(|part| {
            part.parse::<u64>()
                .map_err(|_| format!("无法识别版本号：{value}"))
        })
        .collect()
}

fn version_is_newer(candidate: &str, current: &str) -> Result<bool, String> {
    let mut candidate = version_parts(candidate)?;
    let mut current = version_parts(current)?;
    let width = candidate.len().max(current.len());
    candidate.resize(width, 0);
    current.resize(width, 0);
    Ok(candidate > current)
}

#[tauri::command]
pub async fn system_check_for_updates() -> Result<UpdateCheckResult, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| format!("无法创建更新检查请求：{error}"))?;
    let response = client
        .get(LATEST_RELEASE_API)
        .header(reqwest::header::USER_AGENT, "luna-mux-update-check")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("检查更新失败：{error}"))?
        .error_for_status()
        .map_err(|error| format!("检查更新失败：{error}"))?;
    let release = response
        .json::<GitHubRelease>()
        .await
        .map_err(|error| format!("无法读取最新版本信息：{error}"))?;
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let update_available = version_is_newer(&release.tag_name, &current_version)?;
    Ok(UpdateCheckResult {
        current_version,
        latest_version: release.tag_name.trim_start_matches(['v', 'V']).to_string(),
        release_url: release.html_url,
        update_available,
    })
}

#[cfg(test)]
mod update_check_tests {
    use super::version_is_newer;

    #[test]
    fn compares_release_versions_numerically() {
        assert!(version_is_newer("v0.2.0", "0.1.9").unwrap());
        assert!(version_is_newer("0.1.10", "0.1.9").unwrap());
        assert!(!version_is_newer("v0.1.1", "0.1.1").unwrap());
        assert!(!version_is_newer("0.1", "0.1.0").unwrap());
    }
}

#[tauri::command]
pub async fn sessions_connect(
    state: State<'_, AppState>,
    input: ConnectInput,
) -> Result<SessionSummary, String> {
    let target_id = InProcessSshTerminalBackend::target_id(&input.bookmark_id);
    if !input.new_session {
        if let Some(runtime) = state.ssh_terminal_backend.find_active_by_target(&target_id) {
            return InProcessSshTerminalBackend::legacy_summary(&runtime);
        }
    }
    let runtime = state
        .ssh_terminal_backend
        .create(TerminalRuntimeCreateRequest {
            runtime_id: None,
            context: None,
            target_id,
            title: None,
            cwd: None,
            command: None,
            authentication: Some(TerminalRuntimeAuthentication::Ssh {
                credential: input.credential,
                remember_credential: input.remember_credential,
                jump_credential: input.jump_credential,
                remember_jump_credential: input.remember_jump_credential,
            }),
            managed_agent: None,
            launch_environment: Default::default(),
            cols: 100,
            rows: 30,
        })
        .await?;
    InProcessSshTerminalBackend::legacy_summary(&runtime)
}

#[tauri::command]
pub async fn terminal_runtime_create(
    state: State<'_, AppState>,
    mut request: TerminalRuntimeCreateRequest,
) -> Result<TerminalRuntime, String> {
    let launch_settings = state.db.get_setting(
        agent_profiles::AGENT_LAUNCH_SETTINGS_KEY,
        agent_profiles::AgentLaunchSettings::default(),
    );
    let is_remote = request.target_id.starts_with("ssh-bookmark:");
    let remote_agent_integration_enabled =
        !is_remote || state.db.get_setting("remoteAgentIntegrationEnabled", false);
    if is_remote && request.managed_agent.is_some() && !remote_agent_integration_enabled {
        return Err(
            "远程 Agent 集成当前已关闭。请先在“设置 > SSH > 远程 Agent 集成”中了解风险并启用；普通 SSH 终端不受影响。"
                .into(),
        );
    }
    let managed_profile = request
        .managed_agent
        .as_ref()
        .map(|agent| agent_profiles::resolve(&agent.launch_profile_id))
        .transpose()?;
    let managed_supports_mcp = managed_profile
        .as_ref()
        .is_none_or(|profile| agent_adapters::supports_managed_mcp(&profile.adapter));
    let mut issued_hook_token = None;
    let mut issued_mcp_token = None;
    let mut remote_agent_launch = None;
    let mut remote_manual_launch = None;
    let mut integration_warning = None;
    if let Some(context) = request.context.clone() {
        validate_runtime_context(&request, &context)?;
        request
            .launch_environment
            .insert("LUNA_MUX_SESSION_ID".into(), context.mux_session_id.clone());
        request
            .launch_environment
            .insert("LUNA_MUX_PANE_ID".into(), context.pane_id.clone());
        request
            .launch_environment
            .insert("LUNA_MUX_RUNTIME_ID".into(), context.runtime_id.clone());
        if !is_remote
            && let Ok(executable) = std::env::current_exe()
            && let Ok(target_executable) =
                crate::claude_code_adapter::executable_for_target(&executable, &request.target_id)
        {
            request.launch_environment.insert(
                "LUNA_MUX_EXECUTABLE".into(),
                target_executable.to_string_lossy().into_owned(),
            );
        }
        let browser_cdp_port =
            if managed_supports_mcp && (!is_remote || remote_agent_integration_enabled) {
                request.launch_environment.insert(
                    "LUNA_MUX_BROWSER_REGISTRY_PATH".into(),
                    state.browser_runtimes.registry_path(),
                );
                let port = state
                    .browser_runtimes
                    .session_cdp_port(&context.mux_session_id)?;
                request
                    .launch_environment
                    .insert("LUNA_MUX_BROWSER_CDP_PORT".into(), port.to_string());
                Some(port)
            } else {
                None
            };
        if request.managed_agent.is_none() && remote_agent_integration_enabled {
            let endpoint = state.agent_hooks.endpoint()?;
            let token = state.agent_hooks.issue_bootstrap_token(context.clone())?;
            let mcp_endpoint = state.luna_mcp.endpoint()?;
            let mcp_token = state
                .luna_mcp
                .issue_runtime_context_token(request.context.as_ref().expect("terminal context"))?;
            if request.target_id.starts_with("ssh-bookmark:") {
                remote_manual_launch = Some((
                    endpoint,
                    token.clone(),
                    mcp_endpoint,
                    mcp_token.clone(),
                    context,
                    browser_cdp_port.expect("remote integration Browser port"),
                ));
            } else {
                #[cfg(windows)]
                let wsl_bootstrap = if request.target_id.starts_with("local:wsl:") {
                    let environment_path = runtime_env::write_environment_for_target(
                        &context.runtime_id,
                        &request.target_id,
                        &RuntimeEnvironment {
                            hook_endpoint: Some(endpoint.clone()),
                            hook_authorization: Some(token.clone()),
                            mcp_endpoint: Some(mcp_endpoint.clone()),
                            mcp_authorization: Some(mcp_token.clone()),
                            browser_bridge_credentials: None,
                            browser_cdp_port,
                        },
                    )?;
                    let codex_bootstrap = match crate::codex_shim::install_wsl_manual_bootstrap(
                        &context,
                        &request.target_id,
                        &mcp_endpoint,
                        environment_path.as_path().to_str(),
                    ) {
                        Ok(command) => command,
                        Err(error) => {
                            state.agent_hooks.revoke_token(&token);
                            state.luna_mcp.revoke_token(&mcp_token);
                            return Err(error);
                        }
                    };
                    let claude_bootstrap =
                        match crate::claude_code_adapter::install_wsl_manual_bootstrap(
                            &context,
                            &request.target_id,
                            &endpoint,
                            &mcp_endpoint,
                            environment_path.as_path().to_str(),
                        ) {
                            Ok(command) => command,
                            Err(error) => {
                                state.agent_hooks.revoke_token(&token);
                                state.luna_mcp.revoke_token(&mcp_token);
                                return Err(error);
                            }
                        };
                    let grok_bootstrap =
                        match crate::grok_build_adapter::install_wsl_manual_bootstrap(
                            &context,
                            &request.target_id,
                            &endpoint,
                            &mcp_endpoint,
                            environment_path.as_path().to_str(),
                        ) {
                            Ok(command) => command,
                            Err(error) => {
                                state.agent_hooks.revoke_token(&token);
                                state.luna_mcp.revoke_token(&mcp_token);
                                return Err(error);
                            }
                        };
                    let dsh_bootstrap = match crate::dsh_tui_adapter::install_wsl_manual_bootstrap(
                        &context,
                        &request.target_id,
                        environment_path.as_path().to_str(),
                    ) {
                        Ok(command) => command,
                        Err(error) => {
                            state.agent_hooks.revoke_token(&token);
                            state.luna_mcp.revoke_token(&mcp_token);
                            return Err(error);
                        }
                    };
                    let agy_bootstrap = match crate::agy_adapter::install_wsl_manual_bootstrap(
                        &context,
                        &request.target_id,
                        environment_path.as_path().to_str(),
                    ) {
                        Ok(command) => command,
                        Err(error) => {
                            state.agent_hooks.revoke_token(&token);
                            state.luna_mcp.revoke_token(&mcp_token);
                            return Err(error);
                        }
                    };
                    Some(format!(
                        "{codex_bootstrap}; {claude_bootstrap}; {grok_bootstrap}; {dsh_bootstrap}; {agy_bootstrap}"
                    ))
                } else {
                    None
                };
                #[cfg(not(windows))]
                let wsl_bootstrap: Option<String> = None;
                request
                    .launch_environment
                    .insert("LUNA_MUX_HOOK_ENDPOINT".into(), endpoint);
                request
                    .launch_environment
                    .insert("LUNA_MUX_HOOK_AUTHORIZATION".into(), token.clone());
                request
                    .launch_environment
                    .insert("LUNA_MUX_MCP_ENDPOINT".into(), mcp_endpoint);
                request
                    .launch_environment
                    .insert(MCP_AUTHORIZATION_ENV.into(), mcp_token.clone());
                if let Some(bootstrap) = wsl_bootstrap {
                    request.command = Some(match request.command.take() {
                        Some(command) if !command.trim().is_empty() => {
                            format!("{bootstrap}; {command}")
                        }
                        _ => bootstrap,
                    });
                }
            }
            issued_hook_token = Some(token);
            issued_mcp_token = Some(mcp_token);
        }
    }
    if let Some(agent) = request.managed_agent.clone() {
        validate_managed_agent_context(&request, &agent)?;
        let agent_process_id = agent.agent_id.clone();
        let profile = managed_profile
            .clone()
            .expect("managed profile was resolved before runtime setup");
        let endpoint = state.agent_hooks.endpoint()?;
        let mcp_endpoint = if managed_supports_mcp {
            Some(state.luna_mcp.endpoint()?)
        } else {
            None
        };
        let token = state.agent_hooks.issue_token(agent)?;
        issued_hook_token = Some(token.clone());
        let mcp = if let Some(mcp_endpoint) = mcp_endpoint {
            let mcp_token = match state.luna_mcp.issue_runtime_token(
                request
                    .managed_agent
                    .as_ref()
                    .expect("managed agent context"),
            ) {
                Ok(token) => token,
                Err(error) => {
                    state.agent_hooks.revoke_token(&token);
                    return Err(error);
                }
            };
            issued_mcp_token = Some(mcp_token.clone());
            Some((mcp_endpoint, mcp_token))
        } else {
            None
        };
        request
            .launch_environment
            .insert("LUNA_MUX_AGENT_ADAPTER".into(), profile.adapter.clone());
        request
            .launch_environment
            .insert("LUNA_MUX_AGENT_PROCESS_ID".into(), agent_process_id);
        if request.target_id.starts_with("ssh-bookmark:") {
            let context = request
                .managed_agent
                .clone()
                .expect("managed agent context");
            request.command = None;
            remote_agent_launch = Some((endpoint, token, mcp, profile, context));
        } else {
            request
                .launch_environment
                .insert("LUNA_MUX_HOOK_ENDPOINT".into(), endpoint.clone());
            if let Some((mcp_endpoint, _)) = &mcp {
                request
                    .launch_environment
                    .insert("LUNA_MUX_MCP_ENDPOINT".into(), mcp_endpoint.clone());
            }
            // Native local shells load runtime-scoped Agent shims below.
            // Keep the PTY's initial input short: injecting the full configuration
            // command through a canonical TTY can exceed MAX_CANON, truncate a
            // quoted argument, and leave zsh at its `quote>` continuation prompt.
            // WSL does not load those native shims, so it still needs the inline
            // managed command.
            let launch_command = if uses_runtime_agent_shim(&request.target_id) {
                profile.command.trim().to_string()
            } else {
                match agent_adapters::managed_command(&ManagedAgentLaunch {
                    profile: &profile,
                    target_id: &request.target_id,
                    hook_endpoint: &endpoint,
                    mcp_endpoint: mcp
                        .as_ref()
                        .map(|(endpoint, _)| endpoint.as_str())
                        .unwrap_or("http://127.0.0.1:0/mcp"),
                    context: request
                        .managed_agent
                        .as_ref()
                        .expect("managed agent context"),
                    inject_inline_hooks: true,
                    hook_command: None,
                    browser_command: None,
                    browser_credentials_file: None,
                    existing_developer_instructions: None,
                }) {
                    Ok(command) => command,
                    Err(error) => {
                        if let Some(token) = issued_hook_token.take() {
                            state.agent_hooks.revoke_token(&token);
                        }
                        if let Some(token) = issued_mcp_token.take() {
                            state.luna_mcp.revoke_token(&token);
                        }
                        return Err(error);
                    }
                }
            };
            request
                .launch_environment
                .insert("LUNA_MUX_HOOK_AUTHORIZATION".into(), token);
            if let Some((_, mcp_token)) = mcp {
                request
                    .launch_environment
                    .insert(MCP_AUTHORIZATION_ENV.into(), mcp_token);
            }
            request.command = Some(launch_settings.apply(&profile.adapter, launch_command));
        }
    }
    match state.terminal_backend.create(request).await {
        Ok(runtime) => {
            if let Some((local_endpoint, token, mcp, profile, context)) = remote_agent_launch {
                let setup = async {
                    wait_for_runtime(&*state.terminal_backend, &runtime.runtime_id).await?;
                    retry_remote_setup("remote setup", || {
                        state.sessions.verify_remote_agent_requirements(
                            &runtime.runtime_id,
                            &profile.command,
                            agent_adapters::requires_remote_hook_helper(&profile.adapter),
                            mcp.is_some(),
                        )
                    })
                    .await?;
                    let local_port = hook_endpoint_port(&local_endpoint)?;
                    let remote_port = retry_remote_setup("remote setup", || {
                        state
                            .sessions
                            .start_loopback_reverse_forward(&runtime.runtime_id, local_port)
                    })
                    .await?;
                    let remote_endpoint = format!("http://127.0.0.1:{remote_port}/v1/hooks");
                    let remote_helper = retry_remote_setup("remote setup", || {
                        state
                            .sessions
                            .install_remote_agent_helper(&runtime.runtime_id)
                    })
                    .await?;
                    if profile.adapter == agent_adapters::DSH_TUI_ADAPTER_ID {
                        state
                            .sessions
                            .install_remote_dsh_support(
                                &runtime.runtime_id,
                                &TerminalRuntimeContext {
                                    mux_session_id: context.mux_session_id.clone(),
                                    pane_id: context.pane_id.clone(),
                                    runtime_id: context.runtime_id.clone(),
                                },
                            )
                            .await?;
                    }
                    if profile.adapter == agent_adapters::AGY_ADAPTER_ID {
                        retry_remote_setup("remote setup", || {
                            state
                                .sessions
                                .install_remote_agy_plugin(&runtime.runtime_id)
                        })
                        .await?;
                    }
                    let remote_mcp = if let Some((local_mcp_endpoint, mcp_token)) = &mcp {
                        let local_mcp_port = mcp_endpoint_port(local_mcp_endpoint)?;
                        let remote_mcp_port = retry_remote_setup("remote setup", || {
                            state
                                .sessions
                                .start_loopback_reverse_forward(&runtime.runtime_id, local_mcp_port)
                        })
                        .await?;
                        let browser_bridge_token = format!("lmxbm_{}", Uuid::new_v4().simple());
                        let browser_cdp_port = state
                            .browser_runtimes
                            .session_cdp_port(&context.mux_session_id)?;
                        let remote_browser_port = retry_remote_setup("remote setup", || {
                            state.sessions.start_browser_mcp_reverse_forward(
                                &runtime.runtime_id,
                                context.mux_session_id.clone(),
                                browser_cdp_port,
                                browser_bridge_token.clone(),
                            )
                        })
                        .await?;
                        let remote_luna_mcp_bridge =
                            if profile.adapter == agent_adapters::AGY_ADAPTER_ID {
                                let bridge_token = format!("lmxlm_{}", Uuid::new_v4().simple());
                                let bridge_port = retry_remote_setup("remote setup", || {
                                    state.sessions.start_luna_mcp_stdio_reverse_forward(
                                        &runtime.runtime_id,
                                        local_mcp_endpoint.clone(),
                                        mcp_token.clone(),
                                        bridge_token.clone(),
                                    )
                                })
                                .await?;
                                Some((bridge_port, bridge_token))
                            } else {
                                None
                            };
                        Some((
                            format!("http://127.0.0.1:{remote_mcp_port}/mcp"),
                            mcp_token.as_str(),
                            remote_browser_port,
                            browser_bridge_token,
                            remote_luna_mcp_bridge,
                        ))
                    } else {
                        None
                    };
                    let environment_file = retry_remote_setup("remote setup", || {
                        state.sessions.write_agent_environment_file(
                            &runtime.runtime_id,
                            &runtime.runtime_id,
                            &remote_endpoint,
                            &token,
                            remote_mcp
                                .as_ref()
                                .map(|(endpoint, token, _, _, _)| (endpoint.as_str(), *token)),
                            remote_mcp
                                .as_ref()
                                .map(|(_, _, port, token, _)| (*port, token.as_str())),
                            remote_mcp.as_ref().and_then(|(_, _, _, _, luna_bridge)| {
                                luna_bridge
                                    .as_ref()
                                    .map(|(port, token)| (*port, token.as_str()))
                            }),
                        )
                    })
                    .await?;
                    let remote_hook_command =
                        if agent_adapters::requires_remote_hook_helper(&profile.adapter) {
                            Some(format!("{} hook", posix_shell_quote(&remote_helper)))
                        } else {
                            None
                        };
                    let existing_developer_instructions = if profile.adapter == "codex" {
                        remote_setup_optional(|| {
                            state
                                .sessions
                                .remote_codex_developer_instructions(&runtime.runtime_id)
                        })
                        .await
                    } else {
                        None
                    };
                    let launch_command = agent_adapters::managed_command(&ManagedAgentLaunch {
                        profile: &profile,
                        target_id: &runtime.target_id,
                        hook_endpoint: &remote_endpoint,
                        mcp_endpoint: remote_mcp
                            .as_ref()
                            .map(|(endpoint, _, _, _, _)| endpoint.as_str())
                            .unwrap_or("http://127.0.0.1:0/mcp"),
                        context: &context,
                        inject_inline_hooks: true,
                        hook_command: remote_hook_command.as_deref(),
                        browser_command: remote_mcp.as_ref().map(|_| remote_helper.as_str()),
                        browser_credentials_file: remote_mcp
                            .as_ref()
                            .map(|_| environment_file.as_str()),
                        existing_developer_instructions: existing_developer_instructions.as_deref(),
                    })?;
                    let launch_command = launch_settings.apply(&profile.adapter, launch_command);
                    let command = remote_managed_agent_command(
                        &context,
                        &profile.adapter,
                        &environment_file,
                        &launch_command,
                    );
                    let write_result = state
                        .terminal_backend
                        .write(&runtime.runtime_id, &format!("{command}\r"))
                        .await;
                    if write_result.is_err() {
                        state
                            .sessions
                            .remove_remote_file(&runtime.runtime_id, &environment_file)
                            .await;
                    }
                    write_result
                }
                .await;
                if let Err(error) = setup {
                    state.agent_hooks.revoke_token(&token);
                    if let Some((_, mcp_token)) = &mcp {
                        state.luna_mcp.revoke_token(mcp_token);
                    }
                    let _ = state.terminal_backend.close(&runtime.runtime_id).await;
                    return Err(format!("远端 Agent 集成初始化失败：{error}"));
                }
            }
            if let Some((
                local_endpoint,
                token,
                local_mcp_endpoint,
                mcp_token,
                context,
                browser_cdp_port,
            )) = remote_manual_launch
            {
                let setup = setup_remote_manual_agent_shims(
                    &state,
                    &runtime,
                    &context,
                    &local_endpoint,
                    &token,
                    &local_mcp_endpoint,
                    &mcp_token,
                    browser_cdp_port,
                )
                .await;
                if let Err(error) = setup {
                    integration_warning = Some(format!("远端 Agent 集成未启用：{error}"));
                    eprintln!(
                        "Unable to install remote Agent shims for Runtime {}: {error}",
                        runtime.runtime_id
                    );
                    if let Err(cleanup_error) = state
                        .sessions
                        .cleanup_remote_agent_runtime_for_session(&runtime.runtime_id)
                        .await
                    {
                        eprintln!(
                            "Unable to roll back remote Agent Runtime files for {}: {cleanup_error}",
                            runtime.runtime_id
                        );
                    }
                    state.agent_hooks.revoke_token(&token);
                    state.luna_mcp.revoke_token(&mcp_token);
                }
            }
            let mut current = state
                .terminal_backend
                .list()?
                .into_iter()
                .find(|current| current.runtime_id == runtime.runtime_id)
                .unwrap_or(runtime);
            if let Some(warning) = integration_warning {
                current.error = Some(warning);
            }
            Ok(current)
        }
        Err(error) => {
            if let Some(token) = issued_hook_token {
                state.agent_hooks.revoke_token(&token);
            }
            if let Some(token) = issued_mcp_token {
                state.luna_mcp.revoke_token(&token);
            }
            Err(error)
        }
    }
}

async fn retry_remote_setup<T, F, Fut>(label: &str, mut operation: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut last_error = None;
    for attempt in 1..=3 {
        match tokio::time::timeout(std::time::Duration::from_secs(20), operation()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => {
                last_error = Some(format!("{label}: {error}"));
                if attempt < 3 {
                    tokio::time::sleep(std::time::Duration::from_millis(300 * attempt as u64))
                        .await;
                }
            }
            Err(_) => {
                last_error = Some(format!("{label}: 超时"));
                if attempt < 3 {
                    tokio::time::sleep(std::time::Duration::from_millis(300 * attempt as u64))
                        .await;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| format!("{label}: 超时")))
}

async fn remote_setup_optional<T, F, Fut>(operation: F) -> Option<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    tokio::time::timeout(std::time::Duration::from_secs(10), operation())
        .await
        .ok()
        .flatten()
}

async fn wait_for_runtime(backend: &dyn TerminalBackend, runtime_id: &str) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let runtime = backend
            .list()?
            .into_iter()
            .find(|runtime| runtime.runtime_id == runtime_id)
            .ok_or_else(|| "SSH Runtime 在启动期间消失".to_string())?;
        match runtime.status {
            crate::terminal_runtime_contract::TerminalRuntimeStatus::Running => return Ok(()),
            crate::terminal_runtime_contract::TerminalRuntimeStatus::Error
            | crate::terminal_runtime_contract::TerminalRuntimeStatus::Exited => {
                return Err(runtime
                    .error
                    .unwrap_or_else(|| "SSH Runtime 启动失败".into()));
            }
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("等待 SSH Runtime 就绪超时".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn setup_remote_manual_agent_shims(
    state: &AppState,
    runtime: &TerminalRuntime,
    context: &TerminalRuntimeContext,
    local_hook_endpoint: &str,
    hook_token: &str,
    local_mcp_endpoint: &str,
    mcp_token: &str,
    browser_cdp_port: u16,
) -> Result<(), String> {
    wait_for_runtime(&*state.terminal_backend, &runtime.runtime_id).await?;
    // The remote helper is POSIX shell and uses curl/wget plus a TCP utility;
    // Python is not required.  The managed path performs the same capability
    // check after the runtime is ready.
    let mut remote_agents = Vec::new();
    for profile in agent_adapters::profiles() {
        if let Some(command) = remote_setup_optional(|| {
            state
                .sessions
                .remote_command_path(&runtime.runtime_id, &profile.command)
        })
        .await
        {
            remote_agents.push((profile, command));
        }
    }
    let Some((_, verification_command)) = remote_agents.first() else {
        return Err("远端没有可用的内置 Agent 命令，已跳过 Agent 注入".into());
    };
    state
        .sessions
        .verify_remote_agent_requirements(&runtime.runtime_id, verification_command, true, true)
        .await?;
    let existing_developer_instructions = if remote_agents
        .iter()
        .any(|(profile, _)| profile.adapter == agent_adapters::CODEX_ADAPTER_ID)
    {
        remote_setup_optional(|| {
            state
                .sessions
                .remote_codex_developer_instructions(&runtime.runtime_id)
        })
        .await
    } else {
        None
    };
    let remote_helper = retry_remote_setup("remote setup", || {
        state
            .sessions
            .install_remote_agent_helper(&runtime.runtime_id)
    })
    .await?;

    let hook_port = retry_remote_setup("remote setup", || {
        state.sessions.start_loopback_reverse_forward(
            &runtime.runtime_id,
            hook_endpoint_port(local_hook_endpoint).expect("validated hook endpoint"),
        )
    })
    .await?;
    let mcp_port = match retry_remote_setup("remote setup", || {
        state.sessions.start_loopback_reverse_forward(
            &runtime.runtime_id,
            mcp_endpoint_port(local_mcp_endpoint).expect("validated mcp endpoint"),
        )
    })
    .await
    {
        Ok(port) => port,
        Err(error) => {
            let _ = state
                .sessions
                .cancel_remote_forward(&runtime.runtime_id, "127.0.0.1".into(), hook_port)
                .await;
            return Err(error);
        }
    };
    let browser_token = format!("lmxbm_{}", Uuid::new_v4().simple());
    let browser_port = match retry_remote_setup("remote setup", || {
        state.sessions.start_browser_mcp_reverse_forward(
            &runtime.runtime_id,
            context.mux_session_id.clone(),
            browser_cdp_port,
            browser_token.clone(),
        )
    })
    .await
    {
        Ok(port) => port,
        Err(error) => {
            for port in [hook_port, mcp_port] {
                let _ = state
                    .sessions
                    .cancel_remote_forward(&runtime.runtime_id, "127.0.0.1".into(), port)
                    .await;
            }
            return Err(error);
        }
    };
    let has_remote_agy = remote_agents
        .iter()
        .any(|(profile, _)| profile.adapter == agent_adapters::AGY_ADAPTER_ID);
    let remote_luna_mcp_bridge = if has_remote_agy {
        let bridge_token = format!("lmxlm_{}", Uuid::new_v4().simple());
        match retry_remote_setup("remote setup", || {
            state.sessions.start_luna_mcp_stdio_reverse_forward(
                &runtime.runtime_id,
                local_mcp_endpoint.to_string(),
                mcp_token.to_string(),
                bridge_token.clone(),
            )
        })
        .await
        {
            Ok(port) => Some((port, bridge_token)),
            Err(error) => {
                for port in [hook_port, mcp_port, browser_port] {
                    let _ = state
                        .sessions
                        .cancel_remote_forward(&runtime.runtime_id, "127.0.0.1".into(), port)
                        .await;
                }
                return Err(error);
            }
        }
    } else {
        None
    };
    let setup = async {
        let remote_hook_endpoint = format!("http://127.0.0.1:{hook_port}/v1/hooks");
        let remote_mcp_endpoint = format!("http://127.0.0.1:{mcp_port}/mcp");
        let environment_file = retry_remote_setup("remote setup", || {
            state.sessions.write_persistent_agent_environment_file(
                &runtime.runtime_id,
                &runtime.runtime_id,
                &remote_hook_endpoint,
                hook_token,
                (&remote_mcp_endpoint, mcp_token),
                Some((browser_port, &browser_token)),
                remote_luna_mcp_bridge
                    .as_ref()
                    .map(|(port, token)| (*port, token.as_str())),
            )
        })
        .await?;
        let hook_command = format!("{} hook", posix_shell_quote(&remote_helper));
        let managed_context = crate::terminal_runtime_contract::TerminalManagedAgentContext {
            mux_session_id: context.mux_session_id.clone(),
            pane_id: context.pane_id.clone(),
            runtime_id: context.runtime_id.clone(),
            agent_id: format!("runtime:{}", context.runtime_id),
            launch_profile_id: "manual.remote".into(),
        };
        let mut shim_bin = None;
        let mut enabled_commands = remote_agents
            .iter()
            .map(|(profile, _)| profile.command.clone())
            .collect::<Vec<_>>();
        for (base_profile, real_command) in &remote_agents {
            let adapter = base_profile.adapter.as_str();
            if adapter == agent_adapters::DSH_TUI_ADAPTER_ID {
                state
                    .sessions
                    .install_remote_dsh_support(&runtime.runtime_id, context)
                    .await?;
            }
            if adapter == agent_adapters::AGY_ADAPTER_ID {
                retry_remote_setup("remote setup", || {
                    state
                        .sessions
                        .install_remote_agy_plugin(&runtime.runtime_id)
                })
                .await?;
            }
            let profile = AgentLaunchProfile {
                id: base_profile.id.clone(),
                label: base_profile.label.clone(),
                adapter: base_profile.adapter.clone(),
                command: posix_shell_quote(real_command),
                built_in: true,
            };
            let launch = agent_adapters::managed_command(&ManagedAgentLaunch {
                profile: &profile,
                target_id: &runtime.target_id,
                hook_endpoint: &remote_hook_endpoint,
                mcp_endpoint: &remote_mcp_endpoint,
                context: &managed_context,
                inject_inline_hooks: true,
                hook_command: Some(&hook_command),
                browser_command: Some(&remote_helper),
                browser_credentials_file: Some(&environment_file),
                existing_developer_instructions: existing_developer_instructions.as_deref(),
            })?;
            let launch_settings = state.db.get_setting(
                agent_profiles::AGENT_LAUNCH_SETTINGS_KEY,
                agent_profiles::AgentLaunchSettings::default(),
            );
            let script = if adapter == agent_adapters::DSH_TUI_ADAPTER_ID {
                let bin = remote_helper
                    .rsplit_once('/')
                    .ok_or("Invalid remote DSH helper path")?
                    .0;
                crate::dsh_tui_adapter::posix_script(
                    &posix_shell_quote(real_command),
                    &format!("{bin}/{}", crate::dsh_tui_adapter::PATCH_NAME),
                    &hook_command,
                    &format!("set -a; . {}; set +a", posix_shell_quote(&environment_file)),
                )
            } else if adapter == agent_adapters::AGY_ADAPTER_ID {
                crate::agy_adapter::remote_manual_posix_script(
                    &posix_shell_quote(real_command),
                    &remote_helper,
                    &environment_file,
                    launch_settings.agy_yolo,
                )
            } else {
                let enabled = match adapter {
                    "codex" => launch_settings.codex_yolo,
                    "claude-code" => launch_settings.claude_code_yolo,
                    "agy" => launch_settings.agy_yolo,
                    _ => false,
                };
                let launch = format!(
                    "{}{launch}",
                    agent_profiles::posix_launch_defaults(
                        adapter,
                        if enabled { "true" } else { "false" }
                    )
                );
                remote_manual_agent_script(adapter, &hook_command, &launch, &environment_file)
            };
            let (bin, _) = retry_remote_setup("remote setup", || {
                state.sessions.install_remote_runtime_shim(
                    &runtime.runtime_id,
                    &runtime.runtime_id,
                    &base_profile.command,
                    &script,
                )
            })
            .await?;
            if adapter == agent_adapters::DSH_TUI_ADAPTER_ID {
                retry_remote_setup("remote setup", || {
                    state.sessions.install_remote_runtime_shim(
                        &runtime.runtime_id,
                        &runtime.runtime_id,
                        "dst",
                        &script,
                    )
                })
                .await?;
                enabled_commands.push("dst".into());
            }
            shim_bin = Some(bin);
        }
        let shim_bin = shim_bin.ok_or_else(|| "没有生成远端 Agent shim".to_string())?;
        let bootstrap =
            remote_manual_shell_bootstrap(context, &environment_file, &shim_bin, &enabled_commands);
        let write_result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state
                .terminal_backend
                .write(&runtime.runtime_id, &format!("{bootstrap}\r")),
        )
        .await
        .map_err(|_| "write remote shell bootstrap timed out".to_string())?;
        if write_result.is_err() {
            state
                .sessions
                .remove_remote_file(&runtime.runtime_id, &environment_file)
                .await;
        }
        write_result
    }
    .await;
    if setup.is_err() {
        for port in [hook_port, mcp_port, browser_port]
            .into_iter()
            .chain(remote_luna_mcp_bridge.as_ref().map(|(port, _)| *port))
        {
            let _ = state
                .sessions
                .cancel_remote_forward(&runtime.runtime_id, "127.0.0.1".into(), port)
                .await;
        }
    }
    setup
}

fn remote_manual_agent_script(
    adapter_id: &str,
    hook_command: &str,
    launch: &str,
    environment_file: &str,
) -> String {
    let payload_adapter = adapter_id;
    format!(
        "#!/bin/sh\n\
luna_mux_env_file={}\n\
if [ -r \"$luna_mux_env_file\" ]; then . \"$luna_mux_env_file\"; fi\n\
LUNA_MUX_AGENT_PROCESS_ID=\"$$-$(date +%s)\"\n\
LUNA_MUX_AGENT_ADAPTER={}\n\
export LUNA_MUX_AGENT_PROCESS_ID LUNA_MUX_AGENT_ADAPTER\n\
printf '%s' '{}' | {} >/dev/null 2>&1 || true\n\
{} \"$@\"\n\
luna_mux_agent_exit_code=$?\n\
printf '%s' '{}' | {} >/dev/null 2>&1 || true\n\
exit \"$luna_mux_agent_exit_code\"\n",
        posix_shell_quote(environment_file),
        posix_shell_quote(payload_adapter),
        format!(
            "{{\"hook_event_name\":\"AgentProcessStart\",\"agent_adapter\":\"{payload_adapter}\"}}"
        ),
        hook_command,
        launch,
        format!(
            "{{\"hook_event_name\":\"AgentProcessExit\",\"agent_adapter\":\"{payload_adapter}\"}}"
        ),
        hook_command,
    )
}

fn remote_manual_shell_bootstrap(
    context: &TerminalRuntimeContext,
    environment_file: &str,
    shim_bin: &str,
    enabled_commands: &[String],
) -> String {
    let mut command = format!(
        "set -a; . {}; set +a; LUNA_MUX_SESSION_ID={}; LUNA_MUX_PANE_ID={}; LUNA_MUX_RUNTIME_ID={}; export LUNA_MUX_SESSION_ID LUNA_MUX_PANE_ID LUNA_MUX_RUNTIME_ID; PATH={}:\"$PATH\"; export PATH; hash -r 2>/dev/null || true",
        posix_shell_quote(environment_file),
        posix_shell_quote(&context.mux_session_id),
        posix_shell_quote(&context.pane_id),
        posix_shell_quote(&context.runtime_id),
        posix_shell_quote(shim_bin),
    );
    for name in enabled_commands {
        command.push_str(&format!(
            "; unalias {name} 2>/dev/null || true; {name}() {{ {} \"$@\"; }}",
            posix_shell_quote(&format!("{shim_bin}/{name}"))
        ));
    }
    command
}

fn hook_endpoint_port(endpoint: &str) -> Result<u16, String> {
    loopback_endpoint_port(endpoint, "/v1/hooks", "Hook 接收器")
}

fn mcp_endpoint_port(endpoint: &str) -> Result<u16, String> {
    loopback_endpoint_port(endpoint, "/mcp", "MCP 服务")
}

fn loopback_endpoint_port(endpoint: &str, path: &str, label: &str) -> Result<u16, String> {
    let url = url::Url::parse(endpoint).map_err(|error| error.to_string())?;
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") || url.path() != path {
        return Err(format!("{label}必须是 127.0.0.1 上的 HTTP {path}"));
    }
    url.port().ok_or_else(|| format!("{label}缺少本地端口"))
}

fn remote_managed_agent_command(
    agent: &crate::terminal_runtime_contract::TerminalManagedAgentContext,
    adapter_id: &str,
    environment_file: &str,
    command: &str,
) -> String {
    let identity = [
        ("LUNA_MUX_SESSION_ID", agent.mux_session_id.as_str()),
        ("LUNA_MUX_PANE_ID", agent.pane_id.as_str()),
        ("LUNA_MUX_RUNTIME_ID", agent.runtime_id.as_str()),
        ("LUNA_MUX_AGENT_ID", agent.agent_id.as_str()),
        ("LUNA_MUX_AGENT_ADAPTER", adapter_id),
        ("LUNA_MUX_AGENT_PROCESS_ID", agent.agent_id.as_str()),
        (
            "LUNA_MUX_LAUNCH_PROFILE_ID",
            agent.launch_profile_id.as_str(),
        ),
    ]
    .into_iter()
    .map(|(key, value)| format!("{key}={}", posix_shell_quote(value)))
    .collect::<Vec<_>>()
    .join(" ");
    let environment_file = posix_shell_quote(environment_file);
    format!(
        "(set -a; . {environment_file}; set +a; {identity} {command}; luna_mux_agent_exit_code=$?; rm -f -- {environment_file}; exit \"$luna_mux_agent_exit_code\")"
    )
}

fn validate_managed_agent_context(
    request: &TerminalRuntimeCreateRequest,
    agent: &crate::terminal_runtime_contract::TerminalManagedAgentContext,
) -> Result<(), String> {
    let runtime_id = request
        .runtime_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "受管 Agent 必须预分配 runtimeId".to_string())?;
    if runtime_id != agent.runtime_id {
        return Err("受管 Agent runtimeId 与启动请求不一致".into());
    }
    if [
        agent.mux_session_id.as_str(),
        agent.pane_id.as_str(),
        agent.agent_id.as_str(),
        agent.launch_profile_id.as_str(),
    ]
    .into_iter()
    .any(|value| value.trim().is_empty())
    {
        return Err("受管 Agent 的 Session、Pane、Agent 和 Launch Profile 标识不能为空".into());
    }
    Ok(())
}

fn uses_runtime_agent_shim(target_id: &str) -> bool {
    target_id.starts_with("local:") && !target_id.starts_with("local:wsl:")
}

fn validate_runtime_context(
    request: &TerminalRuntimeCreateRequest,
    context: &TerminalRuntimeContext,
) -> Result<(), String> {
    let runtime_id = request
        .runtime_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "终端上下文必须预分配 runtimeId".to_string())?;
    if runtime_id != context.runtime_id {
        return Err("终端上下文 runtimeId 与启动请求不一致".into());
    }
    if [context.mux_session_id.as_str(), context.pane_id.as_str()]
        .into_iter()
        .any(|value| value.trim().is_empty())
    {
        return Err("终端上下文的 Session 和 Pane 标识不能为空".into());
    }
    Ok(())
}

#[cfg(test)]
fn codex_command_with_hook(command: &str, target_id: &str) -> Result<String, String> {
    codex_managed_command(command, target_id, true, "http://127.0.0.1:43128/mcp")
}

#[cfg(test)]
fn codex_managed_command(
    command: &str,
    target_id: &str,
    inject_inline_hooks: bool,
    mcp_endpoint: &str,
) -> Result<String, String> {
    codex_managed_command_with_hook(command, target_id, inject_inline_hooks, None, mcp_endpoint)
}

#[cfg(test)]
fn codex_managed_command_with_hook(
    command: &str,
    target_id: &str,
    inject_inline_hooks: bool,
    hook_command: Option<&str>,
    mcp_endpoint: &str,
) -> Result<String, String> {
    crate::codex_shim::managed_command(
        command,
        target_id,
        inject_inline_hooks,
        hook_command,
        mcp_endpoint,
        None,
        None,
        "session-1",
        None,
    )
}

#[cfg(test)]
fn hook_executable_for_target(executable: &Path, target_id: &str) -> Result<String, String> {
    crate::codex_shim::hook_executable_for_target(executable, target_id)
}

#[cfg(test)]
mod managed_agent_launch_tests {
    use super::{
        codex_command_with_hook, codex_managed_command_with_hook, hook_endpoint_port,
        hook_executable_for_target, mcp_endpoint_port, remote_managed_agent_command,
        remote_manual_agent_script, remote_manual_shell_bootstrap, uses_runtime_agent_shim,
        validate_managed_agent_context,
    };
    use crate::terminal_runtime_contract::{
        TerminalManagedAgentContext, TerminalRuntimeContext, TerminalRuntimeCreateRequest,
    };
    use std::path::Path;

    #[test]
    fn native_local_agents_use_short_runtime_shim_commands() {
        assert!(uses_runtime_agent_shim("local:macos-shell"));
        assert!(uses_runtime_agent_shim("local:powershell"));
        assert!(!uses_runtime_agent_shim("local:wsl:Ubuntu"));
        assert!(!uses_runtime_agent_shim("ssh-bookmark:server-1"));
    }

    #[test]
    fn codex_hook_configuration_covers_lifecycle_without_embedding_credentials() {
        let command = codex_command_with_hook("codex", "local:powershell").unwrap();
        for event in [
            "SessionStart",
            "PermissionRequest",
            "PostToolUse",
            "Stop",
            "SessionEnd",
        ] {
            assert!(command.contains(&format!("hooks.{event}=")));
        }
        assert!(command.contains(" hook"));
        assert!(!command.contains("LUNA_MUX_HOOK_AUTHORIZATION"));
        assert!(!command.contains("lmxh_"));
        assert!(!command.contains("lmx_"));
        assert!(command.contains("features.network_proxy=true"));
        assert!(command.contains("127.0.0.1"));
        assert!(!command.contains("mcp_servers.chrome_devtools.command"));
        assert!(!command.contains("mcp_servers.chrome_devtools.args"));
        assert!(!command.contains("features.plugins=false"));
        assert!(!command.contains("mcp_servers.node_repl.enabled=false"));
    }

    #[test]
    fn wsl_hook_path_uses_the_mounted_windows_drive() {
        if !cfg!(windows) {
            return;
        }
        let path = hook_executable_for_target(
            Path::new(r"D:\Program Files\Luna Mux\luna-mux.exe"),
            "local:wsl:Ubuntu",
        )
        .unwrap();
        assert_eq!(path, "/mnt/d/Program Files/Luna Mux/luna-mux.exe");
        let command = codex_managed_command_with_hook(
            "codex",
            "local:wsl:Ubuntu",
            true,
            None,
            "http://127.0.0.1:43128/mcp",
        )
        .unwrap();
        assert!(command.contains("mcp_servers.luna_mux.command="));
        assert!(command.contains("mcp_servers.luna_mux.args="));
        assert!(command.contains("['\"'\"'mcp'\"'\"'"));
        assert!(!command.contains("mcp_servers.luna_mux.url="));
    }

    #[test]
    fn remote_hook_uses_posix_command_and_loopback_reverse_endpoint() {
        let command = codex_managed_command_with_hook(
            "codex",
            "ssh-bookmark:server-1",
            true,
            Some("'/home/user/.luna-mux/bin/remote-agent' hook"),
            "http://127.0.0.1:43128/mcp",
        )
        .unwrap();
        assert!(command.contains("remote-agent"));
        assert!(!command.contains("python3"));
        assert!(command.contains("hooks.SessionStart="));
        assert!(!command.contains("commandWindows"));
        assert_eq!(
            hook_endpoint_port("http://127.0.0.1:43127/v1/hooks").unwrap(),
            43127
        );
        assert!(hook_endpoint_port("http://localhost:43127/v1/hooks").is_err());
        assert_eq!(
            mcp_endpoint_port("http://127.0.0.1:43128/mcp").unwrap(),
            43128
        );
        assert!(!command.contains("lmx_"));
    }

    #[test]
    fn remote_agent_environment_file_is_consumed_without_echoing_secrets() {
        let context = TerminalManagedAgentContext {
            mux_session_id: "session-1".into(),
            pane_id: "pane-1".into(),
            runtime_id: "runtime-1".into(),
            agent_id: "agent-1".into(),
            launch_profile_id: "codex.default".into(),
        };
        let command = remote_managed_agent_command(
            &context,
            "codex",
            "/home/user/.luna-mux/runtime/agent-secret.env",
            "codex",
        );
        assert!(command.contains(". '/home/user/.luna-mux/runtime/agent-secret.env'"));
        assert!(command.contains("rm -f -- '/home/user/.luna-mux/runtime/agent-secret.env'"));
        assert!(!command.contains("LUNA_MUX_HOOK_AUTHORIZATION"));
        assert!(!command.contains("lmxh_"));
        assert!(!command.contains("lmx_control-secret"));
        assert!(command.contains("LUNA_MUX_AGENT_ADAPTER='codex'"));
        assert!(command.contains("LUNA_MUX_AGENT_PROCESS_ID='agent-1'"));
        assert!(command.contains("; luna_mux_agent_exit_code=$?; rm -f -- '"));
        assert!(command.ends_with(" exit \"$luna_mux_agent_exit_code\")"));
    }

    #[test]
    fn remote_manual_shims_preserve_arguments_and_emit_process_lifecycle() {
        let script = remote_manual_agent_script(
            "claude-code",
            "'/home/user/.luna-mux/bin/remote-agent' hook",
            "'/usr/local/bin/claude' --settings '{}'",
            "/home/user/.luna-mux/runtime/runtime-1/agent.env",
        );
        assert!(script.starts_with("#!/bin/sh"));
        assert!(script.contains("AgentProcessStart"));
        assert!(script.contains("AgentProcessExit"));
        assert!(script.contains("\"agent_adapter\":\"claude-code\""));
        assert!(script.contains("'/usr/local/bin/claude' --settings '{}' \"$@\""));
    }

    #[test]
    fn remote_shell_bootstrap_scopes_both_agent_commands_to_the_runtime_path() {
        let context = TerminalRuntimeContext {
            mux_session_id: "session-1".into(),
            pane_id: "pane-1".into(),
            runtime_id: "runtime-1".into(),
        };
        let command = remote_manual_shell_bootstrap(
            &context,
            "/home/user/.luna-mux/runtime/agent.env",
            "/home/user/.luna-mux/runtime/runtime-1/bin",
            &[
                "codex".into(),
                "claude".into(),
                "grok".into(),
                "dsh-tui".into(),
                "dst".into(),
            ],
        );
        assert!(command.contains(". '/home/user/.luna-mux/runtime/agent.env'"));
        assert!(!command.contains("rm -f --"));
        assert!(command.contains("PATH='/home/user/.luna-mux/runtime/runtime-1/bin':\"$PATH\""));
        assert!(command.contains("LUNA_MUX_SESSION_ID='session-1'"));
        assert!(
            command
                .contains("codex() { '/home/user/.luna-mux/runtime/runtime-1/bin/codex' \"$@\"; }")
        );
        assert!(
            command.contains(
                "claude() { '/home/user/.luna-mux/runtime/runtime-1/bin/claude' \"$@\"; }"
            )
        );
        assert!(
            command
                .contains("grok() { '/home/user/.luna-mux/runtime/runtime-1/bin/grok' \"$@\"; }")
        );
        for name in ["dsh-tui", "dst"] {
            assert!(command.contains(&format!(
                "{name}() {{ '/home/user/.luna-mux/runtime/runtime-1/bin/{name}' \"$@\"; }}"
            )));
        }
        assert!(!command.contains("lmxbm_"));
        assert!(!command.contains("LUNA_MUX_HOOK_AUTHORIZATION="));
    }

    #[test]
    fn managed_agent_identity_must_be_complete_and_match_the_runtime() {
        let mut request = TerminalRuntimeCreateRequest {
            runtime_id: Some("runtime-1".into()),
            context: None,
            target_id: "local:powershell".into(),
            title: None,
            cwd: None,
            command: None,
            authentication: None,
            managed_agent: None,
            launch_environment: Default::default(),
            cols: 100,
            rows: 30,
        };
        let mut agent = TerminalManagedAgentContext {
            mux_session_id: "session-1".into(),
            pane_id: "pane-1".into(),
            runtime_id: "runtime-1".into(),
            agent_id: "agent-1".into(),
            launch_profile_id: "codex.default".into(),
        };
        validate_managed_agent_context(&request, &agent).unwrap();
        agent.runtime_id = "runtime-2".into();
        assert!(validate_managed_agent_context(&request, &agent).is_err());
        agent.runtime_id = "runtime-1".into();
        agent.pane_id.clear();
        assert!(validate_managed_agent_context(&request, &agent).is_err());
        request.runtime_id = None;
        assert!(validate_managed_agent_context(&request, &agent).is_err());
    }
}

#[tauri::command]
pub fn managed_agent_profiles_list() -> Vec<AgentLaunchProfile> {
    agent_profiles::profiles()
}

#[tauri::command]
pub async fn managed_agent_profile_availability(
    profile_id: String,
    target_id: String,
) -> Result<AgentProfileAvailability, String> {
    agent_profiles::availability(&profile_id, &target_id).await
}

#[tauri::command]
pub fn managed_agents_events(state: State<AppState>) -> Vec<ManagedAgentEvent> {
    state.agent_hooks.events()
}

#[tauri::command]
pub async fn managed_agent_session_title(
    state: State<'_, AppState>,
    runtime_id: String,
    pane_id: String,
) -> Result<Option<String>, String> {
    let Some(source) = state.agent_hooks.title_source(&runtime_id, &pane_id) else {
        return Ok(None);
    };
    let Some(runtime) = state.terminal_backend.list()?.into_iter().find(|runtime| {
        runtime.runtime_id == runtime_id
            && runtime
                .context
                .as_ref()
                .is_some_and(|context| context.pane_id == pane_id)
    }) else {
        return Ok(None);
    };
    let title = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        crate::agent_session_title::read_title(source.clone(), runtime.target_id, &state.sessions),
    )
    .await
    .ok()
    .flatten();
    // A session may end or switch while disk/SFTP I/O is pending.
    Ok((state
        .agent_hooks
        .title_source(&runtime_id, &pane_id)
        .as_ref()
        == Some(&source))
    .then_some(title)
    .flatten())
}

#[tauri::command]
pub fn managed_agents_set_notification_focus(
    state: State<AppState>,
    mux_session_id: Option<String>,
    pane_id: Option<String>,
    terminal_visible: bool,
) {
    if let Ok(mut focus) = state.agent_notification_focus.lock() {
        *focus = AgentNotificationFocus {
            mux_session_id,
            pane_id,
            terminal_visible,
        };
    }
}

#[tauri::command]
pub fn control_audit_list(
    state: State<AppState>,
    limit: usize,
) -> Result<Vec<ControlAuditRecord>, String> {
    state.db.list_control_audit(limit)
}

#[tauri::command]
pub fn control_audit_clear(state: State<AppState>) -> Result<usize, String> {
    state.db.clear_control_audit()
}

#[tauri::command]
pub async fn terminal_targets_list(
    state: State<'_, AppState>,
) -> Result<Vec<TerminalTarget>, String> {
    let backend = state.terminal_backend.clone();
    tauri::async_runtime::spawn_blocking(move || backend.targets())
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn terminal_runtimes_list(state: State<AppState>) -> Result<Vec<TerminalRuntime>, String> {
    state.terminal_backend.list()
}

#[tauri::command]
pub fn terminal_runtime_read_output(
    state: State<AppState>,
    runtime_id: String,
    from_cursor: u64,
    max_bytes: usize,
) -> Result<TerminalRuntimeOutputReadResult, String> {
    state
        .terminal_backend
        .read_output(&runtime_id, from_cursor, max_bytes.max(4))
}

#[tauri::command]
pub async fn terminal_runtime_write(
    state: State<'_, AppState>,
    runtime_id: String,
    data: String,
    client_input_id: Option<u64>,
) -> Result<(), String> {
    let diagnostics = state.terminal_input_diagnostics.clone();
    let interactions = state.control.interactions.clone();
    diagnostics.record_runtime_event(
        &runtime_id,
        "terminal_input_received",
        json!({
            "byteLen": data.len(),
            "clientInputId": client_input_id,
            "inputKind": terminal_input_kind(&data),
        }),
    );
    let observation = diagnostics.observe("runtime_command", &runtime_id, &data, client_input_id);
    let started = std::time::Instant::now();
    let result = interactions
        .write(&runtime_id, &data, true)
        .await
        .map_err(|error| error.message);
    diagnostics.record_runtime_event(
        &runtime_id,
        "terminal_input_completed",
        json!({
            "clientInputId": client_input_id,
            "elapsedMs": started.elapsed().as_millis(),
            "status": if result.is_ok() { "ok" } else { "error" },
        }),
    );
    if let Some(observation) = observation {
        diagnostics.record_observation(observation, if result.is_ok() { "ok" } else { "error" });
    }
    result
}

fn terminal_input_kind(data: &str) -> &'static str {
    if data.chars().all(char::is_control) {
        "control"
    } else if data.is_ascii() {
        "ascii"
    } else {
        "nonAscii"
    }
}

#[tauri::command]
pub async fn terminal_runtime_record_ui_diagnostic(
    state: State<'_, AppState>,
    runtime_id: String,
    event: TerminalUiDiagnosticEvent,
) -> Result<(), String> {
    if runtime_id.trim().is_empty() {
        return Err("终端 Runtime ID 不能为空".into());
    }
    state
        .terminal_input_diagnostics
        .record_ui_event(&runtime_id, event);
    Ok(())
}

#[tauri::command]
pub async fn terminal_runtime_resize(
    state: State<'_, AppState>,
    runtime_id: String,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    state.terminal_backend.resize(&runtime_id, cols, rows).await
}

#[tauri::command]
pub fn terminal_runtime_flow(
    state: State<AppState>,
    runtime_id: String,
    paused: bool,
) -> Result<(), String> {
    state
        .terminal_backend
        .set_output_paused(&runtime_id, paused)
}

#[tauri::command]
pub async fn terminal_runtime_interrupt(
    state: State<'_, AppState>,
    runtime_id: String,
) -> Result<(), String> {
    state
        .control
        .interactions
        .interrupt(&runtime_id)
        .await
        .map_err(|error| error.message)
}

#[tauri::command]
pub async fn terminal_runtime_close(
    state: State<'_, AppState>,
    runtime_id: String,
) -> Result<(), String> {
    state.terminal_backend.close(&runtime_id).await
}
#[tauri::command]
pub async fn sessions_disconnect(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.tunnels.stop_session(&id).await;
    state.ssh_terminal_backend.close(&id).await
}
#[tauri::command]
pub async fn sessions_write(
    state: State<'_, AppState>,
    id: String,
    data: String,
) -> Result<(), String> {
    state
        .control
        .interactions
        .write(&id, &data, true)
        .await
        .map_err(|error| error.message)
}
#[tauri::command]
pub async fn sessions_resize(
    state: State<'_, AppState>,
    id: String,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    state.ssh_terminal_backend.resize(&id, cols, rows).await
}
#[tauri::command]
pub fn sessions_flow(state: State<AppState>, id: String, paused: bool) -> Result<(), String> {
    state.ssh_terminal_backend.set_output_paused(&id, paused)
}
#[tauri::command]
pub fn sessions_host_key_decision(state: State<AppState>, id: String, accept: bool) {
    state.sessions.host_key_decision(&id, accept);
}

#[tauri::command]
pub fn bookmarks_list(state: State<AppState>) -> Result<Vec<Bookmark>, String> {
    state.db.list_bookmarks()
}

#[tauri::command]
pub fn mux_sessions_list(state: State<AppState>) -> Result<Vec<MuxSession>, String> {
    state.db.list_mux_sessions()
}

#[tauri::command]
pub fn mux_sessions_save(
    state: State<AppState>,
    input: MuxSessionInput,
) -> Result<MuxSession, String> {
    let session = state.db.save_mux_session(input)?;
    state.db.ensure_session_browser_resource(&session.id)?;
    Ok(session)
}

#[tauri::command]
pub fn mux_sessions_reorder(state: State<AppState>, ids: Vec<String>) -> Result<(), String> {
    state.db.reorder_mux_sessions(&ids)
}

#[tauri::command]
pub async fn mux_sessions_remove(state: State<'_, AppState>, id: String) -> Result<(), String> {
    // Deleting the Session row cascades to its browser resources, so the
    // runtimes have to be closed first: the cascade would otherwise leave
    // running Chrome processes with no owning row, and their profiles on disk
    // with nothing left to reference them.
    let runtime_ids = state
        .browser_runtimes
        .list()?
        .into_iter()
        .filter(|runtime| runtime.mux_session_id == id)
        .map(|runtime| runtime.id)
        .collect::<Vec<_>>();
    for runtime_id in runtime_ids {
        state.browser_runtimes.close(&runtime_id).await?;
    }
    // Remove the data before the row: if deletion fails, the Session is still
    // present and the user can retry, rather than being left with an orphaned
    // directory that nothing points at.
    state.browser_runtimes.remove_session_data(&id)?;
    state.db.delete_mux_session(&id)
}

#[tauri::command]
pub fn mux_panes_list(
    state: State<AppState>,
    mux_session_id: Option<String>,
) -> Result<Vec<MuxPane>, String> {
    state.db.list_mux_panes(mux_session_id.as_deref())
}

#[tauri::command]
pub fn mux_panes_save(state: State<AppState>, input: MuxPaneInput) -> Result<MuxPane, String> {
    state.db.save_mux_pane(input)
}

#[tauri::command]
pub fn mux_panes_reorder(
    state: State<AppState>,
    mux_session_id: String,
    ids: Vec<String>,
    layout: MuxSplitNode,
) -> Result<(), String> {
    state.db.reorder_mux_panes(&mux_session_id, &ids, &layout)
}

#[tauri::command]
pub fn mux_panes_remove(state: State<AppState>, id: String) -> Result<(), String> {
    state.db.delete_mux_pane(&id)
}

#[tauri::command]
pub fn browser_resources_list(
    state: State<AppState>,
    mux_session_id: Option<String>,
) -> Result<Vec<BrowserResource>, String> {
    state.db.list_browser_resources(mux_session_id.as_deref())
}

#[tauri::command]
pub fn browser_resources_save(
    state: State<AppState>,
    input: BrowserResourceInput,
) -> Result<BrowserResource, String> {
    let existing = if let Some(id) = input.id.as_ref() {
        state
            .db
            .list_browser_resources(None)?
            .into_iter()
            .find(|resource| resource.id == *id)
    } else {
        None
    };
    let requested_retain_profile = input
        .retain_profile
        .or_else(|| existing.as_ref().map(|resource| resource.retain_profile))
        .unwrap_or(false);
    if existing
        .as_ref()
        .is_some_and(|resource| resource.retain_profile != requested_retain_profile)
        && state
            .browser_runtimes
            .list()?
            .iter()
            .any(|runtime| input.id.as_deref() == Some(runtime.browser_resource_id.as_str()))
    {
        return Err("请先停止浏览器，再更改浏览器数据保留设置".into());
    }
    if !requested_retain_profile {
        if let Some(existing) = existing.as_ref() {
            // Delete first so a filesystem failure leaves the saved choice on;
            // the user can retry instead of seeing an off switch with data left.
            state
                .browser_runtimes
                .remove_resource_data(&existing.mux_session_id, &existing.id)?;
        }
    }
    let resource = state.db.save_browser_resource(input)?;
    state
        .browser_runtimes
        .set_tool_profiles(&resource.mux_session_id, resource.tool_profiles.clone())?;
    Ok(resource)
}

#[tauri::command]
pub async fn browser_resources_remove(
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let runtime_ids = state
        .browser_runtimes
        .list()?
        .into_iter()
        .filter(|runtime| runtime.browser_resource_id == id)
        .map(|runtime| runtime.id)
        .collect::<Vec<_>>();
    for runtime_id in runtime_ids {
        state.browser_runtimes.close(&runtime_id).await?;
    }
    let resource = state
        .db
        .list_browser_resources(None)?
        .into_iter()
        .find(|resource| resource.id == id);
    if let Some(resource) = resource {
        state
            .browser_runtimes
            .remove_resource_data(&resource.mux_session_id, &resource.id)?;
    }
    state.db.delete_browser_resource(&id)?;
    state.luna_mcp.refresh_target_resource("browser", &id)
}
#[tauri::command]
pub fn bookmarks_save(state: State<AppState>, input: BookmarkInput) -> Result<Bookmark, String> {
    state.db.save_bookmark(input)
}
#[tauri::command]
pub fn bookmarks_reorder(
    state: State<AppState>,
    ids: Vec<String>,
) -> Result<Vec<Bookmark>, String> {
    state.db.reorder_bookmarks(&ids)
}
#[tauri::command]
pub fn bookmarks_move_to_group(
    state: State<AppState>,
    id: String,
    group_name: String,
) -> Result<Vec<Bookmark>, String> {
    state.db.move_bookmark_to_group(&id, &group_name)
}
#[tauri::command]
pub fn bookmark_groups_list(state: State<AppState>) -> Result<Vec<String>, String> {
    state.db.list_bookmark_groups()
}
#[tauri::command]
pub fn bookmark_groups_create(state: State<AppState>, name: String) -> Result<Vec<String>, String> {
    state.db.create_bookmark_group(&name)
}
#[tauri::command]
pub fn bookmark_groups_rename(
    state: State<AppState>,
    old_name: String,
    new_name: String,
) -> Result<Vec<String>, String> {
    state.db.rename_bookmark_group(&old_name, &new_name)
}
#[tauri::command]
pub fn bookmark_groups_delete(
    state: State<AppState>,
    name: String,
) -> Result<BookmarkGroupDeleteResult, String> {
    state.db.delete_bookmark_group(&name)
}
#[tauri::command]
pub fn bookmark_groups_reorder(
    state: State<AppState>,
    groups: Vec<String>,
) -> Result<Vec<String>, String> {
    state.db.reorder_bookmark_groups(&groups)
}
#[tauri::command]
pub fn bookmarks_duplicate(state: State<AppState>, id: String) -> Result<Bookmark, String> {
    let source = state
        .db
        .get_bookmark(&id)?
        .ok_or_else(|| "要复制的连接不存在".to_string())?;
    let existing_names = state
        .db
        .list_bookmarks()?
        .into_iter()
        .map(|bookmark| bookmark.name)
        .collect::<HashSet<_>>();
    let base_name = format!("{} 副本", source.name);
    let mut name = base_name.clone();
    let mut suffix = 2;
    while existing_names.contains(&name) {
        name = format!("{base_name} {suffix}");
        suffix += 1;
    }
    let duplicate = state.db.save_bookmark(BookmarkInput {
        id: None,
        name,
        host: source.host,
        port: source.port,
        username: source.username,
        auth_type: source.auth_type,
        private_key_path: source.private_key_path,
        jump_bookmark_id: source.jump_bookmark_id,
        group_name: source.group_name,
        favorite: false,
        keepalive_enabled: source.keepalive_enabled,
        keepalive_interval_seconds: source.keepalive_interval_seconds,
        keepalive_count_max: source.keepalive_count_max,
        note: source.note,
    })?;
    let mut ids = state
        .db
        .list_bookmarks()?
        .into_iter()
        .map(|bookmark| bookmark.id)
        .filter(|bookmark_id| bookmark_id != &duplicate.id)
        .collect::<Vec<_>>();
    let position = ids
        .iter()
        .position(|bookmark_id| bookmark_id == &id)
        .map(|index| index + 1)
        .unwrap_or(ids.len());
    ids.insert(position, duplicate.id.clone());
    state.db.reorder_bookmarks(&ids)?;
    state
        .db
        .get_bookmark(&duplicate.id)?
        .ok_or_else(|| "复制连接失败".to_string())
}
#[tauri::command]
pub fn bookmarks_remove(state: State<AppState>, id: String) -> Result<(), String> {
    if let Some(dependent) = state
        .db
        .list_bookmarks()?
        .into_iter()
        .find(|item| item.jump_bookmark_id == id)
    {
        return Err(format!(
            "连接“{}”正在使用此跳板机，请先修改该连接",
            dependent.name
        ));
    }
    state.db.remove_bookmark(&id)
}
#[tauri::command]
pub fn bookmarks_forget_credential(state: State<AppState>, id: String) -> Result<(), String> {
    state.db.forget_credential(&id)
}

#[tauri::command]
pub async fn bookmarks_preview_ssh_config(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<SshConfigPreview>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("导入 OpenSSH Config")
        .set_file_name(ssh_config::default_path().to_string_lossy())
        .pick_file(move |path| {
            let _ = sender.send(path);
        });
    let path = selected_path(receiver.await.ok().flatten());
    let Some(path) = path else {
        return Ok(None);
    };
    let metadata = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > 5 * 1024 * 1024 {
        return Err("SSH Config 必须是小于 5 MB 的普通文件".into());
    }
    let entries = ssh_config::parse(
        &fs::read_to_string(&path).map_err(|e| e.to_string())?,
        &dirs::home_dir().unwrap_or_default(),
    );
    state
        .allowed_imports
        .lock()
        .map_err(|_| "导入状态锁已损坏")?
        .insert(PathBuf::from(&path));
    Ok(Some(SshConfigPreview { path, entries }))
}

#[tauri::command]
pub fn bookmarks_import_ssh_config(
    state: State<AppState>,
    path: String,
    aliases: Vec<String>,
) -> Result<Vec<Bookmark>, String> {
    if !state
        .allowed_imports
        .lock()
        .map_err(|_| "导入状态锁已损坏")?
        .remove(Path::new(&path))
    {
        return Err("请重新选择 SSH Config 文件".into());
    }
    let selected: HashSet<String> = aliases
        .into_iter()
        .map(|value| value.to_ascii_lowercase())
        .collect();
    let entries: Vec<_> = ssh_config::parse(
        &fs::read_to_string(&path).map_err(|e| e.to_string())?,
        &dirs::home_dir().unwrap_or_default(),
    )
    .into_iter()
    .filter(|entry| selected.contains(&entry.alias.to_ascii_lowercase()))
    .collect();
    let existing = state.db.list_bookmarks()?;
    let mut imported = HashMap::<String, Bookmark>::new();
    for entry in &entries {
        let current = existing
            .iter()
            .find(|item| item.name.eq_ignore_ascii_case(&entry.alias));
        let saved = state.db.save_bookmark(BookmarkInput {
            id: current.map(|item| item.id.clone()),
            name: entry.name.clone(),
            host: entry.host.clone(),
            port: entry.port,
            username: entry.username.clone(),
            auth_type: if entry.private_key_path.is_empty() {
                AuthType::Agent
            } else {
                AuthType::PrivateKey
            },
            private_key_path: entry.private_key_path.clone(),
            jump_bookmark_id: String::new(),
            group_name: current
                .map(|item| item.group_name.clone())
                .unwrap_or_else(|| "SSH Config".into()),
            favorite: current.is_some_and(|item| item.favorite),
            keepalive_enabled: true,
            keepalive_interval_seconds: 15,
            keepalive_count_max: 3,
            note: current.map(|item| item.note.clone()).unwrap_or_default(),
        })?;
        imported.insert(entry.alias.to_ascii_lowercase(), saved);
    }
    for entry in &entries {
        if entry.proxy_jump_alias.is_empty() {
            continue;
        }
        let Some(saved) = imported.get(&entry.alias.to_ascii_lowercase()).cloned() else {
            continue;
        };
        let jump = imported
            .get(&entry.proxy_jump_alias.to_ascii_lowercase())
            .or_else(|| {
                existing
                    .iter()
                    .find(|item| item.name.eq_ignore_ascii_case(&entry.proxy_jump_alias))
            });
        if let Some(jump) =
            jump.filter(|jump| jump.id != saved.id && jump.jump_bookmark_id.is_empty())
        {
            let updated = state.db.save_bookmark(BookmarkInput {
                id: Some(saved.id.clone()),
                name: saved.name,
                host: saved.host,
                port: saved.port,
                username: saved.username,
                auth_type: saved.auth_type,
                private_key_path: saved.private_key_path,
                jump_bookmark_id: jump.id.clone(),
                group_name: saved.group_name,
                favorite: saved.favorite,
                keepalive_enabled: saved.keepalive_enabled,
                keepalive_interval_seconds: saved.keepalive_interval_seconds,
                keepalive_count_max: saved.keepalive_count_max,
                note: saved.note,
            })?;
            imported.insert(entry.alias.to_ascii_lowercase(), updated);
        }
    }
    Ok(imported.into_values().collect())
}

#[tauri::command]
pub fn files_home() -> String {
    dirs::home_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
#[tauri::command]
pub async fn files_roots() -> Vec<String> {
    tokio::task::spawn_blocking(|| {
        #[cfg(windows)]
        {
            (b'A'..=b'Z')
                .map(|letter| format!("{}:\\", letter as char))
                .filter(|path| Path::new(path).is_dir())
                .collect()
        }
        #[cfg(not(windows))]
        {
            vec![String::from("/")]
        }
    })
    .await
    .unwrap_or_default()
}
#[tauri::command]
pub fn files_parent_local(path: String) -> String {
    Path::new(&path)
        .parent()
        .unwrap_or(Path::new(&path))
        .to_string_lossy()
        .into_owned()
}
#[tauri::command]
pub fn files_list_local(path: String) -> Result<Vec<DirectoryEntry>, String> {
    fs::read_dir(path)
        .map_err(|e| e.to_string())?
        .map(|entry| {
            let entry = entry.map_err(|e| e.to_string())?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            let kind = if metadata.file_type().is_symlink() && entry.path().is_dir() {
                EntryKind::Directory
            } else if metadata.file_type().is_symlink() {
                EntryKind::Symlink
            } else if metadata.is_dir() {
                EntryKind::Directory
            } else if metadata.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            Ok(DirectoryEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: entry.path().to_string_lossy().into_owned(),
                kind,
                size: metadata.is_file().then_some(metadata.len()),
                modified_at: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|value| value.as_millis() as i64),
            })
        })
        .collect()
}
#[tauri::command]
pub async fn files_remote_home(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<String, String> {
    state.sessions.remote_home(&session_id).await
}
#[tauri::command]
pub async fn files_list_remote(
    state: State<'_, AppState>,
    session_id: String,
    path: String,
) -> Result<Vec<DirectoryEntry>, String> {
    state.sessions.list_remote(&session_id, path).await
}
#[tauri::command]
pub async fn files_create_directory(
    state: State<'_, AppState>,
    remote: bool,
    session_id: Option<String>,
    path: String,
) -> Result<(), String> {
    if remote {
        return state
            .sessions
            .create_remote_directory(&require_session(session_id)?, path)
            .await;
    }
    fs::create_dir(&path).map_err(|e| e.to_string())
}
#[tauri::command]
pub async fn files_rename(
    state: State<'_, AppState>,
    remote: bool,
    session_id: Option<String>,
    from: String,
    to: String,
) -> Result<(), String> {
    if remote {
        return state
            .sessions
            .rename_remote(&require_session(session_id)?, from, to)
            .await;
    }
    fs::rename(from, to).map_err(|e| e.to_string())
}
#[tauri::command]
pub async fn files_remove(
    state: State<'_, AppState>,
    remote: bool,
    session_id: Option<String>,
    paths: Vec<String>,
) -> Result<(), String> {
    if remote {
        return state
            .sessions
            .remove_remote(&require_session(session_id)?, paths)
            .await;
    }
    for path in paths {
        let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if metadata.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn preview_file(path: &Path, position: PreviewPosition) -> Result<FilePreview, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let length = size.min(1024 * 1024) as usize;
    if matches!(position, PreviewPosition::End) {
        file.seek(SeekFrom::Start(size.saturating_sub(length as u64)))
            .map_err(|e| e.to_string())?;
    }
    let mut data = vec![0; length];
    file.read_exact(&mut data).map_err(|e| e.to_string())?;
    let sample = &data[..data.len().min(8192)];
    let controls = sample
        .iter()
        .filter(|byte| **byte == 0 || **byte < 9 || (**byte > 13 && **byte < 32))
        .count();
    let binary = !sample.is_empty() && controls as f64 / sample.len() as f64 > 0.01;
    Ok(FilePreview {
        content: if binary {
            String::new()
        } else {
            String::from_utf8_lossy(&data).into_owned()
        },
        size,
        truncated: size > 1024 * 1024,
        position,
        binary,
    })
}

#[tauri::command]
pub async fn files_preview(
    state: State<'_, AppState>,
    remote: bool,
    session_id: Option<String>,
    path: String,
    position: PreviewPosition,
) -> Result<FilePreview, String> {
    if remote {
        return state
            .sessions
            .preview_remote(&require_session(session_id)?, path, position)
            .await;
    }
    preview_file(Path::new(&path), position)
}
#[tauri::command]
pub fn files_get_favorites(state: State<AppState>, bookmark_id: String) -> FavoritePaths {
    state.db.get_setting(
        &format!("fileFavorites:{bookmark_id}"),
        FavoritePaths {
            local: vec![],
            remote: vec![],
        },
    )
}
#[tauri::command]
pub fn files_set_favorites(
    state: State<AppState>,
    bookmark_id: String,
    mut value: FavoritePaths,
) -> Result<(), String> {
    value.local.sort();
    value.local.dedup();
    value.local.truncate(30);
    value.remote.sort();
    value.remote.dedup();
    value.remote.truncate(30);
    state
        .db
        .set_setting(&format!("fileFavorites:{bookmark_id}"), &value)
}

#[tauri::command]
pub fn state_get_sidebar_collapsed(state: State<AppState>) -> bool {
    state.db.get_setting("sidebarCollapsed", false)
}
#[tauri::command]
pub fn state_set_sidebar_collapsed(state: State<AppState>, collapsed: bool) -> Result<(), String> {
    state.db.set_setting("sidebarCollapsed", &collapsed)
}

#[tauri::command]
pub async fn bookmarks_export_archive(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let default = format!(
        "{}-connections-{}.json",
        product::PRODUCT_KEY,
        Utc::now().format("%Y-%m-%d")
    );
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("导出连接备份")
        .set_file_name(default)
        .add_filter(format!("{} 连接备份", product::DISPLAY_NAME), &["json"])
        .save_file(move |path| {
            let _ = sender.send(path);
        });
    let Some(path) = selected_path(receiver.await.ok().flatten()) else {
        return Ok(None);
    };
    let connections = state
        .db
        .list_bookmarks()?
        .into_iter()
        .map(|item| BookmarkArchiveEntry {
            id: item.id,
            name: item.name,
            host: item.host,
            port: item.port,
            username: item.username,
            auth_type: item.auth_type,
            private_key_path: item.private_key_path,
            jump_bookmark_id: item.jump_bookmark_id,
            group_name: item.group_name,
            favorite: item.favorite,
            keepalive_enabled: item.keepalive_enabled,
            keepalive_interval_seconds: item.keepalive_interval_seconds,
            keepalive_count_max: item.keepalive_count_max,
            note: item.note,
        })
        .collect();
    let archive = BookmarkArchive {
        format: product::CONNECTION_ARCHIVE_FORMAT.into(),
        version: 1,
        exported_at: Utc::now().to_rfc3339(),
        groups: state.db.list_bookmark_groups()?,
        connections,
    };
    fs::write(
        &path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&archive).map_err(|e| e.to_string())?
        ),
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(path))
}

fn validate_bookmark_archive(archive: &BookmarkArchive) -> Result<BookmarkArchiveSource, String> {
    let source = match archive.format.as_str() {
        product::CONNECTION_ARCHIVE_FORMAT => BookmarkArchiveSource::LunaMux,
        LUNA_REMOTE_CONNECTION_ARCHIVE_FORMAT => BookmarkArchiveSource::LunaRemote,
        LEGACY_CONNECTION_ARCHIVE_FORMAT => BookmarkArchiveSource::Legacy,
        _ => return Err("不支持此连接备份格式或版本".into()),
    };
    if archive.version != 1 {
        return Err("不支持此连接备份格式或版本".into());
    }
    if archive.connections.len() > 10_000 || archive.groups.len() > 1_000 {
        return Err("连接备份包含的连接或分组数量过多".into());
    }
    let archive_ids = archive
        .connections
        .iter()
        .map(|item| item.id.as_str())
        .collect::<HashSet<_>>();
    if archive_ids.len() != archive.connections.len() {
        return Err("连接备份中存在重复的连接 ID".into());
    }
    if archive.connections.iter().any(|item| {
        item.id.trim().is_empty()
            || item.name.trim().is_empty()
            || item.host.trim().is_empty()
            || item.username.trim().is_empty()
            || item.port == 0
            || item.jump_bookmark_id == item.id
            || (!item.jump_bookmark_id.is_empty()
                && !archive_ids.contains(item.jump_bookmark_id.as_str()))
    }) {
        return Err("连接备份中存在无效的连接或跳板机引用".into());
    }
    let entries_by_id = archive
        .connections
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect::<HashMap<_, _>>();
    if archive.connections.iter().any(|entry| {
        !entry.jump_bookmark_id.is_empty()
            && entries_by_id
                .get(entry.jump_bookmark_id.as_str())
                .is_some_and(|jump| !jump.jump_bookmark_id.is_empty())
    }) {
        return Err("连接备份包含多层跳板机，当前仅支持一层跳板机".into());
    }
    Ok(source)
}

#[tauri::command]
pub async fn bookmarks_preview_archive(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<BookmarkArchivePreview>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("导入连接备份")
        .add_filter(format!("{} 连接备份", product::DISPLAY_NAME), &["json"])
        .pick_file(move |path| {
            let _ = sender.send(path);
        });
    let Some(path) = selected_path(receiver.await.ok().flatten()) else {
        return Ok(None);
    };
    let metadata = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > 10 * 1024 * 1024 {
        return Err("连接备份必须是小于 10 MB 的普通 JSON 文件".into());
    }
    let archive: BookmarkArchive =
        serde_json::from_str(&fs::read_to_string(&path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("连接备份格式无效：{e}"))?;
    let source = validate_bookmark_archive(&archive)?;
    let preview_id = Uuid::new_v4().to_string();
    let preview = BookmarkArchivePreview {
        preview_id: preview_id.clone(),
        path,
        source,
        exported_at: archive.exported_at.clone(),
        groups: archive.groups.clone(),
        connections: archive.connections.clone(),
        credentials_included: false,
    };
    let mut pending = state
        .pending_archive_imports
        .lock()
        .map_err(|_| "导入状态锁已损坏")?;
    pending.clear();
    pending.insert(preview_id, archive);
    Ok(Some(preview))
}

#[tauri::command]
pub fn bookmarks_import_archive(
    state: State<AppState>,
    preview_id: String,
    connection_ids: Vec<String>,
    groups: Vec<String>,
) -> Result<BookmarkArchiveImportResult, String> {
    let archive = state
        .pending_archive_imports
        .lock()
        .map_err(|_| "导入状态锁已损坏")?
        .get(&preview_id)
        .cloned()
        .ok_or_else(|| "导入预览已失效，请重新选择连接备份".to_string())?;
    validate_bookmark_archive(&archive)?;
    let selected_ids = connection_ids.into_iter().collect::<HashSet<_>>();
    let archive_ids = archive
        .connections
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<HashSet<_>>();
    if selected_ids.len() > archive.connections.len()
        || selected_ids
            .iter()
            .any(|id| !archive_ids.contains(id.as_str()))
    {
        return Err("导入选择包含未知连接，请重新预览".into());
    }
    let entries = archive
        .connections
        .iter()
        .filter(|entry| selected_ids.contains(&entry.id))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(entry) = entries.iter().find(|entry| {
        !entry.jump_bookmark_id.is_empty() && !selected_ids.contains(&entry.jump_bookmark_id)
    }) {
        return Err(format!("连接“{}”依赖的跳板机未被选择", entry.name));
    }
    let allowed_groups = archive
        .groups
        .iter()
        .chain(archive.connections.iter().map(|entry| &entry.group_name))
        .map(|group| group.trim())
        .filter(|group| !group.is_empty())
        .collect::<HashSet<_>>();
    let mut requested_groups = Vec::new();
    for group in groups {
        let group = group.trim().to_string();
        if !group.is_empty() && !requested_groups.contains(&group) {
            requested_groups.push(group);
        }
    }
    if requested_groups
        .iter()
        .any(|group| !allowed_groups.contains(group.as_str()))
    {
        return Err("导入选择包含未知分组，请重新预览".into());
    }
    if entries.is_empty() && requested_groups.is_empty() {
        return Err("请至少选择一个连接或空分组".into());
    }
    let result = state
        .db
        .import_bookmark_archive(&entries, &requested_groups)?;
    state
        .pending_archive_imports
        .lock()
        .map_err(|_| "导入状态锁已损坏")?
        .remove(&preview_id);
    Ok(result)
}

fn default_luna_remote_database_path() -> Option<PathBuf> {
    dirs::data_dir().map(|path| {
        path.join(LUNA_REMOTE_IDENTIFIER)
            .join(LUNA_REMOTE_DATABASE_FILE)
    })
}

#[tauri::command]
pub async fn bookmarks_discover_luna_remote_sources() -> Vec<LunaRemoteSource> {
    tokio::task::spawn_blocking(|| {
        default_luna_remote_database_path()
            .filter(|path| path.is_file())
            .and_then(|path| {
                Database::read_luna_remote_snapshot(&path)
                    .ok()
                    .map(|snapshot| LunaRemoteSource {
                        path: snapshot.path,
                        source_modified_at: snapshot.source_modified_at,
                    })
            })
            .into_iter()
            .collect()
    })
    .await
    .unwrap_or_default()
}

fn store_luna_remote_preview(
    state: &AppState,
    snapshot: LunaRemoteSnapshot,
) -> Result<LunaRemoteImportPreview, String> {
    let preview_id = Uuid::new_v4().to_string();
    let preview = LunaRemoteImportPreview {
        preview_id: preview_id.clone(),
        path: snapshot.path.clone(),
        source_modified_at: snapshot.source_modified_at.clone(),
        groups: snapshot.groups.clone(),
        connections: snapshot.connections.clone(),
        known_hosts: snapshot.known_hosts.clone(),
        setting_keys: snapshot
            .settings
            .iter()
            .map(|entry| entry.key.clone())
            .collect(),
        forwarding_profiles: snapshot.forwarding_profiles.clone(),
        credential_connection_ids: snapshot.credential_connection_ids.clone(),
    };
    let mut pending = state
        .pending_luna_remote_imports
        .lock()
        .map_err(|_| "Luna Remote 导入状态锁已损坏")?;
    pending.clear();
    pending.insert(preview_id, snapshot);
    Ok(preview)
}

#[tauri::command]
pub async fn bookmarks_preview_luna_remote(
    state: State<'_, AppState>,
    path: String,
) -> Result<LunaRemoteImportPreview, String> {
    let requested = PathBuf::from(&path);
    let default_allowed = default_luna_remote_database_path()
        .is_some_and(|default_path| default_path == requested);
    let explicitly_allowed = state
        .allowed_imports
        .lock()
        .ok()
        .is_some_and(|allowed| allowed.contains(&requested));
    if !default_allowed && !explicitly_allowed {
        return Err("请先通过文件选择框选择 Luna Remote 数据库文件".into());
    }
    let snapshot =
        tokio::task::spawn_blocking(move || Database::read_luna_remote_snapshot(&requested))
            .await
            .map_err(|error| error.to_string())??;
    store_luna_remote_preview(&state, snapshot)
}

#[tauri::command]
pub async fn bookmarks_choose_luna_remote_database(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<LunaRemoteImportPreview>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("选择 Luna Remote 数据库")
        .add_filter("Luna Remote 数据库", &["db"])
        .pick_file(move |path| {
            let _ = sender.send(path);
        });
    let Some(path) = selected_path(receiver.await.ok().flatten()) else {
        return Ok(None);
    };
    let snapshot = Database::read_luna_remote_snapshot(Path::new(&path))?;
    store_luna_remote_preview(&state, snapshot).map(Some)
}

#[tauri::command]
pub fn bookmarks_import_luna_remote(
    state: State<AppState>,
    selection: LunaRemoteImportSelection,
) -> Result<LunaRemoteImportResult, String> {
    let snapshot = state
        .pending_luna_remote_imports
        .lock()
        .map_err(|_| "Luna Remote 导入状态锁已损坏")?
        .get(&selection.preview_id)
        .cloned()
        .ok_or_else(|| "Luna Remote 导入预览已失效，请重新选择数据源".to_string())?;
    let selected_ids = selection.connection_ids.into_iter().collect::<HashSet<_>>();
    let source_ids = snapshot
        .connections
        .iter()
        .map(|entry| entry.id.as_str())
        .collect::<HashSet<_>>();
    if selected_ids.len() > snapshot.connections.len()
        || selected_ids
            .iter()
            .any(|id| !source_ids.contains(id.as_str()))
    {
        return Err("导入选择包含未知的 Luna Remote 连接，请重新预览".into());
    }
    let entries = snapshot
        .connections
        .iter()
        .filter(|entry| selected_ids.contains(&entry.id))
        .cloned()
        .collect::<Vec<_>>();
    if let Some(entry) = entries.iter().find(|entry| {
        !entry.jump_bookmark_id.is_empty() && !selected_ids.contains(&entry.jump_bookmark_id)
    }) {
        return Err(format!("连接“{}”依赖的跳板机未被选择", entry.name));
    }
    let allowed_groups = snapshot
        .groups
        .iter()
        .chain(snapshot.connections.iter().map(|entry| &entry.group_name))
        .map(|group| group.trim())
        .filter(|group| !group.is_empty())
        .collect::<HashSet<_>>();
    let mut requested_groups = Vec::new();
    for group in selection.groups {
        let group = group.trim().to_string();
        if !group.is_empty() && !requested_groups.contains(&group) {
            requested_groups.push(group);
        }
    }
    if requested_groups
        .iter()
        .any(|group| !allowed_groups.contains(group.as_str()))
    {
        return Err("导入选择包含未知的 Luna Remote 分组，请重新预览".into());
    }
    let has_selected_forwarding_profiles = selection.import_forwarding_profiles
        && snapshot
            .forwarding_profiles
            .iter()
            .any(|profile| selected_ids.contains(&profile.bookmark_id));
    if entries.is_empty()
        && requested_groups.is_empty()
        && !selection.import_host_keys
        && !selection.import_settings
        && !has_selected_forwarding_profiles
    {
        return Err("请至少选择一种要导入的数据".into());
    }
    if selection.import_credentials && entries.is_empty() {
        return Err("导入凭据前必须选择对应连接".into());
    }
    let result = state.db.import_luna_remote_snapshot(
        &snapshot,
        &entries,
        &requested_groups,
        selection.import_host_keys,
        selection.import_settings,
        has_selected_forwarding_profiles,
        selection.import_credentials,
        &[
            LUNA_REMOTE_CREDENTIAL_SERVICE,
            LUNA_REMOTE_LEGACY_CREDENTIAL_SERVICE,
        ],
    )?;
    state
        .pending_luna_remote_imports
        .lock()
        .map_err(|_| "Luna Remote 导入状态锁已损坏")?
        .remove(&selection.preview_id);
    Ok(result)
}
#[tauri::command]
pub fn state_get_collapsed_bookmark_groups(state: State<AppState>) -> Vec<String> {
    state.db.get_setting("collapsedBookmarkGroups", vec![])
}
#[tauri::command]
pub fn state_set_collapsed_bookmark_groups(
    state: State<AppState>,
    groups: Vec<String>,
) -> Result<(), String> {
    state.db.set_setting("collapsedBookmarkGroups", &groups)
}
#[tauri::command]
pub fn state_get_sidebar_width(state: State<AppState>) -> u32 {
    state
        .db
        .get_setting::<u32>("sidebarWidth", 260)
        .clamp(200, 480)
}
#[tauri::command]
pub fn state_set_sidebar_width(state: State<AppState>, width: u32) -> Result<(), String> {
    state.db.set_setting("sidebarWidth", &width.clamp(200, 480))
}

#[tauri::command]
pub fn settings_get_ui_theme(state: State<AppState>) -> UiTheme {
    state.db.get_setting("uiTheme", UiTheme::default())
}

#[tauri::command]
pub fn settings_get_language(state: State<AppState>) -> String {
    state.db.get_setting("language", "zh-CN".to_string())
}

#[tauri::command]
pub fn settings_get_agent_sftp_enabled(state: State<AppState>) -> bool {
    state
        .db
        .get_setting(control_service::AGENT_SFTP_ENABLED_SETTING, false)
}

#[tauri::command]
pub fn settings_save_agent_sftp_enabled(
    state: State<AppState>,
    enabled: bool,
) -> Result<bool, String> {
    state
        .db
        .set_setting(control_service::AGENT_SFTP_ENABLED_SETTING, &enabled)?;
    Ok(enabled)
}

#[tauri::command]
pub fn settings_get_agent_launch(state: State<AppState>) -> agent_profiles::AgentLaunchSettings {
    state.db.get_setting(
        agent_profiles::AGENT_LAUNCH_SETTINGS_KEY,
        agent_profiles::AgentLaunchSettings::default(),
    )
}

#[tauri::command]
pub fn settings_save_agent_launch(
    state: State<AppState>,
    settings: agent_profiles::AgentLaunchSettings,
) -> Result<agent_profiles::AgentLaunchSettings, String> {
    static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _save = SAVE_LOCK.lock().map_err(|error| error.to_string())?;
    let previous = settings_get_agent_launch(state.clone());
    state
        .db
        .set_setting(agent_profiles::AGENT_LAUNCH_SETTINGS_KEY, &settings)?;
    if let Err(error) = settings.write_launch_defaults() {
        state
            .db
            .set_setting(agent_profiles::AGENT_LAUNCH_SETTINGS_KEY, &previous)?;
        return Err(error);
    }
    Ok(settings)
}

#[tauri::command]
pub fn settings_get_remote_agent_integration_enabled(state: State<AppState>) -> bool {
    state.db.get_setting("remoteAgentIntegrationEnabled", false)
}

#[tauri::command]
pub fn settings_save_remote_agent_integration_enabled(
    state: State<AppState>,
    enabled: bool,
) -> Result<bool, String> {
    state
        .db
        .set_setting("remoteAgentIntegrationEnabled", &enabled)?;
    Ok(enabled)
}

#[tauri::command]
pub fn settings_apply_language(app: AppHandle, menu: NativeMenuLabels) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    app.set_menu(desktop::menu(&app, &menu).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    #[cfg(not(target_os = "macos"))]
    let _ = (app, menu);
    Ok(())
}

#[tauri::command]
pub fn settings_save_language(
    app: AppHandle,
    state: State<AppState>,
    language: String,
    menu: NativeMenuLabels,
) -> Result<String, String> {
    state.db.set_setting("language", &language)?;
    settings_apply_language(app, menu)?;
    Ok(language)
}

#[tauri::command]
pub fn settings_save_ui_theme(
    window: WebviewWindow,
    state: State<AppState>,
    theme: UiTheme,
) -> Result<UiTheme, String> {
    save_ui_theme(&window, &state.db, theme)
}

pub(crate) fn save_ui_theme(
    window: &WebviewWindow,
    database: &Database,
    theme: UiTheme,
) -> Result<UiTheme, String> {
    database.set_setting("uiTheme", &theme)?;
    if let Some(state) = window.app_handle().try_state::<AppState>() {
        state.browser_runtimes.refresh_color_scheme();
    }
    window
        .set_theme(match &theme {
            UiTheme::System => None,
            UiTheme::Light => Some(Theme::Light),
            UiTheme::Dark => Some(Theme::Dark),
        })
        .map_err(|e| e.to_string())?;
    window
        .app_handle()
        .emit("ui-theme:changed", theme.clone())
        .map_err(|e| e.to_string())?;
    Ok(theme)
}
#[tauri::command]
pub fn settings_get_terminal(state: State<AppState>) -> TerminalSettings {
    let mut settings = state
        .db
        .get_setting("terminalSettings", TerminalSettings::default());
    if settings.font_family == "Cascadia Mono, SFMono-Regular, Consolas, monospace" {
        settings.font_family = TerminalSettings::default().font_family;
    }
    settings
}
#[tauri::command]
pub fn settings_save_terminal(
    state: State<AppState>,
    settings: TerminalSettings,
) -> Result<TerminalSettings, String> {
    save_terminal_settings(&state.db, None, settings)
}

pub(crate) fn save_terminal_settings(
    database: &Database,
    window: Option<&WebviewWindow>,
    mut settings: TerminalSettings,
) -> Result<TerminalSettings, String> {
    if settings.font_family.trim().is_empty() {
        settings.font_family = TerminalSettings::default().font_family;
    }
    settings.font_size = settings.font_size.clamp(10, 32);
    settings.background_opacity = settings.background_opacity.clamp(0.1, 1.0);
    if !settings.background_image_path.is_empty()
        && !Path::new(&settings.background_image_path).is_file()
    {
        settings.background_image_path.clear();
    }
    database.set_setting("terminalSettings", &settings)?;
    if let Some(window) = window {
        window
            .emit("terminal-settings:changed", settings.clone())
            .map_err(|error| error.to_string())?;
    }
    Ok(settings)
}

fn system_monospace_fonts() -> &'static Vec<String> {
    static FONTS: OnceLock<Vec<String>> = OnceLock::new();
    FONTS.get_or_init(|| {
        let mut database = fontdb::Database::new();
        database.load_system_fonts();
        database
            .faces()
            .filter(|face| face.monospaced)
            .filter_map(|face| face.families.first().map(|(name, _)| name.trim()))
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    })
}

#[tauri::command]
pub async fn settings_list_system_fonts() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(|| system_monospace_fonts().clone())
        .await
        .unwrap_or_default()
}

#[tauri::command]
pub fn ai_settings_get(state: State<AppState>) -> AiSettings {
    ai::get_settings(&state.db)
}

#[tauri::command]
pub fn ai_settings_save(
    state: State<AppState>,
    settings: AiSettingsInput,
) -> Result<AiSettings, String> {
    ai::save_settings(&state.db, settings)
}

#[tauri::command]
pub fn ai_settings_delete_key(state: State<AppState>) -> AiSettings {
    ai::delete_api_key(&state.db)
}

#[tauri::command]
pub async fn ai_settings_test(
    state: State<'_, AppState>,
    settings: AiSettingsInput,
) -> Result<(), String> {
    ai::test_settings(&state.db, &state.ai_diagnostics, settings).await
}

#[tauri::command]
pub async fn ai_command_generate(
    state: State<'_, AppState>,
    request: AiGenerateRequest,
) -> Result<AiCommandSuggestion, String> {
    ai::generate_command(&state.db, &state.ai_diagnostics, request).await
}

#[tauri::command]
pub fn ai_command_analyze(command: String) -> Result<AiRiskAssessment, String> {
    ai::analyze_command(&command)
}

#[tauri::command]
pub fn ai_command_history_list(state: State<AppState>) -> Vec<AiCommandHistoryEntry> {
    state.db.list_ai_command_history()
}

#[tauri::command]
pub fn ai_command_history_clear(state: State<AppState>) -> Result<(), String> {
    state.db.clear_ai_command_history()
}

#[tauri::command]
pub fn ai_diagnostics_get(state: State<AppState>) -> Option<AiRawExchange> {
    state.ai_diagnostics.get()
}

#[tauri::command]
pub fn ai_diagnostics_clear(state: State<AppState>) {
    state.ai_diagnostics.clear();
}
#[tauri::command]
pub async fn settings_choose_terminal_background(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("选择终端背景图片")
        .add_filter("图片", &["png", "jpg", "jpeg", "webp", "bmp", "gif"])
        .pick_file(move |path| {
            let _ = sender.send(path);
        });
    let chosen = selected_path(receiver.await.ok().flatten());
    if let Some(path) = chosen.as_ref()
        && let Ok(mut allowed) = state.allowed_imports.lock()
    {
        if allowed.len() >= 64 {
            allowed.clear();
        }
        allowed.insert(PathBuf::from(path));
    }
    Ok(chosen)
}
#[tauri::command]
pub async fn settings_load_terminal_background(path: String) -> Result<String, String> {
    let requested = PathBuf::from(&path);
    tokio::task::spawn_blocking(move || {
        let metadata = fs::metadata(&requested).map_err(|e| e.to_string())?;
        if !metadata.is_file() || metadata.len() > 25 * 1024 * 1024 {
            return Err("背景图片必须是不超过 25 MB 的文件".into());
        }
        let bytes = fs::read(&requested).map_err(|e| e.to_string())?;
        image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .map_err(|e| e.to_string())?
            .decode()
            .map_err(|e| e.to_string())?;
        let mime = match requested
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => "image/png",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "bmp" => "image/bmp",
            _ => "image/jpeg",
        };
        Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn settings_get_app_icons(state: State<AppState>) -> Result<AppIconSettings, String> {
    let selected = state.db.get_setting("appIcon", AppIconId::Luna);
    let definitions = [
        (AppIconId::Luna, "Luna"),
        (AppIconId::Graphite, "Graphite"),
        (AppIconId::Signal, "Signal"),
        (AppIconId::Light, "Light"),
    ];
    let options = definitions
        .into_iter()
        .map(|(id, name)| AppIconOption {
            data_url: format!(
                "data:image/png;base64,{}",
                STANDARD.encode(app_icon::bytes(&id))
            ),
            id,
            name: name.into(),
        })
        .collect();
    Ok(AppIconSettings { selected, options })
}
#[tauri::command]
pub async fn settings_set_app_icon(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    icon: AppIconId,
) -> Result<AppIconId, String> {
    app_icon::apply(&app, &window, &icon).await?;
    state.db.set_setting("appIcon", &icon)?;
    Ok(icon)
}

fn deployments(state: &AppState) -> Vec<DeploymentProfile> {
    state.db.get_setting("deploymentProfiles", vec![])
}
#[tauri::command]
pub fn deployments_list(state: State<AppState>, bookmark_id: String) -> Vec<DeploymentProfile> {
    deployments(&state)
        .into_iter()
        .filter(|item| item.bookmark_id == bookmark_id)
        .collect()
}
#[tauri::command]
pub fn deployments_save(
    state: State<AppState>,
    mut profile: DeploymentProfile,
) -> Result<DeploymentProfile, String> {
    if state.db.get_bookmark(&profile.bookmark_id)?.is_none() {
        return Err("连接不存在".into());
    }
    if profile.id.is_empty() {
        profile.id = Uuid::new_v4().to_string();
    }
    profile.name = profile.name.trim().into();
    profile.local_directory = profile.local_directory.trim().into();
    profile.remote_directory = profile
        .remote_directory
        .trim()
        .trim_end_matches('/')
        .to_string();
    if profile.remote_directory.is_empty() {
        profile.remote_directory = "/".into();
    }
    if profile.name.is_empty()
        || profile.local_directory.is_empty()
        || !profile.remote_directory.starts_with('/')
    {
        return Err("部署名称、本地目录和远端绝对路径不能为空".into());
    }
    let mut items = deployments(&state);
    items.retain(|item| item.id != profile.id);
    items.insert(0, profile.clone());
    state.db.set_setting("deploymentProfiles", &items)?;
    Ok(profile)
}
#[tauri::command]
pub fn deployments_remove(state: State<AppState>, id: String) -> Result<(), String> {
    let mut items = deployments(&state);
    items.retain(|item| item.id != id);
    state.db.set_setting("deploymentProfiles", &items)
}

async fn deployment_diff(
    state: &AppState,
    profile: &DeploymentProfile,
    session_id: &str,
) -> Result<Vec<DeploymentDiffEntry>, String> {
    if state.sessions.bookmark_id(session_id)? != profile.bookmark_id {
        return Err("部署配置与当前连接不匹配".into());
    }
    let root = PathBuf::from(&profile.local_directory);
    if !root.is_dir() {
        return Err("本地部署目录不存在".into());
    }
    let mut local = HashMap::<String, (String, u64, i64)>::new();
    for entry in walkdir::WalkDir::new(&root).follow_links(false) {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().is_symlink() {
            return Err(format!("暂不支持部署符号链接：{}", entry.path().display()));
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let metadata = entry.metadata().map_err(|e| e.to_string())?;
        let relative = entry
            .path()
            .strip_prefix(&root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        let modified = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map(|value| value.as_millis() as i64)
            .unwrap_or(0);
        local.insert(
            relative,
            (
                entry.path().to_string_lossy().into_owned(),
                metadata.len(),
                modified,
            ),
        );
    }
    let mut remote = state
        .sessions
        .remote_tree(session_id, &profile.remote_directory)
        .await?;
    let mut result = Vec::new();
    for (relative, (path, size, modified)) in local {
        let remote_entry = remote.remove(&relative);
        let remote_path = if profile.remote_directory == "/" {
            format!("/{relative}")
        } else {
            format!("{}/{relative}", profile.remote_directory)
        };
        let same = remote_entry.as_ref().is_some_and(|entry| {
            entry.size == Some(size)
                && entry
                    .modified_at
                    .is_some_and(|value| (value - modified).abs() <= 2000)
        });
        result.push(DeploymentDiffEntry {
            relative_path: relative,
            local_path: Some(path),
            remote_path,
            status: if remote_entry.is_none() {
                DeploymentDiffStatus::New
            } else if same {
                DeploymentDiffStatus::Same
            } else {
                DeploymentDiffStatus::Changed
            },
            size: Some(size),
        });
    }
    for (relative, entry) in remote {
        result.push(DeploymentDiffEntry {
            relative_path: relative,
            local_path: None,
            remote_path: entry.path,
            status: DeploymentDiffStatus::RemoteOnly,
            size: entry.size,
        });
    }
    result.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(result)
}
#[tauri::command]
pub async fn deployments_preview(
    state: State<'_, AppState>,
    id: String,
    session_id: String,
) -> Result<Vec<DeploymentDiffEntry>, String> {
    let profile = deployments(&state)
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| "部署配置不存在".to_string())?;
    deployment_diff(&state, &profile, &session_id).await
}
#[tauri::command]
pub async fn deployments_execute(
    state: State<'_, AppState>,
    id: String,
    session_id: String,
) -> Result<Vec<TransferTask>, String> {
    let profile = deployments(&state)
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| "部署配置不存在".to_string())?;
    let diff = deployment_diff(&state, &profile, &session_id).await?;
    let mut groups = HashMap::<String, Vec<String>>::new();
    for entry in &diff {
        if entry.local_path.is_none()
            || !matches!(
                entry.status,
                DeploymentDiffStatus::New | DeploymentDiffStatus::Changed
            )
        {
            continue;
        }
        let parent = entry
            .remote_path
            .rsplit_once('/')
            .map(|value| if value.0.is_empty() { "/" } else { value.0 })
            .unwrap_or(".")
            .to_string();
        let Some(local_path) = entry.local_path.as_ref() else {
            continue;
        };
        groups
            .entry(parent)
            .or_default()
            .push(local_path.clone());
    }
    let mut tasks = Vec::new();
    for (destination_directory, source_paths) in groups {
        tasks.extend(state.transfers.enqueue(TransferRequest {
            session_id: session_id.clone(),
            direction: TransferDirection::Upload,
            source_paths,
            destination_directory,
        })?);
    }
    let extraneous = diff
        .into_iter()
        .filter(|entry| matches!(entry.status, DeploymentDiffStatus::RemoteOnly))
        .map(|entry| entry.remote_path)
        .collect::<Vec<_>>();
    if profile.delete_extraneous && !extraneous.is_empty() {
        let manager = state.transfers.clone();
        let sessions = state.sessions.clone();
        let ids = tasks.iter().map(|task| task.id.clone()).collect::<Vec<_>>();
        let session = session_id.clone();
        tauri::async_runtime::spawn(async move {
            if manager.when_settled(&ids).await {
                let _ = sessions.remove_remote(&session, extraneous).await;
            }
        });
    }
    Ok(tasks)
}

fn profiles(state: &AppState) -> Vec<PortForwardProfile> {
    state.db.get_setting("portForwardProfiles", vec![])
}

fn generated_port_forward_name(profile: &PortForwardProfile) -> String {
    let bind_port = if profile.bind_port == 0 {
        "自动端口".to_string()
    } else {
        profile.bind_port.to_string()
    };
    let bind = format!("{}:{bind_port}", profile.bind_address);
    match &profile.forward_type {
        PortForwardType::Local => format!(
            "本地 {bind} → {}:{}",
            profile.target_host, profile.target_port
        ),
        PortForwardType::Remote => format!(
            "远端 {bind} → {}:{}",
            profile.target_host, profile.target_port
        ),
        PortForwardType::Dynamic => format!("SOCKS5 {bind}"),
    }
}

#[tauri::command]
pub fn tunnels_list_profiles(
    state: State<AppState>,
    bookmark_id: String,
) -> Vec<PortForwardProfile> {
    profiles(&state)
        .into_iter()
        .filter(|item| item.bookmark_id == bookmark_id)
        .collect()
}
#[tauri::command]
pub fn tunnels_save_profile(
    state: State<AppState>,
    mut profile: PortForwardProfile,
) -> Result<PortForwardProfile, String> {
    if profile.id.is_empty() {
        profile.id = Uuid::new_v4().to_string();
    }
    profile.name = profile.name.trim().into();
    profile.bind_address = profile.bind_address.trim().into();
    profile.target_host = profile.target_host.trim().into();
    if profile.bind_address.is_empty() {
        return Err("请输入有效的监听地址".into());
    }
    validate_dynamic_bind_address(&profile)?;
    if profile.forward_type != PortForwardType::Dynamic
        && (profile.target_host.is_empty() || profile.target_port == 0)
    {
        return Err("请输入有效的目标地址和端口".into());
    }
    if profile.name.is_empty() {
        profile.name = generated_port_forward_name(&profile);
    }
    let mut items = profiles(&state);
    items.retain(|item| item.id != profile.id);
    items.insert(0, profile.clone());
    state.db.set_setting("portForwardProfiles", &items)?;
    Ok(profile)
}
#[tauri::command]
pub fn tunnels_remove_profile(state: State<AppState>, id: String) -> Result<(), String> {
    let mut items = profiles(&state);
    items.retain(|item| item.id != id);
    state.db.set_setting("portForwardProfiles", &items)
}
#[tauri::command]
pub fn tunnels_list(state: State<AppState>, session_id: String) -> Vec<TunnelSummary> {
    state.tunnels.list(&session_id)
}
#[tauri::command]
pub async fn tunnels_start(
    state: State<'_, AppState>,
    session_id: String,
    profile_id: String,
) -> Result<TunnelSummary, String> {
    let profile = profiles(&state)
        .into_iter()
        .find(|item| item.id == profile_id)
        .ok_or_else(|| "端口转发配置不存在".to_string())?;
    state.tunnels.start(session_id, profile).await
}

fn browser_tunnel_route(
    remote_url: &str,
    local_port: u16,
) -> Result<(String, String, u16), String> {
    let value = remote_url.trim();
    let value = if value.contains("://") {
        value.to_string()
    } else {
        format!("http://{value}")
    };
    let mut url = url::Url::parse(&value).map_err(|error| format!("远端服务 URL 无效: {error}"))?;
    if url.scheme() != "http" {
        return Err("首版 SSH Browser 转发只支持 http URL".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("远端服务 URL 不能包含用户名或密码".into());
    }
    let target_host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "远端服务 URL 缺少主机名".to_string())?
        .to_string();
    let target_port = url
        .port_or_known_default()
        .ok_or_else(|| "远端服务 URL 缺少有效端口".to_string())?;
    url.set_host(Some("127.0.0.1"))
        .map_err(|_| "无法生成 Browser 本地转发 URL".to_string())?;
    url.set_port(Some(local_port))
        .map_err(|_| "无法设置 Browser 本地转发端口".to_string())?;
    Ok((url.to_string(), target_host, target_port))
}

#[tauri::command]
pub async fn browser_tunnel_start(
    state: State<'_, AppState>,
    session_id: String,
    browser_resource_id: String,
    source_pane_id: String,
    remote_url: String,
) -> Result<BrowserTunnel, String> {
    let browser_resource_id = browser_resource_id.trim();
    let source_pane_id = source_pane_id.trim();
    if browser_resource_id.is_empty() || browser_resource_id.len() > 128 {
        return Err("浏览器资源 ID 无效".into());
    }
    if source_pane_id.is_empty() || source_pane_id.len() > 128 {
        return Err("来源 SSH Pane ID 无效".into());
    }
    let (_, target_host, target_port) = browser_tunnel_route(&remote_url, 1)?;
    let bookmark_id = state.sessions.bookmark_id(&session_id)?;
    let panes = state.db.list_mux_panes(None)?;
    let source_pane = panes
        .iter()
        .find(|pane| pane.id == source_pane_id)
        .ok_or_else(|| "来源 SSH Pane 不存在".to_string())?;
    if source_pane.kind != MuxPaneKind::Terminal || source_pane.bookmark_id != bookmark_id {
        return Err("来源 Pane 与当前 SSH Runtime 不匹配".into());
    }
    let browser_resource = state
        .db
        .list_browser_resources(None)?
        .iter()
        .find(|resource| resource.id == browser_resource_id)
        .cloned()
        .ok_or_else(|| "浏览器资源不存在".to_string())?;
    if browser_resource.mux_session_id != source_pane.mux_session_id
        || browser_resource.source_pane_id != source_pane.id
    {
        return Err("浏览器资源与来源 SSH Pane 不匹配".into());
    }
    let profile = PortForwardProfile {
        id: format!("browser-resource:{browser_resource_id}"),
        bookmark_id,
        name: browser_resource.name,
        forward_type: PortForwardType::Local,
        bind_address: "127.0.0.1".into(),
        bind_port: 0,
        target_host,
        target_port,
    };
    let tunnel = state.tunnels.start(session_id, profile).await?;
    let (local_url, _, _) = browser_tunnel_route(&remote_url, tunnel.bind_port)?;
    Ok(BrowserTunnel { tunnel, local_url })
}
#[tauri::command]
pub async fn tunnels_stop(
    state: State<'_, AppState>,
    session_id: String,
    tunnel_id: String,
) -> Result<(), String> {
    state.tunnels.stop(&session_id, &tunnel_id).await
}

#[cfg(test)]
mod browser_tunnel_tests {
    use super::browser_tunnel_route;

    #[test]
    fn rewrites_remote_http_url_to_an_assigned_loopback_port() {
        let (local, host, port) =
            browser_tunnel_route("http://127.0.0.1:3000/app?q=1#view", 49152).unwrap();
        assert_eq!(local, "http://127.0.0.1:49152/app?q=1#view");
        assert_eq!(host, "127.0.0.1");
        assert_eq!(port, 3000);
    }

    #[test]
    fn rejects_unsupported_or_credential_bearing_remote_urls() {
        assert!(browser_tunnel_route("https://localhost:3000", 49152).is_err());
        assert!(browser_tunnel_route("http://user:secret@localhost:3000", 49152).is_err());
    }
}

#[tauri::command]
pub fn transfers_list(state: State<AppState>) -> Result<Vec<TransferTask>, String> {
    state.transfers.list()
}
#[tauri::command]
pub fn transfers_enqueue(
    state: State<AppState>,
    request: TransferRequest,
) -> Result<Vec<TransferTask>, String> {
    state.transfers.enqueue(request)
}
#[tauri::command]
pub fn transfers_cancel(state: State<AppState>, id: String) {
    state.transfers.cancel(&id)
}
#[tauri::command]
pub fn transfers_retry(
    state: State<AppState>,
    id: String,
    session_id: String,
) -> Result<(), String> {
    state.transfers.retry(&id, session_id)
}
#[tauri::command]
pub fn transfers_resolve_conflict(
    state: State<AppState>,
    id: String,
    resolution: ConflictResolution,
    apply_to_batch: bool,
) {
    state
        .transfers
        .resolve_conflict(&id, resolution, apply_to_batch)
}
#[tauri::command]
pub fn transfers_clear_completed(state: State<AppState>) -> Result<(), String> {
    state.transfers.clear_completed()
}

#[tauri::command]
pub async fn diagnostics_run(
    state: State<'_, AppState>,
    filter: Option<String>,
) -> Result<AgentCheckReport, String> {
    let filter = filter.filter(|value| !value.trim().is_empty());
    let pane_titles = state
        .db
        .list_mux_panes(None)
        .map(|panes| {
            panes
                .into_iter()
                .map(|pane| (pane.id, pane.title))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    let session_names = state
        .db
        .list_mux_sessions()
        .map(|sessions| {
            sessions
                .into_iter()
                .map(|session| (session.id, session.name))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    let managed_agents = state
        .agent_hooks
        .snapshots()
        .into_iter()
        .map(|snapshot| {
            let adapter =
                crate::agent_adapters::adapter_id_for_profile(&snapshot.context.launch_profile_id)
                    .unwrap_or("unknown")
                    .to_string();
            let pane_id = snapshot.context.pane_id;
            let pane_title = pane_titles.get(&pane_id).cloned().unwrap_or_default();
            let mux_session_id = snapshot.context.mux_session_id;
            let session_name = session_names
                .get(&mux_session_id)
                .cloned()
                .unwrap_or_default();
            DoctorManagedAgent {
                agent_id: snapshot.context.agent_id,
                adapter,
                runtime_id: snapshot.context.runtime_id,
                pane_id,
                pane_title,
                mux_session_id,
                session_name,
                status: format!("{:?}", snapshot.status),
                last_activity: snapshot.last_activity,
            }
        })
        .collect::<Vec<_>>();
    let hook_endpoint = state.agent_hooks.endpoint().ok();
    let mcp_endpoint = state.luna_mcp.endpoint().ok();
    let browser_bridge_log = fs::read_to_string(
        std::env::temp_dir()
            .join("luna-mux")
            .join("remote-browser-bridge.log"),
    )
    .ok();
    let browser_by_session = state
        .browser_runtimes
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|runtime| {
            (
                runtime.mux_session_id.clone(),
                format!("{:?} cdp={}", runtime.status, runtime.cdp_port),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut runtime_inputs = Vec::new();
    for runtime in state.terminal_backend.list()? {
        let mcp_expected = runtime.managed_agent.as_ref().and_then(|agent| {
            crate::agent_adapters::adapter_id_for_profile(&agent.launch_profile_id)
                .map(crate::agent_adapters::supports_managed_mcp)
        });
        let context = runtime.context.clone().or_else(|| {
            runtime.managed_agent.as_ref().map(|agent| {
                crate::terminal_runtime_contract::TerminalRuntimeContext {
                    mux_session_id: agent.mux_session_id.clone(),
                    pane_id: agent.pane_id.clone(),
                    runtime_id: agent.runtime_id.clone(),
                }
            })
        });
        let Some(context) = context else { continue };
        let pane_title = pane_titles.get(&context.pane_id).cloned();
        let (remote_helper_exists, remote_helper_log) =
            if runtime.target_id.starts_with("ssh-bookmark:") {
                state
                    .sessions
                    .remote_agent_diagnostic(&runtime.runtime_id, &context.runtime_id)
                    .await
                    .unwrap_or((false, None))
            } else {
                (false, None)
            };
        runtime_inputs.push(DoctorRuntimeInput {
            runtime_id: runtime.runtime_id.clone(),
            target_id: runtime.target_id.clone(),
            title: runtime.title.clone(),
            status: format!("{:?}", runtime.status),
            pane_id: Some(context.pane_id.clone()),
            pane_title,
            mux_session_id: Some(context.mux_session_id.clone()),
            hook_endpoint: hook_endpoint.clone(),
            hook_token: state
                .agent_hooks
                .diagnostic_token_for_runtime(&context.runtime_id),
            mcp_endpoint: mcp_endpoint.clone(),
            mcp_token: state
                .luna_mcp
                .diagnostic_token_for_runtime(&context.runtime_id),
            remote_helper_exists: runtime
                .target_id
                .starts_with("ssh-bookmark:")
                .then_some(remote_helper_exists),
            remote_helper_log,
            remote_bridge_log: runtime
                .target_id
                .starts_with("ssh-bookmark:")
                .then(|| browser_bridge_log.clone())
                .flatten(),
            integration_enabled: !runtime.target_id.starts_with("ssh-bookmark:")
                || state.db.get_setting("remoteAgentIntegrationEnabled", false),
            mcp_expected,
            browser_runtime: browser_by_session.get(&context.mux_session_id).cloned(),
        });
    }
    tauri::async_runtime::spawn_blocking(move || {
        doctor::run_report_with_runtime_inputs(filter.as_deref(), &managed_agents, &runtime_inputs)
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn diagnostics_repair(
    state: State<'_, AppState>,
    runtime_id: String,
    action: String,
) -> Result<serde_json::Value, String> {
    if action != "remoteHelper" {
        return Err("不支持的诊断修复操作".into());
    }
    let runtime = state
        .terminal_backend
        .list()?
        .into_iter()
        .find(|runtime| runtime.runtime_id == runtime_id)
        .ok_or_else(|| "Runtime 不存在".to_string())?;
    if !runtime.target_id.starts_with("ssh-bookmark:") {
        return Err("remoteHelper 修复只适用于 SSH Runtime".into());
    }
    let path = state
        .sessions
        .install_remote_agent_helper(&runtime_id)
        .await?;
    Ok(
        json!({ "action": action, "runtimeId": runtime_id, "path": path, "requiresAgentRestart": true }),
    )
}

#[tauri::command]
pub async fn diagnostics_export(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let default = format!(
        "{}-diagnostics-{}.json",
        product::PRODUCT_KEY,
        Utc::now().format("%Y-%m-%dT%H-%M-%S")
    );
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("导出诊断信息")
        .set_file_name(default)
        .add_filter("JSON", &["json"])
        .save_file(move |path| {
            let _ = sender.send(path);
        });
    let Some(path) = selected_path(receiver.await.ok().flatten()) else {
        return Ok(None);
    };
    let bookmarks = state.db.list_bookmarks()?;
    let transfers = state.db.list_transfers()?;
    let connections=bookmarks.into_iter().map(|item|json!({"id":item.id,"name":item.name,"host":item.host,"port":item.port,"username":item.username,"authType":item.auth_type,"groupName":item.group_name,"favorite":item.favorite,"usesJumpHost":!item.jump_bookmark_id.is_empty(),"keepaliveEnabled":item.keepalive_enabled,"keepaliveIntervalSeconds":item.keepalive_interval_seconds,"keepaliveCountMax":item.keepalive_count_max,"hasSavedCredential":item.has_saved_credential,"lastConnectedAt":item.last_connected_at})).collect::<Vec<_>>();
    let mut by_status = HashMap::<String, usize>::new();
    for task in &transfers {
        *by_status
            .entry(task.status.as_str().to_string())
            .or_default() += 1;
    }
    let active_bytes = transfers
        .iter()
        .filter(|task| {
            matches!(
                task.status,
                TransferStatus::Queued
                    | TransferStatus::Scanning
                    | TransferStatus::Running
                    | TransferStatus::Conflict
            )
        })
        .map(|task| task.bytes_transferred)
        .sum::<u64>();
    let value = json!({"generatedAt":Utc::now().to_rfc3339(),"application":{"name":product::DISPLAY_NAME,"version":env!("CARGO_PKG_VERSION"),"platform":platform(),"arch":std::env::consts::ARCH,"runtime":"Tauri 2"},"connections":connections,"sessions":state.sessions.list(),"transfers":{"total":transfers.len(),"byStatus":by_status,"activeBytes":active_bytes},"portForwardProfileCount":profiles(&state).len()});
    fs::write(
        &path,
        format!(
            "{}\n",
            serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?
        ),
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(path))
}
