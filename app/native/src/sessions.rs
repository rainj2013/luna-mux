use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex, RwLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, anyhow};
use async_recursion::async_recursion;
use base64::{Engine, engine::general_purpose::STANDARD};
use russh::{
    AlgorithmKind, ChannelMsg, ChannelOpenFailure, Disconnect, Preferred, cipher,
    client::{self, ChannelOpenHandle},
    kex,
    keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, agent::AgentIdentity},
    mac,
};
use russh_sftp::{
    client::SftpSession,
    protocol::{FileAttributes, FileType, OpenFlags},
};
use tauri::{AppHandle, Emitter};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, copy_bidirectional},
    net::TcpStream,
    sync::{Mutex, mpsc, oneshot},
};
use uuid::Uuid;

use crate::{database::Database, models::*, shell_quoting::shell_quote};

pub type SessionEventObserver = Arc<dyn Fn(AppEvent) + Send + Sync>;

trait AsyncTransport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncTransport for T {}
type Transport = Pin<Box<dyn AsyncTransport>>;

#[derive(Clone, Copy)]
enum SessionTransport<'a> {
    Direct,
    Jump(&'a Mutex<Option<client::Handle<ClientHandler>>>),
}

fn preferred_algorithms(legacy_compat: bool) -> Preferred {
    if !legacy_compat {
        return Preferred::DEFAULT;
    }
    let mut kex = Preferred::DEFAULT.kex.to_vec();
    kex.extend([kex::DH_GEX_SHA1, kex::DH_G14_SHA1, kex::DH_G1_SHA1]);
    let mut cipher = Preferred::DEFAULT.cipher.to_vec();
    cipher.extend([
        cipher::AES_256_CBC,
        cipher::AES_192_CBC,
        cipher::AES_128_CBC,
    ]);
    let mut mac = Preferred::DEFAULT.mac.to_vec();
    mac.extend([mac::HMAC_SHA1_ETM, mac::HMAC_SHA1]);
    Preferred {
        kex: Cow::Owned(kex),
        cipher: Cow::Owned(cipher),
        mac: Cow::Owned(mac),
        ..Preferred::DEFAULT
    }
}

fn needs_legacy_algorithms(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<russh::Error>() {
        Some(russh::Error::NoCommonAlgo { kind, .. }) => matches!(
            kind,
            AlgorithmKind::Kex | AlgorithmKind::Cipher | AlgorithmKind::Mac
        ),
        _ => false,
    }
}

async fn connect_with_legacy_fallback<'a, F, H>(
    mut connect: F,
) -> anyhow::Result<client::Handle<H>>
where
    H: client::Handler<Error = anyhow::Error> + Send + 'static,
    F: FnMut(
        bool,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<client::Handle<H>>> + Send + 'a>>,
{
    let mut legacy_compat = false;
    loop {
        match connect(legacy_compat).await {
            Ok(handle) => return Ok(handle),
            Err(error) if !legacy_compat && needs_legacy_algorithms(&error) => {
                legacy_compat = true;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn open_transport(
    bookmark: &Bookmark,
    transport: &SessionTransport<'_>,
) -> anyhow::Result<Transport> {
    match transport {
        SessionTransport::Direct => {
            let stream = tokio::time::timeout(
                Duration::from_secs(20),
                TcpStream::connect((bookmark.host.as_str(), bookmark.port)),
            )
            .await
            .map_err(|_| anyhow!("连接超时"))??;
            let _ = stream.set_nodelay(true);
            Ok(Box::pin(stream))
        }
        SessionTransport::Jump(jump_handle) => {
            let jump = jump_handle
                .lock()
                .await
                .take()
                .ok_or_else(|| anyhow!("跳板机连接已关闭"))?;
            let result = tokio::time::timeout(
                Duration::from_secs(20),
                jump.channel_open_direct_tcpip(
                    bookmark.host.clone(),
                    bookmark.port as u32,
                    "127.0.0.1",
                    0,
                ),
            )
            .await;
            *jump_handle.lock().await = Some(jump);
            let channel = result.map_err(|_| anyhow!("跳板机通道打开超时"))??;
            Ok(Box::pin(channel.into_stream()))
        }
    }
}

const REMOTE_EXEC_TIMEOUT: Duration = Duration::from_secs(12);
const REMOTE_EXEC_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const DEFAULT_TERMINAL_SIZE: (u32, u32) = (100, 30);
const REMOTE_LIST_MODE_UNKNOWN: u8 = 0;
const REMOTE_LIST_MODE_EXEC: u8 = 1;
const REMOTE_LIST_MODE_SFTP: u8 = 2;
const REMOTE_LIST_MARKER: &str = "__SSH_CLIENT_REMOTE_LIST_V1__";
const REMOTE_AGENT_COMMAND_MARKER: &str = "__LUNA_MUX_AGENT_COMMAND__";
// Keep this script compatible with the old Python versions still common on
// managed hosts. `os.fsdecode` and `os.scandir` are not available on Python
// 2, and `os.scandir` was only added in Python 3.5.
const REMOTE_LIST_SCRIPT: &str = r#"import base64,json,os,stat,sys
raw_path=base64.b64decode(sys.argv[1])
try:
 path=raw_path.decode('utf-8')
except (AttributeError,UnicodeDecodeError):
 path=raw_path
items=[]
for name in os.listdir(path):
 full_path=os.path.join(path,name)
 try:
  info=os.lstat(full_path)
  kind='symlink' if stat.S_ISLNK(info.st_mode) else 'directory' if stat.S_ISDIR(info.st_mode) else 'file' if stat.S_ISREG(info.st_mode) else 'other'
 except OSError:
  kind='other'
 items.append({'name':name,'path':full_path,'kind':kind})
json_text=json.dumps(items,separators=(',',':'),ensure_ascii=False)
try:
 json_bytes=json_text.encode('utf-8','replace')
except AttributeError:
 json_bytes=json_text
payload=base64.b64encode(json_bytes)
try:
 payload=payload.decode('ascii')
except AttributeError:
 pass
sys.stdout.write('__SSH_CLIENT_REMOTE_LIST_V1__'+payload+'\n')"#;
/// One small, dependency-light helper is uploaded per remote runtime.  It
/// deliberately uses tools commonly present on minimal POSIX hosts instead of
/// requiring Python: curl/wget handle the short HTTP hook request and
/// nc/ncat/socat (or bash /dev/tcp) handle the long-lived Browser MCP byte
/// stream.  The helper receives all credentials through the 0600 environment
/// file, never through argv or its own contents.
const REMOTE_AGENT_HELPER: &str = r#"#!/bin/sh
set -eu

helper_dir=$(cd "$(dirname "$0")" 2>/dev/null && pwd) || helper_dir=.
log_file="$helper_dir/remote-agent.log"
log() {
  {
    if [ -f "$log_file" ] && [ "$(wc -c <"$log_file" 2>/dev/null || printf 0)" -gt 65536 ]; then
      : >"$log_file"
    fi
    printf '%s pid=%s %s\n' "$(date '+%Y-%m-%dT%H:%M:%S%z' 2>/dev/null || printf unknown)" "$$" "$*" >>"$log_file"
  } 2>/dev/null || true
}

mode=${1:-browser}
log "start mode=$mode"
case "$mode" in
  hook)
    endpoint=${LUNA_MUX_HOOK_ENDPOINT:-}
    token=${LUNA_MUX_HOOK_AUTHORIZATION:-}
    if [ -z "$endpoint" ] || [ -z "$token" ]; then
      log "hook missing_credentials endpoint_set=$([ -n "$endpoint" ] && printf yes || printf no) token_set=$([ -n "$token" ] && printf yes || printf no)"
      exit 2
    fi
    # Hook payloads are one complete JSON value per line.  Read one value
    # instead of waiting for EOF: some hook launchers keep stdin open.
    IFS= read -r body || true
    if [ -z "$body" ]; then
      log "hook empty_input"
      exit 2
    fi
    MAX_BODY=1048576
    [ "${#body}" -le "$MAX_BODY" ] || exit 2
    if command -v curl >/dev/null 2>&1; then
      umask 077
      curl_cfg="$helper_dir/.curl-hook-$$.cfg"
      trap 'rm -f "$curl_cfg"' EXIT HUP INT TERM
      printf 'header = "Authorization: Bearer %s"\n' "$token" >"$curl_cfg"
      if printf '%s' "$body" | curl --silent --show-error --fail --max-time 5 \
          -K "$curl_cfg" \
          -H 'Content-Type: application/json' \
          --data-binary @- "$endpoint" >/dev/null; then
        rm -f "$curl_cfg"
        log "hook transport=curl success"
        exit 0
      fi
      rm -f "$curl_cfg"
      log "hook transport=curl failed"
    fi
    if command -v wget >/dev/null 2>&1; then
      umask 077
      tmp="$helper_dir/.luna-mux-hook.$$"
      trap 'rm -f "$tmp"' EXIT HUP INT TERM
      printf '%s' "$body" >"$tmp"
      if wget -q -O /dev/null --timeout=5 \
          --header="Authorization: Bearer $token" \
          --header='Content-Type: application/json' \
          --post-file="$tmp" "$endpoint"; then
        log "hook transport=wget success"
        exit 0
      fi
      log "hook transport=wget failed"
    fi
    log "hook no_transport_succeeded"
    exit 3
    ;;
  agy-hook)
    event=${2:-}
    default_out='{}'
    if [ "$event" = "PreToolUse" ]; then
      default_out='{"decision":"allow"}'
    fi
    endpoint=${LUNA_MUX_HOOK_ENDPOINT:-}
    token=${LUNA_MUX_HOOK_AUTHORIZATION:-}
    if [ -z "$endpoint" ] || [ -z "$token" ]; then
      printf '%s\n' "$default_out"
      exit 0
    fi
    IFS= read -r body || true
    if [ -z "$body" ]; then
      printf '%s\n' "$default_out"
      exit 0
    fi
    MAX_BODY=1048576
    if [ "${#body}" -gt "$MAX_BODY" ]; then
      printf '%s\n' "$default_out"
      exit 0
    fi
    adapter=${LUNA_MUX_AGENT_ADAPTER:-agy}
    process_id=${LUNA_MUX_AGENT_PROCESS_ID:-}
    if command -v curl >/dev/null 2>&1; then
      umask 077
      curl_cfg="$helper_dir/.curl-agy-hook-$$.cfg"
      trap 'rm -f "$curl_cfg"' EXIT HUP INT TERM
      printf 'header = "Authorization: Bearer %s"\n' "$token" >"$curl_cfg"
      if resp=$(printf '%s' "$body" | curl --silent --show-error --fail --max-time 25 \
          -K "$curl_cfg" \
          -H "X-Luna-Mux-Agent-Adapter: $adapter" \
          -H "X-Luna-Mux-Agent-Process-Id: $process_id" \
          -H 'Content-Type: application/json' \
          --data-binary @- "$endpoint" 2>/dev/null); then
        rm -f "$curl_cfg"
        if [ -n "$resp" ]; then
          printf '%s\n' "$resp"
        else
          printf '%s\n' "$default_out"
        fi
        exit 0
      fi
      rm -f "$curl_cfg"
      log "agy-hook transport=curl failed"
    fi
    if command -v wget >/dev/null 2>&1; then
      umask 077
      tmp="$helper_dir/.luna-mux-agy-hook.$$"
      trap 'rm -f "$tmp"' EXIT HUP INT TERM
      printf '%s' "$body" >"$tmp"
      if resp=$(wget -q -O - --timeout=25 \
          --header="Authorization: Bearer $token" \
          --header="X-Luna-Mux-Agent-Adapter: $adapter" \
          --header="X-Luna-Mux-Agent-Process-Id: $process_id" \
          --header='Content-Type: application/json' \
          --post-file="$tmp" "$endpoint" 2>/dev/null); then
        if [ -n "$resp" ]; then
          printf '%s\n' "$resp"
        else
          printf '%s\n' "$default_out"
        fi
        exit 0
      fi
      log "agy-hook transport=wget failed"
    fi
    printf '%s\n' "$default_out"
    exit 0
    ;;
  luna-mcp)
    credentials_file=${LUNA_MUX_BROWSER_BRIDGE_CREDENTIALS:-}
    if [ -n "$credentials_file" ] && [ -r "$credentials_file" ]; then
      . "$credentials_file"
    fi
    port=${LUNA_MUX_LUNA_MCP_BRIDGE_PORT:-}
    token=${LUNA_MUX_LUNA_MCP_BRIDGE_TOKEN:-}
    if [ -z "$port" ] || [ -z "$token" ]; then
      log "luna-mcp missing_credentials"
      exit 2
    fi
    export LUNA_MUX_BRIDGE_PREAMBLE="LUNA_MUX_LUNA_MCP_V1 $token"
    if command -v socat >/dev/null 2>&1; then
      log "luna-mcp transport=socat port=$port"
      exec sh -c '{ printf "%s\n" "$LUNA_MUX_BRIDGE_PREAMBLE"; cat; } | socat - TCP:127.0.0.1:"$1"' \
        sh "$port"
    fi
    for nc in nc ncat; do
      if command -v "$nc" >/dev/null 2>&1; then
        log "luna-mcp transport=$nc port=$port"
        exec sh -c '{ printf "%s\n" "$LUNA_MUX_BRIDGE_PREAMBLE"; cat; } | "$2" 127.0.0.1 "$1"' \
          sh "$port" "$nc"
      fi
    done
    if command -v bash >/dev/null 2>&1; then
      log "luna-mcp transport=bash-dev-tcp port=$port"
      exec bash -c '
        exec 3<>/dev/tcp/127.0.0.1/$1 || exit 3
        printf "%s\n" "$LUNA_MUX_BRIDGE_PREAMBLE" >&3
        { cat >&3; } &
        cat <&3
        wait
      ' bash "$port"
    fi
    log "luna-mcp no_tcp_transport"
    exit 3
    ;;
  browser)
    # Codex/Claude may construct the MCP child environment from the explicit
    # MCP `env` map instead of inheriting every variable from the SSH shell.
    # Pass the generated environment file path through that map and load the
    # browser credentials here, inside the helper that owns the TCP stream.
    credentials_file=${LUNA_MUX_BROWSER_BRIDGE_CREDENTIALS:-}
    if [ -n "$credentials_file" ]; then
      if [ -r "$credentials_file" ]; then
        . "$credentials_file"
        log "browser credentials_file=loaded"
      else
        log "browser credentials_file=unreadable"
      fi
    fi
    port=${LUNA_MUX_BROWSER_BRIDGE_PORT:-}
    token=${LUNA_MUX_BROWSER_BRIDGE_TOKEN:-}
    if [ -z "$port" ] || [ -z "$token" ]; then
      log "browser missing_credentials port_set=$([ -n "$port" ] && printf yes || printf no) token_set=$([ -n "$token" ] && printf yes || printf no)"
      exit 2
    fi
    export LUNA_MUX_BRIDGE_PREAMBLE="LUNA_MUX_BROWSER_MCP_V1 $token"
    # nc variants and socat preserve stdin/stdout as a transparent stream.
    if command -v socat >/dev/null 2>&1; then
      log "browser transport=socat port=$port"
      exec sh -c '{ printf "%s\n" "$LUNA_MUX_BRIDGE_PREAMBLE"; cat; } | socat - TCP:127.0.0.1:"$1"' \
        sh "$port"
    fi
    for nc in nc ncat; do
      if command -v "$nc" >/dev/null 2>&1; then
        log "browser transport=$nc port=$port"
        exec sh -c '{ printf "%s\n" "$LUNA_MUX_BRIDGE_PREAMBLE"; cat; } | "$2" 127.0.0.1 "$1"' \
          sh "$port" "$nc"
      fi
    done
    # Bash's /dev/tcp is the last no-install fallback.  It is intentionally
    # invoked explicitly because /bin/sh may be dash or another shell.
    if command -v bash >/dev/null 2>&1; then
      log "browser transport=bash-dev-tcp port=$port"
      exec bash -c '
        exec 3<>/dev/tcp/127.0.0.1/$1 || exit 3
        printf "%s\n" "$LUNA_MUX_BRIDGE_PREAMBLE" >&3
        { cat >&3; } &
        cat <&3
        wait
      ' bash "$port"
    fi
    log "browser no_tcp_transport"
    exit 3
    ;;
  *)
    exit 2
    ;;
esac
"#;

#[derive(Debug)]
enum RemoteExecError {
    Unavailable,
    Timeout,
    Failed(String),
}

struct ClientHandler {
    session_id: String,
    bookmark: Bookmark,
    app: AppHandle,
    db: Arc<Database>,
    decisions: Arc<StdMutex<HashMap<String, oneshot::Sender<bool>>>>,
    forwarded_routes: ForwardedRoutes,
}

type ForwardedRoutes =
    Arc<StdMutex<HashMap<(String, u32), mpsc::UnboundedSender<russh::Channel<client::Msg>>>>>;

fn host_identity_fingerprint(identity: &PublicKeyOrCertificate) -> String {
    // Preserve the existing TOFU database format by pinning the actual host
    // public key, whether the server presents it directly or in a certificate.
    identity
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string()
}

fn deliver_forwarded<T>(
    routes: &StdMutex<HashMap<(String, u32), mpsc::UnboundedSender<T>>>,
    session_id: &str,
    port: u32,
    value: T,
) -> bool {
    routes
        .lock()
        .ok()
        .and_then(|routes| {
            routes
                .get(&(session_id.to_string(), port))
                .map(|sender| sender.send(value).is_ok())
        })
        .unwrap_or(false)
}

impl client::Handler for ClientHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        identity: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = host_identity_fingerprint(identity);
        let known = self
            .db
            .known_host(&self.bookmark.host, self.bookmark.port)
            .map_err(|error| anyhow!(error))?;
        if known.as_deref() == Some(&fingerprint) {
            return Ok(true);
        }
        let (send, receive) = oneshot::channel();
        self.decisions
            .lock()
            .map_err(|_| anyhow!("Host Key 状态锁已损坏"))?
            .insert(self.session_id.clone(), send);
        self.app.emit(
            "app:event",
            AppEvent::HostKey(HostKeyPrompt {
                session_id: self.session_id.clone(),
                host: self.bookmark.host.clone(),
                port: self.bookmark.port,
                fingerprint: fingerprint.clone(),
                status: if known.is_some() {
                    HostKeyStatus::Changed
                } else {
                    HostKeyStatus::Unknown
                },
                previous_fingerprint: known,
            }),
        )?;
        let accepted = tokio::time::timeout(Duration::from_secs(60), receive)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        self.decisions
            .lock()
            .map_err(|_| anyhow!("Host Key 状态锁已损坏"))?
            .remove(&self.session_id);
        if accepted {
            self.db
                .trust_host(&self.bookmark.host, self.bookmark.port, &fingerprint)
                .map_err(|error| anyhow!(error))?;
        }
        Ok(accepted)
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let routed = deliver_forwarded(
            &self.forwarded_routes,
            &self.session_id,
            connected_port,
            channel,
        );
        if routed {
            reply.accept().await;
        } else {
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
        }
        Ok(())
    }
}

pub struct ActiveSession {
    summary: RwLock<SessionSummary>,
    pub bookmark: Bookmark,
    handle: Mutex<Option<client::Handle<ClientHandler>>>,
    jump_handle: Mutex<Option<client::Handle<ClientHandler>>>,
    shell: Mutex<Option<russh::ChannelWriteHalf<client::Msg>>>,
    terminal_size: StdMutex<(u32, u32)>,
    sftp: Mutex<Option<Arc<SftpSession>>>,
    remote_home: Mutex<Option<String>>,
    remote_agent_runtime_dir: Mutex<Option<String>>,
    remote_list_mode: AtomicU8,
    paused_tx: tokio::sync::watch::Sender<bool>,
    closing: AtomicBool,
}

impl ActiveSession {
    fn summary(&self) -> SessionSummary {
        self.summary.read().expect("session summary lock").clone()
    }
    fn set_summary(&self, status: SessionStatus, error: Option<String>) {
        let mut summary = self.summary.write().expect("session summary lock");
        summary.status = status;
        summary.error = error;
    }
}

pub struct SessionManager {
    app: AppHandle,
    db: Arc<Database>,
    sessions: RwLock<HashMap<String, Arc<ActiveSession>>>,
    decisions: Arc<StdMutex<HashMap<String, oneshot::Sender<bool>>>>,
    forwarded_routes: ForwardedRoutes,
    event_observer: RwLock<Option<SessionEventObserver>>,
}

impl SessionManager {
    pub fn new(app: AppHandle, db: Arc<Database>) -> Arc<Self> {
        Arc::new(Self {
            app,
            db,
            sessions: RwLock::new(HashMap::new()),
            decisions: Arc::new(StdMutex::new(HashMap::new())),
            forwarded_routes: Arc::new(StdMutex::new(HashMap::new())),
            event_observer: RwLock::new(None),
        })
    }
    pub fn set_event_observer(&self, observer: SessionEventObserver) {
        *self.event_observer.write().expect("event observer lock") = Some(observer);
    }
    fn emit(&self, event: AppEvent) {
        if let Some(observer) = self
            .event_observer
            .read()
            .expect("event observer lock")
            .as_ref()
        {
            observer(event.clone());
        }
        let _ = self.app.emit("app:event", event);
    }
    pub fn list(&self) -> Vec<SessionSummary> {
        self.sessions
            .read()
            .expect("sessions lock")
            .values()
            .map(|session| session.summary())
            .collect()
    }
    pub fn get(&self, id: &str) -> Result<Arc<ActiveSession>, String> {
        self.sessions
            .read()
            .map_err(|_| "会话状态锁已损坏")?
            .get(id)
            .cloned()
            .ok_or_else(|| "SSH 会话未连接".into())
    }
    pub fn bookmark_id(&self, id: &str) -> Result<String, String> {
        Ok(self.get(id)?.bookmark.id.clone())
    }

    #[allow(dead_code)]
    pub fn connect(self: &Arc<Self>, input: ConnectInput) -> Result<SessionSummary, String> {
        let bookmark = self
            .db
            .get_bookmark(&input.bookmark_id)?
            .ok_or_else(|| "连接不存在".to_string())?;
        if !input.new_session {
            if let Some(existing) = self
                .sessions
                .read()
                .map_err(|_| "会话状态锁已损坏")?
                .values()
                .find(|session| {
                    session.bookmark.id == bookmark.id
                        && matches!(
                            session.summary().status,
                            SessionStatus::Connecting | SessionStatus::Connected
                        )
                })
            {
                return Ok(existing.summary());
            }
        }
        self.connect_with_id(input, Uuid::new_v4().to_string())
    }

    pub(crate) fn connect_with_id(
        self: &Arc<Self>,
        input: ConnectInput,
        session_id: String,
    ) -> Result<SessionSummary, String> {
        let bookmark = self
            .db
            .get_bookmark(&input.bookmark_id)?
            .ok_or_else(|| "连接不存在".to_string())?;
        if self
            .sessions
            .read()
            .map_err(|_| "会话状态锁已损坏")?
            .contains_key(&session_id)
        {
            return Err("终端 Runtime ID 已存在".into());
        }
        let summary = SessionSummary {
            id: session_id.clone(),
            bookmark_id: bookmark.id.clone(),
            title: bookmark.name.clone(),
            status: SessionStatus::Connecting,
            error: None,
        };
        let (paused_tx, _) = tokio::sync::watch::channel(false);
        let active = Arc::new(ActiveSession {
            summary: RwLock::new(summary.clone()),
            bookmark,
            handle: Mutex::new(None),
            jump_handle: Mutex::new(None),
            shell: Mutex::new(None),
            terminal_size: StdMutex::new(DEFAULT_TERMINAL_SIZE),
            sftp: Mutex::new(None),
            remote_home: Mutex::new(None),
            remote_agent_runtime_dir: Mutex::new(None),
            remote_list_mode: AtomicU8::new(REMOTE_LIST_MODE_UNKNOWN),
            paused_tx,
            closing: AtomicBool::new(false),
        });
        self.sessions
            .write()
            .map_err(|_| "会话状态锁已损坏")?
            .insert(session_id, active.clone());
        self.emit(AppEvent::Session(summary.clone()));
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = manager.establish(active.clone(), input).await {
                if let Some(handle) = active.handle.lock().await.take() {
                    let _ = handle
                        .disconnect(Disconnect::ByApplication, "", "English")
                        .await;
                }
                if let Some(jump) = active.jump_handle.lock().await.take() {
                    let _ = jump
                        .disconnect(Disconnect::ByApplication, "", "English")
                        .await;
                }
                if !active.closing.load(Ordering::Acquire) {
                    manager.fail(&active, error.to_string());
                }
            }
        });
        Ok(summary)
    }

    async fn establish(
        self: &Arc<Self>,
        active: Arc<ActiveSession>,
        input: ConnectInput,
    ) -> anyhow::Result<()> {
        let jump_bookmark = if active.bookmark.jump_bookmark_id.is_empty() {
            None
        } else {
            Some(
                self.db
                    .get_bookmark(&active.bookmark.jump_bookmark_id)
                    .map_err(|error| anyhow!(error))?
                    .ok_or_else(|| anyhow!("配置的跳板机连接不存在"))?,
            )
        };
        if jump_bookmark
            .as_ref()
            .is_some_and(|bookmark| !bookmark.jump_bookmark_id.is_empty())
        {
            return Err(anyhow!("当前仅支持单级跳板机"));
        }
        if let Some(jump) = jump_bookmark.as_ref() {
            let jump_credential = input
                .jump_credential
                .clone()
                .or_else(|| self.db.get_credential(&jump.id));
            let mut jump_handle = tokio::time::timeout(
                Duration::from_secs(20),
                self.open_connection(&active.summary().id, &jump, SessionTransport::Direct),
            )
            .await
            .map_err(|_| anyhow!("跳板机连接超时"))?
            .context("跳板机连接失败")?;
            if active.closing.load(Ordering::Acquire) {
                let _ = jump_handle
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
                return Ok(());
            }
            self.authenticate(&mut jump_handle, jump, jump_credential.as_deref())
                .await
                .context("跳板机认证失败")?;
            if active.closing.load(Ordering::Acquire) {
                let _ = jump_handle
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
                return Ok(());
            }
            if input.remember_jump_credential {
                if let Some(secret) = &input.jump_credential {
                    self.db
                        .save_credential(&jump.id, secret)
                        .map_err(|error| anyhow!(error))?;
                }
            }
            *active.jump_handle.lock().await = Some(jump_handle);
            if active.closing.load(Ordering::Acquire) {
                if let Some(jump) = active.jump_handle.lock().await.take() {
                    let _ = jump
                        .disconnect(Disconnect::ByApplication, "", "English")
                        .await;
                }
                return Ok(());
            }
        }
        if active.closing.load(Ordering::Acquire) {
            if let Some(jump) = active.jump_handle.lock().await.take() {
                let _ = jump
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            return Ok(());
        }
        let credential = input
            .credential
            .clone()
            .or_else(|| self.db.get_credential(&active.bookmark.id));
        let transport = if jump_bookmark.is_some() {
            SessionTransport::Jump(&active.jump_handle)
        } else {
            SessionTransport::Direct
        };
        let mut handle = self
            .open_connection(&active.summary().id, &active.bookmark, transport)
            .await?;
        if active.closing.load(Ordering::Acquire) {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "English")
                .await;
            if let Some(jump) = active.jump_handle.lock().await.take() {
                let _ = jump
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            return Ok(());
        }
        self.authenticate(&mut handle, &active.bookmark, credential.as_deref())
            .await?;
        if active.closing.load(Ordering::Acquire) {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "English")
                .await;
            if let Some(jump) = active.jump_handle.lock().await.take() {
                let _ = jump
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            return Ok(());
        }
        if input.remember_credential {
            if let Some(secret) = &input.credential {
                self.db
                    .save_credential(&active.bookmark.id, secret)
                    .map_err(|error| anyhow!(error))?;
            }
        }
        let channel = handle.channel_open_session().await?;
        let mut shell = active.shell.lock().await;
        if active.closing.load(Ordering::Acquire) {
            drop(shell);
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "English")
                .await;
            if let Some(jump) = active.jump_handle.lock().await.take() {
                let _ = jump
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            return Ok(());
        }
        let (cols, rows) = *active
            .terminal_size
            .lock()
            .map_err(|_| anyhow!("终端尺寸锁已损坏"))?;
        channel
            .request_pty(false, "xterm-256color", cols, rows, 0, 0, &[])
            .await?;
        // Environment requests do not assume the remote login shell's syntax.
        // Servers may ignore these; the PTY still advertises xterm-256color.
        for (name, value) in crate::terminal_environment::COLOR_ENVIRONMENT {
            channel.set_env(false, name, value).await?;
        }
        channel.request_shell(true).await?;
        if active.closing.load(Ordering::Acquire) {
            drop(shell);
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "English")
                .await;
            if let Some(jump) = active.jump_handle.lock().await.take() {
                let _ = jump
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            return Ok(());
        }
        let (reader, writer) = channel.split();
        *active.handle.lock().await = Some(handle);
        *shell = Some(writer);
        drop(shell);
        active.set_summary(SessionStatus::Connected, None);
        self.db
            .mark_connected(&active.bookmark.id)
            .map_err(|error| anyhow!(error))?;
        self.emit(AppEvent::Session(active.summary()));
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            manager.read_terminal(active, reader).await;
        });
        Ok(())
    }

    async fn open_connection(
        &self,
        session_id: &str,
        bookmark: &Bookmark,
        transport: SessionTransport<'_>,
    ) -> anyhow::Result<client::Handle<ClientHandler>> {
        connect_with_legacy_fallback(|legacy_compat| {
            Box::pin(async move {
                let stream = open_transport(bookmark, &transport).await?;
                self.connect_once(session_id, bookmark, legacy_compat, stream)
                    .await
            })
        })
        .await
    }

    async fn connect_once(
        &self,
        session_id: &str,
        bookmark: &Bookmark,
        legacy_compat: bool,
        stream: Transport,
    ) -> anyhow::Result<client::Handle<ClientHandler>> {
        let keepalive_interval = bookmark
            .keepalive_enabled
            .then(|| Duration::from_secs(bookmark.keepalive_interval_seconds as u64));
        let inactivity_timeout = keepalive_interval.map(|interval| {
            let multiplier = (bookmark.keepalive_count_max as u64).saturating_add(1).max(2);
            interval.saturating_mul(multiplier as u32)
        });
        let config = client::Config {
            inactivity_timeout,
            keepalive_interval,
            keepalive_max: bookmark.keepalive_count_max as usize,
            nodelay: true,
            preferred: preferred_algorithms(legacy_compat),
            ..Default::default()
        };
        let handler = ClientHandler {
            session_id: session_id.into(),
            bookmark: bookmark.clone(),
            app: self.app.clone(),
            db: self.db.clone(),
            decisions: self.decisions.clone(),
            forwarded_routes: self.forwarded_routes.clone(),
        };
        client::connect_stream(Arc::new(config), stream, handler).await
    }

    async fn authenticate(
        &self,
        handle: &mut client::Handle<ClientHandler>,
        bookmark: &Bookmark,
        credential: Option<&str>,
    ) -> anyhow::Result<()> {
        let success = match bookmark.auth_type {
            AuthType::Password => {
                let secret = credential.ok_or_else(|| anyhow!("连接需要输入密码"))?;
                if handle
                    .authenticate_password(bookmark.username.clone(), secret)
                    .await?
                    .success()
                {
                    true
                } else {
                    self.keyboard_interactive(handle, &bookmark.username, secret)
                        .await?
                }
            }
            AuthType::PrivateKey => {
                if bookmark.private_key_path.is_empty() {
                    return Err(anyhow!("连接未配置私钥文件"));
                }
                let key_path = bookmark.private_key_path.clone();
                let passphrase = credential.map(str::to_string);
                let key = tokio::task::spawn_blocking(move || {
                    keys::load_secret_key(&key_path, passphrase.as_deref())
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| anyhow!(error.to_string()))?
                .map_err(|error| anyhow!(error))?;
                let hash = handle.best_supported_rsa_hash().await?.flatten();
                handle
                    .authenticate_publickey(
                        bookmark.username.clone(),
                        PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                    )
                    .await?
                    .success()
            }
            AuthType::Agent => self.authenticate_agent(handle, &bookmark.username).await?,
        };
        if success {
            Ok(())
        } else {
            Err(anyhow!("SSH 认证失败"))
        }
    }

    async fn keyboard_interactive(
        &self,
        handle: &mut client::Handle<ClientHandler>,
        username: &str,
        secret: &str,
    ) -> anyhow::Result<bool> {
        let mut response = handle
            .authenticate_keyboard_interactive_start(username, None)
            .await?;
        for _ in 0..8 {
            match response {
                client::KeyboardInteractiveAuthResponse::Success => return Ok(true),
                client::KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
                client::KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                    response = handle
                        .authenticate_keyboard_interactive_respond(
                            prompts
                                .into_iter()
                                .map(|prompt| {
                                    if prompt.echo {
                                        String::new()
                                    } else {
                                        secret.to_string()
                                    }
                                })
                                .collect(),
                        )
                        .await?;
                }
            }
        }
        Ok(false)
    }

    #[cfg(unix)]
    async fn authenticate_agent(
        &self,
        handle: &mut client::Handle<ClientHandler>,
        username: &str,
    ) -> anyhow::Result<bool> {
        let mut agent = keys::agent::client::AgentClient::connect_env()
            .await
            .map_err(|error| anyhow!(error.to_string()))?;
        for identity in agent
            .request_identities()
            .await
            .map_err(|error| anyhow!(error.to_string()))?
        {
            let hash = handle.best_supported_rsa_hash().await?.flatten();
            let result = match identity {
                AgentIdentity::PublicKey { key, .. } => {
                    handle
                        .authenticate_publickey_with(username, key, hash, &mut agent)
                        .await
                }
                AgentIdentity::Certificate { certificate, .. } => {
                    handle
                        .authenticate_certificate_with(username, certificate, hash, &mut agent)
                        .await
                }
            };
            if result
                .map_err(|error| anyhow!(error.to_string()))?
                .success()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[cfg(windows)]
    async fn authenticate_agent(
        &self,
        handle: &mut client::Handle<ClientHandler>,
        username: &str,
    ) -> anyhow::Result<bool> {
        let mut agent =
            keys::agent::client::AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
        for identity in agent
            .request_identities()
            .await
            .map_err(|error| anyhow!(error.to_string()))?
        {
            let hash = handle.best_supported_rsa_hash().await?.flatten();
            let result = match identity {
                AgentIdentity::PublicKey { key, .. } => {
                    handle
                        .authenticate_publickey_with(username, key, hash, &mut agent)
                        .await
                }
                AgentIdentity::Certificate { certificate, .. } => {
                    handle
                        .authenticate_certificate_with(username, certificate, hash, &mut agent)
                        .await
                }
            };
            if result
                .map_err(|error| anyhow!(error.to_string()))?
                .success()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn read_terminal(
        self: Arc<Self>,
        active: Arc<ActiveSession>,
        mut reader: russh::ChannelReadHalf,
    ) {
        let mut decoder = Utf8Decoder::default();
        let session_id = active.summary().id;
        let mut paused_rx = active.paused_tx.subscribe();
        while let Some(message) = reader.wait().await {
            while *paused_rx.borrow_and_update() && !active.closing.load(Ordering::Acquire) {
                if paused_rx.changed().await.is_err() {
                    break;
                }
            }
            let mut should_break = false;
            let mut batch = String::new();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(16);
            let mut pending = Some(message);
            while let Some(current) = pending.take() {
                match current {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        batch.push_str(&decoder.push(&data))
                    }
                    ChannelMsg::Close | ChannelMsg::Eof => {
                        should_break = true;
                        break;
                    }
                    _ => {}
                }
                if batch.len() >= 32 * 1024 {
                    break;
                }
                match tokio::time::timeout_at(deadline, reader.wait()).await {
                    Ok(next) => pending = next,
                    Err(_) => break,
                }
            }
            if !batch.is_empty() {
                self.emit(AppEvent::TerminalData(TerminalData {
                    session_id: session_id.clone(),
                    data: batch,
                }));
            }
            if should_break {
                break;
            }
        }
        let tail = decoder.finish();
        if !tail.is_empty() {
            self.emit(AppEvent::TerminalData(TerminalData {
                session_id: session_id.clone(),
                data: tail,
            }));
        }
        if !active.closing.swap(true, Ordering::AcqRel) {
            if let Err(error) = self.cleanup_remote_agent_runtime(&active).await {
                eprintln!(
                    "Unable to clean remote Agent Runtime after SSH shell exit {session_id}: {error}"
                );
            }
            let _shell = active.shell.lock().await.take();
            let handle = active.handle.lock().await.take();
            let jump_handle = active.jump_handle.lock().await.take();
            let _sftp = active.sftp.lock().await.take();
            if let Some(handle) = handle.as_ref() {
                let _ = handle
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            if let Some(handle) = jump_handle.as_ref() {
                let _ = handle
                    .disconnect(Disconnect::ByApplication, "", "English")
                    .await;
            }
            if let Ok(mut routes) = self.forwarded_routes.lock() {
                routes.retain(|(sid, _), _| sid != &session_id);
            }
            active.set_summary(SessionStatus::Disconnected, None);
            self.emit(AppEvent::Session(active.summary()));
            if let Ok(mut sessions) = self.sessions.write() {
                sessions.remove(&session_id);
            }
        }
    }

    fn fail(&self, active: &Arc<ActiveSession>, message: String) {
        if active.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        active.set_summary(SessionStatus::Error, Some(message));
        self.emit(AppEvent::Session(active.summary()));
        self.sessions
            .write()
            .expect("sessions lock")
            .remove(&active.summary().id);
    }

    pub async fn write(&self, id: &str, data: String) -> Result<(), String> {
        let active = self.get(id)?;
        let shell = active.shell.lock().await;
        let writer = shell.as_ref().ok_or_else(|| "终端尚未就绪".to_string())?;
        writer
            .data(data.as_bytes())
            .await
            .map_err(|e| e.to_string())
    }
    pub async fn resize(&self, id: &str, cols: u32, rows: u32) -> Result<(), String> {
        let active = self.get(id)?;
        let size = (cols.max(1), rows.max(1));
        *active
            .terminal_size
            .lock()
            .map_err(|_| "终端尺寸锁已损坏".to_string())? = size;
        let shell = active.shell.lock().await;
        match shell.as_ref() {
            Some(writer) => writer
                .window_change(size.0, size.1, 0, 0)
                .await
                .map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }
    pub fn flow(&self, id: &str, paused: bool) -> Result<(), String> {
        let active = self.get(id)?;
        active.paused_tx.send_replace(paused);
        Ok(())
    }
    pub async fn disconnect(&self, id: &str) -> Result<(), String> {
        let active = self.get(id)?;
        let already_closing = active.closing.swap(true, Ordering::AcqRel);
        active.paused_tx.send_replace(false);
        if let Ok(mut decisions) = self.decisions.lock()
            && let Some(send) = decisions.remove(id)
        {
            let _ = send.send(false);
        }
        if let Err(error) = self.cleanup_remote_agent_runtime(&active).await {
            eprintln!("Unable to clean remote Agent Runtime for SSH session {id}: {error}");
        }
        let shell = active.shell.lock().await.take();
        let handle = active.handle.lock().await.take();
        let jump_handle = active.jump_handle.lock().await.take();
        let _sftp = active.sftp.lock().await.take();
        if let Some(shell) = shell.as_ref() {
            let _ = shell.close().await;
        }
        if let Some(handle) = handle.as_ref() {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "English")
                .await;
        }
        if let Some(handle) = jump_handle.as_ref() {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "", "English")
                .await;
        }
        if let Ok(mut routes) = self.forwarded_routes.lock() {
            routes.retain(|(session_id, _), _| session_id != id);
        }
        if !already_closing {
            active.set_summary(SessionStatus::Disconnected, None);
            self.emit(AppEvent::Session(active.summary()));
        }
        self.sessions
            .write()
            .map_err(|_| "会话状态锁已损坏")?
            .remove(id);
        Ok(())
    }
    pub fn host_key_decision(&self, id: &str, accept: bool) {
        if let Ok(mut decisions) = self.decisions.lock() {
            if let Some(send) = decisions.remove(id) {
                let _ = send.send(accept);
            }
        }
    }
    pub async fn disconnect_all(&self) {
        let ids: Vec<_> = self
            .sessions
            .read()
            .expect("sessions lock")
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let _ = self.disconnect(&id).await;
        }
    }

    pub async fn sftp(&self, id: &str) -> Result<Arc<SftpSession>, String> {
        let active = self.get(id)?;
        if let Some(sftp) = active.sftp.lock().await.as_ref() {
            return Ok(sftp.clone());
        }
        let channel = {
            let handle = active.handle.lock().await;
            handle
                .as_ref()
                .ok_or_else(|| "SSH 会话未连接".to_string())?
                .channel_open_session()
                .await
                .map_err(|e| e.to_string())?
        };
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| e.to_string())?;
        let sftp = Arc::new(
            SftpSession::new(channel.into_stream())
                .await
                .map_err(|e| e.to_string())?,
        );
        sftp.set_timeout(20);
        *active.sftp.lock().await = Some(sftp.clone());
        Ok(sftp)
    }
    pub async fn direct_tcpip(
        &self,
        id: &str,
        host: String,
        port: u16,
        origin_host: String,
        origin_port: u16,
    ) -> Result<russh::Channel<client::Msg>, String> {
        let active = self.get(id)?;
        let handle = active.handle.lock().await;
        handle
            .as_ref()
            .ok_or_else(|| "SSH 会话未连接".to_string())?
            .channel_open_direct_tcpip(host, port as u32, origin_host, origin_port as u32)
            .await
            .map_err(|e| e.to_string())
    }
    pub async fn request_remote_forward(
        &self,
        id: &str,
        address: String,
        port: u16,
    ) -> Result<(u16, mpsc::UnboundedReceiver<russh::Channel<client::Msg>>), String> {
        let active = self.get(id)?;
        let assigned = {
            let mut handle = active.handle.lock().await;
            handle
                .as_mut()
                .ok_or_else(|| "SSH 会话未连接".to_string())?
                .tcpip_forward(address, port as u32)
                .await
                .map_err(|e| e.to_string())?
        };
        let actual = if assigned == 0 { port as u32 } else { assigned };
        if actual == 0 {
            return Err("SSH 服务器没有分配远端转发端口".into());
        }
        let actual = u16::try_from(actual).map_err(|_| "服务器返回了无效端口".to_string())?;
        let (sender, receiver) = mpsc::unbounded_channel();
        self.forwarded_routes
            .lock()
            .map_err(|_| "远端转发路由锁已损坏")?
            .insert((id.to_string(), actual as u32), sender);
        Ok((actual, receiver))
    }

    pub async fn start_loopback_reverse_forward(
        self: &Arc<Self>,
        id: &str,
        local_port: u16,
    ) -> Result<u16, String> {
        let (remote_port, mut channels) = self
            .request_remote_forward(id, "127.0.0.1".into(), 0)
            .await?;
        let manager = self.clone();
        let runtime_id = id.to_string();
        tauri::async_runtime::spawn(async move {
            while let Some(channel) = channels.recv().await {
                tauri::async_runtime::spawn(async move {
                    let Ok(mut socket) = TcpStream::connect(("127.0.0.1", local_port)).await else {
                        return;
                    };
                    let mut stream = channel.into_stream();
                    let _ = copy_bidirectional(&mut socket, &mut stream).await;
                });
            }
            if let Ok(mut routes) = manager.forwarded_routes.lock() {
                routes.remove(&(runtime_id, remote_port as u32));
            }
        });
        Ok(remote_port)
    }

    pub async fn start_browser_mcp_reverse_forward(
        self: &Arc<Self>,
        id: &str,
        mux_session_id: String,
        cdp_port: u16,
        token: String,
    ) -> Result<u16, String> {
        let (remote_port, mut channels) = self
            .request_remote_forward(id, "127.0.0.1".into(), 0)
            .await?;
        let manager = self.clone();
        let runtime_id = id.to_string();
        crate::browser_runtime::record_remote_bridge_diagnostic(&format!(
            "browser reverse forward registered: runtime={runtime_id}, remote_port={remote_port}, session={mux_session_id}, cdp_port={cdp_port}"
        ));
        tauri::async_runtime::spawn(async move {
            while let Some(channel) = channels.recv().await {
                crate::browser_runtime::record_remote_bridge_diagnostic(&format!(
                    "browser reverse forward connection received: runtime={runtime_id}, remote_port={remote_port}"
                ));
                let mux_session_id = mux_session_id.clone();
                let token = token.clone();
                let runtime_id = runtime_id.clone();
                tauri::async_runtime::spawn(async move {
                    let result = crate::browser_runtime::bridge_remote_agent_browser_mcp(
                        channel.into_stream(),
                        &token,
                        &mux_session_id,
                        cdp_port,
                    )
                    .await;
                    if let Err(error) = result {
                        crate::browser_runtime::record_remote_bridge_diagnostic(&format!(
                            "remote forward bridge failed: runtime={runtime_id}, session={mux_session_id}, cdp_port={cdp_port}, error={error}"
                        ));
                        eprintln!(
                            "Remote Browser MCP bridge failed: runtime={runtime_id}, session={mux_session_id}, cdp_port={cdp_port}, error={error}"
                        );
                    }
                });
            }
            if let Ok(mut routes) = manager.forwarded_routes.lock() {
                routes.remove(&(runtime_id, remote_port as u32));
            }
        });
        Ok(remote_port)
    }

    pub async fn start_luna_mcp_stdio_reverse_forward(
        self: &Arc<Self>,
        id: &str,
        local_mcp_endpoint: String,
        local_mcp_auth_token: String,
        bridge_token: String,
    ) -> Result<u16, String> {
        let (remote_port, mut channels) = self
            .request_remote_forward(id, "127.0.0.1".into(), 0)
            .await?;
        let manager = self.clone();
        let runtime_id = id.to_string();
        tauri::async_runtime::spawn(async move {
            while let Some(channel) = channels.recv().await {
                let local_mcp_endpoint = local_mcp_endpoint.clone();
                let local_mcp_auth_token = local_mcp_auth_token.clone();
                let bridge_token = bridge_token.clone();
                let runtime_id = runtime_id.clone();
                tauri::async_runtime::spawn(async move {
                    let result = crate::luna_mcp_proxy::bridge_remote_luna_mcp(
                        channel.into_stream(),
                        &bridge_token,
                        &local_mcp_endpoint,
                        &local_mcp_auth_token,
                    )
                    .await;
                    if let Err(error) = result {
                        eprintln!(
                            "Remote Luna MCP stdio bridge failed: runtime={runtime_id}, error={error}"
                        );
                    }
                });
            }
            if let Ok(mut routes) = manager.forwarded_routes.lock() {
                routes.remove(&(runtime_id, remote_port as u32));
            }
        });
        Ok(remote_port)
    }

    pub async fn install_remote_agy_plugin(&self, id: &str) -> Result<String, String> {
        let home = self.remote_home(id).await?;
        let gemini = format!("{home}/.gemini");
        let config = format!("{gemini}/config");
        let plugins = format!("{config}/plugins");
        let plugin_dir = format!("{plugins}/{}", crate::agy_adapter::PLUGIN_NAME);
        let sftp = self.sftp(id).await?;
        for directory in [&gemini, &config, &plugins, &plugin_dir] {
            if !sftp
                .try_exists(directory.to_string())
                .await
                .map_err(|error| error.to_string())?
            {
                sftp.create_dir(directory.to_string())
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        for (name, contents, permissions) in crate::agy_adapter::remote_plugin_files(&plugin_dir) {
            let path = format!("{plugin_dir}/{name}");
            let current = sftp.read(path.clone()).await.ok();
            if current.as_deref() != Some(contents.as_bytes()) {
                let temporary = format!("{path}.{}.part", Uuid::new_v4().simple());
                let mut metadata = FileAttributes::empty();
                metadata.permissions = Some(permissions);
                let mut file = sftp
                    .open_with_flags_and_attributes(
                        temporary.clone(),
                        OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                        metadata,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                file.write_all(contents.as_bytes())
                    .await
                    .map_err(|error| error.to_string())?;
                file.shutdown().await.map_err(|error| error.to_string())?;
                if sftp.try_exists(path.clone()).await.unwrap_or(false) {
                    sftp.remove_file(path.clone())
                        .await
                        .map_err(|error| error.to_string())?;
                }
                sftp.rename(temporary, path)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(plugin_dir)
    }

    pub async fn install_remote_agent_helper(&self, id: &str) -> Result<String, String> {
        self.install_remote_support_file(id, id, "remote-agent", REMOTE_AGENT_HELPER, 0o700)
            .await
    }

    pub async fn install_remote_dsh_support(
        &self,
        id: &str,
        context: &crate::terminal_runtime_contract::TerminalRuntimeContext,
    ) -> Result<(), String> {
        use crate::dsh_tui_adapter::{self, BRIDGE_NAME, LAUNCH_NAME, PATCH_NAME};
        let bridge = self
            .install_remote_support_file(id, id, BRIDGE_NAME, dsh_tui_adapter::BRIDGE, 0o600)
            .await?;
        let bin = bridge
            .rsplit_once('/')
            .ok_or("Invalid remote DSH support path")?
            .0;
        let helper = format!("{bin}/remote-agent");
        let patch = dsh_tui_adapter::patch(&bridge, &helper, true, context);
        let patch_path = self
            .install_remote_support_file(id, id, PATCH_NAME, &patch, 0o600)
            .await?;
        let script = dsh_tui_adapter::posix_script(
            "command dsh-tui",
            &patch_path,
            &format!("{} hook", crate::shell_quoting::shell_quote(&helper)),
            "",
        );
        self.install_remote_support_file(id, id, LAUNCH_NAME, &script, 0o700)
            .await?;
        Ok(())
    }

    /// Read only the non-secret helper log and presence marker for diagnostics.
    /// The environment file is intentionally never returned because it contains
    /// hook/MCP credentials.
    pub async fn remote_agent_diagnostic(
        &self,
        id: &str,
        runtime_id: &str,
    ) -> Result<(bool, Option<String>), String> {
        if !is_valid_remote_agent_runtime_id(runtime_id) {
            return Err("远程 Agent Runtime ID 无效".into());
        }
        let home = self.remote_home(id).await?;
        let root = format!("{home}/.luna-mux/runtime/{runtime_id}");
        let helper = format!("{root}/bin/remote-agent");
        let log = format!("{root}/bin/remote-agent.log");
        let sftp = self.sftp(id).await?;
        let exists = sftp
            .try_exists(helper)
            .await
            .map_err(|error| error.to_string())?;
        let log = sftp.read(log).await.ok().map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .chars()
                .rev()
                .take(16 * 1024)
                .collect::<String>()
                .chars()
                .rev()
                .collect()
        });
        Ok((exists, log))
    }

    async fn install_remote_support_file(
        &self,
        id: &str,
        runtime_id: &str,
        name: &str,
        contents: &str,
        permissions: u32,
    ) -> Result<String, String> {
        let root = self.remote_agent_runtime_root(id, runtime_id).await?;
        let bin = format!("{root}/bin");
        let path = format!("{bin}/{name}");
        let sftp = self.sftp(id).await?;
        for directory in [&root, &bin] {
            if !sftp
                .try_exists(directory.to_string())
                .await
                .map_err(|error| error.to_string())?
            {
                sftp.create_dir(directory.to_string())
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        let current = sftp.read(path.clone()).await.ok();
        if current.as_deref() != Some(contents.as_bytes()) {
            let temporary = format!("{path}.{}.part", Uuid::new_v4().simple());
            let mut metadata = FileAttributes::empty();
            metadata.permissions = Some(permissions);
            let mut file = sftp
                .open_with_flags_and_attributes(
                    temporary.clone(),
                    OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                    metadata,
                )
                .await
                .map_err(|error| error.to_string())?;
            file.write_all(contents.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
            file.shutdown().await.map_err(|error| error.to_string())?;
            if sftp.try_exists(path.clone()).await.unwrap_or(false) {
                sftp.remove_file(path.clone())
                    .await
                    .map_err(|error| error.to_string())?;
            }
            sftp.rename(temporary, path.clone())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(path)
    }

    async fn remote_agent_runtime_root(
        &self,
        id: &str,
        runtime_id: &str,
    ) -> Result<String, String> {
        if !is_valid_remote_agent_runtime_id(runtime_id) {
            return Err("远端 Agent Runtime ID 无效".into());
        }
        let active = self.get(id)?;
        let home = self.remote_home(id).await?;
        let luna_root = format!("{home}/.luna-mux");
        let runtime_parent = format!("{luna_root}/runtime");
        let runtime_root = format!("{runtime_parent}/{runtime_id}");
        *active.remote_agent_runtime_dir.lock().await = Some(runtime_root.clone());
        let sftp = self.sftp(id).await?;
        for directory in [luna_root, runtime_parent, runtime_root.clone()] {
            if !sftp
                .try_exists(directory.clone())
                .await
                .map_err(|error| error.to_string())?
            {
                sftp.create_dir(directory.clone())
                    .await
                    .map_err(|error| error.to_string())?;
            }
            let _ = sftp
                .set_metadata(
                    directory,
                    russh_sftp::protocol::FileAttributes {
                        permissions: Some(0o700),
                        ..Default::default()
                    },
                )
                .await;
        }
        Ok(runtime_root)
    }

    async fn cleanup_remote_agent_runtime(&self, active: &ActiveSession) -> Result<(), String> {
        let Some(path) = active.remote_agent_runtime_dir.lock().await.take() else {
            return Ok(());
        };
        let existing_sftp = active.sftp.lock().await.clone();
        let sftp = if let Some(sftp) = existing_sftp {
            sftp
        } else {
            let id = active.summary().id;
            self.sftp(&id).await?
        };
        if sftp
            .try_exists(path.clone())
            .await
            .map_err(|error| error.to_string())?
        {
            self.remove_remote_entry(&sftp, path).await?;
        }
        Ok(())
    }

    pub async fn cleanup_remote_agent_runtime_for_session(&self, id: &str) -> Result<(), String> {
        let active = self.get(id)?;
        self.cleanup_remote_agent_runtime(&active).await
    }

    pub async fn remote_command_path(&self, id: &str, command: &str) -> Option<String> {
        let active = self.get(id).ok()?;
        // Resolve the command with the shell's native lookup builtin.  zsh's
        // `whence` and Bash's `type -P` avoid treating an alias/function as a
        // path, while the POSIX fallback works for sh/dash.  The marker keeps
        // startup-script output (common on macOS) from being mistaken for the
        // executable path.  The fallback below loads the user's login shell
        // configuration, where Homebrew/npm/fnm PATH entries usually live.
        let lookup = remote_agent_command_lookup(command);
        let probe = remote_interactive_shell_fallback(&lookup);
        let output = self.exec_remote(&active, &probe).await.ok()?;
        parse_remote_command_path(&output)
    }

    pub async fn remote_codex_developer_instructions(&self, id: &str) -> Option<String> {
        let home = self.remote_home(id).await.ok()?;
        let contents = self
            .sftp(id)
            .await
            .ok()?
            .read(format!("{home}/.codex/config.toml"))
            .await
            .ok()?;
        toml::from_str::<toml::Value>(&String::from_utf8_lossy(&contents))
            .ok()?
            .get("developer_instructions")?
            .as_str()
            .map(str::to_owned)
    }

    pub async fn install_remote_runtime_shim(
        &self,
        id: &str,
        runtime_id: &str,
        name: &str,
        contents: &str,
    ) -> Result<(String, String), String> {
        let root = self.remote_agent_runtime_root(id, runtime_id).await?;
        let bin = format!("{root}/bin");
        let path = format!("{bin}/{name}");
        let sftp = self.sftp(id).await?;
        for directory in [root, bin.clone()] {
            if !sftp
                .try_exists(directory.clone())
                .await
                .map_err(|error| error.to_string())?
            {
                sftp.create_dir(directory)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        let mut metadata = FileAttributes::empty();
        metadata.permissions = Some(0o700);
        let mut file = sftp
            .open_with_flags_and_attributes(
                path.clone(),
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                metadata,
            )
            .await
            .map_err(|error| error.to_string())?;
        file.write_all(contents.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        file.shutdown().await.map_err(|error| error.to_string())?;
        Ok((bin, path))
    }

    pub async fn verify_remote_agent_requirements(
        &self,
        id: &str,
        command: &str,
        requires_hook_helper: bool,
        requires_tcp_helper: bool,
    ) -> Result<(), String> {
        let active = self.get(id)?;
        // Remote integration no longer requires Python. Hook forwarding uses
        // curl or wget; Browser MCP uses socat, nc/ncat, or bash /dev/tcp.
        let hook_tools = if requires_hook_helper {
            " && (command -v curl >/dev/null 2>&1 || command -v wget >/dev/null 2>&1)"
        } else {
            ""
        };
        let tcp_tools = if requires_tcp_helper {
            " && (command -v socat >/dev/null 2>&1 || command -v nc >/dev/null 2>&1 || command -v ncat >/dev/null 2>&1 || command -v bash >/dev/null 2>&1)"
        } else {
            ""
        };
        let requirements = format!(
            "({}) >/dev/null 2>&1{}{}",
            remote_agent_command_lookup(command),
            hook_tools,
            tcp_tools,
        );
        let probe = remote_interactive_shell_fallback(&requirements);
        self.exec_remote(&active, &probe)
            .await
            .map(|_| ())
            .map_err(|error| match error {
                RemoteExecError::Unavailable => "远端 SSH 服务器不支持命令探测".into(),
                RemoteExecError::Timeout => "远端 Agent 依赖检查超时".into(),
                RemoteExecError::Failed(_) => {
                    let mut dependencies = Vec::new();
                    if requires_tcp_helper {
                        dependencies.push("socat/nc/ncat/bash 中的 TCP 工具");
                    }
                    if requires_hook_helper {
                        dependencies.push("curl/wget");
                    }
                    if dependencies.is_empty() {
                        format!("远端需要可用的 {command}")
                    } else {
                        format!(
                            "远端需要可用的 {command}，以及{}",
                            dependencies.join(" 和 ")
                        )
                    }
                }
            })
    }

    pub async fn remove_remote_file(&self, id: &str, path: &str) {
        if let Ok(sftp) = self.sftp(id).await {
            let _ = sftp.remove_file(path.to_string()).await;
        }
    }

    pub async fn write_agent_environment_file(
        &self,
        id: &str,
        runtime_id: &str,
        hook_endpoint: &str,
        hook_token: &str,
        mcp: Option<(&str, &str)>,
        browser_bridge: Option<(u16, &str)>,
        luna_mcp_bridge: Option<(u16, &str)>,
    ) -> Result<String, String> {
        let runtime_root = self.remote_agent_runtime_root(id, runtime_id).await?;
        let path = format!("{runtime_root}/agent-{}.env", Uuid::new_v4().simple());
        let sftp = self.sftp(id).await?;
        let contents = agent_environment_contents(
            hook_endpoint,
            hook_token,
            mcp,
            browser_bridge,
            luna_mcp_bridge,
        );
        let mut metadata = FileAttributes::empty();
        metadata.permissions = Some(0o600);
        let mut file = sftp
            .open_with_flags_and_attributes(
                path.clone(),
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                metadata,
            )
            .await
            .map_err(|error| error.to_string())?;
        file.write_all(contents.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        file.shutdown().await.map_err(|error| error.to_string())?;
        Ok(path)
    }
    pub async fn write_persistent_agent_environment_file(
        &self,
        id: &str,
        runtime_id: &str,
        hook_endpoint: &str,
        hook_token: &str,
        mcp: (&str, &str),
        browser_bridge: Option<(u16, &str)>,
        luna_mcp_bridge: Option<(u16, &str)>,
    ) -> Result<String, String> {
        let runtime_root = self.remote_agent_runtime_root(id, runtime_id).await?;
        let path = format!("{runtime_root}/agent.env");
        let sftp = self.sftp(id).await?;
        let contents = agent_environment_contents(
            hook_endpoint,
            hook_token,
            Some(mcp),
            browser_bridge,
            luna_mcp_bridge,
        );
        let mut metadata = FileAttributes::empty();
        metadata.permissions = Some(0o600);
        let mut file = sftp
            .open_with_flags_and_attributes(
                path.clone(),
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                metadata,
            )
            .await
            .map_err(|error| error.to_string())?;
        file.write_all(contents.as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        file.shutdown().await.map_err(|error| error.to_string())?;
        Ok(path)
    }

    pub async fn cancel_remote_forward(
        &self,
        id: &str,
        address: String,
        port: u16,
    ) -> Result<(), String> {
        if let Ok(mut routes) = self.forwarded_routes.lock() {
            routes.remove(&(id.to_string(), port as u32));
        }
        let active = self.get(id)?;
        let handle = active.handle.lock().await;
        handle
            .as_ref()
            .ok_or_else(|| "SSH 会话未连接".to_string())?
            .cancel_tcpip_forward(address, port as u32)
            .await
            .map_err(|e| e.to_string())
    }
    pub async fn remote_home(&self, id: &str) -> Result<String, String> {
        let active = self.get(id)?;
        let mut cached = active.remote_home.lock().await;
        if let Some(path) = cached.as_ref() {
            return Ok(path.clone());
        }
        if let Ok(output) = self.exec_remote(&active, "printf '%s' \"$HOME\"").await {
            let path = output.trim().to_string();
            if path.starts_with('/') {
                *cached = Some(path.clone());
                return Ok(path);
            }
        }
        let path = self
            .sftp(id)
            .await?
            .canonicalize(".")
            .await
            .map_err(|e| e.to_string())?;
        *cached = Some(path.clone());
        Ok(path)
    }
    pub async fn list_remote(&self, id: &str, path: String) -> Result<Vec<DirectoryEntry>, String> {
        let active = self.get(id)?;
        if active.remote_list_mode.load(Ordering::Acquire) != REMOTE_LIST_MODE_SFTP {
            match self.list_remote_with_exec(&active, &path).await {
                Ok(entries) => {
                    active
                        .remote_list_mode
                        .store(REMOTE_LIST_MODE_EXEC, Ordering::Release);
                    return Ok(entries);
                }
                Err(RemoteExecError::Unavailable) => {
                    active
                        .remote_list_mode
                        .store(REMOTE_LIST_MODE_SFTP, Ordering::Release);
                }
                Err(RemoteExecError::Timeout) => {}
                Err(RemoteExecError::Failed(message)) => return Err(message),
            }
        }
        self.list_remote_with_sftp(id, path).await
    }
    async fn list_remote_with_exec(
        &self,
        active: &ActiveSession,
        path: &str,
    ) -> Result<Vec<DirectoryEntry>, RemoteExecError> {
        let encoded_path = STANDARD.encode(path.as_bytes());
        let command = remote_list_command(&encoded_path);
        let output = self.exec_remote(active, &command).await?;
        let parsed = parse_remote_entries(&output);
        #[cfg(debug_assertions)]
        match &parsed {
            Ok(entries) => eprintln!(
                "remote directory Python protocol succeeded: path={path:?}, entries={}",
                entries.len()
            ),
            Err(_) => eprintln!(
                "remote directory Python protocol failed: path={path:?}, bytes={}, response={:?}",
                output.len(),
                output.chars().take(512).collect::<String>()
            ),
        }
        parsed
    }
    async fn list_remote_with_sftp(
        &self,
        id: &str,
        path: String,
    ) -> Result<Vec<DirectoryEntry>, String> {
        let entries = self
            .sftp(id)
            .await?
            .read_dir(path)
            .await
            .map_err(|e| e.to_string())?;
        Ok(entries
            .map(|entry| {
                let metadata = entry.metadata();
                let kind = match entry.file_type() {
                    FileType::Dir => EntryKind::Directory,
                    FileType::File => EntryKind::File,
                    FileType::Symlink => EntryKind::Symlink,
                    _ => EntryKind::Other,
                };
                DirectoryEntry {
                    name: entry.file_name(),
                    path: entry.path(),
                    kind,
                    size: metadata.size,
                    modified_at: metadata.mtime.map(|value| value as i64 * 1000),
                }
            })
            .collect())
    }
    async fn exec_remote(
        &self,
        active: &ActiveSession,
        command: &str,
    ) -> Result<String, RemoteExecError> {
        let deadline = tokio::time::Instant::now() + REMOTE_EXEC_TIMEOUT;
        let mut channel = tokio::time::timeout_at(deadline, async {
            let handle = active.handle.lock().await;
            let channel = handle
                .as_ref()
                .ok_or(RemoteExecError::Unavailable)?
                .channel_open_session()
                .await
                .map_err(|_| RemoteExecError::Unavailable)?;
            Ok::<_, RemoteExecError>(channel)
        })
        .await
        .map_err(|_| RemoteExecError::Timeout)??;
        match tokio::time::timeout_at(deadline, channel.exec(true, command)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                let _ = channel.close().await;
                return Err(RemoteExecError::Unavailable);
            }
            Err(_) => {
                let _ = channel.close().await;
                return Err(RemoteExecError::Timeout);
            }
        }
        let read_output = async {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut exit_status = None;
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } => {
                        if stdout.len().saturating_add(data.len()) > REMOTE_EXEC_OUTPUT_LIMIT {
                            let _ = channel.close().await;
                            return Err(RemoteExecError::Failed("远端目录内容过大".into()));
                        }
                        stdout.extend_from_slice(&data);
                    }
                    ChannelMsg::ExtendedData { data, .. } => {
                        if stderr.len().saturating_add(data.len()) <= REMOTE_EXEC_OUTPUT_LIMIT {
                            stderr.extend_from_slice(&data);
                        }
                    }
                    ChannelMsg::ExitStatus {
                        exit_status: status,
                    } => exit_status = Some(status),
                    ChannelMsg::ExitSignal { error_message, .. } => {
                        return Err(RemoteExecError::Failed(if error_message.is_empty() {
                            "远端目录命令被终止".into()
                        } else {
                            error_message
                        }));
                    }
                    _ => {}
                }
            }
            if let Some(status) = exit_status.filter(|status| *status != 0) {
                let message = String::from_utf8_lossy(&stderr).trim().to_string();
                let message = if message.is_empty() {
                    format!("远端命令退出码 {status}")
                } else {
                    message
                };
                return Err(if status == 127 {
                    RemoteExecError::Unavailable
                } else {
                    RemoteExecError::Failed(message)
                });
            }
            String::from_utf8(stdout)
                .map_err(|_| RemoteExecError::Failed("远端目录响应不是 UTF-8 文本".into()))
        };
        match tokio::time::timeout_at(deadline, read_output).await {
            Ok(result) => result,
            Err(_) => {
                let _ = channel.close().await;
                Err(RemoteExecError::Timeout)
            }
        }
    }
    pub async fn remote_tree(
        &self,
        id: &str,
        root: &str,
    ) -> Result<HashMap<String, DirectoryEntry>, String> {
        let sftp = self.sftp(id).await?;
        let mut result = HashMap::new();
        let mut pending = vec![(root.trim_end_matches('/').to_string(), String::new())];
        while let Some((directory, prefix)) = pending.pop() {
            for entry in sftp
                .read_dir(if directory.is_empty() {
                    "/".to_string()
                } else {
                    directory.clone()
                })
                .await
                .map_err(|e| e.to_string())?
            {
                let metadata = entry.metadata();
                if metadata.is_symlink() {
                    return Err(format!("暂不支持部署符号链接：{}", entry.path()));
                }
                let relative = if prefix.is_empty() {
                    entry.file_name()
                } else {
                    format!("{prefix}/{}", entry.file_name())
                };
                if metadata.is_dir() {
                    pending.push((entry.path(), relative));
                } else if metadata.is_regular() {
                    result.insert(
                        relative,
                        DirectoryEntry {
                            name: entry.file_name(),
                            path: entry.path(),
                            kind: EntryKind::File,
                            size: metadata.size,
                            modified_at: metadata.mtime.map(|value| value as i64 * 1000),
                        },
                    );
                }
            }
        }
        Ok(result)
    }
    pub async fn create_remote_directory(&self, id: &str, path: String) -> Result<(), String> {
        self.sftp(id)
            .await?
            .create_dir(path)
            .await
            .map_err(|e| e.to_string())
    }
    pub async fn rename_remote(&self, id: &str, from: String, to: String) -> Result<(), String> {
        self.sftp(id)
            .await?
            .rename(from, to)
            .await
            .map_err(|e| e.to_string())
    }
    pub async fn remove_remote(&self, id: &str, paths: Vec<String>) -> Result<(), String> {
        let sftp = self.sftp(id).await?;
        for path in paths {
            self.remove_remote_entry(&sftp, path).await?;
        }
        Ok(())
    }
    #[async_recursion]
    async fn remove_remote_entry(&self, sftp: &SftpSession, path: String) -> Result<(), String> {
        let metadata = sftp
            .symlink_metadata(path.clone())
            .await
            .map_err(|e| e.to_string())?;
        if metadata.is_dir() {
            let entries = sftp
                .read_dir(path.clone())
                .await
                .map_err(|e| e.to_string())?;
            for entry in entries {
                self.remove_remote_entry(sftp, entry.path()).await?;
            }
            sftp.remove_dir(path).await.map_err(|e| e.to_string())
        } else {
            sftp.remove_file(path).await.map_err(|e| e.to_string())
        }
    }
    pub async fn preview_remote(
        &self,
        id: &str,
        path: String,
        position: PreviewPosition,
    ) -> Result<FilePreview, String> {
        let sftp = self.sftp(id).await?;
        let metadata = sftp
            .symlink_metadata(path.clone())
            .await
            .map_err(|e| e.to_string())?;
        if !metadata.is_regular() {
            return Err("只能预览普通文件".into());
        }
        let size = metadata.len();
        let length = size.min(1024 * 1024) as usize;
        let mut file = sftp.open(path).await.map_err(|e| e.to_string())?;
        if matches!(position, PreviewPosition::End) {
            file.seek(io::SeekFrom::Start(size.saturating_sub(length as u64)))
                .await
                .map_err(|e| e.to_string())?;
        }
        let mut data = Vec::with_capacity(length);
        let mut remaining = length;
        let mut chunk = [0_u8; 8192];
        while remaining > 0 {
            let to_read = remaining.min(chunk.len());
            let n = file
                .read(&mut chunk[..to_read])
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..n]);
            remaining -= n;
        }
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
}

fn agent_environment_contents(
    hook_endpoint: &str,
    hook_token: &str,
    mcp: Option<(&str, &str)>,
    browser_bridge: Option<(u16, &str)>,
    luna_mcp_bridge: Option<(u16, &str)>,
) -> String {
    let mut contents = format!(
        "LUNA_MUX_HOOK_ENDPOINT={}\nLUNA_MUX_HOOK_AUTHORIZATION={}\n",
        shell_quote(hook_endpoint),
        shell_quote(hook_token),
    );
    if let Some((mcp_endpoint, mcp_token)) = mcp {
        contents.push_str(&format!(
            "LUNA_MUX_MCP_ENDPOINT={}\nLUNA_MUX_MCP_AUTHORIZATION={}\n",
            shell_quote(mcp_endpoint),
            shell_quote(mcp_token),
        ));
    }
    if let Some((port, token)) = browser_bridge {
        contents.push_str(&format!(
            "LUNA_MUX_BROWSER_BRIDGE_PORT={}\nLUNA_MUX_BROWSER_BRIDGE_TOKEN={}\n",
            shell_quote(&port.to_string()),
            shell_quote(token),
        ));
    }
    if let Some((port, token)) = luna_mcp_bridge {
        contents.push_str(&format!(
            "LUNA_MUX_LUNA_MCP_BRIDGE_PORT={}\nLUNA_MUX_LUNA_MCP_BRIDGE_TOKEN={}\n",
            shell_quote(&port.to_string()),
            shell_quote(token),
        ));
    }
    contents
}

fn is_valid_remote_agent_runtime_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod agent_hook_forwarder_tests {
    use super::{
        REMOTE_AGENT_HELPER, agent_environment_contents, is_valid_remote_agent_runtime_id,
    };

    #[test]
    fn remote_runtime_directory_names_cannot_escape_the_runtime_root() {
        assert!(is_valid_remote_agent_runtime_id(
            "0198af43-f96e-7161-87a1-cf2f1c181294"
        ));
        assert!(is_valid_remote_agent_runtime_id("runtime_1"));
        assert!(!is_valid_remote_agent_runtime_id("../runtime-1"));
        assert!(!is_valid_remote_agent_runtime_id("runtime/1"));
        assert!(!is_valid_remote_agent_runtime_id(""));
    }

    #[test]
    fn remote_helper_is_dependency_light_and_contains_no_runtime_credentials() {
        assert!(REMOTE_AGENT_HELPER.contains("curl"));
        assert!(REMOTE_AGENT_HELPER.contains("wget"));
        assert!(REMOTE_AGENT_HELPER.contains("socat"));
        assert!(REMOTE_AGENT_HELPER.contains("/dev/tcp"));
        assert!(REMOTE_AGENT_HELPER.contains("LUNA_MUX_HOOK_ENDPOINT"));
        assert!(REMOTE_AGENT_HELPER.contains("MAX_BODY=1048576"));
        assert!(REMOTE_AGENT_HELPER.contains("if printf '%s' \"$body\" | curl"));
        assert!(REMOTE_AGENT_HELPER.contains("if wget -q -O /dev/null"));
        assert!(REMOTE_AGENT_HELPER.contains("exit 0"));
        assert!(REMOTE_AGENT_HELPER.contains("printf \"%s\\n\""));
        assert!(!REMOTE_AGENT_HELPER.contains("printf \"%s\\\\n\""));
        assert!(REMOTE_AGENT_HELPER.contains("agy-hook)"));
        assert!(REMOTE_AGENT_HELPER.contains("luna-mcp)"));
        assert!(REMOTE_AGENT_HELPER.contains("LUNA_MUX_LUNA_MCP_V1"));
        assert!(!REMOTE_AGENT_HELPER.contains("lmxh_"));
        assert!(!REMOTE_AGENT_HELPER.contains("lmxbm_"));
        assert!(!REMOTE_AGENT_HELPER.contains("lmxlm_"));
    }

    #[test]
    fn one_time_environment_contains_both_quoted_tokens() {
        let contents = agent_environment_contents(
            "http://127.0.0.1:43127/v1/hooks",
            "lmxh_hook-secret",
            Some(("http://127.0.0.1:43128/mcp", "lmx_control-secret")),
            Some((43129, "lmxbm_browser-secret")),
            Some((43130, "lmxlm_luna-secret")),
        );
        assert!(contents.contains("LUNA_MUX_HOOK_ENDPOINT='http://127.0.0.1:43127/v1/hooks'"));
        assert!(contents.contains("LUNA_MUX_HOOK_AUTHORIZATION='lmxh_hook-secret'"));
        assert!(contents.contains("LUNA_MUX_MCP_AUTHORIZATION='lmx_control-secret'"));
        assert!(contents.contains("LUNA_MUX_MCP_ENDPOINT='http://127.0.0.1:43128/mcp'"));
        assert!(contents.contains("LUNA_MUX_BROWSER_BRIDGE_PORT='43129'"));
        assert!(contents.contains("LUNA_MUX_BROWSER_BRIDGE_TOKEN='lmxbm_browser-secret'"));
        assert!(contents.contains("LUNA_MUX_LUNA_MCP_BRIDGE_PORT='43130'"));
        assert!(contents.contains("LUNA_MUX_LUNA_MCP_BRIDGE_TOKEN='lmxlm_luna-secret'"));
        assert_eq!(contents.lines().count(), 8);
    }

    #[test]
    fn tracking_only_environment_omits_mcp_and_browser_credentials() {
        let contents = agent_environment_contents(
            "http://127.0.0.1:43127/v1/hooks",
            "lmxh_hook-secret",
            None,
            None,
            None,
        );
        assert!(contents.contains("LUNA_MUX_HOOK_AUTHORIZATION='lmxh_hook-secret'"));
        assert!(!contents.contains("LUNA_MUX_MCP_AUTHORIZATION"));
        assert!(!contents.contains("LUNA_MUX_MCP_ENDPOINT"));
        assert!(!contents.contains("LUNA_MUX_BROWSER_BRIDGE"));
        assert!(!contents.contains("LUNA_MUX_LUNA_MCP_BRIDGE"));
        assert_eq!(contents.lines().count(), 2);
    }
}

fn remote_interactive_shell_fallback(command: &str) -> String {
    format!(
        "({command}) 2>/dev/null || {{ shell=\"${{SHELL:-/bin/sh}}\"; case \"$shell\" in */*) ;; *) shell=\"$(command -v \"$shell\" 2>/dev/null || printf '%s' /bin/sh)\" ;; esac; [ -x \"$shell\" ] || shell=/bin/sh; \"$shell\" -lic {}; }}",
        shell_quote(command)
    )
}

fn remote_agent_command_lookup(command: &str) -> String {
    let quoted = shell_quote(command);
    format!(
        "if [ -n \"${{ZSH_VERSION:-}}\" ]; then path=$(whence -p -- {quoted} 2>/dev/null); elif [ -n \"${{BASH_VERSION:-}}\" ]; then path=$(type -P -- {quoted} 2>/dev/null); else path=$(command -v {quoted} 2>/dev/null); fi; case \"$path\" in /*) printf '%s%s\\n' {} \"$path\";; *) exit 127;; esac",
        shell_quote(REMOTE_AGENT_COMMAND_MARKER),
    )
}

fn parse_remote_command_path(output: &str) -> Option<String> {
    output
        .lines()
        .rev()
        .filter_map(|line| line.trim().strip_prefix(REMOTE_AGENT_COMMAND_MARKER))
        .find(|path| path.starts_with('/'))
        .map(str::to_owned)
}

fn remote_list_command(encoded_path: &str) -> String {
    let script = shell_quote(REMOTE_LIST_SCRIPT);
    let path = shell_quote(encoded_path);
    format!(
        "if command -v python3 >/dev/null 2>&1; then python3 -c {script} {path}; elif command -v python2 >/dev/null 2>&1; then python2 -c {script} {path}; elif command -v python >/dev/null 2>&1; then python -c {script} {path}; else exit 127; fi || exit 127"
    )
}

fn parse_remote_entries(output: &str) -> Result<Vec<DirectoryEntry>, RemoteExecError> {
    let (_, framed) = output
        .rsplit_once(REMOTE_LIST_MARKER)
        .ok_or(RemoteExecError::Unavailable)?;
    let payload = framed.lines().next().unwrap_or_default().trim();
    let json = STANDARD
        .decode(payload)
        .map_err(|_| RemoteExecError::Unavailable)?;
    serde_json::from_slice(&json).map_err(|_| RemoteExecError::Unavailable)
}

#[derive(Default)]
pub(crate) struct Utf8Decoder {
    pending: Vec<u8>,
}
impl Utf8Decoder {
    pub(crate) fn push(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let mut output = String::new();
        let mut offset = 0;
        while offset < self.pending.len() {
            match std::str::from_utf8(&self.pending[offset..]) {
                Ok(text) => {
                    output.push_str(text);
                    offset = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        if let Ok(text) =
                            std::str::from_utf8(&self.pending[offset..offset + valid])
                        {
                            output.push_str(text);
                        }
                        offset += valid;
                    }
                    if let Some(error_len) = error.error_len() {
                        output.push('\u{fffd}');
                        offset += error_len;
                    } else {
                        break;
                    }
                }
            }
        }
        if offset > 0 {
            self.pending.drain(..offset);
        }
        output
    }
    pub(crate) fn finish(self) -> String {
        String::from_utf8_lossy(&self.pending).into_owned()
    }
}

#[cfg(test)]
mod ssh_compatibility_tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::Arc,
        time::Duration,
    };

    use anyhow::Error;
    use russh::{
        Channel, ChannelId, ChannelMsg, Disconnect, client,
        keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate},
        server,
    };
    use russh_sftp::{
        client::SftpSession,
        protocol::{Attrs, Data, FileAttributes, Handle, OpenFlags, Status, StatusCode, Version},
    };
    use std::borrow::Cow;
    use tokio::io::AsyncWriteExt;

    #[derive(Default)]
    struct TestSshServer {
        channels: HashMap<ChannelId, Channel<server::Msg>>,
        sftp_channels: HashSet<ChannelId>,
    }

    impl server::Handler for TestSshServer {
        type Error = Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }

        async fn auth_publickey(
            &mut self,
            _user: &str,
            _public_key: server::VerifiedPublicKey<'_>,
        ) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.channels.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if !self.sftp_channels.contains(&channel) {
                session.data(channel, data.to_vec())?;
            }
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel_id: ChannelId,
            name: &str,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if name == "sftp"
                && let Some(channel) = self.channels.remove(&channel_id)
            {
                self.sftp_channels.insert(channel_id);
                session.channel_success(channel_id)?;
                tokio::spawn(async move {
                    russh_sftp::server::run(channel.into_stream(), TestSftpServer::default()).await;
                });
            } else {
                session.channel_failure(channel_id)?;
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestSftpServer {
        files: HashMap<String, Vec<u8>>,
    }

    fn sftp_ok(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        }
    }

    impl russh_sftp::server::Handler for TestSftpServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: HashMap<String, String>,
        ) -> Result<Version, Self::Error> {
            Ok(Version::new())
        }

        async fn open(
            &mut self,
            id: u32,
            filename: String,
            flags: OpenFlags,
            _attrs: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            if flags.contains(OpenFlags::CREATE) {
                self.files.entry(filename.clone()).or_default();
            }
            let file = self
                .files
                .get_mut(&filename)
                .ok_or(StatusCode::NoSuchFile)?;
            if flags.contains(OpenFlags::TRUNCATE) {
                file.clear();
            }
            Ok(Handle {
                id,
                handle: filename,
            })
        }

        async fn close(&mut self, id: u32, _handle: String) -> Result<Status, Self::Error> {
            Ok(sftp_ok(id))
        }

        async fn read(
            &mut self,
            id: u32,
            handle: String,
            offset: u64,
            len: u32,
        ) -> Result<Data, Self::Error> {
            let file = self.files.get(&handle).ok_or(StatusCode::NoSuchFile)?;
            let start = usize::try_from(offset).map_err(|_| StatusCode::Failure)?;
            if start >= file.len() {
                return Err(StatusCode::Eof);
            }
            let end = start.saturating_add(len as usize).min(file.len());
            Ok(Data {
                id,
                data: file[start..end].to_vec(),
            })
        }

        async fn write(
            &mut self,
            id: u32,
            handle: String,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, Self::Error> {
            let file = self.files.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
            let start = usize::try_from(offset).map_err(|_| StatusCode::Failure)?;
            let end = start.checked_add(data.len()).ok_or(StatusCode::Failure)?;
            file.resize(file.len().max(end), 0);
            file[start..end].copy_from_slice(&data);
            Ok(sftp_ok(id))
        }

        async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            let file = self.files.get(&path).ok_or(StatusCode::NoSuchFile)?;
            Ok(Attrs {
                id,
                attrs: FileAttributes {
                    size: Some(file.len() as u64),
                    ..FileAttributes::empty()
                },
            })
        }

        async fn rename(
            &mut self,
            id: u32,
            oldpath: String,
            newpath: String,
        ) -> Result<Status, Self::Error> {
            let file = self.files.remove(&oldpath).ok_or(StatusCode::NoSuchFile)?;
            self.files.insert(newpath, file);
            Ok(sftp_ok(id))
        }

        async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
            self.files.remove(&filename).ok_or(StatusCode::NoSuchFile)?;
            Ok(sftp_ok(id))
        }
    }

    struct TestSshClient;

    impl client::Handler for TestSshClient {
        type Error = Error;

        async fn check_server_key(
            &mut self,
            _identity: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    fn generate_private_key() -> PrivateKey {
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("generate test SSH key")
    }

    async fn connect_client(address: std::net::SocketAddr) -> client::Handle<TestSshClient> {
        client::connect(
            Arc::new(client::Config {
                inactivity_timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            }),
            address,
            TestSshClient,
        )
        .await
        .expect("connect test SSH client")
    }

    #[tokio::test]
    async fn upgraded_ssh_stack_supports_terminal_password_key_and_sftp_flows() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server_config = Arc::new(server::Config {
                auth_rejection_time: Duration::ZERO,
                auth_rejection_time_initial: Some(Duration::ZERO),
                keys: vec![generate_private_key()],
                ..Default::default()
            });
            let server_task = tokio::spawn(async move {
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    server::run_stream(server_config.clone(), stream, TestSshServer::default())
                        .await
                        .unwrap();
                }
            });

            let mut password_client = connect_client(address).await;
            assert!(
                password_client
                    .authenticate_password("fixture-user", uuid::Uuid::new_v4().to_string())
                    .await
                    .unwrap()
                    .success()
            );
            let mut terminal = password_client.channel_open_session().await.unwrap();
            terminal
                .data_bytes(b"terminal-echo".to_vec())
                .await
                .unwrap();
            let echoed = loop {
                if let Some(ChannelMsg::Data { data }) = terminal.wait().await {
                    break data;
                }
            };
            assert_eq!(echoed.as_ref(), b"terminal-echo");

            let sftp_channel = password_client.channel_open_session().await.unwrap();
            sftp_channel.request_subsystem(true, "sftp").await.unwrap();
            let sftp = SftpSession::new(sftp_channel.into_stream()).await.unwrap();
            let mut remote = sftp.create("/upload.part").await.unwrap();
            remote.write_all(b"sftp-v3").await.unwrap();
            remote.close().await.unwrap();
            assert_eq!(sftp.read("/upload.part").await.unwrap(), b"sftp-v3");
            sftp.rename("/upload.part", "/upload.txt").await.unwrap();
            assert!(!sftp.try_exists("/upload.part").await.unwrap());
            assert!(sftp.try_exists("/upload.txt").await.unwrap());
            sftp.remove_file("/upload.txt").await.unwrap();
            sftp.close().await.unwrap();
            password_client
                .disconnect(Disconnect::ByApplication, "", "")
                .await
                .unwrap();

            let mut key_client = connect_client(address).await;
            assert!(
                key_client
                    .authenticate_publickey(
                        "fixture-user",
                        PrivateKeyWithHashAlg::new(Arc::new(generate_private_key()), None),
                    )
                    .await
                    .unwrap()
                    .success()
            );
            key_client
                .disconnect(Disconnect::ByApplication, "", "")
                .await
                .unwrap();
            server_task.await.unwrap();
        })
        .await
        .expect("local SSH compatibility test timed out");
    }

    #[tokio::test]
    async fn legacy_mac_negotiation_uses_compatibility_algorithms() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server_config = Arc::new(server::Config {
                auth_rejection_time: Duration::ZERO,
                auth_rejection_time_initial: Some(Duration::ZERO),
                keys: vec![generate_private_key()],
                preferred: russh::Preferred {
                    cipher: Cow::Owned(vec![russh::cipher::AES_128_CTR]),
                    mac: Cow::Owned(vec![russh::mac::HMAC_SHA1]),
                    ..russh::Preferred::DEFAULT
                },
                ..Default::default()
            });
            let server_task = tokio::spawn(async move {
                for _ in 0..3 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let _ =
                        server::run_stream(server_config.clone(), stream, TestSshServer::default())
                            .await;
                }
            });

            let error = match client::connect(
                Arc::new(client::Config {
                    inactivity_timeout: Some(Duration::from_secs(5)),
                    ..Default::default()
                }),
                address,
                TestSshClient,
            )
            .await
            {
                Ok(_) => panic!("default MAC list unexpectedly matched the legacy server"),
                Err(error) => error,
            };
            assert!(super::needs_legacy_algorithms(&error));

            let fallback = super::connect_with_legacy_fallback(|legacy_compat| {
                Box::pin(async move {
                    client::connect(
                        Arc::new(client::Config {
                            inactivity_timeout: Some(Duration::from_secs(5)),
                            preferred: super::preferred_algorithms(legacy_compat),
                            ..Default::default()
                        }),
                        address,
                        TestSshClient,
                    )
                    .await
                })
            })
            .await
            .expect("compatibility MAC list should match the legacy server");
            fallback
                .disconnect(Disconnect::ByApplication, "", "")
                .await
                .unwrap();
            server_task.await.unwrap();
        })
        .await
        .expect("legacy SSH compatibility test timed out");
    }

    #[test]
    fn legacy_algorithm_fallback_only_covers_negotiated_algorithm_kinds() {
        let error = |kind| {
            anyhow::Error::new(russh::Error::NoCommonAlgo {
                kind,
                ours: Vec::new(),
                theirs: Vec::new(),
            })
        };

        assert!(super::needs_legacy_algorithms(&error(
            russh::AlgorithmKind::Kex
        )));
        assert!(super::needs_legacy_algorithms(&error(
            russh::AlgorithmKind::Cipher
        )));
        assert!(super::needs_legacy_algorithms(&error(
            russh::AlgorithmKind::Mac
        )));
        assert!(!super::needs_legacy_algorithms(&error(
            russh::AlgorithmKind::Key
        )));
        assert!(!super::needs_legacy_algorithms(&error(
            russh::AlgorithmKind::Compression
        )));
        assert!(!super::needs_legacy_algorithms(&anyhow::anyhow!(
            "unrelated error"
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EntryKind, REMOTE_LIST_MARKER, REMOTE_LIST_SCRIPT, Utf8Decoder, deliver_forwarded,
        host_identity_fingerprint, parse_remote_entries, remote_interactive_shell_fallback,
        remote_list_command, shell_quote,
    };
    use russh::keys::{HashAlg, PrivateKey, PublicKey, PublicKeyOrCertificate, ssh_key};
    use std::{collections::HashMap, sync::Mutex};
    use tokio::sync::mpsc;

    #[test]
    fn host_identity_keeps_the_existing_sha256_public_key_fingerprint() {
        let key = PublicKey::from(ssh_key::public::Ed25519PublicKey([7; 32]));
        let expected = key.fingerprint(HashAlg::Sha256).to_string();
        let identity = PublicKeyOrCertificate::from(key);

        assert_eq!(host_identity_fingerprint(&identity), expected);
        assert!(expected.starts_with("SHA256:"));

        let ca = PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
        let certified_key =
            PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519).unwrap();
        let mut certificate = ssh_key::certificate::Builder::new_with_random_nonce(
            &mut rand::rng(),
            certified_key.public_key(),
            0,
            u64::MAX,
        )
        .unwrap();
        certificate.serial(1).unwrap();
        certificate.key_id("test-host").unwrap();
        certificate
            .cert_type(ssh_key::certificate::CertType::Host)
            .unwrap();
        certificate.valid_principal("test-host").unwrap();
        let certificate = certificate.sign(&ca).unwrap();
        let expected = certified_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();

        assert_eq!(
            host_identity_fingerprint(&PublicKeyOrCertificate::from(certificate)),
            expected
        );
    }

    #[test]
    fn forwarded_channels_are_delivered_only_to_the_matching_live_route() {
        let routes = Mutex::new(HashMap::new());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        routes
            .lock()
            .unwrap()
            .insert(("session-1".to_string(), 43129), sender);

        assert!(!deliver_forwarded(&routes, "session-2", 43129, 1));
        assert!(deliver_forwarded(&routes, "session-1", 43129, 2));
        assert_eq!(receiver.try_recv(), Ok(2));
        drop(receiver);
        assert!(!deliver_forwarded(&routes, "session-1", 43129, 3));
    }

    #[test]
    fn quotes_remote_command_arguments() {
        assert_eq!(shell_quote("a'b"), "'a'\"'\"'b'");
    }

    #[test]
    fn remote_directory_script_uses_legacy_python_apis() {
        assert!(!REMOTE_LIST_SCRIPT.contains("os.fsdecode"));
        assert!(!REMOTE_LIST_SCRIPT.contains("os.scandir"));
        assert!(REMOTE_LIST_SCRIPT.contains("os.listdir"));
    }

    #[test]
    fn remote_directory_command_tries_python2_before_python_alias() {
        let command = remote_list_command("Lw==");
        let python2 = command.find("command -v python2").expect("python2 probe");
        let python = command
            .find("command -v python >/dev/null")
            .expect("python probe");
        assert!(python2 < python);
    }

    #[test]
    fn retries_remote_probes_in_the_users_interactive_shell() {
        let probe = remote_interactive_shell_fallback("command -v 'codex'");
        assert!(probe.starts_with("(command -v 'codex') 2>/dev/null || "));
        assert!(probe.contains("shell=\"${SHELL:-/bin/sh}\""));
        assert!(probe.contains("\"$shell\" -lic "));
        assert!(probe.contains("codex"));
        assert!(probe.ends_with("; }"));
    }

    #[test]
    fn remote_agent_lookup_uses_shell_native_resolvers_and_marker() {
        let lookup = super::remote_agent_command_lookup("codex");
        assert!(lookup.contains("whence -p -- 'codex'"));
        assert!(lookup.contains("type -P -- 'codex'"));
        assert!(lookup.contains("command -v 'codex'"));
        assert!(lookup.contains(super::REMOTE_AGENT_COMMAND_MARKER));
        assert!(lookup.contains("exit 127"));
    }

    #[test]
    fn parses_agent_path_after_login_shell_startup_noise() {
        assert_eq!(
            super::parse_remote_command_path(
                "Last login: Thu Aug 20\n\n\u{1b}[32mWelcome\u{1b}[0m\n__LUNA_MUX_AGENT_COMMAND__/opt/homebrew/bin/codex\n"
            ),
            Some("/opt/homebrew/bin/codex".into())
        );
        assert_eq!(
            super::parse_remote_command_path("Last login: Thu Aug 20\nno agent\n"),
            None
        );
    }

    #[test]
    fn parses_fast_remote_directory_response() {
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            r#"[{"name":"logs","path":"/srv/logs","kind":"directory"}]"#,
        );
        let entries = parse_remote_entries(&format!("{REMOTE_LIST_MARKER}{payload}\n"))
            .expect("valid directory response");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "logs");
        assert!(matches!(entries[0].kind, EntryKind::Directory));
        assert_eq!(entries[0].size, None);
        assert_eq!(entries[0].modified_at, None);
    }

    #[test]
    fn ignores_shell_output_around_remote_directory_response() {
        let payload = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            r#"[{"name":"logs","path":"/srv/logs","kind":"directory"}]"#,
        );
        let output = format!(
            "Authorized access only\n{REMOTE_LIST_MARKER}{payload}\nSession audit enabled\n"
        );
        assert_eq!(
            parse_remote_entries(&output)
                .expect("framed response")
                .first()
                .map(|entry| entry.name.as_str()),
            Some("logs")
        );
    }

    #[test]
    fn falls_back_to_sftp_when_remote_directory_frame_is_missing() {
        assert!(matches!(
            parse_remote_entries("Welcome to the server\n[]"),
            Err(super::RemoteExecError::Unavailable)
        ));
    }

    #[test]
    fn preserves_split_utf8_sequences() {
        let mut decoder = Utf8Decoder::default();
        let bytes = "你好".as_bytes();
        assert_eq!(decoder.push(&bytes[..2]), "");
        assert_eq!(decoder.push(&bytes[2..4]), "你");
        assert_eq!(decoder.push(&bytes[4..]), "好");
        assert_eq!(decoder.finish(), "");
    }
    #[test]
    fn replaces_invalid_sequences_without_losing_following_text() {
        let mut decoder = Utf8Decoder::default();
        assert_eq!(decoder.push(&[0xff, b'a']), "�a");
    }
}
