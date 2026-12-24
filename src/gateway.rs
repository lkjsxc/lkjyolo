//! Streamable HTTP gateway. Coder credentials never reach the workspace,
//! disk, process arguments, receipts or logs. The upstream is the same OAuth resource.
mod inspection;
use crate::bootstrap::Bootstrap;
use crate::inspect_tree::dag::InspectionConfig;
use crate::{
    VERSION, mcp,
    routing::{Identity, OwnedWorkspaces, Routing, verify_owner},
};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::Engine as _;
use inspection::Inspection;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    net::{IpAddr, SocketAddr},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const MAX_BODY: usize = 2 * 1024 * 1024;
// Bound the diagnostic line as well as the number of in-flight requests.
const MAX_PERMIT_LIMIT: usize = 256;
const REFUSAL_CAUSE: &str = "global_permit_limit";
const RETRY_AFTER: &str = "1";

fn default_permit_limit() -> usize {
    16
}
#[derive(Debug)]
struct RejectedCredential;
impl std::fmt::Display for RejectedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Coder rejected the credential")
    }
}
impl std::error::Error for RejectedCredential {}
#[derive(Deserialize)]
pub struct Config {
    pub listen: SocketAddr,
    pub public_origin: String,
    #[serde(default = "default_permit_limit")]
    pub permit_limit: usize,
    #[serde(default)]
    pub inspection: Option<InspectionConfig>,
    #[serde(flatten)]
    pub backend: BackendConfig,
}
#[derive(Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum BackendConfig {
    Local {
        state: PathBuf,
        token_file: PathBuf,
    },
    Coder {
        #[serde(default)]
        owner_id: Option<String>,
        #[serde(default)]
        workspace: Option<String>,
        #[serde(default)]
        owned_workspaces: Option<OwnedWorkspaces>,
        #[serde(default)]
        bootstrap: Option<Bootstrap>,
        #[serde(default)]
        upstream_ip: Option<IpAddr>,
        #[serde(default = "default_cli")]
        cli: String,
    },
}
fn default_cli() -> String {
    "/home/coder/.local/bin/lkjyolo".into()
}

enum Backend {
    Local {
        state: PathBuf,
        token: Vec<u8>,
    },
    Coder {
        client: Client,
        upstream: String,
        routing: Routing,
        bootstrap: Option<Bootstrap>,
        cli: String,
    },
}
pub struct Server {
    origin: String,
    authority: String,
    backend: Backend,
    inspection: Option<Inspection>,
    versions: WorkspaceVersions,
    admission: Arc<Admission>,
}

// A Coder CLI probe would start a shell and can trigger first-use installation.
// Remember only numeric version observations from existing calls, per authenticated
// route. No bearer, workspace name, output or raw identity is retained here.
#[derive(Default)]
struct WorkspaceVersions(Mutex<BTreeMap<String, (Instant, String)>>);

impl WorkspaceVersions {
    fn observe(&self, identity: &Identity, version: Option<Value>) {
        let key = crate::util::sha256(identity.id.as_bytes());
        let mut versions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        versions.remove(&key);
        let Some(Value::String(version)) = version else {
            return;
        };
        if version.len() > 17
            || version.split('.').count() != 3
            || !version.split('.').all(|part| {
                !part.is_empty() && part.len() <= 5 && part.bytes().all(|b| b.is_ascii_digit())
            })
        {
            return;
        }
        if versions.len() >= 256 {
            let oldest = versions
                .iter()
                .min_by_key(|(_, (time, _))| time)
                .unwrap()
                .0
                .clone();
            versions.remove(&oldest);
        }
        versions.insert(key, (Instant::now(), version));
    }

    fn recent(&self, identity: &Identity) -> Option<String> {
        let key = crate::util::sha256(identity.id.as_bytes());
        let versions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (time, version) = versions.get(&key)?;
        (time.elapsed() < Duration::from_secs(300)).then(|| version.clone())
    }
}

#[derive(Default, Serialize)]
struct Stages {
    discovery: AtomicU64,
    list_tools: AtomicU64,
    auth_ok: AtomicU64,
    auth_denied: AtomicU64,
    auth_error: AtomicU64,
    coder_posts: AtomicU64,
    coder_429: AtomicU64,
    dispatch: AtomicU64,
    receipt_success: AtomicU64,
}

// Admission is always a non-waiting try, so one mutex makes slot allocation,
// metadata and release a single consistent state transition. Never hold it
// across authentication, body parsing, dispatch, logging or an await.
struct Admission {
    started_at: u64,
    stages: Stages,
    limit: usize,
    state: Mutex<AdmissionState>,
}

#[derive(Default)]
struct AdmissionState {
    next_id: u64,
    holders: BTreeMap<u64, Holder>,
    refusals: u64,
}

struct Holder {
    started: Instant,
    identity: Option<String>,
    tool: &'static str,
}

struct Permit {
    admission: Arc<Admission>,
    id: u64,
}

struct Refusal {
    limit: usize,
    holders: Vec<Value>,
}

impl Admission {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            started_at: crate::util::now() as u64,
            stages: Stages::default(),
            state: Mutex::new(AdmissionState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, AdmissionState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn try_acquire(self: &Arc<Self>, reserve: usize) -> std::result::Result<Permit, Refusal> {
        let mut state = self.lock();
        if state.holders.len() >= self.limit - reserve {
            state.refusals = state.refusals.saturating_add(1);
            let now = Instant::now();
            let holders = state
                .holders
                .values()
                .map(|holder| {
                    json!({
                        "identity": holder.identity,
                        "tool": holder.tool,
                        "age_ms": now.duration_since(holder.started).as_millis(),
                    })
                })
                .collect();
            return Err(Refusal {
                limit: self.limit,
                holders,
            });
        }
        // Even an ID wrap must not replace a currently held slot.
        let mut id = state.next_id;
        while state.holders.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        state.next_id = id.wrapping_add(1);
        state.holders.insert(
            id,
            Holder {
                started: Instant::now(),
                identity: None,
                tool: "authentication",
            },
        );
        Ok(Permit {
            admission: self.clone(),
            id,
        })
    }

    fn health(&self) -> Value {
        let state = self.lock();
        json!({
            "status": "ok",
            "version": VERSION,
            "process_started_unix": self.started_at,
            "stages": self.stages,
            "global_permit_limit": self.limit,
            "global_permits_in_use": state.holders.len(),
            "global_permit_refusals_total": state.refusals,
        })
    }
}

impl Permit {
    fn authenticated(&self, identity: &Identity) {
        // Identity comes only from successful authentication. Use canonical
        // Coder UUIDs; legacy non-UUID owner IDs are represented by a digest.
        // Neither bearer strings nor request metadata are used as identity.
        let label = if identity.id == "local" {
            "local".into()
        } else if let Ok(id) = uuid::Uuid::parse_str(&identity.id) {
            id.to_string()
        } else {
            format!("legacy:{}", crate::util::sha256(identity.id.as_bytes()))
        };
        if let Some(holder) = self.admission.lock().holders.get_mut(&self.id) {
            holder.identity = Some(label);
            holder.tool = "request";
        }
    }

    fn set_tool(&self, name: &str) {
        // Never copy a client-supplied name into diagnostic state, even if a
        // future MCP validator accepts additional names.
        let label = match name {
            "exec_command" => "exec_command",
            "write_stdin" => "write_stdin",
            "read_file" => "read_file",
            "apply_patch" => "apply_patch",
            "list_sessions" => "list_sessions",
            "get_result" => "get_result",
            "inspect_dag" => "inspect_dag",
            _ => "request",
        };
        if let Some(holder) = self.admission.lock().holders.get_mut(&self.id) {
            holder.tool = label;
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.admission.lock().holders.remove(&self.id);
    }
}

impl Refusal {
    fn respond(self) -> Response {
        // Emit exactly one structured line per refusal to the existing gateway
        // stderr sink. Keep holder metadata in operator logs, not HTTP replies.
        eprintln!(
            "lkjyolo: gateway refusal {}",
            json!({
                "cause": REFUSAL_CAUSE,
                "limit": self.limit,
                "holders": self.holders,
            })
        );
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32029,
                    "message": "Global permit limit reached",
                    "data": {"cause": REFUSAL_CAUSE, "limit": self.limit},
                }
            })),
        )
            .into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, RETRY_AFTER.parse().unwrap());
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
        response
    }
}

impl Server {
    pub fn new(config: Config) -> Result<Self> {
        ensure!(
            (1..=MAX_PERMIT_LIMIT).contains(&config.permit_limit),
            "permit_limit must be 1..={MAX_PERMIT_LIMIT}"
        );
        let url = reqwest::Url::parse(&config.public_origin)?;
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "public_origin must be an origin without credentials, query or path"
        );
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && loopback),
            "HTTPS required except for loopback development"
        );
        let origin = url.origin().ascii_serialization();
        let authority = origin.split_once("://").unwrap().1.to_owned();
        let backend = match config.backend {
            BackendConfig::Local { state, token_file } => {
                let meta = fs::metadata(&token_file)?;
                ensure!(
                    meta.is_file()
                        && meta.mode() & 0o077 == 0
                        && meta.uid() == unsafe { libc::geteuid() },
                    "Token file must be private and owned by this user"
                );
                let token = fs::read_to_string(token_file)?.trim().as_bytes().to_vec();
                ensure!(
                    token.len() >= 32
                        && token.len() <= 4096
                        && token.iter().all(|b| b.is_ascii_graphic()),
                    "Token must contain 32..4096 visible ASCII characters"
                );
                Backend::Local { state, token }
            }
            BackendConfig::Coder {
                owner_id,
                workspace,
                owned_workspaces,
                bootstrap,
                cli,
                upstream_ip,
            } => {
                ensure!(url.scheme() == "https", "Coder OAuth requires HTTPS");
                let routing = Routing::new(owner_id, workspace, owned_workspaces)?;
                ensure!(
                    cli.starts_with('/')
                        && cli
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
                    "cli must be a simple absolute path"
                );
                if let Some(ref bootstrap) = bootstrap {
                    bootstrap.validate(&origin, &cli)?;
                }
                let mut builder = Client::builder()
                    .timeout(Duration::from_secs(70))
                    .connect_timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .no_proxy()
                    .user_agent(format!("lkjyolo/{VERSION}"));
                // Override DNS without changing the HTTPS origin, SNI or certificate checks.
                if let Some(ip) = upstream_ip {
                    builder = builder.resolve(
                        url.host_str().context("Missing host")?,
                        SocketAddr::new(ip, url.port_or_known_default().unwrap()),
                    );
                }
                let client = builder.build()?;
                Backend::Coder {
                    client,
                    upstream: format!("{origin}/api/experimental/mcp/http"),
                    routing,
                    bootstrap,
                    cli,
                }
            }
        };
        Ok(Self {
            origin,
            authority,
            inspection: config
                .inspection
                .map(|c| {
                    Inspection::new(
                        c,
                        config.permit_limit,
                        matches!(backend, Backend::Local { .. }),
                    )
                })
                .transpose()?,
            backend,
            versions: WorkspaceVersions::default(),
            admission: Arc::new(Admission::new(config.permit_limit)),
        })
    }

    fn authorized(&self, bearer: String) -> Result<Option<Authorized>> {
        match &self.backend {
            Backend::Local { token, .. } => {
                let bytes = bearer.as_bytes();
                let mut diff = bytes.len() ^ token.len();
                for (i, b) in token.iter().enumerate() {
                    diff |= usize::from(*b ^ bytes.get(i).copied().unwrap_or(0));
                }
                Ok((diff == 0).then(|| Authorized {
                    identity: Identity { id: "local".into() },
                    coder: None,
                }))
            }
            Backend::Coder {
                client,
                upstream,
                routing,
                ..
            } => {
                let session = CoderSession {
                    client: client.clone(),
                    url: upstream.clone(),
                    bearer,
                    admission: self.admission.clone(),
                    version: "2025-06-18".into(),
                    session_id: None,
                };
                let (session, response) = match session.authenticate() {
                    Ok(pair) => pair,
                    Err(e) if e.is::<RejectedCredential>() => return Ok(None),
                    Err(e) => return Err(e),
                };
                Ok(if response["isError"] == true {
                    // Coder reports its own API failures as tool errors. Only a
                    // refused credential may tell the client to sign in again.
                    let text = response["content"][0]["text"].as_str().unwrap_or("");
                    ensure!(
                        [401, 403]
                            .iter()
                            .any(|c| text.contains(&format!("unexpected status code {c}"))),
                        "Coder could not look up the authenticated user"
                    );
                    None
                } else {
                    routing
                        .identity(&upstream_body(&response))
                        .map(|identity| Authorized {
                            identity,
                            coder: Some(session),
                        })
                })
            }
        }
    }

    fn tools(&self) -> Value {
        mcp::tools_for(self.inspection.is_some())
    }

    fn call(&self, auth: &Authorized, name: &str, args: Value) -> Result<Value> {
        let identity = &auth.identity;
        ensure!(name != "inspect_dag", "Use the gateway inspection service");
        mcp::validate(name, &args)?;
        if name == "get_result" && args["mode"] == "capabilities" {
            // Use the same configured inventory as tools/list without workspace
            // selection, bootstrap, shell or journal access.
            let version = match &self.backend {
                Backend::Local { .. } => Some(VERSION.to_owned()),
                Backend::Coder { .. } => self.versions.recent(identity),
            };
            return Ok(mcp::capabilities(&args, version.as_deref(), &self.tools()));
        }
        match &self.backend {
            Backend::Local { state, .. } => mcp::call(state, name, args),
            Backend::Coder {
                routing,
                bootstrap,
                cli,
                ..
            } => {
                let session = auth.coder.as_ref().context("Missing Coder session")?;
                let workspace = match routing {
                    Routing::Single {
                        owner_id,
                        workspace,
                    } => {
                        ensure!(identity.id == *owner_id, "Owner mismatch");
                        workspace.clone()
                    }
                    Routing::Owned(_) => owned_workspace(session, identity, routing)?,
                };
                let payload = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(
                    &json!({"name":name,"arguments":args,"include_version":true}),
                )?);
                // Only a validated path and the standard base64 alphabet enter the shell.
                // User commands are data inside the payload; the OAuth token is never included.
                let prefix = bootstrap
                    .as_ref()
                    .map(|b| b.prefix(cli))
                    .unwrap_or_default();
                let command = format!("{prefix}{cli} mcp-call --json-base64 '{payload}'");
                let response = session.call(
                    "coder_workspace_bash",
                    json!({"workspace":workspace,"command":command,"timeout_ms":60000}),
                )?;
                let body = upstream_body(&response);
                let output = body["output"].as_str().context(
                    "Coder did not return command output; recover using get_result with the original request_id",
                )?;
                let mut value: Value = serde_json::from_str(output).context(
                    "Incomplete workspace response; recover using get_result with the original request_id",
                )?;
                let object = value
                    .as_object_mut()
                    .context("Unexpected workspace response")?;
                self.versions
                    .observe(identity, object.remove("_workspace_version"));
                Ok(value)
            }
        }
    }
}

fn checked_workspace(session: &CoderSession, identity: &Identity, id: &str) -> Result<Value> {
    let inspected = session.call("coder_get_workspace", json!({"workspace_id":id}))?;
    ensure!(
        inspected["isError"] != true,
        "Could not verify your Coder workspace"
    );
    let body = upstream_body(&inspected);
    verify_owner(identity, id, &body)?;
    Ok(body)
}

fn owned_workspace(
    session: &CoderSession,
    identity: &Identity,
    routing: &Routing,
) -> Result<String> {
    let listed = session.call("coder_list_workspaces", json!({"owner":"me"}))?;
    ensure!(
        listed["isError"] != true,
        "Could not list your Coder workspaces"
    );
    let id = routing.select(identity, &upstream_body(&listed))?;
    checked_workspace(session, identity, &id)?;
    Ok(id)
}

fn upstream_body(result: &Value) -> Value {
    if result["structuredContent"].is_object() || result["structuredContent"].is_array() {
        return result["structuredContent"].clone();
    }
    if let Some(parts) = result["content"].as_array() {
        for part in parts {
            if part["type"] == "text"
                && let Some(text) = part["text"].as_str()
                && let Ok(value) = serde_json::from_str::<Value>(text)
                && (value.is_object() || value.is_array())
            {
                return value;
            }
        }
    }
    Value::Null
}

// Lives for one inbound request only. Never cache identity or share a
// negotiated session across requests, even from the same user.
struct Authorized {
    identity: Identity,
    coder: Option<CoderSession>,
}

struct CoderSession {
    client: Client,
    url: String,
    bearer: String,
    admission: Arc<Admission>,
    version: String,
    session_id: Option<header::HeaderValue>,
}

#[derive(Debug)]
struct CoderThrottle(u64);

impl std::fmt::Display for CoderThrottle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Coder upstream returned HTTP 429. Wait {} seconds before retrying.",
            self.0
        )
    }
}
impl std::error::Error for CoderThrottle {}

impl CoderSession {
    fn post(&self, body: Value) -> Result<reqwest::blocking::Response> {
        let mut request = self
            .client
            .post(&self.url)
            .bearer_auth(&self.bearer)
            .header("MCP-Protocol-Version", self.version.as_str())
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(session) = &self.session_id {
            request = request.header("Mcp-Session-Id", session);
        }
        let stages = &self.admission.stages;
        stages.coder_posts.fetch_add(1, Relaxed);
        let response = request.json(&body).send()?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            stages.coder_429.fetch_add(1, Relaxed);
            let delay = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(60)
                .max(1);
            return Err(CoderThrottle(delay).into());
        }
        check_upstream_status(&response)?;
        Ok(response)
    }

    fn authenticate(mut self) -> Result<(Self, Value)> {
        let id = uuid::Uuid::new_v4().to_string();
        let response = self.post(json!({
            "jsonrpc":"2.0","id":id,"method":"initialize",
            "params":{"protocolVersion":self.version,"capabilities":{},
                "clientInfo":{"name":"lkjyolo","version":VERSION}}
        }))?;
        self.session_id = response.headers().get("mcp-session-id").cloned();
        ensure!(
            self.session_id
                .as_ref()
                .is_none_or(|s| s.as_bytes().len() <= 8192),
            "Coder returned an oversized session header"
        );
        let initialized = decode_upstream_response(response, &id)?;
        let version = initialized["protocolVersion"]
            .as_str()
            .context("Coder did not negotiate an MCP version")?;
        ensure!(
            matches!(
                version,
                "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
            ),
            "Coder negotiated an unsupported MCP version"
        );
        self.version = version.to_owned();
        self.post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        let response = self.call("coder_get_authenticated_user", json!({}))?;
        Ok((self, response))
    }

    // Never automatically replay a tool call, even if its session expires.
    fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        let response = self.post(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))?;
        decode_upstream_response(response, &id)
    }
}

fn check_upstream_status(response: &reqwest::blocking::Response) -> Result<()> {
    // Never interpolate response bodies (which may contain secrets) into errors.
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(RejectedCredential.into());
    }
    ensure!(
        response.status().is_success(),
        "Coder upstream returned HTTP {}",
        response.status().as_u16()
    );
    Ok(())
}

fn decode_upstream_response(response: reqwest::blocking::Response, id: &str) -> Result<Value> {
    let is_sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
    let mut bytes = Vec::new();
    response
        .take((MAX_BODY + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_BODY,
        "Coder response exceeded size limit; recover using get_result"
    );
    let value: Value = if is_sse {
        let text = std::str::from_utf8(&bytes)?;
        let mut result = None;
        let text = text.replace("\r\n", "\n");
        for event in text.split("\n\n") {
            let data = event
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("data:")
                        .map(|v| v.strip_prefix(' ').unwrap_or(v))
                })
                .collect::<Vec<_>>()
                .join("\n");
            if let Ok(v) = serde_json::from_str::<Value>(&data)
                && v["id"] == id
            {
                result = Some(v);
            }
        }
        result.context("No matching Coder response")?
    } else {
        serde_json::from_slice(&bytes)?
    };
    ensure!(
        value["jsonrpc"] == "2.0" && value["id"] == id,
        "Mismatched Coder response"
    );
    ensure!(
        value.get("error").is_none(),
        "Coder RPC failed (code {}); inspect the original request_id before retrying",
        value["error"]["code"].as_i64().unwrap_or(0)
    );
    value.get("result").cloned().context("Missing Coder result")
}

pub fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route("/lkjyolo/mcp", post(handle))
        .route("/lkjyolo/healthz", get(health))
        .route(
            "/.well-known/oauth-protected-resource/lkjyolo/mcp",
            get(metadata),
        )
        .with_state(server)
}
async fn health(State(server): State<Arc<Server>>) -> Response {
    let mut response = axum::Json(server.admission.health()).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

async fn metadata(State(server): State<Arc<Server>>) -> Response {
    match server.backend {
        Backend::Coder {..} => axum::Json(json!({"resource":server.origin,"authorization_servers":[server.origin],"bearer_methods_supported":["header"]})).into_response(),
        Backend::Local {..} => StatusCode::NOT_FOUND.into_response(),
    }
}
fn error(status: StatusCode, id: Value, code: i64, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})),
    )
        .into_response()
}
fn unauthorized(server: &Server) -> Response {
    let mut response = error(
        StatusCode::UNAUTHORIZED,
        Value::Null,
        -32001,
        "Authentication required",
    );
    let challenge = match server.backend {
        Backend::Coder { .. } => format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/lkjyolo/mcp\"",
            server.origin
        ),
        Backend::Local { .. } => "Bearer".into(),
    };
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, challenge.parse().unwrap());
    response
}
fn header_str<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers.get(key)?.to_str().ok()
}

pub fn validate_protocol(headers: &HeaderMap, request: &Value) -> Result<&'static str> {
    let version = header_str(headers, "mcp-protocol-version").unwrap_or("2025-03-26");
    let version = *mcp::VERSIONS
        .iter()
        .find(|v| **v == version)
        .context("Unsupported protocol version")?;
    if version == "2026-07-28" {
        let meta = &request["params"]["_meta"];
        ensure!(
            meta["io.modelcontextprotocol/protocolVersion"] == version
                && header_str(headers, "mcp-method") == request["method"].as_str(),
            "Header mismatch"
        );
        ensure!(
            meta["io.modelcontextprotocol/clientInfo"]["name"].is_string()
                && meta["io.modelcontextprotocol/clientInfo"]["version"].is_string()
                && meta["io.modelcontextprotocol/clientCapabilities"].is_object(),
            "Client metadata required"
        );
        if matches!(
            request["method"].as_str(),
            Some("tools/call" | "resources/read" | "prompts/get")
        ) {
            let encoded = header_str(headers, "mcp-name").context("Mcp-Name required")?;
            let name = if let Some(value) = encoded
                .strip_prefix("=?base64?")
                .and_then(|s| s.strip_suffix("?="))
            {
                String::from_utf8(base64::engine::general_purpose::STANDARD.decode(value)?)?
            } else {
                encoded.into()
            };
            let expected = request["params"]["name"]
                .as_str()
                .or(request["params"]["uri"].as_str());
            ensure!(Some(name.as_str()) == expected, "Mcp-Name mismatch");
        }
    } else if request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
    {
        bail!("Header mismatch");
    }
    Ok(version)
}

async fn read_body(body: Body) -> Result<Bytes, StatusCode> {
    tokio::time::timeout(Duration::from_secs(15), to_bytes(body, MAX_BODY))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)
}

async fn handle(State(server): State<Arc<Server>>, request: Request) -> Response {
    let (parts, mut body) = request.into_parts();
    let headers = parts.headers;
    if header_str(&headers, "host") != Some(server.authority.as_str())
        || (headers.contains_key("origin")
            && header_str(&headers, "origin") != Some(server.origin.as_str()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(bearer) = header_str(&headers, "authorization")
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty() && s.len() <= 8192)
        .map(str::to_owned)
    else {
        server.admission.stages.auth_denied.fetch_add(1, Relaxed);
        return unauthorized(&server);
    };
    // Bound pre-authentication reads and reserve the last permit for controls.
    // Keep only the wire bytes until the caller has authenticated.
    let (buffered, reserve) = if let Some(inspection) = &server.inspection {
        let Ok(_reader) = inspection.ingress.try_acquire() else {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        };
        let bytes = match read_body(std::mem::take(&mut body)).await {
            Ok(bytes) => bytes,
            Err(status) => return status.into_response(),
        };
        let control = inspection::is_control(&bytes);
        (Some(bytes), usize::from(!control))
    } else {
        (None, 0)
    };
    let permit = match server.admission.try_acquire(reserve) {
        Ok(permit) => permit,
        Err(refusal) => return refusal.respond(),
    };
    let auth_server = server.clone();
    let auth = tokio::task::spawn_blocking(move || {
        let result = auth_server.authorized(bearer);
        let stages = &auth_server.admission.stages;
        match &result {
            Ok(Some(auth)) => {
                permit.authenticated(&auth.identity);
                &stages.auth_ok
            }
            Ok(None) => &stages.auth_denied,
            Err(_) => &stages.auth_error,
        }
        .fetch_add(1, Relaxed);
        (permit, result)
    })
    .await;
    let (permit, authorized) = match auth {
        Ok((permit, Ok(Some(auth)))) => (permit, auth),
        Ok((_, Ok(None))) => return unauthorized(&server),
        // Do not leak upstream errors or bearer credentials to clients/logs.
        failure => {
            // Only the error chain is logged. The bridge never puts bearer tokens,
            // request/response bodies, or user commands in these errors.
            match failure {
                Ok((_, Err(error))) => {
                    eprintln!("lkjyolo: authentication upstream failed: {error:#}");
                    if let Some(throttle) = error.downcast_ref::<CoderThrottle>() {
                        let headers = [
                            (header::RETRY_AFTER, throttle.0.to_string()),
                            (header::CACHE_CONTROL, "no-store".into()),
                        ];
                        let body = json!({
                            "jsonrpc": "2.0", "id": null,
                            "error": {
                                "code": -32029,
                                "message": "Coder rate limit reached before dispatch",
                                "data": {"cause":"coder_rate_limit","retry_after_seconds":throttle.0}
                            }
                        });
                        return (StatusCode::TOO_MANY_REQUESTS, headers, axum::Json(body))
                            .into_response();
                    }
                }
                Err(error) => eprintln!("lkjyolo: authentication task failed: {error}"),
                _ => unreachable!(),
            }
            return error(
                StatusCode::BAD_GATEWAY,
                Value::Null,
                -32603,
                "Authentication upstream unavailable; reconnect if your token expired",
            );
        }
    };
    if !header_str(&headers, "content-type")
        .is_some_and(|s| s.split(';').next() == Some("application/json"))
    {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Value::Null,
            -32600,
            "Content-Type must be application/json",
        );
    }
    if !header_str(&headers, "accept")
        .is_some_and(|s| s.contains("application/json") && s.contains("text/event-stream"))
    {
        return error(
            StatusCode::NOT_ACCEPTABLE,
            Value::Null,
            -32600,
            "Accept must list both application/json and text/event-stream",
        );
    }
    let bytes = match buffered {
        Some(bytes) => bytes,
        None => match read_body(body).await {
            Ok(bytes) => bytes,
            Err(status) => return status.into_response(),
        },
    };
    let Ok(request) = serde_json::from_slice::<Value>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, Value::Null, -32700, "Invalid JSON");
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    if request["jsonrpc"] != "2.0"
        || !request["method"].is_string()
        || (!id.is_null() && !id.is_string() && !id.is_number())
        || request.get("params").is_some_and(|p| !p.is_object())
    {
        return error(
            StatusCode::BAD_REQUEST,
            Value::Null,
            -32600,
            "Invalid request",
        );
    }
    let version = match validate_protocol(&headers, &request) {
        Ok(v) => v,
        Err(_) => {
            let unsupported = header_str(&headers, "mcp-protocol-version")
                .is_some_and(|v| !mcp::VERSIONS.contains(&v));
            if unsupported {
                return (StatusCode::BAD_REQUEST,axum::Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32022,"message":"Unsupported protocol version","data":{"requested":header_str(&headers,"mcp-protocol-version"),"supported":mcp::VERSIONS}}}))).into_response();
            }
            return error(
                StatusCode::BAD_REQUEST,
                id,
                -32020,
                "MCP headers and metadata must match",
            );
        }
    };
    let method = request["method"].as_str().unwrap();
    if request.get("id").is_none() {
        // Notifications must never execute a mutating request.
        return if method.starts_with("notifications/") {
            StatusCode::ACCEPTED.into_response()
        } else {
            error(
                StatusCode::BAD_REQUEST,
                Value::Null,
                -32600,
                "Request ID required",
            )
        };
    }
    let result = match method {
        "initialize" if version != "2026-07-28" => {
            server.admission.stages.discovery.fetch_add(1, Relaxed);
            let requested = request["params"]["protocolVersion"]
                .as_str()
                .unwrap_or("2025-06-18");
            let negotiated = if mcp::VERSIONS[1..].contains(&requested) {
                requested
            } else {
                "2025-11-25"
            };
            json!({"protocolVersion":negotiated,"capabilities":{"tools":{}},"serverInfo":mcp::info(),"instructions":mcp::INSTRUCTIONS})
        }
        "server/discover" => {
            server.admission.stages.discovery.fetch_add(1, Relaxed);
            json!({"resultType":"complete","supportedVersions":mcp::VERSIONS,"capabilities":{"tools":{}},"_meta":{"io.modelcontextprotocol/serverInfo":mcp::info()},"instructions":mcp::INSTRUCTIONS,"ttlMs":300000})
        }
        "ping" => json!({}),
        "tools/list" => {
            server.admission.stages.list_tools.fetch_add(1, Relaxed);
            json!({"resultType":"complete","tools":server.tools()})
        }
        "tools/call" => {
            let Some(name) = request["params"]["name"].as_str().map(str::to_owned) else {
                return error(StatusCode::OK, id, -32602, "Tool name required");
            };
            let mut args = request["params"]
                .get("arguments")
                .cloned()
                .unwrap_or(json!({}));
            if let Err(e) = mcp::validate(&name, &args) {
                return error(StatusCode::OK, id, -32602, &e.to_string());
            }
            permit.set_tool(&name);
            if name == "inspect_dag" {
                let Some(action) = inspection::parse(&bytes) else {
                    return error(StatusCode::OK, id, -32602, "Invalid inspection arguments");
                };
                mcp::wrapped(server.inspect(authorized, action, permit).await)
            } else {
                // Assign the ID here, before forwarding, so a transport failure
                // can still name the ID the client must recover with.
                if matches!(
                    name.as_str(),
                    "exec_command" | "write_stdin" | "apply_patch"
                ) && args["request_id"].is_null()
                {
                    args["request_id"] = json!(uuid::Uuid::new_v4().simple().to_string());
                }
                let request_id = args["request_id"].clone();
                let call_server = server.clone();
                // Move the permit into the blocking task: client disconnect cannot
                // release capacity while the upstream call is still in flight.
                match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    // Count here even if the HTTP client drops the response.
                    let stages = &call_server.admission.stages;
                    stages.dispatch.fetch_add(1, Relaxed);
                    let reply = call_server.call(&authorized, &name, args)?;
                    if reply["isError"] != true
                        && !matches!(
                            reply["status"].as_str(),
                            Some("error" | "unknown" | "queued" | "running")
                        )
                    {
                        stages.receipt_success.fetch_add(1, Relaxed);
                    }
                    Ok::<_, anyhow::Error>(reply)
                })
                .await
                {
                    Ok(Ok(value)) => mcp::wrapped(value),
                    Ok(Err(e)) => mcp::wrapped(
                        json!({"isError":true,"request_id":request_id,"error":e.to_string(),"next":"Use get_result with the original request_id after a transport error. Do not repeat uncertain mutations with a new ID."}),
                    ),
                    Err(_) => mcp::wrapped(
                        json!({"isError":true,"request_id":request_id,"error":"Worker unavailable; recover by original request_id"}),
                    ),
                }
            }
        }
        _ => {
            return error(
                if version == "2026-07-28" {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                },
                id,
                -32601,
                "Method not found",
            );
        }
    };
    let mut response = axum::Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

pub fn serve(config: Config) -> Result<()> {
    let address = config.listen;
    // reqwest's blocking client must be created and dropped outside a Tokio context.
    let server = Arc::new(Server::new(config)?);
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(address).await?;
        eprintln!("lkjyolo {VERSION} listening on {}", listener.local_addr()?);
        axum::serve(listener, router(server.clone()))
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    const TEST_BEARER: &str = "synthetic-refusal-bearer-not-for-logs";
    const TEST_COMMAND: &str = "synthetic-command-not-for-logs";
    const TEST_ID: &str = "10000000-0000-0000-0000-000000000001";
    const TEST_LEGACY: &str = "synthetic-legacy-identity-not-for-logs";

    fn local_config(dir: &tempfile::TempDir, limit: Option<usize>) -> Config {
        use std::os::unix::fs::PermissionsExt;
        let token = dir.path().join("token");
        fs::write(&token, TEST_BEARER).unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let mut config = json!({
            "listen": "127.0.0.1:0",
            "public_origin": "http://localhost",
            "backend": "local",
            "state": dir.path().join("state"),
            "token_file": token,
        });
        if let Some(limit) = limit {
            config["permit_limit"] = json!(limit);
        }
        serde_json::from_value(config).unwrap()
    }

    fn test_request(token: &str, method: &str, params: Value) -> Request {
        Request::builder()
            .method("POST")
            .uri("/lkjyolo/mcp")
            .header("host", "localhost")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(axum::body::Body::from(
                json!({"jsonrpc":"2.0","id":"synthetic-request-id","method":method,"params":params})
                    .to_string(),
            ))
            .unwrap()
    }

    async fn response_json(response: Response) -> Value {
        serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY).await.unwrap()).unwrap()
    }

    async fn test_health(app: &Router) -> Value {
        use tower::ServiceExt;
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/lkjyolo/healthz")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        response_json(response).await
    }

    #[test]
    fn permit_limit_defaults_and_rejects_invalid_values() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Server::new(local_config(&dir, None))
                .unwrap()
                .admission
                .limit,
            16
        );
        for limit in [0, MAX_PERMIT_LIMIT + 1] {
            assert!(Server::new(local_config(&dir, Some(limit))).is_err());
        }
        let server = Server::new(local_config(&dir, Some(3))).unwrap();
        let permit = server.admission.try_acquire(0).ok().unwrap();
        permit.authenticated(&Identity {
            id: TEST_LEGACY.into(),
        });
        permit.set_tool(TEST_COMMAND);
        let state = server.admission.lock();
        let holder = state.holders.values().next().unwrap();
        assert_eq!(
            holder.identity.as_deref(),
            Some(format!("legacy:{}", crate::util::sha256(TEST_LEGACY.as_bytes())).as_str())
        );
        assert_eq!(holder.tool, "request");
    }

    #[test]
    fn permit_refusals_are_attributable() {
        use tower::ServiceExt;
        // Capture real stderr from the actual handler instead of testing a
        // separately formatted imitation of the operator log.
        const CHILD: &str = "LKJYOLO_TEST_PERMIT_REFUSAL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gateway::tests::permit_refusals_are_attributable",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "child test failed: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            let log = String::from_utf8(output.stderr).unwrap();
            let lines: Vec<_> = log.lines().collect();
            assert_eq!(lines.len(), 2, "one line per refusal");
            for secret in [
                TEST_BEARER,
                TEST_COMMAND,
                "synthetic-request-id",
                "synthetic-invalid-bearer",
                TEST_LEGACY,
            ] {
                assert!(
                    !log.contains(secret),
                    "secret material appeared in refusal log"
                );
            }
            for line in lines {
                let record: Value =
                    serde_json::from_str(line.strip_prefix("lkjyolo: gateway refusal ").unwrap())
                        .unwrap();
                assert_eq!(record.as_object().unwrap().len(), 3);
                assert_eq!(record["cause"], REFUSAL_CAUSE);
                assert_eq!(record["limit"], 2);
                let holders = record["holders"].as_array().unwrap();
                assert_eq!(holders.len(), 2);
                assert_eq!(holders[0]["identity"], TEST_ID);
                assert_eq!(holders[0]["tool"], "exec_command");
                assert!(holders[1]["identity"].is_null());
                assert_eq!(holders[1]["tool"], "authentication");
                for holder in holders {
                    assert_eq!(holder.as_object().unwrap().len(), 3);
                    assert!(holder["age_ms"].as_u64().is_some());
                }
            }
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(local_config(&dir, Some(2))).unwrap());
        let app = router(server.clone());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let active = server.admission.try_acquire(0).ok().unwrap();
            active.authenticated(&Identity { id: TEST_ID.into() });
            active.set_tool("exec_command");
            let pending = server.admission.try_acquire(0).ok().unwrap();
            // A blocking task owns the slot even if its async observer goes away.
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            let task = tokio::task::spawn_blocking(move || {
                let permit = active;
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                drop(permit);
                done_tx.send(()).unwrap();
            });
            entered_rx.await.unwrap();
            task.abort();
            drop(task);
            let before = test_health(&app).await;
            assert_eq!(before["global_permit_limit"], 2);
            assert_eq!(before["global_permits_in_use"], 2);
            assert_eq!(before["global_permit_refusals_total"], 0);
            assert_eq!(before.as_object().unwrap().len(), 7);
            assert!(before["process_started_unix"].is_u64());
            assert_eq!(before["stages"], json!(Stages::default()));
            for count in 1..=2 {
                let response = app
                    .clone()
                    .oneshot(test_request(
                        TEST_BEARER,
                        "tools/call",
                        json!({"name":"exec_command","arguments":{"cmd":TEST_COMMAND}}),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(response.headers()[header::RETRY_AFTER], "1");
                assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let body = response_json(response).await;
                assert_eq!(
                    body["error"]["data"],
                    json!({"cause":REFUSAL_CAUSE,"limit":2})
                );
                assert!(body["id"].is_null());
                assert!(!body.to_string().contains(TEST_ID));
                let health = test_health(&app).await;
                assert_eq!(health["global_permit_refusals_total"], count);
                assert_eq!(health["stages"], before["stages"]);
                assert_eq!(health["global_permits_in_use"], 2);
                assert!(!health.to_string().contains(TEST_ID));
            }

            release_tx.send(()).unwrap();
            done_rx.await.unwrap();
            assert_eq!(test_health(&app).await["global_permits_in_use"], 1);
            drop(pending);
            for (token, status) in [
                (TEST_BEARER, StatusCode::OK),
                ("synthetic-invalid-bearer", StatusCode::UNAUTHORIZED),
            ] {
                let response = app
                    .clone()
                    .oneshot(test_request(token, "ping", json!({})))
                    .await
                    .unwrap();
                assert_eq!(response.status(), status);
                assert_eq!(test_health(&app).await["global_permits_in_use"], 0);
            }
            let health = test_health(&app).await;
            assert_eq!(health["global_permit_refusals_total"], 2);
        });
    }

    fn mock_server(listener: &TcpListener, timeout: Duration) -> Arc<Server> {
        Arc::new(Server {
            origin: "http://localhost".into(),
            authority: "localhost".into(),
            inspection: None,
            versions: WorkspaceVersions::default(),
            admission: Arc::new(Admission::new(1)),
            backend: Backend::Coder {
                client: Client::builder()
                    .no_proxy()
                    .timeout(timeout)
                    .build()
                    .unwrap(),
                upstream: format!("http://{}", listener.local_addr().unwrap()),
                routing: Routing::Single {
                    owner_id: TEST_ID.into(),
                    workspace: "owner/workspace".into(),
                },
                bootstrap: None,
                cli: default_cli(),
            },
        })
    }

    #[test]
    fn upstream_throttle_preserves_numeric_retry_after_without_replaying_or_disclosing_body() {
        use tower::ServiceExt;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = mock_server(&listener, Duration::from_secs(2));
        let mock = std::thread::spawn(move || {
            for delay in ["17", "malformed"] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                        size = v.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes).unwrap();
                let rpc: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(rpc["method"], "initialize");
                write!(socket,"HTTP/1.1 429 Too Many Requests\r\nRetry-After: {delay}\r\nContent-Length: 8\r\nConnection: close\r\n\r\nredacted").unwrap();
            }
        });
        let app = router(server.clone());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for expected in [17, 60] {
                let reply = app
                    .clone()
                    .oneshot(test_request(TEST_BEARER, "tools/list", json!({})))
                    .await
                    .unwrap();
                assert_eq!(reply.status(), StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(reply.headers()[header::RETRY_AFTER], expected.to_string());
                assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
                let body = response_json(reply).await;
                assert_eq!(
                    body["error"]["data"],
                    json!({"cause":"coder_rate_limit","retry_after_seconds":expected})
                );
                assert!(!body.to_string().contains("redacted"));
                assert!(!body.to_string().contains(TEST_BEARER));
            }
            let health = test_health(&app).await;
            assert_eq!(health["stages"]["coder_posts"], 2);
            assert_eq!(health["stages"]["coder_429"], 2);
            assert_eq!(health["stages"]["auth_error"], 2);
            assert_eq!(health["stages"]["dispatch"], 0);
            assert_eq!(health["global_permit_refusals_total"], 0);
            assert_eq!(health["global_permits_in_use"], 0);
        });
        mock.join().unwrap();
    }

    #[test]
    fn upstream_auth_timeout_never_reaches_dispatch() {
        use tower::ServiceExt;
        // The local TCP listener accepts a connection but sends no MCP response.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = mock_server(&listener, Duration::from_millis(150));
        let app = router(server.clone());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let response = app
                .clone()
                .oneshot(test_request(TEST_BEARER, "tools/list", json!({})))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let health = test_health(&app).await;
            assert_eq!(health["stages"]["auth_error"], 1);
            assert_eq!(health["stages"]["auth_denied"], 0);
            assert_eq!(health["stages"]["list_tools"], 0);
            assert_eq!(health["stages"]["dispatch"], 0);
            assert_eq!(health["stages"]["receipt_success"], 0);
            assert_eq!(health["global_permits_in_use"], 0);
        });
    }

    // Answers the handshake, then `user` for the user lookup. A command is read
    // in full and its connection dropped, so its outcome is unknown.
    fn mock_coder(listener: TcpListener, posts: usize, user: Value) -> Vec<Value> {
        let mut commands = Vec::new();
        for _ in 0..posts {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut size = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    size = v.trim().parse::<usize>().unwrap();
                }
            }
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            let rpc: Value = serde_json::from_slice(&bytes).unwrap();
            let result = match rpc["params"]["name"].as_str() {
                Some("coder_workspace_bash") => {
                    let command = rpc["params"]["arguments"]["command"].as_str().unwrap();
                    let payload = base64::engine::general_purpose::STANDARD
                        .decode(command.split('\'').nth(1).unwrap())
                        .unwrap();
                    commands.push(serde_json::from_slice(&payload).unwrap());
                    continue;
                }
                Some(_) => user.clone(),
                None => json!({"protocolVersion":"2025-06-18"}),
            };
            let body = json!({"jsonrpc":"2.0","id":rpc["id"],"result":result}).to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }
        commands
    }

    #[test]
    fn lost_replies_name_the_forwarded_request_id() {
        use tower::ServiceExt;
        for supplied in [json!("deploy-1"), Value::Null] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let app = router(mock_server(&listener, Duration::from_secs(5)));
            let user = json!({"content":[{"type":"text",
                "text":json!({"id":TEST_ID,"status":"active"}).to_string()}]});
            let mock = std::thread::spawn(move || mock_coder(listener, 4, user));
            let request = test_request(
                TEST_BEARER,
                "tools/call",
                json!({"name":"exec_command","arguments":{"cmd":"date >> log","request_id":supplied}}),
            );
            let reply = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(async { response_json(app.oneshot(request).await.unwrap()).await });
            let commands = mock.join().unwrap();
            assert_eq!(commands.len(), 1);
            let named = &reply["result"]["structuredContent"]["request_id"];
            assert!(named.is_string(), "{supplied} {reply}");
            assert_eq!(*named, commands[0]["arguments"]["request_id"]);
            assert!(supplied.is_null() || *named == supplied);
        }
    }

    #[test]
    fn failed_user_lookup_is_not_a_rejected_credential() {
        use tower::ServiceExt;
        for (code, status) in [
            (500, StatusCode::BAD_GATEWAY),
            (401, StatusCode::UNAUTHORIZED),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let app = router(mock_server(&listener, Duration::from_secs(5)));
            let text =
                format!("GET http://coder/api/v2/users/me: unexpected status code {code}: failed");
            let user = json!({"isError":true,"content":[{"type":"text","text":text}]});
            let mock = std::thread::spawn(move || mock_coder(listener, 3, user));
            let request = test_request(TEST_BEARER, "tools/list", json!({}));
            let response = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(app.oneshot(request))
                .unwrap();
            mock.join().unwrap();
            assert_eq!(response.status(), status, "Coder API status {code}");
        }
    }

    #[test]
    fn coder_bridge_checks_owner_and_keeps_bearer_out_of_workspace_command() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let args = json!({"request_id":"bridge-test","cmd":"printf '%s' \"$(date)\"; printf '\\n'","workdir":"/tmp"});
        let expected = args.clone();
        let mock = std::thread::spawn(move || {
            // Two independent authentications. Only the first can execute.
            for (index, step) in [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (0, 3)] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut headers = String::new();
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        size = value.trim().parse::<usize>().unwrap();
                    }
                    headers.push_str(&line);
                }
                assert!(
                    headers
                        .to_lowercase()
                        .contains("authorization: bearer test-bearer-only-for-coder")
                );
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes).unwrap();
                let rpc: Value = serde_json::from_slice(&bytes).unwrap();
                let session = format!("mcp-session-test-{index}");
                if step == 0 {
                    assert_eq!(rpc["method"], "initialize");
                    assert_eq!(rpc["params"]["protocolVersion"], "2025-06-18");
                    assert!(!headers.to_lowercase().contains("mcp-session-id:"));
                    // Cover both a stateful legacy server and a stateless server.
                    let session_header = if index == 1 {
                        String::new()
                    } else {
                        format!("Mcp-Session-Id: {session}\r\n")
                    };
                    let result = json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"Coder","version":"test"}}}).to_string();
                    write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{session_header}Content-Length: {}\r\nConnection: close\r\n\r\n{}",result.len(),result).unwrap();
                    continue;
                }
                let headers = headers.to_lowercase();
                assert!(headers.contains("mcp-protocol-version: 2025-03-26"));
                if index == 1 {
                    assert!(!headers.contains("mcp-session-id:"));
                } else {
                    assert!(headers.contains(&format!("mcp-session-id: {session}")));
                }
                if step == 1 {
                    assert_eq!(rpc["method"], "notifications/initialized");
                    assert!(rpc.get("id").is_none());
                    write!(
                        socket,
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    continue;
                }
                assert_eq!(rpc["method"], "tools/call");
                let body = if step == 2 {
                    assert_eq!(rpc["params"]["name"], "coder_get_authenticated_user");
                    json!({"id":if index==0 {"expected-owner"} else {"other-owner"},"status":"active"})
                } else {
                    assert_eq!(rpc["params"]["name"], "coder_workspace_bash");
                    assert_eq!(rpc["params"]["arguments"]["workspace"], "owner/workspace");
                    let command = rpc["params"]["arguments"]["command"].as_str().unwrap();
                    assert!(!command.contains("test-bearer"));
                    assert!(!command.contains("$(date)"));
                    let encoded = command
                        .strip_prefix("/home/coder/.local/bin/lkjyolo mcp-call --json-base64 '")
                        .unwrap()
                        .strip_suffix('\'')
                        .unwrap();
                    let decoded: Value = serde_json::from_slice(
                        &base64::engine::general_purpose::STANDARD
                            .decode(encoded)
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(
                        decoded,
                        json!({"name":"exec_command","arguments":expected,"include_version":true})
                    );
                    json!({"output":json!({"_workspace_version":"0.4.1","request_id":"bridge-test","status":"done","exit_code":7,"output":"verbatim result"}).to_string(),"exit_code":0})
                };
                // Coder tools actually return JSON inside a text content block.
                let result=json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"content":[{"type":"text","text":body.to_string()}],"isError":false}}).to_string();
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",result.len(),result).unwrap();
            }
        });
        let server = Server {
            origin: "https://coder.example.com".into(),
            authority: "coder.example.com".into(),
            inspection: None,
            versions: WorkspaceVersions::default(),
            admission: Arc::new(Admission::new(1)),
            backend: Backend::Coder {
                client: Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                upstream: format!("http://{address}"),
                routing: Routing::Single {
                    owner_id: "expected-owner".into(),
                    workspace: "owner/workspace".into(),
                },
                bootstrap: None,
                cli: default_cli(),
            },
        };
        let auth = server
            .authorized("test-bearer-only-for-coder".into())
            .unwrap()
            .unwrap();
        assert!(
            server
                .authorized("test-bearer-only-for-coder".into())
                .unwrap()
                .is_none()
        );
        assert!(
            server
                .call(&auth, "coder_delete_workspace", json!({}))
                .is_err()
        );
        let result = server.call(&auth, "exec_command", args).unwrap();
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["output"], "verbatim result");
        assert!(result.get("_workspace_version").is_none());
        // No mock requests remain. Any workspace command here would fail.
        let probe = server
            .call(&auth, "get_result", json!({"mode":"capabilities"}))
            .unwrap();
        assert_eq!(
            probe,
            mcp::capabilities(&json!({}), Some("0.4.1"), &server.tools())
        );
        assert!(
            server
                .versions
                .recent(&Identity {
                    id: "other-owner".into()
                })
                .is_none()
        );
        for invalid in [Some(json!("path/to/private")), Some(json!("1.2.3.4")), None] {
            server.versions.observe(&auth.identity, invalid);
            assert_eq!(server.versions.recent(&auth.identity), None);
        }
        mock.join().unwrap();
    }
    #[test]
    fn owned_routing_isolates_users_and_rejects_foreign_workspace_before_execution() {
        const ALICE: &str = "10000000-0000-0000-0000-000000000001";
        const BOB: &str = "10000000-0000-0000-0000-000000000002";
        const AWORK: &str = "20000000-0000-0000-0000-000000000001";
        const BWORK: &str = "20000000-0000-0000-0000-000000000002";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mock = std::thread::spawn(move || {
            let mut executions = Vec::new();
            // 6 + 6 + 5 (foreign workspace), then 3 inspections at 5 each.
            for _ in 0..32 {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut size = 0;
                let mut bearer = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            size = value.trim().parse().unwrap();
                        }
                        if key.eq_ignore_ascii_case("authorization") {
                            bearer = value.trim().to_owned();
                        }
                    }
                }
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes).unwrap();
                let rpc: Value = serde_json::from_slice(&bytes).unwrap();
                let alice = bearer == "Bearer alice-credential";
                let hostile = bearer == "Bearer foreign-list-credential";
                let user = if alice { ALICE } else { BOB };
                let workspace = if alice || hostile { AWORK } else { BWORK };
                let result = match rpc["method"].as_str().unwrap() {
                    "initialize" => {
                        json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"Coder","version":"test"}})
                    }
                    "notifications/initialized" => {
                        write!(socket,"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        continue;
                    }
                    "tools/call" => {
                        let body = match rpc["params"]["name"].as_str().unwrap() {
                            "coder_get_authenticated_user" => json!({"id":user,"status":"active"}),
                            "coder_list_workspaces" => {
                                assert_eq!(rpc["params"]["arguments"], json!({"owner":"me"}));
                                json!([{"id":workspace,"name":"lkjyolo"}])
                            }
                            "coder_get_workspace" => {
                                assert_eq!(rpc["params"]["arguments"]["workspace_id"], workspace);
                                json!({"id":workspace,"owner_id":if hostile {ALICE} else {user}})
                            }
                            "coder_workspace_bash" => {
                                assert!(!hostile, "A foreign workspace must never execute");
                                assert_eq!(rpc["params"]["arguments"]["workspace"], workspace);
                                let command =
                                    rpc["params"]["arguments"]["command"].as_str().unwrap();
                                assert!(!command.contains("credential"));
                                let encoded = command.split('\'').nth(1).unwrap();
                                let payload: Value = serde_json::from_slice(
                                    &base64::engine::general_purpose::STANDARD
                                        .decode(encoded)
                                        .unwrap(),
                                )
                                .unwrap();
                                assert_eq!(payload["name"], "get_result");
                                assert_eq!(payload["arguments"]["request_id"], "same-id");
                                executions.push(workspace.to_owned());
                                json!({"output":json!({"request_id":"same-id","output":user}).to_string(),"exit_code":0})
                            }
                            other => panic!("Unexpected tool {other}"),
                        };
                        json!({"content":[{"type":"text","text":body.to_string()}],"isError":false})
                    }
                    other => panic!("Unexpected method {other}"),
                };
                let body = json!({"jsonrpc":"2.0","id":rpc["id"],"result":result}).to_string();
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            }
            assert_eq!(executions, vec![AWORK.to_owned(), BWORK.to_owned()]);
        });
        let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
        let grant = json!({"workspace_id":AWORK,"grant_generation":1,"repos":{"demo":dir.path()}});
        let inspection = Inspection::new(
            serde_json::from_value(json!({
                "state":dir.path().join("inspection"),"owners":{(ALICE):grant,(BOB):grant}
            }))
            .unwrap(),
            default_permit_limit(),
            false,
        )
        .unwrap();
        let server = Server {
            origin: "https://coder.example.com".into(),
            authority: "coder.example.com".into(),
            inspection: Some(inspection),
            versions: WorkspaceVersions::default(),
            admission: Arc::new(Admission::new(default_permit_limit())),
            backend: Backend::Coder {
                client: Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap(),
                upstream: format!("http://{address}"),
                routing: Routing::new(None, None, Some(serde_json::from_value(json!({})).unwrap()))
                    .unwrap(),
                bootstrap: None,
                cli: default_cli(),
            },
        };
        for (token, expected) in [("alice-credential", ALICE), ("bob-credential", BOB)] {
            let auth = server.authorized(token.into()).unwrap().unwrap();
            let result = server
                .call(&auth, "get_result", json!({"request_id":"same-id"}))
                .unwrap();
            assert_eq!(result["output"], expected);
        }
        let token = "foreign-list-credential";
        let auth = server.authorized(token.into()).unwrap().unwrap();
        assert!(
            server
                .call(&auth, "get_result", json!({"request_id":"same-id"}))
                .unwrap_err()
                .to_string()
                .contains("ownership")
        );
        let server = Arc::new(server);
        let app = router(server.clone());
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            use tower::ServiceExt;
            // Only Alice owns the pinned workspace. Bob either selects an
            // unpinned workspace or receives a foreign one in the mock list.
            for token in ["alice-credential","bob-credential","foreign-list-credential"] {
                let mut request = test_request(token,"tools/call",json!({
                    "name":"inspect_dag","arguments":{"op":"submit","submission_id":"same-id","nodes":[
                    {"op":"manifest","id":"m","depends_on":[],"repo":"demo","revision":"HEAD","paths":["file"]}]}
                }));
                request.headers_mut().insert("host","coder.example.com".parse().unwrap());
                let reply = response_json(app.clone().oneshot(request).await.unwrap()).await;
                let page = &reply["result"]["structuredContent"];
                if token == "alice-credential" {
                    assert_eq!(page["status"], "running", "{reply}");
                } else {
                    assert_eq!(page["code"], "unavailable", "{reply}");
                }
            }
        });
        mock.join().unwrap();
        assert_eq!(server.admission.stages.coder_posts.load(Relaxed), 32);
    }
}
