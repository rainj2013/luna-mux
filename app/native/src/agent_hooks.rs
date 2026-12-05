use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    future::Future,
    io::Read,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    agent_adapters,
    terminal_runtime_contract::{
        TerminalManagedAgentContext, TerminalRuntimeContext, TerminalRuntimeOutputEvent,
    },
};

const EVENT_CAPACITY: usize = 2048;
const MAX_HOOK_BYTES: usize = 1024 * 1024;
const TERMINAL_ACTIVITY_INTERVAL: Duration = Duration::from_secs(3);
const TERMINAL_SIGNAL_INTERVAL: Duration = Duration::from_secs(1);
const HOOK_FORWARD_ATTEMPTS: usize = 3;
const HOOK_FORWARD_TIMEOUT: Duration = Duration::from_secs(5);
const BROWSER_HOOK_FORWARD_TIMEOUT: Duration = Duration::from_secs(25);
const HOOK_FORWARD_RETRY_DELAY: Duration = Duration::from_millis(150);
const RUNTIME_EXIT_HOOK_GRACE_PERIOD: Duration = Duration::from_secs(2);
const AGENT_ADAPTER_HEADER: &str = "x-luna-mux-agent-adapter";
const AGENT_PROCESS_ID_HEADER: &str = "x-luna-mux-agent-process-id";
const HOOK_AUTH_FILE_EXTENSION: &str = "json";
const HOOK_AUTH_MAX_AGE_SECS: i64 = 24 * 60 * 60;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum PersistedHookAuthorization {
    Agent {
        token: String,
        context: TerminalManagedAgentContext,
        #[serde(default)]
        created_at: Option<i64>,
    },
    Bootstrap {
        token: String,
        context: TerminalRuntimeContext,
        #[serde(default)]
        created_at: Option<i64>,
    },
}

impl PersistedHookAuthorization {
    fn token(&self) -> &str {
        match self {
            Self::Agent { token, .. } | Self::Bootstrap { token, .. } => token,
        }
    }

    fn runtime_id(&self) -> &str {
        match self {
            Self::Agent { context, .. } => &context.runtime_id,
            Self::Bootstrap { context, .. } => &context.runtime_id,
        }
    }

    fn is_expired(&self, now_epoch_secs: i64) -> bool {
        let Some(created_at) = (match self {
            Self::Agent { created_at, .. } | Self::Bootstrap { created_at, .. } => *created_at,
        }) else {
            return false;
        };
        now_epoch_secs.saturating_sub(created_at) > HOOK_AUTH_MAX_AGE_SECS
    }
}

fn hook_auth_file_path(directory: &std::path::Path, token: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    directory.join(format!("{hex}.{HOOK_AUTH_FILE_EXTENSION}"))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ManagedAgentStatus {
    Working,
    Waiting,
    Completed,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ManagedAgentWaitingReason {
    Input,
    Permission,
    External,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ManagedAgentEvidence {
    StructuredHook,
    TerminalHeuristic,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedAgentEvent {
    pub sequence: u64,
    pub timestamp: String,
    pub context: TerminalManagedAgentContext,
    pub adapter_id: String,
    pub agent_session_id: Option<String>,
    pub agent_turn_id: Option<String>,
    pub hook_event_name: String,
    pub status: ManagedAgentStatus,
    pub waiting_reason: Option<ManagedAgentWaitingReason>,
    pub evidence: ManagedAgentEvidence,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedAgentSnapshot {
    pub context: TerminalManagedAgentContext,
    pub status: ManagedAgentStatus,
    pub waiting_reason: Option<ManagedAgentWaitingReason>,
    pub last_activity: Option<String>,
    pub latest_sequence: Option<u64>,
    pub evidence: Option<ManagedAgentEvidence>,
}

type AgentEventSink = Arc<dyn Fn(ManagedAgentEvent) + Send + Sync>;
type BrowserEnsureFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
type BrowserEnsure = Arc<dyn Fn(String) -> BrowserEnsureFuture + Send + Sync>;

#[derive(Default)]
struct AgentEventBuffer {
    next_sequence: u64,
    events: VecDeque<ManagedAgentEvent>,
}

pub struct AgentHookService {
    endpoint: RwLock<String>,
    agents: RwLock<HashMap<String, TerminalManagedAgentContext>>,
    bootstrap_tokens: RwLock<HashMap<String, TerminalRuntimeContext>>,
    agent_sessions: RwLock<HashMap<(String, String), String>>,
    title_sources: RwLock<HashMap<String, crate::agent_session_title::AgentSessionTitleSource>>,
    events: Mutex<AgentEventBuffer>,
    structured_agents: Mutex<HashSet<String>>,
    terminal_signals: Mutex<HashMap<(String, String), Instant>>,
    dsh_status: Mutex<HashMap<String, crate::dsh_tui_status::Decoder>>,
    event_sink: RwLock<Option<AgentEventSink>>,
    browser_ensure: RwLock<Option<BrowserEnsure>>,
    persistence_root: Option<PathBuf>,
    cancellation: CancellationToken,
}

impl AgentHookService {
    pub fn new() -> Arc<Self> {
        let persistence_root = if cfg!(test) {
            None
        } else {
            Some(crate::runtime_env::hook_auth_dir())
        };
        Self::with_persistence_root(persistence_root)
    }

    fn with_persistence_root(persistence_root: Option<PathBuf>) -> Arc<Self> {
        let service = Arc::new(Self {
            endpoint: RwLock::new(String::new()),
            agents: RwLock::new(HashMap::new()),
            bootstrap_tokens: RwLock::new(HashMap::new()),
            agent_sessions: RwLock::new(HashMap::new()),
            title_sources: RwLock::new(HashMap::new()),
            events: Mutex::new(AgentEventBuffer::default()),
            structured_agents: Mutex::new(HashSet::new()),
            terminal_signals: Mutex::new(HashMap::new()),
            dsh_status: Mutex::new(HashMap::new()),
            event_sink: RwLock::new(None),
            browser_ensure: RwLock::new(None),
            persistence_root,
            cancellation: CancellationToken::new(),
        });
        service.restore_persisted_authorizations();
        service
    }

    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .map_err(|error| error.to_string())?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        let address = listener.local_addr().map_err(|error| error.to_string())?;
        *self
            .endpoint
            .write()
            .map_err(|_| "Agent Hook 地址锁已损坏")? =
            format!("http://127.0.0.1:{}/v1/hooks", address.port());
        let service = self.clone();
        let cancel = self.cancellation.clone();
        tauri::async_runtime::spawn(async move {
            let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                return;
            };
            let app = Router::new()
                .route("/v1/hooks", post(receive_hook))
                .with_state(service);
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(cancel.cancelled_owned())
                .await;
        });
        Ok(())
    }

    pub fn shutdown(&self) {
        self.cancellation.cancel();
    }

    pub fn set_event_sink(&self, sink: AgentEventSink) {
        *self
            .event_sink
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
    }

    pub fn set_browser_ensure(&self, ensure: BrowserEnsure) {
        *self
            .browser_ensure
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ensure);
    }

    async fn ensure_browser(&self, mux_session_id: &str) -> Result<(), String> {
        let ensure = self
            .browser_ensure
            .read()
            .map_err(|_| "Browser 自动启动状态已损坏".to_string())?
            .clone()
            .ok_or_else(|| "Browser 自动启动服务尚未就绪".to_string())?;
        ensure(mux_session_id.to_string()).await
    }

    pub fn issue_token(&self, context: TerminalManagedAgentContext) -> Result<String, String> {
        let token = format!("lmxh_{}", Uuid::new_v4().simple());
        self.agents
            .write()
            .map_err(|_| "Agent Hook 授权锁已损坏")?
            .insert(token.clone(), context.clone());
        self.persist_authorization(PersistedHookAuthorization::Agent {
            token: token.clone(),
            context,
            created_at: Some(chrono::Utc::now().timestamp()),
        });
        Ok(token)
    }

    pub fn issue_bootstrap_token(&self, context: TerminalRuntimeContext) -> Result<String, String> {
        let token = format!("lmxb_{}", Uuid::new_v4().simple());
        self.bootstrap_tokens
            .write()
            .map_err(|_| "Agent Hook 启动授权锁已损坏")?
            .insert(token.clone(), context.clone());
        self.persist_authorization(PersistedHookAuthorization::Bootstrap {
            token: token.clone(),
            context,
            created_at: Some(chrono::Utc::now().timestamp()),
        });
        Ok(token)
    }

    pub fn revoke_token(&self, token: &str) {
        if let Ok(mut agents) = self.agents.write() {
            agents.retain(|key, _| key != token && !key.starts_with(&format!("{token}:")));
        }
        if let Ok(mut tokens) = self.bootstrap_tokens.write() {
            tokens.remove(token);
        }
        self.remove_persisted_authorization(token);
    }

    pub fn revoke_runtime(&self, runtime_id: &str) {
        if let Ok(mut sources) = self.title_sources.write() {
            sources.retain(|_, source| source.runtime_id != runtime_id);
        }
        self.prune_persisted_authorizations(runtime_id);
        if let Ok(mut tokens) = self.bootstrap_tokens.write() {
            tokens.retain(|_, context| context.runtime_id != runtime_id);
        }
        let _session_agents = self
            .agent_sessions
            .write()
            .map(|mut sessions| {
                let keys = sessions
                    .keys()
                    .filter(|(runtime, _)| runtime == runtime_id)
                    .cloned()
                    .collect::<Vec<_>>();
                keys.into_iter()
                    .filter_map(|key| sessions.remove(&key))
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        let contexts = if let Ok(mut agents) = self.agents.write() {
            let contexts = agents
                .values()
                .filter(|context| context.runtime_id == runtime_id)
                .cloned()
                .collect::<Vec<_>>();
            agents.retain(|_, context| context.runtime_id != runtime_id);
            contexts
        } else {
            Vec::new()
        };
        let mut recorded_agents = std::collections::HashSet::new();
        for context in contexts {
            if recorded_agents.insert(context.agent_id.clone()) {
                self.record(context, json!({ "hook_event_name": "RuntimeExit" }));
            }
        }
        if let Ok(mut structured) = self.structured_agents.lock() {
            structured.retain(|agent_id| !recorded_agents.contains(agent_id));
        }
        if let Ok(mut signals) = self.terminal_signals.lock() {
            signals.retain(|(id, _), _| id != runtime_id);
        }
        if let Ok(mut decoders) = self.dsh_status.lock() {
            decoders.remove(runtime_id);
        }
    }

    /// Keep hook authorization alive briefly after the PTY reports exit.
    ///
    /// Claude can dispatch its final `SessionEnd` HTTP hook concurrently with
    /// terminal teardown. Revoking synchronously makes that valid in-flight
    /// request race the runtime exit event and surface an HTTP 401 in Claude.
    pub fn revoke_runtime_after_exit(self: &Arc<Self>, runtime_id: String) {
        self.revoke_runtime_after(runtime_id, RUNTIME_EXIT_HOOK_GRACE_PERIOD);
    }

    fn revoke_runtime_after(self: &Arc<Self>, runtime_id: String, delay: Duration) {
        let service = self.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(delay).await;
            service.revoke_runtime(&runtime_id);
        });
    }

    fn persist_authorization(&self, authorization: PersistedHookAuthorization) {
        let Some(directory) = self.persistence_root.as_deref() else {
            return;
        };
        let result = (|| -> Result<(), String> {
            crate::runtime_env::create_private_dir_all(directory)?;
            let path = hook_auth_file_path(directory, authorization.token());
            let contents = serde_json::to_vec(&authorization).map_err(|error| error.to_string())?;
            crate::runtime_env::write_private_file(&path, &contents)?;
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("Unable to persist Luna Mux hook authorization: {error}");
        }
    }

    fn restore_persisted_authorizations(&self) {
        let Some(directory) = self.persistence_root.as_deref() else {
            return;
        };
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        let now = chrono::Utc::now().timestamp();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some(HOOK_AUTH_FILE_EXTENSION) {
                continue;
            }
            let Ok(contents) = fs::read(&path) else {
                continue;
            };
            let Ok(authorization) = serde_json::from_slice::<PersistedHookAuthorization>(&contents)
            else {
                let _ = fs::remove_file(&path);
                continue;
            };
            if authorization.is_expired(now) {
                let _ = fs::remove_file(&path);
                continue;
            }
            match authorization {
                PersistedHookAuthorization::Agent { token, context, .. } => {
                    if let Ok(mut agents) = self.agents.write() {
                        agents.insert(token, context);
                    }
                }
                PersistedHookAuthorization::Bootstrap { token, context, .. } => {
                    if let Ok(mut tokens) = self.bootstrap_tokens.write() {
                        tokens.insert(token, context);
                    }
                }
            }
        }
    }

    fn remove_persisted_authorization(&self, token: &str) {
        let Some(directory) = self.persistence_root.as_deref() else {
            return;
        };
        let hashed_path = hook_auth_file_path(directory, token);
        let _ = fs::remove_file(hashed_path);
        // Clean up any legacy pre-hash file name.
        let legacy_path = directory.join(format!("{token}.{HOOK_AUTH_FILE_EXTENSION}"));
        let _ = fs::remove_file(legacy_path);
    }

    fn prune_persisted_authorizations(&self, runtime_id: &str) {
        let Some(directory) = self.persistence_root.as_deref() else {
            return;
        };
        let Ok(entries) = fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some(HOOK_AUTH_FILE_EXTENSION) {
                continue;
            }
            let Ok(contents) = fs::read(&path) else {
                continue;
            };
            let Ok(authorization) = serde_json::from_slice::<PersistedHookAuthorization>(&contents)
            else {
                continue;
            };
            if authorization.runtime_id() == runtime_id {
                let _ = fs::remove_file(&path);
            }
        }
    }

    fn register_bootstrap_process(
        &self,
        token: &str,
        process_id: &str,
        context: &TerminalRuntimeContext,
        adapter_id: Option<&str>,
    ) -> Result<TerminalManagedAgentContext, String> {
        let identity = format!("{token}:process:{process_id}");
        self.resolve_bootstrap_agent(identity, context, adapter_id)
    }

    /// Returns every agent bound to a token, regardless of which lookup key
    /// (bare token, session, or process) currently aliases it.
    fn agents_for_token(&self, token: &str) -> Vec<TerminalManagedAgentContext> {
        self.agents
            .read()
            .map(|agents| {
                agents
                    .iter()
                    .filter(|(key, _)| {
                        key.as_str() == token || key.starts_with(&format!("{token}:"))
                    })
                    .map(|(_, context)| context.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    /// Removes an agent and every alias (token/session/process keys), its
    /// session bindings, and its structured-hook marker. This is the single
    /// cleanup path so an exit can never leave an orphan key behind.
    fn remove_agent_by_id(&self, agent_id: &str) {
        if let Ok(mut sources) = self.title_sources.write() {
            sources.remove(agent_id);
        }
        if let Ok(mut agents) = self.agents.write() {
            agents.retain(|_, context| context.agent_id != agent_id);
        }
        if let Ok(mut sessions) = self.agent_sessions.write() {
            sessions.retain(|_, id| id.as_str() != agent_id);
        }
        if let Ok(mut structured) = self.structured_agents.lock() {
            structured.remove(agent_id);
        }
    }

    /// Creates or resolves the managed agent for a bootstrap identity. A single
    /// terminal runtime owns at most one agent: when a previous run left a stale
    /// binding (for example after an interrupted exit), the existing agent is
    /// reused instead of minting a second `agent_id` for the same pane.
    fn resolve_bootstrap_agent(
        &self,
        identity: String,
        context: &TerminalRuntimeContext,
        adapter_id: Option<&str>,
    ) -> Result<TerminalManagedAgentContext, String> {
        let mut agents = self
            .agents
            .write()
            .map_err(|_| "Agent Hook 授权锁已损坏".to_string())?;
        if let Some(agent) = agents.get(&identity).cloned() {
            return Ok(agent);
        }
        if let Some(agent) = agents
            .values()
            .find(|candidate| candidate.runtime_id == context.runtime_id)
            .cloned()
        {
            agents.insert(identity, agent.clone());
            return Ok(agent);
        }
        let agent = bootstrap_agent_context(context, adapter_id);
        agents.insert(identity, agent.clone());
        Ok(agent)
    }

    pub fn endpoint(&self) -> Result<String, String> {
        let endpoint = self
            .endpoint
            .read()
            .map_err(|_| "Agent Hook 地址锁已损坏")?
            .clone();
        if endpoint.is_empty() {
            Err("Agent Hook 服务尚未启动".into())
        } else {
            Ok(endpoint)
        }
    }

    /// Returns a token for an active runtime only for an in-process diagnostic
    /// probe. The token is never serialized or logged.
    pub(crate) fn diagnostic_token_for_runtime(&self, runtime_id: &str) -> Option<String> {
        self.agents
            .read()
            .ok()?
            .iter()
            .find(|(_, context)| context.runtime_id == runtime_id)
            .map(|(token, _)| token.clone())
            .or_else(|| {
                self.bootstrap_tokens
                    .read()
                    .ok()?
                    .iter()
                    .find(|(_, context)| context.runtime_id == runtime_id)
                    .map(|(token, _)| token.clone())
            })
    }

    pub fn events(&self) -> Vec<ManagedAgentEvent> {
        self.events
            .lock()
            .map(|events| events.events.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn title_source(
        &self,
        runtime_id: &str,
        pane_id: &str,
    ) -> Option<crate::agent_session_title::AgentSessionTitleSource> {
        let active = self.agents.read().ok()?;
        let sources = self.title_sources.read().ok()?;
        active
            .values()
            .filter(|context| context.runtime_id == runtime_id && context.pane_id == pane_id)
            .find_map(|context| sources.get(&context.agent_id).cloned())
    }

    pub fn snapshots(&self) -> Vec<ManagedAgentSnapshot> {
        let contexts = self
            .agents
            .read()
            .map(|agents| agents.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let events = self.events();
        let mut seen_agents = HashSet::new();
        let mut snapshots = contexts
            .into_iter()
            .filter(|context| seen_agents.insert(context.agent_id.clone()))
            .map(|context| {
                let latest = events
                    .iter()
                    .rev()
                    .find(|event| event.context.agent_id == context.agent_id);
                ManagedAgentSnapshot {
                    context,
                    status: latest
                        .map(|event| event.status.clone())
                        .unwrap_or(ManagedAgentStatus::Working),
                    waiting_reason: latest.and_then(|event| event.waiting_reason.clone()),
                    last_activity: latest.map(|event| event.timestamp.clone()),
                    latest_sequence: latest.map(|event| event.sequence),
                    evidence: latest.map(|event| event.evidence.clone()),
                }
            })
            .collect::<Vec<_>>();
        snapshots.sort_by(|left, right| left.context.agent_id.cmp(&right.context.agent_id));
        snapshots
    }

    fn authenticate(
        &self,
        headers: &HeaderMap,
        session_id: Option<&str>,
        process_id: Option<&str>,
    ) -> Option<HookAuthorization> {
        let token = headers
            .get(axum::http::header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")?;
        if let Some((token_key, context)) = self.authenticate_token(token, session_id, process_id) {
            return Some(HookAuthorization::Agent {
                token: token.to_string(),
                token_key,
                context,
            });
        }
        self.bootstrap_tokens
            .read()
            .ok()?
            .get(token)
            .cloned()
            .map(|context| HookAuthorization::Bootstrap {
                token: token.into(),
                context,
            })
    }

    fn authenticate_token(
        &self,
        token: &str,
        session_id: Option<&str>,
        process_id: Option<&str>,
    ) -> Option<(String, TerminalManagedAgentContext)> {
        let agents = self.agents.read().ok()?;
        let session_key = session_id.map(|session_id| format!("{token}:{session_id}"));
        if let Some(key) = session_key
            && let Some(context) = agents.get(&key)
        {
            return Some((key, context.clone()));
        }
        let process_key = process_id.map(|process_id| format!("{token}:process:{process_id}"));
        if let Some(key) = process_key
            && let Some(context) = agents.get(&key)
        {
            return Some((key, context.clone()));
        }
        agents
            .get(token)
            .cloned()
            .map(|context| (token.to_string(), context))
    }

    pub fn record_terminal_output(&self, output: &TerminalRuntimeOutputEvent) {
        let contexts = self
            .agents
            .read()
            .map(|agents| {
                agents
                    .values()
                    .filter(|context| context.runtime_id == output.runtime_id)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if contexts.is_empty() {
            return;
        }
        let dsh = contexts
            .iter()
            .filter(|context| {
                agent_adapters::adapter_id_for_profile(&context.launch_profile_id)
                    == Some(agent_adapters::DSH_TUI_ADAPTER_ID)
            })
            .map(|context| (context.agent_id.clone(), context.clone()))
            .collect::<HashMap<_, _>>();
        // OSC has no process identity: never apply a report to ambiguous nested
        // agents. Only an already authenticated lifecycle can establish a target.
        if dsh.len() == 1 {
            let context = dsh.into_values().next().expect("one dsh context");
            let reports = self
                .dsh_status
                .lock()
                .map(|mut decoders| {
                    decoders
                        .entry(output.runtime_id.clone())
                        .or_default()
                        .feed(&output.data)
                })
                .unwrap_or_default();
            for report in reports {
                use crate::dsh_tui_status::Status;
                let hook = match report {
                    Status::Idle => "DshTuiIdle",
                    Status::Working => "DshTuiWorking",
                    Status::Permission => "DshTuiPermission",
                    Status::Input => "DshTuiQuestion",
                    Status::External => "DshTuiAuth",
                    Status::Done => "DshTuiDone",
                    Status::Error => "DshTuiError",
                };
                self.record_event(
                    context.clone(),
                    hook.into(),
                    None,
                    None,
                    None,
                    ManagedAgentEvidence::TerminalHeuristic,
                );
            }
        }
        let structured = self
            .structured_agents
            .lock()
            .map(|agents| agents.clone())
            .unwrap_or_default();
        let signal = terminal_signal(&output.data);
        let interval = if signal == "TerminalActivity" {
            TERMINAL_ACTIVITY_INTERVAL
        } else {
            TERMINAL_SIGNAL_INTERVAL
        };
        let now = Instant::now();
        let should_record = self
            .terminal_signals
            .lock()
            .map(|mut signals| {
                let key = (output.runtime_id.clone(), signal.to_string());
                if signals
                    .get(&key)
                    .is_some_and(|previous| now.duration_since(*previous) < interval)
                {
                    false
                } else {
                    signals.insert(key, now);
                    true
                }
            })
            .unwrap_or(false);
        if !should_record {
            return;
        }
        let mut recorded_agents = HashSet::new();
        for context in contexts {
            if !structured.contains(&context.agent_id)
                && recorded_agents.insert(context.agent_id.clone())
            {
                self.record_event(
                    context,
                    signal.into(),
                    None,
                    None,
                    None,
                    ManagedAgentEvidence::TerminalHeuristic,
                );
            }
        }
    }

    fn record(&self, context: TerminalManagedAgentContext, payload: Value) -> ManagedAgentEvent {
        let hook_event_name = payload
            .get("hook_event_name")
            .and_then(Value::as_str)
            .unwrap_or("InvalidHookPayload")
            .to_string();
        if let Ok(mut sources) = self.title_sources.write() {
            let incoming_session = payload.get("session_id").and_then(Value::as_str);
            let stale_session = hook_event_name != "SessionStart"
                && incoming_session.is_some_and(|session| {
                    sources
                        .get(&context.agent_id)
                        .is_some_and(|source| source.session_id != session)
                });
            if matches!(
                hook_event_name.as_str(),
                "SessionEnd" | "AgentProcessStart" | "AgentProcessExit" | "RuntimeExit"
            ) && !stale_session
            {
                sources.remove(&context.agent_id);
            } else if !matches!(hook_event_name.as_str(), "SubagentStart" | "SubagentStop")
                && !stale_session
                && (hook_event_name == "SessionStart" || sources.contains_key(&context.agent_id))
                && let Some(session_id) = payload.get("session_id").and_then(Value::as_str)
            {
                let source = sources.entry(context.agent_id.clone()).or_insert_with(|| {
                    crate::agent_session_title::AgentSessionTitleSource {
                        runtime_id: context.runtime_id.clone(),
                        pane_id: context.pane_id.clone(),
                        adapter_id: agent_adapters::adapter_id_for_profile(
                            &context.launch_profile_id,
                        )
                        .unwrap_or(agent_adapters::CODEX_ADAPTER_ID)
                        .into(),
                        session_id: session_id.into(),
                        transcript_path: None,
                        cwd: None,
                    }
                });
                if source.session_id != session_id {
                    source.session_id = session_id.into();
                    source.transcript_path = None;
                    source.cwd = None;
                }
                if let Some(path) = payload
                    .get("transcript_path")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
                {
                    source.transcript_path = Some(path.into());
                }
                if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                    source.cwd = Some(cwd.into());
                }
            }
        }
        if let Ok(mut agents) = self.structured_agents.lock() {
            agents.insert(context.agent_id.clone());
        }
        if matches!(
            hook_event_name.as_str(),
            "AgentProcessStart" | "AgentProcessExit"
        ) && agent_adapters::adapter_id_for_profile(&context.launch_profile_id)
            == Some(agent_adapters::DSH_TUI_ADAPTER_ID)
            && let Ok(mut decoders) = self.dsh_status.lock()
        {
            decoders.remove(&context.runtime_id);
        }
        self.record_event(
            context,
            hook_event_name,
            payload
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            Some(&payload),
            ManagedAgentEvidence::StructuredHook,
        )
    }

    fn record_event(
        &self,
        context: TerminalManagedAgentContext,
        hook_event_name: String,
        agent_session_id: Option<String>,
        agent_turn_id: Option<String>,
        payload: Option<&Value>,
        evidence: ManagedAgentEvidence,
    ) -> ManagedAgentEvent {
        let adapter_id = agent_adapters::adapter_id_for_profile(&context.launch_profile_id)
            .unwrap_or(agent_adapters::CODEX_ADAPTER_ID)
            .to_string();
        let (status, waiting_reason) =
            status_for_hook_with_payload(&hook_event_name, &adapter_id, payload);
        let mut events = self.events.lock().expect("agent event buffer lock");
        let event = ManagedAgentEvent {
            sequence: events.next_sequence,
            timestamp: chrono::Utc::now().to_rfc3339(),
            context,
            adapter_id,
            agent_session_id,
            agent_turn_id,
            hook_event_name,
            status,
            waiting_reason,
            evidence,
        };
        events.next_sequence = events.next_sequence.saturating_add(1);
        events.events.push_back(event.clone());
        while events.events.len() > EVENT_CAPACITY {
            events.events.pop_front();
        }
        drop(events);
        if let Some(sink) = self
            .event_sink
            .read()
            .expect("agent event sink lock")
            .as_ref()
        {
            sink(event.clone());
        }
        event
    }
}

enum HookAuthorization {
    Agent {
        token: String,
        token_key: String,
        context: TerminalManagedAgentContext,
    },
    Bootstrap {
        token: String,
        context: TerminalRuntimeContext,
    },
}

fn bootstrap_agent_context(
    context: &TerminalRuntimeContext,
    adapter_id: Option<&str>,
) -> TerminalManagedAgentContext {
    TerminalManagedAgentContext {
        mux_session_id: context.mux_session_id.clone(),
        pane_id: context.pane_id.clone(),
        runtime_id: context.runtime_id.clone(),
        agent_id: format!("agent_{}", Uuid::new_v4().simple()),
        launch_profile_id: agent_adapters::automatic_profile_id(
            agent_adapters::normalize_adapter_id(adapter_id),
        ),
    }
}

fn terminal_signal(data: &str) -> &'static str {
    if data.contains("\x1b]") {
        "TerminalOsc"
    } else if data.contains('\x07') {
        "TerminalBell"
    } else {
        "TerminalActivity"
    }
}

fn browser_routing_hook_response(payload: &Value) -> Option<Value> {
    if payload.get("hook_event_name").and_then(Value::as_str) != Some("PreToolUse") {
        return None;
    }
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_resource_lifecycle_tool = tool_name.contains("agent_browser")
        && [
            "agent_browser_close",
            "agent_browser_connect",
            "agent_browser_dashboard_start",
            "agent_browser_dashboard_stop",
            "agent_browser_install",
            "agent_browser_upgrade",
            "agent_browser_plugin_add",
            "agent_browser_plugin_run",
            "agent_browser_chat",
        ]
        .iter()
        .any(|suffix| tool_name.ends_with(suffix));
    let uses_named_browser_session = tool_name.contains("agent_browser")
        && payload
            .get("tool_input")
            .and_then(|input| input.get("session"))
            .and_then(Value::as_str)
            .is_some_and(|session| !session.trim().is_empty());
    if uses_named_browser_session {
        return Some(json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "Use the Luna Mux injected default browser session and omit the session argument. Ordinary navigation must reuse the current bound page; use a tab tool in the default session only when a new tab is explicitly required."
            }
        }));
    }
    let command = payload
        .get("tool_input")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str);
    if !is_resource_lifecycle_tool && !command.is_some_and(shell_command_launches_browser) {
        return None;
    }
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": "Luna Mux owns Browser Resource process and connection lifecycle. Use the existing agent_browser connection and its page, tab, or window tools."
        }
    }))
}

fn is_agent_browser_tool(payload: &Value) -> bool {
    payload.get("hook_event_name").and_then(Value::as_str) == Some("PreToolUse")
        && payload
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.to_ascii_lowercase().contains("agent_browser"))
}

fn browser_start_failure_response(error: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!("Luna Mux 无法按需启动 Browser Resource：{error}")
        }
    })
}

fn shell_command_launches_browser(command: &str) -> bool {
    let command = command.trim().to_ascii_lowercase();
    let names_browser = [
        "chrome",
        "chromium",
        "msedge",
        "google chrome",
        "google-chrome",
    ]
    .iter()
    .any(|name| command.contains(name));
    if !names_browser {
        return false;
    }
    command.contains("start-process")
        || command.contains("--remote-debugging-port")
        || command.contains("cmd /c start")
        || command.contains("open -a")
        || command.starts_with("start ")
        || command.starts_with('&')
        || ["chrome", "chromium", "msedge", "google-chrome"]
            .iter()
            .any(|name| command.starts_with(name))
}

async fn receive_hook(
    State(service): State<Arc<AgentHookService>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if body.len() > MAX_HOOK_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "payloadTooLarge" })),
        ));
    }
    let mut payload: Value = serde_json::from_slice(&body).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalidJson" })),
        )
    })?;
    normalize_hook_payload(&mut payload);
    let session_id = payload.get("session_id").and_then(Value::as_str);
    let process_id = payload
        .get("luna_mux_process_id")
        .and_then(Value::as_str)
        .or_else(|| header_value(&headers, AGENT_PROCESS_ID_HEADER));
    let adapter_id = payload
        .get("agent_adapter")
        .and_then(Value::as_str)
        .or_else(|| header_value(&headers, AGENT_ADAPTER_HEADER));
    let authorization = service
        .authenticate(&headers, session_id, process_id)
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "unauthorized" })),
            )
        })?;
    if !payload.is_object()
        || payload
            .get("hook_event_name")
            .and_then(Value::as_str)
            .is_none()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalidHookPayload" })),
        ));
    }
    // The doctor uses a dedicated authenticated probe. It verifies the exact
    // token/context path without recording a fake agent lifecycle event.
    if header_value(&headers, "x-luna-mux-diagnostic") == Some("1") {
        return Ok(Json(json!({ "ok": true, "diagnostic": true })));
    }
    let mut hook_response = browser_routing_hook_response(&payload);
    let mux_session_id = match &authorization {
        HookAuthorization::Agent { context, .. } => context.mux_session_id.as_str(),
        HookAuthorization::Bootstrap { context, .. } => context.mux_session_id.as_str(),
    };
    if hook_response.is_none() && is_agent_browser_tool(&payload) {
        let ensure = service.ensure_browser(mux_session_id);
        match tokio::time::timeout(Duration::from_secs(20), ensure).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                hook_response = Some(browser_start_failure_response(&error));
            }
            Err(_) => {
                hook_response = Some(browser_start_failure_response(
                    "agent-browser warmup timed out after 20 seconds",
                ));
            }
        }
    }
    let event = match authorization {
        HookAuthorization::Agent {
            token,
            token_key,
            context,
        } => {
            let event = service.record(context.clone(), payload);
            if event.hook_event_name == "SessionStart"
                && let Some(session_id) = event.agent_session_id.as_deref()
            {
                if let Ok(mut agents) = service.agents.write() {
                    agents.insert(format!("{token}:{session_id}"), context.clone());
                }
                if let Ok(mut sessions) = service.agent_sessions.write() {
                    sessions.insert(
                        (context.runtime_id.clone(), session_id.to_string()),
                        context.agent_id.clone(),
                    );
                }
            }
            if event.hook_event_name == "SessionEnd" {
                // A SessionEnd only ends the current session. The process binding
                // and the structured-hook marker persist until AgentProcessExit so
                // a still-running agent is never reclassified as a terminal
                // heuristic (which would surface a second, duplicate agent).
                if token_key != token
                    && !token_key.contains(":process:")
                    && let Ok(mut agents) = service.agents.write()
                {
                    agents.remove(&token_key);
                }
                if let Some(session_id) = event.agent_session_id.as_deref() {
                    if let Ok(mut sessions) = service.agent_sessions.write() {
                        sessions.remove(&(context.runtime_id.clone(), session_id.to_string()));
                    }
                }
            }
            if event.hook_event_name == "AgentProcessExit" {
                service.remove_agent_by_id(&context.agent_id);
                // A bootstrap token belongs to the runtime, not the agent process:
                // it must survive so the pane can reconnect after a restart. Only
                // managed-agent authorizations are tied to the process lifetime.
                let is_bootstrap = service
                    .bootstrap_tokens
                    .read()
                    .is_ok_and(|tokens| tokens.contains_key(&token));
                if !is_bootstrap {
                    service.remove_persisted_authorization(&token);
                }
            }
            event
        }
        HookAuthorization::Bootstrap { token, context } => {
            let hook_event_name = payload.get("hook_event_name").and_then(Value::as_str);
            let is_recoverable_tool_event = matches!(
                hook_event_name,
                Some(
                    "PreToolUse"
                        | "PostToolUse"
                        | "PreInvocation"
                        | "PostInvocation"
                        | "UserPromptSubmit"
                        | "PermissionRequest"
                        | "SubagentStart"
                        | "SubagentStop"
                )
            );
            if !matches!(hook_event_name, Some("AgentProcessStart" | "SessionStart"))
                && is_recoverable_tool_event
            {
                let process_id = process_id
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "agentNotStarted" })),
                        )
                    })?;
                let agent = service
                    .register_bootstrap_process(&token, process_id, &context, adapter_id)
                    .map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "agentAuthUnavailable" })),
                        )
                    })?;
                let event = service.record(agent, payload);
                return Ok(Json(format_hook_receiver_response(&event, hook_response)));
            }
            if hook_event_name == Some("AgentProcessExit") {
                for agent in service.agents_for_token(&token) {
                    service.record(
                        agent.clone(),
                        json!({ "hook_event_name": "AgentProcessExit" }),
                    );
                    service.remove_agent_by_id(&agent.agent_id);
                }
                return Ok(Json(json!({ "ok": true })));
            }
            if !matches!(hook_event_name, Some("AgentProcessStart" | "SessionStart")) {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": "agentNotStarted" })),
                ));
            }
            let identity = if hook_event_name == Some("AgentProcessStart") {
                process_id
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| (format!("{token}:process:{value}"), None))
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "missingProcessId" })),
                        )
                    })?
            } else {
                let agent_session_id = session_id
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "missingSessionId" })),
                        )
                    })?;
                (
                    format!("{token}:{agent_session_id}"),
                    Some(agent_session_id.to_string()),
                )
            };
            let agent = service
                .resolve_bootstrap_agent(identity.0.clone(), &context, adapter_id)
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "agentAuthUnavailable" })),
                    )
                })?;
            if let Some(agent_session_id) = identity.1
                && let Ok(mut sessions) = service.agent_sessions.write()
            {
                sessions.insert(
                    (agent.runtime_id.clone(), agent_session_id),
                    agent.agent_id.clone(),
                );
            }
            service.record(agent, payload)
        }
    };
    Ok(Json(format_hook_receiver_response(&event, hook_response)))
}

fn format_hook_receiver_response(
    event: &ManagedAgentEvent,
    hook_response: Option<Value>,
) -> Value {
    if event.adapter_id == agent_adapters::AGY_ADAPTER_ID {
        return agy_hook_response(&event.hook_event_name, hook_response);
    }
    hook_response.unwrap_or_else(|| json!({ "sequence": event.sequence }))
}

fn agy_hook_response(hook_event_name: &str, hook_response: Option<Value>) -> Value {
    match hook_event_name {
        "SessionStart" => json!({
            "injectSteps": [
                {
                    "systemMessage": {
                        "systemMessage": crate::luna_mcp_proxy::rewrite_dotted_tool_names_for_agy(
                            crate::codex_shim::LUNA_MUX_BROWSER_INSTRUCTIONS
                        )
                    }
                }
            ]
        }),
        "PreToolUse" => {
            if let Some(response) = hook_response
                && let Some(output) = response.get("hookSpecificOutput")
                && output.get("permissionDecision").and_then(Value::as_str) == Some("deny")
            {
                return json!({
                    "decision": "deny",
                    "reason": output
                        .get("permissionDecisionReason")
                        .and_then(Value::as_str)
                        .unwrap_or("Luna Mux denied this tool call")
                });
            }
            json!({ "decision": "allow" })
        }
        _ => json!({}),
    }
}

fn agy_default_hook_output(event_name: Option<&str>) -> &'static str {
    if event_name == Some("PreToolUse") {
        r#"{"decision":"allow"}"#
    } else {
        "{}"
    }
}

#[cfg(test)]
fn status_for_hook(
    hook_event_name: &str,
    adapter_id: &str,
) -> (ManagedAgentStatus, Option<ManagedAgentWaitingReason>) {
    status_for_hook_with_payload(hook_event_name, adapter_id, None)
}

fn status_for_hook_with_payload(
    hook_event_name: &str,
    adapter_id: &str,
    payload: Option<&Value>,
) -> (ManagedAgentStatus, Option<ManagedAgentWaitingReason>) {
    match hook_event_name {
        "DshTuiIdle" | "DshTuiQuestion" => (
            ManagedAgentStatus::Waiting,
            Some(ManagedAgentWaitingReason::Input),
        ),
        "DshTuiPermission" => (
            ManagedAgentStatus::Waiting,
            Some(ManagedAgentWaitingReason::Permission),
        ),
        "DshTuiAuth" => (
            ManagedAgentStatus::Waiting,
            Some(ManagedAgentWaitingReason::External),
        ),
        "DshTuiDone" => (ManagedAgentStatus::Completed, None),
        "DshTuiError" => (ManagedAgentStatus::Error, None),
        "PermissionRequest" => (
            if payload.is_some_and(codex_permission_is_auto_approved)
                && adapter_id == agent_adapters::CODEX_ADAPTER_ID
            {
                ManagedAgentStatus::Working
            } else {
                ManagedAgentStatus::Waiting
            },
            if payload.is_some_and(codex_permission_is_auto_approved)
                && adapter_id == agent_adapters::CODEX_ADAPTER_ID
            {
                None
            } else {
                Some(ManagedAgentWaitingReason::Permission)
            },
        ),
        // Claude Code and Grok Build emit `SubagentStop` for delegated work;
        // that event can fire many times before the main turn finishes.
        // Treating it as task completion would spam false notifications.
        "SubagentStop"
            if matches!(
                adapter_id,
                agent_adapters::CLAUDE_CODE_ADAPTER_ID | agent_adapters::GROK_BUILD_ADAPTER_ID
            ) =>
        {
            (ManagedAgentStatus::Working, None)
        }
        "Stop" if adapter_id == agent_adapters::AGY_ADAPTER_ID => {
            if payload.is_some_and(agy_stop_is_error) {
                (ManagedAgentStatus::Error, None)
            } else {
                (ManagedAgentStatus::Completed, None)
            }
        }
        "Stop" | "SessionEnd" | "SubagentStop" | "RuntimeExit" | "AgentProcessExit" => {
            (ManagedAgentStatus::Completed, None)
        }
        "HookError" | "InvalidHookPayload" => (ManagedAgentStatus::Error, None),
        _ => (ManagedAgentStatus::Working, None),
    }
}

fn agy_stop_is_error(payload: &Value) -> bool {
    let reason_is_error = payload
        .get("terminationReason")
        .or_else(|| payload.get("termination_reason"))
        .and_then(Value::as_str)
        .is_some_and(|reason| reason.eq_ignore_ascii_case("ERROR"));
    let has_error = payload
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|message| !message.trim().is_empty());
    reason_is_error || has_error
}

fn codex_permission_is_auto_approved(payload: &Value) -> bool {
    [
        "permission_mode",
        "permissionMode",
        "approval_policy",
        "approvalPolicy",
        "sandbox_mode",
        "sandboxMode",
    ]
    .iter()
    .filter_map(|key| payload.get(*key).and_then(Value::as_str))
    .map(|value| value.to_ascii_lowercase().replace(['-', '_'], ""))
    .any(|value| {
        matches!(
            value.as_str(),
            "never"
                | "fullaccess"
                | "bypass"
                | "bypasspermissions"
                | "dangerouslybypass"
                | "dangerfullaccess"
        )
    })
}

pub fn try_run_hook_forwarder(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("hook") {
        return None;
    }
    let agy_event = option_value(args, "--agy-event");
    let endpoint =
        option_value(args, "--endpoint").or_else(|| std::env::var("LUNA_MUX_HOOK_ENDPOINT").ok());
    let token = option_value(args, "--token")
        .or_else(|| std::env::var("LUNA_MUX_HOOK_AUTHORIZATION").ok())
        .or_else(|| std::env::var("LUNA_MUX_HOOK_TOKEN").ok());
    let (Some(endpoint), Some(token)) = (endpoint, token) else {
        // A persistent user hook also runs for agent processes that Luna Mux
        // does not manage. Those invocations must remain completely inert.
        if let Some(event_name) = agy_event.as_deref() {
            println!("{}", agy_default_hook_output(Some(event_name)));
        }
        return Some(0);
    };
    if !crate::runtime_env::is_loopback_http_endpoint(&endpoint) {
        if let Some(event_name) = agy_event.as_deref() {
            println!("{}", agy_default_hook_output(Some(event_name)));
            return Some(0);
        }
        return Some(2);
    }
    let stdin_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stdin_done_watchdog = stdin_done.clone();
    let watchdog_agy_event = agy_event.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        if !stdin_done_watchdog.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(event_name) = watchdog_agy_event.as_deref() {
                println!("{}", agy_default_hook_output(Some(event_name)));
                std::process::exit(0);
            }
            std::process::exit(2);
        }
    });
    let mut limited = std::io::stdin().take((MAX_HOOK_BYTES + 1) as u64);
    let mut payload = match serde_json::Deserializer::from_reader(&mut limited)
        .into_iter::<Value>()
        .next()
    {
        Some(Ok(payload)) => {
            stdin_done.store(true, std::sync::atomic::Ordering::Release);
            payload
        }
        _ => {
            stdin_done.store(true, std::sync::atomic::Ordering::Release);
            if let Some(event_name) = agy_event.as_deref() {
                println!("{}", agy_default_hook_output(Some(event_name)));
                return Some(0);
            }
            return Some(2);
        }
    };
    normalize_hook_payload(&mut payload);
    let process_id = std::env::var("LUNA_MUX_AGENT_PROCESS_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("LUNA_MUX_CODEX_PROCESS_ID")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    let adapter_id = std::env::var("LUNA_MUX_AGENT_ADAPTER")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            agy_event
                .is_some()
                .then(|| agent_adapters::AGY_ADAPTER_ID.to_string())
        })
        .unwrap_or_else(|| agent_adapters::CODEX_ADAPTER_ID.into());
    let payload_event_name = payload
        .get("hook_event_name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| agy_event.clone());
    let is_agy = adapter_id == agent_adapters::AGY_ADAPTER_ID || agy_event.is_some();
    let request_timeout = if is_agent_browser_tool(&payload) {
        // Browser startup and agent-browser warmup are bounded to 20 seconds
        // by the receiver. Keep the hook connected long enough to receive the
        // allow/deny decision instead of failing open after five seconds.
        BROWSER_HOOK_FORWARD_TIMEOUT
    } else {
        HOOK_FORWARD_TIMEOUT
    };
    let input = {
        if let Some(object) = payload.as_object_mut() {
            if let Some(process_id) = process_id.as_ref() {
                object.insert(
                    "luna_mux_process_id".into(),
                    Value::String(process_id.clone()),
                );
            }
            object.insert("agent_adapter".into(), Value::String(adapter_id.clone()));
        }
        serde_json::to_vec(&payload).unwrap_or_default()
    };
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            if is_agy {
                println!("{}", agy_default_hook_output(payload_event_name.as_deref()));
            }
            return Some(0);
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let response_adapter_id = adapter_id.clone();
    let result = runtime.block_on(async move {
        let response = forward_hook_request(
            &client,
            &endpoint,
            &token,
            &adapter_id,
            process_id.as_deref().unwrap_or_default(),
            &input,
            request_timeout,
        )
        .await?;
        let has_hook_output = response.get("hookSpecificOutput").is_some()
            || response.get("decision").is_some()
            || response.get("injectSteps").is_some()
            || (is_agy && response.is_object());
        Ok::<_, String>(has_hook_output.then_some(response))
    });
    Some(match result {
        Ok(Some(response)) => {
            let response = if response_adapter_id == agent_adapters::GROK_BUILD_ADAPTER_ID {
                grok_hook_response(response)
            } else {
                response
            };
            println!("{}", serde_json::to_string(&response).unwrap_or_default());
            0
        }
        // Fail open: Luna Mux tracking/browser routing must never block the
        // agent when the local hook service is unreachable or restarts.
        Ok(None) | Err(_) => {
            if is_agy {
                println!("{}", agy_default_hook_output(payload_event_name.as_deref()));
            }
            0
        }
    })
}

fn normalize_hook_payload(payload: &mut Value) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    for (from, to) in [
        ("hookEventName", "hook_event_name"),
        ("sessionId", "session_id"),
        ("conversationId", "session_id"),
        ("transcriptPath", "transcript_path"),
        ("turnId", "turn_id"),
        ("toolName", "tool_name"),
        ("toolInput", "tool_input"),
        ("agentSessionId", "session_id"),
    ] {
        if !object.contains_key(to) {
            if let Some(value) = object.remove(from) {
                object.insert(to.into(), value);
            }
        }
    }
    if let Some(tool_call) = object.get("toolCall").and_then(Value::as_object).cloned() {
        let mut normalized_name = tool_call.get("name").cloned();
        let mut normalized_input = tool_call.get("args").cloned();
        // Antigravity CLI invokes lazy MCP tools through `call_mcp_tool` with
        // `args.ToolName` and `args.Arguments`.
        if normalized_name.as_ref().and_then(Value::as_str) == Some("call_mcp_tool")
            && let Some(args) = normalized_input.as_ref().and_then(Value::as_object)
            && let Some(mcp_tool_name) = args
                .get("ToolName")
                .or_else(|| args.get("toolName"))
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
        {
            normalized_name = Some(Value::String(mcp_tool_name.to_string()));
            if let Some(mcp_arguments) = args
                .get("Arguments")
                .or_else(|| args.get("arguments"))
                .cloned()
            {
                normalized_input = Some(mcp_arguments);
            }
        }
        if !object.contains_key("tool_name")
            && let Some(name) = normalized_name
        {
            object.insert("tool_name".into(), name);
        }
        if !object.contains_key("tool_input")
            && let Some(args) = normalized_input
        {
            object.insert("tool_input".into(), args);
        }
    }
    if let Some(tool_input) = object.get_mut("tool_input").and_then(Value::as_object_mut)
        && !tool_input.contains_key("command")
        && let Some(command_line) = tool_input.get("CommandLine").cloned()
    {
        tool_input.insert("command".into(), command_line);
    }
}

fn grok_hook_response(response: Value) -> Value {
    if response.get("decision").is_some() {
        return response;
    }
    let Some(output) = response.get("hookSpecificOutput") else {
        return Value::Null;
    };
    if output.get("permissionDecision").and_then(Value::as_str) != Some("deny") {
        return Value::Null;
    }
    json!({
        "decision": "deny",
        "reason": output
            .get("permissionDecisionReason")
            .and_then(Value::as_str)
            .unwrap_or("Luna Mux denied this tool call")
    })
}

async fn forward_hook_request(
    client: &reqwest::Client,
    endpoint: &str,
    token: &str,
    adapter_id: &str,
    process_id: &str,
    input: &[u8],
    total_timeout: Duration,
) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + total_timeout;
    let mut last_error: Option<String> = None;
    for attempt in 1..=HOOK_FORWARD_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let result = match client
            .post(endpoint)
            .bearer_auth(token)
            .header(AGENT_ADAPTER_HEADER, adapter_id)
            .header(AGENT_PROCESS_ID_HEADER, process_id)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(remaining)
            .body(input.to_vec())
            .send()
            .await
        {
            Ok(response) => match response.error_for_status() {
                Ok(response) => response.json::<Value>().await,
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        match result {
            Ok(response) => return Ok(response),
            Err(error)
                if attempt < HOOK_FORWARD_ATTEMPTS && retryable_hook_forward_error(&error) =>
            {
                last_error = Some(error.to_string());
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep(HOOK_FORWARD_RETRY_DELAY.min(remaining)).await;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    Err(last_error.unwrap_or_else(|| "hook forwarding timed out".to_string()))
}

fn retryable_hook_forward_error(error: &reqwest::Error) -> bool {
    error.is_connect()
        || error.is_timeout()
        || error
            .status()
            .is_some_and(|status| status.is_server_error() || status.as_u16() == 429)
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
}

fn option_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

#[cfg(test)]
mod tests {
    #[test]
    fn dsh_status_is_scoped_to_registered_runtime_and_survives_render_chatter() {
        use super::*;
        let service = AgentHookService::new();
        let context = TerminalManagedAgentContext {
            mux_session_id: "mux".into(),
            pane_id: "pane".into(),
            runtime_id: "dsh-runtime".into(),
            agent_id: "dsh-agent".into(),
            launch_profile_id: "dsh-tui.default".into(),
        };
        let report = |runtime: &str, data: &str| {
            service.record_terminal_output(&TerminalRuntimeOutputEvent::new(runtime, 0, data))
        };
        report("unregistered", "\x1b]7501;state=done:app=dsh-tui\x07");
        assert!(service.events().is_empty());
        service.issue_token(context.clone()).unwrap();
        service.record(
            context.clone(),
            json!({ "hook_event_name": "AgentProcessStart" }),
        );
        report("dsh-runtime", "\x1b]7501;state=work");
        report("dsh-runtime", "ing:app=dsh-tui\x1b\\");
        report("other-runtime", "\x1b]7501;state=done:app=dsh-tui\x07");
        report(
            "dsh-runtime",
            "\x1b]7501;state=blocked:app=dsh-tui:kind=permission\x07",
        );
        report("dsh-runtime", "render chatter");
        let latest = service.events().pop().unwrap();
        assert_eq!(latest.status, ManagedAgentStatus::Waiting);
        assert_eq!(
            latest.waiting_reason,
            Some(ManagedAgentWaitingReason::Permission)
        );
        assert_eq!(latest.evidence, ManagedAgentEvidence::TerminalHeuristic);
        assert_eq!(latest.context.agent_id, "dsh-agent");
        report("dsh-runtime", "\x1b]7501;state=done:app=dsh-tui\x07");
        assert_eq!(
            service.events().last().unwrap().status,
            ManagedAgentStatus::Completed
        );
        service.record(
            context.clone(),
            json!({ "hook_event_name": "AgentProcessExit" }),
        );
        service.remove_agent_by_id(&context.agent_id);
        let count = service.events().len();
        report("dsh-runtime", "\x1b]7501;state=working:app=dsh-tui\x07");
        assert_eq!(service.events().len(), count);
        assert!(
            !service
                .dsh_status
                .lock()
                .unwrap()
                .contains_key("dsh-runtime")
        );
    }

    #[test]
    fn title_source_tracks_current_session_without_exposing_transcripts_in_events() {
        let service = super::AgentHookService::new();
        let context = crate::terminal_runtime_contract::TerminalManagedAgentContext {
            mux_session_id: "mux".into(),
            pane_id: "pane".into(),
            runtime_id: "runtime".into(),
            agent_id: "agent".into(),
            launch_profile_id: "claude-code.default".into(),
        };
        service.issue_token(context.clone()).unwrap();
        service.record(context.clone(), serde_json::json!({ "hook_event_name": "SessionStart", "session_id": "first", "transcript_path": "/custom/first.jsonl", "cwd": "/project" }));
        let source = service.title_source("runtime", "pane").unwrap();
        assert_eq!(source.session_id, "first");
        assert_eq!(
            source.transcript_path.as_deref(),
            Some("/custom/first.jsonl")
        );
        assert!(service.title_source("other-runtime", "pane").is_none());
        assert!(service.title_source("runtime", "other-pane").is_none());
        service.record(context.clone(), serde_json::json!({ "hook_event_name": "SubagentStop", "session_id": "child", "transcript_path": "/child.jsonl" }));
        assert_eq!(
            service.title_source("runtime", "pane"),
            Some(source.clone())
        );
        service.record(
            context.clone(),
            serde_json::json!({ "hook_event_name": "Stop", "session_id": "first" }),
        );
        assert_eq!(service.title_source("runtime", "pane"), Some(source));
        assert!(
            !serde_json::to_string(&service.events())
                .unwrap()
                .contains("/custom/first.jsonl")
        );
        service.record(context.clone(), serde_json::json!({ "hook_event_name": "SessionStart", "session_id": "second", "transcript_path": "/custom/second.jsonl" }));
        assert_eq!(
            service.title_source("runtime", "pane").unwrap().session_id,
            "second"
        );
        service.record(
            context.clone(),
            serde_json::json!({ "hook_event_name": "SessionEnd", "session_id": "first" }),
        );
        service.record(context.clone(), serde_json::json!({ "hook_event_name": "Stop", "session_id": "first", "transcript_path": "/custom/first.jsonl" }));
        assert_eq!(
            service.title_source("runtime", "pane").unwrap().session_id,
            "second"
        );
        service.record(
            context.clone(),
            serde_json::json!({ "hook_event_name": "SessionEnd", "session_id": "second" }),
        );
        assert!(service.title_source("runtime", "pane").is_none());
        service.record(context.clone(), serde_json::json!({ "hook_event_name": "Stop", "session_id": "first", "transcript_path": "/custom/first.jsonl" }));
        assert!(service.title_source("runtime", "pane").is_none());
        service.record(
            context.clone(),
            serde_json::json!({ "hook_event_name": "SessionStart", "session_id": "third" }),
        );
        service.remove_agent_by_id("agent");
        assert!(service.title_source("runtime", "pane").is_none());
        assert!(service.title_sources.read().unwrap().is_empty());
    }
    use super::*;
    #[cfg(windows)]
    use std::{
        io::Write,
        path::PathBuf,
        process::{Command, Stdio},
    };

    #[tokio::test]
    async fn hook_forward_retries_a_transient_loopback_failure() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_attempts = attempts.clone();
        let app = Router::new().route(
            "/v1/hooks",
            post(move || {
                let attempts = route_attempts.clone();
                async move {
                    if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "notReady" })),
                        )
                    } else {
                        (StatusCode::OK, Json(json!({ "ok": true })))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}/v1/hooks", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = forward_hook_request(
            &reqwest::Client::new(),
            &endpoint,
            "token",
            "codex",
            "process-1",
            br#"{"hook_event_name":"AgentProcessStart"}"#,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        server.abort();

        assert_eq!(response, json!({ "ok": true }));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn persisted_hook_authorizations_survive_service_restart_and_are_revoked() {
        let directory = std::env::temp_dir().join(format!(
            "luna-mux-hook-auth-test-{}",
            Uuid::new_v4().simple()
        ));
        let context = TerminalRuntimeContext {
            mux_session_id: "session-1".into(),
            pane_id: "pane-1".into(),
            runtime_id: "runtime-1".into(),
        };
        let service = AgentHookService::with_persistence_root(Some(directory.clone()));
        let token = service.issue_bootstrap_token(context.clone()).unwrap();
        let token_path = hook_auth_file_path(&directory, &token);
        assert!(token_path.is_file());
        assert!(!token_path.to_string_lossy().contains(&token));

        let restarted = AgentHookService::with_persistence_root(Some(directory.clone()));
        assert_eq!(
            restarted
                .bootstrap_tokens
                .read()
                .expect("bootstrap token lock")
                .get(&token),
            Some(&context)
        );

        restarted.revoke_token(&token);
        assert!(!token_path.exists());
        let _ = fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn runtime_exit_grace_accepts_an_in_flight_claude_session_end() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
                agent_id: "agent-1".into(),
                launch_profile_id: "claude-code.default".into(),
            })
            .unwrap();
        let endpoint = service.endpoint().unwrap();
        let client = reqwest::Client::new();

        let started = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "hook_event_name": "SessionStart",
                "session_id": "claude-session-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::OK);

        service.revoke_runtime_after("runtime-1".into(), Duration::from_secs(1));
        let ended = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "hook_event_name": "SessionEnd",
                "session_id": "claude-session-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ended.status(), StatusCode::OK);

        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let expired = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "hook_event_name": "Stop" }))
            .send()
            .await
            .unwrap();
        assert_eq!(expired.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn persisted_bootstrap_token_recovers_process_binding_after_restart() {
        let directory = std::env::temp_dir().join(format!(
            "luna-mux-hook-auth-test-{}",
            Uuid::new_v4().simple()
        ));
        let context = TerminalRuntimeContext {
            mux_session_id: "session-1".into(),
            pane_id: "pane-1".into(),
            runtime_id: "runtime-1".into(),
        };
        let token = {
            let service = AgentHookService::with_persistence_root(Some(directory.clone()));
            service.issue_bootstrap_token(context).unwrap()
        };

        let restarted = AgentHookService::with_persistence_root(Some(directory.clone()));
        let agent = restarted
            .register_bootstrap_process(
                &token,
                "process-1",
                &TerminalRuntimeContext {
                    mux_session_id: "session-1".into(),
                    pane_id: "pane-1".into(),
                    runtime_id: "runtime-1".into(),
                },
                Some("claude-code"),
            )
            .unwrap();
        assert_eq!(agent.launch_profile_id, "claude-code.auto");
        assert!(
            restarted
                .agents
                .read()
                .unwrap()
                .contains_key(&format!("{token}:process:process-1"))
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn hook_events_map_to_deterministic_agent_states() {
        assert_eq!(
            status_for_hook("PermissionRequest", agent_adapters::CODEX_ADAPTER_ID),
            (
                ManagedAgentStatus::Waiting,
                Some(ManagedAgentWaitingReason::Permission)
            )
        );
        assert_eq!(
            status_for_hook("Stop", agent_adapters::CODEX_ADAPTER_ID),
            (ManagedAgentStatus::Completed, None)
        );
        assert_eq!(
            status_for_hook("PostToolUse", agent_adapters::CODEX_ADAPTER_ID),
            (ManagedAgentStatus::Working, None)
        );
        assert_eq!(
            status_for_hook("RuntimeExit", agent_adapters::CODEX_ADAPTER_ID),
            (ManagedAgentStatus::Completed, None)
        );
        assert_eq!(
            status_for_hook_with_payload(
                "PermissionRequest",
                agent_adapters::CODEX_ADAPTER_ID,
                Some(&json!({"permission_mode": "never"})),
            ),
            (ManagedAgentStatus::Working, None)
        );
        assert_eq!(
            status_for_hook_with_payload(
                "PermissionRequest",
                agent_adapters::CODEX_ADAPTER_ID,
                Some(&json!({"permissionMode": "full-access"})),
            ),
            (ManagedAgentStatus::Working, None)
        );
    }

    #[test]
    fn codex_permission_request_uses_actual_hook_modes_without_hiding_other_agents() {
        // Codex hook_runtime::hook_permission_mode maps AskForApproval::Never
        // to bypassPermissions, rather than to the underlying config value.
        for key in ["permission_mode", "permissionMode"] {
            for mode in ["bypassPermissions", "bypass_permissions"] {
                let payload = json!({ key: mode });
                assert_eq!(
                    status_for_hook_with_payload(
                        "PermissionRequest",
                        agent_adapters::CODEX_ADAPTER_ID,
                        Some(&payload)
                    ),
                    (ManagedAgentStatus::Working, None),
                    "{key}={mode}"
                );
                for adapter in [
                    agent_adapters::CLAUDE_CODE_ADAPTER_ID,
                    agent_adapters::GROK_BUILD_ADAPTER_ID,
                ] {
                    assert_eq!(
                        status_for_hook_with_payload("PermissionRequest", adapter, Some(&payload)),
                        (
                            ManagedAgentStatus::Waiting,
                            Some(ManagedAgentWaitingReason::Permission)
                        ),
                    );
                }
            }
        }
        for payload in [
            json!({"permission_mode":"default"}),
            json!({"permission_mode":"acceptEdits"}),
            json!({"permission_mode":"plan"}),
            json!({"permission_mode":"unknown"}),
            json!({}),
        ] {
            assert_eq!(
                status_for_hook_with_payload(
                    "PermissionRequest",
                    agent_adapters::CODEX_ADAPTER_ID,
                    Some(&payload)
                ),
                (
                    ManagedAgentStatus::Waiting,
                    Some(ManagedAgentWaitingReason::Permission)
                ),
            );
        }
    }

    #[tokio::test]
    async fn full_access_permission_hook_emits_working_event_and_keeps_hook_response_advisory() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "session".into(),
                pane_id: "pane".into(),
                runtime_id: "runtime".into(),
                agent_id: "agent".into(),
                launch_profile_id: "codex.default".into(),
            })
            .unwrap();
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let sink = emitted.clone();
        service.set_event_sink(Arc::new(move |event| sink.lock().unwrap().push(event)));
        let response = reqwest::Client::new().post(service.endpoint().unwrap()).bearer_auth(token)
            .json(&json!({"hook_event_name":"PermissionRequest", "session_id":"thread", "permission_mode":"bypassPermissions"}))
            .send().await.unwrap();
        assert!(response.status().is_success());
        let body: Value = response.json().await.unwrap();
        assert!(body.get("sequence").is_some());
        assert!(body.get("hookSpecificOutput").is_none());
        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, ManagedAgentStatus::Working);
        assert_eq!(events[0].waiting_reason, None);
        assert_eq!(service.snapshots()[0].status, ManagedAgentStatus::Working);
    }

    #[test]
    fn grok_hook_payload_and_denial_response_are_translated() {
        let mut payload = json!({
            "hookEventName": "PreToolUse",
            "sessionId": "session-1",
            "toolName": "Bash",
            "toolInput": {"command": "open chrome"}
        });
        normalize_hook_payload(&mut payload);
        assert_eq!(payload["hook_event_name"], "PreToolUse");
        assert_eq!(payload["session_id"], "session-1");
        assert_eq!(payload["tool_name"], "Bash");
        let translated = grok_hook_response(json!({
            "hookSpecificOutput": {
                "permissionDecision": "deny",
                "permissionDecisionReason": "blocked"
            }
        }));
        assert_eq!(translated["decision"], "deny");
        assert_eq!(translated["reason"], "blocked");
    }

    #[test]
    fn claude_task_completion_is_signaled_only_by_the_main_agent_stop() {
        // Claude Code: `Stop` fires when the main agent finishes responding;
        // `SubagentStop` fires per delegated subagent mid-task and must not
        // read as "task completed".
        assert_eq!(
            status_for_hook("Stop", agent_adapters::CLAUDE_CODE_ADAPTER_ID),
            (ManagedAgentStatus::Completed, None)
        );
        assert_eq!(
            status_for_hook("SubagentStop", agent_adapters::CLAUDE_CODE_ADAPTER_ID),
            (ManagedAgentStatus::Working, None)
        );
        assert_eq!(
            status_for_hook("SubagentStart", agent_adapters::CLAUDE_CODE_ADAPTER_ID),
            (ManagedAgentStatus::Working, None)
        );
        assert_eq!(
            status_for_hook("SubagentStop", agent_adapters::GROK_BUILD_ADAPTER_ID),
            (ManagedAgentStatus::Working, None)
        );

        // Codex notifications are already accurate; its mapping must not
        // change, and unknown adapters keep the conservative default.
        assert_eq!(
            status_for_hook("SubagentStop", agent_adapters::CODEX_ADAPTER_ID),
            (ManagedAgentStatus::Completed, None)
        );
        assert_eq!(
            status_for_hook("SubagentStop", "custom-adapter"),
            (ManagedAgentStatus::Completed, None)
        );
    }

    #[test]
    fn browser_routing_hook_blocks_browser_launch_and_resource_lifecycle() {
        let shell = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "shell_command",
            "tool_input": {
                "command": "Start-Process chrome.exe --remote-debugging-port=61993"
            }
        }))
        .expect("browser shell launch should be blocked");
        assert_eq!(shell["hookSpecificOutput"]["permissionDecision"], "deny");

        let new_page = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__agent_browser__agent_browser_tab_new",
            "tool_input": { "url": "https://example.com" }
        }));
        assert!(new_page.is_none());

        let named_session = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__agent_browser__agent_browser_open",
            "tool_input": {
                "session": "rainj-site",
                "url": "https://example.com"
            }
        }))
        .expect("named browser sessions should be blocked");
        assert_eq!(
            named_session["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
        assert!(
            named_session["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .is_some_and(|reason| reason.contains("omit the session argument"))
        );

        let default_session = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__agent_browser__agent_browser_open",
            "tool_input": { "url": "https://example.com" }
        }));
        assert!(default_session.is_none());

        let close_page = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__agent_browser__agent_browser_tab_close",
            "tool_input": {}
        }));
        assert!(close_page.is_none());

        let close_browser = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__agent_browser__agent_browser_close",
            "tool_input": {}
        }));
        assert!(close_browser.is_some());

        let install_browser = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "mcp__agent_browser__agent_browser_install",
            "tool_input": {}
        }));
        assert!(install_browser.is_some());

        let process_query = browser_routing_hook_response(&json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "shell_command",
            "tool_input": { "command": "Get-Process chrome" }
        }));
        assert!(process_query.is_none());
    }

    #[tokio::test]
    async fn agent_browser_tool_hook_ensures_the_session_browser_before_allowing_the_call() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let ensured_session = Arc::new(Mutex::new(String::new()));
        let observed = ensured_session.clone();
        service.set_browser_ensure(Arc::new(move |mux_session_id| {
            let observed = observed.clone();
            Box::pin(async move {
                *observed.lock().unwrap() = mux_session_id;
                Ok(())
            })
        }));
        let token = service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
                agent_id: "agent-1".into(),
                launch_profile_id: "codex.auto".into(),
            })
            .unwrap();
        let response = reqwest::Client::new()
            .post(service.endpoint().unwrap())
            .bearer_auth(token)
            .json(&json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "mcp__agent_browser__agent_browser_snapshot",
                "tool_input": {}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(*ensured_session.lock().unwrap(), "session-1");
        let body = response.json::<Value>().await.unwrap();
        assert!(body.get("hookSpecificOutput").is_none());
    }

    #[test]
    fn terminal_fallback_signals_are_heuristic_and_store_no_output_text() {
        let service = AgentHookService::new();
        service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
                agent_id: "agent-1".into(),
                launch_profile_id: "custom.agent".into(),
            })
            .unwrap();
        service.record_terminal_output(&TerminalRuntimeOutputEvent::new(
            "runtime-1",
            0,
            "private source text\x07",
        ));
        let events = service.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].hook_event_name, "TerminalBell");
        assert_eq!(events[0].status, ManagedAgentStatus::Working);
        assert_eq!(events[0].evidence, ManagedAgentEvidence::TerminalHeuristic);
        let serialized = serde_json::to_string(&events[0]).unwrap();
        assert!(!serialized.contains("private source text"));
    }

    #[test]
    fn structured_hook_supersedes_terminal_fallback_for_an_agent() {
        let service = AgentHookService::new();
        let context = TerminalManagedAgentContext {
            mux_session_id: "session-1".into(),
            pane_id: "pane-1".into(),
            runtime_id: "runtime-1".into(),
            agent_id: "agent-1".into(),
            launch_profile_id: "codex.default".into(),
        };
        service.issue_token(context.clone()).unwrap();
        service.record(context, json!({ "hook_event_name": "SessionStart" }));
        service.record_terminal_output(&TerminalRuntimeOutputEvent::new(
            "runtime-1",
            0,
            "later output\x07",
        ));
        let events = service.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].evidence, ManagedAgentEvidence::StructuredHook);
    }

    #[tokio::test]
    async fn loopback_receiver_authenticates_and_records_hook_json() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
                agent_id: "agent-1".into(),
                launch_profile_id: "codex.default".into(),
            })
            .unwrap();
        let response = reqwest::Client::new()
            .post(service.endpoint().unwrap())
            .bearer_auth(&token)
            .json(&json!({
                "session_id": "codex-thread-1",
                "turn_id": "turn-1",
                "hook_event_name": "PermissionRequest"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let events = service.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].context.agent_id, "agent-1");
        assert_eq!(events[0].status, ManagedAgentStatus::Waiting);

        let unauthorized = reqwest::Client::new()
            .post(service.endpoint().unwrap())
            .bearer_auth("wrong")
            .json(&json!({ "hook_event_name": "Stop" }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn revoking_a_runtime_invalidates_only_its_hook_tokens() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let context = |runtime_id: &str, agent_id: &str| TerminalManagedAgentContext {
            mux_session_id: "session-1".into(),
            pane_id: format!("pane-{agent_id}"),
            runtime_id: runtime_id.into(),
            agent_id: agent_id.into(),
            launch_profile_id: "codex.default".into(),
        };
        let revoked = service
            .issue_token(context("runtime-1", "agent-1"))
            .unwrap();
        let retained = service
            .issue_token(context("runtime-2", "agent-2"))
            .unwrap();
        service.revoke_runtime("runtime-1");

        let client = reqwest::Client::new();
        let rejected = client
            .post(service.endpoint().unwrap())
            .bearer_auth(revoked)
            .json(&json!({ "hook_event_name": "Stop" }))
            .send()
            .await
            .unwrap();
        let accepted = client
            .post(service.endpoint().unwrap())
            .bearer_auth(retained)
            .json(&json!({ "hook_event_name": "Stop" }))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(accepted.status(), StatusCode::OK);
        let events = service.events();
        assert_eq!(events[0].hook_event_name, "RuntimeExit");
        assert_eq!(events[0].status, ManagedAgentStatus::Completed);
    }

    #[tokio::test]
    async fn stored_events_exclude_hook_prompt_and_tool_payloads() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
                agent_id: "agent-1".into(),
                launch_profile_id: "codex.default".into(),
            })
            .unwrap();
        reqwest::Client::new()
            .post(service.endpoint().unwrap())
            .bearer_auth(token)
            .json(&json!({
                "session_id": "codex-session",
                "turn_id": "turn-1",
                "hook_event_name": "UserPromptSubmit",
                "prompt": "private source code",
                "tool_input": { "command": "secret command" }
            }))
            .send()
            .await
            .unwrap();
        let serialized = serde_json::to_value(&service.events()[0]).unwrap();
        assert_eq!(serialized["adapterId"], "codex");
        assert_eq!(serialized["agentSessionId"], "codex-session");
        assert_eq!(serialized["hookEventName"], "UserPromptSubmit");
        assert!(serialized.get("payload").is_none());
        assert!(!serialized.to_string().contains("private source code"));
        assert!(!serialized.to_string().contains("secret command"));
    }

    #[tokio::test]
    async fn runtime_bootstrap_registers_sequential_codex_sessions_without_stale_agents() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_bootstrap_token(TerminalRuntimeContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
            })
            .unwrap();
        let client = reqwest::Client::new();
        for session_id in ["codex-1", "codex-2"] {
            let started = client
                .post(service.endpoint().unwrap())
                .bearer_auth(&token)
                .json(&json!({ "hook_event_name": "SessionStart", "session_id": session_id }))
                .send()
                .await
                .unwrap();
            assert_eq!(started.status(), StatusCode::OK);
            assert_eq!(service.snapshots().len(), 1);
            let ended = client
                .post(service.endpoint().unwrap())
                .bearer_auth(&token)
                .json(&json!({ "hook_event_name": "SessionEnd", "session_id": session_id }))
                .send()
                .await
                .unwrap();
            assert_eq!(ended.status(), StatusCode::OK);
            assert!(service.snapshots().is_empty());
        }
        let events = service.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.hook_event_name == "SessionStart")
                .count(),
            2
        );
        assert_ne!(events[0].context.agent_id, events[2].context.agent_id);
    }

    #[tokio::test]
    async fn process_bootstrap_is_visible_before_codex_session_start_and_cleans_up_on_exit() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_bootstrap_token(TerminalRuntimeContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
            })
            .unwrap();
        let client = reqwest::Client::new();
        let endpoint = service.endpoint().unwrap();
        let start = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "hook_event_name": "AgentProcessStart",
                "luna_mux_process_id": "process-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let snapshot = service.snapshots();
        assert_eq!(snapshot.len(), 1);
        let agent_id = snapshot[0].context.agent_id.clone();

        let session = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "hook_event_name": "SessionStart",
                "session_id": "codex-session-1",
                "luna_mux_process_id": "process-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(session.status(), StatusCode::OK);
        assert_eq!(service.snapshots()[0].context.agent_id, agent_id);

        let exit = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "hook_event_name": "AgentProcessExit",
                "luna_mux_process_id": "process-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(exit.status(), StatusCode::OK);
        assert!(service.snapshots().is_empty());
    }

    #[tokio::test]
    async fn repeated_agent_process_start_reuses_one_runtime_agent() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_bootstrap_token(TerminalRuntimeContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
            })
            .unwrap();
        let client = reqwest::Client::new();
        let endpoint = service.endpoint().unwrap();

        let first = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "hook_event_name": "AgentProcessStart", "luna_mux_process_id": "process-1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(service.snapshots().len(), 1);
        let agent_id = service.snapshots()[0].context.agent_id.clone();

        // A second run with a new process id must reuse the pane's existing agent
        // instead of minting a duplicate for the same runtime.
        let second = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "hook_event_name": "AgentProcessStart", "luna_mux_process_id": "process-2" }))
            .send()
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let snapshots = service.snapshots();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].context.agent_id, agent_id);
    }

    #[tokio::test]
    async fn bootstrap_exit_cleans_up_when_process_id_does_not_match() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_bootstrap_token(TerminalRuntimeContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
            })
            .unwrap();
        let client = reqwest::Client::new();
        let endpoint = service.endpoint().unwrap();

        let start = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "hook_event_name": "AgentProcessStart", "luna_mux_process_id": "process-1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        assert_eq!(service.snapshots().len(), 1);

        // The exit reports a different process id, so it cannot authenticate via
        // the process key and falls through to the bootstrap branch. It must still
        // remove the agent rather than being rejected with 401.
        let exit = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "hook_event_name": "AgentProcessExit", "luna_mux_process_id": "process-2" }))
            .send()
            .await
            .unwrap();
        assert_eq!(exit.status(), StatusCode::OK);
        assert!(service.snapshots().is_empty());
    }

    #[tokio::test]
    async fn adapter_headers_bind_claude_hooks_to_one_automatic_agent() {
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_bootstrap_token(TerminalRuntimeContext {
                mux_session_id: "session-1".into(),
                pane_id: "pane-1".into(),
                runtime_id: "runtime-1".into(),
            })
            .unwrap();
        let client = reqwest::Client::new();
        let endpoint = service.endpoint().unwrap();
        let send = |payload: Value| {
            client
                .post(&endpoint)
                .bearer_auth(&token)
                .header(AGENT_ADAPTER_HEADER, "claude-code")
                .header(AGENT_PROCESS_ID_HEADER, "claude-process-1")
                .json(&payload)
                .send()
        };

        let started = send(json!({ "hook_event_name": "AgentProcessStart" }))
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::OK);
        let agent_id = service.snapshots()[0].context.agent_id.clone();
        assert_eq!(
            service.snapshots()[0].context.launch_profile_id,
            "claude-code.auto"
        );

        let session = send(json!({
            "hook_event_name": "SessionStart",
            "session_id": "claude-session-1"
        }))
        .await
        .unwrap();
        assert_eq!(session.status(), StatusCode::OK);
        assert_eq!(service.snapshots()[0].context.agent_id, agent_id);
        let latest = service.events().pop().unwrap();
        assert_eq!(latest.adapter_id, "claude-code");
        assert_eq!(latest.agent_session_id.as_deref(), Some("claude-session-1"));

        // A delegated subagent finishing mid-task is progress, not completion.
        let subagent = send(json!({
            "hook_event_name": "SubagentStop",
            "session_id": "claude-session-1"
        }))
        .await
        .unwrap();
        assert_eq!(subagent.status(), StatusCode::OK);
        let latest = service.events().pop().unwrap();
        assert_eq!(latest.hook_event_name, "SubagentStop");
        assert_eq!(latest.status, ManagedAgentStatus::Working);

        // The main agent's `Stop` is the documented task-completion signal.
        let stopped = send(json!({
            "hook_event_name": "Stop",
            "session_id": "claude-session-1"
        }))
        .await
        .unwrap();
        assert_eq!(stopped.status(), StatusCode::OK);
        let latest = service.events().pop().unwrap();
        assert_eq!(latest.hook_event_name, "Stop");
        assert_eq!(latest.status, ManagedAgentStatus::Completed);

        let exited = send(json!({ "hook_event_name": "AgentProcessExit" }))
            .await
            .unwrap();
        assert_eq!(exited.status(), StatusCode::OK);
        assert!(service.snapshots().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires an installed and authenticated Codex CLI"]
    #[cfg(windows)]
    async fn installed_codex_emits_structured_events_for_a_real_turn() {
        if !Command::new("where.exe")
            .arg("codex.cmd")
            .status()
            .is_ok_and(|status| status.success())
        {
            return;
        }
        let service = AgentHookService::new();
        service.start().unwrap();
        let token = service
            .issue_token(TerminalManagedAgentContext {
                mux_session_id: "real-session".into(),
                pane_id: "real-pane".into(),
                runtime_id: "real-runtime".into(),
                agent_id: "real-agent".into(),
                launch_profile_id: "codex.default".into(),
            })
            .unwrap();
        let executable = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join("luna-mux.exe");
        assert!(
            executable.exists(),
            "build luna-mux.exe before running this test"
        );
        let endpoint = service.endpoint().unwrap();
        let hook_command = format!("\"{}\" hook", executable.display());
        let hook_command = serde_json::to_string(&hook_command).unwrap();
        let hook_command_windows =
            serde_json::to_string(&format!("& \"{}\" hook", executable.display())).unwrap();
        let handler = format!(
            "[{{hooks=[{{type=\"command\",command={hook_command},commandWindows={hook_command_windows}}}]}}]"
        );
        let mut direct = Command::new(&executable)
            .arg("hook")
            .env("LUNA_MUX_HOOK_ENDPOINT", &endpoint)
            .env("LUNA_MUX_HOOK_AUTHORIZATION", &token)
            .stdin(Stdio::piped())
            .spawn()
            .expect("run the hook forwarder directly");
        direct
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"hook_event_name":"DirectProbe"}"#)
            .unwrap();
        assert!(direct.wait().unwrap().success());
        assert!(
            service
                .events()
                .iter()
                .any(|event| event.hook_event_name == "DirectProbe")
        );

        let mut sandbox_probe = Command::new("codex.cmd");
        sandbox_probe.args(["--config", "features.network_proxy=true"]);
        sandbox_probe.args(["--config", "network_proxy.domains.\"127.0.0.1\"=\"allow\""]);
        sandbox_probe.args(["sandbox", executable.to_str().unwrap(), "hook"]);
        let mut sandbox_probe = sandbox_probe
            .env("LUNA_MUX_HOOK_ENDPOINT", &endpoint)
            .env("LUNA_MUX_HOOK_AUTHORIZATION", &token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the hook forwarder inside the Codex sandbox");
        sandbox_probe
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"hook_event_name":"SandboxProbe"}"#)
            .unwrap();
        let sandbox_output = sandbox_probe.wait_with_output().unwrap();
        assert!(
            sandbox_output.status.success(),
            "sandboxed probe failed: {}{}",
            String::from_utf8_lossy(&sandbox_output.stdout),
            String::from_utf8_lossy(&sandbox_output.stderr)
        );

        let mut command = Command::new("codex.cmd");
        command.arg("--dangerously-bypass-hook-trust");
        command.args(["--enable", "hooks"]);
        for event in [
            "SessionStart",
            "SessionEnd",
            "UserPromptSubmit",
            "PreToolUse",
            "PermissionRequest",
            "PostToolUse",
            "SubagentStart",
            "SubagentStop",
            "Stop",
        ] {
            command.args(["--config", &format!("hooks.{event}={handler}")]);
        }
        command.args(["--config", "features.network_proxy=true"]);
        command.args(["--config", "network_proxy.domains.\"127.0.0.1\"=\"allow\""]);
        let output = command
            .args([
                "exec",
                "--skip-git-repo-check",
                "Reply with exactly the word OK and do not call tools.",
            ])
            .env("LUNA_MUX_HOOK_ENDPOINT", endpoint)
            .env("LUNA_MUX_HOOK_AUTHORIZATION", token)
            .output()
            .expect("run installed Codex CLI");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            output.status.success(),
            "Codex turn failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let events = service.events();
        let diagnostics = format!(
            "stdout:\n{}\nstderr:\n{}\nreceived: {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            events
                .iter()
                .map(|event| &event.hook_event_name)
                .collect::<Vec<_>>()
        );
        assert!(
            events
                .iter()
                .all(|event| event.context.agent_id == "real-agent")
        );
        for expected in ["SandboxProbe", "SessionStart", "UserPromptSubmit", "Stop"] {
            assert!(
                events.iter().any(|event| event.hook_event_name == expected),
                "missing {expected}; {diagnostics}"
            );
        }
    }

    #[test]
    fn normalizes_agy_payload_and_formats_agy_responses() {
        let mut payload = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-42",
            "transcriptPath": "/tmp/transcript.jsonl",
            "toolCall": {
                "id": "toolu_01",
                "name": "run_command",
                "args": {
                    "CommandLine": "open -a 'Google Chrome' https://example.com"
                }
            }
        });
        normalize_hook_payload(&mut payload);
        assert_eq!(payload["hook_event_name"], "PreToolUse");
        assert_eq!(payload["session_id"], "conv-42");
        assert_eq!(payload["transcript_path"], "/tmp/transcript.jsonl");
        assert_eq!(payload["tool_name"], "run_command");
        assert_eq!(
            payload["tool_input"]["command"],
            "open -a 'Google Chrome' https://example.com"
        );

        let deny = agy_hook_response("PreToolUse", browser_routing_hook_response(&payload));
        assert_eq!(deny["decision"], "deny");
        assert!(deny["reason"].as_str().is_some_and(|r| !r.is_empty()));

        let allow = agy_hook_response("PreToolUse", None);
        assert_eq!(allow, json!({ "decision": "allow" }));

        let session_start = agy_hook_response("SessionStart", None);
        assert!(
            session_start["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .is_some_and(|text| text.contains("Luna Mux tool routing contract"))
        );

        assert_eq!(agy_hook_response("Stop", None), json!({}));

        let mut mcp_browser_call = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-43",
            "toolCall": {
                "id": "call_1",
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "luna-mux_agent_browser",
                    "ToolName": "agent_browser_open",
                    "Arguments": { "url": "https://example.com" }
                }
            }
        });
        normalize_hook_payload(&mut mcp_browser_call);
        assert_eq!(mcp_browser_call["tool_name"], "agent_browser_open");
        assert!(is_agent_browser_tool(&mcp_browser_call));
        assert!(browser_routing_hook_response(&mcp_browser_call).is_none());

        let mut named_session_call = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-43",
            "toolCall": {
                "id": "call_2",
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "luna-mux_agent_browser",
                    "ToolName": "agent_browser_open",
                    "Arguments": { "url": "https://example.com", "session": "custom" }
                }
            }
        });
        normalize_hook_payload(&mut named_session_call);
        assert!(is_agent_browser_tool(&named_session_call));
        let denied = agy_hook_response(
            "PreToolUse",
            browser_routing_hook_response(&named_session_call),
        );
        assert_eq!(denied["decision"], "deny");
    }

    #[test]
    fn agy_stop_status_distinguishes_completed_and_error() {
        assert_eq!(
            status_for_hook_with_payload(
                "Stop",
                agent_adapters::AGY_ADAPTER_ID,
                Some(&json!({ "terminationReason": "NO_TOOL_CALL", "error": "" })),
            ),
            (ManagedAgentStatus::Completed, None)
        );
        assert_eq!(
            status_for_hook_with_payload(
                "Stop",
                agent_adapters::AGY_ADAPTER_ID,
                Some(&json!({ "terminationReason": "ERROR", "error": "rate limit" })),
            ),
            (ManagedAgentStatus::Error, None)
        );
        assert_eq!(
            status_for_hook_with_payload(
                "Stop",
                agent_adapters::AGY_ADAPTER_ID,
                Some(&json!({ "terminationReason": "USER_CANCELED", "error": "" })),
            ),
            (ManagedAgentStatus::Completed, None)
        );
    }
}
