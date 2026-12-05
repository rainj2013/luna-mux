use rmcp::{
    ErrorData as McpError, Peer, RoleClient, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, ToolsCapability,
    },
    service::RequestContext,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::luna_mcp::MCP_AUTHORIZATION_ENV;

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

const REMOTE_LUNA_MCP_BRIDGE_PREAMBLE: &str = "LUNA_MUX_LUNA_MCP_V1 ";

#[derive(Clone)]
struct InertMcpServer {
    name: &'static str,
}

impl ServerHandler for InertMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(ToolsCapability::default());
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(self.name, env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::default())
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        Err(McpError::invalid_params(
            "This MCP server is only active inside Luna Mux terminals.",
            None,
        ))
    }
}

pub(crate) fn run_inert_mcp_stdio(name: &'static str) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动静默 MCP Runtime：{error}");
            return 1;
        }
    };
    match runtime.block_on(async move {
        let service = InertMcpServer { name }
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|error| error.to_string())?;
        service
            .waiting()
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }) {
        Ok(()) => 0,
        Err(_) => 0,
    }
}

#[derive(Clone)]
struct LunaMcpStdioProxy {
    upstream: Peer<RoleClient>,
    info: ServerConfig,
    underscore_tool_names: bool,
    alias_to_upstream: Arc<RwLock<HashMap<String, String>>>,
}

impl LunaMcpStdioProxy {
    fn translate_tools(&self, mut result: ListToolsResult) -> ListToolsResult {
        if !self.underscore_tool_names {
            return result;
        }
        let mut mapping = self.alias_to_upstream.write().ok();
        for tool in &mut result.tools {
            let original = tool.name.to_string();
            let alias = original.replace('.', "_");
            if let Some(map) = mapping.as_mut() {
                map.insert(alias.clone(), original.clone());
            }
            if alias != original {
                tool.name = alias.clone().into();
                if let Some(description) = tool.description.as_ref() {
                    tool.description = Some(description.replace(&original, &alias).into());
                }
            }
        }
        result
    }

    async fn resolve_upstream_tool_name(&self, name: &str) -> String {
        if !self.underscore_tool_names {
            return name.to_string();
        }
        if let Ok(map) = self.alias_to_upstream.read()
            && let Some(original) = map.get(name)
        {
            return original.clone();
        }
        if let Ok(result) = self.upstream.list_tools(None).await {
            let _ = self.translate_tools(result);
            if let Ok(map) = self.alias_to_upstream.read()
                && let Some(original) = map.get(name)
            {
                return original.clone();
            }
        }
        name.to_string()
    }
}

pub(crate) fn rewrite_dotted_tool_names_for_agy(text: &str) -> String {
    let mut rewritten = text.to_string();
    for (from, to) in [
        ("terminal.runtime.execution.cancel", "terminal_runtime_execution_cancel"),
        ("terminal.runtime.execution.read", "terminal_runtime_execution_read"),
        ("terminal.runtime.execution.wait", "terminal_runtime_execution_wait"),
        ("terminal.runtime.screen.snapshot", "terminal_runtime_screen_snapshot"),
        ("terminal.runtime.output.read", "terminal_runtime_output_read"),
        ("terminal.runtime.output.wait", "terminal_runtime_output_wait"),
        ("terminal.runtime.flow.set", "terminal_runtime_flow_set"),
        ("terminal.runtime.interrupt", "terminal_runtime_interrupt"),
        ("terminal.runtime.interact", "terminal_runtime_interact"),
        ("terminal.runtime.resize", "terminal_runtime_resize"),
        ("terminal.runtime.write", "terminal_runtime_write"),
        ("terminal.runtime.close", "terminal_runtime_close"),
        ("terminal.runtime.*", "terminal_runtime_*"),
        ("terminal.runtimes.list", "terminal_runtimes_list"),
        ("terminal.targets.list", "terminal_targets_list"),
        ("settings.appearance.get", "settings_appearance_get"),
        ("settings.terminal.set", "settings_terminal_set"),
        ("settings.theme.set", "settings_theme_set"),
        ("database.pane.snapshot", "database_pane_snapshot"),
        ("database.pane.fill", "database_pane_fill"),
        ("database.pane.click", "database_pane_click"),
        ("tunnel.profiles.list", "tunnel_profiles_list"),
        ("mux.sessions.list", "mux_sessions_list"),
        ("mux.session.update", "mux_session_update"),
        ("mux.panes.list", "mux_panes_list"),
        ("mux.pane.create", "mux_pane_create"),
        ("mux.pane.update", "mux_pane_update"),
        ("mux.layout.set", "mux_layout_set"),
        ("diagnostics.repair", "diagnostics_repair"),
        ("diagnostics.run", "diagnostics_run"),
        ("connections.list", "connections_list"),
        ("databases.list", "databases_list"),
        ("agents.get_status", "agents_get_status"),
        ("agents.send_task", "agents_send_task"),
        ("agents.interrupt", "agents_interrupt"),
        ("agents.list", "agents_list"),
        ("agents.*", "agents_*"),
        ("transfer.enqueue", "transfer_enqueue"),
        ("transfer.cancel", "transfer_cancel"),
        ("transfers.list", "transfers_list"),
        ("tunnel.start", "tunnel_start"),
        ("tunnel.stop", "tunnel_stop"),
        ("tunnels.list", "tunnels_list"),
    ] {
        rewritten = rewritten.replace(from, to);
    }
    rewritten
}

impl ServerHandler for LunaMcpStdioProxy {
    fn get_info(&self) -> ServerConfig {
        self.info.clone()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let result = self.upstream.list_tools(request).await.map_err(proxy_error)?;
        Ok(self.translate_tools(result))
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        _context: RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.underscore_tool_names {
            let resolved = self.resolve_upstream_tool_name(request.name.as_ref()).await;
            request.name = resolved.into();
        }
        self.upstream
            .call_tool(request)
            .await
            .map(Into::into)
            .map_err(proxy_error)
    }
}

fn proxy_error(error: impl std::fmt::Display) -> McpError {
    McpError::internal_error(format!("Luna MCP 代理失败：{error}"), None)
}

async fn connect_upstream_proxy(
    endpoint: &str,
    token: &str,
    underscore_tool_names: bool,
) -> Result<(LunaMcpStdioProxy, tokio::task::JoinHandle<Result<rmcp::service::QuitReason, tokio::task::JoinError>>), String> {
    let mut upstream = None;
    let mut last_error = String::new();
    for attempt in 0..5u32 {
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(endpoint.to_string())
                .auth_header(token.to_string())
                .reinit_on_expired_session(true),
        );
        match ().serve(transport).await {
            Ok(service) => {
                upstream = Some(service);
                break;
            }
            Err(error) => {
                last_error = error.to_string();
                if attempt < 4 {
                    tokio::time::sleep(Duration::from_millis(250 * (1 << attempt).min(2000))).await;
                }
            }
        }
    }
    let upstream =
        upstream.ok_or_else(|| format!("Luna MCP proxy connect failed: {last_error}"))?;
    let peer = upstream.peer().clone();
    let peer_info = peer
        .peer_info()
        .ok_or_else(|| "Luna MCP 未返回初始化信息".to_string())?;
    let mut info = ServerConfig::new(peer_info.capabilities.clone())
        .with_protocol_version(peer_info.protocol_version.clone());
    if let Some(server_info) = peer_info.server_info.clone() {
        info = info.with_server_info(server_info);
    }
    if let Some(instructions) = peer_info.instructions.clone() {
        let instructions = if underscore_tool_names {
            rewrite_dotted_tool_names_for_agy(&instructions)
        } else {
            instructions
        };
        info = info.with_instructions(instructions);
    }
    let upstream_task = tokio::spawn(async move { upstream.waiting().await });
    Ok((
        LunaMcpStdioProxy {
            upstream: peer,
            info,
            underscore_tool_names,
            alias_to_upstream: Arc::new(RwLock::new(HashMap::new())),
        },
        upstream_task,
    ))
}

async fn run_proxy(underscore_tool_names: bool) -> Result<(), String> {
    let endpoint = std::env::var("LUNA_MUX_MCP_ENDPOINT")
        .map_err(|_| "缺少 LUNA_MUX_MCP_ENDPOINT".to_string())?;
    if !crate::runtime_env::is_loopback_http_endpoint(&endpoint) {
        return Err("LUNA_MUX_MCP_ENDPOINT 必须指向本机回环地址".into());
    }
    let token = std::env::var(MCP_AUTHORIZATION_ENV)
        .map_err(|_| format!("缺少 {MCP_AUTHORIZATION_ENV}"))?;
    let (proxy, upstream_task) =
        connect_upstream_proxy(&endpoint, &token, underscore_tool_names).await?;
    let downstream = proxy
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|error| error.to_string())?;
    downstream
        .waiting()
        .await
        .map_err(|error| error.to_string())?;
    upstream_task.abort();
    Ok(())
}

pub(crate) async fn bridge_remote_luna_mcp<S>(
    mut stream: S,
    expected_token: &str,
    local_endpoint: &str,
    local_auth_token: &str,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let preamble = tokio::time::timeout(Duration::from_secs(5), async {
        let mut preamble = Vec::with_capacity(128);
        loop {
            if preamble.len() >= 512 {
                return Err("远程 Luna MCP 认证信息过长".to_string());
            }
            let byte = stream.read_u8().await.map_err(|error| error.to_string())?;
            if byte == b'\n' {
                break;
            }
            if byte != b'\r' {
                preamble.push(byte);
            }
        }
        Ok(preamble)
    })
    .await
    .map_err(|_| "远程 Luna MCP 认证超时".to_string())??;
    let expected = format!("{REMOTE_LUNA_MCP_BRIDGE_PREAMBLE}{expected_token}");
    if !crate::runtime_env::constant_time_eq(&preamble, expected.as_bytes()) {
        return Err("远程 Luna MCP 认证失败".into());
    }
    let (proxy, upstream_task) =
        connect_upstream_proxy(local_endpoint, local_auth_token, true).await?;
    let (reader, writer) = tokio::io::split(stream);
    let downstream = proxy
        .serve((reader, writer))
        .await
        .map_err(|error| error.to_string())?;
    let result = downstream
        .waiting()
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
    upstream_task.abort();
    result
}

pub fn try_run_luna_mcp_proxy(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("mcp")
        || args.get(2).map(String::as_str) != Some("luna")
    {
        return None;
    }
    let inert_when_unmanaged = args
        .iter()
        .skip(3)
        .any(|arg| arg == "--inert-when-unmanaged");
    let underscore_tool_names = args
        .iter()
        .skip(3)
        .any(|arg| arg == "--underscore-tool-names");
    if inert_when_unmanaged {
        let has_endpoint = std::env::var("LUNA_MUX_MCP_ENDPOINT")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        let has_token = std::env::var(MCP_AUTHORIZATION_ENV)
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        if !has_endpoint || !has_token {
            return Some(run_inert_mcp_stdio("luna-mux"));
        }
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动 Luna MCP 代理 Runtime：{error}");
            return Some(1);
        }
    };
    match runtime.block_on(run_proxy(underscore_tool_names)) {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("无法启动 Luna MCP 代理：{error}");
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_unrelated_child_process_modes() {
        assert_eq!(
            try_run_luna_mcp_proxy(&["luna-mux".into(), "mcp".into(), "browser".into()]),
            None
        );
        assert_eq!(try_run_luna_mcp_proxy(&["luna-mux".into()]), None);
    }

    #[tokio::test]
    async fn inert_mcp_server_initializes_and_lists_zero_tools() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let task = tokio::spawn(async move {
            let service = InertMcpServer { name: "luna-mux" }
                .serve((server_read, server_write))
                .await
                .unwrap();
            let _ = service.waiting().await;
        });

        client
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            )
            .await
            .unwrap();
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut lines = BufReader::new(client_read).lines();
        let init_line = lines.next_line().await.unwrap().unwrap();
        let init: serde_json::Value = serde_json::from_str(&init_line).unwrap();
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "luna-mux");

        client_write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
            )
            .await
            .unwrap();
        let tools_line = lines.next_line().await.unwrap().unwrap();
        let tools: serde_json::Value = serde_json::from_str(&tools_line).unwrap();
        assert_eq!(tools["id"], 2);
        assert_eq!(tools["result"]["tools"], serde_json::json!([]));

        drop(client_write);
        drop(lines);
        task.abort();
    }

    #[tokio::test]
    async fn remote_luna_mcp_bridge_rejects_wrong_token() {
        use tokio::io::AsyncWriteExt;

        let (mut client, server) = tokio::io::duplex(1024);
        let writer = tokio::spawn(async move {
            client
                .write_all(b"LUNA_MUX_LUNA_MCP_V1 wrong-token\n")
                .await
                .unwrap();
        });
        let error = bridge_remote_luna_mcp(
            server,
            "expected-token",
            "http://127.0.0.1:0/mcp",
            "auth-token",
        )
        .await
        .unwrap_err();
        writer.await.unwrap();
        assert_eq!(error, "远程 Luna MCP 认证失败");
    }

    #[test]
    fn rewrites_dotted_tool_names_for_agy_instructions() {
        let text = "Use terminal.targets.list, mux.pane.create, agents.get_status, and settings.theme.set.";
        let rewritten = rewrite_dotted_tool_names_for_agy(text);
        assert_eq!(
            rewritten,
            "Use terminal_targets_list, mux_pane_create, agents_get_status, and settings_theme_set."
        );
    }
}
